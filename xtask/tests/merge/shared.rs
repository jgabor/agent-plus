//! What the programs of `merge`'s tests share, with the names they use from
//! `std`. Each program declares it as a module, imports all of it, and runs
//! the tests of some of the modules beside it, so that no program runs long.
//!
//! The tests run `merge` against a bare origin. Wrappers on `PATH` for `git`
//! and `cargo` and a fake `gh` log every call, and can kill `xtask` at a
//! chosen call, so that each step of the merge is tested for recovery. No
//! test reaches GitHub.

#![allow(
    dead_code,
    reason = "each program of the merge tests uses only some of this module"
)]

pub use std::env;
pub use std::fs;
pub use std::io::{BufRead, BufReader};
pub use std::path::Path;
pub use std::process::{Child, Command, Output, Stdio};
pub use std::sync::mpsc;
pub use std::thread;
pub use std::time::{Duration, Instant};

use std::io::Read;
use std::path::PathBuf;
use std::sync::OnceLock;

#[path = "../common/mod.rs"]
pub mod common;

const SPEC: &str = "# A\n\nOne. Two.\n";
pub const CHECK_ONE: &str = "// spec(A): One.\n#[test]\nfn one() {}\n";
pub const NO_CHECK: &str = "pub fn f() {}\n";
pub const FAST: &str = "fn main() {}\n";
/// A `RUN_COMMAND` that kills the merge once GitHub has accepted its squash,
/// which lands 2 seconds later. The next merge posts its `pending` as it waits
/// for the slot, and that comes too late to stop the squash.
pub const KILLED_IN_ITS_SQUASH: &str = "accepted='kill -9 $PPID; sleep 2'";
pub const SLOW: &str =
    "fn main() {\n    std::thread::sleep(std::time::Duration::from_millis(150));\n}\n";
pub const NO_BOOT: &str = "fn main() -> std::process::ExitCode {\n    if std::env::args().nth(1).as_deref() == Some(\"--version\") {\n        return std::process::ExitCode::SUCCESS;\n    }\n    eprintln!(\"usage: ap --version\");\n    std::process::ExitCode::from(2)\n}\n";
pub const BOOTS: &str = "fn main() {\n    if std::env::args().nth(1).as_deref() == Some(\"boot\") {\n        println!(\"7.3.3-ap.1\");\n    }\n}\n";
pub const JOURNEY: &str = "[[milestone]]\nname = \"m\"\nsummary = \"s\"\ncommands = []\n\n[[step]]\nid = 1\nname = \"s\"\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/one.sh\"\n";
pub const BUDGETS_EDITED: &str =
    "# edited\n[[budget]]\nkey = \"version_ms\"\nname = \"v\"\nband_pct = 20.0\nband_abs = 25.0\n";
pub const BUDGETS: &str =
    "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\nband_pct = 20.0\nband_abs = 25.0\n";
/// A file that the journey reads, and nothing else.
pub const JOURNEY_READS: &str = "harness/journey/notes.txt";
pub const BRANCH: &str = "7-x";
/// The thread that holds issue 7 in `prepare_held`, and a lease that lasts.
pub const HOLDER: &str = "worker";
pub const LIVE: &str = "2999-01-01T00:00Z";
const HILL_NONE: &str = "Closes #7.\n\nHill: none, tooling.\n";
/// What a merge says when another run holds the slot.
pub const SLOT_WAIT: &str = "merge: PR 9 waits for the merge slot, which another run holds";
pub const NO_REBASE: &str = "the branch doesn't rebase onto `main`. Rebase it by hand, and push it";

/// Far longer than any command in these tests runs, timeouts and all, and far
/// shorter than the timeout of a merge whose proof runs these tests. So a
/// merge that `Repo::output` or `Repo::ended` waits for, and that hangs past
/// its own timeouts, fails its test, and doesn't stop the merge that runs it.
pub const HUNG: Duration = Duration::from_secs(5 * 60);

/// Starts `command` as `Command::output` does, with no input and its output
/// piped.
pub fn piped(command: &mut Command) -> Child {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Waits for `child` as `Child::wait_with_output` does, until it has ended
/// and closed the output it pipes, or until `hung` says that it hangs. Then it
/// kills the child, and gives what the child had written as the error. A
/// merge's supervisor that dies stops what the merge started.
pub fn ended_unless(mut child: Child, mut hung: impl FnMut() -> bool) -> Result<Output, Output> {
    let (said, heard) = mpsc::channel();
    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|pipe| Box::new(pipe) as _),
        child.stderr.take().map(|pipe| Box::new(pipe) as _),
    ];
    for (which, pipe) in pipes.into_iter().enumerate() {
        let Some(mut pipe) = pipe else { continue };
        let said = said.clone();
        thread::spawn(move || {
            let mut chunk = [0; 4096];
            while let Ok(read @ 1..) = pipe.read(&mut chunk) {
                if said.send((which, chunk[..read].to_vec())).is_err() {
                    return;
                }
            }
        });
    }
    drop(said);
    let mut written = [Vec::new(), Vec::new()];
    let mut open = true;
    let hangs = loop {
        if open {
            match heard.recv_timeout(Duration::from_millis(100)) {
                Ok((which, chunk)) => written[which].extend(chunk),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => open = false,
            }
        } else {
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(10));
        }
        if !open && child.try_wait().unwrap().is_some() {
            break false;
        }
        if hung() {
            let _ = child.kill();
            break true;
        }
    };
    let status = child.wait().unwrap();
    for (which, chunk) in heard.try_iter() {
        written[which].extend(chunk);
    }
    let [stdout, stderr] = written;
    let output = Output {
        status,
        stdout,
        stderr,
    };
    if hangs { Err(output) } else { Ok(output) }
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

pub fn quoted(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!("\"{escaped}\"")
}

pub fn labels_json(labels: &[&str]) -> String {
    let items: Vec<String> = labels
        .iter()
        .map(|label| format!("{{\"name\":{}}}", quoted(label)))
        .collect();
    format!("[{}]", items.join(","))
}

pub fn record(proven: u32, passing: u32, budgets: &str) -> String {
    format!(
        "issue = 3\npr = 2\ncommit = \"c\"\ndate = \"2026-01-01\"\nhost = \"h\"\nspec = {{ proven = {proven}, promises = 2 }}\njourney = {{ passing = {passing}, steps = 1 }}\nreason = \"\"\n\n[budgets]\n{budgets}"
    )
}

pub fn real(program: &str) -> String {
    let output = Command::new("sh")
        .args(["-c", &format!("command -v {program}")])
        .output()
        .unwrap();
    stdout(&output).trim().to_string()
}

/// The program on `PATH`, not a shell builtin of the same name.
pub fn external(program: &str) -> String {
    let path = env::var("PATH").expect("PATH is set");
    env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|file| file.is_file())
        .unwrap_or_else(|| panic!("no `{program}` on PATH"))
        .display()
        .to_string()
}

pub struct Pr<'a> {
    pub state: &'a str,
    pub body: &'a str,
    pub labels: &'a [&'a str],
    pub base: &'a str,
    pub closes: &'a [u64],
    pub elsewhere: &'a [u64],
    pub reviews: &'a [(&'a str, &'a str)],
    pub fork: bool,
}

impl Default for Pr<'_> {
    fn default() -> Self {
        Pr {
            state: "OPEN",
            body: HILL_NONE,
            labels: &[],
            base: "main",
            closes: &[7],
            elsewhere: &[],
            reviews: &[],
            fork: false,
        }
    }
}

