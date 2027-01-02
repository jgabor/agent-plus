//! `ap apply`, from SPEC.md's `SHARE` section, where your filesystem takes
//! two names for one directory. Mounting vfat takes root, so a bind mount
//! gives a directory its second name, as a short name does there. The rest
//! of `ap apply` is in `apply.rs`.
//!
//! Its tests read the whole tree, because they mount file systems, which
//! `confine` can't allow.

#![cfg(target_os = "linux")]

#[path = "common/repo.rs"]
#[allow(dead_code, reason = "the tests here use only some of this module")]
mod repo;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use store::Runs;

/// A run with one copy-on-write share, on a filesystem that takes two names
/// for one directory.
struct Scratch {
    root: PathBuf,
    share: PathBuf,
    /// Each directory, and the empty one that is its second name.
    binds: Vec<[PathBuf; 2]>,
    run: String,
    pending: PathBuf,
    /// The share's own pending directory.
    written: PathBuf,
}

impl Scratch {
    /// A share at `share`, where each pair in `binds` names one directory.
    /// All of them are beneath the test's own directory, `name`.
    fn new(name: &str, share: &str, binds: &[[&str; 2]]) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let binds: Vec<_> = (binds.iter())
            .map(|names| names.map(|name| root.join(name)))
            .collect();
        for dir in binds.iter().flatten() {
            fs::create_dir_all(dir).unwrap();
        }
        let share = root.join(share);
        let runs = Runs::new(root.join(".local/share/ap"));
        let run = runs.create("notes", 1).unwrap().name;
        let pending = runs.create_pending(&run).unwrap();
        let written = runs.create_pending_share(&run, &share).unwrap();
        Scratch {
            root,
            share,
            binds,
            run,
            pending,
            written,
        }
    }

    /// Has the agent write a file at each of `files`, and delete each of
    /// `deleted`.
    fn agent(&self, files: &[&str], deleted: &[&str]) {
        let mut records = String::new();
        for path in files {
            let file = self.written.join("tree").join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "the agent's\n").unwrap();
            records.push_str(&format!("FILE \"{path}\" 644\n"));
        }
        for path in deleted {
            records.push_str(&format!("DELETE \"{path}\"\n"));
        }
        fs::write(self.written.join("records"), records).unwrap();
    }

    /// What `ap <command> <run>` prints, which must succeed.
    fn ap(&self, command: &str) -> String {
        let output = self.output(command);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Runs `ap <command> <run>` in a mount namespace of its own, where both
    /// names of each pair are one directory.
    fn output(&self, command: &str) -> Output {
        const BIND: &str = r#"
            while [ "$1" != -- ]; do mount --bind "$1" "$2" || exit; shift 2; done
            shift && exec "$@""#;
        Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount", "sh", "-c", BIND])
            .arg("sh")
            .args(self.binds.iter().flatten())
            .args(["--", env!("CARGO_BIN_EXE_ap"), command, &self.run])
            .env_clear()
            .env("HOME", &self.root)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// Whether your directory holds `path`, by its first name.
    fn holds(&self, path: &str) -> bool {
        fs::symlink_metadata(self.root.join(path)).is_ok()
    }
}

// spec(SHARE): Where your filesystem takes two other names for one directory, as vfat does a long name and its short one, `ap apply` counts what already landed there under either name, so it completes no bare repository.
// spec(SHARE): As an exception, `ap diff` shows a file skipped for that reason as a change, because it can't tell before anything lands.
#[test]
fn a_bare_repository_under_two_names_your_filesystem_joins_isn_t_completed() {
    let binds = [["share/long name", "share/LONGNA~1"]];
    let scratch = Scratch::new("apply-mount", "share", &binds);
    // What the agent wrote. Only `refs` completes `b`, and nothing does `c`.
    let paths = [
        "LONGNA~1/a/HEAD",
        "LONGNA~1/a/config",
        "long name/a/objects/a",
        "long name/a/refs/a",
        "LONGNA~1/b/HEAD",
        "LONGNA~1/b/objects/a",
        "long name/b/config",
        "long name/b/refs/a",
        "LONGNA~1/c/HEAD",
        "long name/c/config",
    ];
    scratch.agent(&paths, &[]);

    let diff = scratch.ap("diff");
    let applied = scratch.ap("apply");

    assert!(!diff.contains("skipped"), "{diff}");
    for path in paths {
        assert!(diff.contains(&format!("+++ b/{path}")), "{path}: {diff}");
    }
    assert_eq!(
        applied,
        concat!(
            "skipped long name/a/objects/a: it is in a bare repository\n",
            "skipped long name/a/refs/a: it is in a bare repository\n",
            "skipped long name/b/config: it is in a bare repository\n",
            "skipped long name/b/refs/a: it is in a bare repository\n",
        )
    );
    let landed = |path: &str| scratch.holds(&format!("share/long name/{path}"));
    assert!(landed("a/HEAD") && landed("a/config"));
    assert!(!landed("a/objects") && !landed("a/refs"));
    assert!(landed("b/HEAD") && landed("b/objects/a"));
    assert!(!landed("b/config") && !landed("b/refs"));
    assert!(landed("c/HEAD") && landed("c/config"));
    // Left out on purpose, so none of it stays pending.
    assert!(!scratch.pending.exists());
}

// spec(SHARE): Nothing is ever applied under a path component that matches `.git` case-insensitively, in any repository, including nested ones.
// spec(SHARE): A second name in the same directory for your `.git` counts as `.git`, such as `GIT~1`, the short name that vfat gives it.
#[test]
fn nothing_is_applied_under_a_second_name_of_your_git() {
    let binds = [["share/a/.git", "share/a/GIT~1"]];
    let scratch = Scratch::new("apply-mount-git", "share", &binds);
    fs::write(scratch.share.join("a/.git/HEAD"), "yours\n").unwrap();
    fs::create_dir(scratch.share.join("a/.git/refs")).unwrap();
    // The last two lead to no `.git`, though one is beside yours.
    let files = ["a/GIT~1/hooks/pre-commit", "a/GIT~2/file", "c/GIT~1/file"];
    scratch.agent(&files, &["a/GIT~1/HEAD", "a/GIT~1/refs"]);
    let skipped = concat!(
        "skipped a/GIT~1/HEAD: it is under .git\n",
        "skipped a/GIT~1/hooks/pre-commit: it is under .git\n",
    );

    let diff = scratch.ap("diff");
    let applied = scratch.ap("apply");

    let said: String = (diff.split_inclusive('\n'))
        .filter(|line| line.starts_with("skipped"))
        .collect();
    assert_eq!(said, skipped, "{diff}");
    assert_eq!(applied, skipped);
    assert!(!scratch.holds("share/a/.git/hooks"));
    assert!(scratch.holds("share/a/.git/HEAD"));
    assert!(scratch.holds("share/a/.git/refs"));
    assert!(scratch.holds("share/a/GIT~2/file"));
    assert!(scratch.holds("share/c/GIT~1/file"));
    // Left out on purpose, so none of it stays pending.
    assert!(!scratch.pending.exists());
}

// spec(SHARE): A second name in the same directory for your `.git` counts as `.git`, such as `GIT~1`, the short name that vfat gives it.
#[test]
fn a_file_isn_t_applied_in_place_of_your_git_by_its_second_name() {
    let binds = [["share/a/.git", "share/a/GIT~1"]];
    let scratch = Scratch::new("apply-mount-file", "share", &binds);
    scratch.agent(&["a/GIT~1"], &[]);

    let applied = scratch.ap("apply");

    assert_eq!(applied, "skipped a/GIT~1: it is under .git\n");
    assert!(!scratch.pending.exists());
}

// spec(SHARE): That counts the names along the share's own path on your host, so nothing is applied to your files in a share at or beneath a `.git` directory.
// spec(SHARE): A second name in the same directory for your `.git` counts as `.git`, such as `GIT~1`, the short name that vfat gives it.
#[test]
fn nothing_is_applied_in_a_share_at_or_beneath_a_second_name_of_your_git() {
    for (name, beneath) in [("apply-mount-at", ""), ("apply-mount-beneath", "/hooks")] {
        let binds = [["repo/.git", "repo/GIT~1"]];
        let scratch = Scratch::new(name, &format!("repo/GIT~1{beneath}"), &binds);
        fs::create_dir(scratch.root.join("repo/.git/hooks")).unwrap();
        scratch.agent(&["file"], &[]);

        let applied = scratch.ap("apply");

        assert_eq!(applied, "skipped file: it is under .git\n", "{name}");
        assert!(!scratch.holds(&format!("repo/.git{beneath}/file")));
    }
}

/// From #4307: a commit holds `git`, a second name of your `.git`, at its
/// root. That is the agent's `HEAD`, a commit before it, one whose whole tree
/// you already have as your `docs`, or only the last commit, because the
/// agent started from a commit of yours that holds it. From #4324: it holds
/// `git`, as a directory or a file, in `a/sub`, where you have a `.git` of your
/// own, and have none in `a`. With no second name, or in a directory where you
/// have no `.git`, `git` lands.
// spec(SHARE): `ap apply` also refuses the branch import if the root directory of a commit it would import holds a second name of your `.git`, such as `GIT~2` on vfat, or `git` when vfat is mounted with `nonumtail`, says why, and everything stays pending.
// spec(SHARE): The same goes for each other directory of such a commit in which you have a `.git`, such as that of a repository inside the share.
#[test]
fn a_branch_with_a_second_name_of_your_git_stays_pending() {
    const HOOK: &str = "git/hooks/post-checkout";
    let bind = ["share/.git", "share/git"];
    let sub = ["share/a/sub/.git", "share/a/sub/git"];
    for (case, binds, refused) in [
        ("head", &[bind][..], true),
        ("before", &[bind], true),
        ("yours", &[bind], true),
        ("last", &[bind], true),
        ("nested", &[bind], false),
        ("sub", &[sub], true),
        ("file", &[sub], true),
        ("sub", &[], false),
        ("head", &[], false),
    ] {
        let name = format!("apply-mount-branch-{case}-{refused}");
        let scratch = Scratch::new(&name, "share", binds);
        let (share, written) = (&scratch.share, &scratch.written);
        fs::create_dir_all(share).unwrap();
        repo::run(share, &["init", "-q"]);
        repo::commit(share, "README", "hello\n", "start");
        match case {
            "yours" => _ = repo::commit(share, &format!("docs/{HOOK}"), "exit\n", "hook"),
            "last" => _ = repo::commit(share, HOOK, "exit\n", "hook"),
            _ => {}
        }
        fs::write(written.join("records"), "").unwrap();
        repo::capture(share, written);
        let guest = scratch.root.join("guest");
        repo::guest(share, &guest);
        let start = repo::run(&guest, &["rev-parse", "HEAD^{tree}"]);
        let mut named = None;
        match case {
            "yours" => {
                let docs = repo::run(&guest, &["rev-parse", "HEAD:docs"]);
                repo::commit_tree(&guest, &docs, "docs");
                named = Some(docs);
            }
            "last" => repo::write(written, "new", 0o644, b"new\n"),
            _ => {
                let (dir, path) = match case {
                    "nested" => ("docs/", HOOK),
                    "sub" => ("a/sub/", HOOK),
                    "file" => ("a/sub/", "git"),
                    _ => ("", HOOK),
                };
                // You have a directory at each, whether it holds a `.git` or
                // not.
                fs::create_dir_all(share.join(dir).join("git")).unwrap();
                let path = format!("{dir}{path}");
                repo::commit(&guest, &path, "exit\n", "hook");
                named = Some(repo::run(&guest, &["rev-parse", &format!("HEAD:{dir}")]));
                match case {
                    "before" => repo::commit_tree(&guest, &start, "without it"),
                    _ => repo::write(written, &path, 0o644, b"exit\n"),
                }
            }
        }
        repo::land(&guest, share, written);
        let branch = format!("refs/heads/ap/notes/{}", scratch.run);

        let output = scratch.output("apply");

        let said = String::from_utf8(output.stderr).unwrap();
        let landed = repo::run(share, &["for-each-ref", &branch]);
        assert_eq!(landed.is_empty(), refused, "{case}: {said}");
        assert_eq!(scratch.pending.exists(), refused, "{case}: {said}");
        if !refused {
            assert_eq!((output.status.code(), &*said), (Some(0), ""), "{case}");
            continue;
        }
        assert_eq!(output.status.code(), Some(1), "{case}: {said}");
        let (_, why) = said.split_once("the branch's tree ").expect(&said);
        let (tree, why) = why.split_once(' ').unwrap();
        // The last commit's tree is one that only `ap` made.
        assert!(named.is_none_or(|named| tree == named), "{case}: {said}");
        let yours = match case {
            "sub" | "file" => "a/sub/.git",
            _ => ".git",
        };
        let holds = format!("holds git, which is a second name of your `{yours}`");
        assert_eq!(
            why,
            format!("{holds}, so everything stays pending\n"),
            "{case}"
        );
    }
}

/// The commits hold more than 64 MiB of paths in directories that you have too,
/// and the last one holds none of them. One commit holds 300 directories in
/// each of 62, or the same 300 files, each with a name of 4,000 bytes. Or 120
/// commits each hold another version of 120 directories, at a path of 3,400
/// bytes. That is 46 MiB, and as much again for the file in each, because one
/// commit's 120 are the same.
// spec(SHARE): To find such a name, `ap apply` looks up at most a million paths of those commits in your directories, and 64 MiB of them, and past that, it refuses the branch import, says why, and everything stays pending.
// spec(SHARE): A directory counts toward both limits once for each version of it that those commits hold.
// spec(SHARE): Where they hold the same directory in more than one place, every path in it counts again for each place after the first.
#[test]
fn a_branch_with_too_many_paths_to_look_up_stays_pending() {
    for case in ["dirs", "files", "versions"] {
        let scratch = Scratch::new(&format!("apply-mount-paths-{case}"), "share", &[]);
        let (share, written) = (&scratch.share, &scratch.written);
        fs::create_dir_all(share).unwrap();
        repo::run(share, &["init", "-q"]);
        repo::commit(share, "README", "hello\n", "start");
        fs::write(written.join("records"), "").unwrap();
        repo::capture(share, written);
        let guest = scratch.root.join("guest");
        repo::guest(share, &guest);
        let start = repo::run(&guest, &["rev-parse", "HEAD^{tree}"]);
        let file = repo::run(&guest, &["rev-parse", "HEAD:README"]);
        // One tree for each of `trees`, which says what each entry is.
        let make = |trees: Vec<Vec<String>>| -> Vec<String> {
            let text: String = trees.iter().map(|tree| tree.concat() + "\n").collect();
            let made = repo::run_with(&guest, &["mktree", "--batch"], text.as_bytes());
            made.lines().map(str::to_owned).collect()
        };
        let dir = |tree: &str, name: &str| format!("040000 tree {tree}\t{name}\n");
        let blob = |name: &str| format!("100644 blob {file}\t{name}\n");
        let mut yours = share.clone();
        let (count, roots) = match case {
            "versions" => {
                let files = (0..120).map(|version| vec![blob(&format!("{version:03}"))]);
                let mut trees = make(files.collect());
                let same = |tree: &String| -> Vec<String> {
                    (0..120)
                        .map(|name| dir(tree, &format!("{name:03}")))
                        .collect()
                };
                trees = make(trees.iter().map(same).collect());
                let name = "d".repeat(240);
                for _ in 0..14 {
                    trees = make(trees.iter().map(|tree| vec![dir(tree, &name)]).collect());
                    yours.push(&name);
                }
                (120, trees)
            }
            _ => {
                let entries = |first: usize| match case {
                    "files" => (0..300)
                        .map(|name| blob(&format!("{name:04000}")))
                        .collect(),
                    // No two of the 62 are the same.
                    _ => (first..first + 300)
                        .map(|name| dir(&start, &format!("{name:04000}")))
                        .collect(),
                };
                let trees = make((0..62).map(entries).collect());
                let wide = trees.iter().enumerate();
                let wide = wide.map(|(name, tree)| dir(tree, &format!("{name:03}")));
                (62, make(vec![wide.collect()]))
            }
        };
        for name in 0..count {
            fs::create_dir_all(yours.join(format!("{name:03}"))).unwrap();
        }
        for root in &roots {
            repo::commit_tree(&guest, root, "wide");
        }
        repo::commit_tree(&guest, &start, "without them");
        repo::land(&guest, share, written);

        let output = scratch.output("apply");

        let said = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{case}: {said}");
        let why = "the branch's commits hold more than the million paths, or the 64 MiB of them, that `ap` looks up in your directories, so everything stays pending\n";
        assert!(said.ends_with(why), "{case}: {said}");
        assert!(scratch.pending.exists(), "{case}");
        let branch = format!("refs/heads/ap/notes/{}", scratch.run);
        assert_eq!(repo::run(share, &["for-each-ref", &branch]), "", "{case}");
    }
}
