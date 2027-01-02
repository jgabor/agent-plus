//! `ap apply`, from SPEC.md's `SHARE` section, for a share whose root holds
//! a `.git` directory or doesn't. Nothing here boots: a test writes a run's pending
//! directory the way the share server does, as its `cow` module describes,
//! and makes a run active the way a run process does, by holding the lock on
//! its record.

mod common;
#[path = "../../git/tests/plant/mod.rs"]
#[allow(dead_code, reason = "the tests here plant only reftables")]
mod plant;

use common::repo;

#[cfg(target_os = "linux")]
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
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
        Scratch::sharing(name, "share")
    }

    /// A scratch whose shared directory is `share`, beneath its root.
    fn sharing(name: &str, share: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("apply")
            .join(name);
        writable(&root);
        let _ = store::remove_tree(&root);
        let home = root.join("home");
        let share = root.join(share);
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

    /// Runs `ap` as `ap` does, with the `PATH` of the tests, so it finds
    /// `git`.
    fn ap_with_git(&self, args: &[&str]) -> Output {
        let path = std::env::var_os("PATH").unwrap();
        self.command(args).env("PATH", path).output().unwrap()
    }

    /// Runs `ap` with `args`, which must succeed, and returns `strace`'s
    /// output of each program it ran and each rename, removal, and sync.
    #[cfg(target_os = "linux")]
    fn traced(&self, args: &[&str]) -> String {
        let calls = "execve,?unlink,unlinkat,?rmdir,?rename,?renameat,renameat2,fsync,fdatasync";
        let trace = format!("trace={calls}");
        let output = self.strace(&["-y", "-e", "status=successful", "-e", &trace], args);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        fs::read_to_string(self.root.join("trace")).unwrap()
    }

    /// Runs `ap` with `args`, and kills it, or the `git` it runs, before the
    /// `nth` of the system calls `calls` that one of them makes on `paths`.
    #[cfg(target_os = "linux")]
    fn killed(&self, args: &[&str], calls: &str, nth: usize, paths: &[PathBuf]) {
        let trace = format!("trace={calls}");
        let inject = format!("inject={calls}:signal=KILL:when={nth}");
        let mut options = vec!["-e", &trace, "-e", &inject];
        for path in paths {
            options.extend(["-P", path.to_str().unwrap()]);
        }
        let output = self.strace(&options, args);
        assert!(!output.status.success(), "no kill at call {nth}");
    }

    /// Runs `ap` with `args` until the `nth` time it makes the system call
    /// `call`, where the host loses power. What it did to your files stays,
    /// and of its journal in `pending`, only what it had synced, before a
    /// garbled record. If it had synced any, it could change your files from
    /// then on, so each of the agent's `copies` that it hadn't synced is left
    /// empty. Says whether it got there.
    #[cfg(target_os = "linux")]
    fn loses_power(
        &self,
        args: &[&str],
        call: &str,
        nth: usize,
        pending: &Path,
        copies: &[&str],
    ) -> bool {
        let journal = &pending.join("landed");
        let trace = format!("trace=pwrite64,fsync,{call}");
        let inject = format!("inject={call}:signal=KILL:when={nth}");
        let done = "status=successful";
        let options = ["-y", "-s", "0", "-e", done, "-e", &trace, "-e", &inject];
        if self.strace(&options, args).status.success() {
            return false;
        }
        let text = fs::read_to_string(self.root.join("trace")).unwrap();
        let name = format!("<{}>", journal.display());
        let (mut written, mut synced) = (0, 0);
        for line in text.lines().filter(|line| line.contains(&name)) {
            let (call, result) = line.rsplit_once(" = ").unwrap();
            match result.parse::<u64>() {
                Ok(len) if call.contains("pwrite64(") => written += len,
                Ok(_) if call.contains("fsync(") => synced = written,
                _ => {}
            }
        }
        if synced == 0 {
            let _ = fs::remove_file(journal);
        } else if let Ok(mut journal) = fs::OpenOptions::new().append(true).open(journal) {
            journal.set_len(synced).unwrap();
            journal.write_all(b"\0\0\0\n").unwrap();
            for copy in copies {
                let copy = pending.join("tree").join(copy);
                let name = format!("<{}>", copy.display());
                let synced = |line: &str| line.contains("fsync(") && line.contains(&name);
                if copy.exists() && !text.lines().any(synced) {
                    fs::write(copy, "").unwrap();
                }
            }
        }
        true
    }

    /// Runs `ap` with `args` under `strace` with `options`, which writes to
    /// `trace`.
    #[cfg(target_os = "linux")]
    fn strace(&self, options: &[&str], args: &[&str]) -> Output {
        repo::strace(&self.command(args), options, &self.root.join("trace"))
            .output()
            .expect("this test runs `ap` under strace, which must be on PATH")
    }

    /// Runs `ap apply` on `run`, and returns what it printed, and how many
    /// bytes were read of the files at `paths`, as `repo::bytes_read` says.
    #[cfg(target_os = "linux")]
    fn apply_counted(&self, run: &str, paths: &[PathBuf]) -> (Output, u64) {
        let trace = self.root.join("trace");
        repo::bytes_read(&self.command(&["apply", run]), &trace, paths)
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
        let runs = self.runs();
        let run = runs.create(agent, started).unwrap();
        runs.create_pending(&run.name).unwrap();
        let pending = runs.create_pending_share(&run.name, root).unwrap();
        fs::create_dir(pending.join("tree")).unwrap();
        fs::write(pending.join("records"), "").unwrap();
        (run.name, pending)
    }

    /// Records a run of `agent` that shares `share`.
    fn run(&self, agent: &str, started: u128) -> (String, PathBuf) {
        self.run_sharing(agent, started, &self.share)
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.share.join(path)).unwrap()
    }

    fn exists(&self, path: &str) -> bool {
        fs::symlink_metadata(self.share.join(path)).is_ok()
    }

    /// The names in the share's directory `path`, in order.
    fn names(&self, path: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.share.join(path))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

/// Tests make directories the agent can't list or write in, which nothing
/// could delete afterwards, so a scratch makes them writable when it goes.
impl Drop for Scratch {
    fn drop(&mut self) {
        writable(&self.root);
    }
}

/// Makes every directory at or beneath `path` one you can write in, so an
/// earlier run of a test that left a read-only one can be removed.
fn writable(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.is_dir() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            writable(&entry.path());
        }
    }
}

/// Puts the agent's copy of `path`, which needn't be UTF-8, in the tree, and
/// records it.
fn write(pending: &Path, path: impl AsRef<[u8]>, mode: u32, data: &[u8]) {
    let path = path.as_ref();
    let file = pending.join("tree").join(OsStr::from_bytes(path));
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, data).unwrap();
    let mut quoted = Vec::new();
    share::records::quote(&mut quoted, path);
    let quoted = String::from_utf8(quoted).unwrap();
    record(pending, &format!("FILE{quoted} {mode:o}"));
}

/// Records that the agent changed your file at `path`, as the share server
/// does before it first changes it, and puts the agent's copy in the tree.
fn change(share: &Path, pending: &Path, path: &str, mode: u32, data: &[u8]) {
    record(pending, &base(share, path));
    write(pending, path, mode, data);
}

/// Records that the agent deleted your file at `path`.
fn delete(share: &Path, pending: &Path, path: &str) {
    record(pending, &base(share, path));
    record(pending, &format!("DELETE \"{path}\""));
}

/// Records a directory the agent made, and puts it in the tree.
fn dir(pending: &Path, path: &str, mode: u32) {
    fs::create_dir_all(pending.join("tree").join(path)).unwrap();
    record(pending, &format!("DIR \"{path}\" {mode:o}"));
}

/// Records a symlink the agent made, with the empty file the share server
/// keeps for it in the tree.
fn link(pending: &Path, path: &str, target: &str) {
    fs::write(pending.join("tree").join(path), "").unwrap();
    record(pending, &format!("SYMLINK \"{path}\" \"{target}\""));
}