pub fn pr_json(pr: &Pr, state: &str) -> String {
    let issue = |repository: &str, number: &u64| {
        format!(
            "{{\"number\":{number},\"url\":\"https://github.com/{repository}/issues/{number}\"}}"
        )
    };
    let here = pr.closes.iter().map(|number| issue("o/r", number));
    let there = pr.elsewhere.iter().map(|number| issue("x/y", number));
    let closes: Vec<String> = here.chain(there).collect();
    let reviews: Vec<String> = pr
        .reviews
        .iter()
        .map(|(author, state)| {
            format!(
                "{{\"author\":{{\"login\":{}}},\"state\":{}}}",
                quoted(author),
                quoted(state)
            )
        })
        .collect();
    format!(
        "{{\"number\":9,\"state\":{},\"url\":\"https://github.com/o/r/pull/9\",\"isCrossRepository\":{},\"headRefName\":{},\"baseRefName\":{},\"body\":{},\"labels\":{},\"closingIssuesReferences\":[{}],\"reviews\":[{}]}}\n",
        quoted(state),
        pr.fork,
        quoted(BRANCH),
        quoted(pr.base),
        quoted(pr.body),
        labels_json(pr.labels),
        closes.join(","),
        reviews.join(",")
    )
}

/// Where these tests keep their repositories, variants, and tools. Each test
/// deletes its own directory first, which a run of the tests through `xtask`
/// can do, because it holds its target directory alone.
pub fn tmp() -> &'static Path {
    Path::new(env!("CARGO_TARGET_TMPDIR"))
}

/// Where a variant of this xtask is built. Each program of these tests builds
/// its own, because the programs can run at once.
fn variant_directory(name: &str) -> PathBuf {
    tmp()
        .join("variants")
        .join(env!("CARGO_CRATE_NAME"))
        .join(name)
}

fn variant_binary(name: &str) -> PathBuf {
    variant_directory(name).join("target/debug/xtask")
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// This xtask with one edit, built once per run of a program of these tests.
/// It judges a PR differently from the xtask that `main` holds in a test.
fn variant(name: &str, file: &str, from: &str, to: &str) -> PathBuf {
    let directory = variant_directory(name);
    if directory.exists() {
        fs::remove_dir_all(&directory).unwrap();
    }
    let xtask = directory.join("xtask");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    copy_tree(&root.join("xtask/src"), &xtask.join("src"));
    // The binary holds a script from there.
    copy_tree(
        &root.join("harness/sandbox"),
        &directory.join("harness/sandbox"),
    );
    let manifest = xtask.join("Cargo.toml");
    fs::write(
        &manifest,
        "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    let source = xtask.join("src").join(file);
    let text = fs::read_to_string(&source).unwrap();
    assert_eq!(text.matches(from).count(), 1, "{file}: {from}");
    fs::write(&source, text.replace(from, to)).unwrap();
    let output = Command::new("cargo")
        .env("PATH", common::path(&[]))
        .env("CARGO_HOME", common::cargo_home())
        .args(["build", "--quiet", "--manifest-path"])
        .arg(&manifest)
        .arg("--target-dir")
        .arg(directory.join("target"))
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let binary = variant_binary(name);
    assert!(binary.is_file(), "{}", binary.display());
    binary
}

/// An xtask that lets a change to `.github/` through.
pub fn unprotected() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| {
        variant(
            "unprotected",
            "waits.rs",
            "const WORKFLOWS: &str = \".github/\";",
            "const WORKFLOWS: &str = \".nothing/\";",
        )
    })
}

/// An xtask whose `prove` first takes the activity lock alone, as a bench does
/// to measure. Then it says that its bench waits for the lock, writes the file
/// that `LIED` names, keeps the lock for two minutes, and fails. Its lie comes
/// before any other work, so no work of its own counts against the timeout
/// before it.
pub fn lying() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| {
        variant(
            "lying",
            "merge.rs",
            "    let tree = workspace::root()?;\n    let gh = Gh::new(&tree);\n",
            "    let tree = workspace::root()?;\n    let _measuring = lock::bench(&tree)?.measuring()?;\n    tell_main(WAITING)?;\n    let _ = std::fs::write(std::env::var_os(\"LIED\").unwrap_or_default(), \"\");\n    std::thread::sleep(std::time::Duration::from_secs(120));\n    std::process::exit(1);\n    let gh = Gh::new(&tree);\n",
        )
    })
}

/// An xtask whose journey runner fails every step that passes.
pub fn failing() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| {
        variant(
            "failing",
            "journey.rs",
            "Ok(status.success())",
            "Ok(!status.success())",
        )
    })
}

pub struct Repo {
    pub root: PathBuf,
    origin: PathBuf,
    pub bin: PathBuf,
    pub temp: PathBuf,
}

impl Repo {
    /// `main` holds a base record with no proven promises and one passing
    /// step. Branch `7-x` adds a file that the journey reads, so its proof
    /// walks the journey, and is pushed and checked out.
    pub fn new(name: &str) -> Repo {
        let base = record(0, 1, "");
        Repo::with(
            name,
            &[("harness/ledger/3.toml", base.as_str())],
            &[(JOURNEY_READS, "x\n")],
        )
    }

