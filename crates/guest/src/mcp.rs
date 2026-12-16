//! The guest's built-in MCP server, which SPEC.md's `Agents calling agents`
//! names. In a boot with a desktop, or whose agent may call an agent, the
//! init serves it on [`PORT`] of the guest's loopback, over MCP's streamable
//! HTTP transport, at [`PATH`], with the tools that the boot has, as
//! [`Offered`] says. An agent that may call an agent gets the tools that call
//! one, which the host carries out, as [`call_host`] says. A boot with a
//! desktop gets the computer-use tools that SPEC.md's `OS` tables name, and
//! the server carries out each pixel-level one through the host, but for text
//! that the desktop's keyboard layout can't type, and asks the compositor for
//! the rest, as [`carry_out`] says. `launch` starts its
//! program as the [`Launch`] it is given says, before it asks the compositor
//! for the program's first window, and stops waiting for it once the
//! program, and every process in its group, has ended. `batch` calls the
//! other tools in turn, as [`batch`] says.
//!
//! Any program in the guest can send it anything, so the reader is strict
//! and bounded. A request is an HTTP/1.1 `POST` to [`PATH`], with a head of
//! at most [`MAX_HEAD`] bytes, and a JSON body of at most [`MAX_BODY`] bytes
//! that its `Content-Length` gives. A request with an `Origin` header, as a
//! web page's request has, is refused, so a page in the guest's browser
//! can't use the server. A refused request gets an HTTP error status, and
//! its connection closes. Every other request gets its JSON-RPC answer, and
//! its connection stays open for the next, unless the client asks to close
//! it. A connection that stays quiet for [`IDLE`] closes, and the server
//! holds at most [`CONNECTIONS`] at once.
//!
//! The server answers each message with one JSON response, never a stream,
//! and offers no stream of its own, so a `GET` is refused. It keeps no
//! session. A bad argument, and a refusal from the host, are tool errors,
//! which the model sees.

use crate::agent::{self, DISPLAY, RUNTIME_DIRECTORY};
use crate::linux;
use crate::protocol::{
    Button, CALL_PORT, COMPUTER_PORT, Call, Computer, FromCompositor, LAUNCH_WAIT, MAX_PROMPT,
    MAX_TEXT, Point, ProtocolError, ToCompositor, ToGuest, ToHost, Window, is_name,
};
use acp::{Envelope, Error, Id};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use extensions::json::{self, Value};
use std::ffi::c_int;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// The port of the guest's loopback that the server listens on. It is below
/// 1024, so only root can bind it, and no program of the agent's can take
/// it, or serve something else in its place.
pub const PORT: u16 = 999;
/// The one path the server answers on.
pub const PATH: &str = "/mcp";
/// The server's name, which it gives in its answer to `initialize`, and
/// which each adapter registers it under.
pub const NAME: &str = "ap";
/// The most bytes a request's head may take.
pub const MAX_HEAD: usize = 8 * 1024;
/// The most bytes a request's body may take. It holds the longest key names
/// or text a computer-use tool takes, [`MAX_TEXT`] bytes, at six bytes to
/// each one as JSON escapes it, and room for the rest of the message. It
/// holds the longest prompt a call takes, [`MAX_PROMPT`] bytes, too, unless
/// JSON escapes most of them.
pub const MAX_BODY: usize = 64 * 1024;
/// The most connections the server holds at once. It answers one past that
/// with 503, and closes it.
pub const CONNECTIONS: usize = 16;
/// How long a connection may stay quiet, while it is read or written,
/// before it closes.
pub const IDLE: Duration = Duration::from_secs(60);
/// The most windows the server takes from the compositor in one list.
pub const MAX_WINDOWS: usize = 1024;
/// The most bytes of a window's PNG that the server takes from the
/// compositor. A window is no larger than the screen, whose PNG is at most
/// about 3 MiB even when nothing in it compresses.
pub const MAX_PNG: usize = 8 << 20;
/// The most bytes of a window's UI tree that the server takes from the
/// compositor. A tree holds at most a mebibyte of text, which JSON escapes
/// at six bytes to a byte at most, and its elements' other fields.
pub const MAX_TREE: usize = 8 << 20;
/// The most steps a batch takes.
pub const MAX_STEPS: usize = 32;
/// How long the server waits for the compositor's whole answer, which may
/// first have to start, past the [`LAUNCH_WAIT`] that `launch` waits.
const COMPOSITOR_ANSWER: Duration = Duration::from_secs(10);
/// How long the server waits past that for the compositor to type a text. A
/// guard against a hang: the compositor may wait for the screen to settle
/// after each 48 characters of [`MAX_TEXT`], 3 seconds at most each time.
const TYPE_WAIT: Duration = Duration::from_secs(300);
/// How often, in milliseconds, `launch` checks whether its program, and
/// every process in its group, has ended, while it waits for the
/// compositor's answer.
const ENDED_CHECK: c_int = 50;
/// The most header fields a request may have.
const HEADERS: usize = 32;
/// The versions of MCP the server speaks, newest first. A client that asks
/// for another gets the newest.
const VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

/// Each tool that calls an agent, from SPEC.md's `Agents calling agents`,
/// with its arguments, as `tools/list` lists them.
const AGENT_TOOLS: &str = concat!(
    r#"{"name":"list_agents","description":"Returns the names of the agents you "#,
    r#"may call, as a JSON array, sorted.","#,
    r#""inputSchema":{"type":"object","properties":{},"additionalProperties":false}},"#,
    r#"{"name":"start_agent","description":"Starts a run of the agent, with the "#,
    r#"prompt as its first turn, and returns when that turn ends, as a JSON object "#,
    r#"of run, the run's name, stop, the turn's stop reason, or null while the turn "#,
    r#"goes on, and text, what the agent wrote in the turn so far. The run stays "#,
    r#"open for message_agent until you stop it, or your own run ends.","#,
    r#""inputSchema":{"type":"object","properties":{"agent":{"type":"string","#,
    r#""description":"The agent's name, as list_agents gives it."},"#,
    r#""prompt":{"type":"string"}},"#,
    r#""required":["agent","prompt"],"additionalProperties":false}},"#,
    r#"{"name":"message_agent","description":"Sends the prompt to a run that you "#,
    r#"started, and returns when that turn ends, as start_agent does.","#,
    r#""inputSchema":{"type":"object","properties":{"run":{"type":"string","#,
    r#""description":"The run's name, as start_agent gives it."},"#,
    r#""prompt":{"type":"string"}},"#,
    r#""required":["run","prompt"],"additionalProperties":false}},"#,
    r#"{"name":"wait_agent","description":"Returns when the turn of a run that you "#,
    r#"started ends, as start_agent does. Call it when a turn returned with a null "#,
    r#"stop.","#,
    r#""inputSchema":{"type":"object","properties":{"run":{"type":"string","#,
    r#""description":"The run's name, as start_agent gives it."}},"#,
    r#""required":["run"],"additionalProperties":false}},"#,
    r#"{"name":"stop_agent","description":"Stops a run that you started.","#,
    r#""inputSchema":{"type":"object","properties":{"run":{"type":"string","#,
    r#""description":"The run's name, as start_agent gives it."}},"#,
    r#""required":["run"],"additionalProperties":false}}"#,
);

/// Each computer-use tool in SPEC.md's `OS` tables that the server has,
/// with its arguments, as `tools/list` lists them.
const COMPUTER_TOOLS: &str = concat!(
    r#"{"name":"screenshot","description":"Returns the whole screen as a PNG.","#,
    r#""inputSchema":{"type":"object","properties":{},"additionalProperties":false}},"#,
    r#"{"name":"pointer_move","description":"Moves the pointer. Coordinates are "#,
    r#"screen pixels, counted from the top left corner.","#,
    r#""inputSchema":{"type":"object","properties":{"#,
    r#""x":{"type":"integer","minimum":0},"y":{"type":"integer","minimum":0}},"#,
    r#""required":["x","y"],"additionalProperties":false}},"#,
    r#"{"name":"click","description":"Moves the pointer there and clicks. "#,
    r#"Coordinates are screen pixels, counted from the top left corner.","#,
    r#""inputSchema":{"type":"object","properties":{"#,
    r#""x":{"type":"integer","minimum":0},"y":{"type":"integer","minimum":0},"#,
    r#""button":{"type":"string","enum":["left","middle","right"],"default":"left"},"#,
    r#""count":{"type":"integer","minimum":1,"maximum":3,"default":1,"#,
    r#""description":"2 for a double click, 3 for a triple click"}},"#,
    r#""required":["x","y"],"additionalProperties":false}},"#,
    r#"{"name":"drag","description":"Presses the left button at x and y, moves "#,
    r#"to to_x and to_y, and releases it. Coordinates are screen pixels, counted "#,
    r#"from the top left corner.","#,
    r#""inputSchema":{"type":"object","properties":{"#,
    r#""x":{"type":"integer","minimum":0},"y":{"type":"integer","minimum":0},"#,
    r#""to_x":{"type":"integer","minimum":0},"to_y":{"type":"integer","minimum":0}},"#,
    r#""required":["x","y","to_x","to_y"],"additionalProperties":false}},"#,
    r#"{"name":"scroll","description":"Moves the pointer there, and turns the "#,
    r#"wheel dx steps right and dy steps down, where a negative count turns it "#,
    r#"left or up. Coordinates are screen pixels, counted from the top left "#,
    r#"corner.","#,
    r#""inputSchema":{"type":"object","properties":{"#,
    r#""x":{"type":"integer","minimum":0},"y":{"type":"integer","minimum":0},"#,
    r#""dx":{"type":"integer"},"dy":{"type":"integer"}},"#,
    r#""required":["x","y","dx","dy"],"additionalProperties":false}},"#,
    r#"{"name":"key","description":"Presses the keys in order, and releases "#,
    r#"them in reverse order.","#,
    r#""inputSchema":{"type":"object","properties":{"keys":{"type":"string","#,
    r#""description":"Key names joined by +, such as ctrl+l or Return. ctrl, alt, "#,
    r#"shift, and super name the modifiers, and every other key name is an XKB "#,
    r#"keysym name."}},"required":["keys"],"additionalProperties":false}},"#,
    r#"{"name":"type","description":"Types the text.","#,
    r#""inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"#,
    r#""required":["text"],"additionalProperties":false}},"#,
    r#"{"name":"windows","description":"Lists the windows, each with its ID, title, "#,
    r#"app ID, position, size, and whether it has the keyboard, as a JSON array of "#,
    r#"objects with id, title, app_id, x, y, width, height, and focused. x and y "#,
    r#"are the window's top left corner, in screen pixels.","#,
    r#""inputSchema":{"type":"object","properties":{},"additionalProperties":false}},"#,
    r#"{"name":"launch","description":"Starts the program, with no shell, and "#,
    r#"returns the ID of the first window it opens, or says that none opened "#,
    r#"within 10 seconds, or that the program ended first, with its exit "#,
    r#"status.","#,
    r#""inputSchema":{"type":"object","properties":{"command":{"type":"array","#,
    r#""items":{"type":"string"},"minItems":1,"description":"The program, then "#,
    r#"its arguments."}},"required":["command"],"additionalProperties":false}},"#,
    r#"{"name":"focus","description":"Raises the window and gives it the keyboard.","#,
    r#""inputSchema":{"type":"object","properties":{"window":{"type":"integer","#,
    r#""minimum":1,"maximum":4294967295,"description":"The window's ID, as windows "#,
    r#"gives it."}},"required":["window"],"additionalProperties":false}},"#,
    r#"{"name":"move","description":"Moves the window's top left corner to x and "#,
    r#"y, in screen pixels, and resizes it to width and height when given them. "#,
    r#"The window stays wholly on the screen.","#,
    r#""inputSchema":{"type":"object","properties":{"window":{"type":"integer","#,
    r#""minimum":1,"maximum":4294967295,"description":"The window's ID, as windows "#,
    r#"gives it."},"x":{"type":"integer","minimum":0},"#,
    r#""y":{"type":"integer","minimum":0},"#,
    r#""width":{"type":"integer","minimum":1},"height":{"type":"integer","minimum":1}},"#,
    r#""required":["window","x","y"],"additionalProperties":false}},"#,
    r#"{"name":"close","description":"Asks the window to close, as its own close "#,
    r#"button would.","#,
    r#""inputSchema":{"type":"object","properties":{"window":{"type":"integer","#,
    r#""minimum":1,"maximum":4294967295,"description":"The window's ID, as windows "#,
    r#"gives it."}},"required":["window"],"additionalProperties":false}},"#,
    r#"{"name":"capture","description":"Returns the window as a PNG.","#,
    r#""inputSchema":{"type":"object","properties":{"window":{"type":"integer","#,
    r#""minimum":1,"maximum":4294967295,"description":"The window's ID, as windows "#,
    r#"gives it."}},"required":["window"],"additionalProperties":false}},"#,
    r#"{"name":"ui_tree","description":"Returns the window's UI tree, from its "#,
    r#"app's accessibility data, as a JSON object for the window's element. Each "#,
    r#"element has id, role, name, actions, and children, which are elements, and "#,
    r#"x, y, width, and height in screen pixels when it has a place on the screen. "#,
    r#"A tree past 2000 elements, 64 levels, or a mebibyte of text stops at the "#,
    r#"first element past them, and an element whose children leave some out has "#,
    r#"unread, the number left out.","#,
    r#""inputSchema":{"type":"object","properties":{"window":{"type":"integer","#,
    r#""minimum":1,"maximum":4294967295,"description":"The window's ID, as windows "#,
    r#"gives it."}},"required":["window"],"additionalProperties":false}},"#,
    r#"{"name":"ui_act","description":"Performs one of the element's actions, such "#,
    r#"as pressing a button.","#,
    r#""inputSchema":{"type":"object","properties":{"window":{"type":"integer","#,
    r#""minimum":1,"maximum":4294967295,"description":"The window's ID, as windows "#,
    r#"gives it."},"element":{"type":"string","description":"The element's id, "#,
    r#"as ui_tree gives it."},"action":{"type":"string","description":"One of "#,
    r#"the element's actions, as ui_tree gives them."}},"#,
    r#""required":["window","element","action"],"additionalProperties":false}},"#,
    r#"{"name":"batch","description":"Runs the steps in order as one call, each as "#,
    r#"its own call would, and stops at the first that fails. Each step that sends "#,
    r#"input or changes a window waits for the screen to settle before the next "#,
    r#"starts. Returns how many steps ran, then the last one's result. A step "#,
    r#"can't be batch, or a tool that calls an agent.","#,
    r#""inputSchema":{"type":"object","properties":{"steps":{"type":"array","#,
    r#""minItems":1,"maxItems":32,"items":{"type":"object","properties":{"#,
    r#""name":{"type":"string","description":"The tool's name."},"#,
    r#""arguments":{"type":"object","description":"The tool's arguments."}},"#,
    r#""required":["name"],"additionalProperties":false}}},"#,
    r#""required":["steps"],"additionalProperties":false}}"#,
);

/// Which tools the server offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offered {
    /// The computer-use tools, which a boot with a desktop has.
    pub computer: bool,
    /// The tools that call an agent, which an agent whose `POLICY` allows
    /// an agent has.
    pub agents: bool,
}

/// The tools a step of a batch can be.
const COMPUTER: Offered = Offered {
    computer: true,
    agents: false,
};

/// What a tool asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tool {
    /// A pixel-level tool, which the host carries out.
    Host(Computer),
    /// One of the compositor's own tools, which the compositor answers.
    Compositor(ToCompositor),
    /// Starts the program that the first argument names, with the rest as
    /// its arguments, and waits for its first window.
    Launch(Vec<String>),
    /// Calls an agent, through the host.
    Call(Call),
}

/// What became of a tool that was carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Carried {
    /// A screenshot's PNG, or a window's.
    Png(Vec<u8>),
    /// The windows, in the order the compositor gave them.
    Windows(Vec<Window>),
    /// A window's UI tree, as JSON.
    Tree(String),
    /// The tool sent its input, or changed a window, and the screen
    /// settled.
    Settled,
    /// The tool sent its input, or changed a window, and the screen was
    /// still changing when the time limit passed.
    Unsettled,
    /// The window with this ID opened, and the screen settled, if
    /// `settled`.
    Opened { window: u32, settled: bool },
    /// The agents the caller may call, in the order the host gave them.
    Agents(Vec<String>),
    /// A turn of the called run named `run`, with ACP's stop reason `stop`
    /// once it ended, or `None` while it goes on, and `text`, what the
    /// agent wrote in it so far.
    Turn {
        run: String,
        stop: Option<String>,
        text: String,
    },
    /// The called run stopped.
    Stopped,
}

