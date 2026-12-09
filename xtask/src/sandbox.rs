//! `gate --sandbox` and `run --sandbox`, which run the gate, or `cargo xtask
//! run <command>`, in a fork of the warm boat.dev sandbox, as Worker in
//! HARNESS.md says. Nothing here takes a place, a lock, or a target
//! directory. When no fork gives the command's exit status, the command runs
//! here, as it would without `--sandbox`.

use crate::json::{self, Json};
use crate::{Problem, Verdict, base, gate, lock, merge, workspace};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{self, Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// The name of the warm sandbox, a stopped sandbox that the nightly job
/// makes. While it replaces one, two can have the name, and the newer is warm.
const WARM: &str = "agent-plus-warm";
/// Set on every call to `boat`, which then doesn't update itself, because a
/// worker installs nothing on the machine.
const NO_UPDATE: &str = "BOAT_NO_UPDATE";
const TRIES: u32 = 3;
/// How much longer a fork lives than its command's timeout, for it to start
/// and check out the commit, which has this long.
const MARGIN_SECONDS: u64 = 5 * 60;
/// Checks out the commit to test in the fork's clone, with `origin/main` at
/// the one to compare it with, both from GitHub. The repository is public, so
/// the fetch needs no secret. This and [`XTASK`] are one line each, so that
/// each reads as one in the fake `boat`'s record of its calls.
const CHECKOUT: &str = "cd \"$HOME/agent-plus\" && git fetch --quiet origin \"$1\" \"$2\" && git checkout --quiet --detach \"$1\" && git update-ref refs/remotes/origin/main \"$2\"";
/// Runs `cargo xtask` in the clone, with the arguments given.
const XTASK: &str = "cd \"$HOME/agent-plus\" && exec cargo xtask \"$@\"";
/// What a guard runs: it reads the id of a fork, if one is made, and deletes
/// it once its input ends.
const GUARD: &str = "read fork || exit 0; cat > /dev/null; exec boat delete \"$fork\" --yes --json";

pub fn gate() -> Result<Verdict, Problem> {
    sandboxed(&["gate"], gate::run)
}

pub fn run(command: &[&str]) -> Result<Verdict, Problem> {
    if command.is_empty() {
        // Which says what is wrong.
        return lock::run(command);
    }
    let arguments: Vec<&str> = ["run"].iter().chain(command).copied().collect();
    sandboxed(&arguments, || lock::run(command))
}

/// Runs `cargo xtask <arguments>` in a fork, at `HEAD`, and exits with its
/// exit status there, as a merge's supervisor ends as the merge does. If no
/// fork gives its exit status, says why, and runs `here`.
fn sandboxed(
    arguments: &[&str],
    here: impl FnOnce() -> Result<Verdict, Problem>,
) -> Result<Verdict, Problem> {
    let commits = commits(&workspace::root()?)?;
    match in_a_fork(&commits, arguments) {
        Ok(code) => process::exit(code),
        Err(why) => {
            eprintln!("sandbox: {why}, so the command runs here");
            here()
        }
    }
}

/// The commit at `HEAD`, and `origin/main`, which the gate compares it with.
struct Commits {
    head: String,
    base: String,
}

/// The commits that a fork fetches from GitHub. A worktree with changes, or a
/// `HEAD` that no branch on GitHub holds, is a problem, because the fork
/// would test something else.
fn commits(root: &Path) -> Result<Commits, Problem> {
    if !base::git_text(root, &["status", "--porcelain"])?.is_empty() {
        return Err(Problem(
            "the worktree has changes, and a sandbox tests only the commit at HEAD, so commit and push them first".to_string(),
        ));
    }
    if !base::commit_exists(root, base::MAIN)? {
        return Err(Problem(
            "there is no origin/main to compare HEAD with".to_string(),
        ));
    }
    let commits = Commits {
        head: merge::resolve(root, "HEAD")?,
        base: merge::resolve(root, base::MAIN)?,
    };
    let branches = base::git_text(root, &["ls-remote", "--heads", "origin"])?;
    let mut unheld = vec![
        "rev-list",
        "--ignore-missing",
        "--max-count=1",
        "HEAD",
        "--not",
    ];
    unheld.extend(branches.lines().filter_map(|line| line.split('\t').next()));
    if !base::git_text(root, &unheld)?.trim().is_empty() {
        return Err(Problem(format!(
            "GitHub doesn't have HEAD, {}, so push it first",
            commits.head
        )));
    }
    Ok(commits)
}

/// Forks the warm sandbox, and runs `cargo xtask <arguments>` there at
/// `commits`. Returns its exit status, or why no fork gave one. Each
/// try looks for the warm sandbox again, because the nightly job may have
/// replaced it.
fn in_a_fork(commits: &Commits, arguments: &[&str]) -> Result<i32, String> {
    signed_in()?;
    let seconds = merge::timeout_seconds();
    let lifetime = seconds.saturating_add(MARGIN_SECONDS);
    for attempt in 1..=TRIES {
        let warm = match warm() {
            Ok(Some(warm)) => warm,
            Ok(None) => return Err(format!("no stopped sandbox is named {WARM}")),
            Err(why) => {
                eprintln!("sandbox: try {attempt} of {TRIES} failed: {why}");
                continue;
            }
        };
        let mut guard = Guard::start()
            .map_err(|e| format!("couldn't start the guard that deletes a fork: {e}"))?;
        let forked = fork(&warm, lifetime, &mut guard);
        let ended = forked.as_ref().map(|fork| {
            eprintln!(
                "sandbox: runs `cargo xtask {}` at {} in {fork}, a fork of {warm}",
                arguments.join(" "),
                commits.head
            );
            command(fork, commits, arguments, seconds)
        });
        guard.end(lifetime);
        match ended {
            Ok(ended) => return ended,
            Err(why) => eprintln!("sandbox: try {attempt} of {TRIES} to fork {warm} failed: {why}"),
        }
    }
    Err(format!("{TRIES} tries to fork the warm sandbox failed"))
}

/// `boat`, with its automatic update off, and no input.
fn boat() -> Command {
    let mut command = Command::new("boat");
    command.env(NO_UPDATE, "1").stdin(Stdio::null());
    command
}

fn couldnt_run(e: io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => "there is no `boat` on PATH".to_string(),
        _ => format!("couldn't run `boat`: {e}"),
    }
}

