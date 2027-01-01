//! `ap diff` and `ap discard`, from SPEC.md's `SHARE` section. Nothing here
//! boots: a test writes a run's pending directory the way the share server
//! does, as its `cow` module describes, and makes a run active the way a run
//! process does, by holding the lock on its record.
//!
//! The hunks are checked against the `git` on the host: `ap diff` must print
//! what `git diff --no-index` prints for the same two files, and any
//! difference fails the test.

mod common;
#[path = "../../git/tests/plant/mod.rs"]
#[allow(dead_code, reason = "the tests here plant only packs")]
mod plant;

use common::repo;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use store::Runs;

/// A test's own directory: a home with a store, and `share`, the directory
/// the agent shared.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
    share: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("diff")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let share = root.join("share");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&share).unwrap();
        common::seed_os(&home.join(".local/share/ap"));
        Scratch {
            root: root.canonicalize().unwrap(),
            home: home.canonicalize().unwrap(),
            share: share.canonicalize().unwrap(),
        }
    }

    fn store(&self) -> PathBuf {
        self.home.join(".local/share/ap")
    }

    fn runs(&self) -> Runs {
        Runs::new(self.store())
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ap"));
        command
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::null());
        command
    }

    /// Runs `ap` with only `HOME` in its environment and no terminal.
    fn ap(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Builds an agent named `name`, which the store then has.
    fn agent(&self, name: &str) {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        let agentfile = "AGENT claude\nOS minimal\nNETWORK -\nPOLICY -\n";
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        common::pin_harness(&self.home, &dir);
        let grants = self.root.join("grants");
        fs::write(&grants, "AGENT claude\nNETWORK -\nPOLICY -\n").unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_ap"))
            .args(["build", &format!("--approve={}", grants.display())])
            .current_dir(&dir)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }

    /// Records a run of `agent` with a copy-on-write share of `root`, and
    /// returns its name and the share's pending directory.
    fn run_sharing(&self, agent: &str, started: u128, root: &Path) -> (String, PathBuf) {
        let (run, [pending]) = self.run_sharing_each(agent, started, [root]);
        (run, pending)
    }

    /// Records a run of `agent` with a copy-on-write share of each of
    /// `roots`, and returns its name and each share's pending directory.
    fn run_sharing_each<const N: usize>(
        &self,
        agent: &str,
        started: u128,
        roots: [&Path; N],
    ) -> (String, [PathBuf; N]) {
        let runs = self.runs();
        let run = runs.create(agent, started).unwrap();
        runs.create_pending(&run.name).unwrap();
        let pending = roots.map(|root| {
            let pending = runs.create_pending_share(&run.name, root).unwrap();
            fs::create_dir(pending.join("tree")).unwrap();
            fs::write(pending.join("records"), "").unwrap();
            pending
        });
        (run.name, pending)
    }

    /// Records a run of `agent` that shares `share`.
    fn run(&self, agent: &str, started: u128) -> (String, PathBuf) {
        self.run_sharing(agent, started, &self.share)
    }
}

/// Puts the agent's copy of `path` in the tree, and records it.
fn write(pending: &Path, path: &str, mode: u32, data: &[u8]) {
    let file = pending.join("tree").join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, data).unwrap();
    record(pending, &format!("FILE \"{path}\" {mode:o}"));
}

/// Writes your copy of `path` in `share`, with mode 644 whatever the umask,
/// so that a mode change shows only where the agent's copy has another mode.
fn yours(share: &Path, path: &str, data: &[u8]) {
    fs::write(share.join(path), data).unwrap();
    fs::set_permissions(share.join(path), fs::Permissions::from_mode(0o644)).unwrap();
}

/// Adds a line to a share's records, in one append, as the share server
/// does.
fn record(pending: &Path, line: &str) {
    use std::io::Write;
    let mut records = fs::OpenOptions::new()
        .append(true)
        .open(pending.join("records"))
        .unwrap();
    records.write_all(format!("{line}\n").as_bytes()).unwrap();
}

/// A record of `kind`, with each name quoted as the share server quotes
/// it, then `rest`.
fn words(kind: &str, names: &[&str], rest: &str) -> String {
    let mut line = kind.as_bytes().to_vec();
    for name in names {
        share::records::quote(&mut line, name.as_bytes());
    }
    line.extend(rest.as_bytes());
    String::from_utf8(line).unwrap()
}

/// The `BASE` line the share server writes for your file at `path`, as it
/// is now.
fn base(share: &Path, path: &str) -> String {
    use std::os::unix::fs::MetadataExt;
    match fs::symlink_metadata(share.join(path)) {
        Err(_) => format!("BASE \"{path}\" none"),
        Ok(m) => format!(
            "BASE \"{path}\" {} {} {}.{:09} {}.{:09}",
            m.ino(),
            m.size(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec()
        ),
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// `git` with no config but its defaults.
fn git() -> Command {
    let mut git = Command::new("git");
    git.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_EXTERNAL_DIFF");
    git
}

/// What `git diff --no-index` prints for the two files, from the first
/// hunk on.
fn git_hunks(dir: &Path, old: &[u8], new: &[u8]) -> Vec<u8> {
    let (a, b) = (dir.join("old"), dir.join("new"));
    fs::write(&a, old).unwrap();
    fs::write(&b, new).unwrap();
    let output = git()
        .args(["diff", "--no-index", "--no-color", "--no-ext-diff"])
        .arg(&a)
        .arg(&b)
        .output()
        .unwrap();
    let text = output.stdout;
    match text.windows(3).position(|window| window == b"\n@@") {
        Some(at) => text[at + 1..].to_vec(),
        None => Vec::new(),
    }
}

/// A small generator, so a failing case is reproduced by its number.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }
}

/// Lines that slide, indent, and repeat, so the cases reach git's
/// heuristics and the places where two diffs are both shortest.
const LINES: [&str; 11] = [
    "a\n",
    "b\n",
    "}\n",
    "\n",
    "fn x() {\n",
    "    c\n",
    "    d\n",
    "\tif y {\n",
    "   \n",
    "\x0c\n",
    "\x0b \n",
];

/// A text of up to `len` lines from `LINES`, and maybe a last line with no
/// newline.
fn text(random: &mut Random, len: usize) -> Vec<u8> {
    let mut text = Vec::new();
    for _ in 0..random.below(len + 1) {
        text.extend(LINES[random.below(LINES.len())].as_bytes());
    }
    if random.below(4) == 0 {
        text.extend(b"end");
    }
    text
}

/// `text` with a few lines removed, added, or replaced.
fn edit(random: &mut Random, text: &[u8], edits: usize) -> Vec<u8> {
    let mut lines: Vec<Vec<u8>> = (text.split_inclusive(|&byte| byte == b'\n'))
        .map(<[u8]>::to_vec)
        .collect();
    for _ in 0..random.below(edits) + 1 {
        let at = random.below(lines.len() + 1);
        let line = LINES[random.below(LINES.len())].as_bytes().to_vec();
        match random.below(3) {
            0 if at < lines.len() => drop(lines.remove(at)),
            1 => lines.insert(at, line),
            _ if at < lines.len() => lines[at] = line,
            _ => {}
        }
    }
    // Only the last line may lack its newline.
    let last = lines.len().saturating_sub(1);
    for line in &mut lines[..last] {
        if !line.ends_with(b"\n") {
            line.push(b'\n');
        }
    }
    lines.concat()
}

fn same_as_git(dir: &Path, case: usize, old: &[u8], new: &[u8]) {
    let ours = ap::unified::hunks(old, new);
    let theirs = git_hunks(dir, old, new);
    assert!(
        ours == theirs,
        "case {case} differs from git\nold: {:?}\nnew: {:?}\nours:\n{}\ngit's:\n{}",
        String::from_utf8_lossy(old),
        String::from_utf8_lossy(new),
        String::from_utf8_lossy(&ours),
        String::from_utf8_lossy(&theirs),
    );
}

// spec(SHARE): It prints a unified diff of each changed text file against your file as it is now, in the form `git diff` prints.
#[test]
fn hunks_are_the_ones_git_prints() {
    let scratch = Scratch::new("oracle");
    let mut random = Random(0x5eed_0fa9);
    for case in 0..1500 {
        let old = text(&mut random, 30);
        let new = match random.below(8) {
            0 => text(&mut random, 30),
            _ => edit(&mut random, &old, 4),
        };
        same_as_git(&scratch.root, case, &old, &new);
    }
}

/// Large texts with unique lines and moved ones, where git gives up on the
/// shortest diff past a cost, and takes a long run of matching lines as a
/// good place to split.
#[test]
fn hunks_of_large_files_are_the_ones_git_prints() {
    let scratch = Scratch::new("oracle-large");
    let mut random = Random(0x0b16_f11e);
    for (case, lines) in [(0, 9_000), (1, 20_000), (2, 150_000)] {
        let old: Vec<Vec<u8>> = (0..lines)
            .map(|i| match random.below(3) {
                0 => LINES[random.below(LINES.len())].as_bytes().to_vec(),
                _ => format!("line {i}\n").into_bytes(),
            })
            .collect();
        let mut new = old.clone();
        for _ in 0..lines / 25 {
            let at = random.below(new.len());
            let moved = old[random.below(old.len())].clone();
            match random.below(2) {
                0 => new.insert(at, moved),
                _ => new[at] = moved,
            }
        }
        same_as_git(&scratch.root, case, &old.concat(), &new.concat());
    }
    // One line near the top names every hunk after it, and none before it.
    // It is the first line of a hunk, where the next search ends.
    let old: Vec<Vec<u8>> = (0..20_000)
        .map(|i| match i {
            47 => b"name,count\n".to_vec(),
            _ => format!("{i},1\n").into_bytes(),
        })
        .collect();
    let mut new = old.clone();
    for line in new.iter_mut().skip(10).step_by(40) {
        *line = b"0,2\n".to_vec();
    }
    same_as_git(&scratch.root, 3, &old.concat(), &new.concat());
}

// spec(SHARE): `ap diff <agent | run>` shows what changed, during a run or after it.
// spec(SHARE): It uses no pager and no color.
#[test]
fn diff_shows_changed_added_and_deleted_text_files() {
    let scratch = Scratch::new("text");
    let old = "fn main() {\n    one();\n    two();\n    three();\n}\n";
    let new = "fn main() {\n    one();\n    2();\n    three();\n}\n";
    fs::create_dir(scratch.share.join("src")).unwrap();
    yours(&scratch.share, "src/main.rs", old.as_bytes());
    yours(&scratch.share, "gone.txt", b"bye\n");
    yours(&scratch.share, "same.txt", b"same\n");
    let (run, pending) = scratch.run("notes", 1);
    record(&pending, &base(&scratch.share, "src/main.rs"));
    write(&pending, "src/main.rs", 0o644, new.as_bytes());
    record(&pending, &base(&scratch.share, "new.txt"));
    write(&pending, "new.txt", 0o644, b"hello\n");
    record(&pending, &base(&scratch.share, "gone.txt"));
    record(&pending, "DELETE \"gone.txt\"");
    // Written again, with the same bytes, it hasn't changed.
    record(&pending, &base(&scratch.share, "same.txt"));
    write(&pending, "same.txt", 0o644, b"same\n");
    // A run that is active shows its changes too.
    let _held = scratch.runs().hold(&run).unwrap();

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    let hunks = git_hunks(&scratch.root, old.as_bytes(), new.as_bytes());
    let expected = format!(
        concat!(
            "diff --git a/gone.txt b/gone.txt\n",
            "deleted file mode 100644\n",
            "--- a/gone.txt\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-bye\n",
            "diff --git a/new.txt b/new.txt\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/new.txt\n",
            "@@ -0,0 +1 @@\n",
            "+hello\n",
            "diff --git a/src/main.rs b/src/main.rs\n",
            "--- a/src/main.rs\n",
            "+++ b/src/main.rs\n",
            "{}",
        ),
        String::from_utf8(hunks).unwrap()
    );
    assert_eq!(stdout(&output), expected);
    // `git apply` takes it, and makes your files the agent's.
    let copy = scratch.root.join("copy");
    fs::create_dir_all(copy.join("src")).unwrap();
    fs::write(copy.join("src/main.rs"), old).unwrap();
    fs::write(copy.join("gone.txt"), "bye\n").unwrap();
    // Its own repository, so `git apply` takes paths from here, not from the
    // one this test runs in.
    let init = git().args(["init", "-q"]).current_dir(&copy).status();
    assert!(init.unwrap().success());
    let mut apply = git()
        .args(["apply", "-"])
        .current_dir(&copy)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    apply
        .stdin
        .take()
        .unwrap()
        .write_all(&output.stdout)
        .unwrap();
    assert!(apply.wait().unwrap().success());
    assert_eq!(fs::read_to_string(copy.join("src/main.rs")).unwrap(), new);
    assert_eq!(fs::read_to_string(copy.join("new.txt")).unwrap(), "hello\n");
    assert!(!copy.join("gone.txt").exists());
    // Your files are as they were.
    let yours = fs::read_to_string(scratch.share.join("src/main.rs")).unwrap();
    assert_eq!(yours, old);
}

// spec(SHARE): A binary file, a mode change, and a symlink each get one line instead.
#[test]
fn a_binary_file_a_mode_change_and_a_symlink_each_get_one_line() {
    let scratch = Scratch::new("lines");
    yours(&scratch.share, "logo.png", b"\x89PNG\0one");
    yours(&scratch.share, "run.sh", b"#!/bin/sh\n");
    symlink("old-target", scratch.share.join("old-link")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "logo.png", 0o644, b"\x89PNG\0two");
    write(&pending, "run.sh", 0o755, b"#!/bin/sh\n");
    fs::create_dir_all(pending.join("tree")).unwrap();
    fs::write(pending.join("tree/latest"), "").unwrap();
    record(&pending, "SYMLINK \"latest\" \"build/out\"");
    record(&pending, "DELETE \"old-link\"");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "symlink latest -> build/out\n",
            "Binary files a/logo.png and b/logo.png differ\n",
            "delete symlink old-link\n",
            "mode change 100644 => 100755 run.sh\n",
        )
    );
}