/// Adds a line to a share's records, in one append, as the share server
/// does.
fn record(pending: &Path, line: &str) {
    let mut records = fs::OpenOptions::new()
        .append(true)
        .open(pending.join("records"))
        .unwrap();
    records.write_all(format!("{line}\n").as_bytes()).unwrap();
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

/// Sets the modification time of your file or directory at `path`, in seconds
/// since the epoch.
fn set_time(path: &Path, seconds: u64) {
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
    fs::File::open(path).unwrap().set_modified(time).unwrap();
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

/// Makes `ap`'s code on this thread take every filesystem for vfat, until it
/// is set again.
#[cfg(target_os = "linux")]
fn serve_as_vfat(vfat: bool) {
    share::serve_as(move |_| vfat.then_some(libc::MSDOS_SUPER_MAGIC as u32));
}

// spec(SHARE): `ap apply <agent | run>` brings them back.
// spec(SHARE): Otherwise, changed, added, and deleted files are applied to your files, even if a repository lies above or below the share.
#[test]
fn apply_lands_changed_added_and_deleted_files() {
    // A repository lies above the share.
    let scratch = Scratch::sharing("files", "repository/share");
    fs::create_dir(scratch.root.join("repository/.git")).unwrap();
    let share = &scratch.share;
    fs::write(share.join("changed.txt"), "one\n").unwrap();
    fs::write(share.join("deleted.txt"), "gone\n").unwrap();
    fs::write(share.join("same.txt"), "same\n").unwrap();
    fs::write(share.join("script"), "#!/bin/sh\n").unwrap();
    // Whatever the umask, so that only the agent's `script` changes mode.
    for path in ["same.txt", "script"] {
        fs::set_permissions(share.join(path), fs::Permissions::from_mode(0o644)).unwrap();
    }
    fs::create_dir_all(share.join("docs/deep")).unwrap();
    fs::write(share.join("docs/a.md"), "a\n").unwrap();
    fs::write(share.join("docs/deep/b.md"), "b\n").unwrap();
    // And one lies below it.
    fs::create_dir_all(share.join("vendor/lib/.git")).unwrap();
    fs::write(share.join("vendor/lib/file"), "old\n").unwrap();
    fs::write(share.join("vendor/lib/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let before = fs::metadata(share.join("same.txt"))
        .unwrap()
        .modified()
        .unwrap();
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "changed.txt", 0o644, b"two\n");
    delete(share, &pending, "deleted.txt");
    change(share, &pending, "same.txt", 0o644, b"same\n");
    change(share, &pending, "script", 0o755, b"#!/bin/sh\n");
    record(&pending, &base(share, "new"));
    dir(&pending, "new", 0o750);
    write(&pending, "new/added.txt", 0o600, b"added\n");
    record(&pending, &base(share, "latest"));
    link(&pending, "latest", "new/added.txt");
    for path in ["docs/a.md", "docs/deep/b.md", "docs/deep", "docs"] {
        delete(share, &pending, path);
    }
    change(share, &pending, "vendor/lib/file", 0o644, b"new\n");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "");
    assert_eq!(scratch.read("changed.txt"), "two\n");
    assert!(!scratch.exists("deleted.txt"));
    assert!(!scratch.exists("docs"));
    assert_eq!(scratch.read("new/added.txt"), "added\n");
    assert_eq!(mode(&share.join("new/added.txt")), 0o600);
    assert_eq!(mode(&share.join("script")), 0o755);
    assert_eq!(
        fs::read_link(share.join("latest")).unwrap(),
        Path::new("new/added.txt")
    );
    assert_eq!(scratch.read("vendor/lib/file"), "new\n");
    // A file the agent left as it was isn't written again.
    let after = fs::metadata(share.join("same.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(before, after);
    // Nothing is left beside your files, and nothing stays pending.
    assert_eq!(
        scratch.names(""),
        [
            "changed.txt",
            "latest",
            "new",
            "same.txt",
            "script",
            "vendor"
        ]
    );
    assert_eq!(scratch.names("new"), ["added.txt"]);
    assert!(!scratch.store().join("pending").join(&run).exists());
    let output = scratch.ap(&["diff", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
}

// spec(SHARE): Where a file changed on your side after the agent first changed it, or you changed or added one after the agent removed or replaced a directory above it, the agent's change to that file is not applied, `ap apply` reports it, and it stays pending.
// spec(SHARE): After `ap apply`, the only changes still pending are ones it couldn't apply, because they changed on your side too, you can't reach them, or a write failed, and `ap discard` removes them.
// spec(SHARE): `ap apply` exits 1 if anything stays pending.
#[test]
fn a_file_you_changed_too_is_reported_and_stays_pending() {
    let scratch = Scratch::new("conflict");
    let share = &scratch.share;
    fs::write(share.join("mine.txt"), "mine\n").unwrap();
    fs::create_dir(share.join("docs")).unwrap();
    fs::write(share.join("docs/old"), "old\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "mine.txt", 0o644, b"the agent's\n");
    write(&pending, "other.txt", 0o644, b"other\n");
    delete(share, &pending, "docs/old");
    delete(share, &pending, "docs");
    // You change your file, and add one to the directory the agent deleted.
    fs::write(share.join("mine.txt"), "yours, again\n").unwrap();
    fs::write(share.join("docs/new"), "new\n").unwrap();

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped docs/new: it changed on your side after the agent first changed it\n",
            "skipped mine.txt: it changed on your side after the agent first changed it\n",
        )
    );
    assert_eq!(
        stderr(&output),
        format!("ap: 2 files stay pending in run {run}, which `ap diff {run}` shows\n")
    );
    assert_eq!(scratch.read("mine.txt"), "yours, again\n");
    assert_eq!(scratch.read("other.txt"), "other\n");
    assert_eq!(scratch.read("docs/new"), "new\n");
    assert!(!scratch.exists("docs/old"));
    // Only those two stay, and stay as they were.
    let output = scratch.ap(&["diff", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped docs/new: it changed on your side after the agent first changed it\n",
            "skipped mine.txt: it changed on your side after the agent first changed it\n",
        )
    );
    let output = scratch.ap(&["apply", &run]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(scratch.read("mine.txt"), "yours, again\n");

    let output = scratch.ap(&["discard", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!scratch.store().join("pending").join(&run).exists());
    assert_eq!(scratch.read("mine.txt"), "yours, again\n");
}

/// From #1039: `ap apply` rewrites the records of a file that stays
/// pending, and a path that isn't ASCII reads back as it was.
#[test]
fn a_path_that_isn_t_ascii_stays_pending_as_it_was() {
    let scratch = Scratch::new("quoting");
    let share = &scratch.share;
    fs::write(share.join("café.txt"), "mine\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "café.txt", 0o644, b"the agent's\n");
    write(&pending, "other.txt", 0o644, b"other\n");
    fs::write(share.join("café.txt"), "yours, again\n").unwrap();

    let output = scratch.ap(&["apply", &run]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let skipped = stdout(&output);
    assert_eq!(
        skipped,
        "skipped \"caf\\303\\251.txt\": it changed on your side after the agent first changed it\n"
    );
    assert_eq!(scratch.read("other.txt"), "other\n");
    for command in ["diff", "apply"] {
        let output = scratch.ap(&[command, &run]);
        assert_eq!(stdout(&output), skipped, "{command}: {}", stderr(&output));
    }
    assert_eq!(scratch.read("café.txt"), "yours, again\n");

    let output = scratch.ap(&["discard", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!scratch.store().join("pending").join(&run).exists());
}

/// From #857: you change a file in place beneath a directory the agent
/// removed, and add one deeper down, beneath a directory its records name
/// nothing of, as they do with a directory it replaced. Neither moves the
/// times of the directory above, so each is reported and stays pending,
/// and a file you didn't change is deleted.
// spec(SHARE): Where a file changed on your side after the agent first changed it, or you changed or added one after the agent removed or replaced a directory above it, the agent's change to that file is not applied, `ap apply` reports it, and it stays pending.
#[test]
fn a_file_you_changed_beneath_a_directory_the_agent_removed_stays_pending() {
    let scratch = Scratch::new("conflict-beneath");
    let share = &scratch.share;
    fs::create_dir_all(share.join("logs/sub")).unwrap();
    fs::write(share.join("logs/notes.txt"), "notes\n").unwrap();
    fs::write(share.join("logs/old.txt"), "old\n").unwrap();
    fs::create_dir_all(share.join("cache/sub")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    for path in ["logs/notes.txt", "logs/old.txt", "logs"] {
        delete(share, &pending, path);
    }
    change(share, &pending, "cache", 0o644, b"a file\n");
    fs::write(share.join("logs/notes.txt"), "yours, again\n").unwrap();
    fs::write(share.join("logs/sub/new.txt"), "new\n").unwrap();
    fs::write(share.join("cache/sub/new.txt"), "new\n").unwrap();
    let why = "it changed on your side after the agent first changed it";
    let skipped = format!(
        "skipped cache: {why}\n\
         skipped cache/sub/new.txt: {why}\n\
         skipped logs/notes.txt: {why}\n\
         skipped logs/sub/new.txt: {why}\n"
    );

    let diff = scratch.ap(&["diff", &run]);
    let output = scratch.ap(&["apply", &run]);

    assert_eq!(diff.status.code(), Some(0), "{}", stderr(&diff));
    let old = "diff --git a/logs/old.txt b/logs/old.txt\ndeleted file mode 100644\n\
               --- a/logs/old.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n";
    let (before, after) = skipped.split_at(skipped.find("skipped logs/sub").unwrap());
    assert_eq!(stdout(&diff), format!("{before}{old}{after}"));
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stdout(&output), skipped);
    assert_eq!(scratch.read("logs/notes.txt"), "yours, again\n");
    assert_eq!(scratch.read("logs/sub/new.txt"), "new\n");
    assert_eq!(scratch.read("cache/sub/new.txt"), "new\n");
    assert!(!scratch.exists("logs/old.txt"));
    // They stay pending, and stay as they were.
    let output = scratch.ap(&["apply", &run]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stdout(&output), skipped);
    assert_eq!(scratch.read("logs/notes.txt"), "yours, again\n");
    assert_eq!(scratch.read("logs/sub/new.txt"), "new\n");
}

/// From #980: the agent replaces your directories with a file and a
/// symlink, and you change a file deep in one, in place, and add one deep
/// in the other, beside a git-ignored file. Neither moves the times of the
/// directory the agent replaced, but each directory changed on your side
/// all the same, so the agent's file and symlink are reported and stay
/// pending, as your files do. A directory you left as it was is replaced.
// spec(SHARE): The same holds for a file or symlink that the agent wrote in place of your directory, if you changed or added a file in the directory, at any depth, after the agent emptied it, or changed the directory itself, such as by removing a file directly in it.
#[test]
fn a_file_in_place_of_your_directory_where_you_changed_a_file_stays_pending() {
    let scratch = Scratch::new("conflict-replaced");
    let share = &scratch.share;
    fs::write(share.join(".gitignore"), "*.log\n").unwrap();
    for (path, data) in [
        ("cache/sub/a.txt", "a\n"),
        ("logs/deep/old.log", "old\n"),
        ("plain/a.txt", "a\n"),
    ] {
        fs::create_dir_all(share.join(path).parent().unwrap()).unwrap();
        fs::write(share.join(path), data).unwrap();
    }
    let (run, pending) = scratch.run("notes", 1);
    // The agent empties each directory before it replaces it.
    for path in [
        "cache/sub/a.txt",
        "cache/sub",
        "logs/deep/old.log",
        "logs/deep",
        "plain/a.txt",
    ] {
        delete(share, &pending, path);
    }
    change(share, &pending, "cache", 0o644, b"a file\n");
    record(&pending, &base(share, "logs"));
    link(&pending, "logs", ".gitignore");
    change(share, &pending, "plain", 0o644, b"plain\n");
    fs::write(share.join("cache/sub/a.txt"), "yours\n").unwrap();
    fs::write(share.join("logs/deep/new.txt"), "new\n").unwrap();
    let why = "it changed on your side after the agent first changed it";
    let skipped = format!(
        "skipped cache: {why}\n\
         skipped cache/sub/a.txt: {why}\n\
         skipped logs: {why}\n\
         skipped logs/deep/new.txt: {why}\n"
    );

    let diff = scratch.ap(&["diff", &run]);
    let output = scratch.ap(&["apply", &run]);

    assert_eq!(diff.status.code(), Some(0), "{}", stderr(&diff));
    assert!(stdout(&diff).starts_with(&skipped), "{}", stdout(&diff));
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let skipped = format!("{skipped}skipped 1 git-ignored file\n");
    assert_eq!(stdout(&output), skipped);
    assert_eq!(scratch.read("cache/sub/a.txt"), "yours\n");
    assert_eq!(scratch.names("logs/deep"), ["new.txt", "old.log"]);
    assert_eq!(scratch.read("plain"), "plain\n");
    // They stay pending, and stay as they were.
    let output = scratch.ap(&["apply", &run]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stdout(&output), skipped);
    assert_eq!(scratch.read("cache/sub/a.txt"), "yours\n");
    assert_eq!(scratch.names("logs/deep"), ["new.txt", "old.log"]);
}

/// From #2079: the agent wrote a file in place of one of your directories,
/// and a symlink in place of another. You set the time of the first, and
/// removed the one file in the second. Once `ap apply` removes the file the
/// agent deleted, both are empty, and both stay, each time it runs.
// spec(SHARE): The same holds for a file or symlink that the agent wrote in place of your directory, if you changed or added a file in the directory, at any depth, after the agent emptied it, or changed the directory itself, such as by removing a file directly in it.
// spec(SHARE): Your directory then stays, even with nothing left in it.
#[test]
fn your_changed_directory_in_place_of_a_skipped_file_stays_once_it_is_empty() {
    let scratch = Scratch::new("conflict-emptied");
    let share = &scratch.share;
    for (dir, file) in [("d", "x"), ("e", "y")] {
        let dir = share.join(dir);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(file), "yours\n").unwrap();
        // So that removing the file moves the time, however soon it is.
        set_time(&dir, 0);
    }
    let (run, pending) = scratch.run("notes", 1);
    // The agent empties each directory before it replaces it.
    delete(share, &pending, "d/x");
    change(share, &pending, "d", 0o644, b"the agent's\n");
    delete(share, &pending, "e/y");
    record(&pending, &base(share, "e"));
    link(&pending, "e", "d");
    set_time(&share.join("d"), 1);
    fs::remove_file(share.join("e/y")).unwrap();

    let why = "it changed on your side after the agent first changed it";
    for _ in 0..2 {
        let output = scratch.ap(&["apply", &run]);
        assert_eq!(
            stdout(&output),
            format!("skipped d: {why}\nskipped e: {why}\n")
        );
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(scratch.names(""), ["d", "e"]);
        assert!(scratch.names("d").is_empty());
        assert!(scratch.names("e").is_empty());
    }
}

/// From #3080: `ap apply` skips each of the agent's entries here for a reason
/// that isn't a change on your side, and it applies the last removal. The
/// agent emptied each directory first, and then you set its time. Each
/// stays, though nothing is left in it, and one you left as it was goes.
// spec(SHARE): Where the agent removed or replaced your directory, `ap apply` leaves each directory at or beneath that path that you changed or added since, even an empty one, whatever it does with the agent's change there.
#[test]
fn your_changed_directory_stays_whatever_becomes_of_the_agent_s_entry() {
    let scratch = Scratch::new("changed-directory");
    let share = &scratch.share;
    fs::write(share.join(".gitignore"), "/ignored\n").unwrap();
    let changed = ["d", "ignored", "large", "pipe", "removed"];
    for path in changed.iter().chain(&["untouched"]) {
        fs::create_dir(share.join(path)).unwrap();
    }
    fs::write(share.join("d/x"), "yours\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    delete(share, &pending, "d/x");
    for path in ["d", "untouched"] {
        record(&pending, &base(share, path));
        link(&pending, path, "/elsewhere");
    }
    change(share, &pending, "ignored", 0o644, b"ignored\n");
    change(share, &pending, "large", 0o644, b"");
    let large = fs::OpenOptions::new()
        .write(true)
        .open(pending.join("tree/large"))
        .unwrap();
    large.set_len((512 << 20) + 1).unwrap();
    record(&pending, &base(share, "pipe"));
    record(&pending, "FIFO \"pipe\" 644");
    delete(share, &pending, "removed");
    for path in changed {
        set_time(&share.join(path), 0);
    }

    let output = scratch.ap(&["apply", &run]);

    let leaves = "it is a symlink whose target leaves the share";
    assert_eq!(
        stdout(&output),
        format!(
            "skipped d: {leaves}\n\
             skipped large: it is larger than 512 MiB\n\
             skipped pipe: it is a fifo, and special files are never applied\n\
             skipped untouched: {leaves}\n\
             skipped 1 git-ignored file\n"
        )
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        scratch.names(""),
        [".gitignore", "d", "ignored", "large", "pipe", "removed"]
    );
    assert!(scratch.names("d").is_empty());
}

/// From #3080: the agent replaced one of your directories, removed another,
/// and made a file and removed it again. You made a directory in the first,
/// one deep in the second, and one where the file was. Each stays, each
/// time `ap apply` runs, and one you left as it was goes from beside them.
// spec(SHARE): Where the agent removed or replaced your directory, `ap apply` leaves each directory at or beneath that path that you changed or added since, even an empty one, whatever it does with the agent's change there.
#[test]
fn a_directory_you_added_where_the_agent_replaced_yours_stays() {
    let scratch = Scratch::new("added-directory");
    let share = &scratch.share;
    for path in ["d/old", "f/sub"] {
        fs::create_dir_all(share.join(path)).unwrap();
    }
    let (run, pending) = scratch.run("notes", 1);
    // The agent empties each directory before it replaces or removes it.
    delete(share, &pending, "d/old");
    change(share, &pending, "d", 0o644, b"the agent's\n");
    delete(share, &pending, "f/sub");
    delete(share, &pending, "f");
    delete(share, &pending, "made");
    for path in ["d/new", "f/sub/new", "made"] {
        fs::create_dir(share.join(path)).unwrap();
    }

    let why = "it changed on your side after the agent first changed it";
    for _ in 0..2 {
        let output = scratch.ap(&["apply", &run]);
        assert_eq!(stdout(&output), format!("skipped d: {why}\n"));
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(scratch.names(""), ["d", "f", "made"]);
        assert_eq!(scratch.names("d"), ["new"]);
        assert_eq!(scratch.names("f/sub"), ["new"]);
    }
}

/// The agent replaced your directory, and you made one deep in it, which
/// doesn't move the times of the one the agent replaced. That one changed
/// on your side all the same, so the agent's file is skipped, as `ap diff`
/// says, and stays pending.
// spec(SHARE): A directory in it that you changed or added counts as a file there does.
#[test]
fn a_directory_you_added_deep_in_one_the_agent_replaced_is_a_change_on_your_side() {
    let scratch = Scratch::new("added-deep");
    let share = &scratch.share;
    fs::create_dir_all(share.join("d/sub")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    delete(share, &pending, "d/sub");
    change(share, &pending, "d", 0o644, b"the agent's\n");
    fs::create_dir(share.join("d/sub/new")).unwrap();

    let skipped = "skipped d: it changed on your side after the agent first changed it\n";
    let diff = scratch.ap(&["diff", &run]);
    assert_eq!(diff.status.code(), Some(0), "{}", stderr(&diff));
    assert_eq!(stdout(&diff), skipped);
    for _ in 0..2 {
        let output = scratch.ap(&["apply", &run]);
        assert_eq!(stdout(&output), skipped);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(scratch.names("d/sub"), ["new"]);
    }
}

/// You make a directory once `ap apply` has removed yours, and before it
/// lands the agent's file there. A FIFO stands in for that file, so `ap`
/// can't go on until yours is made. The file fails to land, and the next
/// `ap apply` finds your directory changed on your side, and leaves it.
// spec(SHARE): Where the agent removed or replaced your directory, `ap apply` leaves each directory at or beneath that path that you changed or added since, even an empty one, whatever it does with the agent's change there.
#[test]
fn a_directory_you_make_while_apply_replaces_yours_stays() {
    let scratch = Scratch::new("added-meanwhile");
    let share = &scratch.share;
    fs::create_dir(share.join("d")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "d", 0o644, b"");
    let file = pending.join("tree/d");
    fs::remove_file(&file).unwrap();
    common::mkfifo(&file);

    let mut apply = (scratch.command(&["apply", &run]))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let fifo = common::open_once_read("ap apply's read of the agent's file", &file, || {
        apply.try_wait().unwrap().is_some()
    });
    let fifo = fifo.expect("`ap apply` ended before it read the agent's file");
    fs::create_dir(share.join("d")).unwrap();
    drop(fifo);
    let output = apply.wait_with_output().unwrap();

    assert!(stdout(&output).starts_with("failed d: "), "{output:?}");
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(scratch.names("d").is_empty());
    fs::remove_file(&file).unwrap();
    fs::write(&file, "the agent's\n").unwrap();
    let output = scratch.ap(&["apply", &run]);
    let why = "it changed on your side after the agent first changed it";
    assert_eq!(stdout(&output), format!("skipped d: {why}\n"));
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(scratch.names("d").is_empty());
}

/// The disk fills up once `ap apply` has written what it is about to do, so
/// neither its note that it removed your directory nor the agent's file
/// lands. The next one still knows that you changed nothing, and lands the
/// file.
#[cfg(target_os = "linux")]
#[test]
fn a_directory_apply_removed_on_a_full_disk_is_no_change_on_your_side() {
    let scratch = Scratch::new("removed-full");
    let share = &scratch.share;
    fs::create_dir(share.join("d")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "d", 0o644, b"the agent's\n");

    let journal = pending.join("landed");
    let options = [
        "-P",
        journal.to_str().unwrap(),
        "-P",
        share.to_str().unwrap(),
        "-e",
        "trace=pwrite64,renameat",
        "-e",
        "inject=pwrite64:error=ENOSPC:when=2+",
        "-e",
        "inject=renameat:error=ENOSPC",
    ];
    let output = scratch.strace(&options, &["apply", &run]);

    let trace = fs::read_to_string(scratch.root.join("trace")).unwrap();
    for call in ["pwrite64(", "renameat("] {
        let failed = |line: &str| line.contains(call) && line.contains("(INJECTED)");
        assert!(trace.lines().any(failed), "{trace}");
    }
    assert!(stdout(&output).starts_with("failed d: "), "{output:?}");
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(!scratch.exists("d"));
    let output = scratch.ap(&["apply", &run]);
    assert_eq!(stdout(&output), "");
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(scratch.read("d"), "the agent's\n");
}

/// `ap apply` can't empty your directory, because one in it is read-only,
/// so the agent's file can't take its place. You changed neither, so the
/// next one tries again and fails the same way, and takes neither for one
/// that you changed or added.
#[test]
fn your_directory_that_apply_can_t_empty_is_no_change_on_your_side() {
    let scratch = Scratch::new("unemptied");
    let share = &scratch.share;
    fs::create_dir_all(share.join("d/sub")).unwrap();
    fs::write(share.join("d/sub/y"), "yours\n").unwrap();
    let read_only = fs::Permissions::from_mode(0o555);
    fs::set_permissions(share.join("d/sub"), read_only).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    delete(share, &pending, "d/sub/y");
    delete(share, &pending, "d/sub");
    change(share, &pending, "d", 0o644, b"the agent's\n");

    for _ in 0..2 {
        let output = scratch.ap(&["apply", &run]);
        let printed = stdout(&output);
        let lines: Vec<&str> = printed.lines().collect();
        assert_eq!(lines.len(), 2, "{printed}");
        assert!(lines[0].starts_with("failed d: "), "{printed}");
        assert!(lines[1].starts_with("failed d/sub/y: "), "{printed}");
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(scratch.read("d/sub/y"), "yours\n");
    }
}

/// Only a file `ap apply` itself landed is exempt from the check, not one
/// you changed to match the agent's, and not one it can't read.
#[test]
fn a_file_you_changed_to_the_agent_s_or_can_t_read_is_still_reported() {
    let scratch = Scratch::new("conflict-same");
    let share = &scratch.share;
    fs::write(share.join("same"), "one\n").unwrap();
    fs::write(share.join("locked"), "one\n").unwrap();
    // So that your write, of the same size, moves the time, however soon it is.
    set_time(&share.join("same"), 0);
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "same", 0o644, b"two\n");
    change(share, &pending, "locked", 0o644, b"two\n");
    write(&pending, "other", 0o644, b"other\n");
    fs::write(share.join("same"), "two\n").unwrap();
    fs::write(share.join("locked"), "yours\n").unwrap();
    fs::set_permissions(share.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();

    let output = scratch.ap(&["apply", &run]);

    fs::set_permissions(share.join("locked"), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped locked: it changed on your side after the agent first changed it\n",
            "skipped same: it changed on your side after the agent first changed it\n",
        )
    );
    assert_eq!(scratch.read("locked"), "yours\n");
    assert_eq!(scratch.read("other"), "other\n");
}

/// From #3375: a rename needs no read of the file it replaces, so one of
/// yours that you can't read is replaced as any other is, even one with the
/// agent's mode and size.
// spec(SHARE): Otherwise, changed, added, and deleted files are applied to your files, even if a repository lies above or below the share.
#[test]
fn a_file_of_yours_you_can_t_read_is_replaced_if_you_didn_t_change_it() {
    let scratch = Scratch::new("yours-unreadable");
    let share = &scratch.share;
    for name in ["file", "link", "same-size"] {
        fs::write(share.join(name), "yours\n").unwrap();
        fs::set_permissions(share.join(name), fs::Permissions::from_mode(0o000)).unwrap();
    }
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "file", 0o755, b"the agent's\n");
    record(&pending, &base(share, "link"));
    link(&pending, "link", "file");
    change(share, &pending, "same-size", 0o000, b"agent\n");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(stdout(&output), "", "{}", stderr(&output));
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(scratch.read("file"), "the agent's\n");
    assert_eq!(mode(&share.join("file")), 0o755);
    assert_eq!(
        fs::read_link(share.join("link")).unwrap(),
        Path::new("file")
    );
    assert_eq!(mode(&share.join("same-size")), 0o000);
    fs::set_permissions(share.join("same-size"), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(scratch.read("same-size"), "agent\n");
    assert!(!pending.exists());
}

// spec(SHARE): Nothing is ever applied under a path component that matches `.git` case-insensitively, in any repository, including nested ones.
// spec(SHARE): As in an `rw` share, a name matches `.git` or one of those entries without its trailing dots, and without the code points that macOS filesystems ignore.
#[test]
fn nothing_is_applied_under_git() {
    let scratch = Scratch::new("git");
    let share = &scratch.share;
    fs::create_dir_all(share.join("vendor/lib/.git")).unwrap();
    fs::write(share.join("vendor/lib/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::create_dir_all(share.join("old/lib/.git/refs/heads")).unwrap();
    fs::write(share.join("old/lib/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "vendor/lib/.git/HEAD", 0o644, b"0000\n");
    // The agent deletes a directory that holds a repository.
    delete(share, &pending, "old");
    write(
        &pending,
        "vendor/lib/.git/hooks/pre-commit",
        0o755,
        b"#!/bin/sh\n",
    );
    write(&pending, "vendor/lib/.GIT/config", 0o644, b"[core]\n");
    record(&pending, &base(share, "sub"));
    dir(&pending, "sub", 0o755);
    write(&pending, "sub/.Git", 0o644, b"gitdir: /etc\n");
    // HFS+ ignores some code points in names, and vfat ignores trailing
    // dots, so each of these is `.git` there.
    write(&pending, "hfs/.g\u{200c}it/config", 0o644, b"[core]\n");
    write(&pending, "vfat/.git./config", 0o644, b"[core]\n");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped \"hfs/.g\\342\\200\\214it/config\": it is under .git\n",
            "skipped old/lib/.git/HEAD: it is under .git\n",
            "skipped sub/.Git: it is under .git\n",
            "skipped vendor/lib/.GIT/config: it is under .git\n",
            "skipped vendor/lib/.git/HEAD: it is under .git\n",
            "skipped vendor/lib/.git/hooks/pre-commit: it is under .git\n",
            "skipped vfat/.git./config: it is under .git\n",
        )
    );
    assert!(!scratch.exists("hfs"));
    assert!(!scratch.exists("vfat"));
    assert_eq!(
        scratch.read("vendor/lib/.git/HEAD"),
        "ref: refs/heads/main\n"
    );
    assert_eq!(scratch.names("vendor/lib"), [".git"]);
    assert_eq!(scratch.names("vendor/lib/.git"), ["HEAD"]);
    assert!(!scratch.exists("sub/.Git"));
    assert_eq!(scratch.names("old/lib/.git"), ["HEAD", "refs"]);
    assert_eq!(scratch.names("old/lib/.git/refs"), ["heads"]);
    // Left out on purpose, so none of it stays pending.
    assert!(!scratch.store().join("pending").join(&run).exists());
}

// spec(SHARE): Nothing is ever applied under a path component that matches `.git` case-insensitively, in any repository, including nested ones.
// spec(SHARE): On vfat, a new name that could open as `.git` counts as it, as in an `rw` share.
// spec(SHARE): On vfat, each name that the agent wrote at or beneath counts as the one of those entries that it could open as, such as `H EAD`, which opens as `HEAD` too when vfat is mounted with `nonumtail`.
// spec(SHARE): That holds even where you have an entry of that name, because vfat can shorten the name anew when `ap apply` replaces it.
#[cfg(target_os = "linux")]
#[test]
fn a_new_name_that_vfat_could_open_as_git_s_is_not_applied_there() {
    use std::collections::BTreeMap;

    // Mounting vfat takes root, so this thread takes every filesystem for it.
    for vfat in [true, false] {
        let scratch = Scratch::new(&format!("vfat-{vfat}"));
        let share = &scratch.share;
        for dir in ["bare/objects", "bare/refs", "headed", "yours/.g\u{131}t"] {
            fs::create_dir_all(share.join(dir)).unwrap();
        }
        fs::write(share.join("headed/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir(share.join("remade")).unwrap();
        fs::write(share.join("remade/re fs"), "yours\n").unwrap();
        let (_, pending) = scratch.run("notes", 1);
        // The agent puts a directory in place of your file.
        record(&pending, &base(share, "remade/re fs"));
        dir(&pending, "remade/re fs", 0o755);
        let git = "it is under .git";
        let bare = "it is in a bare repository";
        // Each new file, and why it is skipped on vfat, if it is.
        let files = [
            (&b"bare/H EAD"[..], Some(bare)),
            (b"bare/config", Some(bare)),
            (b"headed/commond\xddr", Some(bare)),
            (b"new/c/HE AD", Some(bare)),
            (b"new/c/o bjects/a", Some(bare)),
            (b"new/c/re fs/a", Some(bare)),
            (b"remade/HEAD", Some(bare)),
            (b"remade/objects/a", Some(bare)),
            (b"remade/re fs/a", Some(bare)),
            // 0xDD is a dotted capital `I` in `iso8859-9`, and an `i` in
            // lowercase.
            (b".g\xddt/config", Some(git)),
            (b"new/a/.G\xddT./config", Some(git)),
            ("new/b/.g\u{130}t".as_bytes(), Some(git)),
            (b"new/d/:002egit/config", Some(git)),
            // One file completes no bare repository, and these names open as
            // none of git's.
            (b"new/HE AD", None),
            (b"new/g it/config", None),
            (b"new/common dir", None),
            // Your directory has a name of its own.
            ("yours/.g\u{131}t/file".as_bytes(), None),
        ];
        let skipped = |path: &[u8], why: &str| {
            let mut line = b"skipped ".to_vec();
            ap::pending::quote(&mut line, b"", path);
            line.extend(format!(": {why}\n").bytes());
            line
        };
        let replaced = &b"remade/re fs"[..];
        let mut expected = BTreeMap::new();
        if vfat {
            expected.insert(replaced, skipped(replaced, bare));
        }
        for (path, why) in files {
            write(&pending, path, 0o644, b"the agent's\n");
            if let Some(why) = why.filter(|_| vfat) {
                expected.insert(path, skipped(path, why));
            }
        }
        let expected: Vec<u8> = expected.into_values().flatten().collect();

        serve_as_vfat(vfat);
        let applied = ap::pending::Share {
            root: share,
            dir: &pending,
        }
        .apply()
        .unwrap();

        assert_eq!(
            String::from_utf8_lossy(&applied.text),
            String::from_utf8_lossy(&expected),
            "vfat: {vfat}"
        );
        assert_eq!(applied.pending, 0);
        assert_eq!(share.join("remade/re fs").is_file(), vfat);
        for (path, why) in files {
            let landed = share.join(OsStr::from_bytes(path)).exists();
            assert_eq!(landed, !vfat || why.is_none(), "{}", path.escape_ascii());
        }
    }
}

/// You can't look in `Shut`, so what the agent made there stays pending. Its
/// names count as vfat could open them only where `Shut` is on vfat, and then
/// they complete a bare repository in `shut`, which counts as the same
/// directory.
// spec(SHARE): On vfat, a new name that could open as `.git` counts as it, as in an `rw` share.
// spec(SHARE): `ap diff` and `ap apply` skip each such change, and say why.
#[cfg(target_os = "linux")]
#[test]
fn a_name_that_vfat_could_open_as_git_s_stays_pending_where_you_can_t_look() {
    for vfat in [true, false] {
        let scratch = Scratch::new(&format!("vfat-shut-{vfat}"));
        let shut = scratch.share.join("Shut");
        fs::create_dir(&shut).unwrap();
        let (_, pending) = scratch.run("notes", 1);
        for path in [
            &b"Shut/.g\xddt/config"[..],
            b"Shut/x/H EAD",
            b"shut/x/objects/a",
            b"shut/x/refs/a",
        ] {
            write(&pending, path, 0o644, b"the agent's\n");
        }
        serve_as_vfat(vfat);
        let apply = |mode| {
            fs::set_permissions(&shut, fs::Permissions::from_mode(mode)).unwrap();
            let applied = ap::pending::Share {
                root: &scratch.share,
                dir: &pending,
            }
            .apply()
            .unwrap();
            fs::set_permissions(&shut, fs::Permissions::from_mode(0o755)).unwrap();
            (String::from_utf8(applied.text).unwrap(), applied.pending)
        };

        let within = "it is in a directory that you can't list or search";
        let mut skipped =
            format!("skipped \"Shut/.g\\335t/config\": {within}\nskipped Shut/x/H EAD: {within}\n");
        if vfat {
            let bare = "it is in a bare repository";
            skipped +=
                &format!("skipped shut/x/objects/a: {bare}\nskipped shut/x/refs/a: {bare}\n");
        }
        assert_eq!(apply(0o000), (skipped, 2), "vfat: {vfat}");
        assert_eq!(scratch.exists("shut/x/refs/a"), !vfat);

        let skipped = match vfat {
            true => "skipped \"Shut/.g\\335t/config\": it is under .git\n",
            false => "",
        };
        assert_eq!(apply(0o755), (skipped.to_owned(), 0), "vfat: {vfat}");
        assert!(scratch.exists("Shut/x/H EAD"));
    }
}

// spec(SHARE): Nothing is applied to your files at or beneath a directory that holds `HEAD`, and either `commondir` or both `objects` and `refs`, because that is how git finds a bare repository.
// spec(SHARE): That counts what you have there and what the agent made there, with the agent's names matched case-insensitively, so nothing the agent wrote becomes a bare repository.
// spec(SHARE): As in an `rw` share, a name matches `.git` or one of those entries without its trailing dots, and without the code points that macOS filesystems ignore.
#[test]
fn nothing_is_applied_in_a_bare_repository() {
    let scratch = Scratch::new("bare");
    let share = &scratch.share;
    // Your bare repository, with an empty directory git needs.
    fs::create_dir_all(share.join("repo.git/objects")).unwrap();
    fs::create_dir_all(share.join("repo.git/refs/heads")).unwrap();
    fs::write(share.join("repo.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    // A directory of yours that the agent turns into one.
    fs::create_dir(share.join("src")).unwrap();
    fs::write(share.join("src/main.rs"), "fn main() {}\n").unwrap();
    // A directory with only a `HEAD` isn't one.
    fs::create_dir(share.join("notes")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "repo.git/HEAD", 0o644, b"0000\n");
    write(&pending, "repo.git/config", 0o644, b"[core]\n");
    write(&pending, "repo.git/hooks/pre-commit", 0o755, b"#!/bin/sh\n");
    record(&pending, &base(share, "repo.git/refs"));
    record(&pending, "DELETE \"repo.git/refs\"");
    write(&pending, "src/HEAD", 0o644, b"ref: refs/heads/main\n");
    dir(&pending, "src/objects", 0o755);
    write(&pending, "src/refs/heads/main", 0o644, b"0000\n");
    write(&pending, "src/config", 0o644, b"[core]\n");
    change(
        share,
        &pending,
        "src/main.rs",
        0o644,
        b"fn main() { run() }\n",
    );
    // A worktree's git directory, named in another case.
    dir(&pending, "wt", 0o755);
    write(&pending, "wt/Head", 0o644, b"0000\n");
    write(&pending, "wt/CommonDir", 0o644, b"..\n");
    write(&pending, "wt/config", 0o644, b"[core]\n");
    // Named with the long s, which a directory with casefold folds to `s`.
    dir(&pending, "ls", 0o755);
    write(&pending, "ls/HEAD", 0o644, b"ref: refs/heads/main\n");
    dir(&pending, "ls/object\u{17f}", 0o755);
    dir(&pending, "ls/ref\u{17f}", 0o755);
    write(&pending, "ls/config", 0o644, b"[core]\n");
    // Named with trailing dots, which vfat ignores, and with a code point
    // that HFS+ ignores.
    write(&pending, "vfat/HEAD.", 0o644, b"0000\n");
    write(&pending, "vfat/commondir.", 0o644, b"..\n");
    write(&pending, "hfs/HEAD", 0o644, b"0000\n");
    write(&pending, "hfs/common\u{200c}dir", 0o644, b"..\n");
    write(&pending, "notes/HEAD", 0o644, b"a note\n");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped hfs/HEAD: it is in a bare repository\n",
            "skipped \"hfs/common\\342\\200\\214dir\": it is in a bare repository\n",
            "skipped ls/HEAD: it is in a bare repository\n",
            "skipped ls/config: it is in a bare repository\n",
            "skipped repo.git/HEAD: it is in a bare repository\n",
            "skipped repo.git/config: it is in a bare repository\n",
            "skipped repo.git/hooks/pre-commit: it is in a bare repository\n",
            "skipped src/HEAD: it is in a bare repository\n",
            "skipped src/config: it is in a bare repository\n",
            "skipped src/main.rs: it is in a bare repository\n",
            "skipped src/refs/heads/main: it is in a bare repository\n",
            "skipped vfat/HEAD.: it is in a bare repository\n",
            "skipped vfat/commondir.: it is in a bare repository\n",
            "skipped wt/CommonDir: it is in a bare repository\n",
            "skipped wt/Head: it is in a bare repository\n",
            "skipped wt/config: it is in a bare repository\n",
        )
    );
    assert_eq!(scratch.names("repo.git"), ["HEAD", "objects", "refs"]);
    assert_eq!(scratch.read("repo.git/HEAD"), "ref: refs/heads/main\n");
    assert_eq!(scratch.names("repo.git/refs"), ["heads"]);
    assert_eq!(scratch.names("src"), ["main.rs"]);
    assert_eq!(scratch.read("src/main.rs"), "fn main() {}\n");
    assert!(!scratch.exists("wt"));
    assert!(!scratch.exists("ls"));
    assert!(!scratch.exists("hfs"));
    assert!(!scratch.exists("vfat"));
    assert_eq!(scratch.read("notes/HEAD"), "a note\n");
    // Left out on purpose, so none of it stays pending.
    assert!(!scratch.store().join("pending").join(&run).exists());
}

// spec(SHARE): That counts what you have there and what the agent made there, with the agent's names matched case-insensitively, so nothing the agent wrote becomes a bare repository.
#[test]
fn a_bare_repository_under_two_spellings_of_a_directory_isn_t_applied() {
    let scratch = Scratch::new("bare-spellings");
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "x/HEAD", 0o644, b"ref: refs/heads/main\n");
    write(&pending, "x/config", 0o644, b"[core]\n");
    write(&pending, "X/objects/a", 0o644, b"a\n");
    write(&pending, "X/refs/a", 0o644, b"0000\n");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped X/objects/a: it is in a bare repository\n",
            "skipped X/refs/a: it is in a bare repository\n",
            "skipped x/HEAD: it is in a bare repository\n",
            "skipped x/config: it is in a bare repository\n",
        )
    );
    assert!(scratch.names("").is_empty());
}

/// A directory along the way can have two spellings too, and one named only
/// with dots isn't the share's root.
// spec(SHARE): The names of the directories above one of those entries match the same way, and however their accented letters are encoded, so what the agent made in `x` and in `X.` counts as in one directory.
#[test]
fn a_directory_s_name_matches_as_a_bare_repository_s_entries_do() {
    let scratch = Scratch::new("bare-directories");
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, ".../HEAD", 0o644, b"0000\n");
    write(&pending, ".../commondir", 0o644, b"..\n");
    write(&pending, "lib/x/HEAD", 0o644, b"0000\n");
    write(&pending, "LIB./X./objects/a", 0o644, b"a\n");
    write(&pending, "li\u{200c}b/\u{200c}x/refs/a", 0o644, b"0000\n");
    write(&pending, "lib/y/refs/a", 0o644, b"a\n");
    write(&pending, "caf\u{e9}/HEAD", 0o644, b"0000\n");
    write(&pending, "cafe\u{301}/commondir", 0o644, b"..\n");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped .../HEAD: it is in a bare repository\n",
            "skipped .../commondir: it is in a bare repository\n",
            "skipped LIB./X./objects/a: it is in a bare repository\n",
            "skipped \"cafe\\314\\201/commondir\": it is in a bare repository\n",
            "skipped \"caf\\303\\251/HEAD\": it is in a bare repository\n",
            "skipped lib/x/HEAD: it is in a bare repository\n",
            "skipped \"li\\342\\200\\214b/\\342\\200\\214x/refs/a\": it is in a bare repository\n",
        )
    );
    assert_eq!(scratch.names(""), ["lib"]);
    assert_eq!(scratch.names("lib"), ["y"]);
    assert_eq!(scratch.read("lib/y/refs/a"), "a\n");
}

// spec(SHARE): That counts the names along the share's own path on your host, so nothing is applied to your files in a share at or beneath a `.git` directory.
#[test]
fn nothing_is_applied_in_a_share_that_is_git() {
    let scratch = Scratch::sharing("git-root", ".Git");
    fs::write(scratch.share.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "config", 0o644, b"[core]\n");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "skipped config: it is under .git\n");
    assert!(!scratch.exists("config"));
}

// spec(SHARE): That counts the names along the share's own path on your host, so nothing is applied to your files in a share at or beneath a `.git` directory.
#[test]
fn nothing_is_applied_in_a_share_beneath_git() {
    let scratch = Scratch::sharing("git-above", ".GIT/hooks");
    let share = &scratch.share;
    // Not what git finds a bare repository by, so only its name keeps it.
    fs::write(scratch.root.join(".GIT/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(share.join("pre-push"), "#!/bin/sh\n").unwrap();
    fs::write(share.join("sample"), "#!/bin/sh\n").unwrap();
    fs::create_dir(share.join("old")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "pre-commit", 0o755, b"#!/bin/sh\nrun\n");
    change(share, &pending, "pre-push", 0o755, b"#!/bin/sh\nrun\n");
    delete(share, &pending, "sample");
    delete(share, &pending, "old");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped pre-commit: it is under .git\n",
            "skipped pre-push: it is under .git\n",
            "skipped sample: it is under .git\n",
        )
    );
    assert_eq!(scratch.names(""), ["old", "pre-push", "sample"]);
    assert_eq!(scratch.read("pre-push"), "#!/bin/sh\n");
    // Left out on purpose, so none of it stays pending.
    assert!(!scratch.store().join("pending").join(&run).exists());
}

// spec(SHARE): Nothing is applied to your files at or beneath a directory that holds `HEAD`, and either `commondir` or both `objects` and `refs`, because that is how git finds a bare repository.
#[test]
fn nothing_is_applied_in_a_share_that_is_a_bare_repository() {
    let scratch = Scratch::sharing("bare-root", "repo.git");
    let share = &scratch.share;
    fs::create_dir(share.join("objects")).unwrap();
    fs::create_dir(share.join("refs")).unwrap();
    fs::write(share.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "config", 0o644, b"[core]\n");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "skipped config: it is in a bare repository\n"
    );
    assert!(!scratch.exists("config"));
}

// spec(SHARE): Nothing is applied to your files at or beneath a directory that holds `HEAD`, and either `commondir` or both `objects` and `refs`, because that is how git finds a bare repository.
#[test]
fn nothing_is_applied_in_a_share_beneath_a_bare_repository() {
    let scratch = Scratch::sharing("bare-above", "repo.git/hooks");
    let repo = scratch.root.join("repo.git");
    fs::create_dir(repo.join("objects")).unwrap();
    fs::create_dir(repo.join("refs")).unwrap();
    fs::write(repo.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "pre-commit", 0o755, b"#!/bin/sh\n");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "skipped pre-commit: it is in a bare repository\n"
    );
    assert!(!scratch.exists("pre-commit"));
}

// spec(SHARE): Nothing is applied to your files at or beneath a directory that holds `HEAD`, and either `commondir` or both `objects` and `refs`, because that is how git finds a bare repository.
// spec(SHARE): That counts what you have there and what the agent made there, with the agent's names matched case-insensitively, so nothing the agent wrote becomes a bare repository.
#[test]
fn a_bare_repository_and_a_file_don_t_replace_each_other() {
    let scratch = Scratch::new("bare-replace");
    let share = &scratch.share;
    fs::create_dir_all(share.join("repo.git/objects")).unwrap();
    fs::create_dir_all(share.join("repo.git/refs")).unwrap();
    fs::write(share.join("repo.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(share.join("notes"), "yours\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    // The agent puts a file in place of your bare repository.
    change(share, &pending, "repo.git", 0o644, b"a file\n");
    // And a bare repository in place of your file.
    record(&pending, &base(share, "notes"));
    dir(&pending, "notes", 0o755);
    write(&pending, "notes/HEAD", 0o644, b"0000\n");
    write(&pending, "notes/commondir", 0o644, b"..\n");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped notes: it is in a bare repository\n",
            "skipped notes/HEAD: it is in a bare repository\n",
            "skipped notes/commondir: it is in a bare repository\n",
            "skipped repo.git: it is in a bare repository\n",
            "skipped repo.git/HEAD: it is in a bare repository\n",
        )
    );
    assert_eq!(scratch.names("repo.git"), ["HEAD", "objects", "refs"]);
    assert_eq!(scratch.read("notes"), "yours\n");
    assert!(!scratch.store().join("pending").join(&run).exists());
}

// spec(SHARE): Symlinks are never followed.
// spec(SHARE): A symlink is applied only if its target stays inside the share.
// spec(SHARE): Special files are never applied.
#[test]
fn symlinks_are_never_followed_and_special_files_never_applied() {
    let scratch = Scratch::new("symlinks");
    let share = &scratch.share;
    let outside = scratch.root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::create_dir(share.join("docs")).unwrap();
    symlink(&outside, share.join("hop")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    link(&pending, "inside", "a/b");
    link(&pending, "escape", "../outside");
    link(&pending, "absolute", "/etc/passwd");
    link(&pending, "through", "hop/file");
    fs::write(pending.join("tree/pipe"), "").unwrap();
    record(&pending, "FIFO \"pipe\" 644");
    fs::write(pending.join("tree/null"), "").unwrap();
    record(&pending, "CHAR \"null\" 666 1 3");
    // The agent writes beneath `hop`, which the agent saw as your symlink,
    // and beneath `docs`, which becomes a symlink after the run.
    write(&pending, "hop/file", 0o644, b"not for outside\n");
    write(&pending, "docs/file", 0o644, b"not for outside\n");
    fs::remove_dir(share.join("docs")).unwrap();
    symlink(&outside, share.join("docs")).unwrap();

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped absolute: it is a symlink whose target leaves the share\n",
            "failed docs/file: a directory on its way is a symlink on your side\n",
            "skipped escape: it is a symlink whose target leaves the share\n",
            "failed hop/file: a directory on its way is a symlink on your side\n",
            "skipped null: it is a char, and special files are never applied\n",
            "skipped pipe: it is a fifo, and special files are never applied\n",
            "skipped through: it is a symlink whose target goes through a symlink\n",
        )
    );
    assert_eq!(
        stderr(&output),
        format!("ap: 2 files stay pending in run {run}, which `ap diff {run}` shows\n")
    );
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    assert_eq!(
        fs::read_link(share.join("inside")).unwrap(),
        Path::new("a/b")
    );
    assert_eq!(scratch.names(""), ["docs", "hop", "inside"]);
    // The writes that failed stay pending, and nothing else does.
    let output = scratch.ap(&["diff", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("+++ b/docs/file\n")
            && stdout(&output).contains("+++ b/hop/file\n"),
        "{}",
        stdout(&output)
    );
    assert!(!stdout(&output).contains("skipped"), "{}", stdout(&output));
    // Once `docs` is a directory again, the write lands.
    fs::remove_file(share.join("docs")).unwrap();
    fs::create_dir(share.join("docs")).unwrap();
    let output = scratch.ap(&["apply", &run]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stdout(&output),
        "failed hop/file: a directory on its way is a symlink on your side\n"
    );
    assert_eq!(scratch.read("docs/file"), "not for outside\n");
}

/// Over two runs, the agent makes a symlink whose target has `..` after a
/// name, and then a symlink at that name, which would lead the first out of
/// the share.
// spec(SHARE): A symlink is applied only if its target stays inside the share.
// spec(SHARE): `ap apply` skips a symlink whose target has `..` after a name, such as `a/../b`, and says why, because a later run could make `a` a symlink.
#[test]
fn a_later_run_can_t_lead_a_symlink_that_landed_out_of_the_share() {
    let scratch = Scratch::new("symlink-later");
    let share = &scratch.share;
    fs::write(scratch.root.join("notes"), "beside the share\n").unwrap();
    let (first, pending) = scratch.run("notes", 1);
    dir(&pending, "bin", 0o755);
    link(&pending, "bin/x", "../lib/x");
    link(&pending, "link", "a/../notes");
    let (second, later) = scratch.run("notes", 2);
    link(&later, "a", ".");

    let first = scratch.ap(&["apply", &first]);
    let second = scratch.ap(&["apply", &second]);

    let led_out = fs::read_to_string(share.join("link"));
    assert!(led_out.is_err(), "`link` leads to {led_out:?}");
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    assert_eq!(
        stdout(&first),
        "skipped link: it is a symlink whose target has `..` after a name\n"
    );
    assert_eq!(second.status.code(), Some(0), "{}", stderr(&second));
    assert_eq!(stdout(&second), "");
    assert_eq!(scratch.names(""), ["a", "bin"]);
    // One whose target climbs only before any name lands.
    assert_eq!(
        fs::read_link(share.join("bin/x")).unwrap(),
        Path::new("../lib/x")
    );
}

/// A symlink to a file the agent replaced goes by the file you have, because
/// that replacement may not land.
#[test]
fn a_symlink_to_a_change_that_doesn_t_land_goes_by_yours() {
    let scratch = Scratch::new("symlink-skipped");
    let share = &scratch.share;
    let outside = scratch.root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(share.join("plain"), "plain\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "plain", 0o644, b"the agent's\n");
    link(&pending, "link", "plain");
    // You make `plain` a symlink that leaves the share.
    fs::remove_file(share.join("plain")).unwrap();
    symlink(&outside, share.join("plain")).unwrap();

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped link: it is a symlink whose target goes through a symlink\n",
            "skipped plain: it changed on your side after the agent first changed it\n",
        )
    );
    assert_eq!(scratch.names(""), ["plain"]);
}

/// The agent made a directory, wrote in it, and then made it read-only.
// spec(SHARE): `ap apply` makes a directory only to hold what it applies, and gives each file it writes and each directory it makes the permission bits the agent gave it.
#[test]
fn a_directory_the_agent_made_read_only_still_gets_its_files() {
    let scratch = Scratch::new("sealed");
    let share = &scratch.share;
    let (run, pending) = scratch.run("notes", 1);
    record(&pending, &base(share, "sealed"));
    dir(&pending, "sealed", 0o555);
    write(&pending, "sealed/file", 0o640, b"in\n");
    record(&pending, &base(share, "empty"));
    dir(&pending, "empty", 0o755);

    let output = scratch.ap(&["apply", &run]);

    let sealed = mode(&share.join("sealed"));
    fs::set_permissions(share.join("sealed"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(sealed, 0o555);
    assert_eq!(scratch.read("sealed/file"), "in\n");
    assert_eq!(mode(&share.join("sealed/file")), 0o640);
    assert_eq!(scratch.names(""), ["sealed"]);
}

/// Only a directory `ap apply` made gets the agent's mode, so a directory
/// you made since keeps yours, and one that replaces your file gets it.
#[test]
fn only_a_directory_apply_makes_gets_the_agent_s_mode() {
    let scratch = Scratch::new("sealed-yours");
    let share = &scratch.share;
    fs::write(share.join("was-a-file"), "yours\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    record(&pending, &base(share, "yours"));
    dir(&pending, "yours", 0o555);
    delete(share, &pending, "was-a-file");
    dir(&pending, "was-a-file", 0o555);
    write(&pending, "was-a-file/file", 0o644, b"b\n");
    // You make `yours` after the run.
    fs::create_dir(share.join("yours")).unwrap();
    fs::set_permissions(share.join("yours"), fs::Permissions::from_mode(0o700)).unwrap();

    let output = scratch.ap(&["apply", &run]);

    let modes = (mode(&share.join("yours")), mode(&share.join("was-a-file")));
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(scratch.read("was-a-file/file"), "b\n");
    assert_eq!(modes, (0o700, 0o555));
}

/// The agent removed your file and made a directory there, which holds
/// nothing, or only a FIFO, which is never applied. The share server
/// records such a directory as opaque, because you had a file there.
/// `ap apply` reads a plain record of it the same way, so the first is
/// plain.
// spec(SHARE): `ap apply` makes a directory only to hold what it applies, and gives each file it writes and each directory it makes the permission bits the agent gave it.
#[test]
fn a_directory_in_place_of_your_file_that_holds_nothing_applied_is_not_made() {
    let scratch = Scratch::new("emptied");
    let share = &scratch.share;
    fs::write(share.join("was-a-file"), "yours\n").unwrap();
    fs::write(share.join("piped"), "yours\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    delete(share, &pending, "was-a-file");
    dir(&pending, "was-a-file", 0o755);
    delete(share, &pending, "piped");
    fs::create_dir(pending.join("tree/piped")).unwrap();
    record(&pending, "DIR \"piped\" 755 opaque");
    fs::write(pending.join("tree/piped/pipe"), "").unwrap();
    record(&pending, "FIFO \"piped/pipe\" 644");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "skipped piped/pipe: it is a fifo, and special files are never applied\n"
    );
    assert!(!scratch.exists("was-a-file"));
    assert!(!scratch.exists("piped"));
}

// spec(SHARE): Git-ignored files are neither shown nor applied.
// spec(SHARE): `ap diff` and `ap apply` report how many files they skipped, and why.
// spec(SHARE): Your `.gitignore` files in the share decide which files are git-ignored, and ones the agent wrote don't.
// spec(SHARE): After `ap apply`, the only changes still pending are ones it couldn't apply, because they changed on your side too, you can't reach them, or a write failed, and `ap discard` removes them.
#[test]
fn git_ignored_files_are_counted_and_not_applied() {
    let scratch = Scratch::new("ignored");
    let share = &scratch.share;
    fs::write(share.join(".gitignore"), "*.log\nbuild/\n").unwrap();
    fs::write(share.join("old.log"), "old\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    write(&pending, "out.log", 0o644, b"log\n");
    write(&pending, "build/a.o", 0o644, b"\0");
    delete(share, &pending, "old.log");
    // The agent's own `.gitignore` hides nothing.
    write(&pending, "src/.gitignore", 0o644, b"*.rs\n");
    write(&pending, "src/main.rs", 0o644, b"fn main() {}\n");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "skipped 3 git-ignored files\n");
    assert_eq!(scratch.read("old.log"), "old\n");
    assert!(!scratch.exists("out.log"));
    assert!(!scratch.exists("build"));
    assert_eq!(scratch.read("src/main.rs"), "fn main() {}\n");
    assert_eq!(scratch.read("src/.gitignore"), "*.rs\n");
    assert!(!scratch.store().join("pending").join(&run).exists());
}

/// From #3251: another user can leave a `.gitignore` that you can't read.
/// Nothing says which files it names, so a run that removed its directory
/// lands nothing and stays pending, and a run that didn't touch it lands.
// spec(SHARE): If you can't read a `.gitignore` file that is in no ignored directory, `ap diff` and `ap apply` fail and name it, and that share's changes stay pending, when the agent changed anything in its directory, at any depth and outside the share's own `.git`, or removed or replaced that directory or one above it.
// spec(SHARE): Otherwise, both go on without it, and neither mentions it.
#[test]
fn a_gitignore_you_can_t_read_stops_only_an_apply_of_what_is_beneath_it() {
    let scratch = Scratch::new("unreadable-gitignore");
    let share = &scratch.share;
    fs::create_dir(share.join("cache")).unwrap();
    for (path, data) in [
        ("cache/.gitignore", "*\n"),
        ("cache/notes.txt", "notes\n"),
        ("main.rs", "one\n"),
    ] {
        fs::write(share.join(path), data).unwrap();
    }
    fs::set_permissions(
        share.join("cache/.gitignore"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "main.rs", 0o644, b"two\n");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!((stdout(&output), stderr(&output)), Default::default());
    assert_eq!(scratch.read("main.rs"), "two\n");
    assert!(!pending.exists());

    let (run, pending) = scratch.run("notes", 2);
    change(share, &pending, "main.rs", 0o644, b"three\n");
    // The agent empties a directory before it removes it.
    for path in ["cache/.gitignore", "cache/notes.txt", "cache"] {
        delete(share, &pending, path);
    }

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        format!(
            "ap: run {run}: {}: can't read cache/.gitignore, which may name files the agent changed: Permission denied (os error 13)\n",
            share.display()
        )
    );
    assert_eq!(scratch.read("main.rs"), "two\n");
    assert_eq!(scratch.names("cache"), [".gitignore", "notes.txt"]);
    assert!(scratch.runs().has_pending(&run).unwrap());
}

/// A file and a symlink the agent wrote in place of your directories that
/// hold a git-ignored file, at any depth, are skipped, and each directory
/// stays with its git-ignored files, as if the agent had deleted it. A file
/// in place of a directory with no ignored file in it lands.
// spec(SHARE): Where your directory holds a git-ignored file, a `.git` entry, or a bare repository, at any depth, and the agent wrote a file or symlink in its place, `ap apply` skips that file and says why, unless the directory changed on your side.
// spec(SHARE): The directory stays, with its git-ignored files and repositories, as if the agent had deleted it.
#[test]
fn a_file_in_place_of_your_directory_with_an_ignored_file_is_skipped() {
    let scratch = Scratch::new("ignored-replaced");
    let share = &scratch.share;
    fs::write(share.join(".gitignore"), "*.log\n").unwrap();
    for (path, data) in [
        ("logs/old.log", "old\n"),
        ("logs/notes.txt", "notes\n"),
        ("cache/deep/run.log", "run\n"),
        ("plain/a.txt", "a\n"),
    ] {
        fs::create_dir_all(share.join(path).parent().unwrap()).unwrap();
        fs::write(share.join(path), data).unwrap();
    }
    let (run, pending) = scratch.run("notes", 1);
    // The agent empties each directory before it replaces it.
    for path in [
        "logs/old.log",
        "logs/notes.txt",
        "cache/deep/run.log",
        "cache/deep",
        "plain/a.txt",
    ] {
        delete(share, &pending, path);
    }
    change(share, &pending, "logs", 0o644, b"a file\n");
    record(&pending, &base(share, "cache"));
    link(&pending, "cache", ".gitignore");
    change(share, &pending, "plain", 0o644, b"plain\n");

    let diff = scratch.ap(&["diff", &run]);
    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let why = "it would replace a directory that holds a git-ignored file";
    let skipped = format!("skipped cache: {why}\nskipped logs: {why}\n");
    assert!(stdout(&diff).starts_with(&skipped), "{}", stdout(&diff));
    assert_eq!(
        stdout(&output),
        format!("{skipped}skipped 2 git-ignored files\n")
    );
    assert_eq!(scratch.names("logs"), ["old.log"]);
    assert_eq!(scratch.names("cache"), ["deep"]);
    assert_eq!(scratch.read("cache/deep/run.log"), "run\n");
    assert_eq!(scratch.read("plain"), "plain\n");
    assert!(!scratch.store().join("pending").join(&run).exists());
}

/// A git-ignored file you put in your directory after the agent replaced
/// it is a change on your side, so the agent's file stays pending.
// spec(SHARE): Where your directory holds a git-ignored file, a `.git` entry, or a bare repository, at any depth, and the agent wrote a file or symlink in its place, `ap apply` skips that file and says why, unless the directory changed on your side.
#[test]
fn an_ignored_file_you_add_where_the_agent_wrote_a_file_is_a_change_on_your_side() {
    let scratch = Scratch::new("ignored-added");
    let share = &scratch.share;
    fs::write(share.join(".gitignore"), "*.log\n").unwrap();
    fs::create_dir(share.join("logs")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "logs", 0o644, b"a file\n");
    fs::write(share.join("logs/today.log"), "today\n").unwrap();

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped logs: it changed on your side after the agent first changed it\n",
            "skipped 1 git-ignored file\n",
        )
    );
    assert_eq!(scratch.names("logs"), ["today.log"]);
    assert!(scratch.runs().has_pending(&run).unwrap());
}

/// A file and a symlink the agent wrote in place of your directories that
/// hold a `.git` entry or a bare repository, at any depth, are skipped, and
/// each directory stays with its repository, as if the agent had deleted
/// it. An empty `.git` directory counts too, and so does a `.GIT` file.
// spec(SHARE): Where your directory holds a git-ignored file, a `.git` entry, or a bare repository, at any depth, and the agent wrote a file or symlink in its place, `ap apply` skips that file and says why, unless the directory changed on your side.
// spec(SHARE): The directory stays, with its git-ignored files and repositories, as if the agent had deleted it.
#[test]
fn a_file_in_place_of_your_directory_with_a_repository_is_skipped() {
    let scratch = Scratch::new("repository-replaced");
    let share = &scratch.share;
    for (path, data) in [
        ("notes.txt", "notes\n"),
        ("vendor/.git/HEAD", "ref: refs/heads/main\n"),
        ("vendor/lib.rs", "lib\n"),
        ("mirror/sub/HEAD", "ref: refs/heads/main\n"),
        ("upper/.GIT", "gitdir: elsewhere\n"),
    ] {
        fs::create_dir_all(share.join(path).parent().unwrap()).unwrap();
        fs::write(share.join(path), data).unwrap();
    }
    for dir in ["mirror/sub/objects", "mirror/sub/refs", "empty/.git"] {
        fs::create_dir_all(share.join(dir)).unwrap();
    }
    let (run, pending) = scratch.run("notes", 1);
    // The agent empties each directory before it replaces it.
    for path in [
        "vendor/.git/HEAD",
        "vendor/.git",
        "vendor/lib.rs",
        "mirror/sub/HEAD",
        "mirror/sub/objects",
        "mirror/sub/refs",
        "mirror/sub",
        "empty/.git",
        "upper/.GIT",
    ] {
        delete(share, &pending, path);
    }
    change(share, &pending, "vendor", 0o644, b"a file\n");
    record(&pending, &base(share, "mirror"));
    link(&pending, "mirror", "notes.txt");
    change(share, &pending, "empty", 0o644, b"empty\n");
    change(share, &pending, "upper", 0o644, b"upper\n");

    let diff = scratch.ap(&["diff", &run]);
    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let why = "it would replace a directory that holds a repository";
    let skipped = format!(
        "skipped empty: {why}\nskipped mirror: {why}\n\
         skipped mirror/sub/HEAD: it is in a bare repository\n\
         skipped upper: {why}\nskipped upper/.GIT: it is under .git\n\
         skipped vendor: {why}\nskipped vendor/.git/HEAD: it is under .git\n"
    );
    assert!(stdout(&diff).starts_with(&skipped), "{}", stdout(&diff));
    assert_eq!(stdout(&output), skipped);
    assert_eq!(scratch.names("vendor"), [".git"]);
    assert_eq!(scratch.read("vendor/.git/HEAD"), "ref: refs/heads/main\n");
    assert_eq!(scratch.names("mirror/sub"), ["HEAD", "objects", "refs"]);
    assert_eq!(scratch.names("empty"), [".git"]);
    assert_eq!(scratch.names("upper"), [".GIT"]);
    assert!(!scratch.store().join("pending").join(&run).exists());
}

// spec(SHARE): `ap apply` and `ap discard` fail while the run is active.
#[test]
fn apply_fails_while_the_run_is_active() {
    let scratch = Scratch::new("active");
    fs::write(scratch.share.join("kept.txt"), "yours\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    change(
        &scratch.share,
        &pending,
        "kept.txt",
        0o644,
        b"the agent's\n",
    );
    let held = scratch.runs().hold(&run).unwrap();

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!(
            "ap: run {run} is active, so its changes stay. Stop it with `ap stop {run}` first\n"
        )
    );
    assert_eq!(scratch.read("kept.txt"), "yours\n");
    assert!(scratch.runs().has_pending(&run).unwrap());
    drop(held);
    let output = scratch.ap(&["apply", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(scratch.read("kept.txt"), "the agent's\n");
}

// spec(SHARE): `ap apply`, `ap discard`, `ap rm`, `ap reset`, and `ap build --replace` take turns, even for different runs, because two runs can change the same file, and none may delete or move what an `ap apply` is landing or still uses.
// spec(SHARE): One that waits for its turn says so on standard error, even if it then succeeds.
#[test]
fn apply_and_discard_run_one_at_a_time() {
    use std::io::{BufRead, BufReader, Read};
    let scratch = Scratch::new("one-at-a-time");
    fs::write(scratch.share.join("applied.txt"), "yours\n").unwrap();
    fs::write(scratch.share.join("discarded.txt"), "yours\n").unwrap();
    let (applied, pending) = scratch.run("notes", 1);
    let agent_s = b"the agent's\n";
    change(&scratch.share, &pending, "applied.txt", 0o644, agent_s);
    let (discarded, pending) = scratch.run("notes", 2);
    change(&scratch.share, &pending, "discarded.txt", 0o644, agent_s);
    // Held as another `ap apply` holds it.
    let held = scratch.runs().hold_pending(|| {}).unwrap().unwrap();

    // Each says it waits before it waits, so it has changed nothing yet.
    let waiting: Vec<_> = [["apply", &applied], ["discard", &discarded]]
        .into_iter()
        .map(|args| {
            let mut child = scratch
                .command(&args)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stderr = BufReader::new(child.stderr.take().unwrap());
            let mut line = String::new();
            stderr.read_line(&mut line).unwrap();
            assert_eq!(
                line, "ap: waiting for another `ap` command to finish with the pending changes\n",
                "ap {args:?}"
            );
            (child, stderr)
        })
        .collect();

    assert_eq!(scratch.read("applied.txt"), "yours\n");
    assert!(scratch.runs().has_pending(&applied).unwrap());
    assert!(scratch.runs().has_pending(&discarded).unwrap());
    drop(held);
    for (mut child, mut stderr) in waiting {
        let mut rest = String::new();
        stderr.read_to_string(&mut rest).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(0), "{rest}");
        assert_eq!(rest, "");
    }
    assert_eq!(scratch.read("applied.txt"), "the agent's\n");
    assert_eq!(scratch.read("discarded.txt"), "yours\n");
    for run in [applied, discarded] {
        assert!(!scratch.store().join("pending").join(&run).exists());
    }
}

// spec(SHARE): With nothing pending, `ap discard` does nothing and exits 0.
#[test]
fn a_store_that_never_had_pending_changes_has_nothing_to_lock() {
    let scratch = Scratch::new("no-pending");
    let run = scratch.runs().create("notes", 1).unwrap().name;

    for command in ["apply", "discard"] {
        let output = scratch.ap(&[command, &run]);

        assert_eq!(
            output.status.code(),
            Some(0),
            "{command}: {}",
            stderr(&output)
        );
        assert_eq!(stdout(&output), "", "{command}");
        assert_eq!(stderr(&output), "", "{command}");
    }
    assert!(!scratch.store().join("pending").exists());
}

// spec(SHARE): A name means an agent in the store if there is one, and a run otherwise.
// spec(SHARE): If several runs have pending changes, each command lists them and exits 1, without a prompt.
// spec(Commands): A command fails when the agent or the run that it acts on doesn't exist.
// spec(Commands): One that fails says why on standard error, and exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`, `ap boot`, or `ap inspect --network`, and with status 1 if it is any other.
#[test]
fn apply_takes_an_agent_or_a_run_and_lists_several() {
    let scratch = Scratch::new("names");
    scratch.agent("notes");
    let (older, pending) = scratch.run("notes", 1);
    write(&pending, "a", 0o644, b"a\n");
    let (newer, pending) = scratch.run("notes", 2);
    write(&pending, "b", 0o644, b"b\n");

    let output = scratch.ap(&["apply", "notes"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        format!(
            "ap: agent notes has pending changes in 2 runs, so name one of them:\n{newer}\n{older}\n"
        )
    );
    assert!(!scratch.exists("a") && !scratch.exists("b"));
    let output = scratch.ap(&["apply", &older]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(scratch.read("a"), "a\n");
    let output = scratch.ap(&["apply", "notes"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(scratch.read("b"), "b\n");
    // With nothing pending, there is nothing to do.
    let output = scratch.ap(&["apply", "notes"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    for command in ["apply", "discard"] {
        let output = scratch.ap(&[command, "nobody"]);
        assert_eq!(output.status.code(), Some(1), "{command}");
        assert_eq!(stderr(&output), "ap: no agent or run is named nobody\n");
    }
}

/// A run of `notes` on a repository: your repository in the share, with a
/// first commit unless it is to have none, the run's copy of its `.git`,
/// and the agent's own clone of it, `guest`.
struct Repository {
    scratch: Scratch,
    run: String,
    pending: PathBuf,
    guest: PathBuf,
    /// The commit your `HEAD` was at when the run started, if any.
    start: Option<String>,
}

/// How a test's run on a repository differs from the plain one.
#[derive(Default)]
struct Setup<'a> {
    /// Arguments for `git init`.
    init: &'a [&'a str],
    /// The directory of a share without `.git`, which the run shares
    /// first, with one file the agent wrote.
    plain: Option<&'a str>,
    /// What happens to your repository before the run starts.
    before: Option<&'a dyn Fn(&Path)>,
}

impl Repository {
    fn new(name: &str, first: bool, init: &[&str]) -> Repository {
        Repository::with(
            name,
            first,
            Setup {
                init,
                ..Setup::default()
            },
        )
    }

    fn with(name: &str, first: bool, setup: Setup) -> Repository {
        let scratch = Scratch::new(name);
        let mut args = vec!["init", "-q"];
        args.extend(setup.init);
        repo::run(&scratch.share, &args);
        let start = first.then(|| repo::commit(&scratch.share, "README", "hello\n", "start"));
        if let Some(before) = setup.before {
            before(&scratch.share);
        }
        let runs = scratch.runs();
        let run = runs.create("notes", 1).unwrap().name;
        runs.create_pending(&run).unwrap();
        let mut roots = Vec::new();
        if let Some(plain) = setup.plain {
            let plain = scratch.root.join(plain);
            fs::create_dir(&plain).unwrap();
            roots.push(plain);
        }
        roots.push(scratch.share.clone());
        let mut pending = PathBuf::new();
        for root in &roots {
            pending = runs.create_pending_share(&run, root).unwrap();
            fs::create_dir(pending.join("tree")).unwrap();
            fs::write(pending.join("records"), "").unwrap();
            if *root != scratch.share {
                write(&pending, "file", 0o644, b"x\n");
            }
        }
        repo::capture(&scratch.share, &pending);
        let guest = scratch.root.join("guest");
        repo::guest(&scratch.share, &guest);
        Repository {
            scratch,
            run,
            pending,
            guest,
            start,
        }
    }

    fn share(&self) -> &Path {
        &self.scratch.share
    }

    /// The branch an import makes.
    fn branch(&self) -> String {
        format!("ap/notes/{}", self.run)
    }

    /// The agent commits `data` at `path`, which it writes in the share too.
    fn commit(&self, path: &str, data: &str) -> String {
        if self.scratch.exists(path) {
            record(&self.pending, &base(self.share(), path));
        }
        write(&self.pending, path, 0o644, data.as_bytes());
        repo::commit(&self.guest, path, data, &format!("write {path}"))
    }

    /// Puts what the agent's git wrote in the pending directory.
    fn land(&self) {
        repo::land(&self.guest, self.share(), &self.pending);
    }

    /// The agent's `HEAD` names `branch`, whose file holds `commit`, at a path
    /// too long for one call.
    fn deep_branch(&self, branch: &str, commit: &str) {
        let head = format!("ref: refs/heads/{branch}\n");
        write(&self.pending, ".git/HEAD", 0o644, head.as_bytes());
        let heads = self.pending.join("tree/.git/refs/heads");
        common::write_deep(&heads, branch, format!("{commit}\n").as_bytes());
        let file = format!("FILE \".git/refs/heads/{branch}\" 644");
        record(&self.pending, &file);
    }

    fn apply(&self) -> Output {
        self.scratch.ap_with_git(&["apply", &self.run])
    }

    /// Runs `ap apply` as `apply` does, with at most `seconds` of CPU time.
    fn apply_within(&self, seconds: u64) -> Output {
        let path = std::env::var_os("PATH").unwrap();
        let mut command = self.scratch.command(&["apply", &self.run]);
        repo::limit_cpu(command.env("PATH", path), seconds);
        command.output().unwrap()
    }

    fn records(&self) -> Vec<u8> {
        fs::read(self.pending.join("records")).unwrap()
    }

    /// Your refs, and the name of each object your repository holds.
    fn objects_and_refs(&self) -> (String, Vec<PathBuf>) {
        fn files(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                match path.is_dir() {
                    true => files(&path, out),
                    false => out.push(path),
                }
            }
        }
        let mut objects = Vec::new();
        files(&self.share().join(".git/objects"), &mut objects);
        objects.sort();
        let refs = repo::run(self.share(), &["for-each-ref"]);
        (refs, objects)
    }

    fn has_branch(&self) -> bool {
        let name = format!("refs/heads/{}", self.branch());
        (repo::git(self.share()).args(["show-ref", "-q", "--verify", &name]))
            .status()
            .unwrap()
            .success()
    }

    /// Checks that everything stays pending, after an `ap apply` that
    /// printed `error`, with your repository as `before` says.
    fn stays_pending(&self, output: &Output, error: &str, before: &(String, Vec<PathBuf>)) {
        // The path names the case, and the status any signal.
        let (root, status) = (self.scratch.root.display(), output.status);
        let printed = stderr(output);
        assert_eq!(status.code(), Some(1), "{root}: {status}: {printed}");
        assert_eq!(stdout(output), "");
        let share = self.share().display();
        assert_eq!(
            stderr(output),
            format!("ap: run {}: {share}: {error}\n", self.run)
        );
        assert_eq!(&self.objects_and_refs(), before);
        assert!(self.scratch.runs().has_pending(&self.run).unwrap());
    }

    /// The tree the agent's git would commit from its index, once `change`
    /// has changed it, which leaves the agent's history as it was.
    fn tree_after(&self, change: &[&[&str]]) -> String {
        for args in change {
            repo::run(&self.guest, args);
        }
        let tree = repo::run(&self.guest, &["write-tree"]);
        repo::run(&self.guest, &["reset", "-q"]);
        tree
    }

    /// Checks that the branch ends in the one last commit of the files the
    /// agent didn't commit, which holds `tree`, comes after the agent's
    /// `HEAD`, if it names a commit, and was made between `from` and `to`,
    /// in seconds since the epoch.
    fn assert_last_commit(&self, tree: &str, (from, to): (u64, u64)) {
        let share = self.share();
        let branch = self.branch();
        let format = "%an <%ae>%n%cn <%ce>%n%s%n%b%n%at%n%ct%n%P";
        let log = repo::run(
            share,
            &["log", "-1", &format!("--format={format}"), &branch],
        );
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(
            lines[..3],
            [
                "Agent+ <ap@localhost>",
                "Agent+ <ap@localhost>",
                &*format!("Uncommitted changes from notes/{}", self.run)
            ]
        );
        assert_eq!(lines[3], "", "a commit with a body: {log}");
        let raw = repo::run(share, &["cat-file", "commit", &branch]);
        let zones = (raw.lines())
            .filter(|line| line.starts_with("author ") || line.starts_with("committer "))
            .filter(|line| line.ends_with(" +0000"));
        assert_eq!(zones.count(), 2, "{raw}");
        for time in &lines[4..6] {
            let time: u64 = time.parse().unwrap();
            assert!((from..=to).contains(&time), "{time} isn't in {from}..={to}");
        }
        let head = repo::git(&self.guest)
            .args(["rev-parse", "-q", "--verify", "HEAD"])
            .output()
            .unwrap();
        let head = String::from_utf8(head.stdout).unwrap();
        assert_eq!(lines.get(6).copied().unwrap_or(""), head.trim());
        assert_eq!(
            repo::run(share, &["rev-parse", &format!("{branch}^{{tree}}")]),
            tree
        );
        if !head.is_empty() {
            let parent = format!("{branch}~1");
            assert_eq!(
                repo::history(share, &parent),
                repo::history(&self.guest, "HEAD")
            );
        }
        repo::run(share, &["fsck", "--strict", "--no-dangling"]);
        assert!(self.scratch.runs().list_pending().unwrap().is_empty());
    }

    /// Runs `ap apply`, and returns what it printed, and the seconds since
    /// the epoch before and after it ran.
    fn apply_timed(&self) -> (Output, (u64, u64)) {
        timed(|| self.apply())
    }
}

/// Runs `apply`, and returns what it returns, and the seconds since the
/// epoch before and after it ran.
fn timed(apply: impl FnOnce() -> Output) -> (Output, (u64, u64)) {
    let now = || {
        (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH))
            .unwrap()
            .as_secs()
    };
    let from = now();
    let output = apply();
    (output, (from, now()))
}

// spec(SHARE): When the share's root on your host holds a `.git` directory, the agent's commits, and the files it wrote but didn't commit, land as a new branch, `ap/<agent>/<run>`, imported as git objects and checked with `git fsck`.
// spec(SHARE): The branch starts from the commit your `HEAD` was at when the run started.
// spec(SHARE): Your working tree, hooks, and config are not touched.
// spec(SHARE): Neither are your `HEAD` and your index.
// spec(SHARE): When `ap` reads git state that an agent wrote, here or in a persisted repository, it reads refs, objects, the index, and ignore files with its own code.
// spec(SHARE): It never runs that repository's hooks or uses its config or attributes, because those can run commands.
// spec(SHARE): When nothing is uncommitted, there is no such commit.
#[test]
fn the_agent_s_commits_land_as_a_branch_from_the_start_commit() {
    let repository = Repository::new("branch", true, &[]);
    let share = repository.share();
    repository.commit("README", "hello, world\n");
    // A pack holds the first commit, and the second is loose.
    repo::run(&repository.guest, &["repack", "-q", "-d"]);
    repository.commit("docs/guide.md", "read me\n");
    let history = repo::history(&repository.guest, "HEAD");
    // The agent's config and hooks would leave a mark if git used them.
    let mark = repository.scratch.root.join("mark");
    let config = repository.guest.join(".git/config");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str(&format!("[core]\n\tfsmonitor = touch {}\n", mark.display()));
    fs::write(&config, text).unwrap();
    for hook in ["reference-transaction", "post-checkout", "pre-auto-gc"] {
        let hook = repository.guest.join(".git/hooks").join(hook);
        fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", mark.display())).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    repository.land();
    let yours =
        || ["HEAD", "index", "config"].map(|path| fs::read(share.join(".git").join(path)).unwrap());
    let hooks = || repository.scratch.names(".git/hooks");
    let before = (yours(), hooks());

    let output = repository.apply();

    assert!(!mark.exists());
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "");
    let branch = repository.branch();
    assert_eq!(repo::history(share, &branch), history);
    let start = repository.start.as_deref().unwrap();
    assert_eq!(
        repo::run(share, &["rev-parse", &format!("{branch}~2")]),
        start
    );
    repo::run(share, &["fsck", "--strict", "--no-dangling"]);
    assert_eq!((yours(), hooks()), before);
    assert_eq!(
        repo::run(share, &["symbolic-ref", "HEAD"]),
        "refs/heads/main"
    );
    assert_eq!(repository.scratch.read("README"), "hello\n");
    assert!(!repository.scratch.exists("docs"));
    assert!(repository.scratch.runs().list_pending().unwrap().is_empty());
}

/// From #1897: your session's language isn't English, so your git translates
/// the line that names a loose commit of yours as missing. It does so only
/// where `en_US.UTF-8` and git's German catalog are installed, and glibc
/// ignores `LANGUAGE` in the C locale.
// spec(SHARE): When the share's root on your host holds a `.git` directory, the agent's commits, and the files it wrote but didn't commit, land as a new branch, `ap/<agent>/<run>`, imported as git objects and checked with `git fsck`.
#[test]
fn the_agent_s_commits_land_whatever_language_your_git_prints_in() {
    let repository = Repository::new("language", true, &[]);
    repository.commit("README", "hello, world\n");
    let history = repo::history(&repository.guest, "HEAD");
    repository.land();

    let output = (repository.scratch.command(&["apply", &repository.run]))
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("LANG", "en_US.UTF-8")
        .env("LANGUAGE", "de")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "");
    assert_eq!(
        repo::history(repository.share(), &repository.branch()),
        history
    );
}

/// From #1878: your home is a symlink, so the path of the store goes through
/// one.
// spec(SHARE): When the share's root on your host holds a `.git` directory, the agent's commits, and the files it wrote but didn't commit, land as a new branch, `ap/<agent>/<run>`, imported as git objects and checked with `git fsck`.
#[test]
fn the_agent_s_commits_land_when_the_store_is_reached_through_a_symlink() {
    let mut repository = Repository::new("store-symlink", true, &[]);
    repository.commit("README", "hello, world\n");
    let history = repo::history(&repository.guest, "HEAD");
    repository.land();
    let home = repository.scratch.root.join("link");
    symlink(&repository.scratch.home, &home).unwrap();
    repository.scratch.home = home;

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "");
    assert_eq!(
        repo::history(repository.share(), &repository.branch()),
        history
    );
    assert!(repository.scratch.runs().list_pending().unwrap().is_empty());
}

/// Makes your repository at `share` one that `git clone --shared` made, which
/// has no object of its own.
fn borrow_objects(share: &Path) {
    let beside = |name: &str| share.with_file_name(name).to_str().unwrap().to_owned();
    let (lender, clone) = (beside("lender"), beside("clone"));
    repo::run(share, &["clone", "-q", "--bare", ".", &lender]);
    repo::run(share, &["clone", "-q", "--shared", &lender, &clone]);
    fs::remove_dir_all(share.join(".git")).unwrap();
    fs::rename(Path::new(&clone).join(".git"), share.join(".git")).unwrap();
    let counts = repo::run(share, &["count-objects", "-v"]);
    assert!(counts.starts_with("count: 0\n") && counts.contains("in-pack: 0\n"));
}

/// From #1928: your repository keeps its objects in an alternate, as `git
/// clone --shared` leaves them. They are yours too, so the agent's branch
/// brings only what the agent made.
// spec(SHARE): When the share's root on your host holds a `.git` directory, the agent's commits, and the files it wrote but didn't commit, land as a new branch, `ap/<agent>/<run>`, imported as git objects and checked with `git fsck`.
// spec(SHARE): It counts the commits the agent's `HEAD` reaches that your repository doesn't have.
#[test]
fn a_repository_that_borrows_its_objects_gets_the_agent_s_branch() {
    // For the last commit, a blob, a tree, and the commit. For the agent's
    // own, a tree more, for `docs`.
    for (name, commits, brought) in [("none", 0, 3), ("one", 1, 7)] {
        let repository = Repository::with(
            &format!("borrowed-{name}"),
            true,
            Setup {
                before: Some(&borrow_objects),
                ..Setup::default()
            },
        );
        let share = repository.share();
        if commits > 0 {
            // The agent's git reads your objects where you have them.
            let objects = repository.guest.join(".git/objects");
            fs::remove_dir_all(objects.join("pack")).unwrap();
            let alternates = share.join(".git/objects/info/alternates");
            fs::copy(alternates, objects.join("info/alternates")).unwrap();
            repository.commit("docs/guide.md", "read me\n");
            repository.land();
        }
        record(&repository.pending, &base(share, "README"));
        write(&repository.pending, "README", 0o644, b"hello, world\n");
        fs::write(repository.guest.join("README"), "hello, world\n").unwrap();
        let tree = repository.tree_after(&[&["add", "README"]]);

        let diff = repository.scratch.ap(&["diff", &repository.run]);
        let (output, times) = repository.apply_timed();

        assert_eq!(diff.status.code(), Some(0), "{}", stderr(&diff));
        let carries = match commits {
            1 => "1 commit".to_owned(),
            n => format!("{n} commits"),
        };
        let branch = repository.branch();
        let first = format!("branch {branch} would carry {carries}");
        assert_eq!(stdout(&diff).lines().next(), Some(&*first));
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stdout(&output), "");
        repository.assert_last_commit(&tree, times);
        let counts = repo::run(share, &["count-objects", "-v"]);
        assert!(counts.starts_with("count: 0\n"), "{counts}");
        let brought = format!("in-pack: {brought}\n");
        assert!(counts.contains(&brought), "{counts}");
    }
}

/// From #3601: `git fsck` prints an error about your alternates, though your
/// repository has all that it needs. One names a directory that is gone, as
/// after `git clone --reference`, or your objects are in the last of the six
/// that git follows, one after the other, which is too far from the
/// quarantine.
// spec(SHARE): When the share's root on your host holds a `.git` directory, the agent's commits, and the files it wrote but didn't commit, land as a new branch, `ap/<agent>/<run>`, imported as git objects and checked with `git fsck`.
#[test]
fn an_error_about_your_alternates_refuses_no_import() {
    let gone = |share: &Path| {
        let gone = share.with_file_name("gone").join("objects");
        name_alternate(&share.join(".git/objects"), &gone);
    };
    let chain = |share: &Path| {
        let own = share.join(".git/objects");
        let mut last = own.clone();
        for n in 1..=6 {
            let next = share.with_file_name(format!("alternate-{n}"));
            repo::run(share, &["init", "-q", "--bare", next.to_str().unwrap()]);
            name_alternate(&last, &next.join("objects"));
            last = next.join("objects");
        }
        for entry in fs::read_dir(own).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().len() == 2 {
                fs::rename(entry.path(), last.join(entry.file_name())).unwrap();
            }
        }
    };
    let cases = [("gone", &gone as &dyn Fn(&Path)), ("chain", &chain)];
    for (name, before) in cases {
        let repository = Repository::with(
            &format!("alternate-{name}"),
            true,
            Setup {
                before: Some(before),
                ..Setup::default()
            },
        );
        repository.commit("README", "hello, world\n");
        repository.land();

        let output = repository.apply();

        assert_eq!(output.status.code(), Some(0), "{name}: {}", stderr(&output));
        assert_eq!(stdout(&output), "");
        assert_eq!(
            repo::history(repository.share(), &repository.branch()),
            repo::history(&repository.guest, "HEAD")
        );
        assert!(repository.scratch.runs().list_pending().unwrap().is_empty());
    }
}

/// Makes the object directory at `alternate` one of those at `objects`.
fn name_alternate(objects: &Path, alternate: &Path) {
    let line = format!("{}\n", alternate.display());
    fs::write(objects.join("info/alternates"), line).unwrap();
}

/// From #1928: the agent's repository names a directory of yours outside the
/// share as its alternate, and a commit there as its `HEAD`. `ap` reads
/// nothing there, though your own repository has an alternate too.
// spec(SHARE): If `ap` can't read the agent's history, the line says why instead.
// spec(SHARE): If the branch import fails, everything stays pending.
#[test]
fn an_alternate_the_agent_names_is_never_read() {
    let repository = Repository::with(
        "agent-alternate",
        true,
        Setup {
            before: Some(&borrow_objects),
            ..Setup::default()
        },
    );
    // The agent's own clone stands for a repository of yours that isn't
    // shared.
    let secret = repo::commit(&repository.guest, "secret", "secret\n", "secret");
    let objects = repository.guest.join(".git/objects");
    let pending = &repository.pending;
    let alternates = format!("{}\n", objects.display());
    let names = [
        (".git/objects/info/alternates", alternates),
        (".git/refs/heads/main", format!("{secret}\n")),
    ];
    for (path, data) in names {
        write(pending, path, 0o644, data.as_bytes());
    }
    // The agent's git would read it there.
    let written = pending.join("tree/.git/objects");
    let mut theirs = repo::git(&repository.guest);
    theirs.env("GIT_OBJECT_DIRECTORY", &written);
    let read = theirs.args(["cat-file", "-e", &secret]).status().unwrap();
    assert!(read.success());
    let before = repository.objects_and_refs();

    let diff = repository.scratch.ap(&["diff", &repository.run]);
    let output = repository.apply();

    let why = format!("the agent's history is missing object {secret}");
    assert_eq!(diff.status.code(), Some(0), "{}", stderr(&diff));
    let branch = repository.branch();
    let first = format!("branch {branch}: its commits can't be counted: {why}\n");
    assert_eq!(stdout(&diff), first);
    let error = format!("{why}, so everything stays pending");
    repository.stays_pending(&output, &error, &before);
}

/// From #1898: your repository keeps its refs in reftable, and so does the
/// agent's git, whose `HEAD` is on its first branch, on one it made, or on
/// none. A run that made no commits makes no branch, so the commit your
/// `HEAD` was at when the run started is read there too.
// spec(SHARE): It reads refs from loose files, `packed-refs`, and reftable.
#[test]
fn a_repository_with_its_refs_in_reftable_gets_the_agent_s_commits() {
    let cases: [(&str, &[&str]); 3] = [
        ("main", &[]),
        ("branch", &["checkout", "-q", "-b", "work"]),
        ("detached", &["checkout", "-q", "--detach"]),
    ];
    for (name, checkout) in cases {
        let name = format!("reftable-{name}");
        let repository = Repository::new(&name, true, &["--ref-format=reftable"]);
        if !checkout.is_empty() {
            repo::run(&repository.guest, checkout);
        }
        // Enough commits that the agent's git merges its tables.
        for n in 0..8 {
            repository.commit("README", &format!("hello {n}\n"));
        }
        repository.land();

        let output = repository.apply();

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stdout(&output), "");
        let history = repo::history(repository.share(), &repository.branch());
        assert_eq!(history, repo::history(&repository.guest, "HEAD"));
        assert_eq!(history.len(), 9);
        assert!(repository.scratch.runs().list_pending().unwrap().is_empty());
        repo::run(repository.share(), &["fsck", "--strict", "--no-dangling"]);
    }
}

/// The agent's git packed the branch it made, so no loose file holds it.
// spec(SHARE): It reads refs from loose files, `packed-refs`, and reftable.
#[test]
fn a_branch_the_agent_s_git_packed_is_imported() {
    let repository = Repository::new("packed-branch", true, &[]);
    repo::run(&repository.guest, &["checkout", "-q", "-b", "work"]);
    repository.commit("README", "hello, world\n");
    repo::run(&repository.guest, &["pack-refs", "--all"]);
    assert!(!repository.guest.join(".git/refs/heads/work").exists());
    repository.land();

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let history = repo::history(repository.share(), &repository.branch());
    assert_eq!(history, repo::history(&repository.guest, "HEAD"));
    assert_eq!(history.len(), 2);
}

/// From #1898: in a repository that keeps its refs in reftable, a branch
/// that exists is found, and an `ap apply` that has nothing to import makes
/// none.
// spec(SHARE): Otherwise, if the branch already exists, `ap apply` refuses the import, says so, and everything stays pending.
// spec(SHARE): When the agent's `HEAD` names no commit, or the commit your `HEAD` was at when the run started, and the agent left no files uncommitted, there is no branch.
#[test]
fn a_branch_in_reftable_is_found() {
    let init = &["--ref-format=reftable"];
    let repository = Repository::new("reftable-exists", true, init);
    repository.commit("README", "hello, world\n");
    repository.land();
    repo::run(repository.share(), &["branch", &repository.branch()]);
    let before = repository.objects_and_refs();
    let output = repository.apply();
    let error = format!(
        "the branch {} already exists, so everything stays pending",
        repository.branch()
    );
    repository.stays_pending(&output, &error, &before);

    let repository = Repository::new("reftable-no-commits", true, init);
    fs::write(repository.share().join(".gitignore"), "*.log\n").unwrap();
    write(&repository.pending, "debug.log", 0o644, b"noise\n");
    let output = repository.apply();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "skipped 1 git-ignored file\n");
    assert!(!repository.has_branch());
}

/// From #1898: a table the agent's git wrote, or the list of them, is a
/// byte more than 512 MiB long, or 10 GiB, as a sparse file, or 20 tables
/// are 30 MiB each, or a table of less than 200 KB holds names that are
/// longer in all, so `ap apply` refuses the import. It reads none of what is
/// past the limit: not the table or the list, nor the tables after the one
/// that passes it, nor the record after the names that do, which is
/// malformed. With no list, or a fifo in its place, for which the share
/// server keeps an empty file, the agent's refs are somewhere `ap` doesn't
/// look, and the import is refused too.
// spec(SHARE): | Each object, each pack index, `HEAD`, each loose ref, `packed-refs`, and the list of the tables in the reftable | 512 MiB each; nothing of a larger file, and only the start of a larger object |
// spec(SHARE): Past any of these limits, or at an entry in the tree of `HEAD` whose name is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why, and `ap apply` refuses the branch import, says why, and everything stays pending.
// spec(SHARE): | All the pack indexes, all the tables in the reftable, and all the ref names in those tables, with each name counted in full | 512 MiB for each of the three; none of the pack indexes when they are larger than that in all |
#[cfg(target_os = "linux")]
#[test]
fn a_reftable_larger_than_the_limit_stays_pending() {
    let cases = [
        ("table", (512 << 20) + 1),
        ("table", 10 << 30),
        ("list", 10 << 30),
        ("many", 30 << 20),
        ("names", 0),
        ("fifo", 0),
        ("gone", 0),
    ];
    for (case, len) in cases {
        let name = format!("reftable-too-large-{case}-{len}");
        let repository = Repository::new(&name, true, &["--ref-format=reftable"]);
        repository.commit("a", "a\n");
        repository.land();
        let dir = repository.pending.join("tree/.git/reftable");
        let list = fs::read_to_string(dir.join("tables.list")).unwrap();
        let table = list.lines().last().unwrap();
        let grow = |name: &str| {
            repo::sparse(&repository.pending, &format!(".git/reftable/{name}"), len);
        };
        // What `ap` reads none of, unless the case has another way to say it.
        let mut unread = Vec::new();
        let why = match case {
            "table" => {
                grow(table);
                unread.push(dir.join(table));
                format!("the agent's .git/reftable/{table} is larger than the limit")
            }
            "list" => {
                grow("tables.list");
                unread.push(dir.join("tables.list"));
                "the agent's .git/reftable/tables.list is larger than the limit".to_owned()
            }
            "many" => {
                let names: Vec<String> = (0..20).map(|n| format!("{n}.ref")).collect();
                names.iter().for_each(|name| grow(name));
                fs::write(dir.join("tables.list"), names.join("\n")).unwrap();
                // The first 17 are 510 MiB, and the next one passes the limit.
                unread.extend(names[18..].iter().map(|name| dir.join(name)));
                "the tables in reftable are larger than the limit in all".to_owned()
            }
            "names" => {
                // Each record holds only the end of its name: how much of
                // the name before it is the same, 3 more bytes, which say
                // that the ref is deleted, and when it last changed.
                let start = format!("refs/heads/{}", "a".repeat(60_000));
                let mut records = plant::ref_record(0, &start, 0, &[]);
                for n in 0..9_000 {
                    let end = format!("{n:04}");
                    records.extend(plant::ref_record(start.len(), &end, 0, &[]));
                }
                // The names before this pass the limit, and this one is
                // malformed, because it isn't past the one before it. Once
                // `ap` reads it, it says that it can't read the table.
                records.extend(plant::ref_record(start.len(), "0000", 0, &[]));
                let planted = plant::reftable::reftable(0, false, &[records]);
                assert!(planted.len() < 200_000);
                let path = format!(".git/reftable/{table}");
                write(&repository.pending, &path, 0o644, &planted);
                "the names in reftable are larger than the limit in all".to_owned()
            }
            _ => {
                record(&repository.pending, "DELETE \".git/reftable/tables.list\"");
                fs::remove_file(dir.join("tables.list")).unwrap();
                if case == "fifo" {
                    write(&repository.pending, ".git/reftable/tables.list", 0o644, b"");
                    record(
                        &repository.pending,
                        "FIFO \".git/reftable/tables.list\" 644",
                    );
                }
                "HEAD says the refs aren't in files, and there is no reftable/tables.list"
                    .to_owned()
            }
        };
        let before = repository.objects_and_refs();

        let (output, read) = match unread.is_empty() {
            true => (repository.apply_within(600), 0),
            false => repository.scratch.apply_counted(&repository.run, &unread),
        };

        let error = format!("{why}, so everything stays pending");
        repository.stays_pending(&output, &error, &before);
        assert_eq!(read, 0, "{case} {len}");
    }
}

// spec(SHARE): If the agent's history no longer descends from that commit, or the repository had no commits, the branch is the agent's history as it stands.
#[test]
fn a_history_that_no_longer_descends_lands_as_it_stands() {
    let repository = Repository::new("orphan", true, &[]);
    repo::run(&repository.guest, &["checkout", "-q", "--orphan", "fresh"]);
    repository.commit("README", "anew\n");
    repository.land();

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let history = repo::history(repository.share(), &repository.branch());
    assert_eq!(history, repo::history(&repository.guest, "HEAD"));
    assert_eq!(history.len(), 1);
}

// spec(SHARE): If the agent's history no longer descends from that commit, or the repository had no commits, the branch is the agent's history as it stands.
#[test]
fn a_repository_with_no_commits_gets_the_agent_s_history() {
    let repository = Repository::new("empty", false, &[]);
    assert_eq!(
        fs::read_to_string(repository.pending.join("head")).unwrap(),
        "none\n"
    );
    repository.commit("README", "one\n");
    repository.commit("README", "two\n");
    repository.land();

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let history = repo::history(repository.share(), &repository.branch());
    assert_eq!(history, repo::history(&repository.guest, "HEAD"));
    assert_eq!(history.len(), 2);
    assert!(
        repo::git(repository.share())
            .args(["rev-parse", "-q", "--verify", "HEAD"])
            .output()
            .unwrap()
            .stdout
            .is_empty()
    );
}

// spec(SHARE): When the agent's `HEAD` names no commit, or the commit your `HEAD` was at when the run started, and the agent left no files uncommitted, there is no branch.
#[test]
fn a_run_that_made_no_commits_makes_no_branch() {
    for (name, first) in [("no-commits", true), ("no-commits-empty", false)] {
        let repository = Repository::new(name, first, &[]);
        fs::write(repository.share().join(".gitignore"), "*.log\n").unwrap();
        write(&repository.pending, "debug.log", 0o644, b"noise\n");

        let output = repository.apply();

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stdout(&output), "skipped 1 git-ignored file\n");
        assert!(!repository.has_branch());
        assert!(repository.scratch.runs().list_pending().unwrap().is_empty());
    }
}