/// What a `boat` call printed, for a reason.
fn said(output: &Output) -> String {
    let out = String::from_utf8_lossy(&output.stdout);
    let err = String::from_utf8_lossy(&output.stderr);
    format!("{} {}", out.trim(), err.trim()).trim().to_string()
}

fn signed_in() -> Result<(), String> {
    let output = boat()
        .args(["status", "--check"])
        .output()
        .map_err(couldnt_run)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "`boat status --check` ended with {}, so boat isn't signed in",
            output.status
        ))
    }
}

/// The id of the warm sandbox, if there is one.
fn warm() -> Result<Option<String>, String> {
    let output = boat()
        .args(["list", "--filter", "s", "--json"])
        .output()
        .map_err(couldnt_run)?;
    if !output.status.success() {
        return Err(format!(
            "`boat list` ended with {}: {}",
            output.status,
            said(&output)
        ));
    }
    let listing = json::parse(&String::from_utf8_lossy(&output.stdout))
        .map_err(|e| format!("`boat list` printed no listing: {e}"))?;
    let text =
        |sandbox: &Json, key: &str| sandbox.get(key).and_then(Json::as_str).map(str::to_string);
    let warm = (listing.get("sandboxes").and_then(Json::as_arr))
        .unwrap_or_default()
        .iter()
        .filter(|sandbox| {
            text(sandbox, "name").as_deref() == Some(WARM)
                && text(sandbox, "state").as_deref() == Some("stopped")
        })
        .filter_map(|sandbox| Some((text(sandbox, "createdAt")?, text(sandbox, "id")?)))
        .max()
        .map(|(_, id)| id);
    Ok(warm)
}

