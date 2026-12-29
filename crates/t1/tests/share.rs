//! `ap run` with `ro`, `rw`, and copy-on-write shares: a static `ap` builds
//! an agent whose harness is the fake one, boots it with its shares mounted,
//! and looks at them from inside the guest with `ap exec`.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::time::Duration;

use t1::os;
use t1::report::{array, string};
use t1::scratch::Scratch;
use t1::started::Started;

/// How long one run may take before `timeout` stops `ap run`, and the VM it
/// holds with it.
const TIMEOUT: Duration = Duration::from_secs(120);
const PROMPT: &str = "Look at the shares.";
/// The fake harness exits with this, so that a run's status is the harness's.
const STATUS: i32 = 3;

/// A scratch home for the test `test`.
fn scratch(test: &str) -> Scratch {
    let name = format!("share-{test}");
    Scratch::new(env!("CARGO_TARGET_TMPDIR"), &name, os::put, TIMEOUT)
}

/// An agent of the fake harness, with `more` too.
fn agentfile(more: &str) -> String {
    format!("AGENT claude:0.0.0\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_STATUS {STATUS}\n{more}")
}

/// How these checks run the agents a [`Scratch`] builds.
trait Runs {
    /// Runs the agent headless, and returns the fake harness's report.
    fn run(&self, name: &str) -> String;

    /// Starts a headless run of the agent `name` that lasts, and returns it,
    /// the fake harness's report, and the run's name.
    fn start(&self, name: &str) -> (Started, String, String);

    /// Starts `command`, a headless run that lasts, and returns what
    /// [`Runs::start`] does.
    fn start_command(&self, command: &mut Command) -> (Started, String, String);

    /// Runs `sh -c script` in the run `name`.
    fn sh(&self, name: &str, script: &str) -> Output;
}

impl Runs for Scratch {
    fn run(&self, name: &str) -> String {
        let output = self.ap(&["run", name, "-p", PROMPT]);
        assert_eq!(output.status.code(), Some(STATUS), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.starts_with("{\"arguments\":"), "{stdout}");
        stdout
    }

    fn start(&self, name: &str) -> (Started, String, String) {
        self.start_command(&mut self.command(&["run", name, "-p", PROMPT]))
    }

    fn start_command(&self, command: &mut Command) -> (Started, String, String) {
        let mut run = Started(command.stdout(Stdio::piped()).spawn().unwrap());
        let mut report = String::new();
        BufReader::new(run.0.stdout.take().unwrap())
            .read_line(&mut report)
            .unwrap();
        let ps = String::from_utf8(self.ap(&["ps"]).stdout).unwrap();
        let line = ps.lines().nth(1).unwrap_or_default();
        let name = line.split_whitespace().next().unwrap_or_default();
        (run, report, name.to_owned())
    }

    fn sh(&self, name: &str, script: &str) -> Output {
        self.ap(&["exec", name, "sh", "-c", script])
    }
}

fn printed(output: &Output, stdout: &str) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        stdout,
        "{output:?}"
    );
}

fn failed(output: &Output, says: &str) {
    assert_ne!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(says), "{output:?}");
}

/// A `sh` in the guest that has a file open, and waits to read it.
struct Reader {
    sh: Child,
    shown: BufReader<ChildStdout>,
}