/// From #3887: the agent's `HEAD` names a branch with a name too long for your
/// host, so no file can hold it, or with a path too long to open in one call,
/// and no file there. The branch has no commit yet, and what the agent wrote
/// lands as the first one.
// spec(SHARE): The files the agent wrote but didn't commit land as one last commit on the branch.
#[test]
fn a_head_that_names_a_branch_too_long_for_your_host_has_no_commit_yet() {
    for (name, branch) in [
        ("long-head-name", "b".repeat(300)),
        ("long-head-path", vec!["b".repeat(200); 21].join("/")),
    ] {
        let repository = Repository::new(name, true, &[]);
        let head = format!("ref: refs/heads/{branch}\n");
        fs::write(repository.guest.join(".git/HEAD"), &head).unwrap();
        write(&repository.pending, ".git/HEAD", 0o644, head.as_bytes());
        write(&repository.pending, "a", 0o644, b"a\n");

        let (output, times) = repository.apply_timed();

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let tree = format!("{}^{{tree}}", repository.branch());
        let tree = repo::run(repository.share(), &["rev-parse", &tree]);
        let held = repo::run(repository.share(), &["ls-tree", "--name-only", &tree]);
        assert_eq!(held, "a");
        repository.assert_last_commit(&tree, times);
    }
}

