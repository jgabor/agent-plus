//! A command that runs in a process group of its own, which everything it
//! starts joins, so that the whole group can be stopped, even once `xtask`
//! has died.

use std::io::{self, PipeWriter};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

/// Stops the group when `xtask` dies, as on Ctrl-C, which reaches only the
/// group of `xtask`. Only `xtask` holds the other end of its input, so the
/// input ends when `xtask` does. It runs the same `kill` as [`stop`], because
/// dash's builtin refuses `--`.
#[cfg(not(target_os = "macos"))]
const WATCHER: &str = "read _; env kill -KILL -- \"-$$\"";

/// On macOS, a kill from inside the group ends with the sender, as
/// [`stop`] says, so the watcher sends its kills as [`stop`] does from a job
/// in a group of its own, which `set -m` gives it in macOS's `sh`, bash.
#[cfg(target_os = "macos")]
const WATCHER: &str = "read _; set -m; while kill -KILL \"-$$\"; do :; done & wait";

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
    let process = Command::new("sh")
        .args(["-c", WATCHER])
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

/// Stops each process in the group. The group's watcher leads it, so a
/// `-STOP` first would stop the watcher too, and leave nothing to stop the
/// group if `xtask` died then. `xtask` has no dependencies, so `kill` sends
/// it, and it fails on a group that is gone.
///
/// On Linux, no fork in the group escapes a `-KILL`, and a zombie takes one,
/// so one is enough. On macOS, a `-KILL` reaches the members it found one at
/// a time, newest first, and stops at the sender. A shell can start its next
/// command between its child's kill and its own, and the kill misses that
/// one. So `stop` sends kills until one finds no member alive, because macOS
/// signals no zombie.
pub fn stop(group: u32) {
    while signal(group, "-KILL") && cfg!(target_os = "macos") {}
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
    use std::io::{self, BufRead, BufReader};
    use std::process::{Child, ChildStdout, Command, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    /// Two shells, one in the background, that each start a `sleep` again
    /// whenever one ends, as a script goes on to its next line. Each says when
    /// it starts, and everything they start holds their output.
    const SHELLS: &str =
        "(echo; while :; do sleep 1000; done) & echo; while :; do sleep 1000; done";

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

    /// Says whether every process that holds `out` ends. The limit only
    /// guards against a hang, since a process the stop missed never ends.
    fn all_end(mut out: BufReader<ChildStdout>) -> bool {
        let (ended, end) = mpsc::channel();
        thread::spawn(move || {
            let _ = io::copy(&mut out, &mut io::sink());
            let _ = ended.send(());
        });
        end.recv_timeout(Duration::from_secs(60)).is_ok()
    }

    #[test]
    fn a_stop_leaves_nothing_of_the_group_running() {
        let (mut child, watcher, out) = shells();
        stop(watcher.group());
        let ended = all_end(out);
        let _ = child.wait();
        watcher.stop();
        assert!(ended, "a process of the group outlived its stop");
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
        let ended = all_end(out);
        stop(group);
        let _ = child.wait();
        let _ = process.wait();
        assert!(ended, "a process of the group outlived its watcher's stop");
    }
}