// spec(SHARE): A file of yours that is special, or that you can't read, gets one line that says so when the agent changed, removed, or replaced it, before all that the agent has there.
#[test]
fn a_special_file_of_yours_that_apply_would_remove_gets_one_line() {
    use std::os::unix::fs::FileTypeExt;
    let scratch = Scratch::new("special");
    fs::create_dir(scratch.share.join("run")).unwrap();
    let names = ["pipe", "run/dev.sock", "to-dir", "to-file", "to-link"];
    for name in names {
        let path = scratch.share.join(name);
        match name {
            "run/dev.sock" => {
                #[cfg(target_os = "linux")]
                {
                    let cpath = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
                    // SAFETY: `cpath` is NUL-terminated, and outlives the call.
                    let made = unsafe { libc::mknod(cpath.as_ptr(), libc::S_IFSOCK | 0o600, 0) };
                    assert_eq!(made, 0);
                }
                #[cfg(target_os = "macos")]
                {
                    // macOS `mknod` rejects `S_IFSOCK`, and `SUN_LEN` is 104
                    // bytes, so bind through a short symlink in `/tmp`.
                    let link = PathBuf::from(format!("/tmp/ap-diff-sock-{}", std::process::id()));
                    let _ = fs::remove_file(&link);
                    symlink(path.parent().unwrap(), &link).unwrap();
                    let bound = std::os::unix::net::UnixListener::bind(
                        link.join(path.file_name().unwrap()),
                    );
                    let _ = fs::remove_file(&link);
                    drop(bound.unwrap());
                }
            }
            _ => common::mkfifo(&path),
        }
    }
    let (run, pending) = scratch.run("notes", 1);
    for name in names.into_iter().chain(["run"]) {
        record(&pending, &base(&scratch.share, name));
        record(&pending, &format!("DELETE \"{name}\""));
    }
    fs::create_dir(pending.join("tree/to-dir")).unwrap();
    record(&pending, "DIR \"to-dir\" 755 opaque");
    write(&pending, "to-file", 0o644, b"");
    fs::write(pending.join("tree/to-link"), "").unwrap();
    record(&pending, "SYMLINK \"to-link\" \"to-file\"");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "delete special file pipe\n",
            "delete special file run/dev.sock\n",
            "delete special file to-dir\n",
            "delete special file to-file\n",
            "diff --git a/to-file b/to-file\n",
            "new file mode 100644\n",
            "delete special file to-link\n",
            "symlink to-link -> to-file\n",
        )
    );
    // Each one it names is one that `ap apply` removes.
    let output = scratch.ap(&["apply", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    for name in names {
        let left = fs::symlink_metadata(scratch.share.join(name)).map(|m| m.file_type());
        assert!(
            !left.is_ok_and(|kind| kind.is_fifo() || kind.is_socket()),
            "{name}"
        );
    }
}

/// The rest of the run's changes show too, and so does all that the agent
/// put in place of a file you can't read.
// spec(SHARE): A file of yours that is special, or that you can't read, gets one line that says so when the agent changed, removed, or replaced it, before all that the agent has there.
// spec(SHARE): If you can read a file of yours larger than 512 MiB, `ap diff` shows it as a binary file.
// spec(SHARE): A mode change line shows any change to a file's permission bits.
#[test]
fn a_file_of_yours_you_can_t_read_gets_one_line() {
    let scratch = Scratch::new("yours-unreadable");
    let share = &scratch.share;
    let names = [
        "locked",
        "to-dir",
        "to-file",
        "to-link",
        "to-same-mode",
        "too-large",
    ];
    for name in names {
        yours(share, name, b"secret\n");
        if name == "too-large" {
            let file = fs::OpenOptions::new().write(true).open(share.join(name));
            file.unwrap().set_len((512 << 20) + 1).unwrap();
        }
        fs::set_permissions(share.join(name), fs::Permissions::from_mode(0o000)).unwrap();
    }
    let (run, pending) = scratch.run("notes", 1);
    for name in names {
        record(&pending, &base(share, name));
        record(&pending, &format!("DELETE \"{name}\""));
    }
    write(&pending, "other", 0o644, b"new\n");
    fs::create_dir(pending.join("tree/to-dir")).unwrap();
    record(&pending, "DIR \"to-dir\" 755 opaque");
    write(&pending, "to-file", 0o644, b"new\n");
    fs::write(pending.join("tree/to-link"), "").unwrap();
    record(&pending, "SYMLINK \"to-link\" \"other\"");
    write(&pending, "to-same-mode", 0o000, b"");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    assert_eq!(
        stdout(&output),
        concat!(
            "delete unreadable file locked\n",
            "diff --git a/other b/other\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/other\n",
            "@@ -0,0 +1 @@\n",
            "+new\n",
            "delete unreadable file to-dir\n",
            "delete unreadable file to-file\n",
            "mode change 100000 => 100644 to-file\n",
            "diff --git a/to-file b/to-file\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/to-file\n",
            "@@ -0,0 +1 @@\n",
            "+new\n",
            "delete unreadable file to-link\n",
            "symlink to-link -> other\n",
            "delete unreadable file to-same-mode\n",
            "diff --git a/to-same-mode b/to-same-mode\n",
            "new file mode 100644\n",
            "delete unreadable file too-large\n",
        )
    );
}

// spec(SHARE): So does a file that `ap apply` would skip, other than a git-ignored one, and the line says why.
// spec(SHARE): Git-ignored files are neither shown nor applied.
// spec(SHARE): `ap diff` and `ap apply` report how many files they skipped, and why.
#[test]
fn a_file_apply_would_skip_gets_a_line_that_says_why() {
    let scratch = Scratch::new("skipped");
    fs::write(scratch.share.join(".gitignore"), "*.log\nbuild/\n").unwrap();
    fs::write(scratch.share.join("mine.txt"), "mine\n").unwrap();
    fs::write(scratch.share.join("old.log"), "old\n").unwrap();
    fs::create_dir_all(scratch.share.join("vendor/lib/.git")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    // You change your file after the agent first wrote it.
    record(&pending, &base(&scratch.share, "mine.txt"));
    write(&pending, "mine.txt", 0o644, b"the agent's\n");
    fs::write(scratch.share.join("mine.txt"), "yours, again\n").unwrap();
    write(
        &pending,
        "vendor/lib/.git/HEAD",
        0o644,
        b"ref: refs/heads/main\n",
    );
    write(&pending, "vendor/lib/.GIT/config", 0o644, b"[core]\n");
    write(&pending, "bare/HEAD", 0o644, b"ref: refs/heads/main\n");
    write(&pending, "bare/commondir", 0o644, b"..\n");
    fs::write(pending.join("tree/pipe"), "").unwrap();
    record(&pending, "FIFO \"pipe\" 644");
    fs::write(pending.join("tree/escape"), "").unwrap();
    record(&pending, "SYMLINK \"escape\" \"../../etc/passwd\"");
    write(&pending, "out.log", 0o644, b"log\n");
    write(&pending, "build/a.o", 0o644, b"\0");
    record(&pending, "DELETE \"old.log\"");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped bare/HEAD: it is in a bare repository\n",
            "skipped bare/commondir: it is in a bare repository\n",
            "skipped escape: it is a symlink whose target leaves the share\n",
            "skipped mine.txt: it changed on your side after the agent first changed it\n",
            "skipped pipe: it is a fifo, and special files are never applied\n",
            "skipped vendor/lib/.GIT/config: it is under .git\n",
            "skipped vendor/lib/.git/HEAD: it is under .git\n",
            "skipped 3 git-ignored files\n",
        )
    );
}

#[test]
fn a_repository_s_own_git_directory_isn_t_shown_as_files() {
    let scratch = Scratch::new("repository");
    fs::create_dir(scratch.share.join(".git")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, ".git/refs/heads/main", 0o644, b"0000\n");
    write(&pending, "README", 0o644, b"hi\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "branch ap/notes/{run} would carry 0 commits\ndiff --git a/README b/README\nnew file mode 100644\n--- /dev/null\n+++ b/README\n@@ -0,0 +1 @@\n+hi\n"
        )
    );
}

// spec(SHARE): For a share whose root holds a `.git` directory, the first line says how many commits the branch would carry.
// spec(SHARE): It counts the commits the agent's `HEAD` reaches that your repository doesn't have.
// spec(SHARE): When `ap` reads git state that an agent wrote, here or in a persisted repository, it reads refs, objects, the index, and ignore files with its own code.
#[test]
fn the_first_line_says_how_many_commits_the_branch_would_carry() {
    let scratch = Scratch::new("commits");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    repo::commit(share, "README", "hello\n", "start");
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    let guest = scratch.root.join("guest");
    repo::guest(share, &guest);
    // A `PATH` with nothing in it, so there is no `git` to run.
    let empty = scratch.root.join("empty");
    fs::create_dir(&empty).unwrap();
    let counts = |expected: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_ap"))
            .args(["diff", &run])
            .env_clear()
            .env("HOME", &scratch.home)
            .env("PATH", &empty)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let shown = stdout(&output);
        let first = shown.lines().next().unwrap_or_default().to_owned();
        assert_eq!(
            first,
            format!("branch ap/notes/{run} would carry {expected}")
        );
        shown
    };
    counts("0 commits");
    repo::commit(&guest, "a", "a\n", "one");
    repo::land(&guest, share, &pending);
    counts("1 commit");
    repo::commit(&guest, "b", "b\n", "two");
    repo::run(&guest, &["repack", "-q", "-d"]);
    repo::commit(&guest, "c", "c\n", "three");
    repo::land(&guest, share, &pending);
    write(&pending, "c", 0o644, b"c\n");
    let shown = counts("3 commits");
    let expected = repo::run(
        &guest,
        &["rev-list", "--count", "HEAD", "--not", "main@{u}"],
    );
    assert_eq!(expected, "3");
    assert!(shown.ends_with("+++ b/c\n@@ -0,0 +1 @@\n+c\n"), "{shown}");
}

/// From #3887: the agent's `HEAD` names a branch with a name too long for your
/// host, so no file can hold it, or with a path too long to open in one call,
/// and no file there. The branch has no commit yet. Then a file there names a
/// commit, which counts.
// spec(SHARE): It counts the commits the agent's `HEAD` reaches that your repository doesn't have.
#[test]
fn a_head_that_names_a_branch_too_long_for_your_host_counts_the_commits_there() {
    let scratch = Scratch::new("long-head");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    repo::commit(share, "README", "hello\n", "start");
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    let guest = scratch.root.join("guest");
    repo::guest(share, &guest);
    let commit = repo::commit(&guest, "a", "a\n", "one");
    repo::land(&guest, share, &pending);
    write(&pending, "a", 0o644, b"a\n");
    let diff = |branch: &str| {
        let head = format!("ref: refs/heads/{branch}\n");
        write(&pending, ".git/HEAD", 0o644, head.as_bytes());
        scratch.ap(&["diff", &run])
    };
    let deep = vec!["b".repeat(200); 21].join("/");

    let long = diff(&"b".repeat(300));
    let missing = diff(&deep);
    let heads = pending.join("tree/.git/refs/heads");
    common::write_deep(&heads, &deep, format!("{commit}\n").as_bytes());
    record(&pending, &format!("FILE \".git/refs/heads/{deep}\" 644"));
    let there = diff(&deep);

    for (output, commits) in [
        (long, "0 commits"),
        (missing, "0 commits"),
        (there, "1 commit"),
    ] {
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(
            stdout(&output),
            format!(
                "branch ap/notes/{run} would carry {commits}\n\
                 diff --git a/a b/a\nnew file mode 100644\n\
                 --- /dev/null\n+++ b/a\n@@ -0,0 +1 @@\n+a\n"
            )
        );
    }
}

/// From #1878: your home is a symlink, so the path of the store goes through
/// one.
// spec(SHARE): For a share whose root holds a `.git` directory, the first line says how many commits the branch would carry.
#[test]
fn the_first_line_counts_commits_when_the_store_is_reached_through_a_symlink() {
    let mut scratch = Scratch::new("store-symlink");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    repo::commit(share, "README", "hello\n", "start");
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    let guest = scratch.root.join("guest");
    repo::guest(share, &guest);
    repo::commit(&guest, "a", "a\n", "one");
    repo::land(&guest, share, &pending);
    let home = scratch.root.join("link");
    symlink(&scratch.home, &home).unwrap();
    scratch.home = home;

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!("branch ap/notes/{run} would carry 1 commit\n")
    );
}

/// A file the agent wrote in place of a directory its `HEAD` holds with a
/// git-ignored file in it, which `ap apply` skips, gets a line instead of
/// a diff. The file it deleted beside the ignored one is shown deleted, as
/// it is from the last commit.
// spec(SHARE): So does a file that `ap apply` would skip, other than a git-ignored one, and the line says why.
#[test]
fn a_file_in_place_of_a_directory_with_an_ignored_file_gets_a_line() {
    let scratch = Scratch::new("file-for-ignored");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    fs::write(share.join(".gitignore"), "*.log\n").unwrap();
    fs::create_dir(share.join("logs")).unwrap();
    for file in ["logs/debug.log", "logs/README"] {
        fs::write(share.join(file), "noise\n").unwrap();
        repo::run(share, &["add", "-f", file]);
    }
    repo::run(share, &["commit", "-q", "-m", "logs"]);
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    for path in ["logs/debug.log", "logs/README", "logs"] {
        record(&pending, &base(share, path));
        record(&pending, &format!("DELETE \"{path}\""));
    }
    write(&pending, "logs", 0o644, b"one file\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "branch ap/notes/{run} would carry 0 commits\n\
             skipped logs: it would replace a directory that holds a git-ignored file\n\
             diff --git a/logs/README b/logs/README\n\
             deleted file mode 100644\n\
             --- a/logs/README\n\
             +++ /dev/null\n\
             @@ -1 +0,0 @@\n\
             -noise\n\
             skipped 1 git-ignored file\n"
        )
    );
}