/// From #3887, from review: the agent's `HEAD` names a branch whose file has a
/// path too long to open in one call.
// spec(SHARE): When the share's root on your host holds a `.git` directory, the agent's commits, and the files it wrote but didn't commit, land as a new branch, `ap/<agent>/<run>`, imported as git objects and checked with `git fsck`.
#[test]
fn a_branch_with_a_path_too_long_for_one_call_is_imported() {
    let repository = Repository::new("deep-branch", true, &[]);
    let commit = repository.commit("README", "hello, world\n");
    repository.land();
    let branch = vec!["b".repeat(200); 21].join("/");
    repository.deep_branch(&branch, &commit);

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        repo::history(repository.share(), &repository.branch()),
        repo::history(&repository.guest, "HEAD")
    );
}

/// From #3994: a power loss once the branch is written can't have emptied the
/// ref that the agent's `HEAD` names, even where one call can't take its path.
#[cfg(target_os = "linux")]
#[test]
fn a_ref_with_a_path_too_long_for_one_call_is_synced_before_the_branch_is_written() {
    let repository = Repository::new("deep-synced", true, &[]);
    let commit = repository.commit("README", "hello, world\n");
    repository.land();
    let branch = vec!["b".repeat(200); 21].join("/");
    repository.deep_branch(&branch, &commit);

    let text = repository.scratch.traced(&["apply", &repository.run]);

    assert!(repository.has_branch());
    let (before, _) = text.split_once("\"update-ref\"").expect(&text);
    let synced: Vec<_> = (before.lines().filter_map(traced))
        .filter(|(call, _)| matches!(*call, "fsync" | "fdatasync"))
        .map(|(_, paths)| paths.last().cloned())
        .collect();
    // The ref, and each directory above it. `strace` names none whose path is
    // too long for one call.
    let file = (repository.pending.join("tree/.git/refs/heads")).join(branch);
    let (long, short): (Vec<_>, Vec<_>) = (file.ancestors())
        .take_while(|path| *path != repository.pending)
        .partition(|path| path.as_os_str().len() >= libc::PATH_MAX as usize);
    for path in short {
        assert!(synced.contains(&Some(path.to_owned())), "{path:?}:\n{text}");
    }
    let unnamed = synced.iter().filter(|path| path.is_none()).count();
    assert!(!long.is_empty());
    assert_eq!(unnamed, long.len(), "{text}");
}

// spec(SHARE): Before the agent's objects or the branch move in, `ap apply` writes the objects to a quarantine directory and runs your host's `git fsck --strict` on them, against your repository.
// spec(SHARE): It never runs `git` on anything else the agent wrote.
// spec(SHARE): If the branch import fails, everything stays pending.
#[test]
fn an_object_fsck_refuses_keeps_everything_pending() {
    let repository = Repository::new("corrupt", true, &[]);
    let good = repository.commit("README", "hello, world\n");
    let guest = &repository.guest;
    let tree = repo::run(guest, &["rev-parse", "HEAD^{tree}"]);
    let mut hash = repo::git(guest);
    hash.args([
        "hash-object",
        "-t",
        "commit",
        "-w",
        "--literally",
        "--stdin",
    ]);
    let mut child = (hash.stdin(Stdio::piped()).stdout(Stdio::piped()))
        .spawn()
        .unwrap();
    let bad = format!(
        "tree {tree}\nparent {good}\nauthor nobody\ncommitter C <c@example.com> 1 +0000\n\nbad\n"
    );
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), bad.as_bytes()).unwrap();
    let bad = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    repo::run(guest, &["update-ref", "refs/heads/main", bad.trim()]);
    repository.land();
    let records = repository.records();
    let before = repository.objects_and_refs();

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(1));
    let error = stderr(&output);
    let share = repository.share().display();
    let expected = format!(
        "ap: run {}: {share}: git fsck --strict refused the agent's objects, so everything stays pending:\n",
        repository.run
    );
    assert!(error.starts_with(&expected), "{error}");
    assert!(error.contains("missingEmail"), "{error}");
    assert_eq!(repository.objects_and_refs(), before);
    assert_eq!(repository.records(), records);
    assert!(!repository.has_branch());
    assert_eq!(repository.scratch.read("README"), "hello\n");
}

/// `git fsck --strict` only warns about a `.gitignore` that is a symlink, and
/// passes, whether your objects are loose or packed.
// spec(SHARE): Before the agent's objects or the branch move in, `ap apply` writes the objects to a quarantine directory and runs your host's `git fsck --strict` on them, against your repository.
#[test]
fn an_object_fsck_warns_about_is_imported() {
    for packed in [false, true] {
        let repository = Repository::new(&format!("warned-{packed}"), true, &[]);
        let (share, guest) = (repository.share(), &repository.guest);
        if packed {
            repo::run(share, &["gc", "-q", "--prune=now"]);
        }
        symlink("README", guest.join(".gitignore")).unwrap();
        repo::run(guest, &["add", ".gitignore"]);
        repo::run(guest, &["commit", "-q", "-m", "link"]);
        repository.land();

        let output = repository.apply();

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(
            repo::history(share, &repository.branch()),
            repo::history(guest, "HEAD")
        );
    }
}

// spec(SHARE): With no `git` on your host, or in a repository whose object format isn't SHA-1, `ap apply` refuses the branch import, says why, and everything stays pending.
// spec(Host requirements): On every host, `ap apply` needs `git` to import a branch (see [SHARE](#share)).
#[test]
fn with_no_git_everything_stays_pending() {
    let repository = Repository::new("no-git", true, &[]);
    repository.commit("README", "hello, world\n");
    repository.land();
    let records = repository.records();
    let before = repository.objects_and_refs();
    let empty = repository.scratch.root.join("empty");
    fs::create_dir(&empty).unwrap();

    let output = (repository.scratch.command(&["apply", &repository.run]))
        .env("PATH", &empty)
        .output()
        .unwrap();

    repository.stays_pending(
        &output,
        "`ap apply` needs git on your host to import a branch, and there is none, so everything stays pending",
        &before,
    );
    assert_eq!(repository.records(), records);
}

// spec(SHARE): With no `git` on your host, or in a repository whose object format isn't SHA-1, `ap apply` refuses the branch import, says why, and everything stays pending.
#[test]
fn a_repository_that_isn_t_sha_1_keeps_everything_pending() {
    let repository = Repository::new("sha256", true, &["--object-format=sha256"]);
    repository.commit("README", "hello, world\n");
    repository.land();
    let records = repository.records();
    let before = repository.objects_and_refs();

    let output = repository.apply();

    repository.stays_pending(
        &output,
        "the repository's object format is sha256, and `ap apply` imports a branch only into a SHA-1 repository, so everything stays pending",
        &before,
    );
    assert_eq!(repository.records(), records);
}

// spec(SHARE): Otherwise, if the branch already exists, `ap apply` refuses the import, says so, and everything stays pending.
#[test]
fn a_branch_that_exists_is_refused() {
    let repository = Repository::new("exists", true, &[]);
    repository.commit("README", "hello, world\n");
    repository.land();
    repo::run(repository.share(), &["branch", &repository.branch()]);
    let records = repository.records();
    let before = repository.objects_and_refs();

    let output = repository.apply();

    let error = format!(
        "the branch {} already exists, so everything stays pending",
        repository.branch()
    );
    repository.stays_pending(&output, &error, &before);
    assert_eq!(repository.records(), records);
}

// spec(SHARE): When the share's root on your host holds a `.git` directory, the agent's commits, and the files it wrote but didn't commit, land as a new branch, `ap/<agent>/<run>`, imported as git objects and checked with `git fsck`.
// spec(SHARE): The files the agent wrote but didn't commit land as one last commit on the branch.
// spec(SHARE): Its author and committer are `Agent+ <ap@localhost>`, its subject is `Uncommitted changes from <agent>/<run>`, and its time is when `ap apply` ran, in UTC.
#[test]
fn uncommitted_files_land_as_one_last_commit() {
    // Your repository has commits or none, and the agent commits or doesn't.
    for (name, first, commits) in [
        ("uncommitted", true, true),
        ("uncommitted-only", true, false),
        ("uncommitted-empty", false, false),
        ("uncommitted-empty-commits", false, true),
    ] {
        let old = |share: &Path| {
            repo::commit(share, "old.txt", "old\n", "old");
        };
        let repository = Repository::with(
            name,
            first,
            Setup {
                plain: Some("plain"),
                before: first.then_some(&old as &dyn Fn(&Path)),
                ..Setup::default()
            },
        );
        let (share, pending, guest) = (repository.share(), &repository.pending, &repository.guest);
        if commits {
            repository.commit("docs/guide.md", "read me\n");
            repository.commit("docs/old.md", "gone soon\n");
        }
        repository.land();
        // A file put in, in a directory the agent made, an executable, and
        // a symlink to the file.
        dir(pending, "notes", 0o755);
        write(pending, "notes/new.txt", 0o644, b"new\n");
        fs::create_dir(guest.join("notes")).unwrap();
        fs::write(guest.join("notes/new.txt"), "new\n").unwrap();
        write(pending, "run.sh", 0o755, b"#!/bin/sh\n");
        fs::write(guest.join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(guest.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        link(pending, "latest", "notes/new.txt");
        symlink("notes/new.txt", guest.join("latest")).unwrap();
        // A file changed, and one removed, of yours and of the agent's.
        let mut changed = Vec::new();
        if first {
            changed.push(("README", "old.txt"));
        }
        if commits {
            changed.push(("docs/guide.md", "docs/old.md"));
        }
        for (change_it, remove_it) in changed {
            change(share, pending, change_it, 0o644, b"changed\n");
            fs::write(guest.join(change_it), "changed\n").unwrap();
            delete(share, pending, remove_it);
            fs::remove_file(guest.join(remove_it)).unwrap();
        }
        let tree = repository.tree_after(&[&["add", "-A"]]);

        let (output, during) = repository.apply_timed();

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stdout(&output), "");
        repository.assert_last_commit(&tree, during);
        let files = repo::run(
            share,
            &[
                "ls-tree",
                "-r",
                &repository.branch(),
                "--",
                "run.sh",
                "latest",
            ],
        );
        let blob = repo::run(
            share,
            &["rev-parse", &format!("{}:latest", repository.branch())],
        );
        assert_eq!(
            repo::run(share, &["cat-file", "blob", &blob]),
            "notes/new.txt"
        );
        assert!(files.starts_with("120000 blob "), "{files}");
        assert!(files.contains("\n100755 blob "), "{files}");
        // Your working tree is as it was, and the run's other share lands.
        assert!(!repository.scratch.exists("notes"));
        assert!(repository.scratch.root.join("plain/file").exists());
        if first {
            assert_eq!(repository.scratch.read("README"), "hello\n");
            assert_eq!(repository.scratch.read("old.txt"), "old\n");
        }
    }
}

/// A change on your side to a file the agent never wrote doesn't land in
/// the last commit, which holds the file as the agent's `HEAD` does, but
/// it lands on the branch once the agent commits it.
// spec(SHARE): When the share's root on your host holds a `.git` directory, the agent's commits, and the files it wrote but didn't commit, land as a new branch, `ap/<agent>/<run>`, imported as git objects and checked with `git fsck`.
// spec(SHARE): A file that the agent never changed or removed, or that `ap apply` skips, git-ignored ones included, is in the last commit as the agent's `HEAD` holds it, so a change you made to it during the run is left out.
#[test]
fn your_change_lands_only_if_the_agent_commits_it() {
    for commits in [false, true] {
        let name = ["yours-uncommitted", "yours-committed"][usize::from(commits)];
        let repository = Repository::new(name, true, &[]);
        let share = repository.share();
        fs::write(share.join("README"), "yours\n").unwrap();
        write(&repository.pending, "notes.txt", 0o644, b"mine\n");
        fs::write(repository.guest.join("notes.txt"), "mine\n").unwrap();
        if commits {
            fs::write(repository.guest.join("README"), "yours\n").unwrap();
            repo::run(&repository.guest, &["commit", "-q", "-am", "yours"]);
            repository.land();
        }
        let tree = repository.tree_after(&[&["add", "notes.txt"]]);

        let (output, during) = repository.apply_timed();

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        repository.assert_last_commit(&tree, during);
        let readme = repo::run(share, &["show", &format!("{}:README", repository.branch())]);
        assert_eq!(readme, ["hello", "yours"][usize::from(commits)]);
    }
}

#[test]
fn each_share_s_report_starts_with_a_line_that_names_it() {
    let scratch = Scratch::new("shares");
    let other = scratch.root.join("other");
    fs::create_dir(&other).unwrap();
    let runs = scratch.runs();
    let run = runs.create("notes", 1).unwrap().name;
    runs.create_pending(&run).unwrap();
    for root in [&scratch.share, &other] {
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        let pending = runs.create_pending_share(&run, root).unwrap();
        fs::create_dir(pending.join("tree")).unwrap();
        fs::write(pending.join("records"), "").unwrap();
        write(&pending, "out.log", 0o644, b"log\n");
        write(&pending, "kept", 0o644, b"x\n");
    }
    let pending = runs.pending_shares(&run).unwrap()[1].dir.clone();
    fs::write(pending.join("tree/pipe"), "").unwrap();
    record(&pending, "FIFO \"pipe\" 644");

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "share {}\nskipped pipe: it is a fifo, and special files are never applied\nskipped 2 git-ignored files\n",
            other.display()
        )
    );
    assert_eq!(fs::read_to_string(other.join("kept")).unwrap(), "x\n");
    assert_eq!(scratch.read("kept"), "x\n");
}

