//! `gate --sandbox` and `run --sandbox`, which run the gate, or `cargo xtask
//! run <command>`, in a VM on the owner's second machine, or in a fork of the
//! warm boat.dev sandbox when that gives no exit status, and the build of the
//! warm sandbox, by the nightly job or `warm`, as Worker in HARNESS.md says.
//! Nothing here takes a place, a lock, or a target directory. When no fork
//! gives the command's exit status either, the command runs here, as it would
//! without `--sandbox`, and later `--sandbox` commands in the repository skip
//! boat.dev for 30 minutes. A `run --sandbox-only` command never runs here, so
//! it can use root there.

use crate::group;
use crate::json::{self, Json, quoted};
use crate::limit::{self, Deadline};
use crate::{Problem, Verdict, base, gate, lock, merge, nightly, work, workspace};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Child, ChildStderr, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// The name of the warm sandbox, a stopped sandbox that the nightly job
/// makes. While it replaces one, two can have the name, and the newer is warm.
const WARM: &str = "agent-plus-warm";
/// The name of the sandbox that the nightly job builds, until it becomes the
/// warm one. No fork looks for it, so a build that is killed leaves the warm
/// sandbox as it was, and a later build that passes deletes what it left,
/// once it has stopped or failed.
const BUILD: &str = "agent-plus-build";
/// The script that readies a fresh sandbox, and where `boat new` writes it in
/// the sandbox, which a stop doesn't keep.
const SETUP: &str = "harness/sandbox/setup.sh";
const SETUP_THERE: &str = "/tmp/setup.sh";
/// The label that names the blob id of the setup script that set the warm
/// sandbox up. A fork is made only when it is the blob id of the script at
/// `HEAD`, because a fork has only what that script installed.
const SETUP_LABEL: &str = "setup";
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
/// Time limit for a command in a sandbox. `gate` with all of `t2` takes 29 to
/// 45 minutes in a fork, by how fast its host is, and 20 on the second machine,
/// while a dead sandbox still falls back within 5 minutes via the silence probe.
const COMMAND_TIMEOUT_SECONDS: u64 = 60 * 60;
const COMMAND_TIMEOUT_OVERRIDE: &str = "XTASK_SANDBOX_TIMEOUT_SECONDS";
/// How much longer a fork lives than its command's timeout and the limit of
/// the wait for its home directory, for it to start and check out the commit,
/// which has this long.
const MARGIN_SECONDS: u64 = 5 * 60;
/// Time limit for [`SETTLE`]. The moves seen came 40 to 123 seconds after the
/// first command in the fork started.
const SETTLE_TIMEOUT_SECONDS: u64 = 5 * 60;
const SETTLE_TIMEOUT_OVERRIDE: &str = "XTASK_SANDBOX_SETTLE_TIMEOUT_SECONDS";
/// Time limit for a short `boat` RPC (`status`, `list`, `stop`, `rename`,
/// or `delete`).
const CALL_TIMEOUT_SECONDS: u64 = 30;
const CALL_TIMEOUT_OVERRIDE: &str = "XTASK_SANDBOX_CALL_TIMEOUT_SECONDS";
/// Time limit for `boat status` alone, which comes before every other call, so
/// that a test can shorten the others' limit and still reach them. It is the
/// limit of any short call when it isn't set.
const STATUS_TIMEOUT_OVERRIDE: &str = "XTASK_SANDBOX_STATUS_TIMEOUT_SECONDS";
/// Time limit for provisioning a sandbox (`boat fork --wait` or `boat new`).
const READY_TIMEOUT_SECONDS: u64 = 4 * 60;
const READY_TIMEOUT_OVERRIDE: &str = "XTASK_SANDBOX_READY_TIMEOUT_SECONDS";
/// The most that is left of the limit for provisioning a sandbox once `boat`
/// has printed its id, so that a test can stop the wait after the id, however
/// late that comes. Nothing shortens the limit when it isn't set.
const CREATED_TIMEOUT_OVERRIDE: &str = "XTASK_SANDBOX_CREATED_TIMEOUT_SECONDS";
/// Time limit for a liveness probe while a command is silent.
const PROBE_TIMEOUT_OVERRIDE: &str = "XTASK_SANDBOX_PROBE_TIMEOUT_SECONDS";
/// How long `boat exec` may stay silent before a probe checks whether the
/// service and sandbox still answer. Together with a 30 s probe and a 30 s
/// delete, a dead service falls back within 4 minutes (under the 5-minute
/// limit).
const SILENCE_SECONDS: u64 = 3 * 60;
const SILENCE_OVERRIDE: &str = "XTASK_SANDBOX_SILENCE_SECONDS";
/// How long `--sandbox` commands skip boat.dev after a fallback.
const FALLBACK_SECONDS: u64 = 30 * 60;
const FALLBACK_OVERRIDE: &str = "XTASK_SANDBOX_FALLBACK_SECONDS";
/// The file in the shared `xtask` directory that records an active fallback.
const FALLBACK_FILE: &str = "sandbox-fallback";
/// Prefix of the per-PID file in the shared `xtask` directory that records an
/// active fork while a `--sandbox` command runs.
const FORK_FILE_PREFIX: &str = "sandbox-fork-";
/// The JSONL file in the shared `xtask` directory that records each `--sandbox`
/// command, including fallbacks and their reasons.
const LOG_FILE: &str = "sandbox.log";
/// Waits until the fork's home directory is on its disk. A fork starts with
/// `ascii-lazyfs` mounted there, which loads files as they are read, and which
/// boat.dev moves away once it has loaded them all. A process from before the
/// move keeps the old mount, and a rename during it can fail. A mount of
/// `ascii-lazyfs` that stays below the home directory doesn't count. The home
/// directory of a sandbox that `boat new` makes is on its disk from the start.
///
/// This, [`CHECKOUT`], [`XTASK`], and [`CLEAN`] are one line each, so that
/// each reads as one in the fake `boat`'s record of its calls.
const SETTLE: &str = "while on=$(df --output=source \"$HOME\") || exit; do case $on in *ascii-lazyfs*) sleep 1 ;; *) exit 0 ;; esac; done";
/// Checks out the commit to test in the fork's clone, with `origin/main` at
/// the one to compare it with, both from GitHub. The repository is public, so
/// the fetch needs no secret.
const CHECKOUT: &str = "cd \"$HOME/agent-plus\" && git fetch --quiet origin \"$1\" \"$2\" && git checkout --quiet --detach \"$1\" && git update-ref refs/remotes/origin/main \"$2\"";
/// Runs `cargo xtask` in the clone, with the arguments given, or a
/// `--sandbox-only` command itself, because under `run` it couldn't use root,
/// and what `run` shares and limits is all its own there. It turns off
/// rustc's incremental cache, because rustc can crash on the one that a fork
/// gets from the warm sandbox, and can fail to write one in a fork. The warm
/// sandbox's gate runs with it off too, because Cargo builds again what was
/// built with another setting. It also sets one place for test runs, because a
/// sandbox runs one command. With two, `t2` would leave half of its memory to a
/// run that never comes, and run 2 tests at a time in place of 4 or 5.
const XTASK: &str = "cd \"$HOME/agent-plus\" && export CARGO_INCREMENTAL=0 XTASK_PLACES=1 && if [ \"$2\" = --sandbox-only ]; then shift 2; else set -- cargo xtask \"$@\"; fi && exec \"$@\"";
/// Trims disposable test scratch directories and non-cache leftovers from
/// `target/` before `boat stop` snapshots the warm sandbox, keeping compiled
/// Cargo directories (`.cargo-lock` inside the directory or up to two levels
/// below it, i.e. `-maxdepth 3` in `find`, matching `merge::builds_in`),
/// `target/guest/`, and `target/tmp/t2-cache/`.
const CLEAN: &str = "set -e; t=\"$HOME/agent-plus/target\"; [ -d \"$t\" ] || exit 0; rm_any() { rm -rf -- \"$1\" 2>/dev/null || { chmod -R u+rwX -- \"$1\" 2>/dev/null || true; rm -rf -- \"$1\"; }; }; if [ -d \"$t/tmp\" ]; then for p in \"$t/tmp\"/* \"$t/tmp\"/.[!.]* \"$t/tmp\"/..?*; do [ -e \"$p\" ] || [ -L \"$p\" ] || continue; if [ \"${p##*/}\" = t2-cache ]; then continue; fi; rm_any \"$p\"; done; fi; for p in \"$t\"/*; do [ -e \"$p\" ] || [ -L \"$p\" ] || continue; case \"${p##*/}\" in guest|tmp|CACHEDIR.TAG) continue ;; esac; if [ -d \"$p\" ] && [ -n \"$(find \"$p\" -maxdepth 3 -name .cargo-lock -print -quit 2>/dev/null)\" ]; then continue; fi; rm_any \"$p\"; done";
/// What a guard runs: it says that it has started, reads the id of a fork, if
/// one is made, and deletes the fork once its input ends, in at most `$2`
/// seconds. Then it removes the active fork metadata file in `$1`, if one was
/// given, and prints the delete's exit status, last, because `xtask` may be
/// gone and the write then ends the guard. Only the guard's own lines go to
/// its stdout, so a `boat` that outlives its limit can't hold `xtask`.
const GUARD: &str = "echo started; read -r fork || exit 0; cat > /dev/null; timeout -s KILL \"$2\" boat delete \"$fork\" --yes --json >/dev/null 2>&1; status=$?; [ -n \"$1\" ] && rm -f -- \"$1\"; echo $status";
/// The statuses that `timeout -s KILL` gives a command that ran out of time:
/// 137 from GNU's, and 124 from uutils' 0.10, which Ubuntu 26.04 has.
const KILLED: [&str; 2] = ["137", "124"];