/// From #3420: a file that the agent changed in the submodule `lib`, and
/// each git directory of a submodule that it wrote an object in, gets a line
/// that says it is skipped. One where it wrote only an index, or a branch
/// named `objects/ab/c`, gets none. The files of `gone`, which the agent
/// deleted, show as deleted.
// spec(SHARE): Where the agent's `HEAD` holds a submodule, and a directory is in its place in the share, `ap diff` and `ap apply` skip each file the agent changed in that directory, and say why, because a branch holds only a submodule's commit.
// spec(SHARE): Where the agent wrote an object, such as a commit, in a submodule's git directory beneath `.git/modules`, `ap diff` and `ap apply` skip that directory, and say why.
// spec(SHARE): So does a file that `ap apply` would skip, other than a git-ignored one, and the line says why.
#[test]
fn what_the_agent_changed_in_a_submodule_gets_a_line() {
    let scratch = Scratch::new("submodule");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    let start = repo::commit(share, "README", "hello\n", "start");
    for path in ["lib", "gone"] {
        let gitlink = format!("160000,{start},{path}");
        repo::run(share, &["update-index", "--add", "--cacheinfo", &gitlink]);
        fs::create_dir(share.join(path)).unwrap();
        fs::write(share.join(path).join("a.c"), "yours\n").unwrap();
    }
    repo::run(share, &["commit", "-q", "-m", "submodules"]);
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    record(&pending, &base(share, "lib/a.c"));
    write(&pending, "lib/a.c", 0o644, b"the agent's\n");
    for path in ["gone/a.c", "gone"] {
        record(&pending, &base(share, path));
        record(&pending, &format!("DELETE \"{path}\""));
    }
    let object = format!("ab/{}", "c".repeat(38));
    for path in [
        &format!("lib/objects/{object}"),
        "lib/modules/deep/objects/pack/pack-1.pack",
        "other/index",
        "other/refs/heads/objects/ab/c",
    ] {
        write(&pending, &format!(".git/modules/{path}"), 0o644, b"x");
    }

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "branch ap/notes/{run} would carry 0 commits\n\
             skipped .git/modules/lib: a submodule's commits are never applied\n\
             skipped .git/modules/lib/modules/deep: a submodule's commits are never applied\n\
             diff --git a/gone/a.c b/gone/a.c\n\
             deleted file mode 100644\n\
             --- a/gone/a.c\n\
             +++ /dev/null\n\
             @@ -1 +0,0 @@\n\
             -yours\n\
             skipped lib/a.c: it is in a submodule\n"
        )
    );
}

/// A commit of yours that the agent's history names, whose tree `ap diff`
/// can't read, because the agent wrote other contents under its name, is
/// history that can't be read, said on the first line.
// spec(SHARE): If `ap` can't read the agent's history, the line says why instead.
#[test]
fn a_tree_that_can_t_be_read_is_said_on_the_first_line() {
    let scratch = Scratch::new("tree-unread");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    let start = repo::commit(share, "README", "hello\n", "start");
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    let other = scratch.root.join("other");
    repo::run(&scratch.root, &["init", "-q", "other"]);
    let mut hash = repo::git(&other);
    hash.args(["hash-object", "-w", "--stdin"]);
    let mut child = (hash.stdin(Stdio::piped()).stdout(Stdio::piped()))
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), b"other\n").unwrap();
    let blob = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    let loose = |id: &str| format!("objects/{}/{}", &id[..2], &id[2..]);
    let data = fs::read(other.join(".git").join(loose(blob.trim()))).unwrap();
    write(&pending, &format!(".git/{}", loose(&start)), 0o444, &data);
    write(&pending, "notes", 0o644, b"notes\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let shown = stdout(&output);
    let first = shown.lines().next().unwrap();
    assert_eq!(
        first,
        format!(
            "branch ap/notes/{run}: its commits can't be counted: the agent's object {start} doesn't hold what its name says"
        )
    );
}

/// A history `ap` can't read, such as one whose object format isn't
/// SHA-1, still shows the agent's files.
// spec(SHARE): If `ap` can't read the agent's history, the line says why instead.
#[test]
fn a_history_that_can_t_be_read_still_shows_the_files() {
    let scratch = Scratch::new("sha256");
    let share = &scratch.share;
    repo::run(share, &["init", "-q", "--object-format=sha256"]);
    repo::commit(share, "README", "hello\n", "start");
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    let guest = scratch.root.join("guest");
    repo::guest(share, &guest);
    repo::commit(&guest, "a", "a\n", "one");
    repo::land(&guest, share, &pending);
    write(&pending, "a", 0o644, b"a\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let shown = stdout(&output);
    let first = shown.lines().next().unwrap();
    let expected = format!("branch ap/notes/{run}: its commits can't be counted: ");
    assert!(first.starts_with(&expected), "{shown}");
    assert!(shown.ends_with("+++ b/a\n@@ -0,0 +1 @@\n+a\n"), "{shown}");
}

/// From #1845: the agent leaves 100 packs that hold nothing, and a `HEAD`
/// that names a commit none of them has, and `ap diff` may have 64 files
/// open. It still looks in each pack, says why on the first line, and shows
/// the agent's files.
// spec(SHARE): If `ap` can't read the agent's history, the line says why instead.
#[test]
fn a_history_in_more_packs_than_can_be_open_still_shows_the_files() {
    let scratch = Scratch::new("many-packs");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    repo::commit(share, "README", "hello\n", "start");
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    plant::plant_pack(&scratch.root, &[]);
    let planted = scratch.root.join(".git/objects/pack/pack-planted");
    let pack = fs::read(planted.with_extension("pack")).unwrap();
    let index = fs::read(planted.with_extension("idx")).unwrap();
    for n in 0..100 {
        let path = format!(".git/objects/pack/pack-{n:040x}");
        write(&pending, &format!("{path}.pack"), 0o444, &pack);
        write(&pending, &format!("{path}.idx"), 0o444, &index);
    }
    let missing = "1".repeat(40);
    let head = format!("{missing}\n");
    write(&pending, ".git/HEAD", 0o644, head.as_bytes());
    write(&pending, "a", 0o644, b"a\n");

    let mut command = scratch.command(&["diff", &run]);
    repo::limit_files(&mut command, 64);
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let shown = stdout(&output);
    let first = shown.lines().next().unwrap();
    assert_eq!(
        first,
        format!(
            "branch ap/notes/{run}: its commits can't be counted: the agent's history is missing object {missing}"
        )
    );
    assert!(shown.ends_with("+++ b/a\n@@ -0,0 +1 @@\n+a\n"), "{shown}");
}

/// The first line `ap diff` prints, within 20 seconds of CPU time, once the
/// agent's git has run `commit` on a clone of your repository, `landed` has
/// changed the share's pending directory once the agent's `.git` is in it,
/// and the agent has deleted `deleted`, and written a file at `written`.
fn first_line(
    name: &str,
    commit: impl Fn(&Path),
    landed: impl Fn(&Path),
    deleted: &str,
    written: Option<&str>,
) -> String {
    first_line_in(name, &[], commit, landed, deleted, written)
}

/// The same, in a repository made with the arguments `init`.
fn first_line_in(
    name: &str,
    init: &[&str],
    commit: impl Fn(&Path),
    landed: impl Fn(&Path),
    deleted: &str,
    written: Option<&str>,
) -> String {
    let scratch = Scratch::new(name);
    let share = &scratch.share;
    repo::run(share, &[&["init", "-q"], init].concat());
    repo::commit(share, "README", "hello\n", "start");
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    let guest = scratch.root.join("guest");
    repo::guest(share, &guest);
    commit(&guest);
    repo::land(&guest, share, &pending);
    landed(&pending);
    record(&pending, &format!("DELETE \"{deleted}\""));
    if let Some(written) = written {
        write(&pending, written, 0o644, b"a file\n");
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_ap"));
    command
        .args(["diff", &run])
        .current_dir(&scratch.root)
        .env_clear()
        .env("HOME", &scratch.home)
        .stdin(Stdio::null());
    repo::limit_cpu(&mut command, 20);
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let shown = stdout(&output);
    let first = shown.lines().next().unwrap();
    first.replace(&run, "<run>")
}

/// From #714: the agent's `HEAD` holds `big`, whose 41 trees each name the
/// one below twice, so that it holds 2^40 files, `wide`, which holds about
/// 7 million files of 12 bytes, a file 1024 bytes long beneath `deep`, or
/// one a byte longer beneath `deep1`. Beneath a directory the agent
/// replaced with a file, or only deleted, `ap diff` reads at most 64 MiB of
/// paths, at most a million, and none longer than 1024 bytes, then says why
/// on the first line, within a fixed time.
// spec(SHARE): `ap diff` reads the tree of the agent's `HEAD` in each directory that holds a path the agent changed, and beneath each directory the agent deleted or replaced with a file or symlink.
// spec(SHARE): | The paths in the tree of `HEAD`, each time it is read | A million paths, 64 MiB of paths in all, and 1024 bytes for each path |
// spec(SHARE): Past any of these limits, or at an entry in the tree of `HEAD` whose name is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why, and `ap apply` refuses the branch import, says why, and everything stays pending.
#[test]
fn a_head_with_too_many_paths_beneath_what_the_agent_replaced_is_said_first() {
    let cases = [
        (
            "big",
            vec![true; 40],
            true,
            "more than the 64 MiB of paths that `ap` reads",
        ),
        // From #1232.
        (
            "big",
            vec![true; 40],
            false,
            "more than the 64 MiB of paths that `ap` reads",
        ),
        (
            "wide",
            Vec::new(),
            true,
            "more than the million paths that `ap` reads",
        ),
        ("deep", vec![false; 509], true, ""),
        (
            "deep1",
            vec![false; 509],
            true,
            "a path longer than the 1024 bytes that `ap` reads",
        ),
    ];
    for (name, twice, replaced, why) in cases {
        let commit = |guest: &Path| match name {
            "wide" => repo::commit_wide(guest, name, &[60, 60, 60, 32]),
            _ => repo::commit_stacked(guest, name, twice.iter().copied()),
        };
        let first = first_line(
            &format!("too-many-{name}-{replaced}"),
            commit,
            |_| (),
            name,
            replaced.then_some(name),
        );
        let expected = match why {
            "" => "branch ap/notes/<run> would carry 1 commit".to_owned(),
            why => format!(
                "branch ap/notes/<run>: its commits can't be counted: the agent's HEAD holds {why}"
            ),
        };
        assert_eq!(first, expected, "{name}, replaced {replaced}");
    }
}

/// From #1232, from review: the agent's `HEAD` holds `long`, a directory
/// that names a file 1100 bytes long, past what `ap diff` reads. The agent
/// changed only the mode of `long`, so `ap diff` reads nothing in it.
// spec(SHARE): `ap diff` reads the tree of the agent's `HEAD` in each directory that holds a path the agent changed, and beneath each directory the agent deleted or replaced with a file or symlink.
#[test]
fn a_head_in_a_directory_whose_mode_the_agent_changed_is_not_read() {
    let commit = |guest: &Path| {
        let readme = repo::run(guest, &["rev-parse", "HEAD:README"]);
        let long = format!("100644 blob {readme}\t{}\n", "n".repeat(1100));
        let long = repo::run_with(guest, &["mktree"], long.as_bytes());
        let listing = repo::run(guest, &["ls-tree", "HEAD"]);
        let root = format!("{listing}\n040000 tree {long}\tlong\n");
        let root = repo::run_with(guest, &["mktree"], root.as_bytes());
        let commit = repo::run(guest, &["commit-tree", &root, "-p", "HEAD", "-m", "long"]);
        repo::run(guest, &["update-ref", "HEAD", &commit]);
    };
    let first = first_line(
        "long-mode",
        commit,
        |pending| record(pending, "DIR \"long\" 700"),
        "README",
        None,
    );
    assert_eq!(first, "branch ap/notes/<run> would carry 1 commit");
}

/// From #714: the root of the agent's `HEAD` holds a tree entry with no
/// name, which `git fsck --strict` refuses, and `ap diff` says why on the
/// first line.
// spec(SHARE): `ap diff` reads the tree of the agent's `HEAD` in each directory that holds a path the agent changed, and beneath each directory the agent deleted or replaced with a file or symlink.
// spec(SHARE): Past any of these limits, or at an entry in the tree of `HEAD` whose name is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why, and `ap apply` refuses the branch import, says why, and everything stays pending.
#[test]
fn a_head_with_a_name_git_refuses_is_said_first() {
    let commit = |guest: &Path| repo::commit_named(guest, b"");
    let first = first_line("named-empty", commit, |_| (), "gone", Some("notes"));
    assert_eq!(
        first,
        "branch ap/notes/<run>: its commits can't be counted: the agent's HEAD holds a tree entry with a name that git refuses"
    );
}

/// From #694: the agent commits `big`, a byte more than 512 MiB of zeros,
/// which its git compresses to about half a MiB, loose or packed. `ap diff`
/// says why on the first line, before it inflates, within a fixed time.
// spec(SHARE): | Each object, each pack index, `HEAD`, each loose ref, `packed-refs`, and the list of the tables in the reftable | 512 MiB each; nothing of a larger file, and only the start of a larger object |
// spec(SHARE): Past any of these limits, or at an entry in the tree of `HEAD` whose name is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why, and `ap apply` refuses the branch import, says why, and everything stays pending.
#[test]
fn an_object_larger_than_the_limit_is_said_first() {
    for loose in [true, false] {
        let blob = std::cell::RefCell::new(String::new());
        let commit = |guest: &Path| {
            *blob.borrow_mut() = repo::commit_zeros(guest, "big", (512 << 20) + 1, loose);
        };
        let first = first_line(&format!("too-large-{loose}"), commit, |_| (), "gone", None);
        let blob = blob.borrow();
        let why = match loose {
            true => format!("{blob} is larger than the limit"),
            false => "has an entry at 12 larger than the limit".to_owned(),
        };
        let expected = "branch ap/notes/<run>: its commits can't be counted: ";
        assert!(first.starts_with(expected), "{first}");
        assert!(first.ends_with(&why), "{first}");
    }
}

/// From #1846: the agent's pack is less than 128 KiB, and holds an object
/// at the end of a chain of 128 deltas that each make 512 MiB, so that to
/// read it is to make 64 GiB, and to read the deltas. The agent's `HEAD`
/// names it as a blob, or it has the name of your commit, which the walk of
/// the history skips, and the read of the tree of `HEAD` doesn't. `ap diff`
/// says why on the first line, and `ap apply` refuses the import, each
/// within a fixed time.
// spec(SHARE): | All the objects read to walk the history of `HEAD`, and then all those read for its tree | 64 GiB for each of the two |
// spec(SHARE): Past any of these limits, or at an entry in the tree of `HEAD` whose name is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why, and `ap apply` refuses the branch import, says why, and everything stays pending.
#[test]
fn a_long_chain_of_large_deltas_is_said_first() {
    for blob in [true, false] {
        let scratch = Scratch::new(&format!("long-chain-{blob}"));
        let share = &scratch.share;
        repo::run(share, &["init", "-q"]);
        let start = repo::commit(share, "README", "hello\n", "start");
        let (run, pending) = scratch.run("notes", 1);
        repo::capture(share, &pending);
        let tip = match blob {
            true => "1".repeat(40),
            false => start,
        };
        if blob {
            let guest = scratch.root.join("guest");
            repo::guest(share, &guest);
            let root = format!("100644 blob {tip}\tbig\n");
            let root = repo::run_with(&guest, &["mktree", "--missing"], root.as_bytes());
            let commit = repo::run(&guest, &["commit-tree", &root, "-p", "HEAD", "-m", "big"]);
            repo::run(&guest, &["update-ref", "HEAD", &commit]);
            repo::land(&guest, share, &pending);
        }
        let tip = git::Id::from_hex(&tip).unwrap();
        plant::plant_pack(&scratch.root, &plant::chain(tip, 128));
        for file in ["pack-planted.pack", "pack-planted.idx"] {
            let path = format!(".git/objects/pack/{file}");
            let data = fs::read(scratch.root.join(&path)).unwrap();
            assert!(data.len() < 128 << 10);
            write(&pending, &path, 0o444, &data);
        }

        let limited = |args: &[&str]| {
            let mut command = scratch.command(args);
            repo::limit_cpu(command.env("PATH", std::env::var_os("PATH").unwrap()), 20);
            command.output().unwrap()
        };
        let why = "the objects take more than the limit in all to read";
        let output = limited(&["diff", &run]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let shown = stdout(&output);
        let first = shown.lines().next().unwrap();
        let expected = format!("branch ap/notes/{run}: its commits can't be counted: ");
        assert!(first.starts_with(&expected), "{first}");
        assert!(first.ends_with(why), "{first}");

        let output = limited(&["apply", &run]);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        let expected = format!("{why}, so everything stays pending");
        assert!(stderr(&output).contains(&expected), "{}", stderr(&output));
        assert!(pending.join("records").exists());
    }
}

/// From #1844: the agent's pack is a few KiB, and holds 40 trees of 2.5 MiB
/// that each name your `README` 109,200 times, and then the next tree.
/// `ap diff` counts the commits within a fixed memory, which holds the
/// largest of the trees, and not every entry of them all.
#[test]
fn commits_whose_nested_trees_name_one_file_many_times_are_counted() {
    let scratch = Scratch::new("nested");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    repo::commit(share, "README", "hello\n", "start");
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    let guest = scratch.root.join("guest");
    repo::guest(share, &guest);
    let readme = repo::run(&guest, &["rev-parse", "HEAD:README"]);
    repo::commit_nested(&guest, "nested", 40, 40, &readme);
    repo::land(&guest, share, &pending);

    let mut command = scratch.command(&["diff", &run]);
    repo::limit_cpu(&mut command, 600);
    #[cfg(target_os = "linux")]
    repo::limit_memory(&mut command, 128 << 20);
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let expected = format!("branch ap/notes/{run} would carry 1 commit\n");
    assert_eq!(stdout(&output), expected);
}

/// From #832: the agent's `HEAD`, once its git checked out a new branch,
/// its `refs/heads/main`, a loose ref, or its `packed-refs`, once its git
/// packed its refs, is a byte more than 512 MiB long, or 10 GiB, which
/// costs almost nothing as a sparse file. `ap diff` says why on the first
/// line, before it reads it, within a fixed time.
// spec(SHARE): | Each object, each pack index, `HEAD`, each loose ref, `packed-refs`, and the list of the tables in the reftable | 512 MiB each; nothing of a larger file, and only the start of a larger object |
// spec(SHARE): Past any of these limits, or at an entry in the tree of `HEAD` whose name is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why, and `ap apply` refuses the branch import, says why, and everything stays pending.
#[test]
fn a_ref_file_larger_than_the_limit_is_said_first() {
    let files = ["HEAD", "refs/heads/main", "packed-refs"];
    for (file, len) in files
        .into_iter()
        .flat_map(|f| [(f, (512 << 20) + 1), (f, 10 << 30)])
    {
        let commit = |guest: &Path| {
            repo::commit(guest, "a", "a\n", "write a");
            match file {
                "HEAD" => drop(repo::run(guest, &["checkout", "-q", "-b", "work"])),
                "packed-refs" => drop(repo::run(guest, &["pack-refs", "--all"])),
                _ => {}
            }
        };
        let landed = |pending: &Path| {
            if file == "packed-refs" {
                record(pending, "DELETE \".git/refs/heads/main\"");
            }
            let path = pending.join("tree/.git").join(file);
            let opened = fs::OpenOptions::new().write(true).open(path);
            opened.unwrap().set_len(len).unwrap();
        };
        let name = format!("too-large-{}-{len}", file.replace('/', "-"));
        let first = first_line(&name, commit, landed, "gone", None);
        assert_eq!(
            first,
            format!(
                "branch ap/notes/<run>: its commits can't be counted: the agent's .git/{file} is larger than the limit"
            )
        );
    }
}

/// From #1898: your repository and the agent's keep their refs in reftable,
/// and `ap diff` counts the commits the branch would carry, or says why it
/// can't when a table is larger than 512 MiB. It counts them too when the
/// agent commits once `ap diff` has read the records, so that they don't
/// have the tables that the list names.
// spec(SHARE): It reads refs from loose files, `packed-refs`, and reftable.
// spec(SHARE): | All the pack indexes, all the tables in the reftable, and all the ref names in those tables, with each name counted in full | 512 MiB for each of the three; none of the pack indexes when they are larger than that in all |
// spec(SHARE): Past any of these limits, or at an entry in the tree of `HEAD` whose name is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why, and `ap apply` refuses the branch import, says why, and everything stays pending.
#[test]
fn commits_in_a_repository_with_its_refs_in_reftable_are_counted() {
    let commit = |guest: &Path| {
        repo::commit(guest, "a", "a\n", "write a");
        repo::run(guest, &["checkout", "-q", "-b", "work"]);
        repo::commit(guest, "b", "b\n", "write b");
    };
    let init = &["--ref-format=reftable"];
    let older = |pending: &Path| {
        let records = fs::read_to_string(pending.join("records")).unwrap();
        let (tables, rest): (Vec<_>, Vec<_>) = (records.split_inclusive('\n'))
            .partition(|line| line.contains("/reftable/") && !line.contains("tables.list"));
        assert!(!tables.is_empty());
        fs::write(pending.join("records"), rest.concat()).unwrap();
    };
    let whole = first_line_in("reftable", init, commit, |_| (), "gone", None);
    let older = first_line_in("reftable-older", init, commit, older, "gone", None);
    let expected = "branch ap/notes/<run> would carry 2 commits";
    assert_eq!((&*whole, &*older), (expected, expected));

    let grown = |pending: &Path| {
        let dir = pending.join("tree/.git/reftable");
        let list = fs::read_to_string(dir.join("tables.list")).unwrap();
        for table in list.lines() {
            // Not every table is the agent's.
            if let Ok(file) = fs::OpenOptions::new().write(true).open(dir.join(table)) {
                file.set_len((512 << 20) + 1).unwrap();
            }
        }
    };
    let first = first_line_in("reftable-too-large", init, commit, grown, "gone", None);
    let expected =
        "branch ap/notes/<run>: its commits can't be counted: the agent's .git/reftable/";
    assert!(first.starts_with(expected), "{first}");
    assert!(first.ends_with(".ref is larger than the limit"), "{first}");
}

/// From #834: the agent wrote `big`, a byte more than 512 MiB long, and
/// `huge`, 8 TiB, which cost almost nothing as sparse files, and `limit`,
/// 512 MiB long. `ap diff` reads only `limit`, within a fixed memory and
/// time. A busy machine could need many times the usual half a second of
/// CPU time to read `limit`, so the test allows far more, and `huge` is so
/// long that reading it takes longer still.
// spec(SHARE): `ap diff` and `ap apply` skip each file the agent wrote that is larger than 512 MiB, say why, and read none of it.
#[test]
fn a_file_larger_than_the_limit_gets_a_line_unread() {
    let scratch = Scratch::new("too-large-file");
    let (run, pending) = scratch.run("notes", 1);
    repo::sparse(&pending, "big", (512 << 20) + 1);
    repo::sparse(&pending, "huge", 8 << 40);
    repo::sparse(&pending, "limit", 512 << 20);

    let mut command = scratch.command(&["diff", &run]);
    repo::limit_cpu(&mut command, 60);
    #[cfg(target_os = "linux")]
    repo::limit_memory(&mut command, 2 << 30);
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped big: it is larger than 512 MiB\n",
            "skipped huge: it is larger than 512 MiB\n",
            "Binary files /dev/null and b/limit differ\n",
        )
    );
}

/// From #1802: your share holds `big`, 8 GiB, which costs almost nothing as
/// a sparse file and which the agent deleted, and `log`, a byte more than
/// 512 MiB that starts as text, which the agent replaced. `ap diff` shows
/// each, and reads none of them.
// spec(SHARE): If you can read a file of yours larger than 512 MiB, `ap diff` shows it as a binary file.
// spec(SHARE): Neither it nor `ap apply` reads such a file to compare it with the agent's.
#[cfg(target_os = "linux")]
#[test]
fn a_file_of_yours_larger_than_the_limit_is_shown_as_binary_unread() {
    let scratch = Scratch::new("yours-too-large");
    let text = b"line\n".repeat(4000);
    for (path, data, len) in [("big", &b""[..], 8 << 30), ("log", &text, (512 << 20) + 1)] {
        yours(&scratch.share, path, data);
        let file = fs::OpenOptions::new()
            .write(true)
            .open(scratch.share.join(path));
        file.unwrap().set_len(len).unwrap();
    }
    let (run, pending) = scratch.run("notes", 1);
    record(&pending, &base(&scratch.share, "big"));
    record(&pending, "DELETE \"big\"");
    record(&pending, &base(&scratch.share, "log"));
    write(&pending, "log", 0o644, b"short\n");

    let command = scratch.command(&["diff", &run]);
    let larger = ["big", "log"].map(|path| scratch.share.join(path));
    let (output, read) = repo::bytes_read(&command, &scratch.root.join("trace"), &larger);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "Binary files a/big and /dev/null differ\n",
            "Binary files a/log and b/log differ\n",
        )
    );
    assert_eq!(read, 0);
}

