//! A command that runs in a process group of its own, which everything it
//! starts joins, so that the whole group can be stopped, even once `xtask`
//! has died.

use std::io::{self, PipeWriter};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

/// The shell and script that stop the group when `xtask` dies, as on Ctrl-C,
/// which reaches only the group of `xtask`. Only `xtask` holds the other end
/// of the watcher's input, so the input ends when `xtask` does. If `xtask`
/// dies while a step's late stop holds the group still, Linux wakes the group
/// with `SIGHUP` and `SIGCONT`, so the watcher ignores `SIGHUP` to stop the
/// group then. It runs the same `kill` as [`stop`], because dash's builtin
/// refuses `--`.
#[cfg(not(target_os = "macos"))]
const WATCHER: [&str; 2] = ["sh", "trap '' HUP; read _; env kill -KILL -- \"-$$\""];

/// On macOS, a signal from inside the group ends with the sender, as [`stop`]
/// says, so the watcher signals as [`stop`] does from a job in a group of its
/// own. `set -m` gives it one in bash, which macOS always has, whatever its
/// `sh` is. If `xtask` dies while [`stop`] or a step's late stop holds the
/// group still, macOS wakes the group with `SIGHUP` and `SIGCONT`, so the
/// watcher ignores `SIGHUP` to stop the group then.
#[cfg(target_os = "macos")]
const WATCHER: [&str; 2] = [
    "/bin/bash",
    "trap '' HUP; read _; set -m; \
     { kill -STOP \"-$$\"; while kill -KILL \"-$$\"; do :; done; } & wait",
];

/// Stops the group if `xtask` dies, until [`Watcher::stop`].
pub struct Watcher {
    process: Child,
    _alive: PipeWriter,
}

impl Watcher {
    /// The group, which the watcher leads, so it is there until the watcher
    /// is reaped.
    pub fn group(&self) -> u32 {
        self.process.id()
    }

    /// Stops the group, and the watcher with it, then reaps the watcher.
    pub fn stop(mut self) {
        stop(self.group());
        let _ = self.process.wait();
    }
}

/// Starts `command` in a process group of its own, which its watcher leads.
/// The watcher starts first, so that `xtask` can't die while the command runs
/// unwatched.
pub fn start(command: &mut Command) -> io::Result<(Child, Watcher)> {
    let (watched, alive) = io::pipe()?;
    let [shell, script] = WATCHER;
    let process = Command::new(shell)
        .args(["-c", script])
        .stdin(watched)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let watcher = Watcher {
        process,
        _alive: alive,
    };
    // Until it execs, a command that is starting holds the other end of the
    // watcher's input, so the watcher waits for it to join the group.
    match command.process_group(watcher.group() as i32).spawn() {
        Ok(child) => Ok((child, watcher)),
        Err(error) => {
            watcher.stop();
            Err(error)
        }
    }
}

/// Stops each process in the group. `xtask` has no dependencies, so `kill`
/// sends each signal, and it fails on a group that is gone.
///
/// On Linux, one `-KILL` reaches every member at once, and no fork in the
/// group escapes it. On macOS, a signal to a group reaches the members it
/// found one at a time, newest first, and stops at the sender. So a shell can
/// see its child killed, and run its next line before its own kill. `stop`
/// holds the group still with `-STOP` first, then sends kills until one finds
/// no member alive. Each kill reaches what a fork started too late for the one
/// before, and macOS signals no zombie, so a kill fails once all have died.
pub fn stop(group: u32) {
    if cfg!(target_os = "macos") {
        signal(group, "-STOP");
        while signal(group, "-KILL") {}
    } else {
        signal(group, "-KILL");
    }
}