    pub fn with(name: &str, on_main: &[(&str, &str)], on_branch: &[(&str, &str)]) -> Repo {
        let parent = tmp().join("merge").join(name);
        if parent.exists() {
            fs::remove_dir_all(&parent).unwrap();
        }
        let repo = Repo {
            root: parent.join("repo"),
            origin: parent.join("origin.git"),
            bin: parent.join("bin"),
            temp: parent.join("tmp"),
        };
        fs::create_dir_all(&repo.root).unwrap();
        fs::create_dir_all(&repo.bin).unwrap();
        fs::create_dir_all(&repo.temp).unwrap();
        repo.write_tools();
        repo.set_pr(&Pr::default());
        repo.set_issue(&["auto:merge"]);
        let demo = common::manifest("demo");
        let files = [
            ("SPEC.md", SPEC),
            ("crates/demo/Cargo.toml", demo.as_str()),
            ("crates/demo/src/lib.rs", NO_CHECK),
            ("harness/budgets.toml", BUDGETS),
            ("harness/journey.toml", JOURNEY),
            ("harness/journey/one.sh", "#!/bin/sh\nexit 0\n"),
        ];
        common::workspace(&repo.root, FAST, files.iter().chain(on_main));
        let origin = repo.origin.display().to_string();
        let output = repo
            .command("git")
            .args(["init", "-q", "--bare", "-b", "main", &origin])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["remote", "add", "origin", &origin]);
        repo.commit();
        repo.git(&["push", "-q", "origin", "main"]);
        repo.git(&["checkout", "-q", "-b", BRANCH]);
        for (path, content) in on_branch {
            repo.write(path, content);
        }
        repo.commit();
        repo.git(&["push", "-q", "origin", BRANCH]);
        fs::write(repo.bin.join("calls"), "").unwrap();
        repo
    }
    /// Holds a lock in the repository's lock directory, as another run would.
    pub fn hold(&self, name: &str) -> fs::File {
        common::hold(&self.root, name)
    }

    pub fn set_pr(&self, pr: &Pr) {
        self.write_pr("pr", pr, BRANCH);
    }

    /// What the fake `gh pr view` says of a PR, in `name.json`, and once it
    /// has merged, in `name-merged.json`.
    fn write_pr(&self, name: &str, pr: &Pr, branch: &str) {
        for (state, merged) in [(pr.state, ""), ("MERGED", "-merged")] {
            let json = pr_json(pr, state).replace(BRANCH, branch);
            fs::write(self.bin.join(format!("{name}{merged}.json")), json).unwrap();
        }
    }

    pub fn set_next_pr(&self, pr: &Pr) {
        fs::write(self.bin.join("pr-next.json"), pr_json(pr, pr.state)).unwrap();
    }

    pub fn set_issue(&self, labels: &[&str]) {
        self.write_issue("issue", 7, labels, None);
    }

    /// An issue that `thread` claimed, with a lease that ends at `lease`.
    pub fn set_held_issue(&self, labels: &[&str], thread: &str, lease: &str) {
        self.write_issue("issue", 7, labels, Some((thread, lease)));
    }

    /// Issue `number`, which the fake `gh` gives for that number in place of
    /// issue 7, claimed by `thread` with a lease that lasts, if one is given.
    pub fn set_issue_of(&self, number: u64, labels: &[&str], thread: Option<&str>) {
        let claim = thread.map(|thread| (thread, LIVE));
        self.write_issue(&format!("issue-{number}"), number, labels, claim);
    }

    /// What the fake `gh issue view` says, in `name.json`.
    fn write_issue(&self, name: &str, number: u64, labels: &[&str], claim: Option<(&str, &str)>) {
        let comments = claim.map_or_else(String::new, |(thread, lease)| {
            let body = format!(
                "<!-- status -->\n**State:** working\n**Thread:** {thread}\n**Branch:** `7-x`\n**Lease until:** {lease}\n"
            );
            format!(
                "{{\"url\":\"https://github.com/o/r/issues/{number}#issuecomment-40\",\"author\":{{\"login\":\"o\"}},\"body\":{}}}",
                quoted(&body)
            )
        });
        fs::write(
            self.bin.join(format!("{name}.json")),
            format!(
                "{{\"number\":{number},\"state\":\"OPEN\",\"body\":\"\",\"labels\":{},\"comments\":[{comments}],\"subIssuesSummary\":{{\"total\":0}}}}\n",
                labels_json(labels)
            ),
        )
        .unwrap();
    }

    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.root)
            .env("PATH", common::path(&[&self.bin]))
            .env("TMPDIR", &self.temp)
            .env("CARGO_HOME", common::cargo_home())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("XTASK_ACTIVITY_HELD")
            // No ceiling that this machine's other work reaches counts here.
            .env("XTASK_CGROUPS", "/nonexistent")
            // As a merge that a merge's own tests start inherits it, so that
            // the merge's supervisor stays in the test's session.
            .env(
                "XTASK_MERGE_WORKER_OF",
                std::os::unix::process::parent_id().to_string(),
            );
        // The gate runs these tests inside a GitHub Actions run, whose page a
        // status would otherwise link to.
        for name in [
            "GITHUB_ACTIONS",
            "GITHUB_SERVER_URL",
            "GITHUB_REPOSITORY",
            "GITHUB_RUN_ID",
            "GITHUB_STEP_SUMMARY",
        ] {
            command.env_remove(name);
        }
        command
    }

    /// What `command` wrote, as `Command::output` gives it. A command that
    /// runs for `HUNG` is killed, and fails the test.
    #[track_caller]
    pub fn output(&self, command: &mut Command) -> Output {
        self.ended(piped(command))
    }

    /// How `child` ended, with what it piped, as `Child::wait_with_output`
    /// gives it. A child that runs for `HUNG` more is killed, and fails the
    /// test.
    #[track_caller]
    pub fn ended(&self, child: Child) -> Output {
        let started = Instant::now();
        match ended_unless(child, || started.elapsed() > HUNG) {
            Ok(output) => output,
            Err(output) => panic!(
                "killed after {HUNG:?}, because it, or what holds its output, hung\nstdout: {}\nstderr: {}\ncalls:\n{}",
                stdout(&output),
                stderr(&output),
                self.calls()
            ),
        }
    }

    pub fn write(&self, path: &str, content: &str) {
        common::write(&self.root, path, content);
    }

    #[track_caller]
    pub fn git(&self, args: &[&str]) -> String {
        let output = self.command("git").args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        stdout(&output)
    }

    pub fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", "change"]);
    }

    pub fn change_branch(&self, path: &str, content: &str) {
        self.write(path, content);
        self.commit();
        self.git(&["push", "-q", "origin", BRANCH]);
        self.forget_calls();
    }

    pub fn forget_calls(&self) {
        fs::write(self.bin.join("calls"), "").unwrap();
    }

    pub fn advance_main(&self, path: &str, content: &str) {
        self.change_other("main", path, content);
        self.forget_calls();
    }

    pub fn origin(&self, args: &[&str]) -> String {
        let directory = self.origin.display().to_string();
        let output = self
            .command(real("git"))
            .args(["--git-dir", &directory])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        stdout(&output).trim().to_string()
    }

    /// PR 9's head, as [`Repo::head_of`] gives it.
    pub fn head(&self) -> String {
        self.head_of(BRANCH)
    }

    /// The tree of `commit` on the origin.
    pub fn tree(&self, commit: &str) -> String {
        self.origin(&["rev-parse", &format!("{commit}^{{tree}}")])
    }

    /// A shell command that moves a ref on the origin.
    pub fn update_ref(&self, name: &str, value: &str) -> String {
        format!(
            "'{}' --git-dir '{}' update-ref {name} {value}",
            real("git"),
            self.origin.display()
        )
    }

    /// The branch's commits, at the head that was squash-merged.
    pub fn commits_merged(&self) -> usize {
        let merged = fs::read_to_string(self.bin.join("merged")).unwrap();
        self.origin(&[
            "rev-list",
            "--count",
            &format!("refs/heads/main..{}", merged.trim()),
        ])
        .parse()
        .unwrap()
    }

    pub fn commits_on_branch(&self) -> usize {
        let range = format!("refs/heads/main..{}", self.head());
        self.origin(&["rev-list", "--count", &range])
            .parse()
            .unwrap()
    }

    pub fn calls(&self) -> String {
        fs::read_to_string(self.bin.join("calls")).unwrap_or_default()
    }

    pub fn xtask(&self, args: &[&str]) -> Output {
        self.output(self.command(env!("CARGO_BIN_EXE_xtask")).args(args))
    }

    pub fn merge(&self) -> Output {
        self.xtask(&["merge", "9"])
    }

    pub fn prepare(&self) -> Output {
        self.xtask(&["prepare", "9"])
    }

    /// `prepare` as a worker runs it, with the thread that holds the issue.
    pub fn prepare_held(&self) -> Output {
        self.set_held_issue(&[], HOLDER, LIVE);
        self.xtask(&["prepare", "9", "--thread", HOLDER])
    }

    pub fn land(&self) -> Output {
        self.xtask(&["land", "9"])
    }

    /// Where `land` runs from: a checkout of the newest `main`.
    pub fn on_main(self) -> Repo {
        self.git(&["checkout", "-q", "main"]);
        self.forget_calls();
        self
    }

    pub fn land_running(&self, on: &str, command: &str) -> Output {
        self.output(
            self.command(env!("CARGO_BIN_EXE_xtask"))
                .args(["land", "9"])
                .env("RUN_ON", on)
                .env("RUN_COMMAND", command),
        )
    }

    /// The comments `prepare` posted on the PR, each ending in a blank line.
    pub fn pr_comments(&self) -> String {
        fs::read_to_string(self.bin.join("pr-comments")).unwrap_or_default()
    }

    /// The body that `gh pr edit` last gave PR `number`, if it ran.
    pub fn edited_body(&self, number: u64) -> Option<String> {
        fs::read_to_string(self.bin.join(format!("pr-body-{number}"))).ok()
    }

    /// What merges have left in the temporary directory.
    pub fn merge_trees(&self) -> Vec<String> {
        fs::read_dir(&self.temp)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("xtask-merge"))
            .collect()
    }

    /// The name of PR `number`'s tree, which the merge named by repository
    /// as it named where it builds the xtask of `main`.
    pub fn merge_tree(&self, number: u64) -> String {
        let checks = fs::read_dir(&self.temp)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .find(|name| name.starts_with("xtask-checks-"))
            .unwrap();
        checks.replace("-checks-", "-merge-") + &format!("-{number}")
    }

    pub fn merge_running(&self, on: &str, command: &str) -> Output {
        self.output(
            self.command(env!("CARGO_BIN_EXE_xtask"))
                .args(["merge", "9"])
                .env("RUN_ON", on)
                .env("RUN_COMMAND", command),
        )
    }

    pub fn merge_killed(&self, on: &str, when: &str) -> Output {
        self.output(
            self.command(env!("CARGO_BIN_EXE_xtask"))
                .args(["merge", "9"])
                .env("KILL_ON", on)
                .env("KILL_WHEN", when),
        )
    }

    /// A branch for another PR, cut from `main`. `pr` is what `gh pr view` says.
    pub fn other_pr(&self, number: u64, branch: &str, pr: &Pr) {
        self.other_pr_with(number, branch, pr, &[(&format!("{branch}.txt"), "x\n")]);
    }

    /// The same, for a branch that writes `files`.
    pub fn other_pr_with(&self, number: u64, branch: &str, pr: &Pr, files: &[(&str, &str)]) {
        self.git(&["checkout", "-q", "main"]);
        self.git(&["checkout", "-q", "-b", branch]);
        for (path, content) in files {
            self.write(path, content);
        }
        self.commit();
        self.git(&["push", "-q", "origin", branch]);
        self.git(&["checkout", "-q", BRANCH]);
        self.write_pr(&format!("pr-{number}"), pr, branch);
        fs::write(self.bin.join(format!("branch-{number}")), branch).unwrap();
    }

    /// Pushes a commit to `branch`, as `main` or another PR's, that writes
    /// `path`, and checks out the PR's branch again.
    pub fn change_other(&self, branch: &str, path: &str, content: &str) {
        self.git(&["checkout", "-q", branch]);
        self.write(path, content);
        self.commit();
        self.git(&["push", "-q", "origin", branch]);
        self.git(&["checkout", "-q", BRANCH]);
    }

    /// What the fake `gh` does with the squash of PR 9 at `head`, which
    /// `merge` asks for, as a merge button does.
    pub fn squash_at(&self, head: &str) -> Output {
        self.merge_at(head, &["--squash"])
    }

    /// [`Repo::squash_at`], with the flags in `method` in place of `--squash`.
    pub fn merge_at(&self, head: &str, method: &[&str]) -> Output {
        self.output(
            self.command(self.bin.join("gh"))
                .args(["pr", "merge", "9", "-R", "o/r"])
                .args(method)
                .args(["--delete-branch", "--match-head-commit", head]),
        )
    }

    /// The head of the PR whose branch is `branch`. Once a merge has deleted
    /// the branch, it is the head that GitHub keeps.
    pub fn head_of(&self, branch: &str) -> String {
        let name = format!("refs/heads/{branch}");
        let head = self.origin(&["for-each-ref", "--format=%(objectname)", &name]);
        if !head.is_empty() {
            return head;
        }
        let kept = fs::read_to_string(self.bin.join(format!("head-{branch}")));
        kept.expect(&name).trim().to_string()
    }
}

