//! A command that runs in a process group of its own, which everything it
//! starts joins, so that the whole group can be stopped, even once `xtask`
//! has died.

use std::io::{self, PipeWriter};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

/// Stops the group when `xtask` dies, as on Ctrl-C, which reaches only the
/// group of `xtask`. Only `xtask` holds the other end of its input, so the
/// input ends when `xtask` does. It runs the same `kill` as [`stop`], because
/// dash's builtin refuses `--`. A merge's supervisor has a watcher for the
/// same reason.
const WATCHER: &str = "read _; env kill -KILL -- \"-$$\"";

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
/// group if `xtask` died then. No fork in the group escapes a `-KILL`. `xtask`
/// has no dependencies, so `kill` sends it, and it fails on a group that is
/// gone.
pub fn stop(group: u32) {
    signal(group, "-KILL");
}

/// Sends the signal `name`, such as `-TERM`, to each process in the group.
pub fn signal(group: u32, name: &str) {
    let _ = Command::new("kill")
        .args([name, "--", &format!("-{group}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}
