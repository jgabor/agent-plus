//! `ap mcp`, from SPEC.md's `ap mcp` section. It serves MCP to the app that
//! started it, on its standard input and output, with [`mcp`], as the
//! guest's built-in MCP server serves it to the agent. Each tool that the
//! app calls goes to the run's init, over a connection of its own to the
//! run's socket, as [`ap::runs`] says, and the init carries it out beside
//! the agent's own.
//!
//! One thread reads what the app sends, and answers all but the calls. Each
//! call has a thread of its own, so none holds up the next message, and a
//! cancelled one ends as soon as the app says so: `ap mcp` hangs up on its
//! tool. The run then does nothing for a tool whose turn hadn't come, and
//! goes on with one that it had started, so no key or button stays pressed.
//! `ap mcp` reads a tool's whole answer before it writes any of it, so an
//! app that doesn't read holds up only itself.
//!
//! What comes from the run is the guest's, so [`guest::mcp::app_answer`]
//! reads it as strictly as the init reads its compositor. The first
//! connection asks whether the run has a desktop at all, and its end is the
//! run's.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use acp::{Envelope, Error, Id, Message};
use ap::output;
use ap::runs::{self, End, FromRun};
use extensions::json;
use guest::mcp::{app_answer, guest_tool, mcp_carried};
use mcp::{Carried, Offered};

use super::exec::connect;

/// The tools that an app gets: those of the desktop.
const OFFERED: Offered = Offered {
    computer: true,
    agents: false,
};
/// The most calls that `ap mcp` carries out at once.
const MAX_CALLS: usize = 16;

/// Reads `ap mcp`'s argument, the run's name.
pub fn parse(args: &[OsString]) -> Option<String> {
    match args {
        [run] => Some(run.to_string_lossy().into_owned()),
        _ => None,
    }
}