#[track_caller]
pub fn assert_merged(repo: &Repo, output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
    assert!(repo.bin.join("merged").exists(), "gh pr merge never ran");
}

/// Asserts that `command` printed the error of the `gh pr merge` that failed
/// after it merged PR `number`, as `merge-fails-late` makes it.
#[track_caller]
pub fn assert_says_late_failure(output: &Output, command: &str, number: u64) {
    let said = stderr(output);
    let start = format!("{command}: PR {number} merged, but `gh pr merge {number} ");
    assert!(
        said.lines()
            .any(|line| line.starts_with(&start) && line.ends_with("failed: no branch to delete")),
        "{said}"
    );
}

#[track_caller]
pub fn assert_prepared(repo: &Repo, output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
    assert_left_prepared(repo);
}

/// The record is pushed and green, and nothing was squashed.
#[track_caller]
pub fn assert_left_prepared(repo: &Repo) {
    let head = repo.head();
    assert_eq!(
        repo.origin(&["diff-tree", "--no-commit-id", "--name-only", "-r", &head]),
        "harness/ledger/7.toml"
    );
    let calls = repo.calls();
    assert!(
        calls.contains(&format!(
            "gh api -X POST repos/{{owner}}/{{repo}}/statuses/{head} -f state=success -f context=xtask/gate"
        )),
        "{calls}"
    );
    assert!(!calls.contains("gh pr merge"), "{calls}");
    assert!(!repo.bin.join("merged").exists());
}

#[track_caller]
pub fn assert_refused(repo: &Repo, output: &Output, message: &str) {
    assert_eq!(output.status.code(), Some(1), "{}", stdout(output));
    assert!(stderr(output).contains(message), "{}", stderr(output));
    assert!(!repo.calls().contains("gh pr merge"), "{}", repo.calls());
    assert!(!repo.calls().contains("git push"), "{}", repo.calls());
}

/// The digest of each layer that the fake `gh` says a release holds, and of
/// each for an arm64 guest.
pub const LAYER_DIGEST: &str = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1";
pub const ARM64_DIGEST: &str = "a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6";

/// When the fake `gh` says auto-merge was armed, unless the PR's `armed-`
/// file names a time. It comes before every comment the fake posts.
const ARMED_AT: &str = "2026-01-01T00:00:00Z";

/// The day of the fake's clock, whose minutes count the times it posts.
const CLOCK: &str = "2026-01-02";

impl Repo {
    /// The next minute of the fake's clock, as `post_comment` takes it.
    pub fn tick(&self) -> String {
        let clock = self.bin.join("clock");
        let tick =
            fs::read_to_string(&clock).map_or(0, |text| text.trim().parse::<u32>().unwrap()) + 1;
        fs::write(&clock, format!("{tick}\n")).unwrap();
        format!("{CLOCK}T{:02}:{:02}:00Z", tick / 60, tick % 60)
    }