/// The `.git` and the `.gitignore` beside a shared file are of a repository
/// that the share doesn't hold.
// spec(SHARE): A shared file is its share's root, and its path is its name.
// spec(SHARE): A shared file is applied as a file, even if a `.git` directory or a `.gitignore` file lies beside it, because neither is in its share.
#[test]
fn a_shared_file_lands_as_a_file_beside_a_repository() {
    let scratch = Scratch::new("shared-file");
    let share = &scratch.share;
    let runs = scratch.runs();
    let run = runs.create("notes", 1).unwrap().name;
    runs.create_pending(&run).unwrap();
    for path in [".git/HEAD", ".git/objects/x", ".git/refs/x"] {
        let path = share.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "x\n").unwrap();
    }
    fs::write(share.join(".gitignore"), "*.md\n").unwrap();
    for name in ["mine.md", "both.md"] {
        fs::write(share.join(name), "yours\n").unwrap();
        fs::set_permissions(share.join(name), fs::Permissions::from_mode(0o644)).unwrap();
        let pending = runs.create_pending_share(&run, &share.join(name)).unwrap();
        ap::pending::mark_file(&pending).unwrap();
        fs::create_dir(pending.join("tree")).unwrap();
        fs::write(pending.join("records"), "").unwrap();
        change(share, &pending, name, 0o644, b"agent\n");
    }

    let output = scratch.ap(&["diff", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let shown = stdout(&output);
    for name in ["mine.md", "both.md"] {
        let root = share.join(name);
        let start = format!("share {}\ndiff --git a/{name} b/{name}\n", root.display());
        assert!(shown.contains(&start), "{shown}");
    }
    assert!(
        !shown.contains("commit") && !shown.contains("skipped"),
        "{shown}"
    );

    // One changed on your side too, so it stays pending until you discard
    // it, even once you remove yours.
    fs::write(share.join("both.md"), "yours, again\n").unwrap();
    let both = format!(
        "share {}\nskipped both.md: it changed on your side after the agent first changed it\n",
        share.join("both.md").display()
    );
    for _ in 0..2 {
        let output = scratch.ap(&["apply", &run]);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(stdout(&output), both);
        assert_eq!(scratch.read("mine.md"), "agent\n");
    }
    assert_eq!(scratch.read("both.md"), "yours, again\n");
    fs::remove_file(share.join("both.md")).unwrap();
    let output = scratch.ap(&["diff", &run]);
    assert_eq!(stdout(&output), both, "{}", stderr(&output));
    let output = scratch.ap(&["discard", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!scratch.store().join("pending").join(&run).exists());
    assert_eq!(scratch.names(""), [".git", ".gitignore", "mine.md"]);
}

/// Sets a limit on the size of a file `ap` writes, and what `SIGXFSZ` does
/// once it writes past it.
fn limit_file_size(command: &mut Command, on_signal: libc::sighandler_t) {
    repo::limit_file_size(command, 1 << 16);
    // SAFETY: `signal` is async-signal-safe, and touches nothing but the
    // child.
    unsafe {
        command.pre_exec(move || {
            libc::signal(libc::SIGXFSZ, on_signal);
            Ok(())
        });
    }
}

/// From #304: `ap apply` writes each file beside its target and renames it
/// into place. A write that fails, here because the file is larger than
/// `ap` may write, leaves your file as it was, and nothing beside it.
#[test]
fn a_failed_write_leaves_your_file_as_it_was() {
    let scratch = Scratch::new("failed-write");
    let share = &scratch.share;
    fs::write(share.join("big"), "yours\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    let large = vec![b'x'; 1 << 20];
    change(share, &pending, "big", 0o644, &large);
    write(&pending, "small", 0o644, b"s\n");

    let mut command = scratch.command(&["apply", &run]);
    limit_file_size(&mut command, libc::SIG_IGN);
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "failed big: File too large (os error 27)\n"
    );
    assert_eq!(scratch.read("big"), "yours\n");
    assert_eq!(scratch.read("small"), "s\n");
    assert_eq!(scratch.names(""), ["big", "small"]);
    let output = scratch.ap(&["apply", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(fs::read(share.join("big")).unwrap(), large);
    assert!(!scratch.store().join("pending").join(&run).exists());
}

/// From #1852: `ap apply` lands the agent's new file, and then lets go of
/// its only other copy: it rewrites the run's records without it, and
/// removes the run's pending directory. Each of those reaches the disk
/// within seconds, and a file's data can take 30, so a crash between them
/// would leave the file empty, with nothing pending to bring it back. So
/// its data is synced first, before the file's rename.
#[cfg(target_os = "linux")]
#[test]
fn a_file_apply_lands_is_synced_before_its_pending_copy_goes() {
    let scratch = Scratch::new("synced");
    let share = &scratch.share;
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "new.txt", 0o644, b"new\n");

    let text = scratch.traced(&["apply", &run]);

    assert_eq!(scratch.read("new.txt"), "new\n");
    let calls: Vec<_> = text.lines().filter_map(traced).collect();
    let file = share.join("new.txt");
    let renamed = (calls.iter())
        .position(|(name, paths)| name.starts_with("rename") && paths.last() == Some(&file))
        .unwrap_or_else(|| panic!("nothing was renamed to {}:\n{text}", file.display()));
    let temp = &calls[renamed].1[0];
    // The first rename or removal beneath the run's pending directory, which
    // is where its copy starts to go.
    let gone = scratch.store().join("pending").join(&run);
    let going = (calls.iter())
        .position(|(name, paths)| {
            matches!(
                *name,
                "unlink" | "unlinkat" | "rmdir" | "rename" | "renameat" | "renameat2"
            ) && paths.last().is_some_and(|path| path.starts_with(&gone))
        })
        .unwrap_or_else(|| panic!("nothing changed beneath {}:\n{text}", gone.display()));
    let synced = (calls[..going].iter().enumerate()).any(|(at, (name, paths))| match *name {
        "fsync" | "fdatasync" => at < renamed && *paths == [temp.clone()],
        _ => false,
    });
    assert!(synced, "{text}");
}

/// From #2179: what `ap apply` landed is on disk before the records let go
/// of it, and the records are before their copies go.
#[cfg(target_os = "linux")]
#[test]
fn a_crash_can_t_undo_a_rename_in_a_share_s_pending_directory() {
    let scratch = Scratch::new("synced-records");
    let share = &scratch.share;
    fs::create_dir(share.join("old")).unwrap();
    fs::write(share.join("old/gone"), "gone\n").unwrap();
    fs::create_dir(share.join("yours")).unwrap();
    fs::write(share.join("yours/gone"), "gone\n").unwrap();
    fs::write(share.join("yours/stays"), "stays\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    delete(share, &pending, "old/gone");
    delete(share, &pending, "old");
    delete(share, &pending, "yours/gone");
    record(&pending, &base(share, "made"));
    dir(&pending, "made", 0o311);
    change(share, &pending, "made/new.txt", 0o644, b"new\n");

    let text = scratch.traced(&["apply", &run]);

    let expected = [
        // What it is about to land, before it changes anything.
        "sync the pending tree",
        "sync pending landed",
        "sync pending",
        "remove yours/gone",
        "remove old/gone",
        "remove old",
        "rename made/new.txt",
        "sync the share",
        "sync made",
        "sync yours",
        // Once more, with the mode the agent gave it.
        "sync made",
        "rename pending records",
        "sync pending",
        "remove the pending tree",
        "remove pending",
    ];
    assert_eq!(steps(&text, share, &pending), expected, "{text}");
}

/// A stopped `ap apply` may have synced nothing that it changed, so the
/// next one does, where it landed a file, deleted one, and left a partial
/// copy.
#[cfg(target_os = "linux")]
#[test]
fn what_a_stopped_apply_landed_is_synced_by_the_next() {
    let scratch = Scratch::new("synced-later");
    let share = &scratch.share;
    for dir in ["deleted", "partial"] {
        fs::create_dir(share.join(dir)).unwrap();
        fs::write(share.join(dir).join("yours"), "yours\n").unwrap();
    }
    fs::write(share.join("deleted/gone"), "gone\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    delete(share, &pending, "deleted/gone");
    fs::remove_file(share.join("deleted/gone")).unwrap();
    change(share, &pending, "made/a", 0o644, b"a\n");
    fs::create_dir(share.join("made")).unwrap();
    fs::write(share.join("made/a"), "a\n").unwrap();
    fs::write(share.join("partial/.ap-1"), "").unwrap();
    let journal = format!(
        "{}\nTEMP \"partial/file\" \"partial/.ap-1\"\n",
        base(share, "made/a")
    );
    fs::write(pending.join("landed"), journal).unwrap();

    let text = scratch.traced(&["apply", &run]);

    let expected = [
        "remove partial/.ap-1",
        "sync the pending tree",
        "sync deleted",
        "sync made",
        "sync partial",
        "rename pending records",
        "sync pending",
        "remove the pending tree",
        "remove pending",
    ];
    assert_eq!(steps(&text, share, &pending), expected, "{text}");
}

/// Nothing names a partial copy once the journal is gone, so its removal
/// is on disk before that.
#[cfg(target_os = "linux")]
#[test]
fn a_crash_can_t_undo_the_removal_of_a_partial_copy_by_discard() {
    let scratch = Scratch::new("synced-discard");
    let share = &scratch.share;
    let (run, pending) = scratch.run("notes", 1);
    partial_copy(share, &pending);

    let text = scratch.traced(&["discard", &run]);

    let expected = [
        "remove partial/.ap-1",
        "sync partial",
        "remove the pending tree",
        "remove pending",
    ];
    assert_eq!(steps(&text, share, &pending), expected, "{text}");
}

/// An `ap discard` killed once it removed a partial copy may not have synced
/// that, so the next one does, though it finds no copy.
#[cfg(target_os = "linux")]
#[test]
fn what_a_killed_discard_removed_is_synced_by_the_next() {
    let scratch = Scratch::new("synced-discard-later");
    let share = &scratch.share;
    let (run, pending) = scratch.run("notes", 1);
    partial_copy(share, &pending);
    let args = ["discard", &run];
    scratch.killed(&args, "fsync", 1, &[share.join("partial")]);
    assert!(scratch.names("partial").is_empty());
    assert!(pending.join("landed").exists());

    let text = scratch.traced(&args);

    let expected = ["sync partial", "remove the pending tree", "remove pending"];
    assert_eq!(steps(&text, share, &pending), expected, "{text}");
}

/// A branch's objects, and the note of its commit, are on disk before git
/// writes it, and the branch is before the records let go of its changes.
#[cfg(target_os = "linux")]
#[test]
fn a_crash_can_t_undo_the_note_of_a_branch_that_was_written() {
    let files = [
        "sync the ref",
        "sync .git/refs/heads/ap/notes/RUN",
        "sync .git/refs/heads/ap/notes",
        "sync .git/refs/heads/ap",
        "sync .git/refs/heads",
        "sync .git/refs",
    ];
    // Git makes `refs/heads` there too, as a file.
    let reftable = [
        "sync the ref",
        "sync .git/refs/heads",
        "sync .git/refs",
        "sync .git/reftable",
    ];
    for (format, refs) in [("files", &files[..]), ("reftable", &reftable)] {
        let init = format!("--ref-format={format}");
        let repository = Repository::new(&format!("synced-{format}"), true, &[&init]);
        repository.commit("README", "hello, world\n");
        repository.land();

        let text = repository.scratch.traced(&["apply", &repository.run]);

        assert!(repository.has_branch());
        let before = [
            "sync the pending tree",
            "sync the pack",
            "sync .git/objects/pack",
            "sync .git/objects",
            "rename pending branch",
            "sync pending",
            "git update-ref",
        ];
        let after = [
            "rename pending records",
            "sync pending",
            "remove the pending tree",
            "remove pending",
        ];
        let expected = [&before[..], refs, &after].concat();
        let steps: Vec<_> = (steps(&text, repository.share(), &repository.pending).iter())
            .map(|step| step.replace(&repository.run, "RUN"))
            .collect();
        assert_eq!(steps, expected, "{text}");
    }
}

/// The steps of an `ap` that `Scratch::traced` ran whose order matters
/// after a crash, for a share and its pending directory, without
/// one that repeats the step before it. Git's own renames and removals
/// aren't steps.
#[cfg(target_os = "linux")]
fn steps(text: &str, share: &Path, pending: &Path) -> Vec<String> {
    let git = share.join(".git");
    let step = |(call, paths): (&str, Vec<PathBuf>)| {
        if call == "execve" {
            return (paths.contains(&"update-ref".into())).then(|| "git update-ref".to_owned());
        }
        let path = paths.last()?;
        let verb = match call {
            "fsync" | "fdatasync" => "sync",
            "unlink" | "unlinkat" | "rmdir" => "remove",
            _ => "rename",
        };
        let what = if path == pending {
            "pending".to_owned()
        } else if path.starts_with(pending.join("tree")) {
            "the pending tree".to_owned()
        } else if path.parent() == Some(pending)
            && (verb == "rename" || verb == "sync" && path.ends_with("landed"))
        {
            format!("pending {}", path.file_name()?.display())
        } else if path == share {
            "the share".to_owned()
        } else if verb != "sync" && path.starts_with(&git) {
            return None;
        } else if !path.exists() && verb == "sync" {
            // A temporary file, renamed or removed since.
            let refs = ["refs", "reftable"].map(|dir| git.join(dir));
            if path.starts_with(git.join("objects/pack")) {
                "the pack".to_owned()
            } else {
                (refs.iter().any(|dir| path.starts_with(dir))).then(|| "the ref".to_owned())?
            }
        } else {
            path.strip_prefix(share).ok()?.display().to_string()
        };
        Some(format!("{verb} {what}"))
    };
    let mut steps: Vec<_> = text.lines().filter_map(traced).filter_map(step).collect();
    steps.dedup();
    steps
}

/// A line of `strace -y`'s output, as the call's name and each path it
/// names. A descriptor's path is joined to the name that follows it, and
/// stands alone when none does.
#[cfg(target_os = "linux")]
fn traced(line: &str) -> Option<(&str, Vec<PathBuf>)> {
    // With `-f`, each line starts with the id of the process that called.
    let line = line.trim_start_matches(|c: char| c.is_ascii_digit() || c == ' ');
    let (name, rest) = line.split_once('(')?;
    // Spaces come before the `=` of a short call.
    let (rest, _) = rest.rsplit_once(" = ")?;
    let mut rest = rest.trim_end().strip_suffix(')')?;
    let mut paths = Vec::new();
    let mut dir: Option<PathBuf> = None;
    while let Some(at) = rest.find(['<', '"']) {
        if rest[at..].starts_with('<') {
            let (path, after) = rest[at + 1..].split_once('>')?;
            paths.extend(dir.replace(PathBuf::from(path)));
            rest = after;
        } else {
            let (name, after) = rest[at + 1..].split_once('"')?;
            paths.push(
                dir.take()
                    .map_or_else(|| PathBuf::from(name), |dir| dir.join(name)),
            );
            rest = after;
        }
    }
    paths.extend(dir);
    Some((name, paths))
}

/// A write that fails in a directory the agent made read-only leaves the
/// directory one you can write in, so a later `ap apply` lands the file and
/// then gives the directory the agent's mode.
#[test]
fn a_failed_write_in_a_read_only_directory_lands_later() {
    let scratch = Scratch::new("failed-sealed");
    let share = &scratch.share;
    let (run, pending) = scratch.run("notes", 1);
    record(&pending, &base(share, "sealed"));
    dir(&pending, "sealed", 0o555);
    let large = vec![b'x'; 1 << 20];
    write(&pending, "sealed/big", 0o644, &large);

    let mut command = scratch.command(&["apply", &run]);
    limit_file_size(&mut command, libc::SIG_IGN);
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "failed sealed/big: File too large (os error 27)\n"
    );
    assert_eq!(mode(&share.join("sealed")) & 0o200, 0o200);
    let output = scratch.ap(&["apply", &run]);
    let sealed = mode(&share.join("sealed"));
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(fs::read(share.join("sealed/big")).unwrap(), large);
    assert_eq!(sealed, 0o555);
    assert!(!scratch.store().join("pending").join(&run).exists());
}

/// A journal whose last record an `ap apply` was stopped while writing is
/// read without it, and added to after its last whole record, so that the
/// next `ap apply`, stopped too, leaves one the one after can read.
#[test]
fn a_journal_cut_short_is_read_and_added_to() {
    use std::os::unix::process::ExitStatusExt;
    let scratch = Scratch::new("journal-torn");
    let share = &scratch.share;
    let (run, pending) = scratch.run("notes", 1);
    let large = vec![b'x'; 1 << 20];
    write(&pending, "a", 0o644, b"a\n");
    write(&pending, "big", 0o644, &large);
    fs::write(pending.join("landed"), "BASE \"gone\" none\nBASE \"a").unwrap();

    let mut command = scratch.command(&["apply", &run]);
    limit_file_size(&mut command, libc::SIG_DFL);
    let output = command.output().unwrap();

    assert_eq!(output.status.signal(), Some(libc::SIGXFSZ));
    let output = scratch.ap(&["apply", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(scratch.names(""), ["a", "big"]);
    assert_eq!(scratch.read("a"), "a\n");
    assert_eq!(fs::read(share.join("big")).unwrap(), large);
    assert!(!scratch.store().join("pending").join(&run).exists());
}

/// A file a stopped `ap apply` landed is neither read nor written again,
/// even one the agent left so that you can't read it.
#[test]
fn a_file_a_stopped_apply_landed_is_left_as_it_is() {
    let scratch = Scratch::new("journal-unreadable");
    let share = &scratch.share;
    fs::write(share.join("a"), "old\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "a", 0o000, b"the agent's\n");
    // What the stopped `ap apply` did, and the journal it left.
    fs::write(share.join("a"), "the agent's\n").unwrap();
    fs::set_permissions(share.join("a"), fs::Permissions::from_mode(0o000)).unwrap();
    fs::write(pending.join("landed"), format!("{}\n", base(share, "a"))).unwrap();

    let output = scratch.ap(&["apply", &run]);

    fs::set_permissions(share.join("a"), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(scratch.read("a"), "the agent's\n");
    assert!(!scratch.store().join("pending").join(&run).exists());
}

/// An `ap apply` killed while it writes leaves your file as it was, and
/// everything pending, so the next one lands it, and finds the file the
/// first one landed already the agent's. It removes what the killed write
/// left beside your file.
// spec(SHARE): An `ap apply` killed while it writes a file can leave a copy of it in the same directory, until the next `ap apply` of the run, or an `ap discard`, `ap rm --force`, or `ap reset --force` that throws the run's changes away, removes it, if it is still there.
#[test]
fn an_interrupted_write_leaves_your_file_as_it_was() {
    use std::os::unix::process::ExitStatusExt;
    let scratch = Scratch::new("interrupted-write");
    let share = &scratch.share;
    fs::write(share.join("big"), "yours\n").unwrap();
    fs::write(share.join("a"), "yours\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    let large = vec![b'x'; 1 << 20];
    change(share, &pending, "a", 0o644, b"the agent's\n");
    change(share, &pending, "big", 0o644, &large);
    // `b/file` lands before `big`, and `b` gets its mode only once the
    // records are rewritten.
    record(&pending, &base(share, "b"));
    dir(&pending, "b", 0o555);
    write(&pending, "b/file", 0o644, b"b\n");

    let mut command = scratch.command(&["apply", &run]);
    limit_file_size(&mut command, libc::SIG_DFL);
    let output = command.output().unwrap();

    assert_eq!(output.status.signal(), Some(libc::SIGXFSZ));
    assert_eq!(scratch.read("a"), "the agent's\n");
    assert_eq!(scratch.read("b/file"), "b\n");
    assert_eq!(scratch.read("big"), "yours\n");
    assert!(scratch.runs().has_pending(&run).unwrap());
    let names = scratch.names("");
    assert!(
        names.iter().any(|name| name.starts_with(".ap-")),
        "{names:?}"
    );
    let output = scratch.ap(&["apply", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let sealed = mode(&share.join("b"));
    assert_eq!(stdout(&output), "");
    assert_eq!(scratch.names(""), ["a", "b", "big"]);
    assert_eq!(fs::read(share.join("big")).unwrap(), large);
    assert_eq!(scratch.read("b/file"), "b\n");
    assert_eq!(sealed, 0o555);
    assert!(!scratch.store().join("pending").join(&run).exists());
}

/// An `ap apply` killed while it writes a file in a directory the agent
/// made in place of yours leaves a copy there. The next one removes it
/// before it looks for what you put beneath the directory since, so it
/// doesn't report the copy as yours, and neither does `ap diff` before it.
// spec(SHARE): An `ap apply` killed while it writes a file can leave a copy of it in the same directory, until the next `ap apply` of the run, or an `ap discard`, `ap rm --force`, or `ap reset --force` that throws the run's changes away, removes it, if it is still there.
#[test]
fn an_interrupted_write_in_a_directory_the_agent_made_again_lands_later() {
    use std::os::unix::process::ExitStatusExt;
    let scratch = Scratch::new("interrupted-remade");
    let share = &scratch.share;
    fs::create_dir(share.join("e")).unwrap();
    fs::write(share.join("e/x"), "yours\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    let large = vec![b'x'; 1 << 20];
    // The agent removes `e` with what is in it, and makes it again.
    delete(share, &pending, "e/x");
    delete(share, &pending, "e");
    record(&pending, "DIR \"e\" 755 opaque");
    write(&pending, "e/big", 0o644, &large);

    let mut command = scratch.command(&["apply", &run]);
    limit_file_size(&mut command, libc::SIG_DFL);
    let output = command.output().unwrap();

    assert_eq!(output.status.signal(), Some(libc::SIGXFSZ));
    let names = scratch.names("e");
    assert!(
        names.iter().any(|name| name.starts_with(".ap-")),
        "{names:?}"
    );
    let output = scratch.ap(&["diff", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let shown = stdout(&output);
    let named: Vec<&str> = shown.lines().filter(|line| line.contains(".ap-")).collect();
    assert_eq!(named, Vec::<&str>::new());
    let output = scratch.ap(&["apply", &run]);
    assert_eq!(stdout(&output), "");
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(scratch.names("e"), ["big"]);
    assert_eq!(fs::read(share.join("e/big")).unwrap(), large);
    assert!(!scratch.store().join("pending").join(&run).exists());
}

/// From #2765: your share can become a repository after an `ap apply` was
/// killed in it. The next one imports a branch, and removes the copy too.
// spec(SHARE): An `ap apply` killed while it writes a file can leave a copy of it in the same directory, until the next `ap apply` of the run, or an `ap discard`, `ap rm --force`, or `ap reset --force` that throws the run's changes away, removes it, if it is still there.
#[test]
fn an_import_removes_what_a_killed_apply_left() {
    let scratch = Scratch::new("interrupted-then-repository");
    let share = &scratch.share;
    let (run, pending) = killed_apply(&scratch);
    repo::run(share, &["init", "-q"]);

    let output = scratch.ap_with_git(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(scratch.names(""), [".git", "big"]);
    assert_eq!(scratch.read("big"), "yours\n");
    let branch = format!("ap/notes/{run}");
    let landed = repo::run(share, &["ls-tree", "-r", "--name-only", &branch]);
    assert_eq!(landed, "big");
    assert!(!pending.exists());
}

// spec(SHARE): When one that throws the changes away, or an `ap apply` that imports a branch, can't remove the copy, it says why, exits 1, and keeps the run's changes pending.
#[test]
fn an_import_waits_while_a_partial_copy_can_t_be_removed() {
    let scratch = Scratch::new("stuck-copy-import");
    let share = &scratch.share;
    let (run, pending) = scratch.run("notes", 1);
    partial_copy(share, &pending);
    repo::run(share, &["init", "-q"]);
    let partial = share.join("partial");
    fs::set_permissions(&partial, fs::Permissions::from_mode(0o555)).unwrap();

    let refused = scratch.ap_with_git(&["apply", &run]);

    fs::set_permissions(&partial, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(refused.status.code(), Some(1));
    let said = format!(
        "ap: run {run}: {}: {STUCK}, so everything stays pending\n",
        share.display()
    );
    assert_eq!(stderr(&refused), said);
    assert_eq!(repo::run(share, &["for-each-ref"]), "");
    assert!(scratch.runs().has_pending(&run).unwrap());

    let output = scratch.ap_with_git(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(scratch.names("partial").is_empty());
    assert!(!pending.exists());
}

/// From #3470: a directory you made read-only keeps the copy that a killed
/// `ap apply` left there. The next one lands the rest, and the one after,
/// once you can write in the directory again, removes the copy.
// spec(SHARE): An `ap apply` killed while it writes a file can leave a copy of it in the same directory, until the next `ap apply` of the run, or an `ap discard`, `ap rm --force`, or `ap reset --force` that throws the run's changes away, removes it, if it is still there.
#[test]
fn a_partial_copy_that_can_t_be_removed_goes_with_a_later_apply() {
    let scratch = Scratch::new("stuck-copy-apply");
    let share = &scratch.share;
    let (run, pending) = scratch.run("notes", 1);
    partial_copy(share, &pending);
    write(&pending, "other", 0o644, b"other\n");
    let partial = share.join("partial");
    fs::set_permissions(&partial, fs::Permissions::from_mode(0o555)).unwrap();

    // The second finds what the first left, and leaves the same.
    for _ in 0..2 {
        let stuck = scratch.ap(&["apply", &run]);

        assert_eq!(stuck.status.code(), Some(1), "{}", stderr(&stuck));
        let printed = stdout(&stuck);
        assert!(printed.starts_with("failed partial/file: "), "{printed}");
        assert_eq!(scratch.read("other"), "other\n");
        assert_eq!(scratch.names("partial"), [".ap-1"]);
    }
    fs::set_permissions(&partial, fs::Permissions::from_mode(0o755)).unwrap();

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(scratch.names("partial"), ["file"]);
    assert_eq!(scratch.read("partial/file"), "the agent's\n");
    assert!(!pending.exists());
}

/// A file that wouldn't stay pending by itself does while its copy is
/// stuck, or nothing would name the copy. The copy is never taken for a
/// file of yours, even in a directory the agent made in place of yours.
// spec(SHARE): When any other `ap apply` can't remove the copy, the write of the file it is a copy of fails, so that file stays pending, even if it was applied already or is skipped.
#[test]
fn a_file_stays_pending_while_its_partial_copy_can_t_be_removed() {
    let failed = format!("failed partial/file: {STUCK}\n");
    let changed =
        "skipped partial/file: it changed on your side after the agent first changed it\n";
    let ignored = "skipped 1 git-ignored file\n";
    let (yours, agents) = (Some("yours\n"), Some("the agent's\n"));
    // What is at `partial/file` until the copy is gone, and after, and what
    // each `ap apply` prints.
    let cases = [
        ("landed", [agents, agents], [failed.as_str(), ""]),
        ("changed", [yours, yours], [&failed, changed]),
        ("ignored", [None, None], [&failed, ignored]),
        ("made-again", [None, agents], [&failed, ""]),
    ];
    for (case, [before, after], [first, second]) in cases {
        let scratch = Scratch::new(&format!("stuck-copy-{case}"));
        let share = &scratch.share;
        let (run, pending) = scratch.run("notes", 1);
        record(&pending, &base(share, "partial/file"));
        partial_copy(share, &pending);
        if case == "made-again" {
            record(&pending, &base(share, "partial"));
            record(&pending, "DIR \"partial\" 755 opaque");
        }
        let partial = share.join("partial");
        let file = partial.join("file");
        if let Some(before) = before {
            fs::write(&file, before).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        }
        if case == "ignored" {
            fs::write(share.join(".gitignore"), "file\n").unwrap();
        }
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o555)).unwrap();

        let stuck = scratch.ap(&["apply", &run]);

        fs::set_permissions(&partial, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(stdout(&stuck), first, "{case}");
        assert_eq!(stuck.status.code(), Some(1), "{case}: {}", stderr(&stuck));
        assert_eq!(fs::read_to_string(&file).ok().as_deref(), before, "{case}");
        assert!(scratch.exists("partial/.ap-1"), "{case}");
        assert!(scratch.runs().has_pending(&run).unwrap(), "{case}");

        let output = scratch.ap(&["apply", &run]);

        assert_eq!(stdout(&output), second, "{case}");
        assert!(!scratch.exists("partial/.ap-1"), "{case}");
        let conflict = second == changed;
        assert_eq!(output.status.code(), Some(i32::from(conflict)), "{case}");
        assert_eq!(pending.exists(), conflict, "{case}");
        assert_eq!(fs::read_to_string(&file).ok().as_deref(), after, "{case}");
    }
}

/// An `ap apply` that can't write a file, and then can't remove the copy it
/// made of it either, as when the filesystem turns read-only, leaves the
/// copy for a later one to remove.
#[cfg(target_os = "linux")]
#[test]
fn a_copy_that_a_failed_write_leaves_goes_with_a_later_apply() {
    let scratch = Scratch::new("stuck-copy-new");
    let share = &scratch.share;
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "partial/file", 0o644, b"the agent's\n");
    let partial = share.join("partial");
    fs::create_dir(&partial).unwrap();

    let calls = "?renameat,renameat2,unlinkat";
    let options = [
        "-e",
        &format!("trace={calls}"),
        "-e",
        &format!("inject={calls}:error=EROFS"),
        "-P",
        partial.to_str().unwrap(),
    ];
    let failed = scratch.strace(&options, &["apply", &run]);

    let why = "Read-only file system (os error 30)";
    assert_eq!(stdout(&failed), format!("failed partial/file: {why}\n"));
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    let names = scratch.names("partial");
    assert!(
        matches!(&names[..], [name] if name.starts_with(".ap-")),
        "{names:?}"
    );

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(scratch.names("partial"), ["file"]);
    assert!(!pending.exists());
}

/// From #2746: a power loss at any step of an `ap apply` can keep what it
/// did to your files, and lose what it never synced of its journal. The
/// next one still finds each file that landed the agent's, even one the
/// agent left so that you can't read it, and removes each partial copy.
/// From #3189: it can empty each of the agent's copies that wasn't synced.
// spec(SHARE): When an `ap apply` was stopped, neither `ap diff` nor the next `ap apply` of the run reports a file it applied as changed on your side, unless you changed it since.
// spec(SHARE): A file of yours that it was about to apply counts as one it applied if it is the same as the agent's or, where you can't read it, if it took the place of what you had, with the agent's permission bits and size.
#[cfg(target_os = "linux")]
#[test]
fn a_power_loss_at_any_step_leaves_no_file_that_landed_changed_on_your_side() {
    let files = [
        ("a", 0o644, "a\n"),
        ("locked", 0o000, "locked\n"),
        ("made/new", 0o755, "new\n"),
    ];
    let mut landed = BTreeSet::new();
    let calls = "?mkdir mkdirat ?rename ?renameat renameat2 ?unlink unlinkat ?rmdir fsync";
    for call in calls.split(' ') {
        for nth in 1.. {
            let scratch = Scratch::new("power-loss");
            let share = &scratch.share;
            for name in ["a", "gone", "link", "locked"] {
                fs::write(share.join(name), "yours\n").unwrap();
            }
            let (run, pending) = scratch.run("notes", 1);
            delete(share, &pending, "gone");
            record(&pending, &base(share, "link"));
            link(&pending, "link", "a");
            for (path, mode, data) in files {
                change(share, &pending, path, mode, data.as_bytes());
            }
            let copies = files.map(|(path, ..)| path);
            if !scratch.loses_power(&["apply", &run], call, nth, &pending, &copies) {
                break;
            }
            let there = |(path, bits, _): &&(&str, u32, &str)| {
                scratch.exists(path) && mode(&share.join(path)) == *bits
            };
            // Mode bits tell yours from the agent's, but for `a`.
            landed.insert(files[1..].iter().filter(there).count());

            // With no records left, nothing is pending.
            let step = format!("{call} {nth}");
            if fs::read(pending.join("records")).is_ok_and(|records| !records.is_empty()) {
                let output = scratch.ap(&["diff", &run]);
                assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
                let shown = stdout(&output);
                assert!(!shown.contains("skipped"), "{step}: {shown}");
                assert!(!shown.contains(".ap-"), "{step}: {shown}");
                let output = scratch.ap(&["apply", &run]);
                assert_eq!(stdout(&output), "", "{step}");
                assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
            }
            assert_eq!(scratch.names(""), ["a", "link", "locked", "made"], "{step}");
            assert_eq!(scratch.names("made"), ["new"], "{step}");
            assert_eq!(fs::read_link(share.join("link")).unwrap(), Path::new("a"));
            for (path, bits, data) in files {
                assert_eq!(mode(&share.join(path)), bits, "{step}: {path}");
                fs::set_permissions(share.join(path), fs::Permissions::from_mode(0o644)).unwrap();
                assert_eq!(scratch.read(path), data, "{step}: {path}");
            }
        }
    }
    // It lost power before, between, and after the files landed.
    assert_eq!(landed, BTreeSet::from([0, 1, 2]));
}

/// A file you can't read, with the agent's mode and size, counts as one a
/// stopped `ap apply` landed only if it isn't the one you had before, and
/// you didn't change it since it landed. The one you had before is replaced,
/// and none of them stops the rest of the share. Neither does a pending copy
/// that is gone.
// spec(SHARE): A file of yours that it was about to apply counts as one it applied if it is the same as the agent's or, where you can't read it, if it took the place of what you had, with the agent's permission bits and size.
#[test]
fn a_file_you_can_t_read_counts_as_landed_only_if_it_replaced_yours() {
    let scratch = Scratch::new("unreadable-landed");
    let share = &scratch.share;
    // Writes a file that you can't read, and returns it open.
    let lock = |name: &str, data: &str| {
        fs::write(share.join(name), data).unwrap();
        let file = fs::File::open(share.join(name)).unwrap();
        fs::set_permissions(share.join(name), fs::Permissions::from_mode(0o000)).unwrap();
        file
    };
    lock("before", "yours\n");
    lock("link", "yours\n");
    fs::write(share.join("lost"), "yours\n").unwrap();
    fs::create_dir(share.join("landed")).unwrap();
    let (run, pending) = scratch.run("notes", 1);
    for name in ["before", "landed", "since"] {
        change(share, &pending, name, 0o000, b"agent\n");
    }
    record(&pending, &base(share, "link"));
    link(&pending, "link", "z");
    change(share, &pending, "lost", 0o644, b"agent\n");
    fs::remove_file(pending.join("tree/lost")).unwrap();
    write(&pending, "z", 0o644, b"z\n");
    // The stopped `ap apply` landed two of them, one in place of your
    // directory, and you changed the other since.
    // Held open, so that the file can't get its inode, as on ext4 (#3188).
    let yours = fs::File::open(share.join("landed")).unwrap();
    fs::remove_dir(share.join("landed")).unwrap();
    lock("landed", "agent\n");
    drop(yours);
    let since = lock("since", "agent\n");
    let mut journal: String = ["before", "landed", "link", "lost", "since", "z"]
        .map(|name| format!("TEMP \"{name}\" \".ap-{name}\"\n"))
        .concat();
    journal += &format!("BASE \"landed\" none\n{}\n", base(share, "since"));
    fs::write(pending.join("landed"), journal).unwrap();
    since.set_modified(std::time::UNIX_EPOCH).unwrap();

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(
        stdout(&output),
        concat!(
            "failed lost: No such file or directory (os error 2)\n",
            "skipped since: it changed on your side after the agent first changed it\n",
        ),
        "{}",
        stderr(&output)
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(scratch.read("z"), "z\n");
    assert_eq!(fs::read_link(share.join("link")).unwrap(), Path::new("z"));
    fs::set_permissions(share.join("before"), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(scratch.read("before"), "agent\n");
}

/// Only a file that a stopped `ap apply` was about to land is taken as one
/// it landed, and not one that it left for you, though you made that the
/// same as the agent's too.
// spec(SHARE): A file of yours that it was about to apply counts as one it applied if it is the same as the agent's or, where you can't read it, if it took the place of what you had, with the agent's permission bits and size.
#[cfg(target_os = "linux")]
#[test]
fn a_file_you_made_the_agent_s_counts_as_landed_only_if_it_was_about_to() {
    let scratch = Scratch::new("made-the-same");
    let share = &scratch.share;
    for name in ["about-to", "left"] {
        fs::write(share.join(name), "old\n").unwrap();
        // The agent's mode, whatever the umask is.
        fs::set_permissions(share.join(name), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "about-to", 0o644, b"the agent's\n");
    change(share, &pending, "left", 0o644, b"the agent's\n");
    fs::write(share.join("left"), "the agent's\n").unwrap();
    scratch.killed(&["apply", &run], "renameat", 1, &[]);
    assert_eq!(scratch.read("about-to"), "old\n");
    fs::write(share.join("about-to"), "the agent's\n").unwrap();

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(
        stdout(&output),
        "skipped left: it changed on your side after the agent first changed it\n"
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(scratch.read("about-to"), "the agent's\n");
    assert_eq!(scratch.names(""), ["about-to", "left"]);
}

/// The commands that throw away the changes of the run `run` of `notes`.
fn throwing_away(run: &str) -> [Vec<&str>; 3] {
    [
        vec!["discard", run],
        vec!["rm", "--force", "notes"],
        vec!["reset", "--force", "notes"],
    ]
}

/// Kills an `ap apply` while it writes the agent's `big` in place of yours,
/// which leaves a copy beside it. Returns the run, and the share's pending
/// directory.
fn killed_apply(scratch: &Scratch) -> (String, PathBuf) {
    use std::os::unix::process::ExitStatusExt;
    fs::write(scratch.share.join("big"), "yours\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    let large = vec![b'x'; 1 << 20];
    change(&scratch.share, &pending, "big", 0o644, &large);
    let mut apply = scratch.command(&["apply", &run]);
    limit_file_size(&mut apply, libc::SIG_DFL);
    let killed = apply.output().unwrap();
    assert_eq!(killed.status.signal(), Some(libc::SIGXFSZ));
    let names = scratch.names("");
    assert!(
        names.iter().any(|name| name.starts_with(".ap-")),
        "{names:?}"
    );
    (run, pending)
}

/// Why the copy that [`partial_copy`] leaves stays in a read-only directory.
const STUCK: &str = "can't remove the copy a killed `ap apply` left: partial/.ap-1: Permission denied (os error 13)";

/// Leaves what an `ap apply` killed while it wrote `partial/file` does: an
/// empty copy beside it, which the share's journal names after a record
/// that a crash garbled.
fn partial_copy(share: &Path, pending: &Path) {
    write(pending, "partial/file", 0o644, b"the agent's\n");
    fs::create_dir(share.join("partial")).unwrap();
    fs::write(share.join("partial/.ap-1"), "").unwrap();
    fs::write(
        pending.join("landed"),
        "bad\nTEMP \"partial/file\" \"partial/.ap-1\"\n",
    )
    .unwrap();
}

// spec(SHARE): An `ap apply` killed while it writes a file can leave a copy of it in the same directory, until the next `ap apply` of the run, or an `ap discard`, `ap rm --force`, or `ap reset --force` that throws the run's changes away, removes it, if it is still there.
#[test]
fn throwing_the_changes_away_removes_what_a_killed_apply_left() {
    for at in 0..3 {
        let scratch = Scratch::new(&format!("interrupted-thrown-away-{at}"));
        scratch.agent("notes");
        let (run, pending) = killed_apply(&scratch);
        let args = &throwing_away(&run)[at];

        let output = scratch.ap(args);

        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(stderr(&output), "", "{args:?}");
        assert_eq!(scratch.names(""), ["big"], "{args:?}");
        assert_eq!(scratch.read("big"), "yours\n", "{args:?}");
        assert!(!pending.exists(), "{args:?}");
    }
}

// spec(SHARE): When one that throws the changes away, or an `ap apply` that imports a branch, can't remove the copy, it says why, exits 1, and keeps the run's changes pending.
#[test]
fn the_changes_stay_while_a_partial_copy_can_t_be_removed() {
    for at in 0..3 {
        let scratch = Scratch::new(&format!("stuck-copy-{at}"));
        scratch.agent("notes");
        let share = &scratch.share;
        let (run, pending) = scratch.run("notes", 1);
        partial_copy(share, &pending);
        let partial = share.join("partial");
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o555)).unwrap();
        let args = &throwing_away(&run)[at];

        let refused = scratch.ap(args);

        fs::set_permissions(&partial, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(refused.status.code(), Some(1), "{args:?}");
        let why = format!("{}: {STUCK}\n", share.display());
        assert!(stderr(&refused).ends_with(&why), "{}", stderr(&refused));
        assert!(scratch.runs().has_pending(&run).unwrap(), "{args:?}");

        let output = scratch.ap(args);

        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(scratch.names("partial").is_empty(), "{args:?}");
        assert!(!pending.exists(), "{args:?}");
    }
}

/// The journal names each file that landed too, where no copy is left, and
/// you can move what holds the copy.
// spec(SHARE): An `ap apply` killed while it writes a file can leave a copy of it in the same directory, until the next `ap apply` of the run, or an `ap discard`, `ap rm --force`, or `ap reset --force` that throws the run's changes away, removes it, if it is still there.
#[test]
fn discard_goes_on_where_no_partial_copy_is() {
    for moved in [false, true] {
        let scratch = Scratch::new(&format!("no-copy-{moved}"));
        let share = &scratch.share;
        let (run, pending) = scratch.run("notes", 1);
        partial_copy(share, &pending);
        match moved {
            true => fs::rename(share, scratch.root.join("moved")).unwrap(),
            // One you can't read, as the agent can make a directory.
            false => {
                let partial = share.join("partial");
                fs::remove_file(partial.join(".ap-1")).unwrap();
                fs::set_permissions(&partial, fs::Permissions::from_mode(0o311)).unwrap();
            }
        }

        let output = scratch.ap(&["discard", &run]);

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "");
        assert!(!pending.exists());
    }
}

/// `ap discard` is the way out when `ap apply` can't read a share, so it
/// looks at your files only where the journal names a partial copy, and
/// passes over a record that it can't read.
#[test]
fn discard_throws_away_the_changes_of_a_share_that_apply_can_t_read() {
    let scratch = Scratch::new("unread-share");
    let share = &scratch.share;
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "a", 0o644, b"the agent's\n");
    fs::write(pending.join("landed"), "bad\nBASE \"a\" none\n").unwrap();
    let moved = scratch.root.join("moved");
    fs::rename(share, &moved).unwrap();
    symlink(&moved, share).unwrap();
    assert_eq!(scratch.ap(&["apply", &run]).status.code(), Some(1));

    let output = scratch.ap(&["discard", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!pending.exists());
}

/// From #1801: `ap apply` empties and removes your directory before it
/// writes the agent's file in its place. One killed between the two, while
/// it writes another file, leaves neither, and the next one lands the
/// agent's file, and finds no change on your side.
#[test]
fn an_interrupted_apply_lands_a_file_where_it_removed_your_directory() {
    use std::os::unix::process::ExitStatusExt;
    let scratch = Scratch::new("interrupted-replace");
    let share = &scratch.share;
    fs::create_dir(share.join("d")).unwrap();
    fs::write(share.join("d/x"), "yours\n").unwrap();
    fs::write(share.join("big"), "yours\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    let large = vec![b'x'; 1 << 20];
    // The agent empties `d` before it replaces it, and `big` lands first.
    delete(share, &pending, "d/x");
    change(share, &pending, "d", 0o644, b"the agent's\n");
    change(share, &pending, "big", 0o644, &large);

    let mut command = scratch.command(&["apply", &run]);
    limit_file_size(&mut command, libc::SIG_DFL);
    let output = command.output().unwrap();

    assert_eq!(output.status.signal(), Some(libc::SIGXFSZ));
    assert!(!scratch.exists("d"));
    assert_eq!(scratch.read("big"), "yours\n");
    let output = scratch.ap(&["apply", &run]);
    assert_eq!(stdout(&output), "");
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(scratch.names(""), ["big", "d"]);
    assert_eq!(scratch.read("d"), "the agent's\n");
    assert_eq!(fs::read(share.join("big")).unwrap(), large);
    assert!(!scratch.store().join("pending").join(&run).exists());
}

/// From #1801: an `ap apply` killed once it emptied your directories only
/// in part, before it removes the last file or the first directory in them,
/// leaves each one as it was then. The next one lands the agent's file in
/// place of the directory you left as it was, and keeps it pending where
/// you changed a file in it since.
#[cfg(target_os = "linux")]
#[test]
fn an_interrupted_apply_that_emptied_your_directory_in_part_goes_on() {
    for (nth, left) in [(4, &["y"][..]), (5, &[])] {
        let scratch = Scratch::new(&format!("interrupted-emptied-{nth}"));
        let share = &scratch.share;
        for dir in ["d", "e"] {
            fs::create_dir_all(share.join(dir).join("sub")).unwrap();
            fs::write(share.join(dir).join("x"), "yours\n").unwrap();
            fs::write(share.join(dir).join("sub/y"), "yours\n").unwrap();
        }
        let (run, pending) = scratch.run("notes", 1);
        // The agent empties each directory before it replaces it.
        for dir in ["d", "e"] {
            for path in ["sub/y", "sub", "x"] {
                delete(share, &pending, &format!("{dir}/{path}"));
            }
            change(share, &pending, dir, 0o644, b"the agent's\n");
        }

        // It removes the files in `e`, then those in `d`, `sub/y` last.
        scratch.killed(&["apply", &run], "unlinkat", nth, &[]);

        for dir in ["d", "e"] {
            assert_eq!(scratch.names(dir), ["sub"], "{nth}");
        }
        assert_eq!(scratch.names("d/sub"), left, "{nth}");
        assert!(scratch.names("e/sub").is_empty(), "{nth}");
        fs::write(share.join("e/sub/y"), "yours, again\n").unwrap();
        let output = scratch.ap(&["apply", &run]);
        let why = "it changed on your side after the agent first changed it";
        assert_eq!(
            stdout(&output),
            format!("skipped e: {why}\nskipped e/sub/y: {why}\n"),
            "{nth}"
        );
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(scratch.names(""), ["d", "e"], "{nth}");
        assert_eq!(scratch.read("d"), "the agent's\n");
        assert_eq!(scratch.read("e/sub/y"), "yours, again\n");
    }
}

/// From #1801: `ap apply` removes the rest of your directory that the
/// agent replaced, and skips the agent's file because the directory holds
/// a git-ignored file. One killed after that skips it the next time for
/// the same reason, and finds no change on your side.
#[test]
fn an_interrupted_apply_skips_your_directory_with_an_ignored_file_again() {
    use std::os::unix::process::ExitStatusExt;
    let scratch = Scratch::new("interrupted-ignored");
    let share = &scratch.share;
    fs::write(share.join(".gitignore"), "*.log\n").unwrap();
    fs::create_dir(share.join("d")).unwrap();
    fs::write(share.join("d/old.log"), "old\n").unwrap();
    fs::write(share.join("d/x"), "yours\n").unwrap();
    fs::write(share.join("big"), "yours\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    let large = vec![b'x'; 1 << 20];
    // The agent empties `d` before it replaces it, and `big` lands first.
    for path in ["d/old.log", "d/x"] {
        delete(share, &pending, path);
    }
    change(share, &pending, "d", 0o644, b"the agent's\n");
    change(share, &pending, "big", 0o644, &large);

    let mut command = scratch.command(&["apply", &run]);
    limit_file_size(&mut command, libc::SIG_DFL);
    let output = command.output().unwrap();

    assert_eq!(output.status.signal(), Some(libc::SIGXFSZ));
    assert_eq!(scratch.names("d"), ["old.log"]);
    let output = scratch.ap(&["apply", &run]);
    let why = "it would replace a directory that holds a git-ignored file";
    assert_eq!(
        stdout(&output),
        format!("skipped d: {why}\nskipped 1 git-ignored file\n")
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(scratch.names(""), [".gitignore", "big", "d"]);
    assert_eq!(scratch.read("d/old.log"), "old\n");
    assert_eq!(fs::read(share.join("big")).unwrap(), large);
    assert!(!scratch.store().join("pending").join(&run).exists());
}

/// From #1801: what changed on your side stays pending after an `ap apply`
/// that was killed, however often you run it again: your directory the
/// agent replaced, which you changed and nothing in it, and the agent's
/// file that you removed once the killed one landed it.
#[test]
fn an_interrupted_apply_keeps_what_you_changed_pending() {
    use std::os::unix::process::ExitStatusExt;
    let scratch = Scratch::new("interrupted-changed");
    let share = &scratch.share;
    fs::create_dir(share.join("d")).unwrap();
    fs::write(share.join("d/x"), "yours\n").unwrap();
    fs::write(share.join("big"), "yours\n").unwrap();
    // So that removing `d/x` moves the time of `d`, however soon it is.
    set_time(&share.join("d"), 0);
    let (run, pending) = scratch.run("notes", 1);
    let large = vec![b'x'; 1 << 20];
    // The agent empties `d` before it replaces it, and `a` lands first.
    delete(share, &pending, "d/x");
    change(share, &pending, "d", 0o644, b"the agent's\n");
    write(&pending, "a", 0o644, b"a\n");
    change(share, &pending, "big", 0o644, &large);
    // You changed `d` itself, and nothing in it.
    set_time(&share.join("d"), 1);

    let mut command = scratch.command(&["apply", &run]);
    limit_file_size(&mut command, libc::SIG_DFL);
    let output = command.output().unwrap();

    assert_eq!(output.status.signal(), Some(libc::SIGXFSZ));
    assert_eq!(scratch.read("a"), "a\n");
    fs::remove_file(share.join("a")).unwrap();
    let why = "it changed on your side after the agent first changed it";
    for _ in 0..2 {
        let output = scratch.ap(&["apply", &run]);
        assert_eq!(
            stdout(&output),
            format!("skipped a: {why}\nskipped d: {why}\n")
        );
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(scratch.names(""), ["big", "d"]);
        assert!(scratch.names("d").is_empty());
        assert_eq!(fs::read(share.join("big")).unwrap(), large);
    }
}

/// The last commit agrees with what `ap apply` says it skipped: a file under
/// a name that is `.git` on HFS+ stays, though the agent deleted it.
// spec(SHARE): Nothing is ever applied under a path component that matches `.git` case-insensitively, in any repository, including nested ones.
#[test]
fn the_last_commit_keeps_what_is_under_git() {
    let path = "sub/.g\u{200c}it/config";
    let scratch = Scratch::new("branch-git");
    repo::run(&scratch.share, &["init", "-q"]);
    // macOS git defaults to `core.protectHFS=true`, which refuses `.g\u{200c}it`.
    repo::run(&scratch.share, &["config", "core.protectHFS", "false"]);
    repo::commit(&scratch.share, "README", "hello\n", "start");
    repo::commit(&scratch.share, path, "[core]\n", "your file");
    let (run, pending) = scratch.run("notes", 1);
    repo::capture(&scratch.share, &pending);
    delete(&scratch.share, &pending, path);
    write(&pending, "new", 0o644, b"new\n");

    let output = scratch.ap_with_git(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let skipped = "skipped \"sub/.g\\342\\200\\214it/config\": it is under .git\n";
    assert!(stdout(&output).contains(skipped), "{}", stdout(&output));
    let branch = format!("ap/notes/{run}");
    let show = |path: &str| {
        let file = format!("{branch}:{path}");
        repo::run(&scratch.share, &["show", &file])
    };
    assert_eq!(show(path), "[core]");
    assert_eq!(show("new"), "new");
}

/// Writes `text` as a commit object in the agent's repository, without the
/// checks git makes, and points its `main` at it.
fn plant_commit(guest: &Path, text: &str) -> String {
    let mut hash = repo::git(guest);
    hash.args([
        "hash-object",
        "-t",
        "commit",
        "-w",
        "--literally",
        "--stdin",
    ]);
    let mut child = (hash.stdin(Stdio::piped()).stdout(Stdio::piped()))
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), text.as_bytes()).unwrap();
    let id = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    let id = id.trim().to_owned();
    repo::run(guest, &["update-ref", "refs/heads/main", &id]);
    id
}

/// An object of yours that the agent's history names as another type, which
/// `git fsck` doesn't look at, loose or packed.
// spec(SHARE): Before the agent's objects or the branch move in, `ap apply` writes the objects to a quarantine directory and runs your host's `git fsck --strict` on them, against your repository.
// spec(SHARE): If the branch import fails, everything stays pending.
#[test]
fn an_object_of_yours_named_as_another_type_keeps_everything_pending() {
    for packed in [false, true] {
        let name = format!("wrong-type-{packed}");
        let repository = Repository::new(&name, true, &[]);
        let share = repository.share();
        if packed {
            repo::run(share, &["gc", "-q", "--prune=now"]);
        }
        let start = repository.start.as_deref().unwrap();
        let blob = repo::run(share, &["rev-parse", "HEAD:README"]);
        let text = format!(
            "tree {blob}\nparent {start}\nauthor A <a@example.com> 1 +0000\ncommitter C <c@example.com> 1 +0000\n\nwrong\n"
        );
        plant_commit(&repository.guest, &text);
        repository.land();
        let records = repository.records();
        let before = repository.objects_and_refs();

        let output = repository.apply();

        let error = format!(
            "the agent's history names object {blob} as a tree, but it is a blob, so everything stays pending"
        );
        repository.stays_pending(&output, &error, &before);
        assert_eq!(repository.records(), records);
    }
}

/// A tree of the agent's names one object of its own as a file and as a
/// directory, which it can't be both.
// spec(SHARE): If the branch import fails, everything stays pending.
#[test]
fn an_object_named_as_two_types_keeps_everything_pending() {
    let repository = Repository::new("two-types", true, &[]);
    let guest = &repository.guest;
    let blob = repo::run_with(guest, &["hash-object", "-w", "--stdin"], b"new\n");
    let id = git::Id::from_hex(&blob).unwrap();
    let entry = |mode, name: &[u8]| git::TreeEntry {
        mode,
        name: name.to_vec(),
        id,
    };
    let tree = git::Object::tree(vec![entry(0o100644, b"a"), entry(0o40000, b"b")]);
    let args = ["hash-object", "-t", "tree", "-w", "--literally", "--stdin"];
    let tree = repo::run_with(guest, &args, &tree.data);
    plant_commit(
        guest,
        &format!(
            "tree {tree}\nauthor A <a@example.com> 1 +0000\ncommitter C <c@example.com> 1 +0000\n\ntwo\n"
        ),
    );
    repository.land();
    let before = repository.objects_and_refs();

    let output = repository.apply();

    let error = format!(
        "the agent's history names object {blob} as a blob, and as a tree, so everything stays pending"
    );
    repository.stays_pending(&output, &error, &before);
}

/// Git once wrote a symbolic ref as a symlink, and the run's copy of your
/// `.git` keeps one as it is.
#[test]
fn a_head_that_is_a_symlink_still_names_the_branch() {
    let symlinked = |dir: &Path| {
        let link = ["-c", "core.preferSymlinkRefs=true", "symbolic-ref"];
        repo::run(dir, &[&link[..], &["HEAD", "refs/heads/main"]].concat());
        assert!(dir.join(".git/HEAD").is_symlink());
    };
    let repository = Repository::with(
        "symlinked-head",
        true,
        Setup {
            before: Some(&symlinked),
            ..Setup::default()
        },
    );
    assert!(repository.pending.join("git/HEAD").is_symlink());
    symlinked(&repository.guest);
    repository.commit("README", "hello, world\n");
    repository.land();

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        repo::history(repository.share(), &repository.branch()),
        repo::history(&repository.guest, "HEAD")
    );
}

/// A file you removed during the run, beneath your directory whose mode
/// the agent changed, is in the last commit as the agent's `HEAD` holds it,
/// and so there is none.
// spec(SHARE): A file that the agent never changed or removed, or that `ap apply` skips, git-ignored ones included, is in the last commit as the agent's `HEAD` holds it, so a change you made to it during the run is left out.
#[test]
fn a_file_you_removed_beneath_your_directory_is_left_as_committed() {
    let keep = |share: &Path| {
        repo::commit(share, "docs/keep", "keep\n", "keep");
    };
    let repository = Repository::with(
        "yours-removed",
        true,
        Setup {
            before: Some(&keep),
            ..Setup::default()
        },
    );
    let share = repository.share();
    record(&repository.pending, &base(share, "docs"));
    dir(&repository.pending, "docs", 0o700);
    fs::remove_file(share.join("docs/keep")).unwrap();

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!repository.has_branch());
}

/// A file you removed, with its directory, beneath a directory the agent
/// wrote in, then changed the mode of, is in the last commit as the agent's
/// `HEAD` holds it.
// spec(SHARE): A file that the agent never changed or removed, or that `ap apply` skips, git-ignored ones included, is in the last commit as the agent's `HEAD` holds it, so a change you made to it during the run is left out.
#[test]
fn a_directory_you_removed_keeps_your_files_in_the_last_commit() {
    let keep = |share: &Path| {
        repo::commit(share, "docs/keep", "keep\n", "keep");
    };
    let repository = Repository::with(
        "yours-removed-dir",
        true,
        Setup {
            before: Some(&keep),
            ..Setup::default()
        },
    );
    let share = repository.share();
    write(&repository.pending, "docs/new", 0o644, b"new\n");
    fs::write(repository.guest.join("docs/new"), "new\n").unwrap();
    fs::remove_dir_all(share.join("docs")).unwrap();
    record(&repository.pending, "BASE \"docs\" none");
    record(&repository.pending, "DIR \"docs\" 700");
    let tree = repository.tree_after(&[&["add", "docs/new"]]);

    let (output, during) = repository.apply_timed();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    repository.assert_last_commit(&tree, during);
}

/// A file the agent deleted, with its directory, which it made again after
/// you removed yours, is gone from the last commit.
#[test]
fn a_file_the_agent_deleted_with_its_directory_is_gone_from_the_last_commit() {
    let keep = |share: &Path| {
        repo::commit(share, "docs/keep", "keep\n", "keep");
    };
    let repository = Repository::with(
        "agent-removed-dir",
        true,
        Setup {
            before: Some(&keep),
            ..Setup::default()
        },
    );
    let share = repository.share();
    delete(share, &repository.pending, "docs/keep");
    delete(share, &repository.pending, "docs");
    fs::remove_dir_all(share.join("docs")).unwrap();
    dir(&repository.pending, "docs", 0o755);
    let tree = repository.tree_after(&[&["rm", "-q", "--cached", "docs/keep"]]);

    let (output, during) = repository.apply_timed();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    repository.assert_last_commit(&tree, during);
}

/// A file of yours that the agent replaced with a directory, then deleted
/// with the directory above it, and that you put back, is in the last
/// commit as the agent's `HEAD` holds it, though the agent deleted a file
/// beneath its directory there.
#[test]
fn a_file_you_put_back_where_the_agent_had_a_directory_is_kept() {
    let item = |share: &Path| {
        repo::commit(share, "docs/item", "keep\n", "item");
    };
    let repository = Repository::with(
        "yours-put-back",
        true,
        Setup {
            before: Some(&item),
            ..Setup::default()
        },
    );
    let (share, pending) = (repository.share(), &repository.pending);
    delete(share, pending, "docs/item");
    dir(pending, "docs/item", 0o755);
    write(pending, "docs/item/temp", 0o644, b"temp\n");
    record(pending, "DELETE \"docs/item/temp\"");
    record(pending, "DELETE \"docs/item\"");
    delete(share, pending, "docs");
    fs::remove_dir_all(pending.join("tree/docs")).unwrap();
    fs::remove_dir_all(share.join("docs")).unwrap();
    dir(pending, "docs", 0o755);
    fs::create_dir(share.join("docs")).unwrap();
    fs::write(share.join("docs/item"), "keep\n").unwrap();

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!repository.has_branch());
}

/// A directory the agent made where its `HEAD` holds a file is a change it
/// didn't commit, and git keeps no empty directory.
#[test]
fn a_directory_in_place_of_a_committed_file_is_uncommitted() {
    let repository = Repository::new("directory-for-file", true, &[]);
    repository.commit("docs/guide.md", "read me\n");
    repository.land();
    delete(repository.share(), &repository.pending, "README");
    dir(&repository.pending, "README", 0o755);
    let tree = repository.tree_after(&[&["rm", "-q", "--cached", "README"]]);

    let (output, during) = repository.apply_timed();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    repository.assert_last_commit(&tree, during);
}

/// A branch that git can't write, because a branch of yours is named
/// where its directory goes, keeps the run's other shares pending too.
// spec(SHARE): If the branch import fails, everything stays pending.
#[test]
fn a_branch_that_can_t_be_written_keeps_every_share_pending() {
    let repository = Repository::with(
        "branch-blocked",
        true,
        Setup {
            plain: Some("plain"),
            ..Setup::default()
        },
    );
    repository.commit("README", "hello, world\n");
    repository.land();
    repo::run(repository.share(), &["branch", "ap"]);
    let plain = repository.scratch.root.join("plain");
    let shares = repository
        .scratch
        .runs()
        .pending_shares(&repository.run)
        .unwrap();
    assert_eq!(shares[0].root, plain);
    let plain_records = fs::read(shares[0].dir.join("records")).unwrap();
    let records = repository.records();
    let refs = repo::run(repository.share(), &["for-each-ref"]);

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let share = repository.share().display();
    let error = stderr(&output);
    let expected = format!(
        "ap: run {}: {share}: git update-ref failed: ",
        repository.run
    );
    assert!(error.starts_with(&expected), "{error}");
    assert!(
        error.ends_with(", so everything stays pending\n"),
        "{error}"
    );
    assert!(!plain.join("file").exists());
    assert_eq!(
        fs::read(shares[0].dir.join("records")).unwrap(),
        plain_records
    );
    assert_eq!(repository.records(), records);
    assert_eq!(repo::run(repository.share(), &["for-each-ref"]), refs);
}

/// A run with two repositories, where the second branch can't be written,
/// takes back the first.
// spec(SHARE): If the branch import fails, everything stays pending.
#[test]
fn a_second_branch_that_can_t_be_written_takes_back_the_first() {
    let scratch = Scratch::new("two-branches");
    let other = scratch.root.join("other");
    let runs = scratch.runs();
    let run = runs.create("notes", 1).unwrap().name;
    runs.create_pending(&run).unwrap();
    let mut repositories = Vec::new();
    for (root, guest) in [(&scratch.share, "guest"), (&other, "other-guest")] {
        fs::create_dir_all(root).unwrap();
        repo::run(root, &["init", "-q"]);
        repo::commit(root, "README", "hello\n", "start");
        let pending = runs.create_pending_share(&run, root).unwrap();
        fs::create_dir(pending.join("tree")).unwrap();
        fs::write(pending.join("records"), "").unwrap();
        repo::capture(root, &pending);
        let guest = scratch.root.join(guest);
        repo::guest(root, &guest);
        repo::commit(&guest, "a", "a\n", "one");
        write(&pending, "a", 0o644, b"a\n");
        repo::land(&guest, root, &pending);
        repositories.push((root.clone(), pending));
    }
    repo::run(&other, &["branch", "ap"]);
    let before: Vec<_> = (repositories.iter())
        .map(|(root, pending)| {
            let refs = repo::run(root, &["for-each-ref"]);
            (refs, fs::read(pending.join("records")).unwrap())
        })
        .collect();

    let output = scratch.ap_with_git(&["apply", &run]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let expected = format!(
        "ap: run {run}: {}: git update-ref failed: ",
        other.display()
    );
    assert!(
        stderr(&output).starts_with(&expected),
        "{}",
        stderr(&output)
    );
    let after: Vec<_> = (repositories.iter())
        .map(|(root, pending)| {
            let refs = repo::run(root, &["for-each-ref"]);
            (refs, fs::read(pending.join("records")).unwrap())
        })
        .collect();
    assert_eq!(after, before);
}

/// From #1853: `ap apply` writes the branch, and only then rewrites the
/// share's records. One killed in between leaves the branch, and every
/// change still pending, so the next one finds the branch it wrote, while
/// it names the commit it did, and lands the rest. A branch you moved
/// since is one that already exists.
// spec(SHARE): An `ap apply` stopped after it wrote the branch leaves it.
// spec(SHARE): A later `ap apply` of the run takes the branch, as it stands, as the import while it names the commit that the last `ap apply` to write it gave it.
#[test]
fn an_apply_stopped_once_it_wrote_the_branch_goes_on() {
    use std::os::unix::process::ExitStatusExt;
    let repository = Repository::with(
        "interrupted-branch",
        true,
        Setup {
            plain: Some("plain"),
            ..Setup::default()
        },
    );
    repository.commit("README", "hello, world\n");
    // The last commit's time is when `ap apply` runs.
    write(&repository.pending, "notes", 0o644, b"uncommitted\n");
    repository.land();
    // A `git` that runs yours, and kills `ap apply` once a branch is written.
    let bin = repository.scratch.root.join("bin");
    fs::create_dir(&bin).unwrap();
    let script = "#!/bin/sh\nPATH=$YOUR_PATH git \"$@\" || exit\n\
        if [ \"$5\" = update-ref ] && [ \"$6\" = -m ]; then kill -KILL \"$PPID\"; fi\n";
    fs::write(bin.join("git"), script).unwrap();
    fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let paths = std::iter::once(bin).chain(std::env::split_paths(&path));
    let mut command = repository.scratch.command(&["apply", &repository.run]);
    command
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("YOUR_PATH", &path);
    let output = command.output().unwrap();
    assert_eq!(output.status.signal(), Some(libc::SIGKILL));
    let share = repository.share();
    let branch = repository.branch();
    let wrote = repo::run(share, &["rev-parse", &branch]);
    let plain = repository.scratch.root.join("plain");
    assert!(!plain.join("file").exists());
    let start = repository.start.as_deref().unwrap();
    repo::run(share, &["branch", "-f", &branch, start]);
    let records = repository.records();
    let before = repository.objects_and_refs();
    let output = repository.apply();
    let error = format!("the branch {branch} already exists, so everything stays pending");
    repository.stays_pending(&output, &error, &before);
    assert_eq!(repository.records(), records);
    repo::run(share, &["branch", "-f", &branch, &wrote]);

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(repo::run(share, &["rev-parse", &branch]), wrote);
    assert_eq!(fs::read_to_string(plain.join("file")).unwrap(), "x\n");
    assert!(repository.scratch.runs().list_pending().unwrap().is_empty());
}

/// From #2747: an `ap apply` killed before it moves any one of the files
/// that hold the agent's objects into your repository leaves everything
/// pending, and the next one writes the whole branch. The kill hits the
/// process that moves the file, which may be the `git` that `ap` runs.
// spec(SHARE): An `ap apply` stopped before it wrote the branch leaves everything pending, and a later one imports the whole branch or none of it.
#[cfg(target_os = "linux")]
#[test]
fn an_apply_killed_while_it_moves_the_objects_leaves_the_next_a_whole_branch() {
    let repository = Repository::new("killed-move", true, &[]);
    repository.commit("docs/guide.md", "read me\n");
    repository.commit("docs/more.md", "read more\n");
    repository.land();
    let history = repo::history(&repository.guest, "HEAD");
    let root = &repository.scratch.root;
    let copy = |from: &Path, to: &Path| {
        for name in ["home", "share"] {
            let _ = fs::remove_dir_all(to.join(name));
            let mut cp = Command::new("cp");
            cp.arg("-a").arg(from.join(name)).arg(to);
            assert!(cp.status().unwrap().success());
        }
    };
    let saved = root.join("saved");
    fs::create_dir(&saved).unwrap();
    copy(root, &saved);
    // The files that move in are named after what they hold, so they have
    // the same names each time.
    let (_, before) = repository.objects_and_refs();
    let output = repository.apply();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let (_, mut moved) = repository.objects_and_refs();
    moved.retain(|path| !before.contains(path));
    assert!(!moved.is_empty());

    for nth in 1..=moved.len() {
        copy(&saved, root);
        let calls = "?link,linkat,?rename,?renameat,renameat2";
        let args = ["apply", &repository.run];
        repository.scratch.killed(&args, calls, nth, &moved);
        let there = moved.iter().filter(|path| path.exists()).count();
        assert_eq!(there, nth - 1);
        assert!(!repository.has_branch(), "killed at file {nth}");
        assert!(
            repository
                .scratch
                .runs()
                .has_pending(&repository.run)
                .unwrap()
        );

        let output = repository.apply();

        let said = stderr(&output);
        assert_eq!(
            output.status.code(),
            Some(0),
            "killed at file {nth}: {said}"
        );
        repo::run(repository.share(), &["fsck", "--full", "--strict"]);
        let branch = repository.branch();
        assert_eq!(repo::history(repository.share(), &branch), history);
        assert!(repository.scratch.runs().list_pending().unwrap().is_empty());
    }
    let mut kinds: Vec<_> = moved.iter().filter_map(|path| path.extension()).collect();
    kinds.retain(|kind| *kind != "rev");
    kinds.sort();
    assert_eq!(kinds, ["idx", "pack"], "{moved:?}");
}

/// An `ap apply` killed once the agent's objects are in your repository, but
/// before it synced their names, leaves that to the next one, which has
/// nothing more to move.
#[cfg(target_os = "linux")]
#[test]
fn what_a_stopped_apply_moved_is_synced_before_the_next_writes_the_branch() {
    let repository = Repository::new("moved-unsynced", true, &[]);
    repository.commit("README", "hello, world\n");
    repository.land();
    let packs = repository.share().join(".git/objects/pack");
    let args = ["apply", &repository.run];
    (repository.scratch).killed(&args, "fsync", 1, std::slice::from_ref(&packs));
    assert!(!repository.has_branch());
    let moved = repository.objects_and_refs().1;

    let text = repository.scratch.traced(&args);

    assert!(repository.has_branch());
    assert_eq!(repository.objects_and_refs().1, moved);
    let steps = steps(&text, repository.share(), &repository.pending);
    let expected = [
        "sync the pending tree",
        "sync .git/objects/pack",
        "sync .git/objects",
        "rename pending branch",
    ];
    assert_eq!(steps[..4], expected, "{text}");
}

/// A file or a directory the agent committed, then deleted without
/// committing that, is a change it didn't commit, though you never had it,
/// and so is a directory it made again without what it committed there.
#[test]
fn a_committed_file_deleted_since_is_uncommitted() {
    let cases = [
        ("deleted-file", &["DELETE \"a\""][..]),
        (
            "deleted-directory",
            &["DELETE \"docs/guide.md\"", "DELETE \"docs\""],
        ),
        // The agent makes the directory again, empty, with and without
        // hiding yours.
        ("remade-directory", &["DELETE \"docs\"", "DIR \"docs\" 755"]),
        (
            "remade-opaque",
            &["DELETE \"docs\"", "DIR \"docs\" 755 opaque"],
        ),
    ];
    for (name, lines) in cases {
        let repository = Repository::new(name, true, &[]);
        repository.commit("a", "a\n");
        repository.commit("docs/guide.md", "read me\n");
        repository.land();
        for line in lines {
            record(&repository.pending, line);
        }
        let gone = match name {
            "deleted-file" => "a",
            _ => "docs",
        };
        let tree = repository.tree_after(&[&["rm", "-q", "-r", "--cached", gone]]);

        let (output, during) = repository.apply_timed();

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        repository.assert_last_commit(&tree, during);
    }
}

/// When a branch that was written can't be taken back, `ap apply` says
/// which one stays, and once the other can be written, the next one takes
/// it.
// spec(SHARE): A later `ap apply` of the run takes the branch, as it stands, as the import while it names the commit that the last `ap apply` to write it gave it.
#[test]
fn a_branch_that_can_t_be_taken_back_is_named() {
    let scratch = Scratch::new("rollback-refused");
    let other = scratch.root.join("other");
    let runs = scratch.runs();
    let run = runs.create("notes", 1).unwrap().name;
    runs.create_pending(&run).unwrap();
    for (root, guest) in [(&scratch.share, "guest"), (&other, "other-guest")] {
        fs::create_dir_all(root).unwrap();
        repo::run(root, &["init", "-q"]);
        repo::commit(root, "README", "hello\n", "start");
        let pending = runs.create_pending_share(&run, root).unwrap();
        fs::create_dir(pending.join("tree")).unwrap();
        fs::write(pending.join("records"), "").unwrap();
        repo::capture(root, &pending);
        let guest = scratch.root.join(guest);
        repo::guest(root, &guest);
        repo::commit(&guest, "a", "a\n", "one");
        write(&pending, "a", 0o644, b"a\n");
        repo::land(&guest, root, &pending);
    }
    repo::run(&other, &["branch", "ap"]);
    // Your hook refuses to delete a branch.
    let hook = scratch.share.join(".git/hooks/reference-transaction");
    let zero = "0".repeat(40);
    let script = format!(
        "#!/bin/sh\nwhile read old new ref; do [ \"$new\" = {zero} ] && exit 1; done\nexit 0\n"
    );
    fs::write(&hook, script).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let output = scratch.ap_with_git(&["apply", &run]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let error = stderr(&output);
    let stays = format!(
        "the branch ap/notes/{run} stays in {}, because git update-ref couldn't remove it: ",
        scratch.share.display()
    );
    assert!(error.contains(&stays), "{error}");
    assert!(
        error.ends_with(", so everything stays pending\n"),
        "{error}"
    );
    assert!(scratch.runs().has_pending(&run).unwrap());
    let branch = format!("ap/notes/{run}");
    let stays = repo::run(&scratch.share, &["rev-parse", &branch]);
    repo::run(&other, &["branch", "-D", "ap"]);

    let output = scratch.ap_with_git(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(repo::run(&scratch.share, &["rev-parse", &branch]), stays);
    repo::run(&other, &["rev-parse", "--verify", &branch]);
    assert!(scratch.runs().list_pending().unwrap().is_empty());
}

/// From #3420: `lib` and `gone` are submodules. The agent changed, added,
/// and deleted a file in `lib`, and left it all uncommitted with a change to
/// `main.c`. It deleted `gone`, which lands. It deleted `made` too, and made
/// the directory again with a file in it, so that submodule stays.
// spec(SHARE): Where the agent's `HEAD` holds a submodule, and a directory is in its place in the share, `ap diff` and `ap apply` skip each file the agent changed in that directory, and say why, because a branch holds only a submodule's commit.
#[test]
fn files_the_agent_changed_in_a_submodule_are_skipped() {
    let before = |share: &Path| {
        let start = repo::run(share, &["rev-parse", "HEAD"]);
        for path in ["lib", "gone", "made"] {
            let gitlink = format!("160000,{start},{path}");
            repo::run(share, &["update-index", "--add", "--cacheinfo", &gitlink]);
            fs::create_dir(share.join(path)).unwrap();
            fs::write(share.join(path).join("a.c"), "yours\n").unwrap();
        }
        fs::write(share.join("lib/b.c"), "yours\n").unwrap();
        repo::commit(share, "main.c", "yours\n", "submodules");
    };
    let setup = Setup {
        before: Some(&before),
        ..Setup::default()
    };
    let repository = Repository::with("submodule-files", true, setup);
    let (share, pending) = (repository.share(), &repository.pending);
    repository.land();
    change(share, pending, "main.c", 0o644, b"the agent's\n");
    change(share, pending, "lib/a.c", 0o644, b"the agent's\n");
    write(pending, "lib/deep/new.c", 0o644, b"the agent's\n");
    delete(share, pending, "lib/b.c");
    for path in ["gone", "made"] {
        delete(share, pending, &format!("{path}/a.c"));
        delete(share, pending, path);
    }
    record(pending, "DIR \"made\" 755 opaque");
    write(pending, "made/new.c", 0o644, b"the agent's\n");
    fs::write(repository.guest.join("main.c"), "the agent's\n").unwrap();
    let tree = repository.tree_after(&[&["add", "main.c"], &["rm", "-q", "--cached", "gone"]]);

    let (output, during) = repository.apply_timed();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped lib/a.c: it is in a submodule\n",
            "skipped lib/b.c: it is in a submodule\n",
            "skipped lib/deep/new.c: it is in a submodule\n",
            "skipped made/a.c: it is in a submodule\n",
            "skipped made/new.c: it is in a submodule\n",
        )
    );
    repository.assert_last_commit(&tree, during);
}

/// From #3420: the agent committed in the submodule `lib` what you had left
/// uncommitted there, so no file in it differs from yours, and then
/// committed its new commit, which your repository doesn't have. With no
/// commit in `lib`, nothing is said of it.
// spec(SHARE): Where the agent wrote an object, such as a commit, in a submodule's git directory beneath `.git/modules`, `ap diff` and `ap apply` skip that directory, and say why.
#[test]
fn commits_the_agent_made_in_a_submodule_are_skipped() {
    for committed in [false, true] {
        let before = |share: &Path| {
            let source = share.with_file_name("source");
            fs::create_dir(&source).unwrap();
            repo::run(&source, &["init", "-q"]);
            repo::commit(&source, "a.c", "one\n", "one");
            let source = source.to_str().unwrap();
            let allow = "protocol.file.allow=always";
            let add = ["-c", allow, "submodule", "add", "-q", source, "lib"];
            repo::run(share, &add);
            repo::run(share, &["commit", "-q", "-m", "lib"]);
            fs::write(share.join("lib/a.c"), "two\n").unwrap();
        };
        let setup = Setup {
            before: Some(&before),
            ..Setup::default()
        };
        let repository = Repository::with(&format!("submodule-commit-{committed}"), true, setup);
        let guest = &repository.guest;
        let allow = "protocol.file.allow=always";
        let update = ["-c", allow, "submodule", "--quiet", "update", "--init"];
        repo::run(guest, &update);
        if committed {
            repo::commit(&guest.join("lib"), "a.c", "two\n", "two");
            repo::run(guest, &["commit", "-q", "-a", "-m", "lib"]);
        }
        repository.land();

        let output = repository.apply();

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let skipped = "skipped .git/modules/lib: a submodule's commits are never applied\n";
        assert_eq!(stdout(&output), if committed { skipped } else { "" });
        assert_eq!(repository.has_branch(), committed);
        if committed {
            assert_eq!(
                repo::history(repository.share(), &repository.branch()),
                repo::history(guest, "HEAD")
            );
        }
    }
}

/// The agent commits a submodule's commit at `deps/vendor`, and `docs`
/// with a file your `.gitignore` names.
fn with_submodule_and_ignored(name: &str) -> Repository {
    let repository = Repository::new(name, true, &[]);
    fs::write(repository.share().join(".gitignore"), "*.log\n").unwrap();
    let guest = &repository.guest;
    let start = repository.start.as_deref().unwrap();
    let gitlink = format!("160000,{start},deps/vendor");
    repo::run(guest, &["update-index", "--add", "--cacheinfo", &gitlink]);
    fs::create_dir_all(guest.join("deps/vendor")).unwrap();
    repository.commit("docs/guide.md", "read me\n");
    fs::write(guest.join("docs/debug.log"), "noise\n").unwrap();
    repo::run(guest, &["add", "-f", "docs/debug.log"]);
    repo::run(guest, &["commit", "-q", "-m", "log"]);
    write(&repository.pending, "docs/debug.log", 0o644, b"noise\n");
    dir(&repository.pending, "deps", 0o755);
    dir(&repository.pending, "deps/vendor", 0o755);
    repository.land();
    repository
}

/// A submodule's directory gone from a directory the agent made again is
/// a change it didn't commit.
#[test]
fn a_submodule_gone_from_a_directory_made_again_is_uncommitted() {
    let repository = with_submodule_and_ignored("submodule-gone");
    record(&repository.pending, "DELETE \"deps\"");
    record(&repository.pending, "DIR \"deps\" 755");
    let tree = repository.tree_after(&[&["rm", "-q", "--cached", "deps/vendor"]]);

    let (output, during) = repository.apply_timed();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    repository.assert_last_commit(&tree, during);
}

/// A submodule's directory, and a git-ignored file the agent deleted in a
/// directory whose mode it changed, are as its `HEAD` holds them.
// spec(SHARE): When nothing is uncommitted, there is no such commit.
#[test]
fn a_submodule_s_directory_and_an_ignored_file_land_as_committed() {
    let repository = with_submodule_and_ignored("submodule-kept");
    record(&repository.pending, "DELETE \"docs/debug.log\"");
    record(&repository.pending, "DIR \"docs\" 700");

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        repo::history(repository.share(), &repository.branch()),
        repo::history(&repository.guest, "HEAD")
    );
}

/// A file that you committed, and that the agent deleted or put a directory in
/// place of, where a hard link gives the `.git` file beside it that name too.
/// The agent's `HEAD` still holds it, so there is nothing to import. From
/// #4324: a commit of the agent's that holds the name would be refused.
// spec(SHARE): A second name in the same directory for your `.git` counts as `.git`, such as `GIT~1`, the short name that vfat gives it.
// spec(SHARE): When nothing is uncommitted, there is no such commit.
#[test]
fn a_second_name_of_your_git_stays_as_committed() {
    for name in ["second-git-deleted", "second-git-directory"] {
        let before = |share: &Path| {
            repo::commit(share, "sub/alias", "yours\n", "alias");
        };
        let setup = Setup {
            before: Some(&before),
            ..Setup::default()
        };
        let repository = Repository::with(name, true, setup);
        let sub = repository.share().join("sub");
        fs::write(sub.join(".git"), "gitdir: ../elsewhere\n").unwrap();
        fs::remove_file(sub.join("alias")).unwrap();
        fs::hard_link(sub.join(".git"), sub.join("alias")).unwrap();
        record(&repository.pending, "DELETE \"sub/alias\"");
        if name == "second-git-directory" {
            record(&repository.pending, "DIR \"sub/alias\" 755 opaque");
        }

        let output = repository.apply();

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let skipped = "skipped sub/alias: it is under .git\n";
        assert_eq!(stdout(&output), skipped, "{name}");
        let branch = format!("refs/heads/{}", repository.branch());
        let landed = repo::run(repository.share(), &["for-each-ref", &branch]);
        assert_eq!(landed, "", "{name}");
    }
}

/// From #4265: a tree holds a name that vfat can open as `.git`, in the agent's
/// `HEAD`, in a commit before it, or only in the last commit, because the
/// agent wrote in a directory of yours that has the name. The history that it
/// started from can hold one too, in `old`, and that stops nothing.
// spec(SHARE): When the share's root is on vfat, `ap apply` refuses the branch import if a directory in any commit it would import holds a name that could open as `.git` as a new one, even one that you have too, says why, and everything stays pending.
// spec(SHARE): That doesn't count a directory that your repository already has as a git object.
#[cfg(target_os = "linux")]
#[test]
fn a_branch_with_a_name_that_vfat_could_open_as_git_s_stays_pending() {
    // 0xDD is a dotted capital `I` in `iso8859-9`, and an `i` in lowercase.
    let name = b".g\xddt";
    let config = b".g\xddt/config";
    let old = |share: &Path| {
        let id = |rev| repo::run(share, &["rev-parse", rev]);
        let (start, readme) = (id("HEAD"), id("HEAD:README"));
        repo::commit_named(share, name);
        let named = id("HEAD^{tree}");
        repo::run(share, &["update-ref", "HEAD", &start]);
        let root = format!("100644 blob {readme}\tREADME\n040000 tree {named}\told\n");
        let root = repo::run_with(share, &["mktree"], root.as_bytes());
        repo::commit_tree(share, &root, "old");
    };
    for (case, vfat) in ["head", "before", "yours", "old"]
        .into_iter()
        .flat_map(|case| [(case, true), (case, false)])
    {
        let setup = Setup {
            before: (case == "old").then_some(&old),
            ..Setup::default()
        };
        let repository = Repository::with(&format!("vfat-branch-{case}-{vfat}"), true, setup);
        let (share, guest) = (repository.share(), &repository.guest);
        let tree = || repo::run(guest, &["rev-parse", "HEAD^{tree}"]);
        let mut named = None;
        match case {
            "old" => _ = repository.commit("README", "hello, world\n"),
            "yours" => fs::create_dir(share.join(OsStr::from_bytes(name))).unwrap(),
            _ => {
                let start = tree();
                repo::commit(guest, "config", "[core]\n", "config");
                repo::commit_named(guest, name);
                named = Some(tree());
                if case == "before" {
                    repo::commit_tree(guest, &start, "without it");
                }
            }
        }
        if matches!(case, "head" | "yours") {
            write(&repository.pending, config, 0o644, b"[core]\n");
        }
        repository.land();
        let before = repository.objects_and_refs();

        serve_as_vfat(vfat);
        let pending = ap::pending::Share {
            root: share,
            dir: &repository.pending,
        };
        let imported = (pending.import("notes", &repository.run))
            .and_then(|import| ap::pending::land(vec![import]).map_err(|(_, error)| error));
        serve_as_vfat(false);

        match imported {
            Err(error) => {
                let error = error.to_string();
                assert!(vfat && case != "old", "{case}: {error}");
                let why = (error.strip_prefix("the branch's tree "))
                    .and_then(|why| why.split_once(' '))
                    .filter(|(tree, _)| named.as_ref().is_none_or(|named| tree == named));
                let holds = r#"holds ".g\335t", which vfat can open as `.git`"#;
                let holds = format!("{holds}, so everything stays pending");
                let why = why.map(|(_, why)| why);
                assert_eq!(why, Some(&*holds), "{case}: {error}");
                assert_eq!(repository.objects_and_refs(), before, "{case}");
                let pending = repository.scratch.runs().has_pending(&repository.run);
                assert!(pending.unwrap(), "{case}");
            }
            Ok(applied) => {
                assert!(!vfat || case == "old", "{case}: the branch landed");
                assert_eq!(applied[0].text, b"", "{case}");
                assert!(repository.has_branch(), "{case}");
            }
        }
    }
}

/// The agent's `HEAD` holds names too long for your filesystem, at the root
/// and in a directory the agent deleted, and each has a `.git` of yours
/// beside it.
#[test]
fn a_name_too_long_for_your_filesystem_beside_your_git_lands() {
    let repository = Repository::new("long-name", true, &[]);
    let guest = &repository.guest;
    let long = "x".repeat(300);
    let gone = [format!("dir/{long}"), format!("dir/{long}y/file")];
    for path in gone.iter().chain([&long]) {
        let start = repo::run(guest, &["rev-parse", "HEAD:README"]);
        let entry = format!("100644,{start},{path}");
        repo::run(guest, &["update-index", "--add", "--cacheinfo", &entry]);
    }
    repo::run(guest, &["commit", "-q", "-m", "long names"]);
    repository.land();
    fs::create_dir(repository.share().join("dir")).unwrap();
    fs::write(repository.share().join("dir/.git"), "yours\n").unwrap();
    record(&repository.pending, "DELETE \"dir\"");
    let tree = repository.tree_after(&[&["update-index", "--force-remove", &gone[0], &gone[1]]]);

    let (output, during) = repository.apply_timed();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    repository.assert_last_commit(&tree, during);
}

/// The agent changed only the mode of a directory that you can't search
/// now, so what is in it lands as the agent's `HEAD` holds it.
#[test]
fn a_directory_you_can_t_search_lands_as_committed() {
    let before = |share: &Path| {
        repo::commit(share, "locked/a", "a\n", "locked");
    };
    let setup = Setup {
        before: Some(&before),
        ..Setup::default()
    };
    let repository = Repository::with("unsearchable", true, setup);
    repository.commit("new", "the agent's\n");
    repository.land();
    record(&repository.pending, "DIR \"locked\" 700");
    let locked = repository.share().join("locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let output = repository.apply();

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        repo::history(repository.share(), &repository.branch()),
        repo::history(&repository.guest, "HEAD")
    );
}

/// The agent removed `cache` while it was empty, and you put a `.gitignore`
/// there since that you can't read. It may name the file of your `HEAD` that
/// the import would delete, so no branch lands.
// spec(SHARE): If you can't read a `.gitignore` file that is in no ignored directory, `ap diff` and `ap apply` fail and name it, and that share's changes stay pending, when the agent changed anything in its directory, at any depth and outside the share's own `.git`, or removed or replaced that directory or one above it.
#[test]
fn a_gitignore_you_can_t_read_beneath_a_removed_directory_stops_the_import() {
    let before = |share: &Path| {
        repo::commit(share, "cache/ignored.txt", "ignored\n", "ignored");
        fs::remove_file(share.join("cache/ignored.txt")).unwrap();
    };
    let setup = Setup {
        before: Some(&before),
        ..Setup::default()
    };
    let repository = Repository::with("unreadable-gitignore-import", true, setup);
    let share = repository.share();
    delete(share, &repository.pending, "cache");
    let file = share.join("cache/.gitignore");
    fs::write(&file, "*\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let refs = repo::run(share, &["for-each-ref"]);
    let records = repository.records();

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        format!(
            "ap: run {}: {}: can't read cache/.gitignore, which may name files the agent changed: Permission denied (os error 13)\n",
            repository.run,
            share.display()
        )
    );
    assert_eq!(repo::run(share, &["for-each-ref"]), refs);
    assert_eq!(repository.records(), records);
}

/// A directory the agent deleted, which held only git-ignored files in its
/// `HEAD`, leaves out what was in it, as each file is left out.
// spec(SHARE): When nothing is uncommitted, there is no such commit.
#[test]
fn a_deleted_directory_of_ignored_files_lands_as_committed() {
    let repository = Repository::new("ignored-directory", true, &[]);
    fs::write(repository.share().join(".gitignore"), "*.log\n").unwrap();
    let guest = &repository.guest;
    fs::create_dir(guest.join("logs")).unwrap();
    fs::write(guest.join("logs/debug.log"), "noise\n").unwrap();
    repo::run(guest, &["add", "-f", "logs/debug.log"]);
    repo::run(guest, &["commit", "-q", "-m", "log"]);
    write(&repository.pending, "logs/debug.log", 0o644, b"noise\n");
    repository.land();
    record(&repository.pending, "DELETE \"logs\"");

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        repo::history(repository.share(), &repository.branch()),
        repo::history(guest, "HEAD")
    );
}

/// From #1232: a git-ignored file the agent committed and then deleted, by
/// itself or with the directory it was in, made again or not, stays as its
/// `HEAD` holds it, so it is counted, though you don't have it. So is one
/// where the agent then made a directory, and one beneath a directory the
/// agent replaced with a file.
// spec(SHARE): `ap diff` and `ap apply` report how many files they skipped, and why.
#[test]
fn an_import_counts_an_ignored_file_the_agent_committed_and_deleted() {
    let repository = Repository::new("committed-ignored", true, &[]);
    fs::write(repository.share().join(".gitignore"), "*.log\n").unwrap();
    let guest = &repository.guest;
    let pending = &repository.pending;
    for (path, file) in [
        ("logs", "logs/debug.log"),
        ("cache", "cache/old.log"),
        ("old", "old/debug.log"),
    ] {
        fs::create_dir(guest.join(path)).unwrap();
        dir(pending, path, 0o755);
        write(pending, file, 0o644, b"noise\n");
    }
    let files = [
        "build.log",
        "made.log",
        "logs/debug.log",
        "cache/old.log",
        "old/debug.log",
    ];
    for file in files {
        fs::write(guest.join(file), "noise\n").unwrap();
        repo::run(guest, &["add", "-f", file]);
    }
    write(pending, "build.log", 0o644, b"noise\n");
    write(pending, "made.log", 0o644, b"noise\n");
    repo::run(guest, &["commit", "-q", "-m", "logs"]);
    repository.land();
    for path in files.into_iter().chain(["logs", "cache", "old"]) {
        record(pending, &format!("DELETE \"{path}\""));
    }
    fs::remove_file(pending.join("tree/build.log")).unwrap();
    fs::remove_file(pending.join("tree/made.log")).unwrap();
    fs::remove_dir_all(pending.join("tree/logs")).unwrap();
    fs::remove_file(pending.join("tree/cache/old.log")).unwrap();
    fs::remove_dir_all(pending.join("tree/old")).unwrap();
    dir(pending, "made.log", 0o755);
    record(pending, "DIR \"cache\" 755");
    write(pending, "old", 0o644, b"old\n");

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let why = "it would replace a directory that holds a git-ignored file";
    assert_eq!(
        stdout(&output),
        format!("skipped old: {why}\nskipped 5 git-ignored files\n")
    );
    assert_eq!(
        repo::history(repository.share(), &repository.branch()),
        repo::history(guest, "HEAD")
    );
}

/// A file and a symlink the agent wrote, each in place of a directory its
/// `HEAD` holds with a git-ignored file in it, are skipped, because git
/// can't hold a file and a directory at one path. Each directory is in the
/// last commit as if the agent had deleted it, so the file it deleted
/// beside the ignored one is gone. A file in place of a directory with no
/// ignored file in it lands. From #834: the file in place of `logs` is 10
/// GiB, sparse, and is skipped for this reason all the same.
// spec(SHARE): Where the agent's `HEAD` holds a directory with a git-ignored file in it, and the agent wrote a file or symlink in its place, `ap apply` skips that file and says why.
// spec(SHARE): Instead, the last commit holds the directory as if the agent had deleted it, so its git-ignored files are as that `HEAD` holds them.
// spec(SHARE): A file that the agent never changed or removed, or that `ap apply` skips, git-ignored ones included, is in the last commit as the agent's `HEAD` holds it, so a change you made to it during the run is left out.
#[test]
fn a_file_in_place_of_a_directory_with_an_ignored_file_is_skipped() {
    let files = [
        "logs/debug.log",
        "logs/README",
        "var/cache/deep/run.log",
        "plain/a",
    ];
    let ignored = |share: &Path| {
        fs::write(share.join(".gitignore"), "*.log\n").unwrap();
        for file in files {
            fs::create_dir_all(share.join(file).parent().unwrap()).unwrap();
            fs::write(share.join(file), "noise\n").unwrap();
            repo::run(share, &["add", "-f", file]);
        }
        repo::run(share, &["commit", "-q", "-m", "files"]);
    };
    let repository = Repository::with(
        "file-for-ignored",
        true,
        Setup {
            before: Some(&ignored),
            ..Setup::default()
        },
    );
    let (share, pending) = (repository.share(), &repository.pending);
    for file in files {
        delete(share, pending, file);
    }
    for dir in ["logs", "var/cache", "plain"] {
        delete(share, pending, dir);
    }
    repo::sparse(pending, "logs", 10 << 30);
    fs::create_dir(pending.join("tree/var")).unwrap();
    link(pending, "var/cache", "../README");
    write(pending, "plain", 0o644, b"plain\n");
    let guest = &repository.guest;
    fs::remove_dir_all(guest.join("plain")).unwrap();
    fs::write(guest.join("plain"), "plain\n").unwrap();
    let tree = repository.tree_after(&[
        &["rm", "-q", "--cached", "logs/README", "plain/a"],
        &["add", "plain"],
    ]);

    let (output, during) = repository.apply_timed();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let why = "it would replace a directory that holds a git-ignored file";
    assert_eq!(
        stdout(&output),
        format!("skipped logs: {why}\nskipped var/cache: {why}\nskipped 2 git-ignored files\n")
    );
    repository.assert_last_commit(&tree, during);
}

/// A submodule that a pattern for directories names isn't a git-ignored
/// file, as `ap apply` reads it, so a file the agent wrote in place of the
/// directory that holds it lands.
#[test]
fn a_file_in_place_of_a_directory_with_a_submodule_lands() {
    let repository = Repository::new("file-for-submodule", true, &[]);
    fs::write(repository.share().join(".gitignore"), "vendor/\n").unwrap();
    let guest = &repository.guest;
    let start = repository.start.as_deref().unwrap();
    let gitlink = format!("160000,{start},deps/vendor");
    repo::run(guest, &["update-index", "--add", "--cacheinfo", &gitlink]);
    repo::run(guest, &["commit", "-q", "-m", "vendor"]);
    repository.land();
    let pending = &repository.pending;
    record(pending, "DELETE \"deps\"");
    write(pending, "deps", 0o644, b"deps\n");
    fs::write(guest.join("deps"), "deps\n").unwrap();
    let tree = repository.tree_after(&[&["rm", "-q", "--cached", "deps/vendor"], &["add", "deps"]]);

    let (output, during) = repository.apply_timed();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    repository.assert_last_commit(&tree, during);
}

/// From #714: the agent's `HEAD` holds `big`, whose 41 trees each name the
/// one below twice, so that it holds 2^40 files, or `wide`, whose 4 trees
/// name the one below 32 or 60 times, so that it holds about 7 million
/// files, each path 12 bytes long. Beneath a directory the agent deleted,
/// or replaced with a file, `ap apply` reads at most 64 MiB of paths, and
/// at most a million, then refuses, within a fixed time.
// spec(SHARE): `ap apply` reads it there, and then reads it again, there and beneath each directory the agent deleted.
// spec(SHARE): | The paths in the tree of `HEAD`, each time it is read | A million paths, 64 MiB of paths in all, and 1024 bytes for each path |
// spec(SHARE): Past any of these limits, or at an entry in the tree of `HEAD` whose name is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why, and `ap apply` refuses the branch import, says why, and everything stays pending.
#[test]
fn a_head_with_too_many_paths_beneath_what_the_agent_removed_stays_pending() {
    let cases = [("big", "the 64 MiB of"), ("wide", "the million")];
    for ((name, limit), replaced) in cases.into_iter().flat_map(|c| [(c, false), (c, true)]) {
        let repository = Repository::new(&format!("too-many-{name}-{replaced}"), true, &[]);
        match name {
            "big" => repo::commit_stacked(&repository.guest, name, [true; 40]),
            _ => repo::commit_wide(&repository.guest, name, &[60, 60, 60, 32]),
        }
        repository.land();
        let pending = &repository.pending;
        record(pending, &format!("DELETE \"{name}\""));
        if replaced {
            write(pending, name, 0o644, b"a file\n");
        }
        let before = repository.objects_and_refs();

        let output = repository.apply_within(20);

        let why = format!("the agent's HEAD holds more than {limit} paths that `ap` reads");
        let error = format!("{why}, so everything stays pending");
        repository.stays_pending(&output, &error, &before);
    }
}

/// From #3423: the agent left 12 files of 32 MiB uncommitted, none like
/// another, which cost almost nothing as sparse files. `ap apply` makes
/// their commit within a fixed memory, which holds several of them, and not
/// all 384 MiB.
#[test]
fn large_uncommitted_files_land_in_less_memory_than_they_hold() {
    let repository = Repository::new("many-large-files", true, &[]);
    for at in 0..12 {
        let (path, len) = (format!("model-{at}"), (32 << 20) + at);
        repo::sparse(&repository.pending, &path, len);
        let file = fs::File::create(repository.guest.join(&path)).unwrap();
        file.set_len(len).unwrap();
    }
    let tree = repository.tree_after(&[&["add", "-A"]]);

    let path = std::env::var_os("PATH").unwrap();
    let mut command = repository.scratch.command(&["apply", &repository.run]);
    command.env("PATH", path);
    #[cfg(target_os = "linux")]
    repo::limit_memory(&mut command, 256 << 20);
    let (output, during) = timed(|| command.output().unwrap());

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    repository.assert_last_commit(&tree, during);
}

/// From #3423: the agent left `a` and `b` uncommitted, and `b` is larger
/// than `ap` may write, once `a` is in quarantine. Nothing of either is left
/// in your repository or in quarantine, and the next `ap apply` lands both.
// spec(SHARE): If the branch import fails, everything stays pending.
#[test]
fn an_uncommitted_file_that_can_t_be_written_keeps_everything_pending() {
    let repository = Repository::new("failed-quarantine", true, &[]);
    // Bytes that no compression makes smaller.
    let mut state = 1u32;
    let large: Vec<u8> = std::iter::repeat_with(|| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    })
    .take(1 << 20)
    .collect();
    for (path, data) in [("a", &b"a\n"[..]), ("b", &large)] {
        write(&repository.pending, path, 0o644, data);
        fs::write(repository.guest.join(path), data).unwrap();
    }
    let tree = repository.tree_after(&[&["add", "-A"]]);
    let before = repository.objects_and_refs();

    let path = std::env::var_os("PATH").unwrap();
    let mut command = repository.scratch.command(&["apply", &repository.run]);
    limit_file_size(command.env("PATH", path), libc::SIG_IGN);
    let output = command.output().unwrap();

    repository.stays_pending(&output, "File too large (os error 27)", &before);
    assert!(!repository.pending.join("quarantine").exists());
    let (output, during) = repository.apply_timed();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    repository.assert_last_commit(&tree, during);
}

/// From #694: the agent commits `big`, a byte more than 512 MiB of zeros,
/// which its git compresses to about half a MiB, loose or packed. Or it
/// packs its commits, and the index of that pack is a byte more than 512
/// MiB long, which costs almost nothing as a sparse file. Or it packs its
/// commits twice, and each index is a byte more than 256 MiB long. `ap
/// apply` refuses each before it reads it: it reads no more of an object
/// than the start, which says how large it is, and none of an index.
// spec(SHARE): | Each object, each pack index, `HEAD`, each loose ref, `packed-refs`, and the list of the tables in the reftable | 512 MiB each; nothing of a larger file, and only the start of a larger object |
// spec(SHARE): Past any of these limits, or at an entry in the tree of `HEAD` whose name is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why, and `ap apply` refuses the branch import, says why, and everything stays pending.
// spec(SHARE): | All the pack indexes, all the tables in the reftable, and all the ref names in those tables, with each name counted in full | 512 MiB for each of the three; none of the pack indexes when they are larger than that in all |
#[cfg(target_os = "linux")]
#[test]
fn an_object_or_pack_index_larger_than_the_limit_stays_pending() {
    const LARGER: u64 = (512 << 20) + 1;
    for case in ["loose", "packed", "index", "indexes"] {
        let repository = Repository::new(&format!("too-large-{case}"), true, &[]);
        let guest = &repository.guest;
        let packs = || {
            let dir = fs::read_dir(guest.join(".git/objects/pack"));
            let names = dir
                .into_iter()
                .flatten()
                .map(|entry| entry.unwrap().file_name());
            names.collect::<std::collections::BTreeSet<_>>()
        };
        let earlier = packs();
        let blob = match case {
            "index" | "indexes" => {
                repository.commit("a", "a\n");
                repo::run(guest, &["repack", "-q", "-d"]);
                if case == "indexes" {
                    repository.commit("b", "b\n");
                    repo::run(guest, &["repack", "-q", "-d"]);
                }
                String::new()
            }
            _ => repo::commit_zeros(guest, "big", LARGER, case == "loose"),
        };
        let written = packs().difference(&earlier).cloned().collect::<Vec<_>>();
        let pack = repository.pending.join("tree/.git/objects/pack");
        let indexes = written
            .iter()
            .filter(|name| name.to_str().unwrap().ends_with(".idx"))
            .map(|idx| pack.join(idx))
            .collect::<Vec<_>>();
        let idx = indexes.first().cloned();
        let larger = match case {
            "loose" => {
                let objects = repository.pending.join("tree/.git/objects");
                vec![objects.join(&blob[..2]).join(&blob[2..])]
            }
            "packed" => vec![indexes[0].with_extension("pack")],
            _ => indexes.clone(),
        };
        repository.land();
        if case.starts_with("index") {
            let each = (512 << 20) / indexes.len() as u64 + 1;
            for idx in &indexes {
                let idx = fs::OpenOptions::new().write(true).open(idx);
                idx.unwrap().set_len(each).unwrap();
            }
        }
        let before = repository.objects_and_refs();

        let (output, read) = repository.scratch.apply_counted(&repository.run, &larger);

        let why = match case {
            "loose" => format!("{blob} is larger than the limit"),
            "packed" => {
                let idx = idx.unwrap().display().to_string();
                format!("{idx} has an entry at 12 larger than the limit")
            }
            "index" => format!("{} is larger than the limit", idx.unwrap().display()),
            _ => format!(
                "the pack indexes in {} are larger than the limit in all",
                pack.display()
            ),
        };
        let error = format!("{why}, so everything stays pending");
        repository.stays_pending(&output, &error, &before);
        match case {
            "loose" | "packed" => {
                let len = fs::metadata(&larger[0]).unwrap().len();
                assert!(0 < read && read < len / 4, "{case}: read {read} of {len}");
            }
            _ => assert_eq!(read, 0, "{case}"),
        }
    }
}

/// From #1844: the agent's pack is a few KiB, and holds 40 trees of 2.5 MiB
/// that each name one blob 109,200 times, and then the next tree. No
/// pack holds the blob, and `ap apply` says so, within a fixed memory, which
/// holds the largest of the trees, and not every entry of them all.
// spec(SHARE): If the branch import fails, everything stays pending.
#[test]
fn nested_trees_that_name_one_missing_file_many_times_stay_pending() {
    let repository = Repository::new("nested", true, &[]);
    let missing = "1".repeat(40);
    repo::commit_nested(&repository.guest, "nested", 40, 40, &missing);
    repository.land();
    let before = repository.objects_and_refs();

    let path = std::env::var_os("PATH").unwrap();
    let mut command = repository.scratch.command(&["apply", &repository.run]);
    repo::limit_cpu(command.env("PATH", path), 600);
    #[cfg(target_os = "linux")]
    repo::limit_memory(&mut command, 128 << 20);
    let output = command.output().unwrap();

    let error =
        format!("the agent's history is missing object {missing}, so everything stays pending");
    repository.stays_pending(&output, &error, &before);
}

/// From #832: the agent's `HEAD`, once its git checked out a new branch,
/// its `refs/heads/main`, a loose ref, or its `packed-refs`, once its git
/// packed its refs, is a byte more than 512 MiB long, or 10 GiB, which
/// costs almost nothing as a sparse file. `ap apply` refuses each, and
/// reads none of it.
// spec(SHARE): | Each object, each pack index, `HEAD`, each loose ref, `packed-refs`, and the list of the tables in the reftable | 512 MiB each; nothing of a larger file, and only the start of a larger object |
// spec(SHARE): Past any of these limits, or at an entry in the tree of `HEAD` whose name is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why, and `ap apply` refuses the branch import, says why, and everything stays pending.
#[cfg(target_os = "linux")]
#[test]
fn a_ref_file_larger_than_the_limit_stays_pending() {
    let files = ["HEAD", "refs/heads/main", "packed-refs"];
    for (file, len) in files
        .into_iter()
        .flat_map(|f| [(f, (512 << 20) + 1), (f, 10 << 30)])
    {
        let name = format!("too-large-{}-{len}", file.replace('/', "-"));
        let repository = Repository::new(&name, true, &[]);
        repository.commit("a", "a\n");
        let guest = &repository.guest;
        match file {
            "HEAD" => drop(repo::run(guest, &["checkout", "-q", "-b", "work"])),
            "packed-refs" => {
                repo::run(guest, &["pack-refs", "--all"]);
                record(&repository.pending, "DELETE \".git/refs/heads/main\"");
            }
            _ => {}
        }
        repository.land();
        let path = repository.pending.join("tree/.git").join(file);
        let opened = fs::OpenOptions::new().write(true).open(&path);
        opened.unwrap().set_len(len).unwrap();
        let before = repository.objects_and_refs();

        let (output, read) = repository.scratch.apply_counted(&repository.run, &[path]);

        let error = format!("the agent's .git/{file} is larger than the limit");
        let error = format!("{error}, so everything stays pending");
        repository.stays_pending(&output, &error, &before);
        assert_eq!(read, 0, "{file} {len}");
    }
}

/// From #834: the agent wrote `big`, a byte more than 512 MiB long, and
/// `huge`, 10 GiB, which cost almost nothing as sparse files, and `notes`.
/// `ap apply` applies `notes` alone, reads none of the others, and nothing
/// stays pending.
// spec(SHARE): `ap diff` and `ap apply` skip each file the agent wrote that is larger than 512 MiB, say why, and read none of it.
#[cfg(target_os = "linux")]
#[test]
fn a_file_larger_than_the_limit_is_skipped_unread() {
    let scratch = Scratch::new("too-large-file");
    let (run, pending) = scratch.run("notes", 1);
    repo::sparse(&pending, "big", (512 << 20) + 1);
    repo::sparse(&pending, "huge", 10 << 30);
    write(&pending, "notes", 0o644, b"notes\n");

    let larger = ["big", "huge"].map(|path| pending.join("tree").join(path));
    let (output, read) = scratch.apply_counted(&run, &larger);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped big: it is larger than 512 MiB\n",
            "skipped huge: it is larger than 512 MiB\n",
        )
    );
    assert_eq!(read, 0);
    assert_eq!(scratch.names(""), ["notes"]);
    assert_eq!(scratch.read("notes"), "notes\n");
    assert!(!scratch.runs().has_pending(&run).unwrap());
}

/// From #1802: your share holds `big` and `disk`, 8 GiB each, which cost
/// almost nothing as sparse files. The agent replaced `big` with a small
/// file and `disk` with a symlink, and `ap apply` lands both, and reads none
/// of yours.
// spec(SHARE): Neither it nor `ap apply` reads such a file to compare it with the agent's.
#[cfg(target_os = "linux")]
#[test]
fn a_file_of_yours_larger_than_the_limit_is_replaced_unread() {
    let scratch = Scratch::new("yours-too-large");
    let share = &scratch.share;
    for path in ["big", "disk"] {
        let file = fs::File::create(share.join(path)).unwrap();
        file.set_len(8 << 30).unwrap();
    }
    let (run, pending) = scratch.run("notes", 1);
    change(share, &pending, "big", 0o644, b"small\n");
    record(&pending, &base(share, "disk"));
    link(&pending, "disk", "big");

    let larger = ["big", "disk"].map(|path| share.join(path));
    let (output, read) = scratch.apply_counted(&run, &larger);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(read, 0);
    assert_eq!(scratch.read("big"), "small\n");
    assert_eq!(fs::read_link(share.join("disk")).unwrap(), Path::new("big"));
    assert!(!scratch.runs().has_pending(&run).unwrap());
}

/// From #834: the agent wrote `README`, which its `HEAD` holds, a byte more
/// than 512 MiB long, and `huge`, 10 GiB, which cost almost nothing as
/// sparse files, and `notes`. The last commit holds `README` as that
/// `HEAD` does, no `huge`, and `notes`, and `ap apply` makes it, and reads
/// none of the files it skips.
// spec(SHARE): `ap diff` and `ap apply` skip each file the agent wrote that is larger than 512 MiB, say why, and read none of it.
// spec(SHARE): A file that the agent never changed or removed, or that `ap apply` skips, git-ignored ones included, is in the last commit as the agent's `HEAD` holds it, so a change you made to it during the run is left out.
#[cfg(target_os = "linux")]
#[test]
fn a_file_larger_than_the_limit_is_left_out_of_the_last_commit() {
    let repository = Repository::new("too-large-file-commit", true, &[]);
    let (share, pending) = (repository.share(), &repository.pending);
    record(pending, &base(share, "README"));
    repo::sparse(pending, "README", (512 << 20) + 1);
    repo::sparse(pending, "huge", 10 << 30);
    write(pending, "notes", 0o644, b"notes\n");
    fs::write(repository.guest.join("notes"), "notes\n").unwrap();
    let tree = repository.tree_after(&[&["add", "notes"]]);

    let larger = ["README", "huge"].map(|path| pending.join("tree").join(path));
    let (output, read) = repository.scratch.apply_counted(&repository.run, &larger);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "skipped README: it is larger than 512 MiB\n",
            "skipped huge: it is larger than 512 MiB\n",
        )
    );
    assert_eq!(read, 0);
    let branch = format!("{}^{{tree}}", repository.branch());
    assert_eq!(repo::run(share, &["rev-parse", &branch]), tree);
    assert!(repository.scratch.runs().list_pending().unwrap().is_empty());
}

/// From #714: the agent's `HEAD` holds a file 1024 bytes long beneath
/// `deep`, or one a byte longer beneath `deep1`. Beneath a directory the
/// agent deleted, `ap apply` reads the first, and refuses the second.
// spec(SHARE): `ap apply` reads it there, and then reads it again, there and beneath each directory the agent deleted.
// spec(SHARE): | The paths in the tree of `HEAD`, each time it is read | A million paths, 64 MiB of paths in all, and 1024 bytes for each path |
// spec(SHARE): Past any of these limits, or at an entry in the tree of `HEAD` whose name is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why, and `ap apply` refuses the branch import, says why, and everything stays pending.
#[test]
fn a_head_with_a_path_too_long_beneath_what_the_agent_removed_stays_pending() {
    for name in ["deep", "deep1"] {
        let repository = Repository::new(&format!("too-long-{name}"), true, &[]);
        repo::commit_stacked(&repository.guest, name, [false; 509]);
        repository.land();
        record(&repository.pending, &format!("DELETE \"{name}\""));
        let before = repository.objects_and_refs();
        // The agent's index never held it.
        let tree = repository.tree_after(&[]);

        let (output, during) = repository.apply_timed();

        if name == "deep" {
            assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
            repository.assert_last_commit(&tree, during);
            continue;
        }
        let why = "the agent's HEAD holds a path longer than the 1024 bytes that `ap` reads";
        let error = format!("{why}, so everything stays pending");
        repository.stays_pending(&output, &error, &before);
    }
}

/// From #714: the root of the agent's `HEAD`, which holds the paths it
/// changed, holds a tree entry with a name that `git fsck --strict`
/// refuses, which `ap apply` refuses before it runs `git fsck`.
// spec(SHARE): `ap apply` reads it there, and then reads it again, there and beneath each directory the agent deleted.
// spec(SHARE): Past any of these limits, or at an entry in the tree of `HEAD` whose name is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why, and `ap apply` refuses the branch import, says why, and everything stays pending.
#[test]
fn a_head_with_a_name_git_refuses_stays_pending() {
    for (case, name) in [
        ("empty", ""),
        ("dot", "."),
        ("dots", ".."),
        ("slash", "a/b"),
    ] {
        let repository = Repository::new(&format!("named-{case}"), true, &[]);
        repo::commit_named(&repository.guest, name.as_bytes());
        repository.land();
        let before = repository.objects_and_refs();

        let output = repository.apply();

        let why = "the agent's HEAD holds a tree entry with a name that git refuses";
        let error = format!("{why}, so everything stays pending");
        repository.stays_pending(&output, &error, &before);
    }
}

/// From #714, from review: the agent's `HEAD` holds `d`, a chain of 400
/// trees above 13 that each name the one below twice, so that it holds
/// 2^13 files, each path 829 bytes long, with about 20 MiB of paths in all,
/// within both limits. Your `.gitignore` has 30 patterns, none of which
/// matches. A directory the agent deleted, or replaced with a file, lands,
/// and the CPU limit only stops a hang. That each walk matches each path
/// against the gitignore once, and not once for each of its parents, is for
/// the unit test
/// `a_walk_of_the_agent_s_head_matches_each_path_against_gitignore_once`,
/// which counts them.
// spec(SHARE): `ap apply` reads it there, and then reads it again, there and beneath each directory the agent deleted.
#[test]
fn a_deep_tree_within_the_limits_lands_within_a_fixed_time() {
    let mut patterns: Vec<String> = (0..10).map(|n| format!("*.tmp{n}\n")).collect();
    patterns.extend((0..10).map(|n| format!("/build{n}/\n")));
    patterns.extend((0..10).map(|n| format!("**/cache{n}/**\n")));
    let gitignore = patterns.concat();
    for replaced in [false, true] {
        let ignored = |share: &Path| {
            fs::write(share.join(".gitignore"), &gitignore).unwrap();
            repo::run(share, &["add", ".gitignore"]);
            repo::run(share, &["commit", "-q", "-m", "ignore"]);
        };
        let repository = Repository::with(
            &format!("deep-within-{replaced}"),
            true,
            Setup {
                before: Some(&ignored),
                ..Setup::default()
            },
        );
        let guest = &repository.guest;
        let twice = std::iter::repeat_n(true, 13).chain(std::iter::repeat_n(false, 400));
        repo::commit_stacked(guest, "d", twice);
        repository.land();
        let pending = &repository.pending;
        record(pending, "DELETE \"d\"");
        let mut change: Vec<&[&str]> = Vec::new();
        if replaced {
            write(pending, "d", 0o644, b"d\n");
            fs::write(guest.join("d"), "d\n").unwrap();
            change.push(&["add", "d"]);
        }
        let tree = repository.tree_after(&change);

        let (output, during) = timed(|| repository.apply_within(600));

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stdout(&output), "");
        repository.assert_last_commit(&tree, during);
    }
}

/// From #819: the agent's `HEAD` holds `d`, a chain of 400 trees above 14
/// that each name the one below twice, so that it holds 2^14 files, each
/// path 831 bytes long. The agent deleted `d/a/.../a`, the directory 400
/// below `d` that holds them. It lands, and the CPU limit only stops a
/// hang. That a walk beneath it looks up each path in the records once, and
/// not each directory above it again, is for the unit test
/// `a_walk_of_the_agent_s_head_looks_up_each_path_once`, which counts them.
// spec(SHARE): `ap apply` reads it there, and then reads it again, there and beneath each directory the agent deleted.
#[test]
fn a_deep_directory_the_agent_deleted_lands_within_a_fixed_time() {
    let repository = Repository::new("deep-deleted", true, &[]);
    let twice = std::iter::repeat_n(true, 14).chain(std::iter::repeat_n(false, 400));
    repo::commit_stacked(&repository.guest, "d", twice);
    repository.land();
    let deep = format!("d{}", "/a".repeat(400));
    record(&repository.pending, &format!("DELETE \"{deep}\""));
    // The agent's index never held `d`.
    let tree = repository.tree_after(&[]);

    let (output, during) = timed(|| repository.apply_within(60));

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    repository.assert_last_commit(&tree, during);
}

/// From #714, from review: the agent's `HEAD` holds `d`, as in
/// `a_deep_tree_within_the_limits_lands_within_a_fixed_time` but with 2^14
/// files and about 40 MiB of paths, and the agent replaced it with a file.
/// Only the last file `ap apply` reads beneath it is git-ignored, so it
/// reads all of `d` to find it, and then all of it again for the last
/// commit. Each read has the limit to itself, so it lands. From #1232: the
/// git-ignored file stays, so it is counted.
// spec(SHARE): `ap apply` reads it there, and then reads it again, there and beneath each directory the agent deleted.
// spec(SHARE): | The paths in the tree of `HEAD`, each time it is read | A million paths, 64 MiB of paths in all, and 1024 bytes for each path |
#[test]
fn each_read_of_the_head_has_the_limit_to_itself() {
    let last = format!("d/{}{}f", "a/".repeat(400), "b/".repeat(14));
    let ignored = |share: &Path| {
        fs::write(share.join(".gitignore"), format!("/{last}\n")).unwrap();
        repo::run(share, &["add", ".gitignore"]);
        repo::run(share, &["commit", "-q", "-m", "ignore"]);
    };
    let repository = Repository::with(
        "read-twice",
        true,
        Setup {
            before: Some(&ignored),
            ..Setup::default()
        },
    );
    let guest = &repository.guest;
    let twice = std::iter::repeat_n(true, 14).chain(std::iter::repeat_n(false, 400));
    repo::commit_stacked(guest, "d", twice);
    repository.land();
    let pending = &repository.pending;
    record(pending, "DELETE \"d\"");
    write(pending, "d", 0o644, b"d\n");
    // The last commit holds `d` as if the agent had deleted it, so only its
    // git-ignored file is left.
    let readme = repo::run(guest, &["rev-parse", "HEAD:README"]);
    let kept = format!("100644,{readme},{last}");
    let tree = repository.tree_after(&[&["update-index", "--add", "--cacheinfo", &kept]]);

    let (output, during) = timed(|| repository.apply_within(600));

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let why = "it would replace a directory that holds a git-ignored file";
    assert_eq!(
        stdout(&output),
        format!("skipped d: {why}\nskipped 1 git-ignored file\n")
    );
    repository.assert_last_commit(&tree, during);
}

/// From #714, from review: your `.gitignore` names `logs/`, a directory,
/// and the agent replaced `logs` with a file. Its `HEAD` holds `logs/a`,
/// which git ignores because its directory is ignored, though the file
/// `logs` isn't, so `ap apply` skips that file and says why.
// spec(SHARE): Where the agent's `HEAD` holds a directory with a git-ignored file in it, and the agent wrote a file or symlink in its place, `ap apply` skips that file and says why.
#[test]
fn a_file_in_place_of_an_ignored_directory_is_skipped() {
    let ignored = |share: &Path| {
        fs::write(share.join(".gitignore"), "logs/\n").unwrap();
        fs::create_dir(share.join("logs")).unwrap();
        fs::write(share.join("logs/a"), "noise\n").unwrap();
        repo::run(share, &["add", "-f", ".gitignore", "logs/a"]);
        repo::run(share, &["commit", "-q", "-m", "logs"]);
    };
    let repository = Repository::with(
        "file-for-ignored-directory",
        true,
        Setup {
            before: Some(&ignored),
            ..Setup::default()
        },
    );
    let (share, pending) = (repository.share(), &repository.pending);
    delete(share, pending, "logs/a");
    delete(share, pending, "logs");
    write(pending, "logs", 0o644, b"one file\n");

    let output = repository.apply();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let why = "it would replace a directory that holds a git-ignored file";
    assert_eq!(
        stdout(&output),
        format!("skipped logs: {why}\nskipped 1 git-ignored file\n")
    );
    assert!(!repository.has_branch());
}

/// From #713: your `.gitignore` ignores `*.log` files, but no directory,
/// and the agent's `HEAD` tracks `foo.log`, `docs/old.log`, and
/// `mine.log`. The agent replaced the first two with directories of files
/// git doesn't ignore, and wrote a file in `mine.log`, which you had made
/// a directory before the run. Git can't hold a file and a directory at
/// one path, so each git-ignored file stays as that `HEAD` holds it, and
/// `ap apply` skips the files and symlinks in those directories and says
/// why. A file the agent wrote elsewhere lands.
// spec(SHARE): Where the agent's `HEAD` holds a git-ignored file, and a directory is in its place in the share, `ap apply` skips each file and symlink the agent wrote in that directory, and says why.
// spec(SHARE): A file that the agent never changed or removed, or that `ap apply` skips, git-ignored ones included, is in the last commit as the agent's `HEAD` holds it, so a change you made to it during the run is left out.
#[test]
fn a_directory_in_place_of_an_ignored_file_is_skipped() {
    let ignored = |share: &Path| {
        fs::write(share.join(".gitignore"), "*.log\n!*/\n").unwrap();
        fs::create_dir(share.join("docs")).unwrap();
        let files = [".gitignore", "foo.log", "docs/old.log", "mine.log"];
        for file in &files[1..] {
            fs::write(share.join(file), "kept\n").unwrap();
        }
        repo::run(share, &[&["add", "-f"][..], &files].concat());
        repo::run(share, &["commit", "-q", "-m", "ignored"]);
        fs::remove_file(share.join("mine.log")).unwrap();
        fs::create_dir(share.join("mine.log")).unwrap();
    };
    let repository = Repository::with(
        "directory-for-ignored",
        true,
        Setup {
            before: Some(&ignored),
            ..Setup::default()
        },
    );
    let (share, pending) = (repository.share(), &repository.pending);
    delete(share, pending, "foo.log");
    dir(pending, "foo.log", 0o755);
    // As the share server records a directory made where a file was.
    delete(share, pending, "docs/old.log");
    fs::create_dir_all(pending.join("tree/docs/old.log")).unwrap();
    record(pending, "DIR \"docs/old.log\" 755 opaque");
    write(pending, "foo.log/bar", 0o644, b"bar\n");
    dir(pending, "docs/old.log/a", 0o755);
    write(pending, "docs/old.log/a/b", 0o644, b"b\n");
    link(pending, "docs/old.log/a/c", "b");
    write(pending, "mine.log/new", 0o644, b"new\n");
    write(pending, "notes", 0o644, b"notes\n");
    let guest = &repository.guest;
    fs::write(guest.join("notes"), "notes\n").unwrap();
    let tree = repository.tree_after(&[&["add", "notes"]]);

    let (output, during) = repository.apply_timed();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let why = "it is in a directory that would replace a git-ignored file";
    assert_eq!(
        stdout(&output),
        format!(
            "skipped docs/old.log/a/b: {why}\nskipped docs/old.log/a/c: {why}\n\
             skipped foo.log/bar: {why}\nskipped mine.log/new: {why}\n\
             skipped 2 git-ignored files\n"
        )
    );
    repository.assert_last_commit(&tree, during);
    let kept = format!("{}:docs/old.log", repository.branch());
    assert_eq!(repo::run(share, &["cat-file", "-p", &kept]), "kept");
}

/// From #837: a directory the agent made isn't a git-ignored file, though
/// a pattern for files names it, so a branch import counts only the files
/// in it that are. One in place of a git-ignored file its `HEAD` holds
/// leaves that file out, and so counts it.
// spec(SHARE): `ap diff` and `ap apply` report how many files they skipped, and why.
#[test]
fn a_directory_the_agent_made_isnt_a_git_ignored_file() {
    let repository = Repository::new("directory-not-ignored", true, &[]);
    let share = repository.share();
    fs::write(share.join(".gitignore"), "*\n!*/\n!*.txt\n").unwrap();
    let pending = &repository.pending;
    repository.commit("x.log", "x\n");
    repository.land();
    record(pending, "DELETE \"x.log\"");
    fs::remove_file(pending.join("tree/x.log")).unwrap();
    dir(pending, "x.log", 0o755);
    dir(pending, "docs", 0o755);
    dir(pending, "docs/a", 0o755);
    write(pending, "docs/a/b.txt", 0o644, b"b\n");
    write(pending, "docs/a/c.log", 0o644, b"c\n");
    let guest = &repository.guest;
    fs::create_dir_all(guest.join("docs/a")).unwrap();
    fs::write(guest.join("docs/a/b.txt"), "b\n").unwrap();
    let tree = repository.tree_after(&[&["add", "docs/a/b.txt"]]);

    let (output, during) = repository.apply_timed();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "skipped 2 git-ignored files\n");
    repository.assert_last_commit(&tree, during);
}

/// From #1075: a directory the agent deleted isn't a git-ignored file,
/// though a pattern for files names it, and one it made and removed isn't
/// under `.git` because it was named that. A branch import counts what is
/// beneath it, as `ap diff` does.
// spec(SHARE): `ap diff` and `ap apply` report how many files they skipped, and why.
#[test]
fn a_directory_the_agent_deleted_isnt_a_git_ignored_file() {
    let repository = Repository::new("deleted-directory-not-ignored", true, &[]);
    let share = repository.share();
    // `!.git` keeps `*` from hiding the line a path under `.git` gets.
    fs::write(share.join(".gitignore"), "*\n!*/\n!*.txt\n!.git\n").unwrap();
    let pending = &repository.pending;
    dir(pending, "docs", 0o755);
    repository.commit("docs/a.txt", "a\n");
    repository.land();
    record(pending, "DELETE \"docs/a.txt\"");
    record(pending, "DELETE \"docs\"");
    fs::remove_dir_all(pending.join("tree/docs")).unwrap();
    dir(pending, "sub", 0o755);
    dir(pending, "sub/.git", 0o755);
    record(pending, "DELETE \"sub/.git\"");
    fs::remove_dir(pending.join("tree/sub/.git")).unwrap();
    let tree = repository.tree_after(&[&["rm", "-q", "-r", "docs"]]);

    let (output, during) = repository.apply_timed();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    repository.assert_last_commit(&tree, during);
}

/// You can neither list nor search `pgdata`, and you can only list `listed`.
/// You can search `data`, so the agent can change a file beneath it by name,
/// and your `.gitignore` there still counts, whether the changes land in your
/// files or as a branch.
// spec(SHARE): A directory in the share, outside `.git`, that you can't list or search stops neither `ap diff` nor `ap apply`.
// spec(SHARE): Neither mentions it, unless the agent removed or replaced it or a directory above it, or changed something in it that you can't look up.
// spec(SHARE): `ap apply` skips a symlink whose target names something in a directory you can't search, and says why.
// spec(SHARE): Git-ignored files are neither shown nor applied.
#[test]
fn a_directory_you_can_t_list_doesn_t_stop_the_apply() {
    let files = ["data/logs/a.log", "main.rs"];
    let applied = |share: &Path, pending: &Path, apply: &dyn Fn() -> Output| {
        for dir in ["pgdata", "listed/sub", "data/logs"] {
            fs::create_dir_all(share.join(dir)).unwrap();
        }
        fs::write(share.join("data/logs/.gitignore"), "*.log\n").unwrap();
        for file in files {
            fs::write(share.join(file), "one\n").unwrap();
            change(share, pending, file, 0o644, b"two\n");
        }
        link(pending, "current", "pgdata/base");
        let modes = |pgdata, listed, data| {
            for (dir, mode) in [("pgdata", pgdata), ("listed", listed), ("data", data)] {
                fs::set_permissions(share.join(dir), fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        modes(0o000, 0o444, 0o311);
        let output = apply();
        modes(0o755, 0o755, 0o755);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "");
        let why = "it is a symlink whose target goes through a directory you can't search";
        assert_eq!(
            stdout(&output),
            format!("skipped current: {why}\nskipped 1 git-ignored file\n")
        );
    };

    let scratch = Scratch::new("unlistable");
    let (run, pending) = scratch.run("notes", 1);
    applied(&scratch.share, &pending, &|| scratch.ap(&["apply", &run]));
    assert_eq!(files.map(|file| scratch.read(file)), ["one\n", "two\n"]);

    let repository = Repository::new("unlistable-branch", true, &[]);
    applied(repository.share(), &repository.pending, &|| {
        repository.apply()
    });
    let tree = ["ls-tree", "-r", "--name-only", &repository.branch()];
    assert_eq!(repo::run(repository.share(), &tree), "README\nmain.rs");
}

/// From #3246: the agent removed or replaced directories that you closed
/// since, one of them beneath one it removed, and wrote and deleted a file in
/// another. Those changes stay pending, and once you can reach them again,
/// each lands, or says that it changed on your side. The file that the agent
/// wrote in a directory it replaced isn't taken for yours then.
// spec(SHARE): `ap diff` and `ap apply` skip each such change, and say why.
// spec(SHARE): It stays pending, with all that the agent wrote in a directory it replaced.
// spec(SHARE): A git-ignored directory that you can't list or search counts as one git-ignored file.
// spec(SHARE): One in a directory that you can't search counts as one that isn't there.
#[test]
fn a_change_in_a_directory_you_can_t_reach_stays_pending() {
    let is = "you have a directory there that you can't list or search";
    let within = "it is in a directory that you can't list or search";
    let skipped = format!(
        "skipped conf: {is}\nskipped data/gone: {within}\nskipped data/sub/.git/config: it is under .git\nskipped data/tmp: {within}\nskipped data/x: {within}\nskipped fresh: {is}\nskipped fresh/f: {within}\nskipped fresh/link: {within}\nskipped half/sub: {is}\nskipped half/sub/g: {within}\nskipped old/pgdata: {is}\nskipped pgdata: {is}\nskipped pipe: it is a fifo, and special files are never applied\nskipped 2 git-ignored files\n"
    );
    let pending_lines = (skipped.split_inclusive('\n'))
        .filter(|line| line.ends_with("you can't list or search\n"))
        .collect::<String>();
    for mode in [0o000, 0o444, 0o311] {
        let scratch = Scratch::new(&format!("closed-{mode:o}"));
        let share = &scratch.share;
        common::open(share);
        let (run, pending) = scratch.run("notes", 1);
        common::close(share, &pending, base, mode);

        let output = scratch.ap(&["apply", &run]);

        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(stdout(&output), skipped, "{mode:o}");
        assert_eq!(scratch.read("main.rs"), "two\n");
        let output = scratch.ap(&["diff", &run]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stdout(&output), pending_lines, "{mode:o}");

        common::reopen(share);
        // You can read `data/.gitignore` by now, and it names `tmp`.
        for ignored in ["skipped 1 git-ignored file\n", ""] {
            let output = scratch.ap(&["apply", &run]);

            let changed = "it changed on your side after the agent first changed it";
            assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
            assert_eq!(
                stdout(&output),
                ["conf", "fresh/z", "pgdata/y"]
                    .map(|path| format!("skipped {path}: {changed}\n"))
                    .concat()
                    + ignored,
                "{mode:o}"
            );
            assert_eq!(scratch.names("data"), [".gitignore", "x"]);
            assert_eq!(scratch.names("fresh"), ["f", "link", "z"]);
            assert_eq!(scratch.names("half/sub"), ["g"]);
            assert_eq!(scratch.names("old"), ["pgdata"]);
            assert_eq!(scratch.read("fresh/f"), "f\n");
        }
    }
}

/// From #3246: your files stay as they are when the changes land on a
/// branch, so it holds what the agent did in directories that you can't
/// reach.
// spec(SHARE): As an exception, where the share's root holds a `.git` directory, the changes land on the branch, and `ap diff` shows them after a line that says why it can't show yours.
// spec(SHARE): One in a directory that you can't search counts as one that isn't there.
#[test]
fn a_change_in_a_directory_you_can_t_reach_lands_on_the_branch() {
    let before = |share: &Path| {
        common::open(share);
        repo::run(share, &["add", "."]);
        repo::run(share, &["commit", "-q", "-m", "open"]);
    };
    let setup = Setup {
        before: Some(&before),
        ..Setup::default()
    };
    let repository = Repository::with("closed-branch", true, setup);
    let share = repository.share();
    common::close(share, &repository.pending, base, 0o000);

    let output = repository.apply();

    common::reopen(share);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "skipped data/sub/.git/config: it is under .git\nskipped fresh/link: it is a symlink whose target goes through a directory you can't search\nskipped pipe: it is a fifo, and special files are never applied\nskipped 2 git-ignored files\n"
    );
    let branch = repository.branch();
    let names = repo::run(share, &["ls-tree", "-r", "--name-only", &branch]);
    assert_eq!(
        names,
        ".gitignore\nREADME\nconf\ndata/.gitignore\ndata/tmp\ndata/x\nfresh/f\nhalf/sub/g\nmain.rs"
    );
    let main = repo::run(share, &["show", &format!("{branch}:main.rs")]);
    assert_eq!(main, "two");
    assert_eq!(repository.scratch.read("main.rs"), "one\n");
}

/// From #3421: the agent made a symlink whose target is one name of 300
/// bytes, and a file and a symlink at paths longer than `PATH_MAX`. The first
/// lands with its ordinary change, in a plain share and a repository, and
/// each of the others gets a line. None stays pending.
// spec(SHARE): `ap diff` and `ap apply` skip each file and symlink the agent wrote at a path too long for your host, and say why.
#[test]
fn names_and_paths_too_long_for_your_host_don_t_stop_the_apply() {
    let applied = |pending: &Path, apply: &dyn Fn() -> Output| {
        write(pending, "main.rs", 0o644, b"one\n");
        let (target, skipped) = common::write_too_long(pending);
        let output = apply();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "");
        assert_eq!(stdout(&output), skipped);
        target
    };

    let scratch = Scratch::new("too-long");
    let (run, pending) = scratch.run("notes", 1);
    let target = applied(&pending, &|| scratch.ap(&["apply", &run]));
    assert_eq!(scratch.names(""), ["main.rs", "note"]);
    assert_eq!(scratch.read("main.rs"), "one\n");
    let note = fs::read_link(scratch.share.join("note")).unwrap();
    assert_eq!(note, Path::new(&target));
    assert!(!scratch.runs().has_pending(&run).unwrap());

    let repository = Repository::new("too-long-branch", true, &[]);
    let target = applied(&repository.pending, &|| repository.apply());
    let branch = repository.branch();
    let names = repo::run(
        repository.share(),
        &["ls-tree", "-r", "--name-only", &branch],
    );
    assert_eq!(names, "README\nmain.rs\nnote");
    let note = repo::run(repository.share(), &["show", &format!("{branch}:note")]);
    assert_eq!(note, target);
    assert!(
        !repository
            .scratch
            .runs()
            .has_pending(&repository.run)
            .unwrap()
    );
}

/// From #3421: the target of the agent's symlink leads through a symlink of
/// yours, at a path longer than `PATH_MAX`. Your `.gitignore` names the
/// directory that holds yours.
// spec(SHARE): A symlink is applied only if its target stays inside the share.
#[test]
fn a_symlink_through_one_of_yours_past_the_longest_path_is_skipped() {
    let scratch = Scratch::new("through-too-long");
    let share = &scratch.share;
    let depth = libc::PATH_MAX as usize / 400 + 1;
    let [above, below] = ["a", "b"].map(|name| vec![name.repeat(200); depth].join("/"));
    fs::create_dir_all(share.join(&above)).unwrap();
    fs::create_dir_all(share.join(&below)).unwrap();
    symlink("/etc", share.join(&below).join("out")).unwrap();
    let first = below.split('/').next().unwrap();
    fs::rename(share.join(first), share.join(&above).join(first)).unwrap();
    fs::write(share.join(".gitignore"), "bbb*\n").unwrap();
    let (run, pending) = scratch.run("notes", 1);
    fs::create_dir_all(pending.join("tree").join(&above)).unwrap();
    let path = format!("{above}/link");
    link(&pending, &path, &format!("{below}/out/passwd"));

    let output = scratch.ap(&["apply", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let why = "it is a symlink whose target goes through a symlink";
    assert_eq!(stdout(&output), format!("skipped {path}: {why}\n"));
    assert!(!scratch.exists(&path));
}

/// From #3888: a directory of yours is at a path longer than `PATH_MAX`, with
/// a `.gitignore` in it that names a file the agent deleted there. The agent's
/// ordinary change lands, in a plain share and a repository, and your file
/// stays.
// spec(SHARE): Git-ignored files are neither shown nor applied.
// spec(SHARE): Your `.gitignore` files in the share decide which files are git-ignored, and ones the agent wrote don't.
#[test]
fn a_directory_of_yours_past_the_longest_path_doesn_t_stop_the_apply() {
    let applied = |share: &Path, pending: &Path, apply: &dyn Fn() -> Output| {
        let (log, base) = common::ignore_deep(share, base);
        write(pending, "main.rs", 0o644, b"one\n");
        record(pending, &base);
        record(pending, &format!("DELETE \"{log}\""));
        let output = apply();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "");
        assert_eq!(stdout(&output), "skipped 1 git-ignored file\n");
        // Its lower half moves up, to where one call can open the file.
        let half = libc::PATH_MAX as usize / 400;
        let (above, below) = log.split_at(half * 201);
        fs::rename(share.join(above).join(&below[..200]), share.join("lower")).unwrap();
        let log = share.join("lower").join(&below[201..]);
        assert_eq!(fs::read_to_string(log).unwrap(), "mine\n");
    };

    let scratch = Scratch::new("yours-too-long");
    let (run, pending) = scratch.run("notes", 1);
    applied(&scratch.share, &pending, &|| scratch.ap(&["apply", &run]));
    assert_eq!(scratch.read("main.rs"), "one\n");

    let repository = Repository::new("yours-too-long-branch", true, &[]);
    applied(repository.share(), &repository.pending, &|| {
        repository.apply()
    });
    let tree = ["ls-tree", "-r", "--name-only", &repository.branch()];
    assert_eq!(repo::run(repository.share(), &tree), "README\nmain.rs");
}

/// The agent changed `mine` in the directory `deep`, and wrote the file `new`
/// beneath it. You changed `mine` too, so it stays pending. `ap apply` prints
/// `skipped` after it, and leaves nothing else in the pending changes, with a
/// limit of 256 open files that `ap` can't raise.
fn only_mine_stays_pending(
    scratch: &Scratch,
    (run, pending): &(String, PathBuf),
    deep: &str,
    new: &str,
    skipped: &str,
) {
    let mine = format!("{deep}/mine");
    let yours = scratch.share.join(&mine);
    fs::create_dir_all(yours.parent().unwrap()).unwrap();
    change(&scratch.share, pending, &mine, 0o644, b"the agent's\n");
    let beside = pending.join("tree").join(deep);
    common::write_deep(&beside, new, b"new\n");
    let made = new.split('/').next().unwrap();
    record(pending, &format!("DIR \"{deep}/{made}\" 755"));
    record(pending, &format!("FILE \"{deep}/{new}\" 644"));
    fs::write(&yours, "yours\n").unwrap();
    let mut apply = scratch.command(&["apply", run]);
    repo::limit_files(&mut apply, 256);

    let output = apply.output().unwrap();

    assert_eq!(
        stderr(&output),
        format!("ap: 1 file stays pending in run {run}, which `ap diff {run}` shows\n")
    );
    assert_eq!(output.status.code(), Some(1));
    let why = "it changed on your side after the agent first changed it";
    assert_eq!(stdout(&output), format!("skipped {mine}: {why}\n{skipped}"));
    assert_eq!(scratch.read(&mine), "yours\n");
    let left = fs::read_dir(beside).unwrap();
    let left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(left, ["mine"]);
}

/// From #3570: `mine` is 300 directories deep, and the directory beside it
/// lands.
// spec(SHARE): After `ap apply`, the only changes still pending are ones it couldn't apply, because they changed on your side too, you can't reach them, or a write failed, and `ap discard` removes them.
#[test]
fn a_file_stays_pending_deeper_than_the_limit_on_open_files() {
    let scratch = Scratch::new("deep");
    let run = scratch.run("notes", 1);
    let deep = vec!["d"; 300].join("/");
    only_mine_stays_pending(&scratch, &run, &deep, "made/new", "");
    assert_eq!(scratch.read(&format!("{deep}/made/new")), "new\n");
}

/// From #4112: `mine` is in the longest directory where a file can stay
/// pending, which leaves room for one name of 255 bytes. A directory with
/// such a name is beside it, with 300 more beneath it. The file in the last
/// one is at a path too long for your host.
// spec(SHARE): After `ap apply`, the only changes still pending are ones it couldn't apply, because they changed on your side too, you can't reach them, or a write failed, and `ap discard` removes them.
#[test]
fn a_file_stays_pending_beside_deep_directories_where_one_more_name_fits() {
    let scratch = Scratch::new("long");
    let run = scratch.run("notes", 1);
    // A path has room for the tree's, with its `/`, then `deep`, `/`, the
    // name, and a NUL. `ap` counts another `/` after the tree's.
    let tree = run.1.join("tree").as_os_str().len() + 1;
    let len = libc::PATH_MAX as usize - tree - 1 - 1 - 255 - 1;
    let deep: String = (1..=len)
        .map(|at| match at % 200 == 0 && at < len {
            true => '/',
            false => 'd',
        })
        .collect();
    let new = format!("{}/{}/new", "n".repeat(255), vec!["d"; 300].join("/"));
    let skipped = format!("skipped {deep}/{new}: its path is too long\n");
    only_mine_stays_pending(&scratch, &run, &deep, &new, &skipped);
}