/// What `ap diff` prints for a text file the agent added at `path`.
fn added(path: &str, lines: &str, text: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +{lines} @@\n"
    )
    .into_bytes();
    for line in text.split_inclusive(|&byte| byte == b'\n') {
        out.push(b'+');
        out.extend(line);
    }
    if !text.ends_with(b"\n") {
        out.extend(b"\n\\ No newline at end of file\n");
    }
    out
}

/// From #3422: each file starts as text and ends in a hole, so it takes
/// almost no disk. The limit holds one of them, and never all of them.
// spec(SHARE): It holds at most 16 MiB of the diff in memory, and prints a longer one as it reads the share.
#[test]
fn a_diff_of_many_large_files_takes_the_memory_of_one() {
    let scratch = Scratch::new("many-large-files");
    let (run, pending) = scratch.run("notes", 1);
    let paths = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let len = 24 << 20;
    let mut text = b"line\n".repeat(1600);
    for path in paths {
        write(&pending, path, 0o644, &text);
        let file = fs::OpenOptions::new()
            .write(true)
            .open(pending.join("tree").join(path));
        file.unwrap().set_len(len).unwrap();
    }
    text.resize(len as usize, 0);

    let mut command = scratch.command(&["diff", &run]);
    #[cfg(target_os = "linux")]
    repo::limit_memory(&mut command, 128 << 20);
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let expected = paths.map(|path| added(path, "1,1601", &text)).concat();
    assert!(output.stdout == expected, "{} bytes", output.stdout.len());
}

/// From #3422: a line costs far more to compare than the byte it is here.
#[test]
fn a_file_of_only_newlines_takes_little_more_memory_than_it_is_long() {
    let scratch = Scratch::new("newlines");
    let (run, pending) = scratch.run("notes", 1);
    let text = vec![b'\n'; 4_500_000];
    write(&pending, "a", 0o644, &text);

    let mut command = scratch.command(&["diff", &run]);
    #[cfg(target_os = "linux")]
    repo::limit_memory(&mut command, 96 << 20);
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let expected = added("a", "1,4500000", &text);
    assert!(output.stdout == expected, "{} bytes", output.stdout.len());
}

// spec(SHARE): When your version of a text file and the agent's hold more than 4,000,000 lines in all, the diff shows one change, from the first line that differs to the last.
#[test]
fn files_of_too_many_lines_to_compare_show_one_change() {
    let scratch = Scratch::new("many-lines");
    let same = "\n".repeat(2_000_000);
    let text = |edge: &str| {
        format!("{same}fn x() {{\n1\n2\n3\n{edge}\n4\n5\n6\n7\n8\n9\n{edge}\n10\n11\n12\n13\n")
    };
    yours(&scratch.share, "a", text("old").as_bytes());
    let (run, pending) = scratch.run("notes", 1);
    record(&pending, &base(&scratch.share, "a"));
    write(&pending, "a", 0o644, text("new").as_bytes());

    let mut command = scratch.command(&["diff", &run]);
    #[cfg(target_os = "linux")]
    repo::limit_memory(&mut command, 96 << 20);
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "diff --git a/a b/a\n--- a/a\n+++ b/a\n",
            "@@ -2000002,14 +2000002,14 @@ fn x() {\n",
            " 1\n 2\n 3\n",
            "-old\n-4\n-5\n-6\n-7\n-8\n-9\n-old\n",
            "+new\n+4\n+5\n+6\n+7\n+8\n+9\n+new\n",
            " 10\n 11\n 12\n",
        )
    );
}