    /// Wrappers for `git`, `cargo`, and `systemd-run`, and the fake `gh`. Each
    /// one except `systemd-run` logs its call.
    /// `KILL_ON` kills `xtask` at the first call containing it, and
    /// `KILL_WHEN` says whether before or after doing the call. `HANG_ON` makes
    /// a matching call sleep for `HANG_FOR` seconds, or 3, in place of the
    /// call. With `HANG_UNTIL`, which needs `HANG_FROM`, it sleeps until that
    /// many seconds after the newest call matching `HANG_FROM` started, in
    /// whole seconds. `RUN_ON` runs `RUN_COMMAND` just before the first
    /// matching call, even one that then hangs. `PAUSE_ON` makes each matching
    /// call that shares the merge's pipe to its supervisor write `w` to it,
    /// which would pause the timeout. The fake `gh` keeps the newest state
    /// posted on each commit, and gives it back when asked for that commit's
    /// status. It posts a comment with `post_comment`, at the next minute of
    /// `clock`, and keeps the body that `gh pr edit` gives a PR. It merges a
    /// PR as `squash` says, and a PR whose branch is gone has the head that
    /// the branch's `head-` file names, as GitHub keeps it. It says of a PR
    /// with no `pr-` file of its own what it says of PR 9. Each workflow run
    /// that it lists has passed, and each release holds a layer whose digest
    /// is `LAYER_DIGEST`, or `ARM64_DIGEST`. `STAND_IN_PROOF` stands in for the
    /// proof's cargo work, and for the scopes its tests run in, as the comments
    /// of `STAND_IN_PROOF` and `STAND_IN_SCOPE` say.
    fn write_tools(&self) {
        let bin = self.bin.display();
        let git = real("git");
        let origin = self.origin.display();
        let prelude = format!(
            r#"#!/bin/sh
call="$(basename "$0") $*"
echo "$call" >> '{bin}/calls'
post_comment() {{
  body="$(cat; echo .)"; body="${{body%.}}"
  printf '%s\n' "$body" >> '{bin}/pr-comments'
  tick=$(( $(cat '{bin}/clock' 2>/dev/null || echo 0) + 1 )); echo "$tick" > '{bin}/clock'
  at=$(printf '{CLOCK}T%02d:%02d:00Z' $((tick / 60)) $((tick % 60)))
  printf '%s' "$body" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' |
    awk -v at="$at" 'BEGIN {{ printf "[\"o\",\"%s\",\"%s\",\"", at, at }} {{ printf "%s\\n", $0 }} END {{ print "\"]" }}' >> '{bin}/pr-acceptances'
}}
# Sets `branch` to PR $1's branch, and `head` to its head on the origin, or
# to nothing once the branch is gone.
find_head() {{
  branch=$(cat "{bin}/branch-$1" 2>/dev/null || echo '{BRANCH}')
  head=$('{git}' --git-dir '{origin}' rev-parse -q --verify "refs/heads/$branch")
}}
# Merges PR $1 as GitHub does under the ruleset on `main`, with the flags of
# `gh pr merge` after it. It refuses any method but `--squash`, and a head
# that isn't the one `--match-head-commit` names, that is behind `main`, or
# whose newest `xtask/gate` isn't green. Otherwise it puts one commit on
# `main`, with the head's tree, and the PR is merged from then on. A
# `RUN_COMMAND` can set `accepted` to what runs just before that commit.
# It keeps the head in the branch's `head-` file, and deletes the branch when
# asked, unless `merge-fails-late` fails it first.
squash() {{
  number=$1; shift; method=; expected=; delete=
  while [ $# -gt 0 ]; do
    case "$1" in --squash) method=1 ;; --match-head-commit) expected=$2 ;; --delete-branch) delete=1 ;; esac
    shift
  done
  if [ -z "$method" ]; then echo 'only `--squash` can merge into this base branch' >&2; return 1; fi
  find_head "$number"
  main=$('{git}' --git-dir '{origin}' rev-parse refs/heads/main)
  if [ -n "$expected" ] && [ "$head" != "$expected" ]; then
    echo 'GraphQL: Head branch was modified. Review and try the merge again. (mergePullRequest)' >&2
    return 1
  fi
  if ! '{git}' --git-dir '{origin}' merge-base --is-ancestor "$main" "$head"; then
    echo "X Pull request o/r#$number is not mergeable: the head branch is not up to date with the base branch." >&2
    return 1
  fi
  if ! grep -qs '"state":"success"' "{bin}/status-$head"; then
    echo "X Pull request o/r#$number is not mergeable: the base branch policy prohibits the merge." >&2
    return 1
  fi
  eval "$accepted"
  squashed=$('{git}' --git-dir '{origin}' commit-tree -p "$main" -m "Squash PR $number" "$head^{{tree}}") &&
    '{git}' --git-dir '{origin}' update-ref refs/heads/main "$squashed" "$main" || return 1
  echo merged >> '{bin}/merges'; echo "$head" > "{bin}/head-$branch"; : > "{bin}/merged-$number"
  if [ "$number" = 9 ]; then echo "$head" > '{bin}/merged'; fi
  if [ -f '{bin}/merge-fails-late' ]; then echo 'no branch to delete' >&2; return 1; fi
  if [ -n "$delete" ]; then '{git}' --git-dir '{origin}' update-ref -d "refs/heads/$branch" "$head"; fi
}}
maybe_kill() {{
  if [ -n "$KILL_ON" ] && [ ! -f '{bin}/killed' ] && [ "$KILL_WHEN" = "$1" ]; then
    case "$call" in *"$KILL_ON"*) : > '{bin}/killed'; kill -9 "$PPID"; exit 9 ;; esac
  fi
}}
if [ -n "$RUN_ON" ] && [ ! -f '{bin}/ran' ]; then
  case "$call" in *"$RUN_ON"*) : > '{bin}/ran'; eval "$RUN_COMMAND" ;; esac
fi
if [ -n "$PAUSE_ON" ] && [ -p /dev/fd/0 ]; then
  case "$call" in *"$PAUSE_ON"*) echo "$call" >> '{bin}/paused'; printf w >&0 ;; esac
fi
if [ -n "$HANG_FROM" ]; then
  case "$call" in *"$HANG_FROM"*) date +%s > '{bin}/from' ;; esac
fi
if [ -n "$HANG_ON" ]; then
  case "$call" in *"$HANG_ON"*)
    : > '{bin}/hung'
    if [ -n "$HANG_UNTIL" ]; then
      left=$(( $(cat '{bin}/from') + HANG_UNTIL - $(date +%s) ))
      exec sleep $(( left > 0 ? left : 0 ))
    fi
    exec sleep "${{HANG_FOR:-3}}" ;;
  esac
