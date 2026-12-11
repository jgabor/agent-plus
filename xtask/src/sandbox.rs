//! `gate --sandbox` and `run --sandbox`, which run the gate, or `cargo xtask
//! run <command>`, in a fork of the warm boat.dev sandbox, and the nightly
//! job's build of the warm sandbox, as Worker in HARNESS.md says. Nothing
//! here takes a place, a lock, or a target directory. When no fork gives the
//! command's exit status, the command runs here, as it would without
//! `--sandbox`.

use crate::json::{self, Json};
use crate::limit::Deadline;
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
/// The name of the sandbox that the nightly job builds, until it becomes the
/// warm one. No fork looks for it, so a build that is killed leaves the warm
/// sandbox as it was, and the next build that passes deletes what it left.
const BUILD: &str = "agent-plus-build";
/// The script that readies a fresh sandbox, and where `boat new` writes it in
/// the sandbox, which a stop doesn't keep.
const SETUP: &str = "harness/sandbox/setup.sh";
const SETUP_THERE: &str = "/tmp/setup.sh";
/// How many seconds the build waits between two looks at its stop.
const LOOK_AGAIN: u64 = 5;
/// Starts each line that this file says about a sandbox, and each line that a
/// command in the build's sandbox prints, so that in the nightly job's log no
/// line reads as one of the job's own.
const MARK: &str = "sandbox: ";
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

/// Makes the warm sandbox again, as the nightly job does, from a fresh
/// sandbox with none of the account's stored secrets, and runs the gate
/// there at `commit`, which is `main`. The sandbox lives for `lifetime`, and
/// the build stops at `deadline`. Only once the gate passed, and the
/// sandbox's stop has finished its snapshot, does it become the warm sandbox,
/// and only then do the sandboxes it replaces go. Otherwise it is deleted,
/// and the warm sandbox stays as it was. A repository without the setup
/// script has nothing to build.
pub fn build(
    root: &Path,
    commit: &str,
    lifetime: u64,
    deadline: Deadline,
) -> Result<Option<Verdict>, Problem> {
    let script = root.join(SETUP);
    if !script.exists() {
        return Ok(None);
    }
    let mut made = None;
    let warmed = warm_up(&script, commit, lifetime, &deadline, &mut made);
    let stays = "the warm sandbox stays as it was, because";
    let built = match (warmed, &made) {
        (Ok(true), Some(sandbox)) => {
            return replace(sandbox)
                .map(|()| Some(Verdict::Pass))
                .map_err(|why| Problem(format!("{sandbox} is the warm sandbox now, but {why}")));
        }
        (Ok(_), sandbox) => {
            let sandbox = sandbox.as_deref().unwrap_or_default();
            say(&format!("{stays} the gate on main failed in {sandbox}"));
            Ok(Some(Verdict::Fail))
        }
        (Err(why), _) => Err(Problem(format!("{stays} {why}"))),
    };
    if let Some(sandbox) = &made
        && let Err(why) = call(&["delete", sandbox, "--yes", "--json"])
    {
        say(&format!(
            "the next build that passes deletes {sandbox}, because {why}"
        ));
    }
    built
}