pub fn gate() -> Result<Verdict, Problem> {
    sandboxed(&["gate"], Some(&gate::run))
}

pub fn run(command: &[&str]) -> Result<Verdict, Problem> {
    if command.is_empty() {
        // Which says what is wrong.
        return lock::run(command);
    }
    let arguments = [&["run"], command].concat();
    sandboxed(&arguments, Some(&|| lock::run(command)))
}

/// `run --sandbox-only`, for a command that mustn't run on this machine.
pub fn run_only_there(command: &[&str]) -> Result<Verdict, Problem> {
    if command.is_empty() {
        return lock::run(command);
    }
    let arguments = [&["run", "--sandbox-only"], command].concat();
    sandboxed(&arguments, None)
}

/// `warm`, which builds the warm sandbox and the second machine's warm disk
/// again at `origin/main`, once it is fetched, as the nightly job's `sandbox`
/// and `vm` steps do, with the nightly limit, and without the rest of the job.
pub fn make_warm() -> Result<Verdict, Problem> {
    let root = workspace::root()?;
    let commit = merge::fetch_main(&root)?;
    let seconds = limit::seconds(nightly::SECONDS_OVERRIDE, nightly::SECONDS)?;
    let deadline = Deadline::after(seconds, 0);
    let (built, vm) = thread::scope(|scope| {
        let vm = scope.spawn(|| vm::build(&root, &commit, deadline));
        let built = build(&root, &commit, seconds, deadline);
        (
            built,
            vm.join().expect("the build of the warm disk panicked"),
        )
    });
    let built = built.and_then(|built| {
        built.ok_or_else(|| {
            Problem(format!(
                "{commit} has no {SETUP}, so there is nothing to build"
            ))
        })
    });
    // Only one problem can be returned.
    if let (Err(_), Err(Problem(why))) = (&built, &vm) {
        say(why);
    }
    Ok(match (built?, vm?) {
        (_, Some(Verdict::Fail)) => Verdict::Fail,
        (built, _) => built,
    })
}

/// Makes the warm sandbox again, as the nightly job does, from a fresh
/// sandbox with none of the account's stored secrets, and sets it up with
/// the setup script at `commit`, which is `main`, and runs the gate there.
/// The sandbox lives for `lifetime`, and the build stops at `deadline`. Only
/// once the gate passed, and the sandbox's stop has finished its snapshot,
/// does it become the warm sandbox, and only then do the sandboxes it
/// replaces go. Otherwise it is deleted, and the warm sandbox stays as it
/// was. A commit without the setup script has nothing to build.
pub fn build(
    root: &Path,
    commit: &str,
    lifetime: u64,
    deadline: Deadline,
) -> Result<Option<Verdict>, Problem> {
    let Some(blob) = setup_at(root, commit)? else {
        return Ok(None);
    };
    // The build sends the script at `commit`. When the worktree holds
    // another, or none, as a worktree for other work can, it sends a copy of
    // its own, in the shared `xtask` directory.
    let here = base::git(root, &["hash-object", "--", SETUP])?;
    let same = here.status.success() && String::from_utf8_lossy(&here.stdout).trim() == blob;
    let mut copy = None;
    if !same {
        let path = lock::directory(root)?.join(format!("setup-{}.sh", process::id()));
        let content = base::git_text(root, &["cat-file", "blob", &blob])?;
        fs::write(&path, content)
            .map_err(|e| Problem(format!("couldn't write {}: {e}", path.display())))?;
        copy = Some(path);
    }
    let script = copy.clone().unwrap_or_else(|| root.join(SETUP));
    let label = format!("{SETUP_LABEL}={blob}");
    let call_limit = call_timeout();
    let mut made = None;
    let warmed = warm_up(&script, &label, commit, lifetime, &deadline, &mut made);
    if let Some(copy) = &copy {
        let _ = fs::remove_file(copy);
    }
    let stays = "the warm sandbox stays as it was, because";
    let built = match (warmed, &made) {
        (Ok(true), Some(sandbox)) => {
            return replace(sandbox, &deadline, call_limit)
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
        && let Err(why) = call(&["delete", sandbox, "--yes", "--json"], limit::STOP_SECONDS)
    {
        say(&format!(
            "the next build that passes deletes {sandbox}, because {}",
            why.into_reason()
        ));
    }
    built
}

/// Makes a sandbox to become the warm one, which `made` names as soon as it
/// is made, labels it with `label`, which names the setup script, sets it
/// up, and runs the gate there at `commit`. Once the gate passed, stops the
/// sandbox, and once the stop has finished its snapshot, gives it the warm
/// sandbox's name. Says whether the gate passed.
fn warm_up(
    script: &Path,
    label: &str,
    commit: &str,
    lifetime: u64,
    deadline: &Deadline,
    made: &mut Option<String>,
) -> Result<bool, String> {
    let call_limit = call_timeout();
    let ready_limit = ready_timeout();
    let probe_limit = probe_timeout();
    let silence_limit = silence_timeout();
    let left = |own: u64| deadline.limit(own).map_err(|Problem(why)| why);
    left(lifetime)?;
    signed_in(left(status_timeout())?)?;
    let ttl = lifetime.to_string();
    let file = format!("{SETUP_THERE}={}", script.display());
    let arguments = [
        "new", "--no-env", "--name", BUILD, "--ttl", &ttl, "--file", &file, "--label", label,
        "--json",
    ];
    let sandbox = ready(&arguments, left(ready_limit)?, false, |sandbox| {
        *made = Some(sandbox.to_string());
    })
    .map_err(|fail| fail.into_reason())?;
    say(&format!(
        "builds the warm sandbox again in {sandbox}, at {commit}"
    ));
    let main = Commits {
        head: commit.to_string(),
        base: commit.to_string(),
    };
    // Runs a step there, until the night's limit, and returns its exit status.
    let there = |step: &str, argv: &[&str]| {
        let seconds = left(lifetime)?;
        match exec(
            &sandbox,
            argv,
            seconds,
            probe_limit,
            silence_limit,
            Out::Marked,
        )? {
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
    let code = there("the cleanup", &clean())?;
    if code != 0 {
        return Err(format!(
            "the cleanup in {sandbox} ended with exit status {code}"
        ));
    }
    stop(&sandbox, deadline, call_limit)?;
    call(&["rename", &sandbox, WARM, "--json"], left(call_limit)?)
        .map_err(|fail| fail.into_reason())?;
    say(&format!("{sandbox} is the warm sandbox now"));
    Ok(true)
}

/// Stops `sandbox`, and waits until the stop has finished its snapshot, which
/// each fork starts from, or until the night's `deadline`.
fn stop(sandbox: &str, deadline: &Deadline, call_limit: u64) -> Result<(), String> {
    let left = |own: u64| {
        deadline
            .limit(own)
            .map_err(|_| format!("the stop of {sandbox} ran into the night's limit"))
    };
    let asked = answer(&["stop", sandbox, "--json"], left(call_limit)?)
        .map_err(|fail| fail.into_reason())?;
    let operation = asked.get("operation").and_then(|stop| stop.get("id"));
    let Some(operation) = operation.and_then(Json::as_str) else {
        return Err(format!("`boat stop {sandbox}` named no stop"));
    };
    loop {
        let looked = answer(
            &["stop", sandbox, "--status", operation, "--json"],
            left(call_limit)?,
        )
        .map_err(|fail| fail.into_reason())?;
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
        let wait = left(LOOK_AGAIN)?;
        #[expect(
            clippy::disallowed_methods,
            reason = "nothing tells when a stop's snapshot is done, so the build looks again"
        )]
        thread::sleep(Duration::from_secs(wait));
    }
}

/// Deletes each sandbox that `warm` replaces: the warm sandboxes before it,
/// and what an earlier build left. Only a sandbox made before `warm` that
/// has stopped, or failed, goes, so that a build still running at the same
/// time keeps its sandbox, and of two builds that pass together, the later
/// one stays warm.
fn replace(warm: &str, deadline: &Deadline, call_limit: u64) -> Result<(), String> {
    let wind_down = call_limit.min(limit::STOP_SECONDS);
    let timeout = || deadline.limit(call_limit).unwrap_or(wind_down);
    let sandboxes = listed(&["--filter", "se"], timeout()).map_err(|fail| fail.into_reason())?;
    let Some(made) = sandboxes.iter().find(|new| new.id == warm) else {
        say(&format!(
            "the next build that passes deletes what {warm} replaces, because `boat list` didn't list {warm}"
        ));
        return Ok(());
    };
    let made = made.created.clone();
    let failed: Vec<String> = sandboxes
        .into_iter()
        .filter(|old| [WARM, BUILD].contains(&old.name.as_str()))
        // `boat` gives each time in UTC to the millisecond, so the text
        // sorts as the time does, as `warm` assumes when it picks the newest.
        .filter(|old| old.created < made)
        .filter_map(|old| {
            call(&["delete", &old.id, "--yes", "--json"], timeout())
                .err()
                .map(Fail::into_reason)
        })
        .collect();
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join(", and "))
    }
}

