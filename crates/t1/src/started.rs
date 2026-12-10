//! A guard for a process a test starts, so a failed test leaves no `ap run`
//! or VM behind.

use std::fs;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

/// How long a process has to exit after `SIGTERM` before it gets `SIGKILL`.
/// `timeout -k 10` sends its command `SIGKILL` 10 seconds after passing
/// `SIGTERM` on, and exits soon after.
const GRACE: Duration = Duration::from_secs(15);

/// A process a test started, stopped and reaped when it's dropped.
///
/// The guard sends `SIGTERM` and `SIGCONT`, not `SIGKILL`, because `timeout`
/// passes `SIGTERM` on to its command but can't pass on `SIGKILL`. It then waits
/// for the process to exit, so an `ap run` under `timeout` has exited by
/// the time the guard is gone. A process that hasn't exited within
/// [`GRACE`] gets `SIGKILL`.
pub struct Started(pub Child);

impl Drop for Started {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            // The process is unreaped until the wait below, so its id is
            // still its own. `SIGCONT` lets a process a test stopped act on
            // `SIGTERM`, as `timeout` does for its command.
            let _ = guest::linux::terminate(self.0.id());
            let _ = Command::new("kill")
                .args(["-CONT", &self.0.id().to_string()])
                .status();
            let deadline = Instant::now() + GRACE;
            while let Ok(None) = self.0.try_wait() {
                if Instant::now() >= deadline {
                    break;
                }
                #[expect(
                    clippy::disallowed_methods,
                    reason = "polls for the condition it waits for"
                )]
                thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Whether every thread of process `pid` is stopped, as `SIGSTOP` or Ctrl-Z
/// stops it. One that has ended, or that waits to be reaped, has stopped too.
pub fn stopped(pid: u32) -> bool {
    let tasks = fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten();
    tasks.flatten().all(|task| {
        let stat = fs::read_to_string(task.path().join("stat")).unwrap_or_default();
        let state = stat.rsplit_once(") ").and_then(|(_, after)| after.get(..1));
        matches!(state, None | Some("T" | "Z"))
    })
}

/// The processes that process `pid` started, from each of its threads, and
/// that are still unreaped.
pub fn children(pid: u32) -> Vec<u32> {
    let tasks = fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten();
    (tasks.flatten())
        .flat_map(|task| {
            let children = fs::read_to_string(task.path().join("children")).unwrap_or_default();
            let children = children
                .split_whitespace()
                .map(|child| child.parse().unwrap());
            children.collect::<Vec<u32>>()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process a test stopped, as `SIGSTOP` or Ctrl-Z would, stops as
    /// soon as its guard drops, not only after [`GRACE`].
    #[test]
    fn a_stopped_process_ends_without_waiting_out_the_grace() {
        let sleeper = Started(Command::new("sleep").arg("600").spawn().unwrap());
        let status = Command::new("kill")
            .args(["-STOP", &sleeper.0.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let start = Instant::now();
        drop(sleeper);
        assert!(start.elapsed() < GRACE / 2, "{:?}", start.elapsed());
    }
}
