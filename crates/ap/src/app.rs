//! What `ap mcp` serves an app: MCP on one line for each message, with
//! [`mcp`], as the guest's built-in MCP server serves it to the agent.
//!
//! One thread reads what the app sends, and answers all but the calls. Each
//! call has a thread of its own, so none holds up the next message, and a
//! cancelled one ends as soon as the app says so: [`serve`] hangs up on its
//! tool. The run then does nothing for a tool whose turn hadn't come, and
//! goes on with one that it had started, so no key or button stays pressed.
//! A tool's whole answer is read before any of it is written, so an app that
//! doesn't read holds up only itself.
//!
//! What comes from the run is the guest's, so [`read_answer`] reads it as
//! strictly as the init reads its compositor.

use std::io::{self, BufRead, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use acp::{Error, Id};
use guest::mcp::{Carried, app_answer, guest_tool, mcp_carried};
use guest::protocol::Tool;
use mcp::Offered;

use crate::runs::{self, End, FromRun};

/// The tools that an app gets: those of the desktop.
const OFFERED: Offered = Offered {
    computer: true,
    agents: false,
};
/// The most calls that are carried out at once.
const MAX_CALLS: usize = 16;

/// Has the run carry out a tool that a call of the app asks for.
pub type CarryOut<'a> = &'a (dyn Fn(&Call, &Tool) -> Result<Carried, String> + Sync);

/// Serves what comes on `input`, until it ends and each call has been
/// answered on `output`. An app that takes no more ends `ap mcp`, with
/// `gone`.
pub fn serve(
    mut input: impl BufRead,
    output: impl Write + Send,
    carry_out: CarryOut,
    gone: fn(&io::Error) -> !,
) {
    let server = Server {
        output: Mutex::new(output),
        carry_out,
        gone,
        calls: Mutex::new(Vec::new()),
    };
    thread::scope(|scope| {
        while let Some(line) = control::read_line(&mut input) {
            let line = match line {
                Ok(line) => line,
                Err(refusal) => {
                    let why = format!("a line is longer than {} bytes", acp::MAX_MESSAGE);
                    server.say(&mcp::error(&Id::Null, refusal.code(), &why));
                    continue;
                }
            };
            match mcp::read_line(&line) {
                mcp::Message::Request(request) if request.calls_tool() => {
                    match server.begin(request.id.clone()) {
                        Some(call) => {
                            let server = &server;
                            scope.spawn(move || server.answer(&call, &request));
                        }
                        None => {
                            let why = format!("{MAX_CALLS} calls are under way already");
                            server.say(&mcp::error(&request.id, Error::INTERNAL, &why));
                        }
                    }
                }
                mcp::Message::Request(request) => {
                    server.say(request.answer(OFFERED, &|_| Err(String::new())).json());
                }
                mcp::Message::Answered(answer) => server.say(answer.json()),
                mcp::Message::Cancelled(id) => server.cancel(&id),
                mcp::Message::Quiet => {}
            }
        }
    });
}

/// What an app is served with.
struct Server<'a, W> {
    output: Mutex<W>,
    carry_out: CarryOut<'a>,
    gone: fn(&io::Error) -> !,
    /// The calls under way.
    calls: Mutex<Vec<Arc<Call>>>,
}

/// One of the app's calls.
pub struct Call {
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

impl Call {
    /// Has the call wait for the tool that the run carries out on `stream`,
    /// which is hung up on once the app cancels the call. Returns whether it
    /// waits, which it doesn't once the app has cancelled it.
    pub fn waits_for(&self, stream: &UnixStream) -> io::Result<bool> {
        let mut state = lock(&self.state);
        if !state.cancelled {
            state.tool = Some(stream.try_clone()?);
        }
        Ok(!state.cancelled)
    }
}

impl<W: Write> Server<'_, W> {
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

    /// Answers `call`, which is `request`, unless the app cancels it first.
    fn answer(&self, call: &Arc<Call>, request: &mcp::Request) {
        let answer = request.answer(OFFERED, &|tool| {
            (self.carry_out)(call, &guest_tool(tool)).map(mcp_carried)
        });
        // The call counts as under way until its answer can be written, so
        // an app that doesn't read has no more answers kept for it than
        // calls. It stops counting before the app can have read the answer.
        let output = lock(&self.output);
        lock(&self.calls).retain(|other| !Arc::ptr_eq(other, call));
        if !lock(&call.state).cancelled {
            self.say_on(output, answer.json());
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

    /// Sends the app `message`, on a line of its own.
    fn say(&self, message: &str) {
        self.say_on(lock(&self.output), message);
    }

    /// Sends the app `message` on `output`, as [`Server::say`] does.
    fn say_on(&self, mut output: MutexGuard<'_, W>, message: &str) {
        let written = (output.write_all(message.as_bytes()))
            .and_then(|()| output.write_all(b"\n"))
            .and_then(|()| output.flush());
        if let Err(error) = written {
            (self.gone)(&error);
        }
    }
}

/// Reads what the run answers `tool` with from `stream`.
pub fn read_answer(stream: impl Read, tool: &Tool) -> Result<Carried, String> {
    let mut answer = Answer {
        stream,
        part: io::Cursor::default(),
    };
    app_answer(&mut answer, tool)
}

/// What the run answers a tool with, which comes as a command's output.
struct Answer<S> {
    stream: S,
    /// The last message of it, and how far it was read.
    part: io::Cursor<Vec<u8>>,
}

impl<S: Read> Read for Answer<S> {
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