/// Runs `cargo xtask <arguments>`, or what [`XTASK`] runs in its place, in the
/// second machine's VM, or else in a fork, at `HEAD`, and exits with its exit
/// status there, as a merge's supervisor ends as the merge does. Says why the
/// VM gave no exit status, if there is a second machine. If no fork gives one
/// either, says why, records the fallback for 30 minutes unless `HEAD` alone
/// caused it, and runs `here`. Without a `here`, that is a problem, and a
/// fallback before it doesn't keep the command from boat.dev, because it has
/// nowhere else to run. Either way, appends one JSON record to [`LOG_FILE`].
fn sandboxed(
    arguments: &[&str],
    here: Option<&dyn Fn() -> Result<Verdict, Problem>>,
) -> Result<Verdict, Problem> {
    let root = workspace::root()?;
    let commits = commits(&root)?;
    let setup = setup_at(&root, "HEAD")?;
    let started = now_stamp();
    let started_at = Instant::now();
    let host = vm::host(&root);
    let in_vm = host.map(|host| vm::check(&host, &commits, setup.as_deref(), arguments));
    // Why the VM gave no exit status, which is part of the reason for each
    // place after it.
    let passed_over = match &in_vm {
        Some(Err(why)) => {
            say(&format!("{why}, so the command goes on to boat.dev"));
            Some(why.as_str())
        }
        _ => None,
    };
    let log = |on: Place, fork: Option<&str>, exit: i32, reason: Option<&str>| {
        let reasons: Vec<&str> = passed_over.into_iter().chain(reason).collect();
        let reason = (!reasons.is_empty()).then(|| reasons.join(", and "));
        record_run(
            &root,
            &RunRecord {
                on,
                fork,
                command: arguments,
                commit: &commits.head,
                started: &started,
                duration_ms: elapsed_ms(started_at),
                exit,
                reason: reason.as_deref(),
            },
        );
    };
    if let Some(Ok(code)) = in_vm {
        log(Place::Vm, None, code, None);
        process::exit(code);
    }
    let fall_back = |fork: Option<&str>, why: &str| {
        let Some(here) = here else {
            let result = Err(Problem(format!(
                "nothing ran the command, because `--sandbox-only` never runs it here, and {why}"
            )));
            log(Place::Nowhere, fork, result_exit(&result), Some(why));
            return result;
        };
        say(&format!("{why}, so the command runs here"));
        let result = here();
        log(Place::Here, fork, result_exit(&result), Some(why));
        result
    };
    if here.is_some()
        && let Some(active) = active_fallback(&root)
    {
        let reason = format!(
            "skipping boat.dev since {} ({})",
            work::stamp(active.since),
            active.why
        );
        return fall_back(None, &reason);
    }
    match in_a_fork(&root, &commits, setup.as_deref(), arguments) {
        Ok((fork, code)) => {
            clear_fallback(&root);
            log(Place::Boat, Some(&fork), code, None);
            process::exit(code);
        }
        Err(Unforked { fork, why, lasts }) => {
            if lasts {
                record_fallback(&root, &why);
            }
            fall_back(fork.as_deref(), &why)
        }
    }
}

/// Where a `--sandbox` command ran.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    /// The VM on the second machine.
    Vm,
    /// A fork on boat.dev.
    Boat,
    Here,
    /// No sandbox gave its exit status, and it mustn't run here.
    Nowhere,
}

struct RunRecord<'a> {
    on: Place,
    fork: Option<&'a str>,
    command: &'a [&'a str],
    commit: &'a str,
    started: &'a str,
    duration_ms: u64,
    exit: i32,
    /// Why it didn't run in a place before `on`, if one was tried.
    reason: Option<&'a str>,
}

fn format_run_record(record: &RunRecord<'_>) -> String {
    let fork = record.fork.map_or_else(|| "null".to_string(), quoted);
    let reason = record
        .reason
        .map_or_else(|| "null".to_string(), |why| quoted(&single_line(why)));
    let on = match record.on {
        Place::Vm => "vm",
        Place::Boat => "boat.dev",
        Place::Here => "here",
        Place::Nowhere => "nowhere",
    };
    format!(
        "{{\"on\":\"{on}\",\"fork\":{fork},\"command\":[{}],\"commit\":{},\"started\":{},\"duration_ms\":{},\"exit\":{},\"fallback\":{},\"reason\":{reason}}}\n",
        quoted_list(record.command),
        quoted(record.commit),
        quoted(record.started),
        record.duration_ms,
        record.exit,
        record.on == Place::Here,
    )
}

fn record_run(root: &Path, record: &RunRecord<'_>) {
    let dir = match lock::directory(root) {
        Ok(dir) => dir,
        Err(Problem(why)) => {
            say(&format!("couldn't write to {LOG_FILE}: {why}"));
            return;
        }
    };
    let path = dir.join(LOG_FILE);
    let line = format_run_record(record);
    if let Err(e) = append_locked(&path, &line) {
        say(&format!("couldn't write to {}: {e}", path.display()));
    }
}

fn append_locked(path: &Path, line: &str) -> io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.lock()?;
    file.write_all(line.as_bytes())?;
    let _ = file.unlock();
    Ok(())
}

fn elapsed_ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn result_exit(result: &Result<Verdict, Problem>) -> i32 {
    match result {
        Ok(Verdict::Pass) => 0,
        Ok(Verdict::Fail) => 1,
        Err(Problem(_)) => 2,
    }
}

fn utc_stamp(seconds: i64) -> String {
    format!(
        "{}:{:02}Z",
        work::stamp(seconds).trim_end_matches('Z'),
        seconds.rem_euclid(60)
    )
}

fn now_stamp() -> String {
    utc_stamp(work::now_seconds().unwrap_or(0))
}