/// Carries out a tool, or says why it wasn't.
pub type Host<'a> = &'a dyn Fn(&Tool) -> Result<Carried, String>;

/// Starts a program, from its name and its arguments, in a process group of
/// its own, and returns that group's ID, and where the program's status
/// arrives once it ends.
pub type Launch<'a> = &'a dyn Fn(&[String]) -> io::Result<(u32, Receiver<io::Result<ExitStatus>>)>;

/// What carries out each tool for every connection.
type Shared = Arc<dyn Fn(&Tool) -> Result<Carried, String> + Send + Sync>;

/// Listens on [`PORT`] of the guest's loopback, and serves each connection
/// from a thread of its own, as the module says, with the tools `offered`,
/// and `host` carrying out each one.
pub fn start(
    offered: Offered,
    host: impl Fn(&Tool) -> Result<Carried, String> + Send + Sync + 'static,
) -> io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, PORT))?;
    let host: Shared = Arc::new(host);
    thread::spawn(move || accept(&listener, offered, &host));
    Ok(())
}

/// One connection the server holds, until it drops.
struct Held(Arc<AtomicUsize>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn accept(listener: &TcpListener, offered: Offered, host: &Shared) {
    let open = Arc::new(AtomicUsize::new(0));
    loop {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            // A failure such as too many open files passes, so the server
            // waits a little for it to pass, rather than spin.
            Err(_) => {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a failure such as too many open files passes, so the server waits for it rather than spin"
                )]
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        if open.fetch_add(1, Ordering::SeqCst) >= CONNECTIONS {
            open.fetch_sub(1, Ordering::SeqCst);
            // Lingering here would hold back every other connection.
            let _ = stream.write_all(&refusal(Status::Busy));
            continue;
        }
        let held = Held(Arc::clone(&open));
        let host = Arc::clone(host);
        // A thread that can't start drops `held` with its closure.
        let _ = thread::Builder::new().spawn(move || {
            let _held = held;
            let timed = (stream.set_read_timeout(Some(IDLE)))
                .and_then(|()| stream.set_write_timeout(Some(IDLE)));
            if timed.is_ok() {
                serve(&mut stream, offered, &*host);
                linger(&mut stream);
            }
        });
    }
}

/// Closes `stream` once the client has read what was written: ends what is
/// sent, and reads what the client sent until it hangs up. Closing with
/// bytes unread would reset the connection, and could lose the answer.
fn linger(stream: &mut TcpStream) {
    let _ = stream.shutdown(Shutdown::Write);
    let limit = (MAX_HEAD + MAX_BODY) as u64;
    let _ = io::copy(&mut stream.take(limit), &mut io::sink());
}

/// Answers each request on `stream`, as the module says, with the tools
/// `offered`, until the client hangs up, asks to close, or sends a request
/// the server refuses.
pub fn serve(stream: &mut (impl Read + Write), offered: Offered, host: Host) {
    let mut held = Vec::new();
    loop {
        let (answer, close) = match read_request(stream, &mut held) {
            Ok(Some(request)) => (respond(&request.body, offered, host), request.close),
            Ok(None) | Err(Refused::Ended) => return,
            Err(Refused::Status(status)) => (refusal(status), true),
        };
        if stream.write_all(&answer).is_err() || close {
            return;
        }
    }
}

/// A request the server takes.
struct Request {
    body: Vec<u8>,
    /// Whether the client asked to close the connection after it.
    close: bool,
}

/// Why a request isn't taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refused {
    /// The connection ended, or failed, so nothing can be answered.
    Ended,
    Status(Status),
}

/// The HTTP statuses that refuse a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    BadRequest,
    Forbidden,
    NotFound,
    MethodNotAllowed,
    LengthRequired,
    TooLarge,
    UnsupportedType,
    HeadTooLarge,
    NotImplemented,
    Busy,
    VersionNotSupported,
}

impl Status {
    fn line(self) -> &'static str {
        match self {
            Status::BadRequest => "400 Bad Request",
            Status::Forbidden => "403 Forbidden",
            Status::NotFound => "404 Not Found",
            Status::MethodNotAllowed => "405 Method Not Allowed",
            Status::LengthRequired => "411 Length Required",
            Status::TooLarge => "413 Content Too Large",
            Status::UnsupportedType => "415 Unsupported Media Type",
            Status::HeadTooLarge => "431 Request Header Fields Too Large",
            Status::NotImplemented => "501 Not Implemented",
            Status::Busy => "503 Service Unavailable",
            Status::VersionNotSupported => "505 HTTP Version Not Supported",
        }
    }

    fn reason(self) -> String {
        match self {
            Status::BadRequest => "the request isn't HTTP/1.1 as this server reads it".into(),
            Status::Forbidden => "a request from a web page is refused".into(),
            Status::NotFound => format!("the server answers only on {PATH}"),
            Status::MethodNotAllowed => "the server takes only POST".into(),
            Status::LengthRequired => "a request needs a Content-Length".into(),
            Status::TooLarge => format!("a body takes at most {MAX_BODY} bytes"),
            Status::UnsupportedType => "a body is application/json".into(),
            Status::HeadTooLarge => format!("a head takes at most {MAX_HEAD} bytes"),
            Status::NotImplemented => "a body has no Transfer-Encoding".into(),
            Status::Busy => format!("the server holds {CONNECTIONS} connections already"),
            Status::VersionNotSupported => "the server speaks only HTTP/1.1".into(),
        }
    }
}

/// The answer to a refused request, which closes its connection.
fn refusal(status: Status) -> Vec<u8> {
    let reason = status.reason() + "\n";
    let allow = match status {
        Status::MethodNotAllowed => "Allow: POST\r\n",
        _ => "",
    };
    let head = format!(
        "HTTP/1.1 {}\r\n{allow}Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        status.line(),
        reason.len()
    );
    (head + &reason).into_bytes()
}

/// Reads the next request from `stream`, with what was read of it already
/// in `held`, or `None` if the client hung up between requests. What `held`
/// keeps after it belongs to the next request.
fn read_request(stream: &mut impl Read, held: &mut Vec<u8>) -> Result<Option<Request>, Refused> {
    let (taken, length, close) = loop {
        if !held.is_empty() {
            let mut fields = [httparse::EMPTY_HEADER; HEADERS];
            let mut parsed = httparse::Request::new(&mut fields);
            match parsed.parse(held) {
                Ok(httparse::Status::Complete(taken)) if taken <= MAX_HEAD => {
                    let (length, close) = head(&parsed)?;
                    break (taken, length, close);
                }
                Ok(httparse::Status::Partial) if held.len() <= MAX_HEAD => {}
                Ok(_) | Err(httparse::Error::TooManyHeaders) => {
                    return Err(Refused::Status(Status::HeadTooLarge));
                }
                Err(_) => return Err(Refused::Status(Status::BadRequest)),
            }
        }
        if !fill(stream, held)? {
            return match held.is_empty() {
                true => Ok(None),
                false => Err(Refused::Ended),
            };
        }
    };
    held.drain(..taken);
    while held.len() < length {
        if !fill(stream, held)? {
            return Err(Refused::Ended);
        }
    }
    let body = held.drain(..length).collect();
    Ok(Some(Request { body, close }))
}

/// Reads what `stream` has next onto `held`. Returns `false` once the
/// client has hung up.
fn fill(stream: &mut impl Read, held: &mut Vec<u8>) -> Result<bool, Refused> {
    let mut buffer = [0; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return Ok(false),
            Ok(len) => {
                held.extend_from_slice(&buffer[..len]);
                return Ok(true);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(Refused::Ended),
        }
    }
}

/// The body's length, and whether to close after it, from a request's
/// head, or why the request is refused.
fn head(request: &httparse::Request) -> Result<(usize, bool), Refused> {
    let refuse = |status| Err(Refused::Status(status));
    if request.version != Some(1) {
        return refuse(Status::VersionNotSupported);
    }
    let (mut length, mut close, mut json) = (None, false, false);
    for field in request.headers.iter() {
        let value = field.value;
        match field.name.to_ascii_lowercase().as_str() {
            "content-length" => {
                // Digits only: no sign, space, or list, which readers read
                // in different ways.
                let parsed = (!value.is_empty() && value.iter().all(u8::is_ascii_digit))
                    .then(|| std::str::from_utf8(value).ok()?.parse::<usize>().ok())
                    .flatten();
                match (parsed, length) {
                    (Some(parsed), None) => length = Some(parsed),
                    (Some(parsed), Some(before)) if parsed == before => {}
                    _ => return refuse(Status::BadRequest),
                }
            }
            "transfer-encoding" => return refuse(Status::NotImplemented),
            "origin" => return refuse(Status::Forbidden),
            "content-type" => {
                let media = value.split(|byte| *byte == b';').next().unwrap_or_default();
                json = media.trim_ascii().eq_ignore_ascii_case(b"application/json");
            }
            "connection" => {
                close |= (value.split(|byte| *byte == b','))
                    .any(|token| token.trim_ascii().eq_ignore_ascii_case(b"close"));
            }
            _ => {}
        }
    }
    if request.path != Some(PATH) {
        return refuse(Status::NotFound);
    }
    if request.method != Some("POST") {
        return refuse(Status::MethodNotAllowed);
    }
    match length {
        None => refuse(Status::LengthRequired),
        Some(length) if length > MAX_BODY => refuse(Status::TooLarge),
        Some(_) if !json => refuse(Status::UnsupportedType),
        Some(length) => Ok((length, close)),
    }
}

/// The HTTP answer to a JSON-RPC message.
fn respond(body: &[u8], offered: Offered, host: Host) -> Vec<u8> {
    let (status, json) = match answer(body, offered, host) {
        None => return b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_vec(),
        Some(Answer::Result(json)) => ("200 OK", json),
        Some(Answer::Refused(json)) => ("400 Bad Request", json),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        json.len()
    );
    (head + &json).into_bytes()
}

/// A JSON-RPC answer.
enum Answer {
    /// A result or an error, for a request the server read.
    Result(String),
    /// An error for a message that isn't a request, with a `null` ID, as
    /// JSON-RPC 2.0 answers one.
    Refused(String),
}

/// The answer to the JSON-RPC message in `body`, or `None` for one that
/// takes none: a notification, or a client's answer.
fn answer(body: &[u8], offered: Offered, host: Host) -> Option<Answer> {
    let message = std::str::from_utf8(body).ok().and_then(json::parse);
    let Some(message) = message else {
        let error = error(&Id::Null, Error::PARSE, "the body isn't JSON");
        return Some(Answer::Refused(error));
    };
    // MCP's IDs are never null.
    let (id, method, params) = match Envelope::read(message) {
        Ok(Envelope::Request { id, method, params }) if id != Id::Null => (id, method, params),
        Ok(Envelope::Notification { .. }) => return None,
        Ok(Envelope::Response { id, .. }) if id != Id::Null => return None,
        _ => {
            let message = "the body isn't a JSON-RPC 2.0 message";
            return Some(Answer::Refused(error(
                &Id::Null,
                Error::INVALID_REQUEST,
                message,
            )));
        }
    };
    match &params {
        None => {}
        Some(Value::Object(members)) if json::repeated(members).is_none() => {}
        Some(_) => {
            let error = error(&id, Error::INVALID_PARAMS, "params is an object");
            return Some(Answer::Result(error));
        }
    }
    let params = params.as_ref();
    let result = match method.as_str() {
        "initialize" => Ok(initialize(params)),
        "ping" => Ok("{}".to_owned()),
        "tools/list" => Ok(tools(offered)),
        "tools/call" => call(params, offered, host),
        _ => Err((
            Error::METHOD_NOT_FOUND,
            format!("no method is named {method:?}"),
        )),
    };
    Some(Answer::Result(match result {
        Ok(result) => format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#),
        Err((code, message)) => error(&id, code, &message),
    }))
}

/// A JSON-RPC error, for the request `id`, as JSON.
fn error(id: &Id, code: i32, message: &str) -> String {
    let message = json::string(message);
    format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{code},"message":{message}}}}}"#)
}

/// What `initialize` answers: the version the client asked for, if the
/// server speaks it, or else the newest it speaks.
fn initialize(params: Option<&Value>) -> String {
    let asked = params.and_then(|params| params.get("protocolVersion"));
    let asked = asked.and_then(Value::as_str);
    let version = (VERSIONS.iter())
        .find(|version| Some(**version) == asked)
        .unwrap_or(&VERSIONS[0]);
    format!(
        r#"{{"protocolVersion":"{version}","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"{NAME}","version":"{}"}}}}"#,
        env!("CARGO_PKG_VERSION")
    )
}