fi
maybe_kill before
"#
        );
        for tool in ["git", "cargo"] {
            let (path, built) = if tool == "cargo" {
                let cargo = common::toolchain().join("cargo");
                let stand_ins = format!("{}{STAND_IN_PROOF}", stand_in_build());
                (cargo.display().to_string(), stand_ins)
            } else {
                (real(tool), String::new())
            };
            let script =
                format!("{prelude}{built}'{path}' \"$@\"\ncode=$?\nmaybe_kill after\nexit $code\n");
            let file = self.bin.join(tool);
            common::write_tool(&file, &script);
        }
        let gh = format!(
            r#"{prelude}case "$1 $2" in
  "repo view") echo '{{"nameWithOwner":"o/r","owner":{{"login":"o"}}}}' ;;
  "pr view") case "$*" in
    *autoMergeRequest*) if [ -f "{bin}/merged-$3" ]; then state=MERGED
      elif [ -f "{bin}/closed-$3" ]; then state=CLOSED; else state=OPEN; fi
      if [ -f "{bin}/armed-$3" ] && [ ! -f "{bin}/disarmed-$3" ]; then at=$(cat "{bin}/armed-$3")
        auto='{{"mergeMethod":"SQUASH","enabledAt":"'"${{at:-{ARMED_AT}}}"'"}}'; else auto=null; fi
      find_head "$3"; [ -n "$head" ] || head=$(cat "{bin}/head-$branch")
      printf '{{"state":"%s","headRefOid":"%s","autoMergeRequest":%s}}\n' "$state" "$head" "$auto" ;;
    *) if [ -f "{bin}/pr-$3.json" ]; then n=$3; pr="{bin}/pr-$3"; else n=9; pr='{bin}/pr'; fi
      if [ -f "{bin}/merged-$n" ]; then pr="$pr-merged"; fi
      cat "$pr.json" ;;
  esac ;;
  "pr list") if [ -f '{bin}/prs.json' ]; then cat '{bin}/prs.json'; else echo '[]'; fi ;;
  "issue list") cat '{bin}/issues.json' ;;
  "pr edit") cat > "{bin}/pr-body-$3" ;;
  "pr comment") if [ -f '{bin}/comment-fails' ]; then echo 'gh: no comment (HTTP 403)' >&2; exit 1; fi
    post_comment; echo 'https://github.com/o/r/pull/9#issuecomment-5' ;;
  "pr merge") case "$*" in *--disable-auto*) : > "{bin}/disarmed-$3"; exit 0 ;; esac
    if [ -f '{bin}/merge-fails' ]; then echo 'no merge' >&2; exit 1; fi
    if [ -f "{bin}/merge-fails-once-$3" ]; then why=$(cat "{bin}/merge-fails-once-$3"); rm "{bin}/merge-fails-once-$3"; echo "${{why:-no merge}}" >&2; exit 1; fi
    shift 2; squash "$@" ;;
  "issue view") if [ -f "{bin}/issue-$3.json" ]; then cat "{bin}/issue-$3.json"; else cat '{bin}/issue.json'; fi ;;
  "api -X") case "$4" in */labels*) n="${{4%/labels*}}"; n="${{n##*/}}"
      if [ -f "{bin}/refuse-label-$n" ]; then echo 'gh: Resource not accessible by integration (HTTP 403)' >&2; exit 1; fi
      exit 0 ;;
      */issues/comments/*) cat > "{bin}/comment-${{4##*/}}"; exit 0 ;;
      */issues/*) if [ -f "{bin}/refuse-close-${{4##*/}}" ]; then echo 'gh: Resource not accessible by integration (HTTP 403)' >&2; exit 1; fi
      exit 0 ;; esac
    if [ -f '{bin}/status-fails' ]; then echo 'no status' >&2; exit 1; fi
    if [ -f '{bin}/pending-fails' ] && [ "$6" = state=pending ]; then echo 'no pending' >&2; exit 1; fi
    printf '{{"statuses":[{{"context":"xtask/gate","state":"%s","description":"%s"}}]}}\n' "${{6#state=}}" "${{10#description=}}" > "{bin}/status-${{4##*/}}" ;;
  "api repos/"*/actions/runs*) echo '{{"workflow_runs":[{{"status":"completed","conclusion":"success","html_url":"https://github.com/o/r-guest/actions/runs/1"}}]}}' ;;
  "api repos/"*/releases/tags/*-arm64-*) echo '{{"assets":[{{"name":"compositor.erofs","digest":"sha256:{ARM64_DIGEST}"}}]}}' ;;
  "api repos/"*/releases/tags/*) echo '{{"assets":[{{"name":"compositor.erofs","digest":"sha256:{LAYER_DIGEST}"}}]}}' ;;
  "api repos/"*/comments) case "$*" in *@json*) cat '{bin}/pr-acceptances' ;; *) cat '{bin}/pr-comments' ;; esac 2>/dev/null
    exit 0 ;;
  "api repos/"*/issues/*) if [ -f "{bin}/api-issue-${{2##*/}}.json" ]; then cat "{bin}/api-issue-${{2##*/}}.json"
    else echo 'gh: Not Found (HTTP 404)' >&2; exit 1; fi ;;
  "api repos/"*) if [ -f '{bin}/status-read-fails' ]; then echo 'no status to read' >&2; exit 1; fi
    posted="${{2#*/commits/}}"; posted="{bin}/status-${{posted%/status}}"
    if [ -f "$posted" ]; then cat "$posted"; else echo '{{"statuses":[]}}'; fi ;;
  *) echo "unexpected gh call: $*" >&2; exit 3 ;;
esac
code=$?
maybe_kill after
exit $code
"#
        );
        let file = self.bin.join("gh");
        common::write_tool(&file, &gh);
        let scope = format!(
            "#!/bin/sh\n{STAND_IN_SCOPE}exec '{}' \"$@\"\n",
            real("systemd-run")
        );
        common::write_tool(&self.bin.join("systemd-run"), &scope);
    }
}

/// The fixture has no xtask to build, so a merge that builds one in a tree
/// gets the test's own binary, or the variant that a marker in the tree names.
fn stand_in_build() -> String {
    format!(
        r#"if [ "$1 $2 $3 $4 $5" = "build --quiet --package xtask --target-dir" ]; then
  built='{own}'
  if grep -qs 'variant: unprotected' xtask/src/merge.rs; then built='{unprotected}'; fi
  if grep -qs 'variant: failing' xtask/src/journey.rs; then built='{failing}'; fi
  if grep -qs 'variant: lying' xtask/src/bench.rs; then built='{lying}'; fi
  mkdir -p "$6/debug" && rm -f "$6/debug/xtask" && cp "$built" "$6/debug/xtask"
  code=$?
  maybe_kill after
  exit $code
fi
"#,
        own = env!("CARGO_BIN_EXE_xtask"),
        unprotected = variant_binary("unprotected").display(),
        failing = variant_binary("failing").display(),
        lying = variant_binary("lying").display(),
    )
}

/// With `STAND_IN_PROOF` set, the proof's format check, lint, and tests pass
/// at once, and each release build leaves a program that exits 0. A test that
/// isn't about what cargo does sets it, so that its proof's work takes about
/// 2 seconds, where the real commands take up to 40 on a loaded machine.
/// The check of the compositor's pin, in `erofs`, still runs, because a merge
/// reads what it says.
const STAND_IN_PROOF: &str = r#"if [ -n "$STAND_IN_PROOF" ] && [ "$3" != erofs ]; then
  case "$1 $2" in
    "fmt --all" | "clippy --workspace" | "test --package") maybe_kill after; exit 0 ;;
    "build --release")
      while [ $# -gt 0 ]; do
        case "$1" in --package) package=$2 ;; --target) target=$2 ;; --target-dir) dir=$2 ;; esac
        shift
      done
      built="$dir/$target/release/$package"
      mkdir -p "${built%/*}" && printf '#!/bin/sh\nexit 0\n' > "$built" && chmod +x "$built"
      code=$?
      maybe_kill after
      exit $code ;;
  esac
fi
"#;

/// With `STAND_IN_PROOF` set, `systemd-run` starts the proof's tests as plain
/// children, in no scope. A busy machine can stall the user manager for
/// seconds at a time, and each of the scopes that a proof's tests start waits
/// for it, which once took 37 seconds of a stand-in proof. It logs no call,
/// because the `cargo` call that it starts logs its own.
const STAND_IN_SCOPE: &str = r#"if [ -n "$STAND_IN_PROOF" ]; then
  while [ "$1" != -- ]; do shift; done
  shift
  exec "$@"
