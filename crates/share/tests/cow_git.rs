//! A copy-on-write share of a repository's root, against the device's own
//! relay in this process: the share's `.git` is captured when the run
//! starts, but for its objects. These tests start `git`, so they live apart
//! from the lock tests in `cow.rs`, which a child holding a copy of their
//! descriptors for a moment would break.

#![cfg(target_os = "linux")]

mod guest;

use guest::*;
use share::{Root, Server};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// A tree to share, and a place beside it for the pending directory.
fn pending(tree: &Tree) -> PathBuf {
    tree.base.join("pending")
}

/// `git` in `root`, reading no configuration but the repository's own.
fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_NAME", "A")
        .env("GIT_COMMITTER_EMAIL", "a@example.com")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Makes `root` a repository on `main`, with one commit of its files.
fn repository(root: &Path) -> String {
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["add", "hello.txt", "dir"]);
    git(root, &["commit", "-q", "-m", "first"]);
    git(root, &["rev-parse", "HEAD"])
}

/// The path of the loose object `id` in a git directory.
fn object(id: &str) -> String {
    format!(".git/objects/{}/{}", &id[..2], &id[2..])
}

// spec(SHARE): The exception is the `.git` directory at the root of a copy-on-write share: everything in it except objects is captured when the run starts, so commits you make during the run don't move `HEAD` under the agent.
// spec(SHARE): Objects are read live, which keeps the capture small in a large repository, so pruning objects on your side during a run can remove ones the agent needs.
// spec(SHARE): Tracked files stay live, so a commit, pull, or branch switch on your side during a run looks like uncommitted changes to the agent.
#[test]
fn a_run_captures_git_but_its_objects_and_records_head() {
    let tree = Tree::new("cow-git");
    let first = repository(&tree.root);
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    let seen = |guest: &mut Guest| {
        [".git/HEAD", ".git/refs/heads/main", ".git/index"].map(|path| guest.read_file(path))
    };
    let before = seen(&mut guest);
    for (path, seen) in [".git/HEAD", ".git/refs/heads/main", ".git/index"]
        .iter()
        .zip(&before)
    {
        assert_eq!(seen, &Ok(fs::read(tree.root.join(path)).unwrap()));
    }
    // The copy keeps your modes.
    let mode = fs::metadata(tree.root.join(".git/config")).unwrap().mode();
    assert_eq!(guest.mode(".git/config"), Ok(mode));
    assert_eq!(before[1], Ok(format!("{first}\n").into_bytes()));

    // You commit a change on your side during the run.
    fs::write(tree.root.join("hello.txt"), b"yours, committed").unwrap();
    git(&tree.root, &["commit", "-q", "-am", "second"]);
    let second = git(&tree.root, &["rev-parse", "HEAD"]);
    git(&tree.root, &["branch", "-q", "yours"]);

    // The agent's `HEAD`, refs, and index stay as they were.
    assert_eq!(seen(&mut guest), before);
    let refs = guest.walk(".git/refs/heads").unwrap();
    assert!(!guest.list(refs).contains("yours"));
    // The new commit's object, and the tracked file, show live.
    let made = fs::read(tree.root.join(object(&second))).unwrap();
    assert_eq!(guest.read_file(&object(&second)), Ok(made));
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"yours, committed");
    let objects = guest.walk(".git").unwrap();
    assert!(guest.list(objects).contains("objects"));
    // An object you prune goes for the agent too.
    fs::remove_file(tree.root.join(object(&second))).unwrap();
    assert_eq!(guest.read_file(&object(&second)), Err(ENOENT));

    // What the agent writes in `.git` lands in pending, not in yours.
    guest
        .overwrite(".git/refs/heads/main", b"the agent's\n")
        .unwrap();
    assert_eq!(
        guest.read_file(".git/refs/heads/main").unwrap(),
        b"the agent's\n"
    );
    drop(guest);
    assert_eq!(
        fs::read_to_string(tree.root.join(".git/refs/heads/main")).unwrap(),
        format!("{second}\n")
    );
    // The pending directory records the commit `HEAD` named at the start.
    assert_eq!(
        fs::read_to_string(pending.join("head")).unwrap(),
        format!("{first}\n")
    );
}