/// What `tools/list` answers: the tools `offered`, those that call an agent
/// first.
fn tools(offered: Offered) -> String {
    let lists = [
        (offered.agents, AGENT_TOOLS),
        (offered.computer, COMPUTER_TOOLS),
    ];
    let listed: Vec<&str> = (lists.into_iter())
        .filter(|(offered, tools)| *offered && !tools.is_empty())
        .map(|(_, tools)| tools)
        .collect();
    format!(r#"{{"tools":[{}]}}"#, listed.join(","))
}

/// What `tools/call` answers: the tool's result, a tool error, or a
/// JSON-RPC error for a call that names no tool the server offers.
fn call(params: Option<&Value>, offered: Offered, host: Host) -> Result<String, (i32, String)> {
    let name = params.and_then(|params| params.get("name"));
    let Some(name) = name.and_then(Value::as_str) else {
        return Err((
            Error::INVALID_PARAMS,
            "tools/call needs the tool's name".to_owned(),
        ));
    };
    let arguments = params.and_then(|params| params.get("arguments"));
    let result = match name {
        "batch" if offered.computer => batch(arguments, offered, host),
        _ => carried(name, arguments, offered, host)
            .map_err(|reason| (Error::INVALID_PARAMS, reason))?,
    };
    Ok(result.json())
}

/// What a tool's call returns: the items of its content, as JSON, and
/// whether it failed.
struct Outcome {
    content: String,
    failed: bool,
}

impl Outcome {
    /// A result that says `text`, and fails if `failed`.
    fn text(text: &str, failed: bool) -> Outcome {
        let text = json::string(text);
        Outcome {
            content: format!(r#"{{"type":"text","text":{text}}}"#),
            failed,
        }
    }

    /// The result as JSON, with `isError` when it failed.
    fn json(&self) -> String {
        let failed = if self.failed {
            r#","isError":true"#
        } else {
            ""
        };
        format!(r#"{{"content":[{}]{failed}}}"#, self.content)
    }
}

/// Carries out the tool `name` with `arguments`, and returns its result, a
/// tool error for a bad argument or a refusal, or why no tool that is
/// `offered` has that name.
fn carried(
    name: &str,
    arguments: Option<&Value>,
    offered: Offered,
    host: Host,
) -> Result<Outcome, String> {
    let request = match tool(name, arguments, offered) {
        None => return Err(format!("no tool is named {name:?}")),
        Some(Err(reason)) => return Ok(Outcome::text(&reason, true)),
        Some(Ok(request)) => request,
    };
    let done = |text: &str| Outcome::text(text, false);
    Ok(match host(&request) {
        Ok(Carried::Png(png)) => Outcome {
            content: format!(
                r#"{{"type":"image","data":"{}","mimeType":"image/png"}}"#,
                STANDARD.encode(png)
            ),
            failed: false,
        },
        Ok(Carried::Windows(windows)) => done(&windows_json(&windows)),
        Ok(Carried::Tree(tree)) => done(&tree),
        Ok(Carried::Settled) => done(&format!("Done. {SETTLED}")),
        Ok(Carried::Unsettled) => done(&format!("Done. {UNSETTLED}")),
        Ok(Carried::Opened { window, settled }) => done(&format!(
            "Opened window {window}. {}",
            if settled { SETTLED } else { UNSETTLED }
        )),
        Ok(Carried::Agents(mut agents)) => {
            agents.sort();
            let each: Vec<String> = agents.iter().map(|agent| json::string(agent)).collect();
            done(&format!("[{}]", each.join(",")))
        }
        Ok(Carried::Turn { run, stop, text }) => done(&format!(
            r#"{{"run":{},"stop":{},"text":{}}}"#,
            json::string(&run),
            stop.map_or_else(|| "null".to_owned(), |stop| json::string(&stop)),
            json::string(&text)
        )),
        Ok(Carried::Stopped) => done("The run stopped."),
        Err(reason) => Outcome::text(&reason, true),
    })
}

/// What `batch` returns. It carries out each step in turn, as its own call
/// would, so a step that sends input waits for the screen before the next
/// starts, until a step fails. A step that names no computer-use tool, or
/// names `batch`, fails, so no batch waits on an agent's turn. The result
/// is a text that says how many steps ran, the failed one included, and
/// how many there are, and then the last step's result, and fails when that
/// step failed. Steps that aren't a list of steps are a bad argument, and
/// run nothing.
fn batch(arguments: Option<&Value>, offered: Offered, host: Host) -> Outcome {
    let steps = Arguments::read("batch", &["steps"], arguments).and_then(|read| read.steps());
    let steps = match steps {
        Ok(steps) => steps,
        Err(reason) => return Outcome::text(&reason, true),
    };
    let mut ran = 0;
    let last = loop {
        let (name, arguments) = steps[ran];
        ran += 1;
        let outcome = match name {
            "batch" => Outcome::text("a step can't be batch", true),
            _ if offered.agents && agent_tool(name, None).is_some() => {
                Outcome::text("a step can't call an agent", true)
            }
            _ => carried(name, arguments, COMPUTER, host)
                .unwrap_or_else(|reason| Outcome::text(&reason, true)),
        };
        if outcome.failed || ran == steps.len() {
            break outcome;
        }
    };
    let plural = if steps.len() == 1 { "" } else { "s" };
    let count = Outcome::text(
        &format!("Ran {ran} of {} step{plural}.", steps.len()),
        false,
    );
    Outcome {
        content: format!("{},{}", count.content, last.content),
        failed: last.failed,
    }
}

/// What a tool that waits says when the screen settled, and when it didn't.
const SETTLED: &str = "The screen settled.";
const UNSETTLED: &str = "The screen was still changing when the time limit passed.";

/// `windows` as JSON: an array of objects, each with a window's `id`,
/// `title`, `app_id`, `x`, `y`, `width`, `height`, and `focused`.
fn windows_json(windows: &[Window]) -> String {
    let each: Vec<String> = (windows.iter())
        .map(|window| {
            format!(
                r#"{{"id":{},"title":{},"app_id":{},"x":{},"y":{},"width":{},"height":{},"focused":{}}}"#,
                window.id,
                json::string(&window.title),
                json::string(&window.app_id),
                window.x,
                window.y,
                window.width,
                window.height,
                window.focused
            )
        })
        .collect();
    format!("[{}]", each.join(","))
}

/// What the tool `name` asks for with `arguments`, or why the arguments are
/// wrong, or `None` if no tool that is `offered` has that name.
fn tool(name: &str, arguments: Option<&Value>, offered: Offered) -> Option<Result<Tool, String>> {
    let computer = (offered.computer).then(|| computer_tool(name, arguments));
    let agents = || (offered.agents).then(|| agent_tool(name, arguments));
    computer.flatten().or_else(|| agents().flatten())
}

/// What the tool that calls an agent named `name` asks for with
/// `arguments`, or why the arguments are wrong, or `None` if no such tool
/// has that name.
fn agent_tool(name: &str, arguments: Option<&Value>) -> Option<Result<Tool, String>> {
    let names: &[&str] = match name {
        "list_agents" => &[],
        "start_agent" => &["agent", "prompt"],
        "message_agent" => &["run", "prompt"],
        "wait_agent" | "stop_agent" => &["run"],
        _ => return None,
    };
    Some(
        Arguments::read(name, names, arguments).and_then(|arguments| {
            Ok(Tool::Call(match name {
                "list_agents" => Call::List,
                "start_agent" => Call::Start {
                    agent: arguments.name("agent")?,
                    prompt: arguments.prompt()?,
                },
                "message_agent" => Call::Message {
                    run: arguments.name("run")?,
                    prompt: arguments.prompt()?,
                },
                "wait_agent" => Call::Wait {
                    run: arguments.name("run")?,
                },
                _ => Call::Stop {
                    run: arguments.name("run")?,
                },
            }))
        }),
    )
}

/// What the computer-use tool `name` asks for with `arguments`, or why the
/// arguments are wrong, or `None` if no such tool has that name.
fn computer_tool(name: &str, arguments: Option<&Value>) -> Option<Result<Tool, String>> {
    let names: &[&str] = match name {
        "windows" => &[],
        "launch" => &["command"],
        "focus" | "close" | "capture" | "ui_tree" => &["window"],
        "ui_act" => &["window", "element", "action"],
        "move" => &["window", "x", "y", "width", "height"],
        "screenshot" => &[],
        "pointer_move" => &["x", "y"],
        "click" => &["x", "y", "button", "count"],
        "drag" => &["x", "y", "to_x", "to_y"],
        "scroll" => &["x", "y", "dx", "dy"],
        "key" => &["keys"],
        "type" => &["text"],
        _ => return None,
    };
    Some(
        Arguments::read(name, names, arguments).and_then(|arguments| {
            let at = || -> Result<Point, String> {
                let x = arguments.number("x", 0, u16::MAX.into(), None)?;
                let y = arguments.number("y", 0, u16::MAX.into(), None)?;
                Ok(point(x, y))
            };
            let steps = |name| arguments.number(name, i16::MIN.into(), i16::MAX.into(), None);
            let window = || -> Result<u32, String> {
                Ok(arguments.number("window", 1, u32::MAX.into(), None)? as u32)
            };
            let compositor = |request| Ok(Tool::Compositor(request));
            Ok(Tool::Host(match name {
                "windows" => return compositor(ToCompositor::Windows),
                "launch" => return Ok(Tool::Launch(arguments.texts("command")?)),
                "focus" => return compositor(ToCompositor::Focus(window()?)),
                "move" => {
                    return compositor(ToCompositor::Move {
                        window: window()?,
                        to: at()?,
                        size: arguments.size()?,
                    });
                }
                "close" => return compositor(ToCompositor::Close(window()?)),
                "capture" => return compositor(ToCompositor::Capture(window()?)),
                "ui_tree" => return compositor(ToCompositor::UiTree(window()?)),
                "ui_act" => {
                    return compositor(ToCompositor::UiAct {
                        window: window()?,
                        element: arguments.text("element")?,
                        action: arguments.text("action")?,
                    });
                }
                "screenshot" => Computer::Screenshot,
                "pointer_move" => Computer::PointerMove(at()?),
                "click" => Computer::Click {
                    at: at()?,
                    button: arguments.button()?,
                    count: arguments.number("count", 1, 3, Some(1))? as u8,
                },
                "drag" => Computer::Drag {
                    from: at()?,
                    to: point(
                        arguments.number("to_x", 0, u16::MAX.into(), None)?,
                        arguments.number("to_y", 0, u16::MAX.into(), None)?,
                    ),
                },
                "scroll" => Computer::Scroll {
                    at: at()?,
                    dx: steps("dx")? as i16,
                    dy: steps("dy")? as i16,
                },
                "key" => Computer::Key(arguments.text("keys")?),
                _ => Computer::Type(lines(&arguments.text("text")?)?),
            }))
        }),
    )
}

/// `text` to type, with each line's end, a line feed, a carriage return, or
/// the two together, as one line feed. No key types any other control
/// character but a tab, so text with one is refused.
fn lines(text: &str) -> Result<String, String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    match (text.chars()).find(|c| c.is_control() && !matches!(c, '\n' | '\t')) {
        Some(control) => Err(format!(
            "text has the control character {control:?}, which no key types"
        )),
        None => Ok(text),
    }
}

/// A point from coordinates that [`Arguments::number`] has kept to a
/// `u16`'s range.
fn point(x: i64, y: i64) -> Point {
    Point {
        x: x as u16,
        y: y as u16,
    }
}

/// A tool's arguments, each of a name the tool takes.
struct Arguments<'a> {
    tool: &'a str,
    members: &'a [(String, Value)],
}

impl<'a> Arguments<'a> {
    /// The arguments of `tool`, which takes `names`, from `arguments`, which
    /// a call may leave out.
    fn read(
        tool: &'a str,
        names: &[&str],
        arguments: Option<&'a Value>,
    ) -> Result<Arguments<'a>, String> {
        let members = match arguments {
            None | Some(Value::Null) => &[][..],
            Some(Value::Object(members)) => members,
            Some(_) => return Err(format!("{tool}'s arguments are an object")),
        };
        if let Some(name) = json::repeated(members) {
            return Err(format!("{tool} was given {name} twice"));
        }
        match (members.iter()).find(|(name, _)| !names.contains(&name.as_str())) {
            Some((name, _)) => Err(format!("{tool} takes no argument named {name:?}")),
            None => Ok(Arguments { tool, members }),
        }
    }

    fn get(&self, name: &str) -> Option<&'a Value> {
        (self.members.iter())
            .find(|(member, _)| member == name)
            .map(|(_, value)| value)
    }

    /// The whole number `name`, from `min` to `max`, or `default` when it
    /// is left out.
    fn number(&self, name: &str, min: i64, max: i64, default: Option<i64>) -> Result<i64, String> {
        let wrong = || format!("{name} is a whole number from {min} to {max}");
        match self.get(name) {
            None => default.ok_or_else(|| format!("{} needs {name}", self.tool)),
            Some(value) => (acp::integer(value))
                .filter(|number| (min..=max).contains(number))
                .ok_or_else(wrong),
        }
    }

    /// The text `name`, of at most [`MAX_TEXT`] bytes.
    fn text(&self, name: &str) -> Result<String, String> {
        self.text_of_at_most(name, MAX_TEXT)
    }

    /// The text `name`, of at most `most` bytes.
    fn text_of_at_most(&self, name: &str, most: usize) -> Result<String, String> {
        match self.get(name) {
            None => Err(format!("{} needs {name}", self.tool)),
            Some(Value::String(text)) if text.len() <= most => Ok(text.clone()),
            Some(Value::String(_)) => Err(format!("{name} is at most {most} bytes")),
            Some(_) => Err(format!("{name} is text")),
        }
    }

    /// The name of an agent or a run, `name`: from 1 to [`MAX_TEXT`]
    /// bytes, with no NUL.
    fn name(&self, name: &str) -> Result<String, String> {
        match self.get(name) {
            Some(Value::String(text)) if !is_name(text.as_bytes()) => {
                Err(format!("{name} is from 1 to {MAX_TEXT} bytes, with no NUL"))
            }
            _ => self.text(name),
        }
    }

    /// The prompt, of at most [`MAX_PROMPT`] bytes.
    fn prompt(&self) -> Result<String, String> {
        self.text_of_at_most("prompt", MAX_PROMPT)
    }

    /// The list of text `name`, with one or more items, each of at most
    /// [`MAX_TEXT`] bytes, with no NUL, as a program's arguments are.
    fn texts(&self, name: &str) -> Result<Vec<String>, String> {
        let wrong = || {
            format!(
                "{name} is a list of one or more texts, each of at most {MAX_TEXT} bytes with no NUL"
            )
        };
        match self.get(name) {
            None => Err(format!("{} needs {name}", self.tool)),
            Some(Value::Array(items)) if !items.is_empty() => (items.iter())
                .map(|item| match item {
                    Value::String(text) if text.len() <= MAX_TEXT && !text.contains('\0') => {
                        Ok(text.clone())
                    }
                    _ => Err(wrong()),
                })
                .collect(),
            Some(_) => Err(wrong()),
        }
    }

    /// A batch's `steps`: from 1 to [`MAX_STEPS`], each an object with a
    /// tool's `name`, and its `arguments` if it has any, as `tools/call`
    /// gives them.
    fn steps(&self) -> Result<Vec<(&'a str, Option<&'a Value>)>, String> {
        let wrong = || {
            format!(
                "steps is a list of 1 to {MAX_STEPS} steps, each an object with a tool's name, \
                 and its arguments if it has any"
            )
        };
        let items = match self.get("steps") {
            None => return Err(format!("{} needs steps", self.tool)),
            Some(Value::Array(items)) if (1..=MAX_STEPS).contains(&items.len()) => items,
            Some(_) => return Err(wrong()),
        };
        (items.iter())
            .map(|item| {
                let step = Arguments::read("step", &["name", "arguments"], Some(item))
                    .map_err(|_| wrong())?;
                match step.get("name") {
                    Some(Value::String(name)) => Ok((name.as_str(), step.get("arguments"))),
                    _ => Err(wrong()),
                }
            })
            .collect()
    }

    /// The size that `width` and `height` give, each from 1 to 65535, or
    /// `None` when both are left out.
    fn size(&self) -> Result<Option<(u16, u16)>, String> {
        let side = |name| {
            self.number(name, 1, u16::MAX.into(), None)
                .map(|side| side as u16)
        };
        match (self.get("width"), self.get("height")) {
            (None, None) => Ok(None),
            (Some(_), Some(_)) => Ok(Some((side("width")?, side("height")?))),
            _ => Err(format!("{} takes width and height together", self.tool)),
        }
    }

    /// A click's button, left when it is left out.
    fn button(&self) -> Result<Button, String> {
        match self.get("button") {
            None => Ok(Button::Left),
            Some(Value::String(button)) if button == "left" => Ok(Button::Left),
            Some(Value::String(button)) if button == "middle" => Ok(Button::Middle),
            Some(Value::String(button)) if button == "right" => Ok(Button::Right),
            Some(_) => Err("button is left, middle, or right".to_owned()),
        }
    }
}

/// Carries out `tool`: through the host, for a pixel-level tool or a call
/// of an agent, and through the compositor, for one of its own. A
/// pixel-level tool asks the compositor for the windows first, and goes on
/// whatever it answers, so the first computer-use call starts the desktop,
/// whichever tool it is.
/// The compositor answers once it runs, so it runs when the tool goes on.
/// `launch` starts the program that `launch` the tool names, and the
/// compositor says which window it opened first, unless the program, and
/// every process in its group, ends before the compositor answers. It runs
/// as root, as the init does, because the compositor answers only root.
pub fn carry_out(tool: &Tool, launch: Launch) -> Result<Carried, String> {
    match tool {
        Tool::Host(request) => {
            // A compositor that can't start says why itself, and the host
            // carries out the tool without it.
            let _ = ask_compositor(&ToCompositor::Windows, || None);
            // The host carries out one at a time, but it doesn't know how
            // long the compositor types.
            static ONE: Mutex<()> = Mutex::new(());
            let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
            ask_host(request)
        }
        Tool::Compositor(request) => ask_compositor(request, || None),
        Tool::Call(call) => {
            let mut host = linux::connect_to_host(CALL_PORT)
                .map_err(|error| format!("can't ask the host: {error}"))?;
            call_host(&mut host, call)
        }
        Tool::Launch(command) => {
            let (group, reaped) = launch(command)
                .map_err(|error| format!("can't start {:?}: {error}", command[0]))?;
            // The status comes once, and a program that the program started
            // can go on in its group after it.
            let mut exited = None;
            let ended = || {
                exited = exited.or_else(|| reaped.try_recv().ok()?.ok());
                let status = exited.filter(|_| !linux::group_runs(group))?;
                let status = agent::status_of_exit(status);
                Some(format!("{:?} ended with status {status}", command[0]))
            };
            ask_compositor(&ToCompositor::Launched(group), ended)
        }
    }
}

/// Asks the host to carry out `request`, on a connection of its own to
/// [`COMPUTER_PORT`], and returns what it did, or its reason for refusing.
/// The host answers a tool that sends input once the screen settles, or
/// once the time limit passes. It types nothing of a text that has a
/// character with no key in the desktop's keyboard layout, so the compositor
/// types that text.
pub fn ask_host(request: &Computer) -> Result<Carried, String> {
    let failed = |error: io::Error| format!("can't ask the host: {error}");
    let mut host = linux::connect_to_host(COMPUTER_PORT).map_err(failed)?;
    ToHost::Computer(request.clone())
        .write(&mut host)
        .map_err(|error| format!("can't ask the host: {error:?}"))?;
    let mut png = Vec::new();
    loop {
        match ToGuest::read(&mut host) {
            Ok(Some(ToGuest::Png(part))) => png.extend(part),
            Ok(Some(ToGuest::Done)) => {
                return Ok(match request {
                    Computer::Screenshot => Carried::Png(png),
                    _ => Carried::Settled,
                });
            }
            Ok(Some(ToGuest::Unsettled)) => return Ok(Carried::Unsettled),
            Ok(Some(ToGuest::NoKey)) if let Computer::Type(text) = request => {
                return ask_compositor(&ToCompositor::Type(text.clone()), || None);
            }
            Ok(Some(ToGuest::Refused(reason))) => {
                return Err(String::from_utf8_lossy(&reason).into_owned());
            }
            _ => return Err("the host ended the request with no answer".to_owned()),
        }
    }
}

