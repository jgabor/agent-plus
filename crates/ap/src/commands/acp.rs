//! `ap acp`, from SPEC.md's `ap acp` section. It is the server of `ap api`,
//! on its standard input and output, with its agent fixed: it serves the
//! editor that started it with [`control::serve`], on the host that
//! `ap api` serves with, so each session is a run that
//! [`ap::session::start`] starts, as a child of `ap acp`.
//!
//! Only the server writes to standard output. A session's process writes
//! nothing there, and its own messages, as `ap acp`'s do, go to standard
//! error. Once standard input ends, the server stops each session's run,
//! and returns when each one has ended, and `ap acp` ends with it.
//!
//! A signal ends `ap acp` at once, as it ends `ap run`, from the thread
//! that takes it. Each session's process blocks the signal, as it does
//! under `ap api`, and its input ends with `ap acp`, so it stops its run.

use std::ffi::OsString;
use std::io;

use ap::{output, runs};
use store::Agents;

use super::api::Api;
use super::rm;
use super::run::{take_signals, taken_signals};

/// Reads `ap acp`'s argument, the agent's name. Anything else is bad usage.
pub fn parse(args: &[OsString]) -> Option<String> {
    match args {
        [agent] if !agent.as_encoded_bytes().starts_with(b"-") => agent.to_str().map(str::to_owned),
        _ => None,
    }
}

/// Serves the control API for `agent` until standard input ends, and
/// returns the status to exit with. With no such agent in the store, it
/// says so and fails before it reads a message.
pub fn run(agent: &str) -> u8 {
    // Every thread that `ap acp` starts has the signals blocked, so the one
    // that takes them gets each. Each session's process inherits the block,
    // so a Ctrl-C at your terminal, which goes to each process of the job,
    // ends a session only through the end of `ap acp`.
    // SAFETY: the set is valid, and the old mask isn't asked for.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &taken_signals(), std::ptr::null_mut()) };
    take_signals(Vec::new(), || {});
    match host(agent) {
        Ok(host) => {
            control::serve(&host, Some(agent), io::stdin().lock(), output::stdout());
            0
        }
        Err(message) => {
            output::eprintln(message);
            runs::FAILED_STATUS
        }
    }
}

/// The host to serve `agent` from, or the message that says why there is
/// none, such as that the store has no such agent.
fn host(agent: &str) -> Result<Api, String> {
    let host = Api::new().map_err(|error| format!("ap: {error}"))?;
    let stored = match ::store::valid_name(agent) {
        true => Agents::new(&host.root).get(agent),
        false => Ok(None),
    };
    match stored.map_err(|error| format!("ap: {error}"))? {
        Some(_) => Ok(host),
        None => Err(rm::unknown(agent)),
    }
}
