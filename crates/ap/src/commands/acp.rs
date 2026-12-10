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

use std::ffi::OsString;
use std::io;

use ap::{output, runs};
use store::Agents;

use super::api::Api;
use super::rm;

/// Reads `ap acp`'s argument, the agent's name.
pub fn parse(args: &[OsString]) -> Option<String> {
    match args {
        [agent] => agent.to_str().map(str::to_owned),
        _ => None,
    }
}

/// Serves the control API for `agent` until standard input ends, and
/// returns the status to exit with. With no such agent in the store, it
/// says so and fails before it reads a message.
pub fn run(agent: &str) -> u8 {
    let host = match Api::new() {
        Ok(host) => host,
        Err(error) => {
            output::eprintln(format_args!("ap: {error}"));
            return runs::FAILED_STATUS;
        }
    };
    let stored = match ::store::valid_name(agent) {
        true => Agents::new(&host.root).get(agent),
        false => Ok(None),
    };
    match stored {
        Ok(Some(_)) => {}
        Ok(None) => {
            output::eprintln(rm::unknown(agent));
            return runs::FAILED_STATUS;
        }
        Err(error) => {
            output::eprintln(format_args!("ap: {error}"));
            return runs::FAILED_STATUS;
        }
    }
    control::serve(&host, Some(agent), io::stdin().lock(), output::stdout());
    0
}