/// Asks the host for `call` on `host`, a connection of its own to
/// [`CALL_PORT`], and returns its answer: for [`Call::List`], each agent
/// that [`ToGuest::Agent`] names, until [`ToGuest::Done`], for
/// [`Call::Stop`], [`ToGuest::Done`], and for a call that takes a turn, the
/// [`ToGuest::Text`] parts, as UTF-8, until [`ToGuest::Turn`]. A refusal is
/// the host's reason.
pub fn call_host(host: &mut (impl Read + Write), call: &Call) -> Result<Carried, String> {
    ToHost::Call(call.clone())
        .write(host)
        .map_err(|error| format!("can't ask the host: {error:?}"))?;
    let turn = matches!(
        call,
        Call::Start { .. } | Call::Message { .. } | Call::Wait { .. }
    );
    let (mut agents, mut text) = (Vec::new(), Vec::new());
    loop {
        match (ToGuest::read(host), call) {
            (Ok(Some(ToGuest::Agent(agent))), Call::List) => agents.push(agent),
            (Ok(Some(ToGuest::Done)), Call::List) => return Ok(Carried::Agents(agents)),
            (Ok(Some(ToGuest::Done)), Call::Stop { .. }) => return Ok(Carried::Stopped),
            (Ok(Some(ToGuest::Text(part))), _) if turn => text.extend(part),
            (Ok(Some(ToGuest::Turn { run, stop })), _) if turn => {
                let text = String::from_utf8(text).map_err(|_| MALFORMED_ANSWER.to_owned())?;
                return Ok(Carried::Turn { run, stop, text });
            }
            (Ok(Some(ToGuest::Refused(reason))), _) => {
                return Err(String::from_utf8_lossy(&reason).into_owned());
            }
            (Ok(None) | Err(ProtocolError::Io(_)), _) => {
                return Err("the host ended the request with no answer".to_owned());
            }
            _ => return Err(MALFORMED_ANSWER.to_owned()),
        }
    }
}

/// What the server says of an answer from the host to a call that it
/// doesn't take.
const MALFORMED_ANSWER: &str = "the host's answer is malformed";

/// Asks the compositor for `request`, on a connection of its own to the
/// desktop's Wayland socket, and returns its answer, as
/// [`compositor_answer`] takes it. Until the answer begins, it asks `ended`
/// every [`ENDED_CHECK`] milliseconds, and returns the reason that `ended`
/// gives in its place. The compositor tells this connection from a
/// client's because it comes from root, and a connection to the socket
/// starts a compositor that isn't running, as [`crate::agent`] says.
fn ask_compositor(
    request: &ToCompositor,
    mut ended: impl FnMut() -> Option<String>,
) -> Result<Carried, String> {
    let failed = |error: io::Error| format!("can't ask the compositor: {error}");
    let waits = match request {
        ToCompositor::Launched(_) => LAUNCH_WAIT,
        ToCompositor::Type(_) => TYPE_WAIT,
        _ => Duration::ZERO,
    };
    let deadline = Instant::now() + waits + COMPOSITOR_ANSWER;
    let mut compositor =
        UnixStream::connect(Path::new(RUNTIME_DIRECTORY).join(DISPLAY)).map_err(failed)?;
    (compositor.set_write_timeout(Some(COMPOSITOR_ANSWER))).map_err(failed)?;
    request
        .write(&mut compositor)
        .map_err(|error| format!("can't ask the compositor: {error:?}"))?;
    let unread = |error| format!("can't read the compositor's answer: {error}");
    while !linux::readable_within(compositor.as_fd(), ENDED_CHECK).map_err(unread)?
        && Instant::now() < deadline
    {
        if let Some(reason) = ended() {
            return Err(reason);
        }
    }
    compositor_answer(&mut Until(&compositor, deadline), request)
}

/// A stream that reads nothing past a deadline.
struct Until<'a>(&'a UnixStream, Instant);

impl Read for Until<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let left = self.1.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.0.set_read_timeout(Some(left))?;
        self.0.read(buffer)
    }
}

/// Reads the compositor's answer to `request` from `answer`. The compositor
/// runs as `agent`, so this takes only what answers `request`: for
/// [`ToCompositor::Windows`], at most [`MAX_WINDOWS`] windows, then
/// [`FromCompositor::Done`], for [`ToCompositor::Capture`], a PNG of at
/// most [`MAX_PNG`] bytes, then [`FromCompositor::Done`], for
/// [`ToCompositor::UiTree`], from 1 to [`MAX_TREE`] bytes of UTF-8, then
/// [`FromCompositor::Done`], for [`ToCompositor::Launched`], one
/// [`FromCompositor::Opened`], and for it and each request that changes a
/// window, acts on one, or types, then [`FromCompositor::Done`] or
/// [`FromCompositor::Unsettled`]. A refusal is the compositor's reason.
pub fn compositor_answer(
    answer: &mut impl Read,
    request: &ToCompositor,
) -> Result<Carried, String> {
    use FromCompositor::{Done, Opened, Png, Refused, Tree, Unsettled};
    use ToCompositor::{Capture, Close, Focus, Launched, Move, Type, UiAct, UiTree, Windows};
    let (mut windows, mut bytes, mut opened) = (Vec::new(), Vec::new(), None);
    loop {
        let settled = match (FromCompositor::read(answer), request) {
            (Ok(Some(FromCompositor::Window(window))), Windows) if windows.len() < MAX_WINDOWS => {
                windows.push(window);
                continue;
            }
            (Ok(Some(Png(part))), Capture(_)) if bytes.len() + part.len() <= MAX_PNG => {
                bytes.extend(part);
                continue;
            }
            (Ok(Some(Tree(part))), UiTree(_)) if bytes.len() + part.len() <= MAX_TREE => {
                bytes.extend(part);
                continue;
            }
            (Ok(Some(Opened(window))), Launched(_)) if opened.is_none() => {
                opened = Some(window);
                continue;
            }
            (Ok(Some(Done)), Windows) => return Ok(Carried::Windows(windows)),
            (Ok(Some(Done)), Capture(_)) if !bytes.is_empty() => return Ok(Carried::Png(bytes)),
            (Ok(Some(Done)), UiTree(_)) if !bytes.is_empty() => {
                return String::from_utf8(bytes)
                    .map(Carried::Tree)
                    .map_err(|_| MALFORMED.to_owned());
            }
            (
                Ok(Some(Done)),
                Focus(_) | Move { .. } | Close(_) | Launched(_) | UiAct { .. } | Type(_),
            ) => true,
            (
                Ok(Some(Unsettled)),
                Focus(_) | Move { .. } | Close(_) | Launched(_) | UiAct { .. } | Type(_),
            ) => false,
            (Ok(Some(Refused(reason))), _) if opened.is_none() => {
                return Err(String::from_utf8_lossy(&reason).into_owned());
            }
            (Ok(None), _) => return Err("the compositor ended with no answer".to_owned()),
            (Err(crate::protocol::ProtocolError::Io(error)), _) => {
                return Err(format!("can't read the compositor's answer: {error}"));
            }
            _ => return Err(MALFORMED.to_owned()),
        };
        return match (request, opened) {
            (Launched(_), Some(window)) => Ok(Carried::Opened { window, settled }),
            (Launched(_), None) => Err(MALFORMED.to_owned()),
            (_, _) if settled => Ok(Carried::Settled),
            (_, _) => Ok(Carried::Unsettled),
        };
    }
}