/// Runs `ap diff` on a run whose agent wrote `a`, 17 MiB of text, and `b`,
/// and makes `change` once part of `a` is out. The rest of `a` doesn't fit
/// in the pipe, so `ap` can't have read `b` yet. Returns what `ap` printed
/// after `a`, and its whole output.
fn diff_once_printing(scratch: &Scratch, change: impl FnOnce(&Path)) -> (String, Output) {
    use std::io::Read;
    let (run, pending) = scratch.run("notes", 1);
    let text = [vec![b'x'; 1023], b"\n".to_vec()].concat().repeat(17 << 10);
    write(&pending, "a", 0o644, &text);
    write(&pending, "b", 0o644, b"y\n");
    let _held = scratch.runs().hold(&run).unwrap();
    let mut diff = (scratch.command(&["diff", &run]))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0];
    let stdout = diff.stdout.as_mut().unwrap();
    stdout.read_exact(&mut first).unwrap();
    change(&pending);
    let mut output = diff.wait_with_output().unwrap();
    output.stdout.insert(0, first[0]);
    let a = added("a", "1,17408", &text);
    assert!(output.stdout.starts_with(&a), "{}", stderr(&output));
    let rest = String::from_utf8(output.stdout[a.len()..].to_vec()).unwrap();
    (rest, output)
}

/// The new name comes before `a`, which is out already.
// spec(SHARE): It holds at most 16 MiB of the diff in memory, and prints a longer one as it reads the share.
// spec(SHARE): If it reads the share again after that, it shows only what it hasn't shown yet.
#[test]
fn a_share_read_again_while_its_diff_prints_shows_each_change_once() {
    let scratch = Scratch::new("renaming-while-printing");

    let (rest, output) = diff_once_printing(&scratch, |pending| {
        let tree = pending.join("tree");
        fs::rename(tree.join("b"), tree.join("0")).unwrap();
        record(pending, "FILE \"0\" 644");
        record(pending, "DELETE \"b\"");
    });

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(rest.as_bytes(), added("0", "1", b"y\n"));
}

// spec(SHARE): When it can't read a share, it prints nothing if none of the diff is out yet, and otherwise ends after a whole change.
#[test]
fn a_diff_that_fails_once_it_prints_ends_after_a_whole_file() {
    let scratch = Scratch::new("failing-while-printing");

    let (rest, output) = diff_once_printing(&scratch, |pending| {
        fs::remove_file(pending.join("tree/b")).unwrap();
    });

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(rest, "");
    let why = "the agent kept changing files while they were read";
    assert!(stderr(&output).contains(why), "{}", stderr(&output));
}

// spec(SHARE): When it can't read a share, it prints nothing if none of the diff is out yet, and otherwise ends after a whole change.
#[test]
fn a_short_diff_that_fails_prints_nothing() {
    let scratch = Scratch::new("failing-short");
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "a", 0o644, b"x\n");
    record(&pending, "FILE \"b\" 644");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
}

/// What the agent named, such as a pack, reaches your terminal only with
/// its control characters escaped.
#[test]
fn a_name_the_agent_chose_prints_no_control_characters() {
    let scratch = Scratch::new("controls");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    repo::commit(share, "README", "hello\n", "start");
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    // A ref to an object no loose file holds, so the packs are read, and
    // a pack whose name sets your clipboard when a terminal prints it.
    let id = "0123456789abcdef0123456789abcdef01234567";
    write(
        &pending,
        ".git/refs/heads/main",
        0o644,
        format!("{id}\n").as_bytes(),
    );
    let pack = pending.join("tree/.git/objects/pack");
    fs::create_dir_all(&pack).unwrap();
    for (ext, data) in [("idx", "not an index"), ("pack", "not a pack")] {
        let name = format!("pack-\x1b]52;c;aGk=\x07.{ext}");
        fs::write(pack.join(&name), data).unwrap();
        let path = format!(".git/objects/pack/{name}");
        record(&pending, &words("FILE", &[&path], " 444"));
    }

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let shown = stdout(&output);
    let first = shown.lines().next().unwrap();
    let expected = format!("branch ap/notes/{run}: its commits can't be counted: ");
    assert!(first.starts_with(&expected), "{shown:?}");
    assert!(!shown.contains(['\x1b', '\x07']), "{shown:?}");
    assert_eq!(shown.lines().count(), 1, "{shown:?}");
}

// spec(Grants): `ap` does the same with any name, path, host, or reason that it shows and that a source, an agent, or a guest chose, with any other text that a source names in a build's warnings and errors, with the reason that it gives a client for a session it refuses to start, and with what the processes behind a run's VM, network, and shares write to standard error.
#[test]
fn a_path_the_agent_chose_prints_with_controls_and_overrides_escaped() {
    let scratch = Scratch::new("escaped");
    let (run, pending) = scratch.run("notes", 1);
    // A name that clears your screen, one that a right-to-left override
    // shows as `exe.txt`, and an isolate around a binary file's name.
    for (name, data) in [
        ("clear\x1b[2J.txt", &b"a\n"[..]),
        ("\u{202e}txt.exe", b"b\n"),
        ("\u{2067}bin\u{2069}", b"\0"),
    ] {
        fs::write(pending.join("tree").join(name), data).unwrap();
        record(&pending, &words("FILE", &[name], " 644"));
    }
    // A symlink whose name rings the bell, and whose target overrides.
    fs::write(pending.join("tree/link\x07"), "").unwrap();
    record(
        &pending,
        &words("SYMLINK", &["link\x07", "\u{202d}target"], ""),
    );

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let shown = stdout(&output);
    assert_eq!(
        shown,
        concat!(
            r#"diff --git "a/clear\033[2J.txt" "b/clear\033[2J.txt""#,
            "\nnew file mode 100644\n--- /dev/null\n",
            r#"+++ "b/clear\033[2J.txt""#,
            "\n@@ -0,0 +1 @@\n+a\n",
            r#"symlink "link\a" -> "\342\200\255target""#,
            "\n",
            r#"diff --git "a/\342\200\256txt.exe" "b/\342\200\256txt.exe""#,
            "\nnew file mode 100644\n--- /dev/null\n",
            r#"+++ "b/\342\200\256txt.exe""#,
            "\n@@ -0,0 +1 @@\n+b\n",
            r#"Binary files /dev/null and "b/\342\201\247bin\342\201\251" differ"#,
            "\n",
        )
    );
    let bidi = ['\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}'];
    let isolates = ['\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}'];
    assert!(!shown.contains(['\x1b', '\x07']), "{shown:?}");
    assert!(
        !shown.contains(bidi) && !shown.contains(isolates),
        "{shown:?}"
    );
}

/// From #1917: the agent's `HEAD` names a ref that holds no commit, and
/// whose name a right-to-left override shows as `exe.pdf`.
// spec(Grants): `ap` does the same with any name, path, host, or reason that it shows and that a source, an agent, or a guest chose, with any other text that a source names in a build's warnings and errors, with the reason that it gives a client for a session it refuses to start, and with what the processes behind a run's VM, network, and shares write to standard error.
#[test]
fn a_ref_the_agent_named_prints_with_its_override_escaped() {
    let scratch = Scratch::new("ref-override");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    repo::commit(share, "README", "hello\n", "start");
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    let name = "refs/heads/\u{202e}fdp.exe";
    let head = format!("ref: {name}\n");
    write(&pending, ".git/HEAD", 0o644, head.as_bytes());
    write(&pending, &format!(".git/{name}"), 0o644, b"junk");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "branch ap/notes/{run}: its commits can't be counted: refs/heads/\\u{{202e}}fdp.exe isn't a ref\n"
        )
    );
}

// spec(Run): **Terminal output.** Bytes from the guest are filtered before they reach your terminal.
#[test]
fn file_contents_the_agent_wrote_are_filtered_before_stdout() {
    let scratch = Scratch::new("contents-filtered");
    let (run, pending) = scratch.run("notes", 1);
    write(
        &pending,
        "README.md",
        0o644,
        concat!(
            "before\x1b]52;c;aGk=\x07after\n",
            "ask\x1bP$qm\x1b\\done\n",
            "title\x1b[21tend\n",
            "unterminated\x1b]52;c;aGk=\n",
        )
        .as_bytes(),
    );
    // An unterminated removed sequence in an earlier file must not swallow
    // the files that follow.
    write(&pending, "next.txt", 0o644, b"still shown\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let shown = stdout(&output);
    assert_eq!(
        shown,
        concat!(
            "diff --git a/README.md b/README.md\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/README.md\n",
            "@@ -0,0 +1,4 @@\n",
            "+beforeafter\n",
            "+askdone\n",
            "+titleend\n",
            "+unterminated\n",
            "diff --git a/next.txt b/next.txt\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/next.txt\n",
            "@@ -0,0 +1 @@\n",
            "+still shown\n",
        )
    );
    assert!(!shown.contains("\x1b]52;"), "{shown:?}");
    assert!(!shown.contains("\x1bP$q"), "{shown:?}");
}

#[test]
fn a_deleted_directory_shows_each_of_your_files_in_it() {
    let scratch = Scratch::new("directory");
    fs::create_dir_all(scratch.share.join("docs/deep")).unwrap();
    yours(&scratch.share, "docs/a.md", b"a\n");
    yours(&scratch.share, "docs/deep/b.md", b"b\n");
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "docs/c.md", 0o600, b"c\n");
    record(&pending, "DELETE \"docs\"");
    // The agent makes the directory again, which hides yours, and writes
    // one file back.
    fs::create_dir_all(pending.join("tree/docs")).unwrap();
    record(&pending, "DIR \"docs\" 755 opaque");
    write(&pending, "docs/a.md", 0o644, b"a\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "diff --git a/docs/deep/b.md b/docs/deep/b.md\n",
            "deleted file mode 100644\n",
            "--- a/docs/deep/b.md\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-b\n",
        )
    );
}

// spec(SHARE): It exits 0 whether or not anything changed.
// spec(Commands): When the agent or the run that a command acts on doesn't exist, the command says so on standard error.
// spec(Commands): It exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap mcp`, or `ap inspect --network`, and with status 1 if it is any other.
#[test]
fn diff_exits_0_when_nothing_changed() {
    let scratch = Scratch::new("nothing");
    scratch.agent("notes");
    let (run, _) = scratch.run("notes", 1);

    for name in [run.as_str(), "notes"] {
        let output = scratch.ap(&["diff", name]);

        assert_eq!(output.status.code(), Some(0), "{name}: {}", stderr(&output));
        assert_eq!(stdout(&output), "", "{name}");
        assert_eq!(stderr(&output), "", "{name}");
    }
    let output = scratch.ap(&["diff", "nobody"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), "ap: no agent or run is named nobody\n");
}

// spec(SHARE): Each path is relative to its share's root.
// spec(SHARE): When a run has more than one copy-on-write share, each share's changes start with a line that names its root.
#[test]
fn each_share_s_changes_start_with_a_line_that_names_it() {
    let scratch = Scratch::new("shares");
    let other = scratch.root.join("other");
    fs::create_dir(&other).unwrap();
    let (run, [one, two]) = scratch.run_sharing_each("notes", 1, [&scratch.share, &other]);
    write(&one, "one", 0o644, b"x\n");
    write(&two, "two", 0o644, b"x\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let file = |name: &str| {
        format!(
            "diff --git a/{name} b/{name}\nnew file mode 100644\n--- /dev/null\n+++ b/{name}\n@@ -0,0 +1 @@\n+x\n"
        )
    };
    assert_eq!(
        stdout(&output),
        format!(
            "share {}\n{}share {}\n{}",
            scratch.share.display(),
            file("one"),
            other.display(),
            file("two")
        )
    );
}

/// The agent only committed a file that you had written and not committed, so
/// the commits line is all there is to show of the second share.
// spec(SHARE): When a run has more than one copy-on-write share, each share's changes start with a line that names its root.
#[test]
fn a_share_with_only_a_commit_is_named_before_its_branch() {
    let scratch = Scratch::new("shares-commit");
    let repository = scratch.root.join("repository");
    fs::create_dir(&repository).unwrap();
    repo::run(&repository, &["init", "-q"]);
    repo::commit(&repository, "README", "hello\n", "start");
    yours(&repository, "a", b"a\n");
    let (run, [plain, pending]) =
        scratch.run_sharing_each("notes", 1, [&scratch.share, &repository]);
    write(&plain, "one", 0o644, b"x\n");
    repo::capture(&repository, &pending);
    let guest = scratch.root.join("guest");
    repo::guest(&repository, &guest);
    repo::commit(&guest, "a", "a\n", "one");
    repo::land(&guest, &repository, &pending);

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "share {}\n{}share {}\nbranch ap/notes/{run} would carry 1 commit\n",
            scratch.share.display(),
            String::from_utf8(added("one", "1", b"x\n")).unwrap(),
            repository.display()
        )
    );
}