fn quoted_list(items: &[&str]) -> String {
    items
        .iter()
        .map(|item| quoted(item))
        .collect::<Vec<_>>()
        .join(",")
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Records an active fork in a per-PID JSON file under `lock::directory` while
/// a `--sandbox` command runs, and removes the file when dropped.
struct ActiveFork {
    path: PathBuf,
}

impl ActiveFork {
    fn record(root: &Path, fork: &str, arguments: &[&str], commit: &str) -> Option<ActiveFork> {
        let dir = lock::directory(root).ok()?;
        let pid = process::id();
        let started = now_stamp();
        let body = format!(
            "{{\"fork\":{},\"command\":[{}],\"commit\":{},\"pid\":{pid},\"started\":{}}}\n",
            quoted(fork),
            quoted_list(arguments),
            quoted(commit),
            quoted(&started),
        );
        let path = dir.join(fork_file_name(pid));
        let tmp = dir.join(format!("{FORK_FILE_PREFIX}{pid}.json.tmp"));
        if fs::write(&tmp, body).is_ok() {
            if fs::rename(&tmp, &path).is_ok() {
                return Some(ActiveFork { path });
            }
            let _ = fs::remove_file(&tmp);
        }
        None
    }
}

impl Drop for ActiveFork {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn fork_file_name(pid: u32) -> String {
    format!("{FORK_FILE_PREFIX}{pid}.json")
}

/// The active fork metadata file path without creating the shared `xtask`
/// directory.
fn active_fork_path(root: &Path) -> Option<PathBuf> {
    lock::directory_path(root)
        .ok()
        .map(|dir| dir.join(fork_file_name(process::id())))
}

/// A recorded fallback from boat.dev, active for [`FALLBACK_SECONDS`].
struct Fallback {
    since: i64,
    why: String,
}

/// The fallback file path inside the shared `xtask` directory, without
/// creating that directory during read-only cooldown checks.
fn fallback_path(root: &Path) -> Option<PathBuf> {
    lock::directory_path(root)
        .ok()
        .map(|dir| dir.join(FALLBACK_FILE))
}

fn active_fallback(root: &Path) -> Option<Fallback> {
    let path = fallback_path(root)?;
    let text = fs::read_to_string(path).ok()?;
    let parsed = json::parse(&text).ok()?;
    let since = parsed.get("since").and_then(Json::as_u64)?;
    let since = i64::try_from(since).ok()?;
    let why = parsed.get("why").and_then(Json::as_str)?.to_string();
    let now = work::now_seconds().ok()?;
    let window = fallback_seconds();
    (now >= since && now - since < window).then_some(Fallback { since, why })
}

fn record_fallback(root: &Path, why: &str) {
    let Ok(now) = work::now_seconds() else {
        return;
    };
    let Ok(dir) = lock::directory(root) else {
        return;
    };
    let clean = single_line(why);
    let body = format!("{{\"since\":{now},\"why\":{}}}\n", quoted(&clean));
    let tmp = dir.join(format!("{FALLBACK_FILE}.{}", process::id()));
    let path = dir.join(FALLBACK_FILE);
    if fs::write(&tmp, body).is_ok() && fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

fn clear_fallback(root: &Path) {
    if let Some(path) = fallback_path(root) {
        let _ = fs::remove_file(path);
    }
}

/// The commit at `HEAD`, and `origin/main`, which the gate compares it with.
struct Commits {
    head: String,
    base: String,
}

/// The blob id of the setup script at `commit`, or `None` if there is none.
fn setup_at(root: &Path, commit: &str) -> Result<Option<String>, Problem> {
    let entry = base::git_text(root, &["ls-tree", commit, "--", SETUP])?;
    Ok(entry.split_whitespace().nth(2).map(str::to_string))
}

/// Why no fork gave the command's exit status, and the last fork made, if
/// any. A fallback `lasts` for 30 minutes unless `HEAD` alone caused it.
struct Unforked {
    fork: Option<String>,
    why: String,
    lasts: bool,
}

impl Unforked {
    fn lasting(fork: Option<String>, why: String) -> Unforked {
        Unforked {
            fork,
            why,
            lasts: true,
        }
    }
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
/// `commits`, when `setup`, the blob id of the setup script at `HEAD`, set
/// the warm sandbox up. Returns the fork id and exit status, or why no fork
/// gave an exit status. Only a transient error is tried again, and each try
/// looks for the warm sandbox again, because the nightly job may have
/// replaced it.
fn in_a_fork(
    root: &Path,
    commits: &Commits,
    setup: Option<&str>,
    arguments: &[&str],
) -> Result<(String, i32), Unforked> {
    let call_limit = call_timeout();
    let ready_limit = ready_timeout();
    let probe_limit = probe_timeout();
    let silence_limit = silence_timeout();
    signed_in(status_timeout()).map_err(|why| Unforked::lasting(None, why))?;
    let seconds = command_timeout();
    let settle_limit = settle_timeout();
    let lifetime = seconds
        .saturating_add(settle_limit)
        .saturating_add(MARGIN_SECONDS);
    let fork_path = active_fork_path(root);
    let mut last_fork = None;
    let mut last = String::new();
    for attempt in 1..=TRIES {
        let warm = match warm(call_limit) {
            Ok(Some(warm)) if setup.is_some() && warm.setup.as_deref() == setup => warm.id,
            Ok(Some(warm)) => {
                return Err(Unforked {
                    fork: last_fork,
                    why: format!(
                        "the warm sandbox {} wasn't set up with HEAD's {SETUP}",
                        warm.id
                    ),
                    lasts: false,
                });
            }
            Ok(None) => {
                let why = format!("no stopped sandbox is named {WARM}");
                return Err(Unforked::lasting(last_fork, why));
            }
            Err(Fail::Permanent(why)) => return Err(Unforked::lasting(last_fork, why)),
            Err(Fail::Transient(why)) => {
                say(&format!("try {attempt} of {TRIES} failed: {why}"));
                last = why;
                continue;
            }
        };
        let mut guard = Guard::start(fork_path.as_deref(), call_limit).map_err(|e| {
            Unforked::lasting(
                last_fork.clone(),
                format!("couldn't start the guard that deletes a fork: {e}"),
            )
        })?;
        let mut active_fork = None;
        let forked = fork(&warm, lifetime, ready_limit, &mut guard, |id| {
            last_fork = Some(id.to_string());
            active_fork = None;
            active_fork = ActiveFork::record(root, id, arguments, &commits.head);
        });
        let ended = match forked {
            Ok(fork) => {
                say(&format!(
                    "runs `cargo xtask {}` at {} in {fork}, a fork of {warm}",
                    arguments.join(" "),
                    commits.head
                ));
                let result = command(
                    &fork,
                    commits,
                    arguments,
                    settle_limit,
                    seconds,
                    probe_limit,
                    silence_limit,
                );
                Ok((fork, result))
            }
            Err(fail) => Err(fail),
        };
        guard.end(lifetime);
        drop(active_fork);
        match ended {
            Ok((fork, Ok(code))) => return Ok((fork, code)),
            Ok((fork, Err(why))) => return Err(Unforked::lasting(Some(fork), why)),
            Err(Fail::Permanent(why)) => return Err(Unforked::lasting(last_fork, why)),
            Err(Fail::Transient(why)) => {
                say(&format!(
                    "try {attempt} of {TRIES} to fork {warm} failed: {why}"
                ));
                last = why;
            }
        }
    }
    Err(Unforked::lasting(
        last_fork,
        format!("{TRIES} tries to fork the warm sandbox failed: {last}"),
    ))
}

fn command_timeout() -> u64 {
    override_u64(COMMAND_TIMEOUT_OVERRIDE, COMMAND_TIMEOUT_SECONDS).max(1)
}

fn settle_timeout() -> u64 {
    override_u64(SETTLE_TIMEOUT_OVERRIDE, SETTLE_TIMEOUT_SECONDS).max(1)
}

fn call_timeout() -> u64 {
    override_u64(CALL_TIMEOUT_OVERRIDE, CALL_TIMEOUT_SECONDS).max(1)
}

fn status_timeout() -> u64 {
    override_u64(STATUS_TIMEOUT_OVERRIDE, call_timeout()).max(1)
}

fn ready_timeout() -> u64 {
    override_u64(READY_TIMEOUT_OVERRIDE, READY_TIMEOUT_SECONDS).max(1)
}

fn created_timeout(ready_limit: u64) -> u64 {
    override_u64(CREATED_TIMEOUT_OVERRIDE, ready_limit).max(1)
}

fn probe_timeout() -> u64 {
    override_u64(PROBE_TIMEOUT_OVERRIDE, CALL_TIMEOUT_SECONDS).max(1)
}

fn silence_timeout() -> u64 {
    override_u64(SILENCE_OVERRIDE, SILENCE_SECONDS).max(1)
}

fn fallback_seconds() -> i64 {
    i64::try_from(override_u64(FALLBACK_OVERRIDE, FALLBACK_SECONDS)).unwrap_or(i64::MAX)
}

fn override_u64(variable: &str, default: u64) -> u64 {
    env::var(variable)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// Whether a `boat` failure may pass on a retry, or should fall back at once.
enum Fail {
    Transient(String),
    Permanent(String),
}

impl Fail {
    fn into_reason(self) -> String {
        match self {
            Fail::Transient(why) | Fail::Permanent(why) => why,
        }
    }
}

/// Classifies a `boat` error message. When the message is JSON, checks its
/// `code` field first and searches only its error/message values rather than
/// JSON keys. Only an error that can pass, such as a busy service, a lost
/// connection, or a replaced warm sandbox during `fork`, is tried again.
fn classify(why: String, forking: bool) -> Fail {
    let permanent_json_codes = [
        "unauthorized",
        "unauthenticated",
        "auth_required",
        "invalid_token",
        "token_expired",
        "session_expired",
        "payment_required",
        "billing_error",
        "subscription_cancelled",
        "subscription_canceled",
        "past_due",
        "plan_limit",
        "plan_required",
        "account_closed",
        "account_suspended",
        "forbidden",
        "permission_denied",
        "access_denied",
        "bad_request",
        "invalid_request",
    ];
    let transient_json_codes = [
        "no_ready_machine",
        "service_unavailable",
        "temporarily_unavailable",
        "overloaded",
        "rate_limit",
        "rate_limited",
        "rate_limit_exceeded",
        "too_many_requests",
        "timeout",
        "gateway_timeout",
        "bad_gateway",
        "internal_error",
        "internal_server_error",
    ];

    let parsed_json = json::parse(&why).ok().or_else(|| {
        why.find('{')
            .and_then(|start| json::parse(&why[start..]).ok())
    });
    let text = if let Some(parsed) = parsed_json {
        if let Some(code) = parsed.get("code").and_then(Json::as_str) {
            let code = code.to_ascii_lowercase();
            if permanent_json_codes.contains(&code.as_str()) {
                return Fail::Permanent(why);
            }
            if transient_json_codes.contains(&code.as_str()) || (forking && code == "not_found") {
                return Fail::Transient(why);
            }
        }
        let mut parts = Vec::new();
        for key in ["error", "message"] {
            if let Some(val) = parsed.get(key).and_then(Json::as_str) {
                parts.push(val);
            }
        }
        if parts.is_empty() {
            return Fail::Permanent(why);
        }
        parts.join(" ").to_ascii_lowercase()
    } else {
        why.to_ascii_lowercase()
    };

    let permanent_codes = ["400", "401", "402", "403", "422"];
    let permanent_phrases = [
        "unauthorized",
        "unauthenticated",
        "not signed in",
        "not logged in",
        "sign in",
        "sign-in",
        "login required",
        "please login",
        "session expired",
        "token expired",
        "invalid token",
        "invalid_token",
        "auth_required",
        "authentication",
        "payment",
        "billing",
        "subscription",
        "past_due",
        "past due",
        "insufficient credits",
        "insufficient credit",
        "insufficient balance",
        "insufficient funds",
        "wallet",
        "unpaid",
        "plan",
        "account closed",
        "account_closed",
        "suspended",
        "disabled",
        "banned",
        "forbidden",
        "permission",
        "access denied",
        "access_denied",
        "not allowed",
        "not permitted",
        "bad request",
        "invalid_request",
        "unknown flag",
        "unexpected argument",
        "unrecognized",
    ];
    if permanent_codes.iter().any(|code| has_code(&text, code))
        || permanent_phrases
            .iter()
            .any(|phrase| has_phrase(&text, phrase))
    {
        return Fail::Permanent(why);
    }
    let transient_codes = ["408", "429", "500", "502", "503", "504"];
    let transient_phrases = [
        "no_ready_machine",
        "no machine is ready",
        "service unavailable",
        "temporarily unavailable",
        "unavailable",
        "overloaded",
        "too many requests",
        "rate limit",
        "rate_limit",
        "bad gateway",
        "gateway timeout",
        "internal server error",
        "internal_error",
        "try again",
        "busy",
        "capacity",
        "connection reset",
        "connection refused",
        "connection closed",
        "connection aborted",
        "broken pipe",
        "unexpected eof",
        "reset by peer",
        "timed out",
        "timeout",
        "network",
        "dns",
        "could not resolve",
        "failed to connect",
        "connect error",
        "unreachable",
        "econnreset",
        "econnrefused",
        "etimedout",
        "enetunreach",
        "ehostunreach",
        "temporary failure",
        "tls handshake",
    ];
    let replaced_warm = forking
        && (has_code(&text, "404")
            || has_phrase(&text, "not_found")
            || has_phrase(&text, "not found"));
    if transient_codes.iter().any(|code| has_code(&text, code))
        || transient_phrases
            .iter()
            .any(|phrase| has_phrase(&text, phrase))
        || replaced_warm
    {
        Fail::Transient(why)
    } else {
        Fail::Permanent(why)
    }
}

/// Whether `phrase` appears in `text` on word boundaries, so `"plan"` does
/// not match `"planned"` and `"balance"` does not match `"balancer"`.
fn has_phrase(text: &str, phrase: &str) -> bool {
    let bytes = text.as_bytes();
    let mut start = 0;
    while let Some(offset) = text[start..].find(phrase) {
        let at = start + offset;
        let end = at + phrase.len();
        let before = at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
        let after = end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if !before && !after {
            return true;
        }
        start = at + 1;
    }
    false
}

/// Whether `code` appears in `text` as a standalone number, not inside a
/// longer number.
fn has_code(text: &str, code: &str) -> bool {
    let bytes = text.as_bytes();
    let mut start = 0;
    while let Some(offset) = text[start..].find(code) {
        let at = start + offset;
        let end = at + code.len();
        let before_digit = at > 0 && bytes[at - 1].is_ascii_digit();
        let after_digit = end < bytes.len() && bytes[end].is_ascii_digit();
        if !before_digit && !after_digit {
            return true;
        }
        start = at + 1;
    }
    false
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

fn read_all(mut reader: impl Read) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf);
    buf
}

enum Ran {
    Exited(Output),
    TimedOut,
}

/// Starts `boat <arguments>` in a process group of its own, with stdout and
/// stderr piped.
fn spawn_boat(
    arguments: &[&str],
) -> Result<(Child, ChildStdout, ChildStderr, group::Watcher), String> {
    let mut command = boat();
    command
        .args(arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, watcher) = group::start(&mut command).map_err(couldnt_run)?;
    let stdout = child.stdout.take().expect("the output is piped");
    let stderr = child.stderr.take().expect("the output is piped");
    Ok((child, stdout, stderr, watcher))
}

/// Runs `boat <arguments>` in a process group of its own for at most
/// `timeout`, stopping the whole group if the limit runs out.
fn run_bounded(arguments: &[&str], timeout: Duration) -> Result<Ran, String> {
    let (mut child, stdout, stderr, watcher) = spawn_boat(arguments)?;
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let err_thread = thread::spawn(move || read_all(stderr));
        let out = read_all(stdout);
        let err = err_thread.join().unwrap_or_default();
        let status = child.wait();
        let _ = tx.send((status, out, err));
    });
    let outcome = match rx.recv_timeout(timeout) {
        Ok((Ok(status), stdout, stderr)) => Ok(Ran::Exited(Output {
            status,
            stdout,
            stderr,
        })),
        Ok((Err(e), _, _)) => Err(format!("couldn't wait for `boat {}`: {e}", arguments[0])),
        Err(_) => Ok(Ran::TimedOut),
    };
    watcher.stop();
    let _ = worker.join();
    outcome
}

fn signed_in(timeout: u64) -> Result<(), String> {
    match signed_out_with(timeout)? {
        None => Ok(()),
        Some(status) => Err(format!(
            "`boat status --check` ended with {status}, so boat isn't signed in"
        )),
    }
}

/// Whether `boat status --check` says that boat is signed out, or why it
/// couldn't tell.
pub fn signed_out() -> Result<bool, Problem> {
    signed_out_with(status_timeout())
        .map(|status| status.is_some())
        .map_err(Problem)
}

/// The status `boat status --check` ended with when it says boat is signed
/// out, or none when boat is signed in.
fn signed_out_with(timeout: u64) -> Result<Option<process::ExitStatus>, String> {
    match run_bounded(&["status", "--check"], Duration::from_secs(timeout))? {
        Ran::Exited(output) if output.status.success() => Ok(None),
        Ran::Exited(output) => Ok(Some(output.status)),
        Ran::TimedOut => Err(format!(
            "`boat status --check` timed out after {timeout} seconds"
        )),
    }
}

/// Runs `boat <arguments>` for at most `timeout` seconds, and returns what it
/// printed, or why it failed.
fn call(arguments: &[&str], timeout: u64) -> Result<String, Fail> {
    match run_bounded(arguments, Duration::from_secs(timeout)) {
        Ok(Ran::Exited(output)) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(Ran::Exited(output)) => Err(classify(
            format!(
                "`boat {}` ended with {}: {}",
                arguments.join(" "),
                output.status,
                said(&output)
            ),
            false,
        )),
        Ok(Ran::TimedOut) => Err(Fail::Permanent(format!(
            "`boat {}` timed out after {timeout} seconds",
            arguments.join(" ")
        ))),
        Err(why) => Err(Fail::Permanent(why)),
    }
}

/// What `boat <arguments>` printed, as JSON.
fn answer(arguments: &[&str], timeout: u64) -> Result<Json, Fail> {
    let printed = call(arguments, timeout)?;
    json::parse(&printed)
        .map_err(|e| Fail::Permanent(format!("`boat {}` printed no JSON: {e}", arguments[0])))
}

/// A sandbox as `boat list` lists it, with its [`SETUP_LABEL`], if it has
/// one.
struct Listed {
    id: String,
    name: String,
    state: String,
    created: String,
    setup: Option<String>,
}

/// The sandboxes that `boat list` lists, given `states`, such as `--all`.
fn listed(states: &[&str], timeout: u64) -> Result<Vec<Listed>, Fail> {
    let arguments: Vec<&str> = (["list"].iter().chain(states).chain(&["--json"]))
        .copied()
        .collect();
    let listing = answer(&arguments, timeout)?;
    let text = |sandbox: &Json, key: &str| {
        let text = sandbox.get(key).and_then(Json::as_str);
        text.unwrap_or_default().to_string()
    };
    let label = |sandbox: &Json, key: &str| {
        let labels = sandbox.get("labels")?;
        labels.get(key)?.as_str().map(str::to_string)
    };
    let sandboxes = (listing.get("sandboxes").and_then(Json::as_arr)).unwrap_or_default();
    Ok(sandboxes
        .iter()
        .map(|sandbox| Listed {
            id: text(sandbox, "id"),
            name: text(sandbox, "name"),
            state: text(sandbox, "state"),
            created: text(sandbox, "createdAt"),
            setup: label(sandbox, SETUP_LABEL),
        })
        .filter(|sandbox| !sandbox.id.is_empty())
        .collect())
}

/// The warm sandbox, if there is one.
fn warm(timeout: u64) -> Result<Option<Listed>, Fail> {
    let warm = listed(&["--filter", "s"], timeout)?
        .into_iter()
        .filter(|sandbox| sandbox.name == WARM && sandbox.state == "stopped")
        .max_by(|a, b| a.created.cmp(&b.created));
    Ok(warm)
}

/// Forks `warm` with none of the account's stored secrets and no snapshots,
/// so that it is erased when it stops, at the end of its `lifetime`. Tells
/// `guard` the fork's id as soon as it is made, and returns the id once the
/// fork is ready.
fn fork(
    warm: &str,
    lifetime: u64,
    timeout: u64,
    guard: &mut Guard,
    mut on_created: impl FnMut(&str),
) -> Result<String, Fail> {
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
    ready(&arguments, timeout, true, |fork| {
        guard.watch(fork);
        on_created(fork);
    })
}

enum ReadyEvent {
    Line(String),
    Done(io::Result<process::ExitStatus>, Vec<u8>),
}

/// Runs `boat <arguments>`, which makes a sandbox, waits up to `timeout`
/// seconds until it is ready, and prints a line of JSON for each event. Tells
/// `created` the sandbox's id as soon as it is made, and returns the id once
/// the sandbox is ready.
fn ready(
    arguments: &[&str],
    timeout: u64,
    forking: bool,
    mut created: impl FnMut(&str),
) -> Result<String, Fail> {
    let (mut child, stdout, stderr, watcher) = spawn_boat(arguments).map_err(Fail::Permanent)?;
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let err_thread = thread::spawn(move || read_all(stderr));
        for line in lines(stdout) {
            if tx.send(ReadyEvent::Line(line)).is_err() {
                break;
            }
        }
        let err = err_thread.join().unwrap_or_default();
        let status = child.wait();
        let _ = tx.send(ReadyEvent::Done(status, err));
    });
    let call = arguments[0];
    let mut deadline = Instant::now() + Duration::from_secs(timeout);
    let (mut made, mut is_ready, mut why) = (None, false, None);
    let result = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(ReadyEvent::Line(line)) => {
                let event = json::parse(&line).unwrap_or(Json::Null);
                match kind(&event) {
                    Some("created") => {
                        if let Some(id) = event.get("id").and_then(Json::as_str) {
                            created(id);
                            made = Some(id.to_string());
                            let left = Duration::from_secs(created_timeout(timeout));
                            deadline = deadline.min(Instant::now() + left);
                        }
                    }
                    Some("ready") => is_ready = true,
                    Some("error") => why = Some(line),
                    _ => {}
                }
            }
            Ok(ReadyEvent::Done(Ok(status), err)) => {
                break match made {
                    Some(sandbox) if is_ready && status.success() => Ok(sandbox),
                    _ => {
                        let err = String::from_utf8_lossy(&err);
                        let err = err.trim();
                        let reason = why.unwrap_or_else(|| {
                            if err.is_empty() {
                                format!("`boat {call}` ended with {status}")
                            } else {
                                format!("`boat {call}` ended with {status}: {err}")
                            }
                        });
                        Err(classify(reason, forking))
                    }
                };
            }
            Ok(ReadyEvent::Done(Err(e), _)) => {
                break Err(Fail::Permanent(format!(
                    "couldn't wait for `boat {call}`: {e}"
                )));
            }
            Err(_) => {
                break Err(Fail::Permanent(format!(
                    "`boat {call}` timed out after {timeout} seconds"
                )));
            }
        }
    };
    watcher.stop();
    let _ = reader.join();
    result
}

