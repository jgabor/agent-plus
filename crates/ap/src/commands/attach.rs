//! `ap attach <run>`, from SPEC.md's `ap attach` section. It connects to the
//! run's socket, which the run's `ap run` serves, as [`ap::runs`] says, and
//! asks to attach. `ap run` says whether the run is interactive, then sends
//! the output it shows from then on, filtered already, which `ap attach`
//! writes to its own.
//!
//! For an interactive run, what you type goes to the harness, as `ap run`'s
//! keys do, and your terminal, if your input is one, is put in raw mode for
//! as long as `ap attach` lasts, as `ap run` puts its own. The run's
//! terminal keeps the size of `ap run`'s. `Ctrl-]` leaves: `ap attach` hangs
//! up, as closing its terminal would, and exits 0. For a headless run, `ap
//! attach` reads none of your input.
//!
//! `ap run` hangs up once the run has ended, and the run process has added
//! its status to the run's record, so `ap attach` then exits with that
//! status, as `ap ps -a` shows it, or with 125 if there is none. An `ap
//! attach` that falls too far behind the run's output is cut off, and exits
//! with 125.

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ap::runs::{self, End, FromRun};

use super::run::{RawMode, pass_keys, take_signals, taken_signals};

/// Set once you have typed the key that leaves.
static LEFT: AtomicBool = AtomicBool::new(false);

/// Reads `ap attach`'s arguments: one run's name. Anything else is bad
/// usage.
pub fn parse(args: &[OsString]) -> Option<String> {
    match args {
        [name] if !name.as_encoded_bytes().starts_with(b"-") => Some(name.to_str()?.to_owned()),
        _ => None,
    }
}

/// Attaches to the run until it ends, and returns the exit status.
pub fn run(name: &str) -> u8 {
    match attach(name) {
        Ok(status) => status,
        Err(message) => {
            eprintln!("ap: {message}");
            runs::FAILED_STATUS
        }
    }
}

fn attach(name: &str) -> Result<u8, String> {
    let (runs, mut stream) = super::exec::connect(name)?;
    let lost = || format!("lost run {name}");
    runs::send_attach(&mut stream).map_err(|_| lost())?;
    let interactive = match runs::read_from_run(&mut stream) {
        Ok(Some(FromRun::Attached(interactive))) => interactive,
        _ => return Err(lost()),
    };
    let raw = match interactive {
        true if io::stdin().is_terminal() => {
            // Blocked before any thread starts, so the thread that takes
            // them gets them, and a signal that ends `ap attach` puts your
            // terminal back.
            // SAFETY: the set is valid, and a null old set is allowed.
            unsafe {
                libc::pthread_sigmask(libc::SIG_BLOCK, &taken_signals(), std::ptr::null_mut())
            };
            let raw =
                RawMode::start().map_err(|error| format!("can't set up your terminal: {error}"))?;
            take_signals(None);
            Some(raw)
        }
        _ => None,
    };
    if interactive {
        let writer = stream.try_clone().map_err(|_| lost())?;
        pass_keys(Arc::new(Mutex::new(writer)), false, None, Some(&LEFT));
    }
    let end = relay(&mut stream);
    drop(raw);
    if let Some((status, reason)) = end {
        eprintln!("ap: {reason}");
        return Ok(status);
    }
    if LEFT.load(Ordering::Relaxed) {
        return Ok(0);
    }
    // `ap run` has exited, after its run process recorded how the run ended.
    match runs.get(name) {
        Ok(Some(run)) => run.exited.ok_or_else(lost),
        _ => Err(lost()),
    }
}

/// Writes the run's output to this process's until `ap run` hangs up, and
/// returns how `ap attach` failed if `ap run` cut it off first. Write errors
/// are ignored, as `ap run`'s are.
fn relay(stream: &mut UnixStream) -> Option<(u8, String)> {
    loop {
        match runs::read_from_run(stream) {
            Ok(Some(FromRun::Stdout(bytes))) => {
                let mut stdout = io::stdout();
                let _ = stdout.write_all(&bytes);
                let _ = stdout.flush();
            }
            Ok(Some(FromRun::Stderr(bytes))) => {
                let _ = io::stderr().write_all(&bytes);
            }
            Ok(Some(FromRun::End(End::Failed(status, reason)))) => return Some((status, reason)),
            _ => return None,
        }
    }
}