fi
"#;

/// Each status that was posted, in order: its commit, and then its state and
/// description as `failure Failed: format`.
pub fn posts(repo: &Repo) -> Vec<(String, String)> {
    let prefix = "gh api -X POST repos/{owner}/{repo}/statuses/";
    repo.calls()
        .lines()
        .filter_map(|line| line.strip_prefix(prefix))
        .map(|post| {
            let (commit, fields) = post.split_once(" -f state=").expect(post);
            let (state, rest) = fields.split_once(" -f context=xtask/gate").expect(post);
            let said = rest.strip_prefix(" -f description=").unwrap_or(rest);
            let said = said.split(" -f target_url=").next().unwrap();
            (commit.to_string(), format!("{state} {said}"))
        })
        .collect()
}

/// The call that removes `label` from issue or PR `number`.
pub fn unlabels(number: u64, label: &str) -> String {
    format!("gh api -X DELETE repos/{{owner}}/{{repo}}/issues/{number}/labels/{label}")
}

/// What the newest status says.
pub fn last_post(repo: &Repo) -> String {
    posts(repo).pop().expect("a status was posted").1
}

/// The branch's head, which nothing replaced, is red and says why.
#[track_caller]
pub fn assert_failure_posted(repo: &Repo, output: &Output, head: &str, why: &str) {
    assert_eq!(output.status.code(), Some(1), "{}", stdout(output));
    assert_eq!(
        posts(repo).pop().unwrap(),
        (head.to_string(), format!("failure {why}"))
    );
    assert_eq!(repo.head(), head);
    assert!(!repo.calls().contains("git push"), "{}", repo.calls());
    assert!(!repo.calls().contains("gh pr merge"), "{}", repo.calls());
}

pub fn with_base(name: &str, proven: u32, passing: u32) -> Repo {
    let base = record(proven, passing, "");
    Repo::with(
        name,
        &[("harness/ledger/3.toml", base.as_str())],
        &[(JOURNEY_READS, "x\n")],
    )
}

/// `xtask`, whose proof stands in for cargo's work, as `STAND_IN_PROOF` in
/// the tools says.
pub fn standing_in(repo: &Repo) -> Command {
    let mut command = repo.command(env!("CARGO_BIN_EXE_xtask"));
    command.env("STAND_IN_PROOF", "1");
    command
}

/// A cargo home for the `xtask` in `repo` alone. Other tests share
/// `common::cargo_home`, and their cargo can hold the package cache there
/// while the proof's `cargo metadata` and `cargo tree` wait for it.
pub fn own_cargo_home(repo: &Repo) -> PathBuf {
    repo.temp.join("cargo-home")
}

/// A command that a merge starts, and that outlives its parent: it ignores
/// hangups, and nothing waits for it. It writes its process id to `stray`.
/// It runs past the longest a test waits for the merge, `HUNG`, and past the
/// wait for it to stop, so a stray that the merge leaves running fails the
/// test, and doesn't end in time on its own.
pub fn stray(repo: &Repo) -> String {
    format!(
        "(trap '' HUP; exec sleep {}) </dev/null >/dev/null 2>&1 & echo $! > '{}/stray'",
        (HUNG + common::LIMIT).as_secs(),
        repo.bin.display()
    )
}

pub fn stray_pid(repo: &Repo) -> Option<String> {
    let text = fs::read_to_string(repo.bin.join("stray")).ok()?;
    text.ends_with('\n').then(|| text.trim().to_string())
}

/// A killed process needs a moment to die, so this waits for it. When the
/// wait fails, it kills the process. It never kills one that it saw stop,
/// since another process may have its id by then.
#[track_caller]
pub fn assert_stray_stopped(repo: &Repo) {
    let pid = stray_pid(repo).expect("the stray command never started");
    let why = format!("the stray command, process {pid}, kept running");
    let waited = std::panic::catch_unwind(|| common::wait_until(&why, || !common::running(&pid)));
    if let Err(failure) = waited {
        let _ = Command::new("kill").args(["-KILL", &pid]).status();
        std::panic::resume_unwind(failure);
    }
}

/// A repository whose `main` also holds `on_main`, and whose branch holds
/// `on_branch`.
pub fn changing(name: &str, on_main: &[(&str, &str)], on_branch: &[(&str, &str)]) -> Repo {
    let base = record(0, 1, "");
    let mut main = vec![("harness/ledger/3.toml", base.as_str())];
    main.extend_from_slice(on_main);
    Repo::with(name, &main, on_branch)
}

pub const TWO_GATE_TESTS: &str = "#[test]\nfn one() {}\n\n#[test]\nfn two() {}\n";

/// How many times a merge built an xtask.
pub fn builds(repo: &Repo) -> usize {
    repo.calls()
        .matches("cargo build --quiet --package xtask")
        .count()
}

/// How many proofs ran. Each runs the format check once.
pub fn proofs(repo: &Repo) -> usize {
    repo.calls().matches("cargo fmt --all").count()
}

/// What each commit on `main` after `before` says, as `Squash PR 9`.
pub fn squashed(repo: &Repo, before: &str) -> Vec<String> {
    let range = format!("{before}..refs/heads/main");
    let listed = repo.origin(&["log", "--reverse", "--format=%s", &range]);
    listed.lines().map(String::from).collect()
}

/// The record that the head of `branch` adds, for `issue`.
pub fn record_on(repo: &Repo, branch: &str, issue: u64) -> String {
    let head = repo.head_of(branch);
    let path = format!("harness/ledger/{issue}.toml");
    let added = repo.origin(&["diff-tree", "--no-commit-id", "--name-only", "-r", &head]);
    assert_eq!(
        added, path,
        "the head of {branch} adds more than its record"
    );
    repo.origin(&["show", &format!("{head}:{path}")])
}

/// `main` gains a commit that changes `path` from `before` to `after`, and adds
/// a ledger record and a repeated line. The branch undoes it, with a commit
/// message naming `claimed`, or that commit if there is none.
pub fn revert_of(
    name: &str,
    (path, before, after): (&str, &str, &str),
    claimed: Option<&str>,
) -> (Repo, String) {
    let repo = Repo::new(name);
    repo.git(&["checkout", "-q", "main"]);
    repo.write(path, before);
    repo.write("order.txt", "a\nb\n");
    repo.commit();
    repo.git(&["push", "-q", "origin", "main"]);
    let parent = repo.git(&["rev-parse", "HEAD"]).trim().to_string();
    repo.write(path, after);
    repo.write("order.txt", "b\na\nb\n");
    repo.write("harness/ledger/8.toml", &record(0, 1, ""));
    repo.commit();
    repo.git(&["push", "-q", "origin", "main"]);
    let added = repo.git(&["rev-parse", "HEAD"]).trim().to_string();
    repo.git(&["checkout", "-q", "-B", BRANCH, "main"]);
    repo.write(path, before);
    repo.write("order.txt", "a\nb\n");
    repo.git(&["add", "-A"]);
    let message = format!(
        "Undo it\n\nThis reverts commit {}.",
        claimed.unwrap_or(&added)
    );
    repo.git(&["commit", "-q", "-m", &message]);
    repo.git(&["push", "-q", "-f", "origin", BRANCH]);
    (repo, parent)
}