/// Makes a sandbox to become the warm one, which `made` names as soon as it
/// is made, sets it up, and runs the gate there at `commit`. Once the gate
/// passed, stops the sandbox, and once the stop has finished its snapshot,
/// gives it the warm sandbox's name. Says whether the gate passed.
fn warm_up(
    script: &Path,
    commit: &str,
    lifetime: u64,
    deadline: &Deadline,
    made: &mut Option<String>,
) -> Result<bool, String> {
    deadline.limit(lifetime).map_err(|Problem(why)| why)?;
    signed_in()?;
    let ttl = lifetime.to_string();
    let file = format!("{SETUP_THERE}={}", script.display());
    let arguments = [
        "new", "--no-env", "--name", BUILD, "--ttl", &ttl, "--file", &file, "--json",
    ];
    let sandbox = ready(&arguments, |sandbox| *made = Some(sandbox.to_string()))?;
    say(&format!(
        "builds the warm sandbox again in {sandbox}, at {commit}"
    ));
    let main = Commits {
        head: commit.to_string(),
        base: commit.to_string(),
    };
    // Runs a step there, until the night's limit, and returns its exit status.
    let there = |step: &str, argv: &[&str]| {
        let seconds = deadline.limit(lifetime).map_err(|Problem(why)| why)?;
        match exec(&sandbox, argv, seconds, Out::Marked)? {
            Some(Ended::Exited(code)) => Ok(code),
            Some(Ended::Lost(why)) => Err(format!("{sandbox} was lost before {step} ended: {why}")),
            None => Err(format!("{step} in {sandbox} ran into the night's limit")),
        }
    };
    for (step, argv) in [
        ("the setup", &["sh", SETUP_THERE][..]),
        ("the checkout of main", &checkout(&main)),
    ] {
        let code = there(step, argv)?;
        if code != 0 {
            return Err(format!("{step} in {sandbox} ended with exit status {code}"));
        }
    }
    if there("the gate on main", &xtask(&["gate"]))? != 0 {
        return Ok(false);
    }
    stop(&sandbox, deadline)?;
    call(&["rename", &sandbox, WARM, "--json"])?;
    say(&format!("{sandbox} is the warm sandbox now"));
    Ok(true)
}

/// Stops `sandbox`, and waits until the stop has finished its snapshot, which
/// each fork starts from, or until the night's `deadline`.
fn stop(sandbox: &str, deadline: &Deadline) -> Result<(), String> {
    let asked = answer(&["stop", sandbox, "--json"])?;
    let operation = asked.get("operation").and_then(|stop| stop.get("id"));
    let Some(operation) = operation.and_then(Json::as_str) else {
        return Err(format!("`boat stop {sandbox}` named no stop"));
    };
    loop {
        let looked = answer(&["stop", sandbox, "--status", operation, "--json"])?;
        let stop = |key| looked.get("stop")?.get(key)?.as_str();
        match stop("status") {
            Some("completed") => return Ok(()),
            // A refused stop is tried again for a while, before it fails.
            Some("pending" | "failing") => {}
            status => {
                return Err(format!(
                    "the stop of {sandbox} is {}: {}",
                    status.unwrap_or("unknown"),
                    stop("error").unwrap_or("`boat stop` gave no reason")
                ));
            }
        }
        let wait = deadline
            .limit(LOOK_AGAIN)
            .map_err(|_| format!("the stop of {sandbox} ran into the night's limit"))?;
        #[expect(
            clippy::disallowed_methods,
            reason = "nothing tells when a stop's snapshot is done, so the build looks again"
        )]
        thread::sleep(Duration::from_secs(wait));
    }
}

/// Deletes each sandbox that `warm` replaces: the warm sandboxes before it,
/// and what an earlier build left.
fn replace(warm: &str) -> Result<(), String> {
    let failed: Vec<String> = listed(&["--all"])?
        .into_iter()
        .filter(|old| old.id != warm && [WARM, BUILD].contains(&old.name.as_str()))
        .filter_map(|old| call(&["delete", &old.id, "--yes", "--json"]).err())
        .collect();
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join(", and "))
    }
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
            say(&format!("{why}, so the command runs here"));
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
                say(&format!("try {attempt} of {TRIES} failed: {why}"));
                continue;
            }
        };
        let mut guard = Guard::start()
            .map_err(|e| format!("couldn't start the guard that deletes a fork: {e}"))?;
        let forked = fork(&warm, lifetime, &mut guard);
        let ended = forked.as_ref().map(|fork| {
            say(&format!(
                "runs `cargo xtask {}` at {} in {fork}, a fork of {warm}",
                arguments.join(" "),
                commits.head
            ));
            command(fork, commits, arguments, seconds)
        });
        guard.end(lifetime);
        match ended {
            Ok(ended) => return ended,
            Err(why) => say(&format!(
                "try {attempt} of {TRIES} to fork {warm} failed: {why}"
            )),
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

/// Runs `boat <arguments>`, and returns what it printed, or why it failed.
fn call(arguments: &[&str]) -> Result<String, String> {
    let output = boat().args(arguments).output().map_err(couldnt_run)?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(format!(
            "`boat {}` ended with {}: {}",
            arguments.join(" "),
            output.status,
            said(&output)
        ))
    }
}

