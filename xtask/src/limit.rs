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
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// For the whole job. A process that takes it over the limit is killed, and the
/// others go on, so a runaway test fails. A job from `job_script` dies whole.
const MEMORY: &str = "8G";
/// Replaces `MEMORY`, so that a test needn't allocate that much.
const MEMORY_OVERRIDE: &str = "XTASK_MEMORY_MAX";
/// Replaces `/sys/fs/cgroup`, so that a test needn't run out of memory.
const CGROUPS_OVERRIDE: &str = "XTASK_CGROUPS";
/// What a job gets to wind down, once the time limit has asked it to stop.
pub const STOP_SECONDS: u64 = 30;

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

    /// The deadline of a step that leaves the next one `share` seconds, or half
    /// of the time left when that is less.
    pub fn leaving(&self, share: u64) -> Deadline {
        self.leaving_at(Instant::now(), share)
    }

    fn leaving_at(&self, now: Instant, share: u64) -> Deadline {
        let left = self.end.saturating_duration_since(now);
        Deadline {
            end: self.end - Duration::from_secs(share).min(left / 2),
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

/// This process's `/proc/self/cgroup` content and the cgroup filesystem root
/// (`XTASK_CGROUPS` if set, otherwise `/sys/fs/cgroup`).
fn cgroup_context() -> (String, PathBuf) {
    let cgroup = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let root = env::var_os(CGROUPS_OVERRIDE)
        .map_or_else(|| PathBuf::from("/sys/fs/cgroup"), PathBuf::from);
    (cgroup, root)
}

/// The unified cgroup v2 path relative to the cgroup root, from
/// `/proc/self/cgroup`.
fn own_cgroup(cgroup: &str) -> Option<&str> {
    cgroup.lines().find_map(|line| line.strip_prefix("0::/"))
}

/// How many times the memory limit of this process's cgroup, or of one above it,
/// was reached. A job has a cgroup beside this one, so its own limit doesn't
/// count. There is none without cgroup v2, as on macOS.
pub fn ceilings_reached() -> u64 {
    let (cgroup, root) = cgroup_context();
    own_cgroup(&cgroup)
        .map(|own| root.join(own))
        .iter()
        .flat_map(|path| path.ancestors())
        .filter_map(|path| fs::read_to_string(path.join("memory.events.local")).ok())
        .filter_map(|events| {
            let count = events.lines().find_map(|line| line.strip_prefix("oom "))?;
            count.parse::<u64>().ok()
        })
        .sum()
}

/// The effective memory ceiling in bytes for jobs started by this process: the
/// smallest of the machine's `MemTotal` and any numeric `memory.max` or
/// `memory.high` on the cgroup slice that `--slice-inherit` inherits and its
/// ancestors (or on the root cgroup in a cgroup namespace). Returns `None` when
/// neither is readable, as on macOS.
pub fn memory_ceiling() -> Option<u64> {
    let total = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| meminfo_total(&text));
    let (cgroup, root) = cgroup_context();
    let slice = cgroup_ceiling(&cgroup, &root);
    match (total, slice) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Parses `MemTotal` from `/proc/meminfo` in bytes.
fn meminfo_total(text: &str) -> Option<u64> {
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
    kib.checked_mul(1024)
}

/// The tightest numeric `memory.max` or `memory.high` in bytes on the cgroup
/// slice that jobs started by this process inherit, and its ancestors. A job
/// starts as a sibling scope via `--slice-inherit`, so this process's own scope
/// limit doesn't apply to it.
fn cgroup_ceiling(cgroup: &str, cgroups_root: &Path) -> Option<u64> {
    let start = if in_user_manager(cgroup) {
        let own = own_cgroup(cgroup)?;
        let path = cgroups_root.join(own);
        if own.ends_with(".slice") {
            path
        } else {
            path.parent()?.to_path_buf()
        }
    } else if own_cgroup(cgroup) == Some("") {
        cgroups_root.to_path_buf()
    } else {
        return None;
    };
    let mut ceiling: Option<u64> = None;
    for ancestor in start.ancestors() {
        if !ancestor.starts_with(cgroups_root) {
            break;
        }
        for file in ["memory.max", "memory.high"] {
            let Ok(text) = fs::read_to_string(ancestor.join(file)) else {
                continue;
            };
            if let Ok(bytes) = text.trim().parse::<u64>() {
                ceiling = Some(ceiling.map_or(bytes, |current| current.min(bytes)));
            }
        }
    }
    ceiling
}

/// The per-job memory limit in bytes, from `XTASK_MEMORY_MAX` or `MEMORY`.
/// Non-byte systemd sizes such as percentages fall back to `MEMORY`.
pub fn job_memory_bytes() -> Result<u64, Problem> {
    let default = parse_bytes(MEMORY).expect("MEMORY is a valid size");
    Ok(parse_bytes(&memory()?).unwrap_or(default))
}

/// Parses a systemd memory size with binary suffixes (`B`, `K`, `M`, `G`, `T`)
/// into bytes.
fn parse_bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let (digits, shift) = match text.as_bytes().last()? {
        b'B' | b'b' => (&text[..text.len() - 1], 0),
        b'K' | b'k' => (&text[..text.len() - 1], 10),
        b'M' | b'm' => (&text[..text.len() - 1], 20),
        b'G' | b'g' => (&text[..text.len() - 1], 30),
        b'T' | b't' => (&text[..text.len() - 1], 40),
        b'0'..=b'9' => (text, 0),
        _ => return None,
    };
    digits.parse::<u64>().ok()?.checked_mul(1u64 << shift)
}

/// Quotes `word` for `sh`.
pub fn quote(word: &str) -> String {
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

/// Every process that this one started, and theirs, held still with
/// `SIGSTOP` until this drops. A process whose parent ended before it was
/// found has left the tree, as a daemon does, and goes on. A watcher learns of
/// each process before its stop, and lets each go on as this drops, or if
/// `xtask` dies first, so that none stays stopped.
#[cfg(target_os = "linux")]
pub struct Paused {
    held: Vec<u32>,
    watcher: std::process::Child,
    tell: Option<io::PipeWriter>,
}

#[cfg(target_os = "linux")]
impl Paused {
    /// Starts the watcher, then holds still what runs.
    pub fn start() -> Result<Paused, Problem> {
        use std::os::unix::process::CommandExt as _;
        let couldnt = |e: io::Error| Problem(format!("couldn't pause: {e}"));
        let (watched, tell) = io::pipe().map_err(couldnt)?;
        // Only this process holds the other end of the watcher's input, so
        // the input ends when it does, or when the pause drops. The watcher
        // has a group of its own, so a signal to the group of `xtask` misses
        // it.
        let watcher = Command::new("sh")
            .args([
                "-c",
                "trap '' HUP INT TERM; while read -r line; do held=\"$held $line\"; done; kill -CONT $held",
            ])
            .stdin(watched)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(couldnt)?;
        let mut paused = Paused {
            held: Vec::new(),
            watcher,
            tell: Some(tell),
        };
        paused.hold_new()?;
        Ok(paused)
    }

    /// Holds still each process that this one started since it last looked,
    /// and waits until each has stopped. A process can start another before
    /// its own stop, so this looks again until it finds none it hasn't held.
    pub fn hold_new(&mut self) -> Result<(), Problem> {
        use std::io::Write as _;
        loop {
            let found: Vec<u32> = descendants(std::process::id())
                .into_iter()
                .filter(|pid| *pid != self.watcher.id() && !self.held.contains(pid))
                .collect();
            if found.is_empty() {
                return Ok(());
            }
            let line: Vec<String> = found.iter().map(u32::to_string).collect();
            let tell = self.tell.as_mut().expect("the pause hasn't dropped");
            writeln!(tell, "{}", line.join(" "))
                .map_err(|e| Problem(format!("couldn't pause: {e}")))?;
            self.held.extend(&found);
            signal("-STOP", &found);
            for pid in found {
                stopped(pid);
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for Paused {
    /// A watcher that died lets nothing go on, so this does it itself.
    fn drop(&mut self) {
        drop(self.tell.take());
        if !self.watcher.wait().is_ok_and(|status| status.success()) {
            signal("-CONT", &self.held);
        }
    }
}

/// Sends the signal `name`, such as `-STOP`, to each process in `pids`. A
/// process that has ended is skipped.
#[cfg(target_os = "linux")]
fn signal(name: &str, pids: &[u32]) {
    let _ = Command::new("kill")
        .arg(name)
        .args(pids.iter().map(u32::to_string))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Waits until `pid` has stopped, because a signal takes effect only once the
/// process runs. One in uninterruptible sleep, `D`, stops as it wakes, so it
/// counts. The limit is only a guard against a process that never stops.
#[cfg(target_os = "linux")]
fn stopped(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while matches!(state(pid), Some('R' | 'S')) && Instant::now() < deadline {
        #[expect(
            clippy::disallowed_methods,
            reason = "nothing tells when a signal takes effect, so this looks at the state again"
        )]
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Every process under the process `pid`, as `/proc` lists them now.
///
/// Each process names its parent, whichever of the parent's threads started
/// it. The threads list their children too, but once a thread ends, its
/// children move to another, which a walk may have read already.
pub fn descendants(pid: u32) -> Vec<u32> {
    let entries = fs::read_dir("/proc").into_iter().flatten().flatten();
    let processes = entries.filter_map(|entry| entry.file_name().to_str()?.parse().ok());
    descendants_among(processes, pid)
}

/// Every process under the process `pid` among `processes`.
fn descendants_among(processes: impl Iterator<Item = u32>, pid: u32) -> Vec<u32> {
    let parent = |process| field(&stat(process)?, 1)?.parse().ok();
    let parents: Vec<(u32, u32)> = processes
        .filter_map(|process| Some((process, parent(process)?)))
        .collect();
    let mut found = Vec::new();
    let mut next = vec![pid];
    while let Some(pid) = next.pop() {
        for (child, _) in parents.iter().filter(|(_, parent)| *parent == pid) {
            found.push(*child);
            next.push(*child);
        }
    }
    found
}

/// The state of the process `pid`, such as `Z` for a zombie, or `None` if it
/// is gone.
pub fn state(pid: u32) -> Option<char> {
    state_in(&stat(pid)?)
}

/// The line of `/proc/<pid>/stat`, or `None` if the process `pid` is gone.
fn stat(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/stat")).ok()
}

/// The state in a line of `/proc/<pid>/stat`.
fn state_in(stat: &str) -> Option<char> {
    field(stat, 0)?.chars().next()
}

/// Field `index` in a line of `/proc/<pid>/stat`, which reads `pid (name)
/// state parent ...`, where 0 is the state. A name can hold spaces and
/// parentheses, so the state is the first field after its last `)`.
fn field(stat: &str, index: usize) -> Option<&str> {
    stat.rsplit_once(')')?.1.split_whitespace().nth(index)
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
    use super::{
        Deadline, cgroup_ceiling, couldnt_start, in_user_manager, meminfo_total, parse_bytes,
    };
    use std::env;
    use std::fs;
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

    #[test]
    fn a_step_leaves_the_next_its_share_or_half_of_the_time_left() {
        let start = Instant::now();
        let deadline = Deadline::from(start, 100, 30);
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let left = |now: u64, share: u64| {
            let step = deadline.leaving_at(at(now), share);
            step.limit_at(at(now), 3600)
        };
        assert_eq!(left(0, 20), Some(50));
        assert_eq!(left(0, 35), Some(35));
        assert_eq!(left(0, 60), Some(35));
        assert_eq!(left(50, 20), Some(10));
        assert_eq!(left(70, 20), None);
        assert_eq!(left(90, 20), None);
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

    /// Linux gives a child to another thread of its process once the thread
    /// that started it has ended, which here is after the walk has read the
    /// process, and before it reads the child.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_whose_starting_thread_ends_during_the_walk_is_found() {
        use std::path::Path;
        use std::sync::mpsc;

        let (tell, told) = mpsc::channel();
        let (end, ends) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            let sleeper = Command::new("sleep").arg("600").spawn().unwrap();
            let thread = Path::new("/proc").join(fs::read_link("/proc/thread-self").unwrap());
            tell.send((sleeper, thread)).unwrap();
            let _ = ends.recv();
        });
        let (mut sleeper, thread) = told.recv().unwrap();

        let mut end = Some(end);
        let us = std::process::id();
        let walk = [us, sleeper.id()].into_iter().map(|id| {
            if id != us {
                drop(end.take());
                // Only a guard against a hang.
                let deadline = Instant::now() + Duration::from_secs(180);
                while thread.exists() && Instant::now() < deadline {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "polls for the condition it waits for"
                    )]
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            id
        });
        let found = super::descendants_among(walk, us);
        let ended = !thread.exists();
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();

        assert!(ended, "the starting thread didn't end during the walk");
        assert!(found.contains(&sleeper.id()), "{found:?}");
    }

    /// A name can hold spaces and parentheses, as a test's thread names do.
    #[test]
    fn the_state_is_read_past_any_name() {
        let state = super::state_in;
        assert_eq!(state("12 (sh) T 7 12 12 0 -1"), Some('T'));
        assert_eq!(state("12 (a b) (c) Z 9 12 12 0 -1"), Some('Z'));
        assert_eq!(state("12 (sh)"), None);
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

    #[test]
    fn parses_memtotal_and_systemd_byte_sizes() {
        let meminfo = "MemTotal:       31939212 kB\nMemFree:         1000000 kB\n";
        assert_eq!(meminfo_total(meminfo), Some(31_939_212 * 1024));
        assert_eq!(meminfo_total("MemFree: 100 kB\n"), None);
        assert_eq!(meminfo_total("MemTotal: bogus kB\n"), None);

        assert_eq!(parse_bytes("8G"), Some(8 << 30));
        assert_eq!(parse_bytes("512M"), Some(512 << 20));
        assert_eq!(parse_bytes("64k"), Some(64 << 10));
        assert_eq!(parse_bytes("1T"), Some(1 << 40));
        assert_eq!(parse_bytes("4096B"), Some(4096));
        assert_eq!(parse_bytes("4096"), Some(4096));
        assert_eq!(parse_bytes("99999999999999G"), None);
        assert_eq!(parse_bytes("50%"), None);
        assert_eq!(parse_bytes(""), None);
    }

    #[test]
    fn reads_cgroup_memory_ceiling_from_slice_and_ancestors_only() {
        let root =
            env::temp_dir().join(format!("xtask-limit-cgroup-ceiling-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let agents =
            root.join("user.slice/user-1000.slice/user@1000.service/app.slice/agents.slice");
        let scope = agents.join("job.scope");
        fs::create_dir_all(&scope).unwrap();
        // Own scope limit is smaller, but sibling jobs inherit `agents.slice`,
        // not `job.scope`.
        fs::write(scope.join("memory.max"), "1073741824\n").unwrap();
        fs::write(agents.join("memory.max"), "28410785792\n").unwrap();
        fs::write(agents.join("memory.high"), "26263302144\n").unwrap();
        fs::write(agents.parent().unwrap().join("memory.max"), "max\n").unwrap();

        let cgroup =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/agents.slice/job.scope\n";
        assert_eq!(cgroup_ceiling(cgroup, &root), Some(26_263_302_144));
        assert_eq!(
            cgroup_ceiling("0::/system.slice/runner.service\n", &root),
            None
        );

        // Container root cgroup (`0::/`) reads the root directly.
        fs::write(root.join("memory.max"), "8589934592\n").unwrap();
        assert_eq!(cgroup_ceiling("0::/\n", &root), Some(8_589_934_592));
        let _ = fs::remove_dir_all(&root);
    }
}