impl Reader {
    /// Opens `path` in the run `name`, as descriptor 3 of a `sh` that runs
    /// `script` once [`Reader::finish`] lets it.
    fn open(scratch: &Scratch, name: &str, path: &str, script: &str) -> Self {
        let script = format!("exec 3< {path} && echo open && read -r _ && {script}");
        let mut sh = scratch
            .command(&["exec", name, "sh", "-c", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut shown = BufReader::new(sh.stdout.take().unwrap());
        let mut line = String::new();
        shown.read_line(&mut line).unwrap();
        assert_eq!(line, "open\n");
        Self { sh, shown }
    }

    /// Runs the script, and returns what it printed.
    fn finish(mut self) -> String {
        self.sh.stdin.take().unwrap().write_all(b"\n").unwrap();
        let mut read = String::new();
        self.shown.read_to_string(&mut read).unwrap();
        let ended = self.sh.wait_with_output().unwrap();
        assert_eq!(ended.status.code(), Some(0), "{ended:?}");
        read
    }
}

/// Stops the run `name`, which `run` holds.
fn stop(scratch: &Scratch, run: Started, name: &str) {
    let stopped = scratch.ap(&["stop", name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    drop(run);
}

// spec(SHARE): `SHARE` gives the agent a live view of a host file or directory while it runs.
// spec(Paths): When `ADD` or `SHARE` has no destination, the guest path follows one **mirror rule**.
// spec(SHARE): In `rw` shares, the files your host acts on are read-only to the agent.
// spec(SHARE): | `rw` | Allowed | Changed immediately |
// spec(SHARE): | `ro` | Fail with a read-only error | Unchanged |
// spec(SHARE): | copy-on-write (default) | Allowed; kept on your host as the run's pending changes | Unchanged until `ap apply` |
// spec(SHARE): Anything else the agent changes in an `rw` share, it changes for real, including files your tools run later, such as build scripts and hooks kept in the working tree.
// spec(Paths): When `ADD` or `SHARE` has no destination, the guest path follows one **mirror rule**.
#[test]
fn a_run_mounts_its_ro_and_rw_shares_at_their_places() {
    let scratch = scratch("modes");
    let dir = scratch.root.join("modes");
    fs::create_dir_all(dir.join("notes")).unwrap();
    fs::create_dir_all(dir.join("work/.git")).unwrap();
    fs::write(dir.join("notes/read.txt"), "from ro\n").unwrap();
    fs::write(dir.join("work/read.txt"), "from rw\n").unwrap();
    fs::write(dir.join("work/Agentfile"), "keep\n").unwrap();
    fs::write(dir.join("work/.git/config"), "keep\n").unwrap();
    fs::write(dir.join("work/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(dir.join("work/build.sh"), "echo build\n").unwrap();
    fs::create_dir_all(dir.join("site")).unwrap();
    fs::write(dir.join("site/Agentfile"), "keep\n").unwrap();
    scratch.build(
        "modes",
        &agentfile("ENV FAKE_HARNESS_SLEEP 300\nSHARE ./notes /srv/notes ro\nSHARE ./work rw\nSHARE ./site rw\nSHARE ./site /srv/edit\n"),
    );
    let (run, report, name) = scratch.start("modes");
    let name = name.as_str();
    // With several shares, the harness starts in the agent's home.
    assert_eq!(string(&report, &["directory"]), "/home/agent", "{report}");

    // The guest reads both, the `rw` share by the mirror rule.
    printed(&scratch.sh(name, "cat /srv/notes/read.txt"), "from ro\n");
    printed(&scratch.sh(name, "cat ~/work/read.txt"), "from rw\n");
    // Each is live: a change on the host shows at once.
    fs::write(dir.join("notes/read.txt"), "changed\n").unwrap();
    printed(&scratch.sh(name, "cat /srv/notes/read.txt"), "changed\n");

    // A write lands on the host only through `rw`.
    failed(
        &scratch.sh(name, "echo new > /srv/notes/new.txt"),
        "Read-only file system",
    );
    failed(
        &scratch.sh(name, "echo new > /srv/notes/read.txt"),
        "Read-only file system",
    );
    assert!(!dir.join("notes/new.txt").exists());
    assert_eq!(
        fs::read_to_string(dir.join("notes/read.txt")).unwrap(),
        "changed\n"
    );
    printed(&scratch.sh(name, "echo new > ~/work/new.txt"), "");
    assert_eq!(
        fs::read_to_string(dir.join("work/new.txt")).unwrap(),
        "new\n"
    );

    // What the host acts on stays as it was.
    for path in ["~/work/.git/config", "~/work/Agentfile"] {
        failed(
            &scratch.sh(name, &format!("echo bad > {path}")),
            "Operation not permitted",
        );
    }
    assert_eq!(
        fs::read_to_string(dir.join("work/Agentfile")).unwrap(),
        "keep\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("work/.git/config")).unwrap(),
        "keep\n"
    );

    // Anything else changes for real, even what your tools run later.
    printed(
        &scratch.sh(
            name,
            "cd ~/work && echo 'echo agent' > build.sh && mkdir .githooks && echo 'echo hook' > .githooks/pre-commit && echo 'ref: refs/heads/agent' > .git/HEAD",
        ),
        "",
    );
    for (path, text) in [
        ("build.sh", "echo agent\n"),
        (".githooks/pre-commit", "echo hook\n"),
        (".git/HEAD", "ref: refs/heads/agent\n"),
    ] {
        assert_eq!(
            fs::read_to_string(dir.join("work").join(path)).unwrap(),
            text
        );
    }

    // An Agentfile that `rw` protects can still be edited through a
    // copy-on-write share of its directory, and `ap apply` brings the edit
    // back.
    failed(
        &scratch.sh(name, "echo bad > ~/site/Agentfile"),
        "Operation not permitted",
    );
    printed(
        &scratch.sh(
            name,
            "echo edited > /srv/edit/Agentfile && cat /srv/edit/Agentfile",
        ),
        "edited\n",
    );
    assert_eq!(
        fs::read_to_string(dir.join("site/Agentfile")).unwrap(),
        "keep\n"
    );
    stop(&scratch, run, name);
    let applied = scratch.ap(&["apply", name]);
    assert_eq!(applied.status.code(), Some(0), "{applied:?}");
    assert_eq!(
        fs::read_to_string(dir.join("site/Agentfile")).unwrap(),
        "edited\n"
    );
}

// spec(Run): **Working directory.** The harness starts in the first of these that applies.
// spec(Run): the [`WORKDIR`](#workdir)
// spec(Run): the Agentfile's only directory `SHARE` or `REPO`
// spec(WORKDIR): `WORKDIR` sets where the harness starts.
// spec(Run): `/home/agent`
// spec(WORKDIR): `<path>` is a guest path (see [Paths](#paths)).
#[test]
fn a_run_starts_in_its_workdir_or_its_only_directory_share() {
    let scratch = scratch("workdir");
    for name in ["only", "deeper"] {
        fs::create_dir_all(scratch.root.join(name).join("project/sub")).unwrap();
        fs::write(scratch.root.join(name).join("project/sub/inner.txt"), "").unwrap();
    }
    scratch.build("only", &agentfile("SHARE ./project ro\n"));
    let report = scratch.run("only");
    assert_eq!(
        string(&report, &["directory"]),
        "/home/agent/project",
        "{report}"
    );
    assert_eq!(array(&report, &["files"]), ["sub/inner.txt"], "{report}");

    scratch.build(
        "deeper",
        &agentfile("SHARE ./project ro\nWORKDIR ~/project/sub\n"),
    );
    let report = scratch.run("deeper");
    assert_eq!(
        string(&report, &["directory"]),
        "/home/agent/project/sub",
        "{report}"
    );
    assert_eq!(array(&report, &["files"]), ["inner.txt"], "{report}");

    // A repository counts as a share does, so a `SHARE` beside it leaves no
    // only directory. A relative path is under the home, and is normalized,
    // as every guest path is.
    for (name, lines, directory) in [
        ("neither", "", "/home/agent"),
        ("repo", "REPO ./tools\n", "/home/agent/git/tools"),
        ("both", "SHARE ./project ro\nREPO ./tools\n", "/home/agent"),
        (
            "inside",
            "REPO ./tools\nWORKDIR git/./other/../tools/docs/\n",
            "/home/agent/git/tools/docs",
        ),
        ("elsewhere", "REPO ./tools\nWORKDIR /tmp\n", "/tmp"),
    ] {
        let dir = scratch.root.join(name);
        fs::create_dir_all(dir.join("project")).unwrap();
        repository(&scratch, &dir.join("tools"));
        scratch.build(name, &agentfile(lines));
        let report = scratch.run(name);
        assert_eq!(string(&report, &["directory"]), directory, "{report}");
    }
}

/// The `REPO`, `SHARE`, and `WORKDIR` lines of SPEC.md's Example, with a
/// repository and a file in the build context in place of the ones it names.
/// The check that builds the Example sees that its `WORKDIR` is this one.
// spec(Run): the [`WORKDIR`](#workdir)
// spec(Run): the Agentfile's only directory `SHARE` or `REPO`
// spec(Run): `/home/agent`
#[test]
fn the_example_starts_in_its_repository_because_of_its_workdir() {
    let scratch = scratch("example");
    let dir = scratch.root.join("example");
    fs::create_dir_all(dir.join("references")).unwrap();
    fs::write(dir.join("output.log"), "").unwrap();
    repository(&scratch, &dir.join("agent-plus"));
    let without = "REPO ./agent-plus\nSHARE ./references\nSHARE ./output.log rw\n";
    let workdir = "WORKDIR ~/git/agent-plus\n";
    let starts_in = |lines: &str| {
        scratch.build("example", &agentfile(lines));
        let report = scratch.run("example");
        string(&report, &["directory"])
    };
    let repository = "/home/agent/git/agent-plus";
    assert_eq!(starts_in(&format!("{without}{workdir}")), repository);
    assert_eq!(starts_in(without), "/home/agent");
}

// spec(SHARE): `SHARE` gives the agent a live view of a host file or directory while it runs.
// spec(Paths): When `ADD` or `SHARE` has no destination, the guest path follows one **mirror rule**.
// spec(SHARE): The agent sees only what is under the share's root.
// spec(SHARE): If a program on your host replaces a file that you share by itself, instead of changing it, as some editors do when they save, opening it in the agent fails with a `Stale file handle` error until the next run.
// spec(SHARE): The agent can't remove or rename a shared file, which fails with a `Device or resource busy` error.
#[test]
fn a_run_shows_a_shared_file_and_nothing_beside_it() {
    let scratch = scratch("file");
    let dir = scratch.root.join("file");
    fs::create_dir_all(dir.join("notes")).unwrap();
    fs::write(dir.join("notes/read.txt"), "from ro\n").unwrap();
    fs::write(dir.join("notes/beside.txt"), "beside\n").unwrap();
    fs::write(dir.join("work.txt"), "from rw\n").unwrap();
    scratch.build(
        "file",
        &agentfile("ENV FAKE_HARNESS_SLEEP 300\nSHARE ./notes/read.txt /srv/read.txt ro\nSHARE ./work.txt rw\n"),
    );
    let (run, report, name) = scratch.start("file");
    let name = name.as_str();
    // A file share is no directory to start in.
    assert_eq!(string(&report, &["directory"]), "/home/agent", "{report}");

    // The guest reads both, the `rw` share by the mirror rule, and nothing
    // beside either one.
    printed(&scratch.sh(name, "cat /srv/read.txt"), "from ro\n");
    printed(&scratch.sh(name, "cat ~/work.txt"), "from rw\n");
    printed(&scratch.sh(name, "ls -A /srv"), "read.txt\n");
    printed(
        &scratch.sh(
            name,
            "! ls -A / /run ~ | grep -e beside -e notes -e Agentfile -e ap-share",
        ),
        "",
    );
    // Each is live: a change on the host shows at once.
    fs::write(dir.join("notes/read.txt"), "changed\n").unwrap();
    printed(&scratch.sh(name, "cat /srv/read.txt"), "changed\n");

    // A write lands on the host only through `rw`.
    failed(
        &scratch.sh(name, "echo new > /srv/read.txt"),
        "Read-only file system",
    );
    assert_eq!(
        fs::read_to_string(dir.join("notes/read.txt")).unwrap(),
        "changed\n"
    );
    printed(&scratch.sh(name, "echo new > ~/work.txt"), "");
    assert_eq!(fs::read_to_string(dir.join("work.txt")).unwrap(), "new\n");
    for script in ["rm ~/work.txt", "mv ~/work.txt ~/moved.txt"] {
        failed(&scratch.sh(name, script), "Device or resource busy");
    }

    // A file the host puts in its place is another file.
    fs::write(dir.join("replacement"), "replaced\n").unwrap();
    fs::rename(dir.join("replacement"), dir.join("work.txt")).unwrap();
    failed(&scratch.sh(name, "cat ~/work.txt"), "Stale file handle");
    stop(&scratch, run, name);
}

// spec(SHARE): `SHARE` gives the agent a live view of a host file or directory while it runs.
// spec(SHARE): The agent sees only what is under the share's root.
// spec(SHARE): If a program on your host replaces a file that you share by itself, instead of changing it, as some editors do when they save, opening it in the agent fails with a `Stale file handle` error until the next run.
// spec(SHARE): In a copy-on-write share, when you replace a file that the agent has open for reading, the agent keeps reading the file it opened, and its locks stay on that file.
// spec(SHARE): In a copy-on-write share, `stat` on a shared file that you replaced, and the agent hasn't written, still describes the file the run started with.
// spec(SHARE): The agent can't remove or rename a shared file, which fails with a `Device or resource busy` error.
// spec(SHARE): | copy-on-write (default) | Allowed; kept on your host as the run's pending changes | Unchanged until `ap apply` |
#[test]
fn a_copy_on_write_shared_file_stays_yours_until_it_is_applied() {
    let scratch = scratch("cow-file");
    let dir = scratch.root.join("cow-file");
    fs::create_dir_all(&dir).unwrap();
    for name in ["notes.txt", "both.txt", "stale.txt", "beside.txt"] {
        fs::write(dir.join(name), format!("your {name}\n")).unwrap();
    }
    let yours = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
    scratch.build(
        "cow-file",
        &agentfile(
            "ENV FAKE_HARNESS_SLEEP 300\nSHARE ./notes.txt\nSHARE ./both.txt\nSHARE ./stale.txt\n",
        ),
    );
    let (run, _, name) = scratch.start("cow-file");
    let name = name.as_str();

    // Your changes show until the agent writes the file, and nothing beside
    // it shows.
    fs::write(dir.join("notes.txt"), "changed\n").unwrap();
    printed(&scratch.sh(name, "cat ~/notes.txt"), "changed\n");
    printed(
        &scratch.sh(name, "! ls -A / /run ~ | grep -e beside -e Agentfile"),
        "",
    );
    printed(
        &scratch.sh(
            name,
            "echo agent > ~/notes.txt && echo more >> ~/notes.txt && echo agent > ~/both.txt && cat ~/notes.txt",
        ),
        "agent\nmore\n",
    );
    assert_eq!(yours("notes.txt"), "changed\n");

    // A tool that saves by renaming a new file over it fails, and both the
    // file and what the tool wrote are still there.
    for script in [
        "rm ~/notes.txt",
        "mv ~/notes.txt ~/moved.txt",
        "sed -i s/agent/edited/ ~/notes.txt",
        "echo saved > ~/notes.new && mv ~/notes.new ~/notes.txt",
    ] {
        failed(&scratch.sh(name, script), "Device or resource busy");
    }
    printed(
        &scratch.sh(name, "cat ~/notes.txt ~/notes.new"),
        "agent\nmore\nsaved\n",
    );

    // A file your host puts in its place is another file, and what the agent
    // has open stays the one it opened.
    let reader = Reader::open(&scratch, name, "~/stale.txt", "cat <&3");
    fs::write(dir.join("replacement"), "replaced\n").unwrap();
    fs::rename(dir.join("replacement"), dir.join("stale.txt")).unwrap();
    for script in ["cat ~/stale.txt", "echo agent > ~/stale.txt"] {
        failed(&scratch.sh(name, script), "Stale file handle");
    }
    printed(&scratch.sh(name, "stat -c %s ~/stale.txt"), "15\n");
    assert_eq!(reader.finish(), "your stale.txt\n");
    fs::write(dir.join("both.txt"), "yours, again\n").unwrap();
    stop(&scratch, run, name);

    let diff = scratch.ap(&["diff", name]);
    assert_eq!(diff.status.code(), Some(0), "{diff:?}");
    let shown = String::from_utf8_lossy(&diff.stdout);
    for line in ["-changed", "+agent", "+more"] {
        assert!(shown.lines().any(|shown| shown == line), "{line}: {shown}");
    }
    // The file you changed too stays pending until it is discarded.
    let applied = scratch.ap(&["apply", name]);
    assert_eq!(applied.status.code(), Some(1), "{applied:?}");
    let shown = String::from_utf8_lossy(&applied.stdout);
    assert!(shown.contains("skipped both.txt: "), "{shown}");
    assert_eq!(yours("notes.txt"), "agent\nmore\n");
    assert_eq!(yours("both.txt"), "yours, again\n");
    assert_eq!(yours("stale.txt"), "replaced\n");
    let diff = scratch.ap(&["diff", name]);
    let shown = String::from_utf8_lossy(&diff.stdout);
    assert!(shown.contains("skipped both.txt: "), "{shown}");
    printed(&scratch.ap(&["discard", name]), "");
    printed(&scratch.ap(&["diff", name]), "");
}

// spec(PERMISSIONS): `PERMISSIONS` decides which files in shares and in persisted state the agent can read and write.
// spec(PERMISSIONS): `<path>` is a guest path.
// spec(PERMISSIONS): A relative path resolves against the working directory (see [Run](#run)), so `.env` follows the project the agent is working in.
// spec(PERMISSIONS): A denied access fails with a permission error.
// spec(PERMISSIONS): Rules apply to a file's real path, so a symlink can't get around them.
// spec(PERMISSIONS): A `-` rule also covers what its path leads to through symlinks in shares, as they are when the run starts, and the path after each symlink on the way.
// spec(PERMISSIONS): So if `.github` is a symlink to `ci/github`, `-write:.github/workflows` covers `ci/github/workflows` too.
// spec(PERMISSIONS): A `..` after a missing entry or a file goes up from it as from a directory, because the agent could make one there.
// spec(PERMISSIONS): A `+` rule doesn't follow symlinks, so a symlink the agent made can't widen what it allows.
// spec(PERMISSIONS): A `-write` rule also covers what each symlink in a share beneath its path leads to, in the same way, and so on beneath that.
// spec(PERMISSIONS): So if `docs/api` is a symlink to `../generated/api`, `-write:docs` covers `generated/api` too.
// spec(PERMISSIONS): Use `~/` or `/` for anything else.
#[test]
fn a_run_denies_inside_the_guest_what_its_permissions_rules_deny() {
    let scratch = scratch("permissions");
    let dir = scratch.root.join("permissions");
    for path in [
        "project/.husky",
        "project/src",
        "project/ci/github/workflows",
        "project/locked/sub",
        "project/docs",
        "project/generated/api",
        "notes/locked",
        "drafts/locked",
    ] {
        fs::create_dir_all(dir.join(path)).unwrap();
    }
    for (path, text) in [
        ("project/.env", "project secret\n"),
        ("project/.husky/pre-commit", "hook\n"),
        ("project/src/main.rs", "main\n"),
        ("project/ci/github/workflows/ci.yml", "ci\n"),
        ("project/file", "file\n"),
        ("project/protected", "protected\n"),
        ("project/kept", "kept\n"),
        ("notes/.env", "notes env\n"),
        ("todo.md", "todo\n"),
    ] {
        fs::write(dir.join(path), text).unwrap();
    }
    std::os::unix::fs::symlink(".env", dir.join("project/alias")).unwrap();
    std::os::unix::fs::symlink("ci/github", dir.join("project/.github")).unwrap();
    std::os::unix::fs::symlink("locked/sub", dir.join("project/out")).unwrap();
    std::os::unix::fs::symlink("missing/../protected", dir.join("project/ahead")).unwrap();
    std::os::unix::fs::symlink("file/../kept", dir.join("project/past")).unwrap();
    std::os::unix::fs::symlink("../generated/api", dir.join("project/docs/api")).unwrap();
    scratch.build(
        "permissions",
        &agentfile("ENV FAKE_HARNESS_SLEEP 300\nSHARE ./project rw\nSHARE ./notes /srv/notes\nSHARE ./todo.md /srv/todo.md rw\nSHARE ./drafts rw\nWORKDIR ~/project\nPERMISSIONS -read:.env\nPERMISSIONS -write:.husky\nPERMISSIONS -write:.github/workflows\nPERMISSIONS -write:locked\nPERMISSIONS -write:ahead\nPERMISSIONS -write:past\nPERMISSIONS -write:docs\nPERMISSIONS +write:out\nPERMISSIONS -write:/srv/notes/locked\nPERMISSIONS -write:~/drafts/locked\nPERMISSIONS -write:/srv/todo.md\n"),
    );
    let (run, report, name) = scratch.start("permissions");
    let name = name.as_str();
    assert_eq!(
        string(&report, &["directory"]),
        "/home/agent/project",
        "{report}"
    );

    // A read and a write the rules deny fail, from any process.
    for script in [
        "cat .env",
        "cat ~/project/alias",
        "echo agent > .husky/pre-commit",
        "touch .husky/new",
        "echo agent > .github/workflows/new.yml",
        "echo agent > .github/workflows/ci.yml",
        "echo agent > ci/github/workflows/ci.yml",
        "touch out/new",
        "echo agent > docs/api/new.md",
        "echo agent > generated/api/new.md",
        // Each leads nowhere until the agent makes a directory on its way.
        "mkdir missing && echo agent > ahead",
        "rm file && mkdir file && echo agent > past",
        // Rules that start with `/` and `~/` reach the other shares.
        "touch /srv/notes/locked/new",
        "echo agent > /srv/todo.md",
        "touch ~/drafts/locked/new",
    ] {
        failed(&scratch.sh(name, script), "Permission denied");
    }
    // A relative rule covers the working directory alone.
    printed(&scratch.sh(name, "cat /srv/notes/.env"), "notes env\n");
    // Everything else is allowed.
    printed(&scratch.sh(name, "cat .husky/pre-commit"), "hook\n");
    printed(&scratch.sh(name, "cat .github/workflows/ci.yml"), "ci\n");
    printed(&scratch.sh(name, "cat ahead past"), "protected\nkept\n");
    printed(&scratch.sh(name, "touch .github/free generated/free"), "");
    printed(&scratch.sh(name, "cat /srv/todo.md"), "todo\n");
    printed(&scratch.sh(name, "echo agent > src/main.rs"), "");
    printed(&scratch.sh(name, "touch /srv/notes/free ~/drafts/free"), "");
    stop(&scratch, run, name);
    for (path, text) in [
        ("project/.husky/pre-commit", "hook\n"),
        ("project/src/main.rs", "agent\n"),
        ("project/ci/github/workflows/ci.yml", "ci\n"),
        ("project/protected", "protected\n"),
        ("project/kept", "kept\n"),
        ("todo.md", "todo\n"),
    ] {
        assert_eq!(fs::read_to_string(dir.join(path)).unwrap(), text, "{path}");
    }
    assert!(!dir.join("project/.husky/new").exists());
    assert!(!dir.join("project/ci/github/workflows/new.yml").exists());
    assert!(!dir.join("project/locked/sub/new").exists());
    assert!(!dir.join("project/generated/api/new.md").exists());
}

// The checks of `crates/share` ask the share server on your host itself, so
// what refuses there isn't in the guest. This one sees that no process of the
// guest gets past it.
// spec(PERMISSIONS): `ap`'s filesystem serves those files and enforces the rules on your host, so they hold for every process in the guest, whichever harness runs: the harness, plugin code, and any script the agent starts.
#[test]
fn permissions_rules_hold_for_every_process_whichever_harness_runs() {
    let scratch = scratch("permissions-harnesses");
    for (agent, harness) in [
        ("claude", "claude:0.0.0"),
        ("codex", "codex:0.172.0"),
        ("antigravity", "antigravity:1.5.30"),
        ("opencode", "opencode:2.5.1"),
    ] {
        let dir = scratch.root.join(agent);
        fs::create_dir_all(dir.join("project/locked")).unwrap();
        let plugin = dir.join("demo");
        for (path, text) in [
            (".claude-plugin/plugin.json", "{\"name\": \"demo\"}\n"),
            (
                "skills/tidy/SKILL.md",
                "---\nname: tidy\ndescription: Tidies.\n---\nTidy.\n",
            ),
            (
                "skills/tidy/tidy.sh",
                "echo plugin > ~/project/tidied && echo plugin > ~/project/locked/plugin\n",
            ),
        ] {
            fs::create_dir_all(plugin.join(path).parent().unwrap()).unwrap();
            fs::write(plugin.join(path), text).unwrap();
        }
        let lines = format!(
            "{}SHARE ./project rw\nPLUGIN ./demo\nPERMISSIONS -write:locked\n",
            agentfile("").replace("claude:0.0.0", harness)
        );

        // The harness itself writes beside the denied directory, not in it.
        scratch.build(agent, &lines);
        let output = scratch.ap(&[
            "run",
            agent,
            "-p",
            "put free harness\nput locked/harness bad",
        ]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        failed(&output, "couldn't put locked/harness: Permission denied");

        // So do the plugin's own script, where the harness finds it, and a
        // script that the agent wrote, which outlives what started it.
        scratch.build(agent, &format!("{lines}ENV FAKE_HARNESS_SLEEP 300\n"));
        let (run, _, name) = scratch.start(agent);
        let plugin = "sh \"$(find / -name tidy.sh -not -path '/proc/*' 2>/dev/null | head -n 1)\"";
        failed(&scratch.sh(&name, plugin), "Permission denied");
        let script = "cd ~/project && echo 'echo script > made; echo script > locked/script' > run.sh && \
                      mkfifo ~/ended && (setsid sh -c 'sh run.sh 2> ~/ended' &) && cat ~/ended";
        let said = scratch.sh(&name, script);
        assert!(
            String::from_utf8_lossy(&said.stdout).contains("Permission denied"),
            "{said:?}"
        );
        stop(&scratch, run, &name);

        let project = dir.join("project");
        for (file, text) in [
            ("free", "harness\n"),
            ("tidied", "plugin\n"),
            ("made", "script\n"),
        ] {
            assert_eq!(
                fs::read_to_string(project.join(file)).unwrap(),
                text,
                "{agent}"
            );
        }
        assert_eq!(
            fs::read_dir(project.join("locked")).unwrap().count(),
            0,
            "{agent}"
        );
    }
}

/// Runs each of `scripts` in the run `name`, and expects a rule to refuse
/// it.
fn denied(scratch: &Scratch, name: &str, scripts: &[&str]) {
    for script in scripts {
        failed(&scratch.sh(name, script), "Permission denied");
    }
}

// spec(PERMISSIONS): `PERMISSIONS` decides which files in shares and in persisted state the agent can read and write.
// spec(PERMISSIONS): A `-` rule also covers what its path leads to through symlinks in shares, as they are when the run starts, and the path after each symlink on the way.
#[test]
fn a_run_s_permissions_rules_hold_in_its_persisted_sessions() {
    let scratch = scratch("permissions-sessions");
    let project = scratch.root.join("sessions/project");
    fs::create_dir_all(&project).unwrap();
    std::os::unix::fs::symlink("/home/agent/.claude/projects", project.join("history")).unwrap();
    scratch.build(
        "sessions",
        &agentfile("ENV FAKE_HARNESS_SLEEP 300\nSHARE ./project rw\nPERSIST sessions\nPERMISSIONS -read:~/.claude/projects/private\nPERMISSIONS -write:~/.claude/projects/fixed\nPERMISSIONS -write:history/linked\n"),
    );
    let (run, _, name) = scratch.start("sessions");
    printed(
        &scratch.sh(
            &name,
            "cd ~/.claude/projects && mkdir private free && echo a > private/a && echo b > free/b && cat free/b",
        ),
        "b\n",
    );
    let rules = [
        "cat ~/.claude/projects/private/a",
        "ls ~/.claude/projects/private",
        "mv ~/.claude/projects/private ~/.claude/projects/moved",
        "mkdir ~/.claude/projects/fixed",
        "echo agent > ~/.claude/projects/fixed",
        // A symlink in a share leads the last rule there.
        "mkdir ~/.claude/projects/linked",
        "echo agent > history/linked",
    ];
    denied(&scratch, &name, &rules);
    stop(&scratch, run, &name);
    // The next run finds the same files, and the same rules.
    let (run, _, name) = scratch.start("sessions");
    printed(&scratch.sh(&name, "cat ~/.claude/projects/free/b"), "b\n");
    denied(&scratch, &name, &rules);
    stop(&scratch, run, &name);
}

// spec(PERMISSIONS): `PERMISSIONS` decides which files in shares and in persisted state the agent can read and write.
#[test]
fn a_run_s_permissions_rules_hold_beside_its_persisted_sign_in() {
    let scratch = scratch("permissions-login");
    scratch.build(
        "login",
        &agentfile("ENV FAKE_HARNESS_SLEEP 300\nAUTH login\nPERMISSIONS -read:~/.claude/.credentials.json\nPERMISSIONS -write:~/.claude/history.jsonl\n"),
    );
    let (run, _, name) = scratch.start("login");
    // One is a name the sign-in keeps, and one a name only the run has.
    printed(
        &scratch.sh(&name, "echo token > ~/.claude/.credentials.json && echo free > ~/.claude/free && cat ~/.claude/free"),
        "free\n",
    );
    denied(
        &scratch,
        &name,
        &[
            "cat ~/.claude/.credentials.json",
            "mv ~/.claude/.credentials.json ~/.claude/free",
            "echo agent > ~/.claude/history.jsonl",
            "mv ~/.claude/free ~/.claude/history.jsonl",
        ],
    );
    stop(&scratch, run, &name);
    let (run, _, name) = scratch.start("login");
    denied(&scratch, &name, &["cat ~/.claude/.credentials.json"]);
    stop(&scratch, run, &name);
}

// spec(PERMISSIONS): `PERMISSIONS` decides which files in shares and in persisted state the agent can read and write.
// spec(PERMISSIONS): In persisted state, a `-read` rule doesn't hide a file that comes from the image until the agent changes it.
// spec(PERMISSIONS): No rule covers the files the adapter manages there, which come from the image on every run (see [PERSIST](#persist)).
// spec(PERSIST): Persisted state is readable by everything in the guest, except what a `-read` rule denies (see [PERMISSIONS](#permissions)).
#[test]
fn a_run_s_permissions_rules_hold_in_its_persisted_home() {
    let scratch = scratch("permissions-home");
    let seed = scratch.root.join("home/seed");
    for (path, text) in [
        (".github/ci.yml", "ci\n"),
        ("README", "readme\n"),
        ("gone/old", "old\n"),
        ("key", "key\n"),
        ("locked/open", "open\n"),
        ("locked/shut", "shut\n"),
    ] {
        fs::create_dir_all(seed.join(path).parent().unwrap()).unwrap();
        fs::write(seed.join(path), text).unwrap();
    }
    scratch.build(
        "home",
        &agentfile("ENV FAKE_HARNESS_SLEEP 300\nADD ./seed /home/agent/seed\nWORKDIR ~/seed\nPERSIST home\nPERMISSIONS -write:.github\nPERMISSIONS -read:key\nPERMISSIONS -write:locked\nPERMISSIONS +write:locked/open\nPERMISSIONS -read:~/secret\nPERMISSIONS -write:~/fixed\nPERMISSIONS -write:~/.claude/settings.json\n"),
    );
    let (run, _, name) = scratch.start("home");
    // The home's files come from the image until the agent changes them, and
    // the rules let it change those beside the denied ones.
    printed(&scratch.sh(&name, "cat key .github/ci.yml"), "key\nci\n");
    printed(
        &scratch.sh(
            &name,
            "echo secret > ~/secret && echo agent > README && echo agent > locked/open && echo agent > key && \
             rm -r gone && mkdir gone && echo new > gone/new && ls gone && rm -r gone && \
             cat README locked/open && [ ! -e gone ]",
        ),
        "new\nagent\nagent\n",
    );
    let rules = [
        "echo agent > .github/ci.yml",
        "touch .github/new",
        "chmod 600 .github/ci.yml",
        "rm .github/ci.yml",
        "rm -r .github",
        "echo agent > locked/shut",
        "touch locked/new",
        "cat key",
        "cat ~/secret",
        "mv ~/secret ~/moved",
        "touch ~/fixed",
        "mkdir ~/fixed",
        "echo agent > ~/free && mv ~/free ~/fixed",
        "ln -s README ~/fixed",
    ];
    denied(&scratch, &name, &rules);
    // The adapter's own file is the image's, and the agent can change this
    // run's copy.
    printed(
        &scratch.sh(&name, "echo >> ~/.claude/settings.json && ls .github"),
        "ci.yml\n",
    );
    stop(&scratch, run, &name);

    // The next run finds what the first one changed, and the same rules.
    let (run, _, name) = scratch.start("home");
    printed(
        &scratch.sh(
            &name,
            "cat README locked/open locked/shut .github/ci.yml && [ ! -e gone ]",
        ),
        "agent\nagent\nshut\nci\n",
    );
    denied(&scratch, &name, &rules);
    stop(&scratch, run, &name);
}

// spec(PERMISSIONS): A `-` rule follows the symlinks in persisted state in the same way, both those that an earlier run left and those that come from the image.
// spec(PERMISSIONS): So when an earlier run left `~/notes` as a symlink to `~/private` in a persisted home, `-read:~/notes/key` covers `~/private/key` too.
#[test]
fn a_run_s_permissions_rules_follow_the_symlinks_in_its_persisted_state() {
    let scratch = scratch("permissions-links");
    let seed = scratch.root.join("links/seed");
    for dir in ["real", "kept"] {
        fs::create_dir_all(seed.join(dir)).unwrap();
        fs::write(seed.join(dir).join("file"), "image\n").unwrap();
    }
    std::os::unix::fs::symlink("real", seed.join("alias")).unwrap();
    std::os::unix::fs::symlink("kept", seed.join("gone")).unwrap();
    for (persist, dir) in [("sessions", "~/.claude/projects"), ("home", "~")] {
        let home = persist == "home";
        let lines =
            format!("ENV FAKE_HARNESS_SLEEP 300\nADD ./seed /home/agent/seed\nPERSIST {persist}\n");
        // The rules would refuse the symlinks, so the first run has none.
        scratch.build("links", &agentfile(&lines));
        let (run, _, name) = scratch.start("links");
        printed(
            &scratch.sh(
                &name,
                &format!(
                    "cd {dir} && mkdir private docs generated && echo key > private/key && \
                     ln -s private notes && ln -s ../generated docs/api && cat notes/key"
                ),
            ),
            "key\n",
        );
        if home {
            printed(&scratch.sh(&name, "cd ~/seed && rm gone && mkdir gone"), "");
        }
        stop(&scratch, run, &name);

        let mut rules =
            format!("PERMISSIONS -read:{dir}/notes/key\nPERMISSIONS -write:{dir}/docs\n");
        if home {
            rules.push_str("PERMISSIONS -write:~/seed/alias\nPERMISSIONS -write:~/seed/gone\n");
        }
        scratch.build("links", &agentfile(&format!("{lines}{rules}")));
        let (run, _, name) = scratch.start("links");
        for script in [
            "cat notes/key",
            "cat private/key",
            "touch docs/api/new",
            "touch generated/new",
        ] {
            denied(&scratch, &name, &[&format!("cd {dir} && {script}")]);
        }
        printed(
            &scratch.sh(
                &name,
                &format!("cd {dir} && echo b > private/b && cat notes/b"),
            ),
            "b\n",
        );
        if home {
            denied(
                &scratch,
                &name,
                &["touch ~/seed/alias/new", "echo agent > ~/seed/real/file"],
            );
            // The first run left no symlink here, so the rule covers a
            // directory alone.
            printed(
                &scratch.sh(
                    &name,
                    "cd ~/seed && echo agent > kept/file && cat kept/file",
                ),
                "agent\n",
            );
        }
        stop(&scratch, run, &name);
    }
}

// spec(PERMISSIONS): In persisted state, the rules don't bind how `ap` sets the run up before the harness starts, so a rule that stops the harness from writing its own state doesn't stop the run from starting.
#[test]
fn a_run_starts_with_permissions_rules_that_deny_all_its_persisted_state() {
    let scratch = scratch("permissions-closed");
    fs::create_dir_all(scratch.root.join("closed")).unwrap();
    let sessions = [
        "echo agent > ~/.claude/projects/new",
        "mkdir ~/.claude/projects/new",
    ];
    let home = [
        "echo agent > ~/new",
        "echo agent >> ~/.claude.json",
        "mkdir ~/.claude/new",
    ];
    for (lines, rules) in [
        ("PERSIST sessions\nPERMISSIONS -write:~\n", &sessions[..]),
        (
            "AUTH login\nPERSIST sessions\nPERMISSIONS -write:~\n",
            &sessions[..],
        ),
        (
            "PERSIST home\nPERMISSIONS -read:~\nPERMISSIONS -write:~\n",
            &home[..],
        ),
        (
            "AUTH login\nPERSIST home\nPERMISSIONS -write:/\nPERMISSIONS +write:~/free\n",
            &home[..],
        ),
    ] {
        scratch.build(
            "closed",
            &agentfile(&format!("ENV FAKE_HARNESS_SLEEP 300\n{lines}")),
        );
        let (run, _, name) = scratch.start("closed");
        denied(&scratch, &name, rules);
        if lines.contains("+write:~/free") {
            printed(
                &scratch.sh(&name, "echo agent > ~/free && cat ~/free"),
                "agent\n",
            );
        }
        stop(&scratch, run, &name);
    }
}

// spec(ap trace): In a headless or an interactive run, where a `PERMISSIONS` rule denies reading the harness's session files, the transcript leaves out what is there, and `ap trace` says so on standard error.
#[test]
fn a_trace_says_that_a_permissions_rule_hid_the_run_s_sessions() {
    let scratch = scratch("permissions-trace");
    let session = "~/.claude/projects/-home-agent/0d95c9ee-15f1-4030-880b-c01d47f4a154.jsonl";
    for (rule, says) in [
        ("", false),
        ("PERMISSIONS -read:~/.claude/projects\n", true),
    ] {
        scratch.build(
            "traced",
            &agentfile(&format!(
                "ENV FAKE_HARNESS_SLEEP 300\nPERSIST sessions\n{rule}"
            )),
        );
        let (run, _, name) = scratch.start("traced");
        // Claude Code keeps entries of this kind for itself.
        let line = r#"{"type":"agent-name"}"#;
        printed(
            &scratch.sh(&name, &format!("echo '{line}' >> {session}")),
            "",
        );
        stop(&scratch, run, &name);
        let trace = scratch.ap(&["trace", &name]);
        assert_eq!(trace.status.code(), Some(0), "{trace:?}");
        let stderr = String::from_utf8_lossy(&trace.stderr);
        assert_eq!(stderr.contains("leaves out something"), says, "{trace:?}");
    }
}

// spec(PERMISSIONS): When `ap run --share` moves the working directory, a relative rule applies in both places, so `--share` can't lift it.
#[test]
fn a_run_with_share_applies_a_relative_permissions_rule_in_both_places() {
    let scratch = scratch("permissions-moved");
    let kept = scratch.root.join("moved/work");
    let project = scratch.root.join("yours/project");
    for dir in [&kept, &project] {
        fs::create_dir_all(dir.join(".husky")).unwrap();
        fs::write(dir.join(".env"), "secret\n").unwrap();
        fs::write(dir.join("free"), "free\n").unwrap();
    }
    scratch.build(
        "moved",
        &agentfile("ENV FAKE_HARNESS_SLEEP 300\nSHARE ./work rw\nPERMISSIONS -read:.env\nPERMISSIONS -write:.husky\n"),
    );
    let (run, report, name) = scratch.start_command(
        scratch
            .command(&["run", "moved", "--share", "project", "-p", PROMPT])
            .current_dir(scratch.root.join("yours")),
    );
    assert_eq!(
        string(&report, &["directory"]),
        "/home/agent/project",
        "{report}"
    );
    printed(
        &scratch.sh(&name, "cat ~/work/free ~/project/free"),
        "free\nfree\n",
    );
    denied(
        &scratch,
        &name,
        &[
            "cat .env",
            "cat ~/work/.env",
            "touch .husky/new",
            "touch ~/work/.husky/new",
        ],
    );
    stop(&scratch, run, &name);
    assert!(!kept.join(".husky/new").exists());
}

// spec(SHARE): | copy-on-write (default) | Allowed; kept on your host as the run's pending changes | Unchanged until `ap apply` |
// spec(SHARE): **Bringing changes back.** Unapplied copy-on-write changes are kept per run, and they survive the end of the run until you apply or discard them.
// spec(SHARE): The next run starts from your current files, not from earlier unapplied changes.
// spec(Run): Four things outlast it: the state that `AUTH login` and `PERSIST` keep (see [PERSIST](#persist)), unapplied copy-on-write changes in shares (see [SHARE](#share)), the run's log (see [`ap logs`](#ap-logs)), and its transcript (see [`ap trace`](#ap-trace)).
// spec(SHARE): In a copy-on-write share, when you replace a file that the agent has open for reading, the agent keeps reading the file it opened, and its locks stay on that file.
// spec(SHARE): In a copy-on-write share, when you remove a file that the agent has open for reading, the agent keeps reading the file it opened.
// spec(SHARE): In a copy-on-write share, `fstat` on a file that the agent has open for reading, and hasn't written, describes the file it opened, after you replace or remove that file.
#[test]
fn a_copy_on_write_share_keeps_the_agent_s_changes_until_they_are_discarded() {
    let scratch = scratch("cow");
    let dir = scratch.root.join("cow");
    let project = dir.join("project");
    fs::create_dir_all(&project).unwrap();
    for name in ["keep", "change", "gone"] {
        fs::write(project.join(format!("{name}.txt")), format!("{name}\n")).unwrap();
    }
    // Longer than the guest reads ahead at once.
    let long = "a line of a long file\n".repeat(50_000);
    for name in ["replaced.txt", "removed.txt"] {
        fs::write(project.join(name), &long).unwrap();
    }
    let yours = |name: &str| fs::read_to_string(project.join(name)).ok();
    scratch.build(
        "cow",
        &agentfile("ENV FAKE_HARNESS_SLEEP 300\nSHARE ./project\n"),
    );

    let (run, report, first) = scratch.start("cow");
    let first = first.as_str();
    assert_eq!(
        string(&report, &["directory"]),
        "/home/agent/project",
        "{report}"
    );
    // The guest writes, changes, and deletes, and sees what it did.
    printed(
        &scratch.sh(
            first,
            "cd ~/project && echo new > new.txt && echo changed > change.txt && rm gone.txt && cat change.txt && ls",
        ),
        "changed\nchange.txt\nkeep.txt\nnew.txt\nremoved.txt\nreplaced.txt\n",
    );
    // Your files stay as they were.
    assert_eq!(yours("change.txt").as_deref(), Some("change\n"));
    assert_eq!(yours("gone.txt").as_deref(), Some("gone\n"));
    assert_eq!(yours("new.txt"), None);

    // What the agent has open stays the whole file it opened, once you put a
    // shorter one in its place or remove it.
    let readers = ["replaced.txt", "removed.txt"].map(|name| {
        let path = format!("~/project/{name}");
        let script = "stat -L -c %s /proc/self/fd/3 && cat <&3";
        Reader::open(&scratch, first, &path, script)
    });
    fs::write(dir.join("shorter"), "shorter\n").unwrap();
    fs::rename(dir.join("shorter"), project.join("replaced.txt")).unwrap();
    fs::remove_file(project.join("removed.txt")).unwrap();
    printed(
        &scratch.sh(
            first,
            "cd ~/project && stat -c %s replaced.txt && cat replaced.txt && ls",
        ),
        "8\nshorter\nchange.txt\nkeep.txt\nnew.txt\nreplaced.txt\n",
    );
    for reader in readers {
        let read = reader.finish();
        assert!(read == format!("{}\n{long}", long.len()), "{}", read.len());
    }
    stop(&scratch, run, first);

    // The changes outlast the run.
    let diff = scratch.ap(&["diff", first]);
    assert_eq!(diff.status.code(), Some(0), "{diff:?}");
    let shown = String::from_utf8_lossy(&diff.stdout);
    for line in ["-change", "+changed", "-gone", "+new"] {
        assert!(shown.lines().any(|shown| shown == line), "{line}: {shown}");
    }

    // The next run starts from your files, not the first run's changes.
    let (run, _, second) = scratch.start("cow");
    assert_ne!(second, first);
    printed(
        &scratch.sh(&second, "cd ~/project && cat change.txt && ls"),
        "change\nchange.txt\ngone.txt\nkeep.txt\nreplaced.txt\n",
    );
    stop(&scratch, run, &second);

    // By the agent's name, `ap diff` finds the one run with changes.
    let by_agent = scratch.ap(&["diff", "cow"]);
    assert_eq!(by_agent.stdout, diff.stdout, "{by_agent:?}");
    printed(&scratch.ap(&["discard", first]), "");
    printed(&scratch.ap(&["diff", first]), "");
    assert_eq!(yours("change.txt").as_deref(), Some("change\n"));
}

/// From #3189: the agent syncs nothing itself here, so all that syncs its
/// files is the run's end.
// spec(SHARE): Before `ap run` exits, it writes each file the agent changed in a copy-on-write share to disk, apart from git-ignored ones, so that a power loss after the run can't empty one that `ap apply` then applies.
// spec(SHARE): It also writes the list of the agent's changes there, deletions and renames included, so that `ap diff` still shows them after a power loss.
#[test]
fn what_the_agent_wrote_is_on_disk_once_the_run_ends() {
    let scratch = scratch("synced");
    let dir = scratch.root.join("synced");
    let project = dir.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("change.txt"), "change\n").unwrap();
    fs::write(project.join(".gitignore"), "/built\n").unwrap();
    scratch.build(
        "synced",
        &agentfile("ENV FAKE_HARNESS_SLEEP 300\nSHARE ./project\n"),
    );
    let ap = scratch.command(&["run", "synced", "-p", PROMPT]);
    let trace = scratch.root.join("trace");
    let mut strace = Command::new("strace");
    // Only the calls it traces stop, so the VM runs at its own speed.
    strace
        .args([
            "-f",
            "-qq",
            "-y",
            "--seccomp-bpf",
            "-e",
            "trace=fsync,fdatasync",
        ])
        .args(["-e", "status=successful", "-o"])
        .arg(&trace)
        .arg("--")
        .arg(ap.get_program())
        .args(ap.get_args())
        .env_clear()
        .envs((ap.get_envs()).filter_map(|(name, value)| Some((name, value?))))
        .env("PATH", std::env::var_os("PATH").unwrap())
        .stdin(Stdio::null());

    let (mut run, _, name) = scratch.start_command(&mut strace);
    printed(
        &scratch.sh(
            &name,
            "cd ~/project && echo changed > change.txt && mkdir -p new/deep built && echo new > new/deep/new.txt && echo built > built/out",
        ),
        "",
    );
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    run.0.wait().unwrap();

    let text = fs::read_to_string(&trace).unwrap();
    let pending = format!(".local/share/ap/pending/{name}/1");
    let pending = scratch.home.join(pending);
    for path in [
        "tree/change.txt",
        "tree/new/deep/new.txt",
        "tree/new/deep",
        "tree/new",
        "tree",
        "records",
        "",
    ] {
        let path = pending.join(path);
        let path = path.to_str().unwrap().trim_end_matches('/');
        let name = format!("<{path}>");
        assert!(
            text.lines().any(|line| line.contains(&name)),
            "{path}: {text}"
        );
    }
    assert!(!text.contains("/tree/built/out"), "{text}");
}

// spec(SHARE): It can appear once and takes no destination: the path resolves against your current directory, it maps to `~/<directory name>`, and it becomes the working directory, ahead of any `WORKDIR` in the Agentfile.
// spec(Run): Of these, only `-p`, `--share`, and `--network` change what the Agentfile says, and only for that run.
// spec(Run): the share from `ap run --share`
// spec(MODE): The harness's workspace is the working directory plus every `SHARE` and `REPO`.
#[test]
fn a_run_with_share_starts_in_it_and_keeps_its_changes_pending() {
    let scratch = scratch("run-share");
    let dir = scratch.root.join("plain");
    fs::create_dir_all(dir.join("work")).unwrap();
    scratch.build(
        "plain",
        &agentfile("ENV FAKE_HARNESS_SLEEP 300\nSHARE ./work ro\nWORKDIR ~/work\n"),
    );
    let yours = scratch.root.join("yours");
    let project = yours.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("keep.txt"), "keep\n").unwrap();

    let (run, report, name) = scratch.start_command(
        scratch
            .command(&["run", "plain", "--share", "project", "-p", PROMPT])
            .current_dir(&yours),
    );
    assert_eq!(
        string(&report, &["directory"]),
        "/home/agent/project",
        "{report}"
    );
    // The working directory and the Agentfile's share are the workspace.
    let workspace = [
        "--add-dir",
        "/home/agent/work",
        "--add-dir",
        "/home/agent/project",
        "--",
    ];
    assert!(
        (array(&report, &["arguments"]).windows(workspace.len())).any(|part| part == workspace),
        "{report}"
    );
    printed(
        &scratch.sh(&name, "pwd && cat keep.txt && echo new > new.txt && ls"),
        "/home/agent/project\nkeep\nkeep.txt\nnew.txt\n",
    );
    // The Agentfile's own share is still there.
    printed(&scratch.sh(&name, "ls -A ~/work"), "");
    // Your directory stays as it was.
    assert!(!project.join("new.txt").exists());
    stop(&scratch, run, &name);

    let diff = scratch.ap(&["diff", &name]);
    assert_eq!(diff.status.code(), Some(0), "{diff:?}");
    let shown = String::from_utf8_lossy(&diff.stdout);
    assert!(shown.lines().any(|line| line == "+new"), "{shown}");

    // Without `--share`, the next run starts in its `WORKDIR` again.
    let (run, report, name) = scratch.start("plain");
    assert_eq!(
        string(&report, &["directory"]),
        "/home/agent/work",
        "{report}"
    );
    stop(&scratch, run, &name);
}

/// Runs `git` in `dir` with none of your configuration, and returns what it
/// printed.
fn git(scratch: &Scratch, dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &scratch.home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "You")
        .env("GIT_AUTHOR_EMAIL", "you@example.com")
        .env("GIT_COMMITTER_NAME", "You")
        .env("GIT_COMMITTER_EMAIL", "you@example.com")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Makes a git repository with one commit at `dir`, which holds `README` and
/// `docs/guide`.
fn repository(scratch: &Scratch, dir: &Path) {
    fs::create_dir_all(dir.join("docs")).unwrap();
    git(scratch, dir, &["init", "-q", "-b", "main"]);
    fs::write(dir.join("README"), "hello\n").unwrap();
    fs::write(dir.join("docs/guide"), "guide\n").unwrap();
    git(scratch, dir, &["add", "."]);
    git(scratch, dir, &["commit", "-q", "-m", "start"]);
}

// spec(SHARE): In a linked worktree, `.git` is a file that points outside the share, so git doesn't work inside the guest, and `ap apply` applies files rather than a branch.
// spec(SHARE): Share the main working tree if the agent needs git.
#[test]
fn a_linked_worktree_gets_files_and_the_main_working_tree_a_branch() {
    let scratch = scratch("worktree");
    let dir = scratch.root.join("worktree");
    let (main, linked) = (dir.join("main"), dir.join("linked"));
    repository(&scratch, &main);
    git(
        &scratch,
        &main,
        &["worktree", "add", "-q", "-b", "side", "../linked"],
    );
    scratch.build(
        "worktree",
        &agentfile("ENV FAKE_HARNESS_SLEEP 300\nSHARE ./main\nSHARE ./linked\n"),
    );
    let (run, _, name) = scratch.start("worktree");
    let name = name.as_str();

    // The linked worktree's `.git` names a directory on your host, which
    // the guest doesn't have.
    let gitdir = main.join(".git/worktrees/linked");
    printed(
        &scratch.sh(name, "cat ~/linked/.git"),
        &format!("gitdir: {}\n", gitdir.display()),
    );
    failed(
        &scratch.sh(
            name,
            "cd ~/linked && read -r _ gitdir < .git && ls \"$gitdir\"",
        ),
        "No such file or directory",
    );
    failed(
        &scratch.sh(name, "cd ~/linked && git status"),
        "not a git repository",
    );
    // The main working tree's `.git` is the repository itself, and git
    // works in it.
    printed(
        &scratch.sh(name, "cd ~/main && git log --format=%s"),
        "start\n",
    );
    printed(
        &scratch.sh(
            name,
            "cd ~/main && echo main > new.txt && git add new.txt && git -c user.name=Agent -c user.email=agent@example.com commit -q -m agent && echo linked > ~/linked/new.txt",
        ),
        "",
    );
    stop(&scratch, run, name);

    let applied = (scratch.command(&["apply", name]))
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()
        .unwrap();
    assert_eq!(applied.status.code(), Some(0), "{applied:?}");
    // The linked worktree gets the file itself.
    assert_eq!(
        fs::read_to_string(linked.join("new.txt")).unwrap(),
        "linked\n"
    );
    // The main working tree gets a branch, and its files stay as they were.
    assert!(!main.join("new.txt").exists());
    let branch = format!("ap/worktree/{name}");
    assert_eq!(
        git(
            &scratch,
            &main,
            &["branch", "--list", "ap/*", "--format=%(refname:short)"]
        ),
        format!("{branch}\n")
    );
    assert_eq!(
        git(&scratch, &main, &["log", "--format=%s", &branch]),
        "agent\nstart\n"
    );
    assert_eq!(
        git(&scratch, &main, &["show", &format!("{branch}:new.txt")]),
        "main\n"
    );
}