/// What `boat <arguments>` printed, as JSON.
fn answer(arguments: &[&str]) -> Result<Json, String> {
    let printed = call(arguments)?;
    json::parse(&printed).map_err(|e| format!("`boat {}` printed no JSON: {e}", arguments[0]))
}

/// A sandbox as `boat list` lists it.
struct Listed {
    id: String,
    name: String,
    state: String,
    created: String,
}

/// The sandboxes that `boat list` lists, given `states`, such as `--all`.
fn listed(states: &[&str]) -> Result<Vec<Listed>, String> {
    let arguments: Vec<&str> = (["list"].iter().chain(states).chain(&["--json"]))
        .copied()
        .collect();
    let listing = answer(&arguments)?;
    let text = |sandbox: &Json, key: &str| {
        let text = sandbox.get(key).and_then(Json::as_str);
        text.unwrap_or_default().to_string()
    };
    let sandboxes = (listing.get("sandboxes").and_then(Json::as_arr)).unwrap_or_default();
    Ok(sandboxes
        .iter()
        .map(|sandbox| Listed {
            id: text(sandbox, "id"),
            name: text(sandbox, "name"),
            state: text(sandbox, "state"),
            created: text(sandbox, "createdAt"),
        })
        .filter(|sandbox| !sandbox.id.is_empty())
        .collect())
}

/// The id of the warm sandbox, if there is one.
fn warm() -> Result<Option<String>, String> {
    let warm = listed(&["--filter", "s"])?
        .into_iter()
        .filter(|sandbox| sandbox.name == WARM && sandbox.state == "stopped")
        .max_by(|a, b| a.created.cmp(&b.created))
        .map(|sandbox| sandbox.id);
    Ok(warm)
}

/// Forks `warm` with none of the account's stored secrets and no snapshots,
/// so that it is erased when it stops, at the end of its `lifetime`. Tells
/// `guard` the fork's id as soon as it is made, and returns the id once the
/// fork is ready.
fn fork(warm: &str, lifetime: u64, guard: &mut Guard) -> Result<String, String> {
    let lifetime = lifetime.to_string();
    let arguments = [
        "fork",
        warm,
        "--no-env",
        "--no-snapshots",
        "--ttl",
        &lifetime,
        "--wait",
        "--json",
    ];
    ready(&arguments, |fork| guard.watch(fork))
}

/// Runs `boat <arguments>`, which makes a sandbox, waits until it is ready,
/// and prints a line of JSON for each event. Tells `created` the sandbox's id
/// as soon as it is made, and returns the id once the sandbox is ready.
fn ready(arguments: &[&str], mut created: impl FnMut(&str)) -> Result<String, String> {
    let mut child = boat()
        .args(arguments)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(couldnt_run)?;
    let (mut made, mut ready, mut why) = (None, false, None);
    for line in lines(child.stdout.take().expect("the output is piped")) {
        let event = json::parse(&line).unwrap_or(Json::Null);
        match kind(&event) {
            Some("created") => {
                if let Some(id) = event.get("id").and_then(Json::as_str) {
                    created(id);
                    made = Some(id.to_string());
                }
            }
            Some("ready") => ready = true,
            Some("error") => why = Some(line),
            _ => {}
        }
    }
    let call = arguments[0];
    let status = child
        .wait()
        .map_err(|e| format!("couldn't wait for `boat {call}`: {e}"))?;
    match made {
        Some(sandbox) if ready && status.success() => Ok(sandbox),
        _ => Err(why.unwrap_or_else(|| format!("`boat {call}` ended with {status}"))),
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
    match exec(fork, &checkout(commits), MARGIN_SECONDS, Out::Stderr)? {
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
    match exec(fork, &xtask(arguments), seconds, Out::Own)? {
        Some(Ended::Exited(code)) => Ok(i32::try_from(code).unwrap_or(1)),
        Some(Ended::Lost(why)) => Err(lost(why)),
        None => {
            say(&format!(
                "`cargo xtask {}` in {fork} stopped at the {seconds} second timeout",
                arguments.join(" ")
            ));
            Ok(1)
        }
    }
}

/// The arguments that check out `commits.head` in a sandbox's clone, with
/// `origin/main` at `commits.base`.
fn checkout(commits: &Commits) -> [&str; 6] {
    ["sh", "-c", CHECKOUT, "sh", &commits.head, &commits.base]
}

/// The arguments that run `cargo xtask <arguments>` in a sandbox's clone.
fn xtask<'a>(arguments: &[&'a str]) -> Vec<&'a str> {
    ["sh", "-c", XTASK, "sh"]
        .iter()
        .chain(arguments)
        .copied()
        .collect()
}