/// From #1887: a submodule's git directory is in the share's `.git`, and so
/// are those of its own submodules, and of a linked worktree's. A branch can
/// have the name of any directory in one.
#[test]
fn a_submodule_s_objects_are_read_live() {
    let tree = Tree::new("cow-git-submodule");
    repository(&tree.root);
    let source = tree.base.join("outside/source");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    git(&source, &["commit", "-q", "--allow-empty", "-m", "first"]);
    for args in [
        "submodule add -q --name libs/llvm ../outside/source llvm",
        "worktree add -q --detach ../outside/linked",
    ] {
        let args = ["-c", "protocol.file.allow=always"]
            .into_iter()
            .chain(args.split(' '));
        git(&tree.root, &args.collect::<Vec<_>>());
    }
    let submodule = ".git/modules/libs/llvm";
    let submodules = [
        submodule,
        ".git/modules/libs/llvm/modules/deep",
        ".git/worktrees/linked/modules/llvm",
    ];
    for path in &submodules[1..] {
        git(&tree.root, &["init", "-q", "--bare", path]);
    }
    let write = |path: &str, contents: &str| {
        fs::write(tree.base.join("outside/new"), contents).unwrap();
        let new = "../outside/new";
        let id = git(&tree.root, &["--git-dir", path, "hash-object", "-w", new]);
        format!("{path}/objects/{}/{}", &id[..2], &id[2..])
    };
    let before = submodules.map(|path| write(path, "before"));
    // `origin` has the branches `objects/a` and `refs/a`, and a `HEAD`.
    let origin = format!("{submodule}/refs/remotes/origin");
    let refs = ["objects", "refs"].map(|name| format!("{origin}/{name}/a"));
    let first = git(&source, &["rev-parse", "HEAD"]);
    for path in &refs {
        let name = path.strip_prefix(&format!("{submodule}/")).unwrap();
        git(
            &tree.root,
            &["--git-dir", submodule, "update-ref", name, &first],
        );
    }
    assert!(tree.root.join(&origin).join("HEAD").exists());

    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    for (path, before) in submodules.iter().zip(&before) {
        let copy = pending.join(path.strip_prefix('.').unwrap());
        assert!(copy.join("HEAD").exists(), "{path}");
        let copied = fs::read_dir(copy.join("objects")).unwrap().count();
        assert_eq!(copied, 0, "{path}");
        let after = write(path, "after");
        for object in [before, &after] {
            let yours = fs::read(tree.root.join(object)).unwrap();
            assert_eq!(guest.read_file(object), Ok(yours), "{object}");
        }
    }
    // The rest of a submodule's git directory stays as it was.
    for path in refs.iter().chain([&format!("{submodule}/HEAD")]) {
        let yours = fs::read(tree.root.join(path)).unwrap();
        fs::write(tree.root.join(path), b"moved").unwrap();
        assert_eq!(guest.read_file(path), Ok(yours), "{path}");
    }
}

/// From #3287: Git LFS keeps its files in `lfs/objects` of a git directory,
/// each named by the hash of its content. A branch can have that name too.
// spec(SHARE): The files that Git LFS keeps in `lfs/objects` of that `.git` directory, or of a submodule's git directory in it, count as objects.
#[test]
fn git_lfs_files_are_read_live() {
    let tree = Tree::new("cow-git-lfs");
    repository(&tree.root);
    let submodule = ".git/modules/libs/llvm";
    git(&tree.root, &["init", "-q", "--bare", submodule]);
    let write = |path: &str| {
        let path = tree.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"yours").unwrap();
    };
    let captured = ["lfs/cache/locks", "refs/heads/lfs/objects/a"];
    for path in [".git", submodule] {
        for name in captured.iter().chain(&["lfs/objects/be/f0/before"]) {
            write(&format!("{path}/{name}"));
        }
    }

    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    for path in [".git", submodule] {
        let copy = pending.join(path.strip_prefix('.').unwrap());
        let copied = fs::read_dir(copy.join("lfs/objects")).unwrap().count();
        assert_eq!(copied, 0, "{path}");
        let lfs = guest.walk(&format!("{path}/lfs")).unwrap();
        assert!(guest.list(lfs).contains("objects"), "{path}");
        let [before, after] =
            ["be/f0/before", "af/7e/after"].map(|name| format!("{path}/lfs/objects/{name}"));
        write(&after);
        for file in [&before, &after] {
            assert_eq!(guest.read_file(file), Ok(b"yours".to_vec()), "{file}");
        }
        // One you prune goes for the agent too.
        fs::remove_file(tree.root.join(&before)).unwrap();
        assert_eq!(guest.read_file(&before), Err(ENOENT), "{before}");
        // The rest stays as it was.
        for name in captured {
            let name = format!("{path}/{name}");
            fs::write(tree.root.join(&name), b"moved").unwrap();
            assert_eq!(guest.read_file(&name), Ok(b"yours".to_vec()), "{name}");
        }
    }
}

