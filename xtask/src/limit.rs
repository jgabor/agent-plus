//! Runs a program that can run away as one contained job, with limits on its
//! memory and its time.
//!
//! A mutant can allocate without end, and one took a whole session down with it
//! before these limits existed. The job is a systemd scope because nothing less
//! covers it: `ulimit` counts each process alone, and `cargo mutants` starts
//! its workers in process groups of their own. If there's no scope, nothing
//! runs.
//!
//! A job joins the slice of the process that starts it, so limits set on that
//! slice reach it too. A caller in no slice of the user manager, such as a
//! GitHub-hosted runner, gets the user manager's default slice instead.
//!
//! A job started inside a job keeps its own limit, and doesn't count against
//! the enclosing one. Each scope is a new unit in the same slice, so the two
//! are siblings, and a scope can't hold another unit. Only a slice can, so
//! a shared limit would need a slice for every job, set up and cleaned up
//! apart from `systemd-run`, in a way that holds if `xtask` dies. It would also
//! change what going over the limit does: the kernel picks from every job in
//! the slice, so a job that stayed small can die for a nested one.
//!
//! That cost buys little. A runaway still dies at its own job's limit, and
//! only the total can pass one limit: it can reach one for each job alive at
//! once. Jobs nest when a test of `xtask` runs `xtask`, which is small, when
//! someone wraps a step, as in `cargo xtask run cargo xtask gate`, and when the
//! mutation step runs each test binary as a job of its own.
//!
//! macOS has no systemd, and nothing else there limits the memory of a whole
//! process tree: `setrlimit` and launchd's limits count each process alone. So
//! a job there runs as a plain child, without a memory limit, and says so on
//! stderr. A job with a time limit is refused there, and that leaves fuzzing
//! and mutation to Linux.

use crate::Problem;
use crate::lock::Hold;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// For the whole job. A process that takes it over the limit is killed, and the
/// others go on, so a runaway test fails. A job from `job_script` dies whole.
const MEMORY: &str = "8G";
/// Replaces `MEMORY`, so that a test needn't allocate that much.
const MEMORY_OVERRIDE: &str = "XTASK_MEMORY_MAX";
/// What a job gets to wind down, once the time limit has asked it to stop.
const STOP_SECONDS: u64 = 30;

/// When the steps of a run must end, so that what comes after them keeps its
/// share of the run's limit.
#[derive(Clone, Copy)]
pub struct Deadline {
    end: Instant,
}

impl Deadline {
    /// `seconds` from now, less the `kept` seconds that follow the steps.
    pub fn after(seconds: u64, kept: u64) -> Deadline {
        Deadline::from(Instant::now(), seconds, kept)
    }

    fn from(start: Instant, seconds: u64, kept: u64) -> Deadline {
        Deadline {
            end: start + Duration::from_secs(seconds.saturating_sub(kept)),
        }
    }

    /// `own`, or the whole seconds left, whichever is shorter. A step that
    /// starts with none left can't run.
    pub fn limit(&self, own: u64) -> Result<u64, Problem> {
        self.limit_at(Instant::now(), own)
            .ok_or_else(|| Problem("no time is left before the night's limit".to_string()))
    }

    fn limit_at(&self, now: Instant, own: u64) -> Option<u64> {
        let left = self.end.saturating_duration_since(now).as_secs();
        (left > 0).then_some(own.min(left))
    }
}

pub struct Finished {
    pub status: ExitStatus,
    pub timed_out: bool,
}

/// How long a step may run: `variable` if it is set, or else `default`.
pub fn seconds(variable: &str, default: u64) -> Result<u64, Problem> {
    let Some(value) = env::var_os(variable) else {
        return Ok(default);
    };
    value
        .to_str()
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| Problem(format!("{variable} must be a whole number of seconds")))
}

