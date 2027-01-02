//! `ap mcp`, from SPEC.md's `ap mcp` section. It serves MCP to the app that
//! started it, on its standard input and output, as [`ap::app`] says. Each
//! tool that the app calls goes to the run's init, over a connection of its
//! own to the run's socket, as [`ap::runs`] says, and the init carries it out
//! beside the agent's own. The first connection asks whether the run has a
//! desktop at all, and its end is the run's.

use std::ffi::OsString;
use std::io;
use std::thread;

use ap::app::{self, Call};
use ap::output;
use ap::runs::{self, End, FromRun};
use guest::mcp::Carried;
use guest::protocol::Tool;

use super::exec::connect;

/// Reads `ap mcp`'s argument, the run's name. Anything else is bad usage.
pub fn parse(args: &[OsString]) -> Option<String> {
    match args {
        [run] if !run.as_encoded_bytes().starts_with(b"-") => Some(run.to_str()?.to_owned()),
        _ => None,
    }
}

/// Serves the desktop of the active run `name` until standard input ends,
/// and returns the status to exit with.
pub fn run(name: &str) -> u8 {
    match attach(name) {
        Ok(()) => {
            app::serve(
                io::stdin().lock(),
                output::stdout(),
                &|call, tool| carry_out(name, call, tool),
                |error| fail(&format!("can't write to standard output: {error}")),
            );
            0
        }
        Err(message) => fail(&message),
    }
}

/// Says why `ap mcp` can't serve, and ends it.
fn fail(message: &str) -> ! {
    output::eprintln(format_args!("ap: {message}"));
    std::process::exit(runs::FAILED_STATUS.into())
}

/// Asks the run `name` whether an app may drive its desktop, and ends
/// `ap mcp` once the run has ended.
fn attach(name: &str) -> Result<(), String> {
    let (_, mut stream) = connect(name)?;
    let ended = format!("run {name} has ended");
    let answer = runs::send_drive(&mut stream).and_then(|()| runs::read_from_run(&mut stream));
    match answer {
        Ok(Some(FromRun::Attached(_))) => {}
        Ok(Some(FromRun::End(End::Failed(_, reason)))) => return Err(reason),
        _ => return Err(ended),
    }
    thread::spawn(move || {
        // The run sends nothing more, so whatever this reads is the end.
        let _ = runs::read_from_run(&mut stream);
        fail(&ended)
    });
    Ok(())
}

/// Has the run `name` carry out `tool` for `call`.
fn carry_out(name: &str, call: &Call, tool: &Tool) -> Result<Carried, String> {
    let failed = |error: io::Error| format!("can't ask run {name}: {error}");
    let (_, mut stream) = connect(name)?;
    if !call.waits_for(&stream).map_err(failed)? {
        return Err("the call was cancelled".to_owned());
    }
    runs::send_tool(&mut stream, tool).map_err(failed)?;
    app::read_answer(stream, tool)
}