pub fn revert_of_a_check(name: &str, claimed: Option<&str>) -> (Repo, String) {
    revert_of(
        name,
        ("crates/demo/src/lib.rs", NO_CHECK, CHECK_ONE),
        claimed,
    )
}

/// Runs `xtask` with `first`, which pauses once it holds the slot, before it
/// runs the xtask of `main`, starts `merge 10` then, and lets `first` go on
/// once that merge says it waits for the slot. Gives back how each ended, and
/// what the merge said.
pub fn merge_ten_during(repo: &Repo, first: &[&str]) -> (Output, Output, Vec<String>) {
    let (first, mut then) = during(repo, first, &[&["merge", "10"]]);
    let second = then.remove(0);
    let heard = stderr(&second).lines().map(String::from).collect();
    (first, second, heard)
}

/// A hook's command that makes the file `paused`, then waits until the file
/// `go` exists. Bounded, so that a failed test leaves nothing waiting for good.
pub fn pause(paused: &Path, go: &Path) -> String {
    format!(
        ": > '{}'; n=0; until [ -f '{}' ] || [ $n -ge 600 ]; do sleep 0.1; n=$((n+1)); done",
        paused.display(),
        go.display()
    )
}

/// Runs `xtask` with `first`, which pauses once it holds the slot, as it reads
/// where `main` is to run its xtask. Starts each of `then` in turn, once the
/// one before it says that it waits for the slot, and lets `first` go on once
/// the last says so. Gives back how each ended.
pub fn during(repo: &Repo, first: &[&str], then: &[&[&str]]) -> (Output, Vec<Output>) {
    let xtask = || repo.command(env!("CARGO_BIN_EXE_xtask"));
    during_with(repo, &xtask, first, then, || {})
}

/// [`during`], with each run started from `xtask`, and with `meanwhile` run
/// once the last of `then` waits, before `first` goes on.
pub fn during_with(
    repo: &Repo,
    xtask: &dyn Fn() -> Command,
    first: &[&str],
    then: &[&[&str]],
    meanwhile: impl FnOnce(),
) -> (Output, Vec<Output>) {
    let building = repo.bin.join("building");
    let go = repo.bin.join("go");
    let first = xtask()
        .args(first)
        .env("RUN_ON", MAIN_UNDER_THE_SLOT)
        .env("RUN_COMMAND", pause(&building, &go))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    while !building.exists() {
        assert!(Instant::now() < deadline, "{}", repo.calls());
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
    let waiters: Vec<Waiter> = then
        .iter()
        .map(|args| Waiter::start_as(&mut xtask(), args, deadline))
        .collect();
    let mut pids = vec![first.id()];
    pids.extend(waiters.iter().map(|waiter| waiter.child.id()));
    let done = bounded(pids);
    meanwhile();
    fs::write(&go, "").unwrap();
    let first = repo.ended(first);
    let then = waiters.into_iter().map(|waiter| waiter.end(repo)).collect();
    let _ = done.send(());
    (first, then)
}

/// How a merge reads where `main` is, once it holds the slot. Only `main`'s
/// xtask reads it again, and only after its proof.
pub const MAIN_UNDER_THE_SLOT: &str = "git ls-remote origin refs/heads/main";

/// Kills `pids` unless the test sends on what this gives back within `HUNG`.
/// A test that panics drops it, which kills them at once, so that a panic
/// while one waits leaves none of the others running.
pub fn bounded(pids: Vec<u32>) -> mpsc::Sender<()> {
    let (done, ended) = mpsc::channel::<()>();
    thread::spawn(move || {
        if ended.recv_timeout(HUNG).is_err() {
            for pid in pids {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .status();
            }
        }
    });
    done
}

/// A run of `xtask` that has said it waits, as for the merge slot.
pub struct Waiter {
    pub child: std::process::Child,
    heard: Vec<String>,
    lines: mpsc::Receiver<String>,
}

impl Waiter {
    /// Starts `args`, a command and a PR, and returns once it says that it
    /// waits for the slot.
    #[track_caller]
    pub fn start(repo: &Repo, args: &[&str], deadline: Instant) -> Waiter {
        Waiter::start_as(
            &mut repo.command(env!("CARGO_BIN_EXE_xtask")),
            args,
            deadline,
        )
    }

    /// Starts `args` as [`Waiter::start`] does, with what `command` sets.
    #[track_caller]
    pub fn start_as(command: &mut Command, args: &[&str], deadline: Instant) -> Waiter {
        let waits = format!(
            "{}: PR {} waits for the merge slot, which another run holds",
            args[0], args[1]
        );
        Waiter::start_until(command, args, &waits, deadline)
    }

    /// Starts `args` with what `command` sets, and returns once it says
    /// `waits` on stderr.
    #[track_caller]
    pub fn start_until(
        command: &mut Command,
        args: &[&str],
        waits: &str,
        deadline: Instant,
    ) -> Waiter {
        let mut child = command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let errors = BufReader::new(child.stderr.take().unwrap());
        let (said, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in errors.lines() {
                let Ok(line) = line else { break };
                if said.send(line).is_err() {
                    break;
                }
            }
        });
        let mut heard = Vec::new();
        while !heard.iter().any(|line| line == waits) {
            let left = deadline.saturating_duration_since(Instant::now());
            match lines.recv_timeout(left) {
                Ok(line) => heard.push(line),
                Err(_) => panic!("{} {} never waited: {heard:?}", args[0], args[1]),
            }
        }
        Waiter {
            child,
            heard,
            lines,
        }
    }

    /// How it ended, with all it said on stderr.
    pub fn end(self, repo: &Repo) -> Output {
        let mut output = repo.ended(self.child);
        let mut said = self.heard;
        let deadline = Instant::now() + HUNG;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => said.push(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("its stderr stayed open for {HUNG:?} after it ended: {said:?}")
                }
            }
        }
        output.stderr = said.join("\n").into_bytes();
        output
    }
}

/// Merge 10 does nothing under the slot until PR `number` has merged.
#[track_caller]
pub fn assert_merged_after(calls: &str, number: u64) {
    let started = calls
        .find("+refs/heads/8-y:refs/remotes/origin/8-y")
        .expect(calls);
    let merged = calls.find(&format!("gh pr merge {number} ")).expect(calls);
    assert!(merged < started, "{calls}");
}

/// `prepare` listed `reason` among what merging the PR accepts, said that
/// the PR isn't proven yet, and proved nothing: it built no xtask, ran no
/// check, posted no status, and pushed nothing.
#[track_caller]
pub fn assert_unproven(repo: &Repo, output: &Output, reason: &str) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(output),
        stderr(output)
    );
    let out = stdout(output);
    assert!(out.contains(UNPROVEN), "{out}");
    let calls = repo.calls();
    for call in ["--package xtask", "cargo fmt", "git push", "statuses/"] {
        assert!(!calls.contains(call), "{call}:\n{calls}");
    }
    let comments = repo.pr_comments();
    let heading = format!("Merging this PR at `{}` accepts:", repo.head());
    assert!(comments.contains(&heading), "{comments}");
    assert!(comments.contains(&format!("\n- {reason}\n")), "{comments}");
    assert!(comments.contains(UNPROVEN), "{comments}");
}

/// What `prepare` says of a PR that waits for the owner, and what its
/// comment says.
pub const UNPROVEN: &str = "isn't proven yet";