/// A command that runs `program` as a contained job, with a limit on its memory
/// and, if `limit` is given, on its seconds. The job replaces `systemd-run`, so
/// the command's exit status is the job's. Without a systemd user session
/// `systemd-run` fails and the job doesn't start.
#[cfg(not(target_os = "macos"))]
pub fn scope(
    program: impl AsRef<OsStr>,
    arguments: &[impl AsRef<OsStr>],
    limit: Option<u64>,
) -> Result<Command, Problem> {
    let mut command = Command::new("systemd-run");
    command
        .args(options(limit, "continue")?)
        .arg("--")
        .arg(program)
        .args(arguments);
    Ok(command)
}

/// A command that runs `program` as a plain child, because macOS has nothing
/// that limits the memory of a whole process tree. It says so on stderr, and
/// refuses a time limit, which only a scope can hold if `xtask` dies.
#[cfg(target_os = "macos")]
pub fn scope(
    program: impl AsRef<OsStr>,
    arguments: &[impl AsRef<OsStr>],
    limit: Option<u64>,
) -> Result<Command, Problem> {
    let program = program.as_ref();
    if limit.is_some() {
        return Err(Problem(format!(
            "couldn't run `{}` with a time limit: macOS has no systemd scope",
            program.to_string_lossy()
        )));
    }
    eprintln!(
        "note: `{}` runs without a memory limit, because macOS has none that covers a process tree",
        program.to_string_lossy()
    );
    let mut command = Command::new(program);
    command.args(arguments);
    Ok(command)
}

/// Why `command`, from `scope`, couldn't start. It names the program that
/// failed, which is `systemd-run`, or the job's own program on macOS, where
/// nothing wraps it.
pub fn couldnt_start(command: &Command, error: io::Error) -> Problem {
    let program = command.get_program().to_string_lossy();
    Problem(format!("couldn't run `{program}`: {error}"))
}

/// A shell script that runs its arguments as a job of its own. Going over the
/// job's memory limit kills the whole job at once. Otherwise the kernel can
/// kill a process and leave its children running, or pick the script's caller.
/// The job is stopped with the job that ran the script, which keeps its time
/// limit. Its core limit is 1 byte, because mutants crash on purpose: when
/// `core_pattern` is a pipe, the kernel skips the dump at that limit, where at
/// 0 it still records the crash. `prlimit` counts in bytes, and a scope keeps
/// the limit of the process that starts it.
pub fn job_script() -> Result<String, Problem> {
    let options: Vec<String> = options(None, "kill")?.iter().map(|o| quote(o)).collect();
    Ok(format!(
        "#!/bin/sh\nouter=\"$(basename \"$(cut -d: -f3 /proc/self/cgroup)\")\"\nexec prlimit --core=1 systemd-run {} -p \"BindsTo=$outer\" -p \"After=$outer\" -- \"$@\"\n",
        options.join(" ")
    ))
}

fn options(limit: Option<u64>, out_of_memory: &str) -> Result<Vec<String>, Problem> {
    let mut options: Vec<String> = ["--user", "--scope", "--quiet", "--collect"]
        .map(String::from)
        .to_vec();
    options.push("--expand-environment=no".to_string());
    // A job from `job_script` starts inside a job from here, so it inherits
    // exactly when this process can.
    if fs::read_to_string("/proc/self/cgroup").is_ok_and(|cgroup| in_user_manager(&cgroup)) {
        options.push("--slice-inherit".to_string());
    }
    for property in [
        format!("MemoryMax={}", memory()?),
        "MemorySwapMax=0".to_string(),
        format!("OOMPolicy={out_of_memory}"),
    ] {
        options.push("-p".to_string());
        options.push(property);
    }
    if let Some(limit) = limit {
        for property in [
            format!("RuntimeMaxSec={limit}"),
            format!("TimeoutStopSec={STOP_SECONDS}"),
        ] {
            options.push("-p".to_string());
            options.push(property);
        }
    }
    Ok(options)
}