/// Forks `warm` with none of the account's stored secrets and no snapshots,
/// so that it is erased when it stops, at the end of its `lifetime`. Tells
/// `guard` the fork's id as soon as it is made, and returns the id once the
/// fork is ready.
fn fork(warm: &str, lifetime: u64, guard: &mut Guard) -> Result<String, String> {
    let lifetime = lifetime.to_string();
    let mut child = boat()
        .args([
            "fork",
            warm,
            "--no-env",
            "--no-snapshots",
            "--ttl",
            &lifetime,
            "--wait",
            "--json",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .map_err(couldnt_run)?;
    let (mut made, mut ready, mut why) = (None, false, None);
    for line in lines(child.stdout.take().expect("the output is piped")) {
        let event = json::parse(&line).unwrap_or(Json::Null);
        match kind(&event) {
            Some("created") => {
                if let Some(id) = event.get("id").and_then(Json::as_str) {
                    guard.watch(id);
                    made = Some(id.to_string());
                }
            }
            Some("ready") => ready = true,
            Some("error") => why = Some(line),
            _ => {}
        }
    }
    let status = child
        .wait()
        .map_err(|e| format!("couldn't wait for `boat fork`: {e}"))?;
    match made {
        Some(fork) if ready && status.success() => Ok(fork),
        _ => Err(why.unwrap_or_else(|| format!("`boat fork` ended with {status}"))),
    }
}

/// How a command in a fork ended, as its `exit` frame says, or why no frame
/// said. One that a signal stopped has no exit status, and fails.
enum Ended {
    Exited(u64),
    Lost(String),
}

/// Checks out `HEAD` in `fork`, then runs `cargo xtask <arguments>` there for
/// at most `seconds`. Returns its exit status, which is 1 for one stopped at
/// the timeout, or why no command there gave one.
fn command(fork: &str, commits: &Commits, arguments: &[&str], seconds: u64) -> Result<i32, String> {
    let lost = |why| format!("{fork} was lost before its command ended: {why}");
    let checkout = ["sh", "-c", CHECKOUT, "sh", &commits.head, &commits.base];
    match exec(fork, &checkout, MARGIN_SECONDS, true)? {
        Some(Ended::Exited(0)) => {}
        Some(Ended::Exited(code)) => {
            return Err(format!(
                "the checkout of HEAD in {fork} ended with exit status {code}"
            ));
        }
        Some(Ended::Lost(why)) => return Err(lost(why)),
        None => {
            return Err(format!(
                "the checkout of HEAD in {fork} took over {MARGIN_SECONDS} seconds"
            ));
        }
    }
    let xtask: Vec<&str> = ["sh", "-c", XTASK, "sh"]
        .iter()
        .chain(arguments)
        .copied()
        .collect();
    match exec(fork, &xtask, seconds, false)? {
        Some(Ended::Exited(code)) => Ok(i32::try_from(code).unwrap_or(1)),
        Some(Ended::Lost(why)) => Err(lost(why)),
        None => {
            eprintln!(
                "sandbox: `cargo xtask {}` in {fork} stopped at the {seconds} second timeout",
                arguments.join(" ")
            );
            Ok(1)
        }
    }
}

/// Runs `argv` in `fork`, for at most `seconds`, and prints what it prints as
/// it prints it, each line on its own stream, or all on stderr. Returns how it
/// ended, or nothing once it is stopped at the timeout.
fn exec(fork: &str, argv: &[&str], seconds: u64, on_stderr: bool) -> Result<Option<Ended>, String> {
    let mut child = boat()
        .args(["exec", fork, "--timeout", "0", "--stream", "--json", "--"])
        .args(argv)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(couldnt_run)?;
    let out = child.stdout.take().expect("the output is piped");
    let (sender, ended) = mpsc::channel();
    thread::spawn(move || sender.send(relay(out, on_stderr)));
    // `relay` doesn't panic, so only the timeout ends the wait with nothing.
    let ended = ended.recv_timeout(Duration::from_secs(seconds)).ok();
    if ended.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    Ok(ended)
}

/// Prints what each frame of `boat exec` says the command printed, on its
/// stream or on stderr, until the output ends, and returns how the command
/// ended.
fn relay(out: impl Read, on_stderr: bool) -> Ended {
    let (mut ended, mut why) = (None, None);
    for line in lines(out) {
        let frame = json::parse(&line).unwrap_or(Json::Null);
        let data = frame.get("data").and_then(Json::as_str).unwrap_or_default();
        match kind(&frame) {
            Some("stdout") if !on_stderr => pass_on(io::stdout(), data),
            Some("stdout" | "stderr") => pass_on(io::stderr(), data),
            Some("exit") => {
                let code = frame.get("exitCode").and_then(Json::as_u64);
                ended = Some(Ended::Exited(code.unwrap_or(1)));
            }
            Some("error") | None => why = Some(line),
            Some(_) => {}
        }
    }
    ended.unwrap_or_else(|| {
        Ended::Lost(why.unwrap_or_else(|| "`boat exec` ended with no exit status".to_string()))
    })
}

fn pass_on(mut to: impl Write, data: &str) {
    let _ = to.write_all(data.as_bytes()).and_then(|()| to.flush());
}

/// What a line of `boat`'s JSON says it is, as `type` or `event` names it.
fn kind(line: &Json) -> Option<&str> {
    line.get("type")
        .or_else(|| line.get("event"))
        .and_then(Json::as_str)
}

fn lines(out: impl Read) -> impl Iterator<Item = String> {
    BufReader::new(out)
        .split(b'\n')
        .map_while(Result::ok)
        .map(|line| String::from_utf8_lossy(&line).into_owned())
}

/// Deletes a fork once `xtask` is done with it, or dies, however it dies. A
/// worker's harness can stop each process in the command's session, so the
/// guard runs in a session of its own, as a merge's supervisor does. Only
/// `xtask` holds the other end of its input, so the input ends when `xtask`
/// does. If the machine stops as well, the fork's lifetime ends it.
struct Guard {
    process: Child,
    input: Option<ChildStdin>,
    fork: Option<String>,
}

impl Guard {
    /// Starts before the fork, so that no fork is made unguarded.
    fn start() -> io::Result<Guard> {
        let mut process = Command::new("setsid")
            .args(["sh", "-c", GUARD])
            .env(NO_UPDATE, "1")
            .stdin(Stdio::piped())
            // A guard whose `xtask` has gone can have no output.
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let input = process.stdin.take();
        Ok(Guard {
            process,
            input,
            fork: None,
        })
    }

    fn watch(&mut self, fork: &str) {
        if let Some(input) = &mut self.input {
            let _ = input.write_all(format!("{fork}\n").as_bytes());
        }
        self.fork = Some(fork.to_string());
    }

    /// Deletes the fork, if one was made, and waits until it is deleted.
    fn end(mut self, lifetime: u64) {
        drop(self.input.take());
        let deleted = self.process.wait().is_ok_and(|status| status.success());
        if let Some(fork) = self.fork
            && !deleted
        {
            eprintln!(
                "sandbox: `boat delete {fork}` failed, so if {fork} is still there, its lifetime of {lifetime} seconds ends it"
            );
        }
    }
}