/// How a command in a fork ended, as its `exit` frame says, or why no frame
/// said. One that a signal stopped has no exit status, and fails.
enum Ended {
    Exited(u64),
    Lost(String),
}

/// Waits until the home directory of `fork` has stopped moving, checks out
/// `HEAD` there, then runs `cargo xtask <arguments>` there for at most
/// `seconds`. Returns its exit status, which is 1 for one stopped at the
/// timeout, or why no command there gave one.
fn command(
    fork: &str,
    commits: &Commits,
    arguments: &[&str],
    settle_limit: u64,
    seconds: u64,
    probe_limit: u64,
    silence_limit: u64,
) -> Result<i32, String> {
    let lost = |why| format!("{fork} was lost before its command ended: {why}");
    for (step, argv, limit) in [
        (
            "the wait for the home directory",
            &["sh", "-c", SETTLE][..],
            settle_limit,
        ),
        ("the checkout of HEAD", &checkout(commits), MARGIN_SECONDS),
    ] {
        match exec(fork, argv, limit, probe_limit, silence_limit, Out::Stderr)? {
            Some(Ended::Exited(0)) => {}
            Some(Ended::Exited(code)) => {
                return Err(format!("{step} in {fork} ended with exit status {code}"));
            }
            Some(Ended::Lost(why)) => return Err(lost(why)),
            None => return Err(format!("{step} in {fork} took over {limit} seconds")),
        }
    }
    match exec(
        fork,
        &xtask(arguments),
        seconds,
        probe_limit,
        silence_limit,
        Out::Own,
    )? {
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

/// The arguments that trim disposable scratch artifacts from `target/` in a
/// sandbox's clone before snapshotting it.
fn clean() -> [&'static str; 3] {
    ["sh", "-c", CLEAN]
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

enum ExecEvent {
    Activity,
    Done(Ended),
}

enum ProbeFail {
    TimedOut,
    Failed(String),
}

impl ProbeFail {
    fn into_message(self, sandbox: &str) -> String {
        match self {
            ProbeFail::TimedOut => format!("boat.dev stopped answering for {sandbox}"),
            ProbeFail::Failed(why) => why,
        }
    }
}

/// Checks whether boat.dev and `sandbox` still answer by running `true` there
/// within `timeout`.
fn probe(sandbox: &str, timeout: Duration) -> Result<(), ProbeFail> {
    let secs = timeout.as_secs().max(1).to_string();
    let args = ["exec", sandbox, "--timeout", &secs, "--", "true"];
    match run_bounded(&args, timeout) {
        Ok(Ran::Exited(output)) if output.status.success() => Ok(()),
        Ok(Ran::Exited(output)) => Err(ProbeFail::Failed(format!(
            "`boat {}` ended with {}: {}",
            args.join(" "),
            output.status,
            said(&output)
        ))),
        Ok(Ran::TimedOut) => Err(ProbeFail::TimedOut),
        Err(why) => Err(ProbeFail::Failed(why)),
    }
}

/// Runs `argv` in `sandbox`, for at most `seconds`, and prints what it prints
/// as `to` says. When no frame arrives for `silence_limit` seconds, probes
/// `sandbox` within `probe_limit` seconds so a dead service or sandbox is
/// detected within 5 minutes while a busy command keeps its full timeout.
fn exec(
    sandbox: &str,
    argv: &[&str],
    seconds: u64,
    probe_limit: u64,
    silence_limit: u64,
    to: Out,
) -> Result<Option<Ended>, String> {
    let arguments: Vec<&str> = [
        "exec",
        sandbox,
        "--timeout",
        "0",
        "--stream",
        "--json",
        "--",
    ]
    .iter()
    .chain(argv)
    .copied()
    .collect();
    let (mut child, stdout, stderr, watcher) = spawn_boat(&arguments)?;
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let err_thread = thread::spawn(move || forward_stderr(stderr, to));
        let mut ended = relay(stdout, to, &tx);
        let err = err_thread.join().unwrap_or_default();
        let _ = child.wait();
        if let Ended::Lost(why) = &mut ended {
            let err = err.trim();
            if !err.is_empty() && why == "`boat exec` ended with no exit status" {
                *why = err.to_string();
            }
        }
        let _ = tx.send(ExecEvent::Done(ended));
    });
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let silence = Duration::from_secs(silence_limit);
    let probe_duration = Duration::from_secs(probe_limit);
    let mut silent_at = Instant::now() + silence;
    let result = loop {
        let now = Instant::now();
        if now >= deadline {
            break None;
        }
        let wait_until = deadline.min(silent_at);
        match rx.recv_timeout(wait_until.saturating_duration_since(now)) {
            Ok(ExecEvent::Activity) => {
                silent_at = Instant::now() + silence;
            }
            Ok(ExecEvent::Done(ended)) => break Some(ended),
            Err(RecvTimeoutError::Disconnected) => {
                break Some(Ended::Lost(
                    "`boat exec` ended with no exit status".to_string(),
                ));
            }
            Err(RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                if now >= deadline {
                    break None;
                }
                let left = deadline.saturating_duration_since(now);
                let limit = probe_duration.min(left);
                if limit.is_zero() {
                    break None;
                }
                match probe(sandbox, limit) {
                    Ok(()) => {
                        silent_at = Instant::now() + silence;
                    }
                    Err(ProbeFail::TimedOut) if Instant::now() >= deadline => {
                        break None;
                    }
                    Err(probe_err) => {
                        let mut finished = None;
                        while let Ok(event) = rx.try_recv() {
                            if let ExecEvent::Done(ended) = event {
                                finished = Some(ended);
                            }
                        }
                        if let Some(ended) = finished {
                            break Some(ended);
                        }
                        break Some(Ended::Lost(probe_err.into_message(sandbox)));
                    }
                }
            }
        }
    };
    watcher.stop();
    let _ = worker.join();
    Ok(result)
}

/// Prints what each frame of `boat exec` says the command printed, as `to`
/// says, until the output ends, and returns how the command ended.
fn relay(out: impl Read, to: Out, events: &Sender<ExecEvent>) -> Ended {
    let (mut ended, mut why) = (None, None);
    // What each stream printed after its last whole line, when lines are
    // marked.
    let mut unended = [String::new(), String::new()];
    for line in lines(out) {
        let _ = events.send(ExecEvent::Activity);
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

/// Forwards `boat exec`'s own stderr line by line (marked in `Out::Marked`)
/// while capturing a copy for any `Ended::Lost` reason. Reading lines keeps
/// UTF-8 intact and avoids interleaving mid-line with `relay`.
fn forward_stderr(reader: impl Read, to: Out) -> String {
    let mut kept = String::new();
    for line in lines(reader) {
        if !kept.is_empty() {
            kept.push('\n');
        }
        kept.push_str(&line);
        match to {
            Out::Marked => say(&line),
            Out::Own | Out::Stderr => {
                let mut err = io::stderr().lock();
                let _ = err
                    .write_all(format!("{line}\n").as_bytes())
                    .and_then(|()| err.flush());
            }
        }
    }
    kept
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
/// worker's harness can stop each process in the command's session, and each
/// process that descends from the command by parent, so the guard runs in a
/// session of its own and outside the command's process tree, as a merge's
/// supervisor does. Only `xtask` holds the other end of its input, so the
/// input ends when `xtask` does. If the machine stops as well, the fork's
/// lifetime ends it.
struct Guard {
    input: ChildStdin,
    said: BufReader<ChildStdout>,
    /// How many seconds the delete gets.
    timeout: u64,
    fork: Option<String>,
}

impl Guard {
    /// Starts before the fork, and returns once the guard is out of reach of
    /// what stops the command, so that no fork is made unguarded.
    fn start(fork_file: Option<&Path>, timeout: u64) -> io::Result<Guard> {
        let mut setsid = Command::new("setsid")
            .args(["--fork", "sh", "-c", GUARD, "sh"])
            .arg(fork_file.unwrap_or(Path::new("")))
            .arg(timeout.to_string())
            .env(NO_UPDATE, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let input = setsid.stdin.take().expect("stdin is piped");
        let mut said = BufReader::new(setsid.stdout.take().expect("stdout is piped"));
        // The guard descends from `xtask` until `setsid` ends, and is in the
        // command's session until it runs its script.
        let status = setsid.wait()?;
        if !status.success() || said.read_line(&mut String::new())? == 0 {
            return Err(io::Error::other(format!(
                "`setsid --fork` ended with {status}, and no guard started"
            )));
        }
        Ok(Guard {
            input,
            said,
            timeout,
            fork: None,
        })
    }

    fn watch(&mut self, fork: &str) {
        let _ = self.input.write_all(format!("{fork}\n").as_bytes());
        self.fork = Some(fork.to_string());
    }

    /// Deletes the fork, if one was made, and waits until the guard is done.
    fn end(self, lifetime: u64) {
        let Guard {
            input,
            mut said,
            timeout,
            fork,
        } = self;
        drop(input);
        let mut status = String::new();
        let _ = said.read_to_string(&mut status);
        let how = match status.trim() {
            "0" => return,
            code if KILLED.contains(&code) => format!("timed out after {timeout} seconds"),
            _ => "failed".to_string(),
        };
        if let Some(fork) = fork {
            say(&format!(
                "`boat delete {fork}` {how}, so if {fork} is still there, its lifetime of {lifetime} seconds ends it"
            ));
        }
    }
}

pub mod vm {
    //! The VM on the owner's second Linux machine, where `--sandbox` runs a
    //! command before it tries boat.dev, as Worker in HARNESS.md says. Each call
    //! sends [`SCRIPT`] over SSH, and reads what the script says from its stderr.
    //! No message here names the machine, because workers quote messages in PRs.

    use super::{
        COMMAND_TIMEOUT_OVERRIDE, Commits, Out, READY_TIMEOUT_OVERRIDE, SETUP, checkout, clean,
        command_timeout, lines, override_u64, pass_on, setup_at, xtask,
    };
    use crate::limit::{self, Deadline};
    use crate::{Problem, Verdict, base, group, lock};
    use std::fs;
    use std::io::{self, Read, Write};
    use std::path::Path;
    use std::process::{self, ChildStdin, Command, Stdio};
    use std::sync::mpsc::{self, RecvTimeoutError, Sender};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    /// The file in the shared `xtask` directory that holds the machine's SSH
    /// name. Without it, there is no second machine.
    const HOST_FILE: &str = "sandbox-host";
    /// What runs on the machine. It says there how to call it, and what it says.
    const SCRIPT: &str = include_str!("../../harness/sandbox/vm.sh");
    /// How long the VM may take to start, for a check. It takes about 15 seconds.
    const READY_SECONDS: u64 = 2 * 60;
    /// How often the script hears that `xtask` still runs. It stops the VM after
    /// a minute without a word, and at once when the connection closes.
    const ALIVE: Duration = Duration::from_secs(10);
    /// How much longer than its command a check's VM may live, once started.
    const MARGIN_SECONDS: u64 = 60;
    /// How long the script may take to end, once the command has.
    const END: Duration = Duration::from_secs(30);
    /// Starts each line that a build's VM prints, as [`super::MARK`] does for a
    /// line from boat.dev.
    const MARK: &str = "vm: ";
    /// The step whose exit status is the command's own.
    const COMMAND: &str = "the command";
    const GATE: &str = "the gate on main";
    /// No password prompt, no forwarding of an agent or a port, no connection
    /// shared with another `ssh`, and nothing said, because what `ssh` says names
    /// the machine. A connection that stops answering is lost in 15 seconds.
    const SSH: [&str; 16] = [
        "-q",
        "-a",
        "-x",
        "-T",
        "-S",
        "none",
        "-o",
        "BatchMode=yes",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ConnectTimeout=5",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=3",
    ];

    /// The machine's SSH name, if the owner has given one.
    pub(super) fn host(root: &Path) -> Option<String> {
        let path = lock::directory_path(root).ok()?.join(HOST_FILE);
        let name = fs::read_to_string(path).ok()?.trim().to_string();
        (!name.is_empty()).then_some(name)
    }

    /// Runs `cargo xtask <arguments>` in the VM at `commits`, on the warm disk
    /// that `setup`, the blob id of the setup script at `HEAD`, set up. Returns
    /// its exit status, which is 1 for one stopped at the timeout, or why the VM
    /// gave none.
    pub(super) fn check(
        host: &str,
        commits: &Commits,
        setup: Option<&str>,
        arguments: &[&str],
    ) -> Result<i32, String> {
        let setup = setup.ok_or_else(|| format!("HEAD has no {SETUP}"))?;
        let seconds = command_timeout();
        let ready = override_u64(READY_TIMEOUT_OVERRIDE, READY_SECONDS).max(1);
        let steps = [
            ("the checkout of HEAD", words(&checkout(commits))),
            (COMMAND, words(&xtask(arguments))),
        ];
        let vm = Vm {
            mode: "check",
            setup,
            lifetime: ready.saturating_add(seconds).saturating_add(MARGIN_SECONDS),
            ready,
            seconds,
            to: Out::Own,
        };
        match vm.run(host, &steps) {
            End::Exited { step, code, .. } if step == COMMAND => Ok(code),
            End::Exited { step, code, .. } => Err(format!(
                "{step} in the VM on the second machine ended with exit status {code}"
            )),
            End::OutOfTime => {
                super::say(&format!(
                    "`cargo xtask {}` in the VM stopped at the {seconds} second timeout, which {COMMAND_TIMEOUT_OVERRIDE} sets",
                    arguments.join(" ")
                ));
                Ok(1)
            }
            End::Refused(why) | End::Lost(why) => Err(why),
        }
    }

    /// Makes the machine's warm disk again at `commit`, which is `main`, as
    /// [`super::build`] makes the warm sandbox, by `deadline`. The disk before it
    /// stays until the gate has passed on the new one. There is nothing to build
    /// without a machine or a setup script, or when the machine is busy, off,
    /// full, or unreachable.
    pub fn build(
        root: &Path,
        commit: &str,
        deadline: Deadline,
    ) -> Result<Option<Verdict>, Problem> {
        let (Some(host), Some(setup)) = (host(root), setup_at(root, commit)?) else {
            return Ok(None);
        };
        let script = base::git_text(root, &["cat-file", "blob", &setup])?;
        let main = Commits {
            head: commit.to_string(),
            base: commit.to_string(),
        };
        // From a file, as the script says.
        let set_up = format!(
            "printf %s {} > \"$HOME/setup.sh\" && sh \"$HOME/setup.sh\" && rm \"$HOME/setup.sh\"",
            limit::quote(&script)
        );
        let steps = [
            ("the setup", set_up),
            ("the checkout of main", words(&checkout(&main))),
            (GATE, words(&xtask(&["gate"]))),
            ("the cleanup", words(&clean())),
        ];
        let left = deadline.limit(u64::MAX)?;
        let vm = Vm {
            mode: "build",
            setup: &setup,
            lifetime: left,
            ready: left,
            seconds: left,
            to: Out::Marked,
        };
        let stays = "the second machine's warm disk stays as it was, because";
        match vm.run(&host, &steps) {
            End::Exited { warm: true, .. } => {
                super::say("the second machine has a new warm disk");
                Ok(Some(Verdict::Pass))
            }
            End::Exited { step, code, .. } if step == GATE && code != 0 => {
                super::say(&format!("{stays} {GATE} failed there"));
                Ok(Some(Verdict::Fail))
            }
            End::Exited { code: 0, .. } => Err(Problem(format!(
                "{stays} the VM didn't shut down after the gate had passed"
            ))),
            End::Exited { step, code, .. } => Err(Problem(format!(
                "{stays} {step} there ended with exit status {code}"
            ))),
            End::Refused(why) => {
                super::say(&format!("{stays} {why}"));
                Ok(None)
            }
            End::Lost(why) => Err(Problem(format!("{stays} {why}"))),
            End::OutOfTime => Err(Problem(format!("{stays} it ran into the night's limit"))),
        }
    }

    /// A run of the script.
    pub(super) struct Vm<'a> {
        pub(super) mode: &'a str,
        /// The blob id of the setup script that names the warm disk.
        pub(super) setup: &'a str,
        /// How many seconds the machine lets the VM live.
        pub(super) lifetime: u64,
        /// How many seconds the VM may take to start.
        pub(super) ready: u64,
        /// How many seconds the steps get, once it has.
        pub(super) seconds: u64,
        pub(super) to: Out,
    }

    /// How a run of the script ended.
    pub(super) enum End {
        /// The last `step` that started ended with `code`, and the disk is the
        /// `warm` one now.
        Exited {
            step: String,
            code: i32,
            warm: bool,
        },
        /// The machine started nothing, couldn't be reached, or had its checks
        /// turned off as this one ran.
        Refused(String),
        Lost(String),
        OutOfTime,
    }

    pub(super) enum Event {
        /// A line that the script said, without its token.
        Said(String),
        /// Any other line on stderr.
        Printed(String),
        Closed,
    }

    impl Vm<'_> {
        /// Runs each of `steps`, a name and a line for the guest's shell, until
        /// one fails. However this ends, the script's input ends with it, and the
        /// VM with that.
        fn run(&self, host: &str, steps: &[(&str, String)]) -> End {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |time| time.as_nanos());
            let token = format!("agent-plus-check-{}-{nanos}", process::id());
            let program: Vec<String> = steps
                .iter()
                .map(|(name, line)| format!("echo '{token} step {name}' >&2 && {line}"))
                .collect();
            let lifetime = self.lifetime.to_string();
            let remote = words(&[
                "bash",
                "-c",
                SCRIPT,
                "vm",
                self.mode,
                &token,
                self.setup,
                &lifetime,
                &program.join(" && "),
            ]);
            let mut command = Command::new("ssh");
            command
                .args(SSH)
                .args(["--", host, &remote])
                .stdin(Stdio::piped())
                .stdout(match self.to {
                    Out::Own => Stdio::inherit(),
                    Out::Stderr | Out::Marked => Stdio::piped(),
                })
                .stderr(Stdio::piped());
            let (mut child, watcher) = match group::start(&mut command) {
                Ok(started) => started,
                Err(e) => return End::Refused(format!("couldn't run `ssh`: {e}")),
            };
            let alive = keep_alive(child.stdin.take().expect("the input is piped"));
            let printed = child.stdout.take().map(|stdout| {
                let to = self.to;
                thread::spawn(move || lines(stdout).for_each(|line| print(&line, to)))
            });
            let stderr = child.stderr.take().expect("stderr is piped");
            let (tx, rx) = mpsc::channel();
            let reader = thread::spawn(move || read(stderr, &token, &tx));
            let end = self.follow(&rx);
            drop(alive);
            watcher.stop();
            let _ = child.wait();
            let _ = reader.join();
            if let Some(printed) = printed {
                let _ = printed.join();
            }
            end
        }

        /// Follows what the script says until it ends, or a limit runs out.
        pub(super) fn follow(&self, events: &mpsc::Receiver<Event>) -> End {
            let mut limit = Instant::now() + Duration::from_secs(self.ready);
            let (mut started, mut warm) = (false, false);
            let (mut step, mut last) = (String::new(), None);
            let mut code = None;
            loop {
                let left = limit.saturating_duration_since(Instant::now());
                // A VM that never stops printing doesn't put its limit off.
                let event = if left.is_zero() {
                    Err(RecvTimeoutError::Timeout)
                } else {
                    events.recv_timeout(left)
                };
                let said = match event {
                    Ok(Event::Said(said)) => said,
                    Ok(Event::Printed(line)) => {
                        print(&line, if started { self.to } else { Out::Marked });
                        last = Some(line);
                        continue;
                    }
                    Ok(Event::Closed) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) if code.is_some() => break,
                    Err(RecvTimeoutError::Timeout) if started => return End::OutOfTime,
                    Err(RecvTimeoutError::Timeout) => {
                        return End::Lost(format!(
                            "the VM on the second machine didn't start in {} seconds",
                            self.ready
                        ));
                    }
                };
                let (word, rest) = said.split_once(' ').unwrap_or((&said, ""));
                match word {
                    // Checks turned off after the end don't undo it. A build isn't over
                    // until its disk is the warm one.
                    "refused" if code.is_none() || (self.mode == "build" && !warm) => {
                        return End::Refused(format!("the second machine is out: {rest}"));
                    }
                    "started" => {
                        started = true;
                        limit = Instant::now() + Duration::from_secs(self.seconds);
                    }
                    "step" => step = rest.to_string(),
                    "ended" => {
                        code = rest.parse().ok();
                        // A build still shuts the VM down, in the time it has.
                        if self.mode == "check" {
                            limit = Instant::now() + END;
                        }
                    }
                    "used" => super::say(&used(rest)),
                    "warm" => warm = true,
                    _ => {}
                }
            }
            match code {
                Some(code) => End::Exited { step, code, warm },
                None if started => End::Lost(
                    "the VM on the second machine was lost before its command ended".to_string(),
                ),
                None => match last {
                    Some(why) => {
                        End::Lost(format!("the VM on the second machine didn't start: {why}"))
                    }
                    None => End::Refused("couldn't reach the second machine".to_string()),
                },
            }
        }
    }

    /// `words` as one line for a shell.
    fn words(words: &[&str]) -> String {
        let quoted: Vec<String> = words.iter().map(|word| limit::quote(word)).collect();
        quoted.join(" ")
    }

    /// Writes a line to `input` now and then, until the sender it returns is
    /// dropped, or nothing reads the input.
    fn keep_alive(mut input: ChildStdin) -> Sender<()> {
        let (alive, ended) = mpsc::channel();
        thread::spawn(move || {
            while input.write_all(b"\n").is_ok()
                && ended.recv_timeout(ALIVE) == Err(RecvTimeoutError::Timeout)
            {}
        });
        alive
    }

    /// Sends each line of `stderr`, told apart by `token`. A line that a program
    /// left unended can come before the token.
    fn read(stderr: impl Read, token: &str, events: &Sender<Event>) {
        for line in lines(stderr) {
            let (printed, said) = match line.split_once(token) {
                Some((before, said)) => (before, Some(said.trim())),
                None => (line.as_str(), None),
            };
            if said.is_none() || !printed.is_empty() {
                let _ = events.send(Event::Printed(printed.to_string()));
            }
            if let Some(said) = said {
                let _ = events.send(Event::Said(said.to_string()));
            }
        }
        let _ = events.send(Event::Closed);
    }

    /// Prints a line of the VM's as `to` says, which is stderr for one that isn't
    /// marked, because the command's stdout goes to its own.
    fn print(line: &str, to: Out) {
        let mark = match to {
            Out::Marked => MARK,
            Out::Own | Out::Stderr => "",
        };
        pass_on(io::stderr().lock(), &format!("{mark}{line}\n"));
    }

    /// Says what the VM took, from its most memory in bytes and its CPU time in
    /// microseconds.
    fn used(said: &str) -> String {
        let mut numbers = said.split(' ').map(|word| word.parse().unwrap_or(0));
        let mut next = || numbers.next().unwrap_or(0u64);
        let (memory, cpu) = (next() >> 20, next() / 60_000_000);
        format!("the VM took at most {memory} MiB of memory, and {cpu} minutes of CPU time")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        COMMAND_TIMEOUT_SECONDS, Fail, MARGIN_SECONDS, Out, Place, RunRecord,
        SETTLE_TIMEOUT_SECONDS, classify, format_run_record, has_code, vm,
    };
    use crate::json::{self, Json};
    use std::fs;
    use std::sync::mpsc;

    #[test]
    fn harness_md_gives_the_command_timeout_and_a_forks_lifetime() {
        let root = crate::workspace::root().unwrap();
        let text = fs::read_to_string(root.join("HARNESS.md")).unwrap();
        let timeout = COMMAND_TIMEOUT_SECONDS / 60;
        let margin = MARGIN_SECONDS / 60;
        let lifetime = timeout + SETTLE_TIMEOUT_SECONDS / 60 + margin;
        for start in [
            format!("| Sandbox command timeout | {timeout} minutes ("),
            format!(
                "| Sandbox lifetime | The sandbox command timeout, the wait for the home directory, and {margin} minutes ({lifetime} minutes) for a fork,"
            ),
        ] {
            let found = text.lines().any(|line| line.starts_with(&start));
            assert!(found, "no row starts with `{start}`");
        }
    }

    #[test]
    fn a_vm_that_never_stops_printing_still_runs_out_of_time() {
        let (print, events) = mpsc::channel();
        let vm = vm::Vm {
            mode: "check",
            setup: "",
            lifetime: 0,
            ready: 0,
            seconds: 0,
            to: Out::Own,
        };
        print.send(vm::Event::Said("started".to_string())).unwrap();
        print.send(vm::Event::Printed("noise".to_string())).unwrap();
        // The limit is over before the first event is read.
        assert!(matches!(vm.follow(&events), vm::End::Lost(_)));
        assert_eq!(events.try_iter().count(), 2);
    }

    #[test]
    fn format_run_record_writes_single_line_json() {
        let line = format_run_record(&RunRecord {
            on: Place::Here,
            fork: None,
            command: &["run", "sh", "-c", "echo \"hi\""],
            commit: "abc123",
            started: "2026-12-14T18:05:12Z",
            duration_ms: 42,
            exit: 1,
            reason: Some("line 1\n  line \"2\""),
        });
        assert!(line.ends_with('\n'));
        assert_eq!(line.trim_end().lines().count(), 1);
        let parsed = json::parse(line.trim_end()).expect("valid JSON");
        assert_eq!(parsed.get("on").and_then(Json::as_str), Some("here"));
        assert_eq!(parsed.get("fork"), Some(&Json::Null));
        assert_eq!(parsed.get("commit").and_then(Json::as_str), Some("abc123"));
        assert_eq!(parsed.get("duration_ms").and_then(Json::as_u64), Some(42));
        assert_eq!(parsed.get("exit").and_then(Json::as_u64), Some(1));
        assert_eq!(parsed.get("fallback").and_then(Json::as_bool), Some(true));
        assert_eq!(
            parsed.get("reason").and_then(Json::as_str),
            Some("line 1 line \"2\"")
        );
    }

    #[test]
    fn has_code_matches_only_standalone_numbers() {
        assert!(has_code("http 503 service unavailable", "503"));
        assert!(has_code("{\"status\":402}", "402"));
        assert!(!has_code("bx_14019", "401"));
        assert!(!has_code("port 54020", "402"));
    }

    #[test]
    fn classify_retries_only_transient_errors() {
        let transient = [
            "{\"code\":\"no_ready_machine\",\"error\":\"no machine is ready\"}",
            "{\"code\":\"service_unavailable\",\"plan\":\"pro\",\"error\":\"temporarily busy\"}",
            "`boat list --filter s --json` ended with exit status: 1: {\"code\":\"service_unavailable\",\"plan\":\"pro\",\"error\":\"temporarily busy\"}",
            "HTTP 503 Service Unavailable",
            "HTTP 429 Too Many Requests",
            "error: connection reset by peer",
            "connection closed: context canceled",
            "request timed out",
            "insufficient capacity",
            "load balancer 502",
            "planned maintenance: service unavailable",
            "login.boat.dev: connection refused",
            "503 try again or upgrade",
        ];
        for msg in transient {
            assert!(
                matches!(classify(msg.to_string(), false), Fail::Transient(_)),
                "expected transient: {msg}"
            );
        }
        let permanent = [
            "HTTP 401: sign-in expired",
            "HTTP 402: payment required",
            "HTTP 403: permission denied",
            "your plan does not allow more sandboxes",
            "account closed",
            "HTTP 401 unauthorized: connection timeout",
            "{\"code\":\"payment_required\",\"error\":\"try again after updating card\"}",
            "something completely unexpected",
        ];
        for msg in permanent {
            assert!(
                matches!(classify(msg.to_string(), true), Fail::Permanent(_)),
                "expected permanent: {msg}"
            );
        }
        // A 404 is transient only during `fork`, when the warm sandbox may
        // have been replaced concurrently.
        assert!(matches!(
            classify("HTTP 404 not found".to_string(), true),
            Fail::Transient(_)
        ));
        assert!(matches!(
            classify("HTTP 404 not found".to_string(), false),
            Fail::Permanent(_)
        ));
    }
}