/// Whether `cgroup`, as `/proc/self/cgroup` gives it, runs under a user
/// manager, below any slices of the system's. Anywhere else, as in a system
/// service or a cgroup namespace, `systemd-run --slice-inherit` finds no slice
/// and refuses to start the job.
fn in_user_manager(cgroup: &str) -> bool {
    cgroup
        .lines()
        .filter_map(|line| line.strip_prefix("0::"))
        .any(|path| {
            path.split('/')
                .find(|part| !part.is_empty() && !part.ends_with(".slice"))
                .is_some_and(|part| part.starts_with("user@") && part.ends_with(".service"))
        })
}

/// Quotes `word` for `sh`.
fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// An empty `MemoryMax=` would mean no limit at all, so it's refused.
fn memory() -> Result<String, Problem> {
    let Some(value) = env::var_os(MEMORY_OVERRIDE) else {
        return Ok(MEMORY.to_string());
    };
    value
        .to_str()
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .ok_or_else(|| Problem(format!("{MEMORY_OVERRIDE} must be a size, such as 64M")))
}

/// Every process that this one started, and theirs, held still until this
/// drops. A process whose parent ended before the pause began has left the
/// tree, as a daemon does, and goes on. If `xtask` dies during the pause, a
/// watcher lets the processes go on, so that none stays stopped.
#[cfg(target_os = "linux")]
pub struct Paused {
    watcher: Option<std::process::Child>,
    alive: Option<io::PipeWriter>,
}

/// Holds every process that this one started still, with `SIGSTOP`. A
/// process can start another before its own stop, so this looks again until
/// it finds none it hasn't stopped. A stopped process starts nothing.
#[cfg(target_os = "linux")]
pub fn pause() -> Result<Paused, Problem> {
    let mut held: Vec<u32> = Vec::new();
    loop {
        let found: Vec<u32> = descendants(std::process::id())?
            .into_iter()
            .filter(|pid| !held.contains(pid))
            .collect();
        if found.is_empty() {
            break;
        }
        signal("-STOP", &found);
        held.extend(found);
    }
    let (watched, alive) = io::pipe().map_err(|e| couldnt_pause(&held, e))?;
    // Only this process holds the other end of the watcher's input, so the
    // input ends when it does, or when the pause drops.
    let watcher = Command::new("sh")
        .args([
            "-c",
            "trap '' HUP INT TERM; read _; kill -CONT \"$@\"",
            "sh",
        ])
        .args(held.iter().map(u32::to_string))
        .stdin(watched)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| couldnt_pause(&held, e))?;
    Ok(Paused {
        watcher: Some(watcher),
        alive: Some(alive),
    })
}

#[cfg(target_os = "linux")]
impl Drop for Paused {
    fn drop(&mut self) {
        drop(self.alive.take());
        if let Some(mut watcher) = self.watcher.take() {
            let _ = watcher.wait();
        }
    }
}

/// Lets the processes go on again when the pause can't be kept.
#[cfg(target_os = "linux")]
fn couldnt_pause(held: &[u32], error: io::Error) -> Problem {
    signal("-CONT", held);
    Problem(format!("couldn't pause: {error}"))
}