#[test]
fn a_repository_with_no_commits_records_that_it_had_none() {
    let tree = Tree::new("cow-git-unborn");
    git(&tree.root, &["init", "-q", "-b", "main"]);
    let pending = pending(&tree);
    drop(Guest::cow(&tree.root, &pending));
    assert_eq!(fs::read_to_string(pending.join("head")).unwrap(), "none\n");
}

/// From #1898: the refs are in reftable, and then the tables are behind a
/// symlink, which is never followed.
#[test]
fn a_repository_with_its_refs_in_reftable_records_head() {
    let tree = Tree::new("cow-git-reftable");
    let first = repository(&tree.root);
    git(&tree.root, &["refs", "migrate", "--ref-format=reftable"]);
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    git(
        &tree.root,
        &["commit", "-q", "--allow-empty", "-m", "second"],
    );
    // The list, and each table in it, stay as they were.
    let list = guest.read_file(".git/reftable/tables.list").unwrap();
    for table in String::from_utf8(list).unwrap().lines() {
        let table = guest.read_file(&format!(".git/reftable/{table}")).unwrap();
        assert!(table.starts_with(b"REFT"));
    }
    drop(guest);
    let head = || fs::read_to_string(pending.join("head")).unwrap();
    assert_eq!(head(), format!("{first}\n"));

    fs::remove_dir_all(&pending).unwrap();
    let (held, outside) = (
        tree.root.join(".git/reftable"),
        tree.base.join("outside/linked"),
    );
    fs::rename(&held, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &held).unwrap();
    drop(Guest::cow(&tree.root, &pending));
    assert_eq!(head(), "none\n");
}

// spec(SHARE): The exception is the `.git` directory at the root of a copy-on-write share: everything in it except objects is captured when the run starts, so commits you make during the run don't move `HEAD` under the agent.
// spec(SHARE): Files the agent has not written show your changes live.
#[test]
fn a_nested_repository_s_git_stays_live() {
    let tree = Tree::new("cow-git-nested");
    repository(&tree.root);
    let nested = tree.root.join("dir");
    git(&nested, &["init", "-q", "-b", "main"]);
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    assert_eq!(
        guest.read_file("dir/.git/HEAD").unwrap(),
        b"ref: refs/heads/main\n"
    );
    git(&nested, &["checkout", "-q", "-b", "moved"]);
    git(&tree.root, &["checkout", "-q", "-b", "moved"]);
    assert_eq!(
        guest.read_file("dir/.git/HEAD").unwrap(),
        b"ref: refs/heads/moved\n"
    );
    // The share's own `.git` was captured.
    assert_eq!(
        guest.read_file(".git/HEAD").unwrap(),
        b"ref: refs/heads/main\n"
    );
}

#[test]
fn a_git_file_is_not_captured() {
    let tree = Tree::new("cow-git-file");
    fs::write(tree.root.join(".git"), b"gitdir: /elsewhere\n").unwrap();
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    fs::write(tree.root.join(".git"), b"gitdir: /moved\n").unwrap();
    assert_eq!(guest.read_file(".git").unwrap(), b"gitdir: /moved\n");
    drop(guest);
    assert!(!pending.join("head").exists());
    assert!(!pending.join("git").exists());
}

#[test]
fn a_symlink_on_the_way_to_a_ref_is_not_followed() {
    for (label, linked) in [("packed", ".git/packed-refs"), ("heads", ".git/refs/heads")] {
        let tree = Tree::new(&format!("cow-git-linked-{label}"));
        let first = repository(&tree.root);
        let outside = tree.base.join("outside/linked");
        fs::remove_file(tree.root.join(".git/refs/heads/main")).unwrap();
        match label {
            "packed" => fs::write(&outside, format!("{first} refs/heads/main\n")).unwrap(),
            _ => {
                fs::create_dir(&outside).unwrap();
                fs::write(outside.join("main"), format!("{first}\n")).unwrap();
                fs::remove_dir(tree.root.join(linked)).unwrap();
            }
        }
        std::os::unix::fs::symlink(&outside, tree.root.join(linked)).unwrap();
        let pending = pending(&tree);
        let mut guest = Guest::cow(&tree.root, &pending);
        // The copy keeps the symlink, which the guest resolves itself.
        assert_eq!(guest.mode(linked).map(kind), Ok(S_IFLNK));
        drop(guest);
        assert_eq!(fs::read_to_string(pending.join("head")).unwrap(), "none\n");
    }
}