/// Serves the desktop of the active run `name` until standard input ends,
/// and returns the status to exit with.
pub fn run(name: &str) -> u8 {
    match attach(name) {
        Ok(()) => {
            Server {
                run: name,
                calls: Mutex::new(Vec::new()),
            }
            .serve();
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

/// What `ap mcp` serves an app with.
struct Server<'a> {
    run: &'a str,
    /// The calls under way.
    calls: Mutex<Vec<Arc<Call>>>,
}

/// One of the app's calls.
struct Call {
    id: Id,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    cancelled: bool,
    /// The connection to the run of the tool that it now waits for.
    tool: Option<UnixStream>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Server<'_> {
    /// Serves what comes on standard input, until it ends and each call has
    /// been answered.
    fn serve(&self) {
        thread::scope(|scope| {
            let mut input = io::stdin().lock();
            while let Some(line) = control::read_line(&mut input) {
                let line = match line {
                    Ok(line) => line,
                    Err(refusal) => {
                        let why = format!("a line is longer than {} bytes", acp::MAX_MESSAGE);
                        say(&error(Id::Null, refusal.code(), why));
                        continue;
                    }
                };
                match sent(&line) {
                    Sent::Call(id) => match self.begin(id.clone()) {
                        Some(call) => {
                            scope.spawn(move || self.answer(&call, &line));
                        }
                        None => {
                            let why = format!("{MAX_CALLS} calls are under way already");
                            say(&error(id, Error::INTERNAL, why));
                        }
                    },
                    Sent::Cancel(id) => self.cancel(&id),
                    // It calls no tool.
                    Sent::Other => {
                        let answer = mcp::answer(&line, OFFERED, &|_| Err(String::new()));
                        if let Some(answer) = answer {
                            say(answer.json());
                        }
                    }
                }
            }
        });
    }

    /// Takes one more call, unless too many are under way.
    fn begin(&self, id: Id) -> Option<Arc<Call>> {
        let mut calls = lock(&self.calls);
        (calls.len() < MAX_CALLS).then(|| {
            let call = Arc::new(Call {
                id,
                state: Mutex::default(),
            });
            calls.push(Arc::clone(&call));
            call
        })
    }

    /// Answers `call`, which is the message `line`, unless the app cancels it
    /// first.
    fn answer(&self, call: &Arc<Call>, line: &[u8]) {
        let answer = mcp::answer(line, OFFERED, &|tool| self.carry_out(call, tool));
        // The call counts as under way until its answer can be written, so
        // an app that doesn't read has no more answers kept for it than
        // calls. It stops counting before the app can have read the answer.
        let stdout = output::stdout().lock();
        lock(&self.calls).retain(|other| !Arc::ptr_eq(other, call));
        if let Some(answer) = answer
            && !lock(&call.state).cancelled
        {
            say_on(stdout, answer.json());
        }
    }

    /// Cancels the calls with this ID, if any is under way.
    fn cancel(&self, id: &Id) {
        for call in lock(&self.calls).iter().filter(|call| call.id == *id) {
            let mut state = lock(&call.state);
            state.cancelled = true;
            if let Some(tool) = state.tool.take() {
                let _ = tool.shutdown(Shutdown::Both);
            }
        }
    }

    /// Has the run carry out `tool` for `call`.
    fn carry_out(&self, call: &Call, tool: &mcp::Tool) -> Result<Carried, String> {
        let tool = guest_tool(tool);
        let failed = |error: io::Error| format!("can't ask run {}: {error}", self.run);
        let (_, mut stream) = connect(self.run)?;
        {
            let mut state = lock(&call.state);
            if state.cancelled {
                return Err("the call was cancelled".to_owned());
            }
            state.tool = Some(stream.try_clone().map_err(failed)?);
        }
        runs::send_tool(&mut stream, &tool).map_err(failed)?;
        let mut answer = Answer {
            stream,
            part: io::Cursor::default(),
        };
        app_answer(&mut answer, &tool).map(mcp_carried)
    }
}

/// What the app sent.
enum Sent {
    /// A call of a tool, with this ID.
    Call(Id),
    /// The app wants no answer to the request with this ID.
    Cancel(Id),
    /// Anything else, which [`mcp::answer`] answers without a tool.
    Other,
}

/// What `line` holds.
fn sent(line: &[u8]) -> Sent {
    let message = std::str::from_utf8(line).ok().and_then(json::parse);
    match message.map(Envelope::read) {
        Some(Ok(Envelope::Request { id, method, .. })) if method == "tools/call" => Sent::Call(id),
        Some(Ok(Envelope::Notification { method, params }))
            if method == "notifications/cancelled" =>
        {
            let id = params.as_ref().and_then(|params| params.get("requestId"));
            id.and_then(Id::read).map_or(Sent::Other, Sent::Cancel)
        }
        _ => Sent::Other,
    }
}

/// Sends the app `message`, on a line of its own.
fn say(message: &str) {
    say_on(output::stdout().lock(), message);
}

/// Sends the app `message` on `stdout`, as [`say`] does. An app that takes no
/// more ends `ap mcp`.
fn say_on(mut stdout: io::StdoutLock, message: &str) {
    let written = (stdout.write_all(message.as_bytes()))
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush());
    if let Err(error) = written {
        fail(&format!("can't write to standard output: {error}"));
    }
}

/// The JSON-RPC error `code` that answers the request `id`.
fn error(id: Id, code: i32, message: String) -> String {
    let result = Err(Error {
        code,
        message,
        data: None,
    });
    Message::Response { id, result }.write().unwrap_or_default()
}

/// What the run answers a tool with, which comes as a command's output.
struct Answer {
    stream: UnixStream,
    /// The last message of it, and how far it was read.
    part: io::Cursor<Vec<u8>>,
}

impl Read for Answer {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.part.position() == self.part.get_ref().len() as u64 {
            match runs::read_from_run(&mut self.stream)? {
                Some(FromRun::Stdout(part)) if !part.is_empty() => {
                    self.part = io::Cursor::new(part);
                }
                Some(FromRun::End(End::Exited(0))) => return Ok(0),
                Some(FromRun::End(End::Failed(_, reason))) => {
                    return Err(io::Error::other(reason));
                }
                None => return Err(io::Error::other("the run hung up")),
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        self.part.read(buffer)
    }
}