// spec(SHARE): A name means an agent in the store if there is one, and a run otherwise.
// spec(SHARE): With an agent name, `ap diff`, `ap apply`, and `ap discard` act on its single run with pending changes.
#[test]
fn a_name_means_an_agent_first_then_a_run() {
    let scratch = Scratch::new("names");
    // A run of another agent that has the agent's name, made before the
    // agent was built.
    let runs = scratch.runs();
    let named = runs
        .create_with("other", 2, || Ok("notes".to_owned()))
        .unwrap();
    scratch.agent("notes");
    let (_, pending) = scratch.run("notes", 1);
    write(&pending, "agent.txt", 0o644, b"notes\n");
    runs.create_pending(&named.name).unwrap();
    let pending = runs
        .create_pending_share(&named.name, &scratch.share)
        .unwrap();
    fs::create_dir(pending.join("tree")).unwrap();
    fs::write(pending.join("records"), "").unwrap();
    write(&pending, "run.txt", 0o644, b"run\n");
    // A run with nothing pending doesn't count.
    scratch.run("notes", 3);

    let output = scratch.ap(&["diff", "notes"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("b/agent.txt"),
        "{}",
        stdout(&output)
    );
    assert!(!stdout(&output).contains("run.txt"), "{}", stdout(&output));

    // The agent's run goes, and the name still means the agent.
    let output = scratch.ap(&["discard", "notes"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let output = scratch.ap(&["diff", "notes"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    // A run's own name reaches it when no agent has that name.
    let (run, pending) = scratch.run("other", 4);
    write(&pending, "by-name.txt", 0o644, b"x\n");
    let output = scratch.ap(&["diff", &run]);
    assert!(
        stdout(&output).contains("b/by-name.txt"),
        "{}",
        stdout(&output)
    );
}

// spec(SHARE): If several runs have pending changes, each command lists them and exits 1, without a prompt.
// spec(SHARE): The list is newest first.
#[test]
fn several_runs_with_pending_changes_are_listed() {
    let scratch = Scratch::new("several");
    scratch.agent("notes");
    let (older, pending) = scratch.run("notes", 1);
    write(&pending, "a", 0o644, b"a\n");
    let (newer, pending) = scratch.run("notes", 2);
    write(&pending, "b", 0o644, b"b\n");

    for command in ["diff", "discard"] {
        let output = scratch.ap(&[command, "notes"]);

        assert_eq!(output.status.code(), Some(1), "{command}");
        assert_eq!(stdout(&output), "", "{command}");
        assert_eq!(
            stderr(&output),
            format!(
                "ap: agent notes has pending changes in 2 runs, so name one of them:\n{newer}\n{older}\n"
            ),
            "{command}"
        );
    }
    assert!(scratch.runs().has_pending(&older).unwrap());
    assert!(scratch.runs().has_pending(&newer).unwrap());
}

/// Records a run that shares `share`, whose agent wrote `lost.txt` and whose
/// record then lost all it said, as after a disk error. Returns its name.
fn run_with_a_lost_record(scratch: &Scratch) -> String {
    let (run, pending) = scratch.run("notes", 9);
    write(&pending, "lost.txt", 0o644, b"lost\n");
    fs::write(scratch.store().join("runs").join(&run), [0; 40]).unwrap();
    run
}

// spec(SHARE): If a run's record no longer says which agent it started, or when, `ap diff`, `ap apply`, and `ap discard` of an agent leave that run out, and name it on standard error if it has pending changes.
#[test]
fn a_run_whose_record_names_no_agent_stops_no_command_of_an_agent() {
    let scratch = Scratch::new("lost-beside");
    scratch.agent("notes");
    let lost = run_with_a_lost_record(&scratch);
    // With nothing pending, a run like it isn't worth a word.
    let (quiet, _) = scratch.run("notes", 10);
    fs::write(scratch.store().join("runs").join(&quiet), [0; 40]).unwrap();

    for command in ["diff", "apply", "discard"] {
        let (good, pending) = scratch.run("notes", 1);
        write(&pending, "good.txt", 0o644, b"good\n");

        let output = scratch.ap(&[command, "notes"]);

        let warning = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{command}: {warning}");
        assert_eq!(warning.lines().count(), 1, "{command}: {warning}");
        assert!(
            warning.starts_with(&format!("ap: warning: run {lost}: bad line ")),
            "{command}: {warning}"
        );
        let shown = stdout(&output);
        assert_eq!(shown.contains("b/good.txt"), command == "diff", "{shown}");
        assert!(!shown.contains("lost.txt"), "{command}: {shown}");
        let runs = scratch.runs();
        assert_eq!(runs.has_pending(&good).unwrap(), command == "diff");
        assert!(runs.has_pending(&lost).unwrap(), "{command}");
        assert_eq!(scratch.share.join("good.txt").exists(), command == "apply");
        assert!(!scratch.share.join("lost.txt").exists(), "{command}");
        let _ = fs::remove_file(scratch.share.join("good.txt"));
        runs.discard(&good).unwrap();
    }
}

// spec(SHARE): With that run's own name, they act on it, but `ap diff` and `ap apply` fail if the root of one of its copy-on-write shares holds a `.git` directory, because the branch would have no name.
#[test]
fn a_run_whose_record_names_no_agent_is_reached_by_its_own_name() {
    let scratch = Scratch::new("lost-by-name");
    let runs = scratch.runs();
    let run = run_with_a_lost_record(&scratch);

    let diff = scratch.ap(&["diff", &run]);
    assert_eq!(diff.status.code(), Some(0), "{}", stderr(&diff));
    assert_eq!(stderr(&diff), "");
    assert!(stdout(&diff).contains("b/lost.txt"), "{}", stdout(&diff));

    let discard = scratch.ap(&["discard", &run]);
    assert_eq!(discard.status.code(), Some(0), "{}", stderr(&discard));
    assert_eq!(stderr(&discard), "");
    assert!(!scratch.store().join("pending").join(&run).exists());
    assert!(!scratch.share.join("lost.txt").exists());

    let run = run_with_a_lost_record(&scratch);
    let apply = scratch.ap(&["apply", &run]);
    assert_eq!(apply.status.code(), Some(0), "{}", stderr(&apply));
    assert_eq!(stderr(&apply), "");
    let landed = fs::read_to_string(scratch.share.join("lost.txt")).unwrap();
    assert_eq!(landed, "lost\n");
    assert!(!runs.has_pending(&run).unwrap());

    let run = run_with_a_lost_record(&scratch);
    fs::create_dir(scratch.share.join(".git")).unwrap();
    for command in ["diff", "apply"] {
        let output = scratch.ap(&[command, &run]);
        assert_eq!(output.status.code(), Some(1), "{command}");
        assert_eq!(stdout(&output), "", "{command}");
        let why = stderr(&output);
        assert!(
            why.starts_with(&format!("ap: run {run}: bad line ")),
            "{command}: {why}"
        );
        assert!(runs.has_pending(&run).unwrap(), "{command}");
    }
    let discard = scratch.ap(&["discard", &run]);
    assert_eq!(discard.status.code(), Some(0), "{}", stderr(&discard));
    assert!(!runs.has_pending(&run).unwrap());
}

// spec(SHARE): `ap discard <agent | run>` throws the changes away.
// spec(SHARE): `ap apply` and `ap discard` fail while the run is active.
#[test]
fn discard_throws_the_changes_away_but_not_while_the_run_is_active() {
    let scratch = Scratch::new("discard");
    fs::write(scratch.share.join("kept.txt"), "yours\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "kept.txt", 0o644, b"the agent's\n");
    let held = scratch.runs().hold(&run).unwrap();

    let output = scratch.ap(&["discard", &run]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!(
            "ap: run {run} is active, so its changes stay. Stop it with `ap stop {run}` first\n"
        )
    );
    assert!(scratch.runs().has_pending(&run).unwrap());

    drop(held);
    let output = scratch.ap(&["discard", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "");
    assert!(!scratch.store().join("pending").join(&run).exists());
    let output = scratch.ap(&["diff", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    // Your file is as it was.
    let yours = fs::read_to_string(scratch.share.join("kept.txt")).unwrap();
    assert_eq!(yours, "yours\n");
}

#[test]
fn a_file_that_replaces_a_directory_shows_the_directory_s_files_deleted() {
    let scratch = Scratch::new("replaced");
    fs::create_dir(scratch.share.join("docs")).unwrap();
    fs::write(scratch.share.join("docs/a"), "a\n").unwrap();
    fs::write(scratch.share.join("notes"), "notes\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    // The agent removes `docs/a` and `docs`, and makes a file `docs`.
    record(&pending, &base(&scratch.share, "docs/a"));
    record(&pending, "DELETE \"docs/a\"");
    record(&pending, &base(&scratch.share, "docs"));
    record(&pending, "DELETE \"docs\"");
    write(&pending, "docs", 0o644, b"now a file\n");
    // And removes the file `notes`, and makes a directory there.
    record(&pending, &base(&scratch.share, "notes"));
    record(&pending, "DELETE \"notes\"");
    fs::create_dir(pending.join("tree/notes")).unwrap();
    record(&pending, "DIR \"notes\" 755");
    write(&pending, "notes/b", 0o644, b"b\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let new = |name: &str, line: &str| {
        format!(
            "diff --git a/{name} b/{name}\nnew file mode 100644\n--- /dev/null\n+++ b/{name}\n@@ -0,0 +1 @@\n+{line}\n"
        )
    };
    let deleted = |name: &str, line: &str| {
        format!(
            "diff --git a/{name} b/{name}\ndeleted file mode 100644\n--- a/{name}\n+++ /dev/null\n@@ -1 +0,0 @@\n-{line}\n"
        )
    };
    assert_eq!(
        stdout(&output),
        [
            new("docs", "now a file"),
            deleted("docs/a", "a"),
            deleted("notes", "notes"),
            new("notes/b", "b"),
        ]
        .concat()
    );
}

#[test]
fn your_files_are_never_read_through_a_symlink() {
    let scratch = Scratch::new("through");
    let outside = scratch.root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file"), "outside\n").unwrap();
    symlink(&outside, scratch.share.join("docs")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    record(&pending, "DELETE \"docs\"");
    fs::create_dir(pending.join("tree/docs")).unwrap();
    record(&pending, "DIR \"docs\" 755");
    write(&pending, "docs/file", 0o644, b"the agent's\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "delete symlink docs\n",
            "diff --git a/docs/file b/docs/file\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/docs/file\n",
            "@@ -0,0 +1 @@\n",
            "+the agent's\n",
        )
    );
}

/// Runs `ap diff` on `run` while its agent makes `change`, after `ap` reads
/// the share's records and before it reads the tree. A FIFO stands in for the
/// records meanwhile, so `ap` can't go on until the change is made. The FIFO
/// lives in a fresh directory whose `records` path never held a file, because
/// on macOS a system process can open a path just after a file is written
/// there.
fn diff_while(scratch: &Scratch, run: &str, pending: &Path, change: impl FnOnce()) -> Output {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let home = scratch
        .root
        .join(format!("while-{}", COUNTER.fetch_add(1, Ordering::Relaxed)));
    let store = home.join(".local/share/ap");
    let share_name = pending.file_name().unwrap();
    let fresh_pending = store.join("pending").join(run).join(share_name);
    fs::create_dir_all(&fresh_pending).unwrap();
    symlink(scratch.store().join("runs"), store.join("runs")).unwrap();
    for entry in fs::read_dir(pending).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name != "records" {
            symlink(entry.path(), fresh_pending.join(&name)).unwrap();
        }
    }
    let real_records = pending.join("records");
    let before = fs::read(&real_records).unwrap();
    let fifo_path = fresh_pending.join("records");
    common::mkfifo(&fifo_path);
    let mut command = scratch.command(&["diff", run]);
    command
        .env("HOME", &home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut diff = command.spawn().unwrap();
    // Opens once `ap` has it open to read, or never if `ap` ended first.
    let fifo = common::open_once_read("ap diff's first read", &fifo_path, || {
        diff.try_wait().unwrap().is_some()
    });
    if let Some(mut fifo) = fifo {
        fifo.write_all(&before).unwrap();
        let link = fresh_pending.join("records.real");
        symlink(&real_records, &link).unwrap();
        fs::rename(&link, &fifo_path).unwrap();
        change();
    }
    let output = diff.wait_with_output().unwrap();
    let _ = fs::remove_dir_all(&home);
    output
}

// spec(SHARE): If a file the agent wrote is gone, or is now a directory, when `ap diff` gets to it, `ap diff` reads the share again at least once before it fails.
#[test]
fn diff_reads_an_active_run_while_its_agent_renames_files() {
    let scratch = Scratch::new("renaming");
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "a", 0o644, b"x\n");
    let _held = scratch.runs().hold(&run).unwrap();

    let output = diff_while(&scratch, &run, &pending, || {
        let tree = pending.join("tree");
        fs::rename(tree.join("a"), tree.join("b")).unwrap();
        record(&pending, "FILE \"b\" 644");
        record(&pending, "DELETE \"a\"");
    });

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "diff --git a/b b/b\nnew file mode 100644\n--- /dev/null\n+++ b/b\n@@ -0,0 +1 @@\n+x\n"
    );
}

/// From #2594: the agent's `HEAD` is in the records, and it makes the branch
/// `work` once `ap diff` has read them, so they lack the ref that its `HEAD`
/// then names. From #3611: it moves your branch `old` then, which they say is
/// as you had it. A `HEAD` that names a branch with no commits still counts
/// none.
// spec(SHARE): It counts the commits the agent's `HEAD` reaches that your repository doesn't have.
#[test]
fn commits_on_a_branch_the_agent_makes_while_the_share_is_read_are_counted() {
    let scratch = Scratch::new("branching");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    repo::commit(share, "README", "hello\n", "start");
    repo::run(share, &["branch", "old"]);
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    let guest = scratch.root.join("guest");
    repo::guest(share, &guest);
    repo::run(&guest, &["checkout", "-q", "-b", "first"]);
    repo::commit(&guest, "a", "a\n", "one");
    repo::land(&guest, share, &pending);
    let _held = scratch.runs().hold(&run).unwrap();
    let checkout = |how: &str, branch: &str| {
        diff_while(&scratch, &run, &pending, || {
            repo::run(&guest, &["checkout", "-q", how, branch]);
            repo::land(&guest, share, &pending);
        })
    };

    let made = checkout("-b", "work");
    let moved = checkout("-B", "old");
    let unborn = checkout("--orphan", "unborn");

    for (output, commits) in [
        (made, "1 commit"),
        (moved, "1 commit"),
        (unborn, "0 commits"),
    ] {
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(
            stdout(&output),
            format!("branch ap/notes/{run} would carry {commits}\n")
        );
    }
}

/// From #3611: the agent's git packs its refs once `ap diff` has read the
/// records, as `git gc --auto` can. They name a loose ref that is gone then,
/// and say that `packed-refs` is as you had it, where the branch is older.
/// Then it renames the packed branch once `ap diff` has read the records, so
/// `packed-refs` lacks the branch that they say its `HEAD` names.
// spec(SHARE): It counts the commits the agent's `HEAD` reaches that your repository doesn't have.
#[test]
fn commits_on_a_branch_the_agent_packs_while_the_share_is_read_are_counted() {
    let scratch = Scratch::new("packing");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    repo::commit(share, "README", "hello\n", "start");
    repo::run(share, &["pack-refs", "--all"]);
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    let guest = scratch.root.join("guest");
    repo::guest(share, &guest);
    // A clone packs the refs it fetched, and the agent has yours instead.
    fs::copy(
        share.join(".git/packed-refs"),
        guest.join(".git/packed-refs"),
    )
    .unwrap();
    repo::commit(&guest, "a", "a\n", "one");
    repo::land(&guest, share, &pending);
    let _held = scratch.runs().hold(&run).unwrap();

    let packed = diff_while(&scratch, &run, &pending, || {
        repo::run(&guest, &["pack-refs", "--all"]);
        repo::land(&guest, share, &pending);
        fs::remove_file(pending.join("tree/.git/refs/heads/main")).unwrap();
        record(&pending, "DELETE \".git/refs/heads/main\"");
    });
    let renamed = diff_while(&scratch, &run, &pending, || {
        repo::run(&guest, &["branch", "-m", "work"]);
        repo::land(&guest, share, &pending);
    });

    for output in [packed, renamed] {
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(
            stdout(&output),
            format!("branch ap/notes/{run} would carry 1 commit\n")
        );
    }
}

// spec(SHARE): A file of yours that is special, or that you can't read, gets one line that says so when the agent changed, removed, or replaced it, before all that the agent has there.
#[test]
fn a_repository_s_files_you_changed_too_are_still_shown() {
    let scratch = Scratch::new("repository-conflict");
    fs::create_dir(scratch.share.join(".git")).unwrap();
    fs::write(scratch.share.join("file"), "one\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    record(&pending, &base(&scratch.share, "file"));
    write(&pending, "file", 0o644, b"the agent's\n");
    fs::write(scratch.share.join("file"), "two\n").unwrap();

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("-two\n+the agent's\n"),
        "{}",
        stdout(&output)
    );

    // Yours is no longer one you can read.
    fs::set_permissions(
        scratch.share.join("file"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let lines = "delete unreadable file file\nmode change 100000 => 100644 file\n";
    assert!(
        stdout(&output).contains(lines) && stdout(&output).ends_with("\n+the agent's\n"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn a_file_you_add_to_a_directory_the_agent_deleted_is_skipped() {
    let scratch = Scratch::new("added-to-deleted");
    fs::create_dir(scratch.share.join("docs")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    record(&pending, &base(&scratch.share, "docs"));
    record(&pending, "DELETE \"docs\"");
    fs::write(scratch.share.join("docs/yours"), "yours\n").unwrap();

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "skipped docs/yours: it changed on your side after the agent first changed it\n"
    );
}

// spec(SHARE): A mode change line shows any change to a file's permission bits.
#[test]
fn any_change_of_permission_bits_is_a_mode_change() {
    let scratch = Scratch::new("permissions");
    fs::write(scratch.share.join("secret"), "s\n").unwrap();
    fs::set_permissions(
        scratch.share.join("secret"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "secret", 0o600, b"s\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "mode change 100644 => 100600 secret\n");
}

#[test]
fn discard_fails_while_the_run_is_active_even_with_nothing_pending() {
    let scratch = Scratch::new("active-empty");
    let (run, _) = scratch.run("notes", 1);
    let held = scratch.runs().hold(&run).unwrap();

    let output = scratch.ap(&["discard", &run]);

    assert_eq!(output.status.code(), Some(1));
    assert!(scratch.store().join("pending").join(&run).exists());
    drop(held);
}

// spec(SHARE): With nothing pending, `ap discard` does nothing and exits 0.
#[test]
fn discard_with_nothing_pending_does_nothing() {
    let scratch = Scratch::new("discard-nothing");
    scratch.agent("notes");
    let (run, _) = scratch.run("notes", 1);

    for name in ["notes", run.as_str()] {
        let output = scratch.ap(&["discard", name]);

        assert_eq!(output.status.code(), Some(0), "{name}: {}", stderr(&output));
        assert_eq!(stdout(&output), "", "{name}");
        assert_eq!(stderr(&output), "", "{name}");
    }
}

#[test]
fn a_symlink_shows_once_and_only_when_it_changed() {
    let scratch = Scratch::new("symlinks");
    symlink("target", scratch.share.join("same")).unwrap();
    symlink("old", scratch.share.join("moved")).unwrap();
    let outside = scratch.root.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, scratch.share.join("escape")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    for (name, target) in [("same", "target"), ("moved", "new"), ("via", "escape/data")] {
        fs::write(pending.join("tree").join(name), "").unwrap();
        record(&pending, &format!("SYMLINK \"{name}\" \"{target}\""));
    }

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "symlink moved -> new\n",
            "skipped via: it is a symlink whose target goes through a symlink\n",
        )
    );
}

// spec(SHARE): Your `.gitignore` files in the share decide which files are git-ignored, and ones the agent wrote don't.
#[test]
fn a_gitignore_the_agent_wrote_hides_nothing() {
    let scratch = Scratch::new("gitignore");
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, ".gitignore", 0o644, b"*.txt\n");
    write(&pending, "a.txt", 0o644, b"a\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("+++ b/.gitignore\n"),
        "{}",
        stdout(&output)
    );
    assert!(
        stdout(&output).contains("+++ b/a.txt\n"),
        "{}",
        stdout(&output)
    );
}

// spec(SHARE): A run has pending changes once its agent changes a file in a copy-on-write share, even if it changes the file back.
#[test]
fn a_change_the_agent_undid_is_still_pending() {
    let scratch = Scratch::new("undone");
    scratch.agent("notes");
    yours(&scratch.share, "file", b"same\n");
    let (one, pending) = scratch.run("notes", 1);
    write(&pending, "file", 0o644, b"same\n");
    let (two, pending) = scratch.run("notes", 2);
    write(&pending, "other", 0o644, b"x\n");

    let output = scratch.ap(&["diff", "notes"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).ends_with(&format!("{two}\n{one}\n")),
        "{}",
        stderr(&output)
    );
    let output = scratch.ap(&["diff", &one]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
}

#[test]
fn a_file_you_add_beneath_nested_directories_the_agent_deleted_is_skipped() {
    let scratch = Scratch::new("nested-deleted");
    fs::create_dir_all(scratch.share.join("docs/deep")).unwrap();
    fs::write(scratch.share.join("docs/deep/old"), "old\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    for path in ["docs/deep/old", "docs/deep", "docs"] {
        record(&pending, &base(&scratch.share, path));
        record(&pending, &format!("DELETE \"{path}\""));
    }
    fs::write(scratch.share.join("docs/deep/new"), "new\n").unwrap();

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped docs/deep/new: it changed on your side after the agent first changed it\n",
            "diff --git a/docs/deep/old b/docs/deep/old\n",
            "deleted file mode 100644\n",
            "--- a/docs/deep/old\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-old\n",
        )
    );
}

// spec(SHARE): If a file the agent wrote is gone, or is now a directory, when `ap diff` gets to it, `ap diff` reads the share again at least once before it fails.
#[test]
fn diff_reads_an_active_run_while_its_agent_replaces_a_file_with_a_directory() {
    let scratch = Scratch::new("replacing");
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "a", 0o644, b"x\n");
    write(&pending, "b", 0o644, b"y\n");
    let _held = scratch.runs().hold(&run).unwrap();

    let output = diff_while(&scratch, &run, &pending, || {
        let a = pending.join("tree/a");
        fs::remove_file(&a).unwrap();
        fs::create_dir(&a).unwrap();
        record(&pending, "DELETE \"a\"");
        record(&pending, "DIR \"a\" 755");
    });

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "diff --git a/b b/b\nnew file mode 100644\n--- /dev/null\n+++ b/b\n@@ -0,0 +1 @@\n+y\n"
    );
}

#[test]
fn a_share_whose_directory_became_a_symlink_fails() {
    let scratch = Scratch::new("root-symlink");
    let root = scratch.root.join("project");
    fs::create_dir(&root).unwrap();
    let (run, pending) = scratch.run_sharing("notes", 1, &root);
    write(&pending, "file", 0o644, b"the agent's\n");
    let elsewhere = scratch.root.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("file"), "not yours to show\n").unwrap();
    fs::remove_dir(&root).unwrap();
    symlink(&elsewhere, &root).unwrap();

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        format!(
            "ap: run {run}: {}: the share's directory is now reached through a symlink\n",
            root.display()
        )
    );
}

// spec(SHARE): A directory gets no line of its own, as in `git diff`, except as below for one that you can't list or search.
// spec(SHARE): `ap diff` counts them across every share.
#[test]
fn directories_get_no_line_and_ignored_files_count_across_shares() {
    let scratch = Scratch::new("directories");
    let other = scratch.root.join("other");
    fs::create_dir(&other).unwrap();
    fs::create_dir(scratch.share.join("kept")).unwrap();
    let roots = [scratch.share.as_path(), &other];
    let (run, shares) = scratch.run_sharing_each("notes", 1, roots);
    for (root, pending) in roots.iter().zip(&shares) {
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        fs::create_dir(pending.join("tree/new")).unwrap();
        record(pending, "DIR \"new\" 700");
        write(pending, "out.log", 0o644, b"log\n");
    }
    fs::create_dir(shares[0].join("tree/kept")).unwrap();
    record(&shares[0], "DIR \"kept\" 700");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "skipped 2 git-ignored files\n");
}

#[test]
fn a_directory_the_agent_made_again_gets_no_line() {
    let scratch = Scratch::new("opaque");
    fs::write(scratch.share.join(".gitignore"), "build\n").unwrap();
    fs::create_dir(scratch.share.join("build")).unwrap();
    fs::write(scratch.share.join("build/old"), "old\n").unwrap();
    fs::create_dir(scratch.share.join("docs")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    for dir in ["build", "docs"] {
        record(&pending, &base(&scratch.share, dir));
        record(&pending, &format!("DELETE \"{dir}\""));
        fs::create_dir(pending.join("tree").join(dir)).unwrap();
        record(&pending, &format!("DIR \"{dir}\" 755 opaque"));
    }
    fs::write(scratch.share.join("docs/new"), "new\n").unwrap();

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped docs/new: it changed on your side after the agent first changed it\n",
            "skipped 1 git-ignored file\n",
        )
    );
}

/// The share server records the share's root as `""`, when the agent
/// changes the root itself, as `chmod` on it does.
#[test]
fn a_change_to_the_share_s_own_directory_gets_no_line() {
    let scratch = Scratch::new("root");
    let (run, pending) = scratch.run("notes", 1);
    record(&pending, &base(&scratch.share, ""));
    record(&pending, "DIR \"\" 700");
    write(&pending, "file", 0o644, b"x\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).starts_with("diff --git a/file b/file\n"),
        "{}",
        stdout(&output)
    );
}

/// From #1232: a git-ignored file the agent committed and then deleted, by
/// itself or with the directory it was in, made again or not, stays as its
/// `HEAD` holds it, so it is counted, though you don't have it, as
/// `ap apply` counts it. So is one where the agent then made a directory,
/// and one beneath a directory the agent replaced with a file.
// spec(SHARE): `ap diff` and `ap apply` report how many files they skipped, and why.
#[test]
fn the_diff_counts_an_ignored_file_the_agent_committed_and_deleted() {
    let scratch = Scratch::new("committed-ignored");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    repo::commit(share, "README", "hello\n", "start");
    fs::write(share.join(".gitignore"), "*.log\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    let guest = scratch.root.join("guest");
    repo::guest(share, &guest);
    let files = [
        "build.log",
        "made.log",
        "logs/debug.log",
        "cache/old.log",
        "old/debug.log",
    ];
    for file in files {
        fs::create_dir_all(guest.join(file).parent().unwrap()).unwrap();
        fs::write(guest.join(file), "noise\n").unwrap();
        repo::run(&guest, &["add", "-f", file]);
    }
    repo::run(&guest, &["commit", "-q", "-m", "logs"]);
    repo::land(&guest, share, &pending);
    for path in files.into_iter().chain(["logs", "cache", "old"]) {
        record(&pending, &format!("DELETE \"{path}\""));
    }
    for path in ["made.log", "cache"] {
        fs::create_dir(pending.join("tree").join(path)).unwrap();
        record(&pending, &format!("DIR \"{path}\" 755"));
    }
    write(&pending, "old", 0o644, b"old\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let why = "it would replace a directory that holds a git-ignored file";
    assert_eq!(
        stdout(&output),
        format!(
            "branch ap/notes/{run} would carry 1 commit\nskipped old: {why}\nskipped 5 git-ignored files\n"
        )
    );
}

/// You can neither list nor search `pgdata`, and you can only list `listed`.
/// You can search `data`, so the agent can change a file beneath it by name,
/// and your `.gitignore` there still counts.
// spec(SHARE): A directory in the share, outside `.git`, that you can't list or search stops neither `ap diff` nor `ap apply`.
// spec(SHARE): Neither mentions it, unless the agent removed or replaced it or a directory above it, or changed something in it that you can't look up.
// spec(SHARE): So does a file that `ap apply` would skip, other than a git-ignored one, and the line says why.
// spec(SHARE): Git-ignored files are neither shown nor applied.
#[test]
fn a_directory_you_can_t_list_doesn_t_stop_the_diff() {
    let scratch = Scratch::new("unlistable");
    let share = &scratch.share;
    for dir in ["pgdata", "listed/sub", "data/logs", "src"] {
        fs::create_dir_all(share.join(dir)).unwrap();
    }
    fs::write(share.join("data/logs/.gitignore"), "*.log\n").unwrap();
    let files = ["data/logs/a.log", "data/logs/a.txt", "src/main.rs"];
    for file in files {
        yours(share, file, b"one\n");
    }
    let (run, pending) = scratch.run("notes", 1);
    for file in files {
        record(&pending, &base(share, file));
        write(&pending, file, 0o644, b"two\n");
    }
    fs::write(pending.join("tree/current"), "").unwrap();
    record(&pending, "SYMLINK \"current\" \"pgdata/base\"");
    let modes = |pgdata, listed, data| {
        for (dir, mode) in [("pgdata", pgdata), ("listed", listed), ("data", data)] {
            fs::set_permissions(share.join(dir), fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    modes(0o000, 0o444, 0o311);

    let output = scratch.ap(&["diff", &run]);

    modes(0o755, 0o755, 0o755);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped current: it is a symlink whose target goes through a directory you can't search\n",
            "diff --git a/data/logs/a.txt b/data/logs/a.txt\n",
            "--- a/data/logs/a.txt\n",
            "+++ b/data/logs/a.txt\n",
            "@@ -1 +1 @@\n",
            "-one\n",
            "+two\n",
            "diff --git a/src/main.rs b/src/main.rs\n",
            "--- a/src/main.rs\n",
            "+++ b/src/main.rs\n",
            "@@ -1 +1 @@\n",
            "-one\n",
            "+two\n",
            "skipped 1 git-ignored file\n",
        )
    );
}

/// From #3251: another user can leave a `.gitignore` that you can't read.
/// Nothing says which files it names, so a change beneath it fails the diff,
/// and one beside its directory, or to that directory's mode, doesn't. One
/// in an ignored directory names nothing that isn't ignored already.
// spec(SHARE): If you can't read a `.gitignore` file that is in no ignored directory, `ap diff` and `ap apply` fail and name it, and that share's changes stay pending, when the agent changed anything in its directory, at any depth and outside the share's own `.git`, or removed or replaced that directory or one above it.
// spec(SHARE): Otherwise, both go on without it, and neither mentions it.
#[test]
fn a_gitignore_you_can_t_read_stops_only_a_diff_of_what_is_beneath_it() {
    let scratch = Scratch::new("unreadable-gitignore");
    let share = &scratch.share;
    fs::write(share.join(".gitignore"), "/build/\n").unwrap();
    for dir in ["cache", "build"] {
        let file = share.join(dir).join(".gitignore");
        fs::create_dir(share.join(dir)).unwrap();
        fs::write(&file, "*\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    }
    yours(share, "main.rs", b"one\n");
    let (run, pending) = scratch.run("notes", 1);
    record(&pending, &base(share, "main.rs"));
    write(&pending, "main.rs", 0o644, b"two\n");
    record(&pending, &base(share, "cache"));
    record(&pending, "DIR \"cache\" 700");
    write(&pending, "build/out", 0o644, b"out\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    assert_eq!(
        stdout(&output),
        concat!(
            "diff --git a/main.rs b/main.rs\n",
            "--- a/main.rs\n",
            "+++ b/main.rs\n",
            "@@ -1 +1 @@\n",
            "-one\n",
            "+two\n",
            "skipped 1 git-ignored file\n",
        )
    );

    write(&pending, "cache/deep/new", 0o644, b"new\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        format!(
            "ap: run {run}: {}: can't read cache/.gitignore, which may name files the agent changed: Permission denied (os error 13)\n",
            share.display()
        )
    );
}

/// Your root's `.gitignore` says nothing of what is in `.git`, so one you
/// can't read stops no diff of only the agent's history. The agent put a
/// file in place of `out` while it was empty, so its records name nothing
/// beneath it, but the diff would show what you put there since as deleted.
// spec(SHARE): If you can't read a `.gitignore` file that is in no ignored directory, `ap diff` and `ap apply` fail and name it, and that share's changes stay pending, when the agent changed anything in its directory, at any depth and outside the share's own `.git`, or removed or replaced that directory or one above it.
// spec(SHARE): Otherwise, both go on without it, and neither mentions it.
#[test]
fn a_gitignore_you_can_t_read_counts_beneath_a_replaced_directory_but_not_in_git() {
    let scratch = Scratch::new("unreadable-gitignore-repository");
    let share = &scratch.share;
    repo::run(share, &["init", "-q"]);
    repo::commit(share, "README", "hello\n", "start");
    fs::create_dir(share.join("out")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(share, &pending);
    let guest = scratch.root.join("guest");
    repo::guest(share, &guest);
    repo::run(&guest, &["commit", "-q", "--allow-empty", "-m", "empty"]);
    repo::land(&guest, share, &pending);
    let unreadable = |path: &str| {
        fs::write(share.join(path), "*\n").unwrap();
        fs::set_permissions(share.join(path), fs::Permissions::from_mode(0o000)).unwrap();
    };
    unreadable(".gitignore");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    assert_eq!(
        stdout(&output),
        format!("branch ap/notes/{run} would carry 1 commit\n")
    );

    fs::remove_file(share.join(".gitignore")).unwrap();
    record(&pending, &base(share, "out"));
    write(&pending, "out", 0o644, b"a file\n");
    fs::create_dir(share.join("out/cache")).unwrap();
    unreadable("out/cache/.gitignore");
    yours(share, "out/cache/ignored.txt", b"ignored\n");

    let output = scratch.ap(&["diff", &run]);

    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        format!(
            "ap: run {run}: {}: can't read out/cache/.gitignore, which may name files the agent changed: Permission denied (os error 13)\n",
            share.display()
        )
    );
}

/// From #3138: a run can share a file whose directory you can search but not
/// list. Such a directory can't be synced by itself, so everything is, after
/// the agent's file lands there and before the records let go of it. In one
/// you can't write in, the file stays pending.
// spec(SHARE): A change in a directory that you can search and write in, but not list, is shown and applied as any other is, whether the directory is in the share or holds a shared file.
#[test]
fn a_change_in_a_directory_you_can_t_list_is_shown_and_applied() {
    for one_file in [true, false] {
        let scratch = Scratch::new(&format!("unlistable-change-{one_file}"));
        let dir = scratch.share.join("data");
        fs::create_dir(&dir).unwrap();
        yours(&dir, "notes.txt", b"one\n");
        let (above, path, root) = match one_file {
            true => (&dir, "notes.txt", dir.join("notes.txt")),
            false => (&scratch.share, "data/notes.txt", scratch.share.clone()),
        };
        let (run, pending) = scratch.run_sharing("notes", 1, &root);
        if one_file {
            ap::pending::mark_file(&pending).unwrap();
        }
        record(&pending, &base(above, path));
        write(&pending, path, 0o644, b"two\n");
        let with_mode = |mode, command: &mut Command| {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            let output = command.output();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            output.unwrap()
        };

        let output = with_mode(0o311, &mut scratch.command(&["diff", &run]));

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(
            stdout(&output),
            format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-one\n+two\n"
            )
        );

        let mut apply = scratch.command(&["apply", &run]);
        let output = with_mode(0o111, &mut apply);

        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(
            stdout(&output),
            format!("failed {path}: Permission denied (os error 13)\n")
        );
        assert_eq!(fs::read(dir.join("notes.txt")).unwrap(), b"one\n");

        #[cfg(target_os = "linux")]
        {
            let trace = scratch.root.join("trace");
            let calls = "trace=?rename,?renameat,renameat2,sync";
            let options = ["-e", "status=successful", "-e", calls];
            let output = with_mode(0o311, &mut repo::strace(&apply, &options, &trace));

            assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
            assert_eq!(fs::read(dir.join("notes.txt")).unwrap(), b"two\n");
            assert!(!pending.exists());
            let trace = fs::read_to_string(trace).unwrap();
            let at = |what: &str| trace.lines().position(|line| line.contains(what));
            let order = [at("\"notes.txt\""), at("sync()"), at("records.new")];
            assert!(
                order[0].is_some() && order.is_sorted_by(|a, b| a < b),
                "{trace}"
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            let output = with_mode(0o311, &mut apply);
            assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
            assert_eq!(fs::read(dir.join("notes.txt")).unwrap(), b"two\n");
            assert!(!pending.exists());
        }
    }
}

/// The agent deleted a file and a directory, each directly in one that you
/// can't list.
// spec(SHARE): A change in a directory that you can search and write in, but not list, is shown and applied as any other is, whether the directory is in the share or holds a shared file.
#[test]
fn a_deletion_in_a_directory_you_can_t_list_is_applied() {
    let scratch = Scratch::new("unlistable-deletion");
    let share = &scratch.share;
    let data = share.join("data");
    fs::create_dir_all(data.join("old")).unwrap();
    yours(share, "data/gone.txt", b"one\n");
    yours(share, "data/old/gone.txt", b"one\n");
    let (run, pending) = scratch.run("notes", 1);
    for path in ["data/gone.txt", "data/old/gone.txt", "data/old"] {
        record(&pending, &base(share, path));
        record(&pending, &format!("DELETE \"{path}\""));
    }
    fs::set_permissions(&data, fs::Permissions::from_mode(0o311)).unwrap();

    let output = scratch.ap(&["apply", &run]);

    fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(fs::read_dir(&data).unwrap().count(), 0);
}

/// From #3421: the agent made a symlink whose target is one name of 300
/// bytes, and a file and a symlink at paths longer than `PATH_MAX`. None of
/// them hides its ordinary change, in a plain share or a repository.
// spec(SHARE): `ap diff` and `ap apply` skip each file and symlink the agent wrote at a path too long for your host, and say why.
#[test]
fn names_and_paths_too_long_for_your_host_don_t_stop_the_diff() {
    for repository in [false, true] {
        let scratch = Scratch::new(&format!("too-long-{repository}"));
        let share = &scratch.share;
        if repository {
            repo::run(share, &["init", "-q"]);
            repo::commit(share, "README", "hello\n", "start");
        }
        let (run, pending) = scratch.run("notes", 1);
        if repository {
            repo::capture(share, &pending);
        }
        write(&pending, "main.rs", 0o644, b"one\n");
        let (target, skipped) = common::write_too_long(&pending);

        let output = scratch.ap(&["diff", &run]);

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "");
        let title = match repository {
            true => format!("branch ap/notes/{run} would carry 0 commits\n"),
            false => String::new(),
        };
        let file = "diff --git a/main.rs b/main.rs\nnew file mode 100644\n--- /dev/null\n+++ b/main.rs\n@@ -0,0 +1 @@\n+one\n";
        assert_eq!(
            stdout(&output),
            format!("{title}{skipped}{file}symlink note -> {target}\n")
        );
    }
}

/// From #3888: a directory of yours is at a path longer than `PATH_MAX`, with
/// a `.gitignore` in it that names a file the agent deleted there. The agent's
/// ordinary change shows, in a plain share and a repository.
// spec(SHARE): Your `.gitignore` files in the share decide which files are git-ignored, and ones the agent wrote don't.
#[test]
fn a_directory_of_yours_past_the_longest_path_doesn_t_stop_the_diff() {
    for repository in [false, true] {
        let scratch = Scratch::new(&format!("yours-too-long-{repository}"));
        let share = &scratch.share;
        if repository {
            repo::run(share, &["init", "-q"]);
            repo::commit(share, "README", "hello\n", "start");
        }
        let (log, base) = common::ignore_deep(share, base);
        let (run, pending) = scratch.run("notes", 1);
        if repository {
            repo::capture(share, &pending);
        }
        write(&pending, "main.rs", 0o644, b"one\n");
        record(&pending, &base);
        record(&pending, &format!("DELETE \"{log}\""));

        let output = scratch.ap(&["diff", &run]);

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "");
        let title = match repository {
            true => format!("branch ap/notes/{run} would carry 0 commits\n"),
            false => String::new(),
        };
        let file = "diff --git a/main.rs b/main.rs\nnew file mode 100644\n--- /dev/null\n+++ b/main.rs\n@@ -0,0 +1 @@\n+one\n";
        assert_eq!(
            stdout(&output),
            format!("{title}{file}skipped 1 git-ignored file\n")
        );
    }
}

/// From #3246: the agent removed or replaced directories that you closed
/// since, one of them beneath one it removed, and wrote and deleted a file in
/// another. `cache` is git-ignored. A branch can hold all of it, so there the
/// diff shows what the agent has too.
// spec(SHARE): `ap diff` and `ap apply` skip each such change, and say why.
// spec(SHARE): As an exception, where the share's root holds a `.git` directory, the changes land on the branch, and `ap diff` shows them after a line that says why it can't show yours.
// spec(SHARE): A git-ignored directory that you can't list or search counts as one git-ignored file.
// spec(SHARE): One in a directory that you can't search counts as one that isn't there.
// spec(SHARE): A directory gets no line of its own, as in `git diff`, except as below for one that you can't list or search.
#[test]
fn a_change_in_a_directory_you_can_t_reach_doesn_t_stop_the_diff() {
    let is = "you have a directory there that you can't list or search";
    let within = "it is in a directory that you can't list or search";
    let change =
        "diff --git a/main.rs b/main.rs\n--- a/main.rs\n+++ b/main.rs\n@@ -1 +1 @@\n-one\n+two\n";
    let new = |path: &str, text: &str| {
        format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+{text}\n"
        )
    };
    let pipe = "skipped pipe: it is a fifo, and special files are never applied\n";
    let plain = format!(
        "skipped conf: {is}\nskipped data/gone: {within}\nskipped data/sub/.git/config: it is under .git\nskipped data/tmp: {within}\nskipped data/x: {within}\nskipped fresh: {is}\nskipped fresh/f: {within}\nskipped fresh/link: {within}\nskipped half/sub: {is}\nskipped half/sub/g: {within}\n{change}skipped old/pgdata: {is}\nskipped pgdata: {is}\n{pipe}skipped 2 git-ignored files\n"
    );
    let [conf, tmp, x, f, g] = [
        ("conf", "conf"),
        ("data/tmp", "tmp"),
        ("data/x", "x"),
        ("fresh/f", "f"),
        ("half/sub/g", "g"),
    ]
    .map(|(path, text)| new(path, text));
    let branch = format!(
        "unreadable conf: {is}\n{conf}unreadable data/gone: {within}\nskipped data/sub/.git/config: it is under .git\nunreadable data/tmp: {within}\n{tmp}unreadable data/x: {within}\n{x}unreadable fresh: {is}\nunreadable fresh/f: {within}\n{f}skipped fresh/link: it is a symlink whose target goes through a directory you can't search\nunreadable half/sub: {is}\nunreadable half/sub/g: {within}\n{g}{change}unreadable old/pgdata: {is}\nunreadable pgdata: {is}\n{pipe}skipped 2 git-ignored files\n"
    );
    for (repository, mode) in [
        (false, 0o000),
        (false, 0o444),
        (false, 0o311),
        (true, 0o000),
    ] {
        let scratch = Scratch::new(&format!("closed-{repository}-{mode:o}"));
        let share = &scratch.share;
        if repository {
            repo::run(share, &["init", "-q"]);
            repo::commit(share, "README", "hello\n", "start");
        }
        common::open(share);
        let (run, pending) = scratch.run("notes", 1);
        if repository {
            repo::capture(share, &pending);
        }
        common::close(share, &pending, base, mode);

        let output = scratch.ap(&["diff", &run]);

        common::reopen(share);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "");
        let expected = match repository {
            true => format!("branch ap/notes/{run} would carry 0 commits\n{branch}"),
            false => plain.clone(),
        };
        assert_eq!(stdout(&output), expected, "{mode:o}");
    }
}