/// Sends the signal `name`, such as `-STOP`, to each process in `pids`. A
/// process that has ended is skipped.
#[cfg(target_os = "linux")]
fn signal(name: &str, pids: &[u32]) {
    if pids.is_empty() {
        return;
    }
    let _ = Command::new("kill")
        .arg(name)
        .args(pids.iter().map(u32::to_string))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// The processes that `pid` started, and theirs, as `/proc` lists them now.
#[cfg(target_os = "linux")]
fn descendants(pid: u32) -> Result<Vec<u32>, Problem> {
    let entries =
        fs::read_dir("/proc").map_err(|e| Problem(format!("couldn't read /proc: {e}")))?;
    let mut parents = Vec::new();
    for entry in entries.flatten() {
        let Some(child) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        // A process can end as this reads it.
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some(parent) = parent_in(&stat) {
            parents.push((child, parent));
        }
    }
    let mut found = vec![pid];
    let mut at = 0;
    while let Some(&parent) = found.get(at) {
        found.extend(
            parents
                .iter()
                .filter(|(_, p)| *p == parent)
                .map(|(c, _)| *c),
        );
        at += 1;
    }
    found.remove(0);
    Ok(found)
}

/// The parent in a line of `/proc/<pid>/stat`, which reads `pid (name) state
/// parent ...`. A name can hold spaces and parentheses, so the fields are
/// counted from its last `)`.
#[cfg(target_os = "linux")]
fn parent_in(stat: &str) -> Option<u32> {
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Runs `program` in `root`, sending its output to stderr. If `xtask` dies, the
/// job's limits still hold, and so does the activity lock until the job ends.
pub fn run(
    hold: &Hold,
    root: &Path,
    program: &Path,
    arguments: &[String],
    variables: &[(&str, &OsStr)],
    limit: u64,
) -> Result<Finished, Problem> {
    let started = Instant::now();
    let mut command = scope(program, arguments, Some(limit))?;
    let status = command
        .envs(variables.iter().copied())
        .current_dir(root)
        .stdin(hold.as_stdin()?)
        .stdout(Stdio::from(io::stderr()))
        .status()
        .map_err(|error| couldnt_start(&command, error))?;
    Ok(Finished {
        status,
        timed_out: started.elapsed() >= Duration::from_secs(limit),
    })
}

#[cfg(test)]
mod tests {
    use super::{Deadline, couldnt_start, in_user_manager};
    use std::process::Command;
    use std::time::{Duration, Instant};

    #[test]
    fn names_the_program_it_couldnt_start() {
        let mut command = Command::new("cargo");
        command.current_dir("/nonexistent/directory");
        let error = command.spawn().expect_err("no such directory");
        let problem = couldnt_start(&command, error);
        assert!(
            problem.0.starts_with("couldn't run `cargo`: "),
            "{problem:?}"
        );
    }

    #[test]
    fn a_step_gets_only_the_time_left_before_the_kept_share() {
        let start = Instant::now();
        let deadline = Deadline::from(start, 100, 30);
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        assert_eq!(deadline.limit_at(at(0), 3600), Some(70));
        assert_eq!(deadline.limit_at(at(0), 10), Some(10));
        assert_eq!(deadline.limit_at(at(50), 3600), Some(20));
        assert_eq!(deadline.limit_at(at(50), 20), Some(20));
        assert_eq!(deadline.limit_at(at(69), 3600), Some(1));
        assert_eq!(deadline.limit_at(at(70), 3600), None);
        assert_eq!(deadline.limit_at(at(90), 3600), None);
        assert_eq!(Deadline::from(start, 10, 30).limit_at(at(0), 5), None);
    }

    /// Only a scope can hold a time limit if `xtask` dies, so a job with one
    /// doesn't start on macOS.
    #[cfg(target_os = "macos")]
    #[test]
    fn on_macos_a_job_with_a_time_limit_is_refused() {
        let none: [&str; 0] = [];
        assert!(super::scope("true", &none, Some(1)).is_err());
        assert!(super::scope("true", &none, None).is_ok());
    }

    /// A name can hold spaces and parentheses, as a test's thread names do.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_parent_is_read_past_any_name() {
        let parent = super::parent_in;
        assert_eq!(parent("12 (sh) S 7 12 12 0 -1"), Some(7));
        assert_eq!(parent("12 (a b) (c) R 9 12 12 0 -1"), Some(9));
        assert_eq!(parent("12 (sh)"), None);
    }

    #[test]
    fn only_a_process_under_a_user_manager_can_inherit_its_slice() {
        for (cgroup, inherits) in [
            (
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/a.scope\n",
                true,
            ),
            (
                "0::/user.slice/user-1000.slice/user@1000.service/init.scope\n",
                true,
            ),
            ("0::/system.slice/runner.service\n", false),
            ("0::/user.slice/user-1000.slice/session-2.scope\n", false),
            ("0::/user@1000.service.d/a.scope\n", false),
            ("0::/\n", false),
            ("0::/../../run-a.scope\n", false),
            ("", false),
        ] {
            assert_eq!(in_user_manager(cgroup), inherits, "{cgroup}");
        }
    }
}