/// What the server says of an answer from the compositor that it doesn't
/// take.
const MALFORMED: &str = "the compositor's answer is malformed";

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A connection whose client sends `sent`, at most `step` bytes a read,
    /// and whose answers collect in `answered`.
    struct Connection {
        sent: io::Cursor<Vec<u8>>,
        step: usize,
        answered: Vec<u8>,
    }

    impl Read for Connection {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let len = buffer.len().min(self.step);
            self.sent.read(&mut buffer[..len])
        }
    }

    impl Write for Connection {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.answered.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A window's UI tree, as the compositor gives it.
    const TREE: &str = r#"{"id":"/a","role":"push button","name":"Go","x":1,"y":2,"width":3,"height":4,"actions":["press"],"children":[]}"#;

    /// A host and a compositor that keep each request. The host refuses a
    /// point past 1279, as the real one does, and the compositor has the
    /// windows [`windows`] gives, and refuses to capture or change any
    /// other. Window 1's tree is [`TREE`], whose elements take only
    /// `press`. A program named `/opens` opens window 3, one named `/spins`
    /// opens it as the screen goes on changing, and any other opens none.
    #[derive(Default)]
    struct FakeHost(RefCell<Vec<Tool>>);

    impl FakeHost {
        fn carry_out(&self, tool: &Tool) -> Result<Carried, String> {
            self.0.borrow_mut().push(tool.clone());
            match tool {
                Tool::Host(Computer::Screenshot) => Ok(Carried::Png(b"\x89PNG".to_vec())),
                Tool::Host(Computer::PointerMove(Point { x: 1280.., .. })) => {
                    Err("(1280, 0) is outside the 1280 by 800 screen".to_owned())
                }
                // Text that starts a spinner.
                Tool::Host(Computer::Type(text)) if text == "spin" => Ok(Carried::Unsettled),
                Tool::Host(_) => Ok(Carried::Settled),
                Tool::Compositor(ToCompositor::Windows) => Ok(Carried::Windows(windows())),
                Tool::Compositor(ToCompositor::Capture(1 | 2)) => {
                    Ok(Carried::Png(b"\x89PNG window".to_vec()))
                }
                Tool::Compositor(
                    ToCompositor::Focus(1 | 2)
                    | ToCompositor::Close(1 | 2)
                    | ToCompositor::Move { window: 1 | 2, .. },
                ) => Ok(Carried::Settled),
                Tool::Compositor(
                    ToCompositor::Capture(id)
                    | ToCompositor::Focus(id)
                    | ToCompositor::Close(id)
                    | ToCompositor::Move { window: id, .. },
                ) => Err(format!("no window has the ID {id}")),
                Tool::Compositor(ToCompositor::UiTree(1)) => Ok(Carried::Tree(TREE.to_owned())),
                Tool::Compositor(ToCompositor::UiAct {
                    window: 1, action, ..
                }) if action == "press" => Ok(Carried::Settled),
                Tool::Compositor(ToCompositor::UiAct {
                    window: 1, action, ..
                }) => Err(format!("the element takes no action `{action}`")),
                Tool::Compositor(
                    ToCompositor::UiTree(id) | ToCompositor::UiAct { window: id, .. },
                ) => Err(format!("no window has the ID {id}")),
                Tool::Compositor(ToCompositor::Launched(group)) => panic!("{group}"),
                Tool::Compositor(request @ (ToCompositor::Keymap | ToCompositor::Type(_))) => {
                    panic!("no tool is {request:?}")
                }
                Tool::Launch(command) => match command[0].as_str() {
                    "/opens" | "/spins" => Ok(Carried::Opened {
                        window: 3,
                        settled: command[0] == "/opens",
                    }),
                    _ => Err("no window opened within 10 seconds".to_owned()),
                },
                Tool::Call(Call::List) => Ok(Carried::Agents(vec![
                    "tester".to_owned(),
                    "reviewer".to_owned(),
                ])),
                Tool::Call(Call::Stop { .. }) => Ok(Carried::Stopped),
                Tool::Call(_) => Ok(Carried::Turn {
                    run: "ab12cd34".to_owned(),
                    stop: Some("end_turn".to_owned()),
                    text: "Done.".to_owned(),
                }),
            }
        }
    }

    /// The tools of a boot with a desktop, whose agent may call no agent.
    const DESKTOP: Offered = COMPUTER;
    /// The tools of a boot with no desktop, whose agent may call an agent.
    const CALLING: Offered = Offered {
        computer: false,
        agents: true,
    };

    /// Two windows, the second with a title that JSON escapes.
    fn windows() -> Vec<Window> {
        let first = Window {
            id: 1,
            title: String::new(),
            app_id: String::new(),
            x: 0,
            y: 0,
            width: 640,
            height: 200,
            focused: false,
        };
        let second = Window {
            id: 2,
            title: "a \"b\"\n".to_owned(),
            app_id: "org.example".to_owned(),
            x: -5,
            y: 10,
            width: 1280,
            height: 800,
            focused: true,
        };
        vec![first, second]
    }

    fn post(body: &str) -> String {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:999\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn call(id: u32, tool: &str, arguments: &str) -> String {
        post(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
        ))
    }

    /// Serves what a client sends, `step` bytes a read, with a desktop's
    /// tools, and returns each answer's status and body.
    fn exchange_in_steps(sent: &str, step: usize, host: &FakeHost) -> Vec<(u16, String)> {
        exchange_offering(sent, step, DESKTOP, &|request| host.carry_out(request))
    }

    /// Serves what a client sends, `step` bytes a read, with the tools
    /// `offered`, and returns each answer's status and body.
    fn exchange_offering(
        sent: &str,
        step: usize,
        offered: Offered,
        host: Host,
    ) -> Vec<(u16, String)> {
        let mut connection = Connection {
            sent: io::Cursor::new(sent.as_bytes().to_vec()),
            step,
            answered: Vec::new(),
        };
        serve(&mut connection, offered, host);
        let mut answered = &connection.answered[..];
        let mut answers = Vec::new();
        while !answered.is_empty() {
            let mut fields = [httparse::EMPTY_HEADER; 8];
            let mut response = httparse::Response::new(&mut fields);
            let httparse::Status::Complete(taken) = response.parse(answered).unwrap() else {
                panic!("a partial answer: {answered:?}");
            };
            let length: usize = (response.headers.iter())
                .find(|field| field.name.eq_ignore_ascii_case("content-length"))
                .map(|field| std::str::from_utf8(field.value).unwrap().parse().unwrap())
                .unwrap();
            let body = &answered[taken..taken + length];
            answers.push((
                response.code.unwrap(),
                String::from_utf8(body.to_vec()).unwrap(),
            ));
            answered = &answered[taken + length..];
        }
        answers
    }

    fn exchange(sent: &str, host: &FakeHost) -> Vec<(u16, String)> {
        exchange_in_steps(sent, usize::MAX, host)
    }

    fn answer_to(sent: &str) -> (u16, Value) {
        let answers = exchange(sent, &FakeHost::default());
        assert_eq!(answers.len(), 1, "{answers:?}");
        let (status, body) = &answers[0];
        (*status, json::parse(body).unwrap())
    }

    fn result(sent: &str) -> Value {
        let (status, answer) = answer_to(sent);
        assert_eq!(status, 200, "{answer:?}");
        answer
            .get("result")
            .unwrap_or_else(|| panic!("{answer:?}"))
            .clone()
    }

    fn text(value: &Value, path: &[&str]) -> String {
        let mut value = value;
        for name in path {
            value = match name.parse::<usize>() {
                Ok(index) => &value.as_array().unwrap()[index],
                Err(_) => value
                    .get(name)
                    .unwrap_or_else(|| panic!("{name} in {value:?}")),
            };
        }
        match value {
            Value::String(text) | Value::Number(text) => text.clone(),
            Value::Bool(true) => "true".to_owned(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn initialize_names_the_server_and_the_version_the_client_asked_for() {
        let asked = |version: &str| {
            result(&post(&format!(
                r#"{{"jsonrpc":"2.0","id":"a","method":"initialize","params":{{"protocolVersion":"{version}","capabilities":{{}},"clientInfo":{{"name":"c","version":"1"}}}}}}"#
            )))
        };
        let answer = asked("2025-06-18");
        assert_eq!(text(&answer, &["protocolVersion"]), "2025-06-18");
        assert_eq!(text(&answer, &["serverInfo", "name"]), "ap");
        assert!(answer.get("capabilities").unwrap().get("tools").is_some());
        assert_eq!(
            text(&asked("1999-01-01"), &["protocolVersion"]),
            VERSIONS[0]
        );
    }

    /// The tool names in each of the tool tables under SPEC.md's `OS`, in
    /// order: the pixel-level tools first, then the compositor's. It reads
    /// SPEC.md when it runs, because the journey counts each `include_str!`
    /// in a crate it builds as an input of its binaries.
    fn os_tables() -> Vec<Vec<String>> {
        let spec =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../SPEC.md")).unwrap();
        let os = spec.split("\n### OS\n").nth(1).unwrap();
        let os = os.split("\n### ").next().unwrap();
        let tables = os.split("| Tool | Arguments | What it does |\n").skip(1);
        let names = |table: &str| -> Vec<String> {
            (table.lines())
                .skip(1)
                .take_while(|row| row.starts_with('|'))
                .map(|row| row.split('`').nth(1).unwrap().to_owned())
                .collect()
        };
        tables.map(names).collect()
    }

    /// What `tools/list` answers with the tools `offered`: each tool's
    /// name, the arguments it takes, and the ones it needs.
    fn listed(offered: Offered) -> Vec<(String, Vec<String>, Vec<String>)> {
        let sent = post(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        let answers = exchange_offering(&sent, usize::MAX, offered, &|tool| panic!("{tool:?}"));
        assert_eq!(answers.len(), 1, "{answers:?}");
        let (status, body) = &answers[0];
        assert_eq!(*status, 200, "{body}");
        let answer = json::parse(body).unwrap();
        let tools = answer.get("result").and_then(|result| result.get("tools"));
        (tools.unwrap().as_array().unwrap().iter())
            .map(|tool| {
                let schema = tool.get("inputSchema").unwrap();
                let names = |value: Option<&Value>| -> Vec<String> {
                    match value {
                        Some(Value::Object(members)) => {
                            members.iter().map(|(name, _)| name.clone()).collect()
                        }
                        Some(Value::Array(values)) => (values.iter())
                            .map(|value| value.as_str().unwrap().to_owned())
                            .collect(),
                        _ => Vec::new(),
                    }
                };
                (
                    text(tool, &["name"]),
                    names(schema.get("properties")),
                    names(schema.get("required")),
                )
            })
            .collect()
    }

    // spec(Agents calling agents): In the `desktop` tier, the same server provides the computer-use tools (see [OS](#os)).
    // spec(OS): The compositor knows more than pixels, so it adds tools that replace the usual loop of screenshot, guess, click, and sleep.
    #[test]
    fn tools_list_names_each_computer_use_tool_and_its_arguments() {
        let tools = listed(DESKTOP);
        let owned = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        let tool = |name: &str, all: &[&str], required: &[&str]| {
            (name.to_owned(), owned(all), owned(required))
        };
        assert_eq!(
            tools,
            [
                tool("screenshot", &[], &[]),
                tool("pointer_move", &["x", "y"], &["x", "y"]),
                tool("click", &["x", "y", "button", "count"], &["x", "y"]),
                tool(
                    "drag",
                    &["x", "y", "to_x", "to_y"],
                    &["x", "y", "to_x", "to_y"]
                ),
                tool("scroll", &["x", "y", "dx", "dy"], &["x", "y", "dx", "dy"]),
                tool("key", &["keys"], &["keys"]),
                tool("type", &["text"], &["text"]),
                tool("windows", &[], &[]),
                tool("launch", &["command"], &["command"]),
                tool("focus", &["window"], &["window"]),
                tool(
                    "move",
                    &["window", "x", "y", "width", "height"],
                    &["window", "x", "y"]
                ),
                tool("close", &["window"], &["window"]),
                tool("capture", &["window"], &["window"]),
                tool("ui_tree", &["window"], &["window"]),
                tool(
                    "ui_act",
                    &["window", "element", "action"],
                    &["window", "element", "action"]
                ),
                tool("batch", &["steps"], &["steps"]),
            ]
        );

        // They are every tool in SPEC.md's two tables, and the compositor's
        // table adds its nine beside the pixel-level ones.
        let tables = os_tables();
        let listed: Vec<&String> = tools.iter().map(|(name, ..)| name).collect();
        assert_eq!(listed, tables.iter().flatten().collect::<Vec<_>>());
        assert_eq!(tables.len(), 2);
        assert_eq!(
            tables[1],
            [
                "windows", "launch", "focus", "move", "close", "capture", "ui_tree", "ui_act",
                "batch"
            ]
        );
    }

    /// Each row of the tool table under SPEC.md's `Agents calling agents`:
    /// the tool's name, and the arguments that its second column names.
    fn calling_table() -> Vec<(String, Vec<String>)> {
        let spec =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../SPEC.md")).unwrap();
        let section = spec.split("\n### Agents calling agents\n").nth(1).unwrap();
        let section = section.split("\n## ").next().unwrap();
        let table = section
            .split("| Tool | Arguments | What it does |\n")
            .nth(1)
            .unwrap();
        (table.lines())
            .skip(1)
            .take_while(|row| row.starts_with('|'))
            .map(|row| {
                let cells: Vec<&str> = row.split('|').collect();
                let name = cells[1].split('`').nth(1).unwrap().to_owned();
                let quoted = cells[2].split('`').skip(1).step_by(2);
                (name, quoted.map(str::to_owned).collect())
            })
            .collect()
    }

    // spec(Agents calling agents): Inside every guest, a built-in MCP server lets the agent list, start, and message the agents that [`POLICY`](#policy) allows.
    // spec(Agents calling agents): | `list_agents` | none | Returns the names of the agents it may call, as a JSON array, sorted |
    // spec(Agents calling agents): | `start_agent` | `agent` and `prompt` | Starts a run of the agent, with the prompt as its first turn, and returns when that turn ends |
    // spec(Agents calling agents): | `message_agent` | `run` and `prompt` | Sends the prompt to a run that this agent started, and returns when that turn ends |
    // spec(Agents calling agents): | `wait_agent` | `run` | Returns when the turn of a run that this agent started ends |
    // spec(Agents calling agents): | `stop_agent` | `run` | Stops a run that this agent started, as `ap stop` does |
    #[test]
    fn tools_list_names_each_tool_that_calls_an_agent_and_its_arguments() {
        let table = calling_table();
        let names: Vec<&str> = table.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "list_agents",
                "start_agent",
                "message_agent",
                "wait_agent",
                "stop_agent"
            ]
        );
        // Each takes the arguments its row names, and needs each of them.
        let expected: Vec<(String, Vec<String>, Vec<String>)> = (table.into_iter())
            .map(|(name, arguments)| (name, arguments.clone(), arguments))
            .collect();
        assert_eq!(listed(CALLING), expected);
        // With a desktop, they come before the computer-use tools.
        let both = listed(Offered {
            computer: true,
            agents: true,
        });
        assert_eq!(both[..expected.len()], expected[..]);
        assert_eq!(both[expected.len()..], listed(DESKTOP)[..]);
    }

    /// The results of the calls in `sent`, with the tools `offered`, which
    /// `host` carries out, each with its ID in order from 1.
    fn results_offering(sent: &str, offered: Offered, host: Host) -> Vec<Value> {
        let answers = exchange_offering(sent, usize::MAX, offered, host);
        (answers.iter().zip(1..))
            .map(|((status, body), id)| {
                assert_eq!(*status, 200, "{body}");
                let answer = json::parse(body).unwrap();
                assert_eq!(text(&answer, &["id"]), id.to_string(), "{body}");
                answer
                    .get("result")
                    .unwrap_or_else(|| panic!("{body}"))
                    .clone()
            })
            .collect()
    }

    // spec(Agents calling agents): | `list_agents` | none | Returns the names of the agents it may call, as a JSON array, sorted |
    #[test]
    fn each_tool_that_calls_an_agent_asks_the_host_for_its_call() {
        let host = FakeHost::default();
        let calls = [
            call(1, "list_agents", "{}"),
            call(
                2,
                "start_agent",
                r#"{"agent":"reviewer","prompt":"Review \"it\".\n"}"#,
            ),
            call(3, "message_agent", r#"{"run":"ab12cd34","prompt":""}"#),
            call(4, "wait_agent", r#"{"run":"ab12cd34"}"#),
            call(5, "stop_agent", r#"{"run":"ab12cd34"}"#),
            post(
                r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"list_agents"}}"#,
            ),
        ];
        let results = results_offering(&calls.concat(), CALLING, &|tool| host.carry_out(tool));
        let run = || "ab12cd34".to_owned();
        assert_eq!(
            *host.0.borrow(),
            [
                Tool::Call(Call::List),
                Tool::Call(Call::Start {
                    agent: "reviewer".to_owned(),
                    prompt: "Review \"it\".\n".to_owned(),
                }),
                Tool::Call(Call::Message {
                    run: run(),
                    prompt: String::new(),
                }),
                Tool::Call(Call::Wait { run: run() }),
                Tool::Call(Call::Stop { run: run() }),
                Tool::Call(Call::List),
            ]
        );
        let turn = r#"{"run":"ab12cd34","stop":"end_turn","text":"Done."}"#;
        let said = [
            r#"["reviewer","tester"]"#,
            turn,
            turn,
            turn,
            "The run stopped.",
            r#"["reviewer","tester"]"#,
        ];
        assert_eq!(results.len(), said.len());
        for (result, said) in results.iter().zip(said) {
            assert_eq!(text(result, &["content", "0", "text"]), said);
            assert_eq!(result.get("isError"), None);
        }
    }

    /// The result of calling `tool` with `arguments`, as a model whose agent
    /// may call an agent does, when the host answers with `answer` on the
    /// call's connection, and the call that the server asked the host for
    /// there.
    fn called_through_the_host(tool: &str, arguments: &str, answer: &[ToGuest]) -> (Value, ToHost) {
        let mut sent = Vec::new();
        for message in answer {
            message.write(&mut sent).unwrap();
        }
        let channel = RefCell::new(Connection {
            sent: io::Cursor::new(sent),
            step: 3,
            answered: Vec::new(),
        });
        let host = |tool: &Tool| match tool {
            Tool::Call(call) => call_host(&mut *channel.borrow_mut(), call),
            other => panic!("{other:?}"),
        };
        let results = results_offering(&call(1, tool, arguments), CALLING, &host);
        let asked = channel.into_inner().answered;
        let asked = ToHost::read(&mut &asked[..]).unwrap().unwrap();
        (results[0].clone(), asked)
    }

    // spec(Agents calling agents): `start_agent`, `message_agent`, and `wait_agent` return a JSON object whose fields are `run`, the called run's name, `stop`, ACP's stop reason for the turn, or `null` while the turn goes on, and `text`, what the agent wrote in the turn so far.
    #[test]
    fn a_turn_is_a_json_object_of_its_run_its_stop_reason_and_its_text() {
        let run = || "ab12cd34".to_owned();
        let tools = [
            (
                "start_agent",
                r#"{"agent":"reviewer","prompt":"Review it."}"#,
                Call::Start {
                    agent: "reviewer".to_owned(),
                    prompt: "Review it.".to_owned(),
                },
            ),
            (
                "message_agent",
                r#"{"run":"ab12cd34","prompt":"And this?"}"#,
                Call::Message {
                    run: run(),
                    prompt: "And this?".to_owned(),
                },
            ),
            (
                "wait_agent",
                r#"{"run":"ab12cd34"}"#,
                Call::Wait { run: run() },
            ),
        ];
        // The text comes in parts, which may split a character.
        let e = "é".as_bytes();
        let parts = [&b"Caf"[..], &e[..1], &e[1..], b" \"ok\"\n"];
        for (tool, arguments, expected) in tools {
            for (stop, shown) in [
                (Some("end_turn"), Value::String("end_turn".to_owned())),
                (None, Value::Null),
            ] {
                let answer: Vec<ToGuest> = (parts.iter())
                    .map(|part| ToGuest::Text(part.to_vec()))
                    .chain([ToGuest::Turn {
                        run: run(),
                        stop: stop.map(str::to_owned),
                    }])
                    .collect();
                let (result, asked) = called_through_the_host(tool, arguments, &answer);
                assert_eq!(asked, ToHost::Call(expected.clone()));
                assert_eq!(result.get("isError"), None, "{result:?}");
                let turn = json::parse(&text(&result, &["content", "0", "text"])).unwrap();
                assert_eq!(
                    turn,
                    Value::Object(vec![
                        ("run".to_owned(), Value::String(run())),
                        ("stop".to_owned(), shown),
                        ("text".to_owned(), Value::String("Café \"ok\"\n".to_owned())),
                    ]),
                    "{tool}"
                );
            }
        }
        // A turn with no text says so.
        let (result, _) = called_through_the_host(
            "wait_agent",
            r#"{"run":"ab12cd34"}"#,
            &[ToGuest::Turn {
                run: run(),
                stop: None,
            }],
        );
        assert_eq!(
            text(&result, &["content", "0", "text"]),
            r#"{"run":"ab12cd34","stop":null,"text":""}"#
        );
    }

    #[test]
    fn list_agents_and_stop_agent_take_the_host_s_answer_from_the_call_s_connection() {
        let agents = [
            ToGuest::Agent("tester".to_owned()),
            ToGuest::Agent("a-reviewer".to_owned()),
            ToGuest::Agent("reviewer".to_owned()),
            ToGuest::Done,
        ];
        let (result, asked) = called_through_the_host("list_agents", "{}", &agents);
        assert_eq!(asked, ToHost::Call(Call::List));
        assert_eq!(
            text(&result, &["content", "0", "text"]),
            r#"["a-reviewer","reviewer","tester"]"#
        );
        let (result, _) = called_through_the_host("list_agents", "{}", &[ToGuest::Done]);
        assert_eq!(text(&result, &["content", "0", "text"]), "[]");
        let (result, asked) =
            called_through_the_host("stop_agent", r#"{"run":"ab12cd34"}"#, &[ToGuest::Done]);
        assert_eq!(
            asked,
            ToHost::Call(Call::Stop {
                run: "ab12cd34".to_owned()
            })
        );
        assert_eq!(text(&result, &["content", "0", "text"]), "The run stopped.");
        assert_eq!(result.get("isError"), None);
    }

    #[test]
    fn the_host_s_refusal_of_a_call_or_an_answer_it_doesn_t_take_is_a_tool_error() {
        let refused = || ToGuest::Refused(b"ap can't call an agent yet".to_vec());
        let turn = || ToGuest::Turn {
            run: "r".to_owned(),
            stop: None,
        };
        let cases: [(&str, &str, Vec<ToGuest>, &str); 8] = [
            (
                "list_agents",
                "{}",
                vec![refused()],
                "ap can't call an agent yet",
            ),
            (
                "start_agent",
                r#"{"agent":"a","prompt":"p"}"#,
                vec![ToGuest::Text(b"so far".to_vec()), refused()],
                "ap can't call an agent yet",
            ),
            (
                "stop_agent",
                r#"{"run":"r"}"#,
                vec![refused()],
                "ap can't call an agent yet",
            ),
            (
                "list_agents",
                "{}",
                vec![ToGuest::Agent("a".to_owned())],
                "the host ended the request with no answer",
            ),
            ("list_agents", "{}", vec![turn()], MALFORMED_ANSWER),
            (
                "stop_agent",
                r#"{"run":"r"}"#,
                vec![turn()],
                MALFORMED_ANSWER,
            ),
            (
                "wait_agent",
                r#"{"run":"r"}"#,
                vec![ToGuest::Done],
                MALFORMED_ANSWER,
            ),
            (
                "wait_agent",
                r#"{"run":"r"}"#,
                vec![ToGuest::Text(vec![0xff]), turn()],
                MALFORMED_ANSWER,
            ),
        ];
        for (tool, arguments, answer, said) in cases {
            let (result, _) = called_through_the_host(tool, arguments, &answer);
            assert_eq!(text(&result, &["content", "0", "text"]), said, "{tool}");
            assert_eq!(text(&result, &["isError"]), "true", "{tool}");
        }
    }

    // spec(Agents calling agents): A `prompt` longer than 32 KiB is an error, and starts or messages nothing.
    #[test]
    fn a_bad_argument_to_a_tool_that_calls_an_agent_is_a_tool_error_and_asks_the_host_nothing() {
        let host = FakeHost::default();
        let long = "x".repeat(MAX_TEXT + 1);
        let prompt = "x".repeat(MAX_PROMPT + 1);
        let calls = [
            (
                call(1, "list_agents", r#"{"agent":"a"}"#),
                "list_agents takes no argument named \"agent\"",
            ),
            (
                call(2, "start_agent", r#"{"prompt":"p"}"#),
                "start_agent needs agent",
            ),
            (
                call(3, "start_agent", r#"{"agent":"a"}"#),
                "start_agent needs prompt",
            ),
            (
                call(4, "start_agent", r#"{"agent":"","prompt":"p"}"#),
                "agent is from 1 to 4096 bytes, with no NUL",
            ),
            (
                call(5, "start_agent", r#"{"agent":"a\u0000b","prompt":"p"}"#),
                "agent is from 1 to 4096 bytes, with no NUL",
            ),
            (
                call(
                    6,
                    "start_agent",
                    &format!(r#"{{"agent":"{long}","prompt":"p"}}"#),
                ),
                "agent is from 1 to 4096 bytes, with no NUL",
            ),
            (
                call(7, "start_agent", r#"{"agent":1,"prompt":"p"}"#),
                "agent is text",
            ),
            (
                call(
                    8,
                    "message_agent",
                    &format!(r#"{{"run":"r","prompt":"{prompt}"}}"#),
                ),
                "prompt is at most 32768 bytes",
            ),
            (
                call(9, "message_agent", r#"{"run":"r","prompt":["p"]}"#),
                "prompt is text",
            ),
            (call(10, "wait_agent", "{}"), "wait_agent needs run"),
            (
                call(11, "stop_agent", r#"{"run":""}"#),
                "run is from 1 to 4096 bytes, with no NUL",
            ),
            (
                call(
                    12,
                    "start_agent",
                    &format!(r#"{{"agent":"a","prompt":"{prompt}"}}"#),
                ),
                "prompt is at most 32768 bytes",
            ),
        ];
        let sent: String = calls.iter().map(|(sent, _)| sent.as_str()).collect();
        let results = results_offering(&sent, CALLING, &|tool| host.carry_out(tool));
        assert_eq!(results.len(), calls.len());
        for (result, (_, said)) in results.iter().zip(calls) {
            assert_eq!(text(result, &["content", "0", "text"]), said);
            assert_eq!(text(result, &["isError"]), "true");
        }
        assert!(host.0.borrow().is_empty());
        // The longest prompt reaches the host.
        let prompt = &prompt[1..];
        assert_eq!(prompt.len(), 32 * 1024);
        let sent = call(
            1,
            "start_agent",
            &format!(r#"{{"agent":"a","prompt":"{prompt}"}}"#),
        );
        let results = results_offering(&sent, CALLING, &|tool| host.carry_out(tool));
        assert_eq!(results[0].get("isError"), None, "{:?}", results[0]);
        let started = Tool::Call(Call::Start {
            agent: "a".to_owned(),
            prompt: prompt.to_owned(),
        });
        assert_eq!(*host.0.borrow(), [started]);
    }

    // spec(Agents calling agents): The caller can send prompts and read results, but this server gives it no way to change the called agent's configuration.
    #[test]
    fn no_tool_that_calls_an_agent_takes_an_argument_that_configures_it() {
        // Each tool takes names and a prompt, and nothing else.
        for (tool, arguments, _) in listed(CALLING) {
            let others: Vec<&String> = (arguments.iter())
                .filter(|argument| !["agent", "run", "prompt"].contains(&argument.as_str()))
                .collect();
            assert!(others.is_empty(), "{tool} takes {others:?}");
        }
        // An argument that would configure the called agent, as a run's
        // options or an Agentfile's lines do, is a tool error, and asks the
        // host nothing.
        let host = FakeHost::default();
        let configures = ["share", "network", "cwd", "env", "model", "mode", "policy"];
        let tools = [
            ("start_agent", r#""agent":"a","prompt":"p""#),
            ("message_agent", r#""run":"r","prompt":"p""#),
        ];
        let mut sent = String::new();
        let mut said = Vec::new();
        for (id, (setting, (tool, arguments))) in (1..).zip(
            configures
                .iter()
                .flat_map(|setting| tools.map(|tool| (setting, tool))),
        ) {
            sent.push_str(&call(
                id,
                tool,
                &format!(r#"{{{arguments},"{setting}":"+"}}"#),
            ));
            said.push(format!("{tool} takes no argument named {setting:?}"));
        }
        let results = results_offering(&sent, CALLING, &|tool| host.carry_out(tool));
        assert_eq!(results.len(), said.len());
        for (result, said) in results.iter().zip(said) {
            assert_eq!(text(result, &["content", "0", "text"]), said);
            assert_eq!(text(result, &["isError"]), "true");
        }
        assert!(host.0.borrow().is_empty());
    }

    // spec(Agents calling agents): When `POLICY` allows no agent, as with no `POLICY` line or `POLICY -`, the server offers none of these tools, so a model's context holds no tool that can only fail.
    #[test]
    fn when_the_agent_may_call_no_agent_the_server_offers_none_of_the_tools_that_call_one() {
        let calling: Vec<String> = (calling_table().into_iter())
            .map(|(name, _)| name)
            .collect();
        let desktop = listed(DESKTOP);
        for name in &calling {
            assert!(
                !desktop.iter().any(|(tool, ..)| tool == name),
                "{name}: {desktop:?}"
            );
        }
        // Calling one is calling a tool the server doesn't have, and asks
        // the host nothing, in a batch too.
        let host = FakeHost::default();
        for name in &calling {
            let answers = exchange(&call(1, name, r#"{"run":"r"}"#), &host);
            let answer = json::parse(&answers[0].1).unwrap();
            assert_eq!(text(&answer, &["error", "code"]), "-32602", "{name}");
            assert_eq!(
                text(&answer, &["error", "message"]),
                format!("no tool is named {name:?}")
            );
            let steps = [step(name, r#"{"run":"r"}"#)];
            let ran = results(&batch(2, &steps), &host);
            assert_eq!(
                text(&ran[0], &["content", "1", "text"]),
                format!("no tool is named {name:?}")
            );
        }
        assert!(host.0.borrow().is_empty());
        // And a boot with no desktop offers no computer-use tool beside
        // them.
        let only: Vec<String> = (listed(CALLING).into_iter())
            .map(|(name, ..)| name)
            .collect();
        assert_eq!(only, calling);
        let answers =
            exchange_offering(&call(1, "screenshot", "{}"), usize::MAX, CALLING, &|tool| {
                host.carry_out(tool)
            });
        let answer = json::parse(&answers[0].1).unwrap();
        assert_eq!(text(&answer, &["error", "code"]), "-32602");
        let answers = exchange_offering(
            &batch(2, &[step("screenshot", "{}")]),
            usize::MAX,
            CALLING,
            &|tool| host.carry_out(tool),
        );
        let answer = json::parse(&answers[0].1).unwrap();
        assert_eq!(
            text(&answer, &["error", "message"]),
            "no tool is named \"batch\""
        );
        assert!(host.0.borrow().is_empty());
    }

    // spec(OS): A step that calls an agent fails the same way, so a batch never waits on another agent's turn.
    #[test]
    fn a_step_of_a_batch_can_t_call_an_agent() {
        let both = Offered {
            computer: true,
            agents: true,
        };
        let host = FakeHost::default();
        for (name, arguments) in calling_table() {
            let arguments: Vec<String> = (arguments.iter())
                .map(|argument| format!(r#""{argument}":"a""#))
                .collect();
            let steps = [step(&name, &format!("{{{}}}", arguments.join(",")))];
            let ran = results_offering(&batch(1, &steps), both, &|tool| host.carry_out(tool));
            assert_eq!(
                text(&ran[0], &["content", "1", "text"]),
                "a step can't call an agent"
            );
            assert_eq!(text(&ran[0], &["isError"]), "true");
        }
        assert!(host.0.borrow().is_empty());
    }

    /// A step of a batch that calls `tool` with `arguments`.
    fn step(tool: &str, arguments: &str) -> String {
        format!(r#"{{"name":"{tool}","arguments":{arguments}}}"#)
    }

    /// A call of `batch` with `steps`.
    fn batch(id: u32, steps: &[String]) -> String {
        call(
            id,
            "batch",
            &format!(r#"{{"steps":[{}]}}"#, steps.join(",")),
        )
    }

    /// The result of each call in `sent`, which `host` carries out.
    fn results(sent: &str, host: &FakeHost) -> Vec<Value> {
        (exchange(sent, host).iter())
            .map(|(status, body)| {
                assert_eq!(*status, 200, "{body}");
                let answer = json::parse(body).unwrap();
                answer
                    .get("result")
                    .unwrap_or_else(|| panic!("{body}"))
                    .clone()
            })
            .collect()
    }

    /// The items of a result's content.
    fn content(result: &Value) -> &[Value] {
        result.get("content").unwrap().as_array().unwrap()
    }

    // spec(OS): | `batch` | `steps`, each a tool's name and its arguments | Runs the steps in order as one call, stops at the first that fails, and returns how many ran and the last one's result |
    // spec(OS): **Batched actions.** A sequence of clicks and keys runs in one call with one result, instead of a model round trip for each step.
    // spec(OS): `batch` takes from 1 to 32 steps, each an object with a tool's `name`, and its `arguments` if it has any.
    // spec(OS): The result of a batch that ran starts with a text that says how many steps ran, the one that failed included, and how many were given.
    // spec(OS): The last step's result follows, as that tool's own call returns it, and the batch fails when that step fails.
    #[test]
    fn a_batch_runs_its_steps_in_order_and_returns_the_count_and_the_last_step_s_result() {
        let host = FakeHost::default();
        let steps = [
            step("pointer_move", r#"{"x":100,"y":200}"#),
            step("click", r#"{"x":1,"y":2}"#),
            step("type", r#"{"text":"Hi"}"#),
            step("key", r#"{"keys":"Return"}"#),
            r#"{"name":"screenshot"}"#.to_owned(),
        ];
        let answered = results(&batch(1, &steps), &host);
        let at = |x, y| Point { x, y };
        assert_eq!(
            *host.0.borrow(),
            [
                Tool::Host(Computer::PointerMove(at(100, 200))),
                Tool::Host(Computer::Click {
                    at: at(1, 2),
                    button: Button::Left,
                    count: 1
                }),
                Tool::Host(Computer::Type("Hi".to_owned())),
                Tool::Host(Computer::Key("Return".to_owned())),
                Tool::Host(Computer::Screenshot),
            ]
        );
        let result = &answered[0];
        assert_eq!(result.get("isError"), None, "{result:?}");
        assert_eq!(text(result, &["content", "0", "type"]), "text");
        assert_eq!(text(result, &["content", "0", "text"]), "Ran 5 of 5 steps.");
        assert_eq!(text(result, &["content", "1", "type"]), "image");
        assert_eq!(text(result, &["content", "1", "mimeType"]), "image/png");
        assert_eq!(
            text(result, &["content", "1", "data"]),
            STANDARD.encode(b"\x89PNG")
        );
        assert_eq!(content(result).len(), 2, "{result:?}");

        // After the count, the last step's result is what that tool's own
        // call returns, whichever tool it is, and only one step says so.
        let lasts = [
            ("screenshot", "{}"),
            ("capture", r#"{"window":2}"#),
            ("windows", "{}"),
            ("launch", r#"{"command":["/spins"]}"#),
            ("type", r#"{"text":"spin"}"#),
            ("move", r#"{"window":1,"x":0,"y":0}"#),
        ];
        for (tool, arguments) in lasts {
            let alone = &results(&call(1, tool, arguments), &FakeHost::default())[0];
            let sent = batch(
                2,
                &[step("click", r#"{"x":1,"y":2}"#), step(tool, arguments)],
            );
            let batched = &results(&sent, &FakeHost::default())[0];
            assert_eq!(
                text(batched, &["content", "0", "text"]),
                "Ran 2 of 2 steps.",
                "{tool}"
            );
            assert_eq!(&content(batched)[1..], content(alone), "{tool}");
            assert_eq!(batched.get("isError"), None, "{tool}");
        }
        let one = &results(&batch(3, &[step("windows", "{}")]), &FakeHost::default())[0];
        assert_eq!(text(one, &["content", "0", "text"]), "Ran 1 of 1 step.");

        // The most steps a batch takes all run.
        let host = FakeHost::default();
        let most = &results(&batch(4, &vec![step("windows", "{}"); MAX_STEPS]), &host)[0];
        assert_eq!(host.0.borrow().len(), MAX_STEPS);
        assert_eq!(text(most, &["content", "0", "text"]), "Ran 32 of 32 steps.");
    }

    // spec(OS): | `batch` | `steps`, each a tool's name and its arguments | Runs the steps in order as one call, stops at the first that fails, and returns how many ran and the last one's result |
    // spec(OS): A step that names no tool, names `batch`, or has a bad argument, fails like a step that the host refuses.
    // spec(OS): The result of a batch that ran starts with a text that says how many steps ran, the one that failed included, and how many were given.
    // spec(OS): The last step's result follows, as that tool's own call returns it, and the batch fails when that step fails.
    #[test]
    fn a_batch_stops_at_the_first_step_that_fails() {
        let click = || step("click", r#"{"x":1,"y":2}"#);
        let clicked = Tool::Host(Computer::Click {
            at: Point { x: 1, y: 2 },
            button: Button::Left,
            count: 1,
        });
        let typing = step("type", r#"{"text":"never"}"#);
        let inner = format!(r#"{{"steps":[{}]}}"#, click());
        let failing = [
            (
                r#"{"name":"undo"}"#.to_owned(),
                "no tool is named \"undo\"",
                1,
            ),
            (
                step("pointer_move", r#"{"x":1}"#),
                "pointer_move needs y",
                1,
            ),
            (step("click", "[1]"), "click's arguments are an object", 1),
            (step("batch", &inner), "a step can't be batch", 1),
            (
                step("pointer_move", r#"{"x":1280,"y":0}"#),
                "(1280, 0) is outside the 1280 by 800 screen",
                2,
            ),
            (
                step("focus", r#"{"window":99}"#),
                "no window has the ID 99",
                2,
            ),
        ];
        for (failing, reason, asked) in failing {
            let host = FakeHost::default();
            let sent = batch(1, &[click(), failing.clone(), typing.clone()]);
            let result = &results(&sent, &host)[0];
            // The host was asked for the click, and for the failing step if
            // the host refused it, and never for what came after.
            let seen = host.0.borrow();
            assert_eq!(seen.len(), asked, "{failing}: {seen:?}");
            assert_eq!(seen[0], clicked, "{failing}");
            assert_eq!(text(result, &["isError"]), "true", "{failing}");
            assert_eq!(content(result).len(), 2, "{failing}: {result:?}");
            assert_eq!(text(result, &["content", "0", "text"]), "Ran 2 of 3 steps.");
            assert_eq!(text(result, &["content", "1", "text"]), reason, "{failing}");
        }

        // A first step that fails runs nothing after it.
        let host = FakeHost::default();
        let sent = batch(1, &[step("focus", r#"{"window":99}"#), typing]);
        let result = &results(&sent, &host)[0];
        assert_eq!(host.0.borrow().len(), 1);
        assert_eq!(text(result, &["content", "0", "text"]), "Ran 1 of 2 steps.");
        assert_eq!(text(result, &["isError"]), "true");

        // A step whose screen is still changing hasn't failed.
        let host = FakeHost::default();
        let sent = batch(1, &[step("type", r#"{"text":"spin"}"#), click()]);
        let result = &results(&sent, &host)[0];
        assert_eq!(host.0.borrow().len(), 2);
        assert_eq!(text(result, &["content", "0", "text"]), "Ran 2 of 2 steps.");
        assert_eq!(result.get("isError"), None);
    }

    #[test]
    fn each_tool_asks_the_host_for_its_request() {
        let host = FakeHost::default();
        let calls = [
            call(1, "screenshot", "{}"),
            call(2, "pointer_move", r#"{"x":100,"y":200}"#),
            call(3, "click", r#"{"x":1,"y":2}"#),
            call(4, "click", r#"{"x":3,"y":4,"button":"right","count":2}"#),
            call(5, "drag", r#"{"x":10,"y":20,"to_x":1279,"to_y":799}"#),
            call(6, "scroll", r#"{"x":0,"y":0,"dx":-2,"dy":3}"#),
            call(7, "key", r#"{"keys":"ctrl+l"}"#),
            call(8, "type", r#"{"text":"Hi \"you\"\n"}"#),
            call(9, "type", r#"{"text":"spin"}"#),
            post(
                r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"screenshot"}}"#,
            ),
        ];
        let answers = exchange(&calls.concat(), &host);
        let at = |x, y| Point { x, y };
        let asked: Vec<Computer> = (host.0.borrow().iter())
            .map(|tool| match tool {
                Tool::Host(request) => request.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            asked,
            [
                Computer::Screenshot,
                Computer::PointerMove(at(100, 200)),
                Computer::Click {
                    at: at(1, 2),
                    button: Button::Left,
                    count: 1
                },
                Computer::Click {
                    at: at(3, 4),
                    button: Button::Right,
                    count: 2
                },
                Computer::Drag {
                    from: at(10, 20),
                    to: at(1279, 799)
                },
                Computer::Scroll {
                    at: at(0, 0),
                    dx: -2,
                    dy: 3
                },
                Computer::Key("ctrl+l".to_owned()),
                Computer::Type("Hi \"you\"\n".to_owned()),
                Computer::Type("spin".to_owned()),
                Computer::Screenshot,
            ]
        );
        let answers: Vec<Value> = (answers.iter())
            .map(|(status, body)| {
                assert_eq!(*status, 200, "{body}");
                json::parse(body).unwrap()
            })
            .collect();
        for (answer, id) in answers.iter().zip(1..) {
            assert_eq!(text(answer, &["id"]), id.to_string());
        }
        let screenshot = answers[0].get("result").unwrap();
        assert_eq!(text(screenshot, &["content", "0", "type"]), "image");
        assert_eq!(text(screenshot, &["content", "0", "mimeType"]), "image/png");
        assert_eq!(text(screenshot, &["content", "0", "data"]), "iVBORw==");
        let unsettled = "Done. The screen was still changing when the time limit passed.";
        for (answer, said) in answers[1..9].iter().zip(
            ["Done. The screen settled."; 7]
                .into_iter()
                .chain([unsettled]),
        ) {
            let result = answer.get("result").unwrap();
            assert_eq!(text(result, &["content", "0", "text"]), said);
            assert_eq!(result.get("isError"), None);
        }
    }

    // spec(OS): `type` types a line feed, a carriage return, and the two together as one newline each, and refuses a text with any other control character but a tab.
    #[test]
    fn type_types_each_line_s_end_as_one_newline_and_refuses_other_control_characters() {
        let host = FakeHost::default();
        let calls = [
            call(1, "type", r#"{"text":"ü\r\n\ra\n\r\n\tb"}"#),
            call(2, "type", r#"{"text":"a\u001bb"}"#),
            call(3, "type", r#"{"text":"\u0000"}"#),
            call(4, "type", r#"{"text":"\u0085"}"#),
        ];
        let answers = exchange(&calls.concat(), &host);
        let typed = Computer::Type("ü\n\na\n\n\tb".to_owned());
        assert_eq!(*host.0.borrow(), [Tool::Host(typed)]);
        let refused: Vec<(String, String)> = (answers[1..].iter())
            .map(|(_, body)| {
                let result = json::parse(body).unwrap().get("result").unwrap().clone();
                let reason = text(&result, &["content", "0", "text"]);
                (text(&result, &["isError"]), reason)
            })
            .collect();
        let reasons = [r"'\u{1b}'", r"'\0'", r"'\u{85}'"].map(|control| {
            let reason = format!("text has the control character {control}, which no key types");
            ("true".to_owned(), reason)
        });
        assert_eq!(refused, reasons);
    }

    // spec(OS): `windows` returns a JSON array, with an object for each window, whose fields are `id`, `title`, `app_id`, `x`, `y`, `width`, `height`, and `focused`.
    #[test]
    fn windows_lists_each_window_as_json_and_capture_returns_one_as_a_png() {
        let host = FakeHost::default();
        let calls = [
            call(1, "windows", "{}"),
            call(2, "capture", r#"{"window":2}"#),
            call(3, "capture", r#"{"window":4294967295}"#),
        ];
        let answers = exchange(&calls.concat(), &host);
        assert_eq!(
            *host.0.borrow(),
            [
                Tool::Compositor(ToCompositor::Windows),
                Tool::Compositor(ToCompositor::Capture(2)),
                Tool::Compositor(ToCompositor::Capture(u32::MAX)),
            ]
        );
        let results: Vec<Value> = (answers.iter())
            .map(|(status, body)| {
                assert_eq!(*status, 200, "{body}");
                json::parse(body).unwrap().get("result").unwrap().clone()
            })
            .collect();
        let listed = json::parse(&text(&results[0], &["content", "0", "text"])).unwrap();
        let fields = ["id", "title", "app_id", "x", "y", "width", "height"];
        let each: Vec<Vec<String>> = (listed.as_array().unwrap().iter())
            .map(|window| {
                let mut values: Vec<String> = fields.map(|name| text(window, &[name])).to_vec();
                values.push(format!("{:?}", window.get("focused").unwrap()));
                assert_eq!(window.as_object().unwrap().len(), 8, "{window:?}");
                values
            })
            .collect();
        let owned = |values: &[&str]| -> Vec<String> {
            values.iter().map(|value| value.to_string()).collect()
        };
        assert_eq!(
            each,
            [
                owned(&["1", "", "", "0", "0", "640", "200", "Bool(false)"]),
                owned(&[
                    "2",
                    "a \"b\"\n",
                    "org.example",
                    "-5",
                    "10",
                    "1280",
                    "800",
                    "Bool(true)"
                ]),
            ]
        );
        assert_eq!(results[0].get("isError"), None);
        assert_eq!(text(&results[1], &["content", "0", "type"]), "image");
        assert_eq!(
            text(&results[1], &["content", "0", "mimeType"]),
            "image/png"
        );
        assert_eq!(
            text(&results[1], &["content", "0", "data"]),
            STANDARD.encode(b"\x89PNG window")
        );
        assert_eq!(text(&results[2], &["isError"]), "true");
        assert_eq!(
            text(&results[2], &["content", "0", "text"]),
            "no window has the ID 4294967295"
        );
    }

    /// The compositor's answer to `request`, from `answers` as it sends them.
    fn from_compositor(
        request: &ToCompositor,
        answers: &[FromCompositor],
    ) -> Result<Carried, String> {
        let mut wire = Vec::new();
        for answer in answers {
            answer.write(&mut wire).unwrap();
        }
        compositor_answer(&mut wire.as_slice(), request)
    }

    #[test]
    fn the_server_takes_only_an_answer_to_what_it_asked_the_compositor() {
        let window = || FromCompositor::Window(windows().remove(0));
        let png = |part: &[u8]| FromCompositor::Png(part.to_vec());
        let capture = ToCompositor::Capture(1);
        assert_eq!(
            from_compositor(
                &ToCompositor::Windows,
                &[window(), window(), FromCompositor::Done]
            ),
            Ok(Carried::Windows(vec![windows().remove(0); 2]))
        );
        assert_eq!(
            from_compositor(&ToCompositor::Windows, &[FromCompositor::Done]),
            Ok(Carried::Windows(Vec::new()))
        );
        assert_eq!(
            from_compositor(&capture, &[png(b"ab"), png(b"c"), FromCompositor::Done]),
            Ok(Carried::Png(b"abc".to_vec()))
        );
        let refused = FromCompositor::Refused(b"no window has the ID 1".to_vec());
        assert_eq!(
            from_compositor(&capture, &[refused]),
            Err("no window has the ID 1".to_owned())
        );
        let typing = ToCompositor::Type("ü".to_owned());
        assert_eq!(
            from_compositor(&typing, &[FromCompositor::Done]),
            Ok(Carried::Settled)
        );
        assert_eq!(
            from_compositor(&typing, &[FromCompositor::Unsettled]),
            Ok(Carried::Unsettled)
        );
        let malformed = Err("the compositor's answer is malformed".to_owned());
        assert_eq!(from_compositor(&typing, &[window()]), malformed);
        let ended = Err("the compositor ended with no answer".to_owned());
        assert_eq!(
            from_compositor(&ToCompositor::Windows, &[png(b"a")]),
            malformed
        );
        assert_eq!(from_compositor(&capture, &[window()]), malformed);
        assert_eq!(
            from_compositor(&capture, &[FromCompositor::Done]),
            malformed
        );
        assert_eq!(from_compositor(&ToCompositor::Windows, &[window()]), ended);
        assert_eq!(from_compositor(&capture, &[]), ended);
        let many = vec![window(); MAX_WINDOWS];
        let listed = from_compositor(
            &ToCompositor::Windows,
            &[&many[..], &[FromCompositor::Done]].concat(),
        );
        assert!(matches!(listed, Ok(Carried::Windows(listed)) if listed.len() == MAX_WINDOWS));
        let too_many = [&many[..], &[window(), FromCompositor::Done]].concat();
        assert_eq!(
            from_compositor(&ToCompositor::Windows, &too_many),
            malformed
        );
        let part = vec![0; crate::protocol::MAX_OUTPUT];
        let parts = MAX_PNG / part.len();
        let largest = [vec![png(&part); parts], vec![FromCompositor::Done]].concat();
        assert!(
            matches!(from_compositor(&capture, &largest), Ok(Carried::Png(png)) if png.len() == MAX_PNG)
        );
        let too_large = [
            vec![png(&part); parts],
            vec![png(b"a"), FromCompositor::Done],
        ]
        .concat();
        assert_eq!(from_compositor(&capture, &too_large), malformed);

        // A change is done once the screen settles, or at the limit, and a
        // launch says which window opened first.
        let launched = ToCompositor::Launched(7);
        let opened = |window| FromCompositor::Opened(window);
        for change in [
            ToCompositor::Focus(1),
            ToCompositor::Close(1),
            ToCompositor::Move {
                window: 1,
                to: Point { x: 0, y: 0 },
                size: None,
            },
        ] {
            assert_eq!(
                from_compositor(&change, &[FromCompositor::Done]),
                Ok(Carried::Settled)
            );
            assert_eq!(
                from_compositor(&change, &[FromCompositor::Unsettled]),
                Ok(Carried::Unsettled)
            );
            for wrong in [opened(1), FromCompositor::Png(b"a".to_vec()), window()] {
                assert_eq!(from_compositor(&change, &[wrong]), malformed);
            }
        }
        assert_eq!(
            from_compositor(&launched, &[opened(3), FromCompositor::Done]),
            Ok(Carried::Opened {
                window: 3,
                settled: true
            })
        );
        assert_eq!(
            from_compositor(&launched, &[opened(3), FromCompositor::Unsettled]),
            Ok(Carried::Opened {
                window: 3,
                settled: false
            })
        );
        let none = FromCompositor::Refused(b"no window opened within 10 seconds".to_vec());
        assert_eq!(
            from_compositor(&launched, std::slice::from_ref(&none)),
            Err("no window opened within 10 seconds".to_owned())
        );
        for wrong in [
            &[FromCompositor::Done][..],
            &[opened(3), opened(4), FromCompositor::Done],
            &[opened(3), none],
        ] {
            assert_eq!(from_compositor(&launched, wrong), malformed, "{wrong:?}");
        }
        assert_eq!(from_compositor(&launched, &[opened(3)]), ended);

        // A tree is UTF-8, in parts, and an act is done as a change is.
        let tree = ToCompositor::UiTree(1);
        let part = |bytes: &[u8]| FromCompositor::Tree(bytes.to_vec());
        assert_eq!(
            from_compositor(
                &tree,
                &[part(b"{\"a"), part(b"\":1}"), FromCompositor::Done]
            ),
            Ok(Carried::Tree(r#"{"a":1}"#.to_owned()))
        );
        let parts = MAX_TREE / crate::protocol::MAX_OUTPUT;
        let largest = vec![part(&vec![b'a'; crate::protocol::MAX_OUTPUT]); parts];
        assert!(
            matches!(from_compositor(&tree, &[&largest[..], &[FromCompositor::Done]].concat()), Ok(Carried::Tree(tree)) if tree.len() == MAX_TREE)
        );
        for wrong in [
            &[FromCompositor::Done][..],
            &[part(b"\xc3"), FromCompositor::Done],
            &[png(b"a"), FromCompositor::Done],
            &[part(b"a"), FromCompositor::Unsettled],
            &[&largest[..], &[part(b"a"), FromCompositor::Done]].concat(),
        ] {
            assert_eq!(from_compositor(&tree, wrong), malformed);
        }
        assert_eq!(from_compositor(&capture, &[part(b"a")]), malformed);
        let act = ToCompositor::UiAct {
            window: 1,
            element: "/a".to_owned(),
            action: "press".to_owned(),
        };
        assert_eq!(
            from_compositor(&act, &[FromCompositor::Done]),
            Ok(Carried::Settled)
        );
        assert_eq!(
            from_compositor(&act, &[FromCompositor::Unsettled]),
            Ok(Carried::Unsettled)
        );
        assert_eq!(from_compositor(&act, &[part(b"a")]), malformed);
        assert_eq!(
            from_compositor(&ToCompositor::Windows, &[FromCompositor::Unsettled]),
            malformed
        );
    }

    // spec(OS): `click` takes a `count` of 1, 2, or 3, where 3 is a triple click, and refuses any other count.
    #[test]
    fn click_takes_a_count_of_1_2_or_3_and_refuses_any_other() {
        let host = FakeHost::default();
        let click = |count: i64| call(1, "click", &format!(r#"{{"x":1,"y":2,"count":{count}}}"#));
        results(&[1, 2, 3].map(click).concat(), &host);
        let asked = [1, 2, 3].map(|count| {
            Tool::Host(Computer::Click {
                at: Point { x: 1, y: 2 },
                button: Button::Left,
                count,
            })
        });
        assert_eq!(*host.0.borrow(), asked);

        // 257 is 1 in the byte that the host is asked with.
        let host = FakeHost::default();
        let refused: Vec<(String, String)> = (results(&[-1, 0, 4, 257].map(click).concat(), &host)
            .iter())
        .map(|result| {
            let reason = text(result, &["content", "0", "text"]);
            (text(result, &["isError"]), reason)
        })
        .collect();
        let refusal = ("true".into(), "count is a whole number from 1 to 3".into());
        assert_eq!(refused, vec![refusal; 4]);
        assert_eq!(*host.0.borrow(), []);

        // The tool's schema tells the agent the same.
        let tools = json::parse(&format!("[{COMPUTER_TOOLS}]")).unwrap();
        let click = (tools.as_array().unwrap().iter())
            .find(|tool| text(tool, &["name"]) == "click")
            .unwrap();
        let said = |field| text(click, &["inputSchema", "properties", "count", field]);
        assert_eq!((said("minimum"), said("maximum")), ("1".into(), "3".into()));
        assert_eq!(
            said("description"),
            "2 for a double click, 3 for a triple click"
        );
    }

    // spec(OS): `move` takes `width` and `height` together, or neither.
    // spec(OS): `batch` takes from 1 to 32 steps, each an object with a tool's `name`, and its `arguments` if it has any.
    // spec(OS): Steps that don't fit this are a bad argument, and none of them runs.
    #[test]
    fn a_bad_argument_is_a_tool_error_and_asks_the_host_nothing() {
        let host = FakeHost::default();
        let calls = [
            ("pointer_move", r#"{"x":1}"#, "pointer_move needs y"),
            (
                "pointer_move",
                r#"{"x":"1","y":1}"#,
                "x is a whole number from 0 to 65535",
            ),
            (
                "pointer_move",
                r#"{"x":-1,"y":1}"#,
                "x is a whole number from 0 to 65535",
            ),
            (
                "pointer_move",
                r#"{"x":65536,"y":1}"#,
                "x is a whole number from 0 to 65535",
            ),
            (
                "pointer_move",
                r#"{"x":1.5,"y":1}"#,
                "x is a whole number from 0 to 65535",
            ),
            (
                "pointer_move",
                r#"{"x":1,"y":1,"z":1}"#,
                "pointer_move takes no argument named \"z\"",
            ),
            (
                "pointer_move",
                r#"{"x":1,"y":1,"x":2}"#,
                "pointer_move was given x twice",
            ),
            (
                "pointer_move",
                "[1,1]",
                "pointer_move's arguments are an object",
            ),
            (
                "click",
                r#"{"x":1,"y":1,"button":"fourth"}"#,
                "button is left, middle, or right",
            ),
            (
                "scroll",
                r#"{"x":1,"y":1,"dx":0,"dy":32768}"#,
                "dy is a whole number from -32768 to 32767",
            ),
            ("key", r#"{"keys":["ctrl","l"]}"#, "keys is text"),
            (
                "screenshot",
                r#"{"all":true}"#,
                "screenshot takes no argument named \"all\"",
            ),
            ("capture", "{}", "capture needs window"),
            (
                "capture",
                r#"{"window":0}"#,
                "window is a whole number from 1 to 4294967295",
            ),
            (
                "capture",
                r#"{"window":4294967296}"#,
                "window is a whole number from 1 to 4294967295",
            ),
            (
                "windows",
                r#"{"window":1}"#,
                "windows takes no argument named \"window\"",
            ),
            ("focus", "{}", "focus needs window"),
            (
                "close",
                r#"{"window":-1}"#,
                "window is a whole number from 1 to 4294967295",
            ),
            ("move", r#"{"window":1,"x":0}"#, "move needs y"),
            (
                "move",
                r#"{"window":1,"x":0,"y":65536}"#,
                "y is a whole number from 0 to 65535",
            ),
            (
                "move",
                r#"{"window":1,"x":0,"y":0,"width":10}"#,
                "move takes width and height together",
            ),
            (
                "move",
                r#"{"window":1,"x":0,"y":0,"width":0,"height":10}"#,
                "width is a whole number from 1 to 65535",
            ),
            (
                "move",
                r#"{"window":1,"x":0,"y":0,"width":10,"height":65536}"#,
                "height is a whole number from 1 to 65535",
            ),
            ("launch", "{}", "launch needs command"),
            ("launch", r#"{"command":[]}"#, COMMAND),
            ("launch", r#"{"command":"ls -l"}"#, COMMAND),
            ("launch", r#"{"command":["ls",1]}"#, COMMAND),
            ("launch", r#"{"command":["a\u0000b"]}"#, COMMAND),
            ("ui_tree", "{}", "ui_tree needs window"),
            (
                "ui_act",
                r#"{"window":1,"element":"/a"}"#,
                "ui_act needs action",
            ),
            (
                "ui_act",
                r#"{"window":1,"element":1,"action":"press"}"#,
                "element is text",
            ),
            ("batch", "{}", "batch needs steps"),
            (
                "batch",
                r#"{"steps":[],"all":1}"#,
                "batch takes no argument named \"all\"",
            ),
            ("batch", r#"{"steps":[]}"#, STEPS),
            ("batch", r#"{"steps":{"name":"windows"}}"#, STEPS),
            ("batch", r#"{"steps":["windows"]}"#, STEPS),
            ("batch", r#"{"steps":[{"arguments":{}}]}"#, STEPS),
            ("batch", r#"{"steps":[{"name":1}]}"#, STEPS),
            (
                "batch",
                r#"{"steps":[{"name":"windows","after":1}]}"#,
                STEPS,
            ),
            (
                "batch",
                r#"{"steps":[{"name":"windows","name":"windows"}]}"#,
                STEPS,
            ),
            // A bad step after a good one: the steps are read before any
            // runs.
            ("batch", r#"{"steps":[{"name":"windows"},2]}"#, STEPS),
        ];
        let mut sent: String = (calls.iter().zip(1..))
            .map(|((tool, arguments, _), id)| call(id, tool, arguments))
            .collect();
        sent += &call(
            99,
            "type",
            &format!(r#"{{"text":"{}"}}"#, "a".repeat(MAX_TEXT + 1)),
        );
        sent += &call(
            100,
            "launch",
            &format!(r#"{{"command":["{}"]}}"#, "a".repeat(MAX_TEXT + 1)),
        );
        sent += &call(
            102,
            "ui_act",
            &format!(
                r#"{{"window":1,"element":"{}","action":"press"}}"#,
                "a".repeat(MAX_TEXT + 1)
            ),
        );
        let windows = vec![r#"{"name":"windows"}"#; MAX_STEPS + 1].join(",");
        sent += &call(101, "batch", &format!(r#"{{"steps":[{windows}]}}"#));
        let answers = exchange(&sent, &host);
        assert_eq!(*host.0.borrow(), []);
        let mut reasons = calls.map(|(_, _, reason)| reason.to_owned()).to_vec();
        reasons.push(format!("text is at most {MAX_TEXT} bytes"));
        reasons.push(COMMAND.to_owned());
        reasons.push(format!("element is at most {MAX_TEXT} bytes"));
        reasons.push(STEPS.to_owned());
        let seen: Vec<String> = (answers.iter())
            .map(|(status, body)| {
                assert_eq!(*status, 200, "{body}");
                let result = json::parse(body).unwrap().get("result").unwrap().clone();
                assert_eq!(text(&result, &["isError"]), "true", "{body}");
                text(&result, &["content", "0", "text"])
            })
            .collect();
        assert_eq!(seen, reasons);
    }

    /// Why `launch` refuses a command that isn't a program and its
    /// arguments.
    const COMMAND: &str =
        "command is a list of one or more texts, each of at most 4096 bytes with no NUL";

    /// Why `batch` refuses steps that aren't a list of steps.
    const STEPS: &str = "steps is a list of 1 to 32 steps, each an object with a tool's name, \
         and its arguments if it has any";

    // spec(OS): | `launch` | `command`, a program and its arguments | Starts the program as `agent`, with no shell, and returns the ID of the first window it opens, or says that none opened within the time limit |
    // spec(OS): | `focus` | `window` | Raises the window and gives it the keyboard |
    // spec(OS): | `move` | `window`, `x`, and `y`, and optionally `width` and `height` | Moves the window, and resizes it when given a size |
    // spec(OS): | `close` | `window` | Asks the window to close, as its own close button would |
    #[test]
    fn the_window_tools_ask_the_compositor_and_say_what_the_screen_did() {
        let host = FakeHost::default();
        let calls = [
            call(1, "launch", r#"{"command":["/opens","a b; c",""]}"#),
            call(2, "launch", r#"{"command":["/spins"]}"#),
            call(3, "launch", r#"{"command":["/none"]}"#),
            call(4, "focus", r#"{"window":1}"#),
            call(5, "move", r#"{"window":2,"x":65535,"y":0}"#),
            call(
                6,
                "move",
                r#"{"window":2,"x":5,"y":6,"width":65535,"height":1}"#,
            ),
            call(7, "close", r#"{"window":1}"#),
            call(8, "focus", r#"{"window":4294967295}"#),
        ];
        let answers = exchange(&calls.concat(), &host);
        let launched =
            |command: &[&str]| Tool::Launch(command.iter().map(|arg| arg.to_string()).collect());
        let moved = |x, y, size| {
            Tool::Compositor(ToCompositor::Move {
                window: 2,
                to: Point { x, y },
                size,
            })
        };
        assert_eq!(
            *host.0.borrow(),
            [
                launched(&["/opens", "a b; c", ""]),
                launched(&["/spins"]),
                launched(&["/none"]),
                Tool::Compositor(ToCompositor::Focus(1)),
                moved(u16::MAX, 0, None),
                moved(5, 6, Some((u16::MAX, 1))),
                Tool::Compositor(ToCompositor::Close(1)),
                Tool::Compositor(ToCompositor::Focus(u32::MAX)),
            ]
        );
        let said: Vec<(String, bool)> = (answers.iter())
            .map(|(status, body)| {
                assert_eq!(*status, 200, "{body}");
                let result = json::parse(body).unwrap().get("result").unwrap().clone();
                let failed = result.get("isError").is_some();
                (text(&result, &["content", "0", "text"]), failed)
            })
            .collect();
        let settled = "Done. The screen settled.".to_owned();
        assert_eq!(
            said,
            [
                ("Opened window 3. The screen settled.".to_owned(), false),
                (
                    "Opened window 3. The screen was still changing when the time limit passed."
                        .to_owned(),
                    false
                ),
                ("no window opened within 10 seconds".to_owned(), true),
                (settled.clone(), false),
                (settled.clone(), false),
                (settled.clone(), false),
                (settled, false),
                ("no window has the ID 4294967295".to_owned(), true),
            ]
        );
    }

    #[test]
    fn the_ui_tools_ask_the_compositor_and_ui_act_says_what_the_screen_did() {
        let host = FakeHost::default();
        let calls = [
            call(1, "ui_tree", r#"{"window":1}"#),
            call(2, "ui_tree", r#"{"window":2}"#),
            call(
                3,
                "ui_act",
                r#"{"window":1,"element":"/a","action":"press"}"#,
            ),
            call(
                4,
                "ui_act",
                r#"{"window":1,"element":"/a","action":"toss"}"#,
            ),
        ];
        let answers = exchange(&calls.concat(), &host);
        let act = |action: &str| {
            Tool::Compositor(ToCompositor::UiAct {
                window: 1,
                element: "/a".to_owned(),
                action: action.to_owned(),
            })
        };
        assert_eq!(
            *host.0.borrow(),
            [
                Tool::Compositor(ToCompositor::UiTree(1)),
                Tool::Compositor(ToCompositor::UiTree(2)),
                act("press"),
                act("toss"),
            ]
        );
        let said: Vec<(String, bool)> = (answers.iter())
            .map(|(status, body)| {
                assert_eq!(*status, 200, "{body}");
                let result = json::parse(body).unwrap().get("result").unwrap().clone();
                let failed = result.get("isError").is_some();
                (text(&result, &["content", "0", "text"]), failed)
            })
            .collect();
        assert_eq!(
            said,
            [
                (TREE.to_owned(), false),
                ("no window has the ID 2".to_owned(), true),
                ("Done. The screen settled.".to_owned(), false),
                ("the element takes no action `toss`".to_owned(), true),
            ]
        );
    }

    #[test]
    fn the_host_s_refusal_is_a_tool_error() {
        let host = FakeHost::default();
        let answers = exchange(&call(1, "pointer_move", r#"{"x":1280,"y":0}"#), &host);
        let result = json::parse(&answers[0].1)
            .unwrap()
            .get("result")
            .unwrap()
            .clone();
        assert_eq!(text(&result, &["isError"]), "true");
        assert_eq!(
            text(&result, &["content", "0", "text"]),
            "(1280, 0) is outside the 1280 by 800 screen"
        );
    }

    #[test]
    fn an_unknown_tool_or_method_and_bad_params_are_json_rpc_errors() {
        let error = |sent: &str| {
            let (status, answer) = answer_to(sent);
            assert_eq!(status, 200, "{answer:?}");
            (text(&answer, &["id"]), text(&answer, &["error", "code"]))
        };
        assert_eq!(
            error(&call(1, "undo", "{}")),
            ("1".to_owned(), "-32602".to_owned())
        );
        let sent = post(r#"{"jsonrpc":"2.0","id":"x","method":"resources/list"}"#);
        assert_eq!(error(&sent), ("x".to_owned(), "-32601".to_owned()));
        let sent = post(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":[1]}"#);
        assert_eq!(error(&sent), ("2".to_owned(), "-32602".to_owned()));
        let sent = post(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{}}"#);
        assert_eq!(error(&sent), ("3".to_owned(), "-32602".to_owned()));
        let sent = post(r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#);
        assert_eq!(result(&sent), Value::Object(Vec::new()));
        let sent = post(r#"{"jsonrpc":"2.0","id":5,"method":"ping","params":null}"#);
        assert_eq!(result(&sent), Value::Object(Vec::new()));
    }

    #[test]
    fn a_notification_and_a_client_s_answer_take_no_answer() {
        let sent = [
            post(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            post(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#),
            post(r#"{"jsonrpc":"2.0","id":2,"error":{"code":1,"message":"no"}}"#),
        ];
        let answers = exchange(&sent.concat(), &FakeHost::default());
        assert_eq!(answers, vec![(202, String::new()); 3]);
    }

    /// JSON-RPC 2.0 answers a message that isn't a request with a `null`
    /// ID, even one whose ID it read. A client's answer with both a result
    /// and an error, or an error that isn't one, isn't a message, and MCP's
    /// IDs are never null.
    #[test]
    fn a_refused_message_is_answered_with_a_null_id() {
        for sent in [
            r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":"a"}"#,
            r#"{"jsonrpc":"2.0","id":2,"result":{},"error":{"code":1,"message":"no"}}"#,
            r#"{"jsonrpc":"2.0","id":3,"error":{"code":1.5,"message":"no"}}"#,
            r#"{"jsonrpc":"2.0","id":null,"result":{}}"#,
        ] {
            let (status, answer) = answer_to(&post(sent));
            assert_eq!(status, 400, "{sent}");
            assert_eq!(answer.get("id"), Some(&Value::Null), "{sent}");
        }
    }

    #[test]
    fn a_message_that_is_not_a_request_gets_400_and_the_connection_goes_on() {
        let refused = [
            ("{", Error::PARSE),
            ("\u{ff}", Error::PARSE),
            ("[]", Error::INVALID_REQUEST),
            (
                r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
                Error::INVALID_REQUEST,
            ),
            (r#"{"id":1,"method":"ping"}"#, Error::INVALID_REQUEST),
            (
                r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
                Error::INVALID_REQUEST,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
                Error::INVALID_REQUEST,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":7}"#,
                Error::INVALID_REQUEST,
            ),
            (r#"{"jsonrpc":"2.0","id":1}"#, Error::INVALID_REQUEST),
            (
                r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#,
                Error::INVALID_REQUEST,
            ),
        ];
        let mut sent: String = refused.iter().map(|(body, _)| post(body)).collect();
        sent += &post(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
        let answers = exchange(&sent, &FakeHost::default());
        assert_eq!(answers.len(), refused.len() + 1, "{answers:?}");
        for ((status, body), (sent, code)) in answers.iter().zip(&refused) {
            assert_eq!(*status, 400, "{sent}: {body}");
            let answer = json::parse(body).unwrap();
            assert_eq!(
                text(&answer, &["error", "code"]),
                code.to_string(),
                "{sent}"
            );
        }
        assert_eq!(answers.last().unwrap().0, 200);
    }

    #[test]
    fn a_request_split_across_reads_is_read_whole() {
        let sent = [
            post(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#),
            post(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#),
        ];
        let answers = exchange_in_steps(&sent.concat(), 1, &FakeHost::default());
        let ids: Vec<String> = (answers.iter())
            .map(|(_, body)| text(&json::parse(body).unwrap(), &["id"]))
            .collect();
        assert_eq!(ids, ["1", "2"]);
    }

    #[test]
    fn a_request_that_asks_to_close_is_the_connection_s_last() {
        let ping = post(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
        let closing = ping.replacen("Host:", "Connection: keep-alive, close\r\nHost:", 1);
        let answers = exchange(&(closing + &ping), &FakeHost::default());
        assert_eq!(answers.len(), 1, "{answers:?}");
    }

    #[test]
    fn a_connection_that_ends_inside_a_request_gets_no_answer() {
        let ping = post(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
        for end in [10, ping.len() - 1] {
            assert_eq!(exchange(&ping[..end], &FakeHost::default()), []);
        }
    }

    /// Each refused request, then a ping, which goes unanswered because the
    /// refusal closed the connection.
    fn refused(request: &str) -> u16 {
        let ping = post(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
        let answers = exchange(&format!("{request}{ping}"), &FakeHost::default());
        assert_eq!(answers.len(), 1, "{request:?}: {answers:?}");
        answers[0].0
    }

    #[test]
    fn a_request_the_reader_refuses_gets_its_status_and_closes_the_connection() {
        let ping = post(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
        let length = &ping[ping.find("Content-Length").unwrap()..];
        let length = &length[..length.find('\r').unwrap()];
        let with = |from: &str, to: &str| {
            assert!(ping.contains(from), "{from}");
            ping.replacen(from, to, 1)
        };
        let long_head = with("Host:", &format!("X: {}\r\nHost:", "a".repeat(MAX_HEAD)));
        let many_fields = with("Host:", &("X: 1\r\n".repeat(HEADERS) + "Host:"));
        let cases = [
            ("garbage\r\n\r\n".to_owned(), 400),
            (with(length, &format!("{length}, {}", &length[16..])), 400),
            (
                with(length, &format!("Content-Length: +{}", &length[16..])),
                400,
            ),
            (with(length, &format!("{length}\r\nContent-Length: 1")), 400),
            (with("POST /mcp", "POST /"), 404),
            (with("POST /mcp", "POST /mcp?a=1"), 404),
            (with("POST", "GET"), 405),
            (with("POST", "DELETE"), 405),
            (with(&format!("{length}\r\n"), ""), 411),
            (
                with(length, &format!("Content-Length: {}", MAX_BODY + 1)),
                413,
            ),
            (with(length, "Content-Length: 99999999999999999999999"), 400),
            (with("application/json", "text/plain"), 415),
            (with("Content-Type: application/json\r\n", ""), 415),
            (long_head, 431),
            (many_fields, 431),
            (with(length, "Transfer-Encoding: chunked"), 501),
            (with("HTTP/1.1", "HTTP/1.0"), 505),
        ];
        for (request, status) in cases {
            assert_eq!(refused(&request), status, "{request:?}");
        }
        assert_eq!(
            exchange(
                &with("application/json", "Application/JSON; charset=utf-8"),
                &FakeHost::default()
            )[0]
            .0,
            200
        );
    }

    // spec(Agents calling agents): It refuses a request that carries an `Origin` header, as a web page's request does, so a page in the guest's browser can't use it.
    #[test]
    fn a_request_from_a_web_page_is_refused() {
        let ping = post(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
        for origin in ["http://127.0.0.1:999", "null", "https://example.com"] {
            let request = ping.replacen("Host:", &format!("Origin: {origin}\r\nHost:"), 1);
            assert_eq!(refused(&request), 403, "{origin}");
        }
    }
}