#[test]
fn a_special_file_in_place_of_a_ref_is_not_read() {
    let tree = Tree::new("cow-git-fifo-ref");
    repository(&tree.root);
    let main = tree.root.join(".git/refs/heads/main");
    fs::remove_file(&main).unwrap();
    make_special(&main, S_IFIFO | 0o644);
    let pending = pending(&tree);
    drop(Guest::cow(&tree.root, &pending));
    assert_eq!(fs::read_to_string(pending.join("head")).unwrap(), "none\n");
}

#[test]
fn the_capture_keeps_each_entry_as_itself_with_your_mode() {
    let tree = Tree::new("cow-git-modes");
    repository(&tree.root);
    let info = tree.root.join(".git/info");
    fs::set_permissions(&info, fs::Permissions::from_mode(0o555)).unwrap();
    make_special(&tree.root.join(".git/pipe"), S_IFIFO | 0o640);
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    assert_eq!(guest.mode(".git/info"), Ok(libc::S_IFDIR | 0o555));
    assert_eq!(guest.mode(".git/pipe"), Ok(S_IFIFO | 0o640));
    drop(guest);
    fs::set_permissions(&info, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(pending.join("git/info"), fs::Permissions::from_mode(0o755)).unwrap();
}

/// Runs `hook` each time the capture of `.git` on this thread has listed
/// it, then makes the server of the copy-on-write share `root`.
fn captured(root: Root, hook: impl FnMut() + 'static) -> std::io::Result<Server> {
    share::when_git_is_listed(Some(Box::new(hook)));
    let server = Server::new(vec![root]);
    share::when_git_is_listed(None);
    server
}

// spec(SHARE): If git changes `.git` on your side while it is captured, it is captured again.
#[test]
fn refs_packed_while_git_is_captured_are_captured_again() {
    let tree = Tree::new("cow-git-packed");
    let first = repository(&tree.root);
    assert!(!tree.root.join(".git/packed-refs").exists());
    let pending = pending(&tree);
    let root = cow_root(&tree.root, &pending);
    let repository = tree.root.clone();
    let mut listed = 0;
    let mut guest = Guest::made(move || {
        let hook = move || {
            // Git packs the refs after the capture listed `.git`, and
            // removes the loose ref it packed.
            if listed == 0 {
                git(&repository, &["pack-refs", "--all", "--prune"]);
            }
            listed += 1;
        };
        captured(root, hook).unwrap()
    });
    let packed = fs::read(tree.root.join(".git/packed-refs")).unwrap();
    assert!(!tree.root.join(".git/refs/heads/main").exists());
    assert_eq!(guest.read_file(".git/packed-refs"), Ok(packed));
    assert_eq!(guest.read_file(".git/refs/heads/main"), Err(ENOENT));
    drop(guest);
    assert_eq!(
        fs::read_to_string(pending.join("head")).unwrap(),
        format!("{first}\n")
    );
}

// spec(SHARE): If it keeps changing, the run fails to start and says so.
#[test]
fn git_that_keeps_changing_fails_the_capture() {
    let tree = Tree::new("cow-git-changing");
    repository(&tree.root);
    // Each copy that is made again goes, whatever mode yours gave it.
    let modes = [(".git/info", 0o555), (".git/objects", 0o111)];
    for (path, mode) in modes {
        fs::set_permissions(tree.root.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
    let pending = pending(&tree);
    let root = cow_root(&tree.root, &pending);
    let repository = tree.root.clone();
    let failed = std::thread::spawn(move || {
        let mut listed = 0;
        let hook = move || {
            listed += 1;
            fs::write(repository.join(format!(".git/changed-{listed}")), b"").unwrap();
        };
        captured(root, hook).err().map(|error| error.to_string())
    });
    let failed = failed.join().unwrap().expect("the capture failed");
    assert_eq!(failed, "git kept changing `.git` while it was captured");
    // Nothing of a capture is left behind.
    assert!(!pending.join("git").exists());
    assert!(!pending.join("head").exists());
    for (path, _) in modes {
        fs::set_permissions(tree.root.join(path), fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn a_tree_with_directories_you_cant_change_is_removed() {
    let tree = Tree::new("cow-git-removed");
    repository(&tree.root);
    let base = tree.base.clone();
    for (path, mode) in [(".git/info", 0o555), (".git/objects", 0o111), ("dir", 0o0)] {
        fs::set_permissions(tree.root.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
    drop(tree);
    assert!(!base.exists());
}