/// Where what a command in a sandbox prints goes.
#[derive(Clone, Copy)]
enum Out {
    /// Each stream to its own, as it comes.
    Own,
    /// Both streams to stderr, as they come.
    Stderr,
    /// Both streams to stderr, a whole line at a time, each after [`MARK`].
    Marked,
}

/// Runs `argv` in `sandbox`, for at most `seconds`, and prints what it prints
/// as `to` says. Returns how it ended, or nothing once it is stopped at the
/// timeout.
fn exec(sandbox: &str, argv: &[&str], seconds: u64, to: Out) -> Result<Option<Ended>, String> {
    let mut child = boat()
        .args([
            "exec",
            sandbox,
            "--timeout",
            "0",
            "--stream",
            "--json",
            "--",
        ])
        .args(argv)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(couldnt_run)?;
    let out = child.stdout.take().expect("the output is piped");
    let (sender, ended) = mpsc::channel();
    thread::spawn(move || sender.send(relay(out, to)));
    // `relay` doesn't panic, so only the timeout ends the wait with nothing.
    let ended = ended.recv_timeout(Duration::from_secs(seconds)).ok();
    if ended.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    Ok(ended)
}

/// Prints what each frame of `boat exec` says the command printed, as `to`
/// says, until the output ends, and returns how the command ended.
fn relay(out: impl Read, to: Out) -> Ended {
    let (mut ended, mut why) = (None, None);
    // What each stream printed after its last whole line, when lines are
    // marked.
    let mut unended = [String::new(), String::new()];
    for line in lines(out) {
        let frame = json::parse(&line).unwrap_or(Json::Null);
        let data = frame.get("data").and_then(Json::as_str).unwrap_or_default();
        match (kind(&frame), to) {
            (Some(stream @ ("stdout" | "stderr")), Out::Marked) => {
                mark(&mut unended[usize::from(stream == "stderr")], data);
            }
            (Some("stdout"), Out::Own) => pass_on(io::stdout(), data),
            (Some("stdout" | "stderr"), _) => pass_on(io::stderr(), data),
            (Some("exit"), _) => {
                let code = frame.get("exitCode").and_then(Json::as_u64);
                ended = Some(Ended::Exited(code.unwrap_or(1)));
            }
            (Some("error") | None, _) => why = Some(line),
            (Some(_), _) => {}
        }
    }
    for rest in unended.iter().filter(|rest| !rest.is_empty()) {
        say(rest);
    }
    ended.unwrap_or_else(|| {
        Ended::Lost(why.unwrap_or_else(|| "`boat exec` ended with no exit status".to_string()))
    })
}

fn pass_on(mut to: impl Write, data: &str) {
    let _ = to.write_all(data.as_bytes()).and_then(|()| to.flush());
}

/// Adds `data` to what a stream printed after its last whole line, and says
/// each whole line.
fn mark(unended: &mut String, data: &str) {
    unended.push_str(data);
    while let Some(end) = unended.find('\n') {
        let line: String = unended.drain(..=end).collect();
        say(&line);
    }
}

/// Prints `line` on stderr after [`MARK`], in one write, so that nothing that
/// another process writes there comes between the mark and the line.
fn say(line: &str) {
    let line = format!("{MARK}{}\n", line.strip_suffix('\n').unwrap_or(line));
    let _ = io::stderr().lock().write_all(line.as_bytes());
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
            say(&format!(
                "`boat delete {fork}` failed, so if {fork} is still there, its lifetime of {lifetime} seconds ends it"
            ));
        }
    }
}