/// Sends the signal `name`, such as `-TERM`, to each process in the group,
/// and says whether it reached one.
pub fn signal(group: u32, name: &str) -> bool {
    Command::new("kill")
        .args([name, "--", &format!("-{group}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::{Watcher, start, stop};
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Child, ChildStdout, Command, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    #[cfg(target_os = "linux")]
    use std::time::Instant;
    #[cfg(target_os = "linux")]
    use {super::signal, crate::limit, std::env, std::process};

    /// Two shells, one in the background, that each start a `sleep` again
    /// whenever one ends, as a script goes on to its next line. Each says when
    /// it starts, and when a `sleep` ends, and everything they start holds
    /// their output.
    const SHELLS: &str =
        "(echo; while :; do sleep 1000; echo; done) & echo; while :; do sleep 1000; echo; done";

    /// Starts [`SHELLS`] in a group, and waits until both shells run.
    fn shells() -> (Child, Watcher, BufReader<ChildStdout>) {
        let (mut child, watcher) = start(
            Command::new("sh")
                .args(["-c", SHELLS])
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        for _ in 0..2 {
            out.read_line(&mut String::new()).unwrap();
        }
        (child, watcher, out)
    }

    /// What the shells say once every process that holds `out` ends, or
    /// nothing if one doesn't. The limit only guards against a hang, since a
    /// process the stop missed never ends.
    fn said_by_the_end(mut out: BufReader<impl Read + Send + 'static>) -> Option<String> {
        let (ended, end) = mpsc::channel();
        thread::spawn(move || {
            let mut said = String::new();
            let _ = out.read_to_string(&mut said);
            let _ = ended.send(said);
        });
        end.recv_timeout(Duration::from_secs(60)).ok()
    }

    #[test]
    fn a_stop_leaves_nothing_of_the_group_running() {
        let (mut child, watcher, out) = shells();
        stop(watcher.group());
        let said = said_by_the_end(out);
        let _ = child.wait();
        watcher.stop();
        let said = said.expect("a process of the group outlived its stop");
        assert_eq!(said, "", "a shell ran on after its stop began");
    }

    #[test]
    fn a_watcher_whose_xtask_ends_leaves_nothing_of_the_group_running() {
        let (mut child, watcher, out) = shells();
        let group = watcher.group();
        let Watcher {
            mut process,
            _alive,
        } = watcher;
        // As when `xtask` dies.
        drop(_alive);
        let said = said_by_the_end(out);
        stop(group);
        let _ = child.wait();
        let _ = process.wait();
        let said = said.expect("a process of the group outlived its watcher's stop");
        assert_eq!(said, "", "a shell ran on after its watcher's stop began");
    }

    /// Waits until the process `pid` is in `state`. The limit only guards
    /// against a hang, and ends before the one in [`said_by_the_end`], so that
    /// the test says what it waited for.
    #[cfg(target_os = "linux")]
    fn reaches(pid: u32, state: char) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let now = limit::state(pid);
            if now == Some(state) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "process {pid} is in {now:?}, and never reached {state:?}"
            );
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Set when the test below runs again to play its `xtask`.
    #[cfg(target_os = "linux")]
    const XTASK: &str = "XTASK_GROUP_TEST_XTASK";

    #[cfg(target_os = "linux")]
    #[test]
    fn a_watcher_whose_xtask_dies_while_its_group_is_held_still_leaves_nothing_running() {
        if env::var_os(XTASK).is_some() {
            // A member that ignores `SIGHUP`, in a group held still as
            // `stop_late` holds it, when `xtask` dies.
            let (mut member, watcher) = start(
                Command::new("sh")
                    .args(["-c", "trap '' HUP; echo; exec sleep 1000"])
                    .stdout(Stdio::piped()),
            )
            .unwrap();
            let mut started = BufReader::new(member.stdout.take().unwrap());
            started.read_line(&mut String::new()).unwrap();
            // At a step's limit, the watcher waits for its input, past where
            // it sets its traps. Its shell sleeps only in that wait.
            reaches(watcher.group(), 'S');
            eprintln!("{}", watcher.group());
            signal(watcher.group(), "-STOP");
            // One in uninterruptible sleep, `D`, stops only as it wakes, so
            // this waits past where `limit::stopped` does.
            for pid in [watcher.group(), member.id()] {
                reaches(pid, 'T');
            }
            process::exit(0);
        }
        // In a session of its own, the group is orphaned when this `xtask`
        // dies, whatever adopts it. Its member holds `xtask`'s stderr.
        let mut xtask = Command::new("setsid")
            .arg(env::current_exe().unwrap())
            .args([
                "--exact",
                "group::tests::a_watcher_whose_xtask_dies_while_its_group_is_held_still_leaves_nothing_running",
                "--nocapture",
            ])
            .env(XTASK, "")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(xtask.stderr.take().unwrap());
        let mut group = String::new();
        out.read_line(&mut group).unwrap();
        let group: u32 =
            (group.trim().parse()).unwrap_or_else(|_| panic!("the stand-in xtask said {group:?}"));
        let said = said_by_the_end(out);
        let _ = xtask.wait();
        if said.is_none() {
            stop(group);
        }
        let said = said.expect("a process of the group outlived its watcher");
        assert_eq!(said, "", "the stand-in xtask failed");
    }
}
