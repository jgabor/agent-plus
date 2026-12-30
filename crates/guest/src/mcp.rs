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
//! program, and every process in its group, has ended. JSON-RPC message
//! handling, protocol version negotiation, tool lists, argument validation,
//! and `batch` live in [`mcp`].
//!
//! `ap mcp` serves the desktop's tools to an app on the host, with the same
//! [`mcp`], and asks the init for each one, which [`answer_app`] carries out
//! as it does the agent's own.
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
//! and offers no stream of its own, so a `GET` is refused. A bad argument,
//! and a refusal from the host, are tool errors, which the model sees.
//!
//! A call stops once its client gives up on it, as [`Client`] says. A client
//! of MCP's `2026-07-28` hangs up. One of an older version sends
//! `notifications/cancelled` on another connection, with the session ID that
//! the server gave it in its answer to `initialize`, because two clients can
//! use one request ID. The server keeps nothing of a session but its calls
//! under way, in [`Calls`].

use crate::agent::{self, DISPLAY, RUNTIME_DIRECTORY};
use crate::linux;
use crate::protocol::{
    Button, CALL_PORT, COMPUTER_PORT, Call, Computer, FromCompositor, LAUNCH_WAIT, MAX_OUTPUT,
    MAX_PROMPT, MAX_TEXT, Point, ProtocolError, ToCompositor, ToGuest, ToHost, Window,
};
use std::ffi::c_int;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

pub use crate::protocol::Tool;
pub use mcp::{NAME, Offered};

const _: () = assert!(mcp::MAX_TEXT == MAX_TEXT);
const _: () = assert!(mcp::MAX_PROMPT == MAX_PROMPT);

/// The port of the guest's loopback that the server listens on. It is below
/// 1024, so only root can bind it, and no program of the agent's can take
/// it, or serve something else in its place.
pub const PORT: u16 = 999;
/// The one path the server answers on.
pub const PATH: &str = "/mcp";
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

/// Whoever waits for a call's answer: a socket whose other end hangs up once
/// they give up on the call, or `None` if they can't.
#[derive(Debug, Clone, Copy)]
pub struct Client<'a>(pub Option<BorrowedFd<'a>>);

impl Client<'_> {
    /// Fails once the client has given up on the call.
    fn still_waits(self) -> Result<(), String> {
        match self.0 {
            Some(socket) if linux::hung_up(socket).unwrap_or(false) => Err(GAVE_UP.to_owned()),
            _ => Ok(()),
        }
    }
}

/// Why a call that its client gave up on isn't carried out.
const GAVE_UP: &str = "the client gave up on the call";

/// Carries out a tool for a client, or says why it wasn't.
pub type Host<'a> = &'a dyn Fn(&Tool, Client) -> Result<Carried, String>;

/// Starts a program, from its name and its arguments, in a process group of
/// its own, and returns that group's ID, and where the program's status
/// arrives once it ends.
pub type Launch<'a> = &'a dyn Fn(&[String]) -> io::Result<(u32, Receiver<io::Result<ExitStatus>>)>;

/// What carries out each tool for every connection.
type Shared = Arc<dyn Fn(&Tool, Client) -> Result<Carried, String> + Send + Sync>;

/// The calls under way of the older versions' clients: each one's session,
/// its request's ID, and the socket that hangs up its [`Client`] when it is
/// shut down.
#[derive(Default)]
pub struct Calls(Mutex<Vec<(String, mcp::Id, UnixStream)>>);

impl Calls {
    /// Adds the call `id` of `session`, until what this returns drops.
    fn begin<'a>(&'a self, session: &'a str, id: &'a mcp::Id) -> io::Result<UnderWay<'a>> {
        let (ours, socket) = UnixStream::pair()?;
        self.lock().push((session.to_owned(), id.clone(), ours));
        Ok(UnderWay {
            calls: self,
            session,
            id,
            socket,
        })
    }

    /// Ends the call `id` of `session`, if it is under way, because it was
    /// answered, or because its client gave up on it. MCP lets a session use
    /// an ID once. A process that the guest starts holds a copy of the call's
    /// socket until its `exec`, so to drop the socket wouldn't hang up at once.
    fn end(&self, session: &str, id: &mcp::Id) {
        self.lock().retain(|(of, call, socket)| {
            let ends = (of.as_str(), call) == (session, id);
            if ends {
                let _ = socket.shutdown(Shutdown::Both);
            }
            !ends
        });
    }

    fn lock(&self) -> MutexGuard<'_, Vec<(String, mcp::Id, UnixStream)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A call in [`Calls`], until it drops, with its [`Client`]'s socket.
struct UnderWay<'a> {
    calls: &'a Calls,
    session: &'a str,
    id: &'a mcp::Id,
    socket: UnixStream,
}

impl Drop for UnderWay<'_> {
    fn drop(&mut self) {
        self.calls.end(self.session, self.id);
    }
}

/// Listens on [`PORT`] of the guest's loopback, and serves each connection
/// from a thread of its own, as the module says, with the tools `offered`,
/// and `host` carrying out each one.
pub fn start(
    offered: Offered,
    host: impl Fn(&Tool, Client) -> Result<Carried, String> + Send + Sync + 'static,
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
    let calls = Arc::new(Calls::default());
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
        let (host, calls) = (Arc::clone(host), Arc::clone(&calls));
        // A thread that can't start drops `held` with its closure.
        let _ = thread::Builder::new().spawn(move || {
            let _held = held;
            let timed = (stream.set_read_timeout(Some(IDLE)))
                .and_then(|()| stream.set_write_timeout(Some(IDLE)));
            if timed.is_ok() {
                serve(&mut &stream, Some(stream.as_fd()), &calls, offered, &*host);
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
/// the server refuses. `socket` is the stream's, if it has one, and `calls`
/// is what every connection shares.
pub fn serve(
    stream: &mut (impl Read + Write),
    socket: Option<BorrowedFd>,
    calls: &Calls,
    offered: Offered,
    host: Host,
) {
    let mut held = Vec::new();
    loop {
        let (answer, close) = match read_request(stream, &mut held) {
            Ok(Some(request)) => (
                respond(&request, socket, calls, offered, host),
                request.close,
            ),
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
    /// The MCP HTTP headers carried by this request.
    headers: OwnedHeaders,
}

#[derive(Default)]
enum OwnedHeader {
    #[default]
    Missing,
    Present(String),
    Malformed,
}

impl OwnedHeader {
    fn record(&mut self, raw: &[u8]) {
        let trimmed = trim_ows(raw);
        let Ok(value) = std::str::from_utf8(trimmed) else {
            *self = OwnedHeader::Malformed;
            return;
        };
        match self {
            OwnedHeader::Missing => *self = OwnedHeader::Present(value.to_owned()),
            OwnedHeader::Present(_) | OwnedHeader::Malformed => *self = OwnedHeader::Malformed,
        }
    }

    fn as_header(&self) -> mcp::Header<'_> {
        match self {
            OwnedHeader::Missing => mcp::Header::Missing,
            OwnedHeader::Present(value) => mcp::Header::Present(value),
            OwnedHeader::Malformed => mcp::Header::Malformed,
        }
    }
}

#[derive(Default)]
struct OwnedHeaders {
    protocol_version: OwnedHeader,
    method: OwnedHeader,
    name: OwnedHeader,
    session: OwnedHeader,
}

impl OwnedHeaders {
    fn as_headers(&self) -> mcp::HttpHeaders<'_> {
        mcp::HttpHeaders {
            protocol_version: self.protocol_version.as_header(),
            method: self.method.as_header(),
            name: self.name.as_header(),
        }
    }
}

/// Trims RFC 9110 optional whitespace (`SP` and `HTAB`) from both ends.
fn trim_ows(mut value: &[u8]) -> &[u8] {
    while let Some(&first) = value.first() {
        if matches!(first, b' ' | b'\t') {
            value = &value[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = value.last() {
        if matches!(last, b' ' | b'\t') {
            value = &value[..value.len() - 1];
        } else {
            break;
        }
    }
    value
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
    let (taken, length, close, headers) = loop {
        if !held.is_empty() {
            let mut fields = [httparse::EMPTY_HEADER; HEADERS];
            let mut parsed = httparse::Request::new(&mut fields);
            match parsed.parse(held) {
                Ok(httparse::Status::Complete(taken)) if taken <= MAX_HEAD => {
                    let (length, close, headers) = head(&parsed)?;
                    break (taken, length, close, headers);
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
    Ok(Some(Request {
        body,
        close,
        headers,
    }))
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

/// The body's length, whether to close after it, and the MCP HTTP headers,
/// from a request's head, or why the request is refused.
fn head(request: &httparse::Request) -> Result<(usize, bool, OwnedHeaders), Refused> {
    let refuse = |status| Err(Refused::Status(status));
    if request.version != Some(1) {
        return refuse(Status::VersionNotSupported);
    }
    let (mut length, mut close, mut json) = (None, false, false);
    let mut headers = OwnedHeaders::default();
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
            "mcp-protocol-version" => headers.protocol_version.record(value),
            "mcp-method" => headers.method.record(value),
            "mcp-name" => headers.name.record(value),
            "mcp-session-id" => headers.session.record(value),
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
        Some(length) => Ok((length, close, headers)),
    }
}

/// The HTTP answer to a message that takes none.
const ACCEPTED: &[u8] = b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n";

/// The HTTP answer to the JSON-RPC message in `request`, which came on
/// `socket`. A call that its client gives up on carries out nothing more, and
/// its answer is a tool error, which a client that hung up never gets.
fn respond(
    request: &Request,
    socket: Option<BorrowedFd>,
    calls: &Calls,
    offered: Offered,
    host: Host,
) -> Vec<u8> {
    let session = match &request.headers.session {
        OwnedHeader::Present(session) => Some(session.as_str()),
        OwnedHeader::Missing | OwnedHeader::Malformed => None,
    };
    let mut begun = String::new();
    let answer = match mcp::read_http(&request.body, request.headers.as_headers()) {
        mcp::Message::Answered(answer) => answer,
        mcp::Message::Request(asked) if asked.modern => {
            answer(&asked, Client(socket), offered, host)
        }
        mcp::Message::Request(asked) => {
            if asked.initializes()
                && let Ok(session) = new_session()
            {
                begun = format!("Mcp-Session-Id: {session}\r\n");
            }
            // A call that can't be added goes on, and can't be given up on.
            let call = session.and_then(|session| calls.begin(session, &asked.id).ok());
            let client = Client(call.as_ref().map(|call| call.socket.as_fd()));
            answer(&asked, client, offered, host)
        }
        mcp::Message::Cancelled(id) => {
            if let Some(session) = session {
                calls.end(session, &id);
            }
            return ACCEPTED.to_vec();
        }
        mcp::Message::Quiet => return ACCEPTED.to_vec(),
    };
    let (status, json) = match answer {
        mcp::Answer::Result(json) => ("200 OK", json),
        mcp::Answer::Refused(json) => ("400 Bad Request", json),
        mcp::Answer::NotFound(json) => ("404 Not Found", json),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{begun}Content-Length: {}\r\n\r\n",
        json.len()
    );
    (head + &json).into_bytes()
}

/// The answer to `request`, whose tools `host` carries out until `client`
/// gives up on it. A step of a `batch` that isn't carried out fails, which
/// ends the batch.
fn answer(request: &mcp::Request, client: Client, offered: Offered, host: Host) -> mcp::Answer {
    let carry = |tool: &mcp::Tool| {
        client.still_waits()?;
        host(&guest_tool(tool), client)
            .map(mcp_carried)
            .map_err(|reason| client.still_waits().err().unwrap_or(reason))
    };
    request.answer(offered, &carry)
}

/// A session ID that no other client has, and none can guess.
fn new_session() -> io::Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

fn guest_point(point: mcp::Point) -> Point {
    Point {
        x: point.x,
        y: point.y,
    }
}

fn guest_button(button: mcp::Button) -> Button {
    match button {
        mcp::Button::Left => Button::Left,
        mcp::Button::Middle => Button::Middle,
        mcp::Button::Right => Button::Right,
    }
}

/// What `tool` asks the guest for.
pub fn guest_tool(tool: &mcp::Tool) -> Tool {
    match tool {
        mcp::Tool::Screenshot => Tool::Host(Computer::Screenshot),
        mcp::Tool::PointerMove(at) => Tool::Host(Computer::PointerMove(guest_point(*at))),
        mcp::Tool::Click { at, button, count } => Tool::Host(Computer::Click {
            at: guest_point(*at),
            button: guest_button(*button),
            count: *count,
        }),
        mcp::Tool::Drag { from, to } => Tool::Host(Computer::Drag {
            from: guest_point(*from),
            to: guest_point(*to),
        }),
        mcp::Tool::Scroll { at, dx, dy } => Tool::Host(Computer::Scroll {
            at: guest_point(*at),
            dx: *dx,
            dy: *dy,
        }),
        mcp::Tool::Key(keys) => Tool::Host(Computer::Key(keys.clone())),
        mcp::Tool::Type(text) => Tool::Host(Computer::Type(text.clone())),
        mcp::Tool::Windows => Tool::Compositor(ToCompositor::Windows),
        mcp::Tool::Launch(command) => Tool::Launch(command.clone()),
        mcp::Tool::Focus(window) => Tool::Compositor(ToCompositor::Focus(*window)),
        mcp::Tool::Move { window, to, size } => Tool::Compositor(ToCompositor::Move {
            window: *window,
            to: guest_point(*to),
            size: *size,
        }),
        mcp::Tool::Close(window) => Tool::Compositor(ToCompositor::Close(*window)),
        mcp::Tool::Capture(window) => Tool::Compositor(ToCompositor::Capture(*window)),
        mcp::Tool::UiTree(window) => Tool::Compositor(ToCompositor::UiTree(*window)),
        mcp::Tool::UiAct {
            window,
            element,
            action,
        } => Tool::Compositor(ToCompositor::UiAct {
            window: *window,
            element: element.clone(),
            action: action.clone(),
        }),
        mcp::Tool::ListAgents => Tool::Call(Call::List),
        mcp::Tool::StartAgent { agent, prompt } => Tool::Call(Call::Start {
            agent: agent.clone(),
            prompt: prompt.clone(),
        }),
        mcp::Tool::MessageAgent { run, prompt } => Tool::Call(Call::Message {
            run: run.clone(),
            prompt: prompt.clone(),
        }),
        mcp::Tool::WaitAgent { run } => Tool::Call(Call::Wait { run: run.clone() }),
        mcp::Tool::StopAgent { run } => Tool::Call(Call::Stop { run: run.clone() }),
    }
}

fn mcp_window(window: Window) -> mcp::Window {
    mcp::Window {
        id: window.id,
        title: window.title,
        app_id: window.app_id,
        x: window.x,
        y: window.y,
        width: window.width,
        height: window.height,
        focused: window.focused,
    }
}

/// What became of a tool, as [`mcp`] tells a client of it.
pub fn mcp_carried(carried: Carried) -> mcp::Carried {
    match carried {
        Carried::Png(png) => mcp::Carried::Png(png),
        Carried::Windows(windows) => {
            mcp::Carried::Windows(windows.into_iter().map(mcp_window).collect())
        }
        Carried::Tree(tree) => mcp::Carried::Tree(tree),
        Carried::Settled => mcp::Carried::Settled,
        Carried::Unsettled => mcp::Carried::Unsettled,
        Carried::Opened { window, settled } => mcp::Carried::Opened { window, settled },
        Carried::Agents(agents) => mcp::Carried::Agents(agents),
        Carried::Turn { run, stop, text } => mcp::Carried::Turn { run, stop, text },
        Carried::Stopped => mcp::Carried::Stopped,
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
/// A pixel-level tool whose `client` gives up on it before its turn does
/// nothing, and a call of an agent ends when its `client` does. Any other
/// tool that has begun finishes, so none leaves a key or a button pressed.
pub fn carry_out(tool: &Tool, client: Client, launch: Launch) -> Result<Carried, String> {
    match tool {
        Tool::Host(request) => {
            // A compositor that can't start says why itself, and the host
            // carries out the tool without it. The tool asks in its turn, so
            // that the Caps Lock LED, which the compositor sets before it
            // answers, counts the keys of the call before.
            in_turn(client, || {
                let _ = ask_compositor(&ToCompositor::Windows, || None);
                ask_host(request)
            })
        }
        Tool::Compositor(request) => ask_compositor(request, || None),
        Tool::Call(call) => {
            let host = linux::connect_to_host(CALL_PORT)
                .map_err(|error| format!("can't ask the host: {error}"))?;
            call_host(&mut Answering(host, client), call)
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

/// Carries out `tool` for an app on the host, which asked for it on `host`,
/// and answers it there, as [`read_answer`] reads the answer. The host hangs
/// up on a call that the app cancels, so it is the call's [`Client`].
pub fn answer_app(tool: &Tool, host: &mut File, launch: Launch) -> Result<(), ProtocolError> {
    let carried = carry_out(tool, Client(Some(host.as_fd())), launch);
    let mut answer = Vec::new();
    write_answer(carried, &mut answer)?;
    for part in answer.chunks(MAX_OUTPUT) {
        ToHost::Stdout(part.to_vec()).write(host)?;
    }
    ToHost::Exited(0).write(host)
}

/// Writes what became of a tool to `answer`, as [`read_answer`] reads it. A
/// call of an agent has no such answer.
pub fn write_answer(
    carried: Result<Carried, String>,
    answer: &mut impl Write,
) -> Result<(), ProtocolError> {
    let end = |settled| match settled {
        true => FromCompositor::Done,
        false => FromCompositor::Unsettled,
    };
    let (parts, end): (Vec<FromCompositor>, _) = match carried {
        Ok(Carried::Png(png)) => {
            let parts = png.chunks(MAX_OUTPUT);
            let parts = parts.map(|part| FromCompositor::Png(part.to_vec()));
            (parts.collect(), end(true))
        }
        Ok(Carried::Tree(tree)) => {
            let parts = tree.as_bytes().chunks(MAX_OUTPUT);
            let parts = parts.map(|part| FromCompositor::Tree(part.to_vec()));
            (parts.collect(), end(true))
        }
        Ok(Carried::Windows(windows)) => {
            let windows = windows.into_iter().map(FromCompositor::Window);
            (windows.collect(), end(true))
        }
        Ok(Carried::Opened { window, settled }) => {
            (vec![FromCompositor::Opened(window)], end(settled))
        }
        Ok(Carried::Settled) => (Vec::new(), end(true)),
        Ok(Carried::Unsettled) => (Vec::new(), end(false)),
        Ok(Carried::Agents(_) | Carried::Turn { .. } | Carried::Stopped) => {
            return Err(ProtocolError::Malformed);
        }
        Err(reason) => {
            let mut reason = reason.into_bytes();
            reason.truncate(MAX_OUTPUT);
            (Vec::new(), FromCompositor::Refused(reason))
        }
    };
    (parts.iter().chain([&end])).try_for_each(|part| part.write(answer))
}

/// Carries out `act`, a pixel-level tool, once no other one runs, unless its
/// `client` has given up on it by then. The host carries out one at a time,
/// but it doesn't know how long the compositor types.
fn in_turn<T>(client: Client, act: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    client.still_waits()?;
    act()
}

/// A connection to the host for a client's call, which reads nothing more
/// once the client gives up on it.
struct Answering<'a, S>(S, Client<'a>);

impl<S: Read + AsFd> Read for Answering<'_, S> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if let Client(Some(socket)) = self.1 {
            linux::wait_readable_or_hung_up(self.0.as_fd(), socket)?;
            (self.1.still_waits()).map_err(|_| io::ErrorKind::ConnectionAborted)?;
        }
        self.0.read(buffer)
    }
}

impl<S: Write> Write for Answering<'_, S> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Asks the host to carry out `request`, on a connection of its own to
/// [`COMPUTER_PORT`], and returns what it did, or its reason for refusing.
/// The host answers a tool that sends input once the screen settles, or
/// once the time limit passes. It types nothing of a text that has a
/// character with no key in the desktop's keyboard layout, or that takes too
/// many keys, nor of any text while Caps Lock is on, so the compositor types
/// that text.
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

/// Reads the compositor's answer to `request` from `answer`, as
/// [`read_answer`] says. The compositor runs as `agent`.
pub fn compositor_answer(
    answer: &mut impl Read,
    request: &ToCompositor,
) -> Result<Carried, String> {
    read_answer(answer, Takes::of(request), "the compositor")
}

/// Reads the guest's answer to the app's `tool` from `answer`, on the host,
/// as [`read_answer`] says.
pub fn app_answer(answer: &mut impl Read, tool: &Tool) -> Result<Carried, String> {
    let takes = match tool {
        Tool::Host(Computer::Screenshot) => Takes::Png,
        Tool::Host(_) => Takes::Settled,
        Tool::Launch(_) => Takes::Opened,
        Tool::Compositor(request) => Takes::of(request),
        Tool::Call(_) => return Err("an app calls no agent".to_owned()),
    };
    read_answer(answer, takes, "the run")
}

/// What answers a request.
#[derive(Clone, Copy)]
enum Takes {
    Windows,
    Png,
    Tree,
    /// The window that opened, and whether the screen settled.
    Opened,
    /// Only whether the screen settled.
    Settled,
}

impl Takes {
    /// What answers `request`.
    fn of(request: &ToCompositor) -> Takes {
        match request {
            ToCompositor::Windows => Takes::Windows,
            ToCompositor::Capture(_) => Takes::Png,
            ToCompositor::UiTree(_) => Takes::Tree,
            ToCompositor::Launched(_) => Takes::Opened,
            ToCompositor::Focus(_)
            | ToCompositor::Move { .. }
            | ToCompositor::Close(_)
            | ToCompositor::UiAct { .. }
            | ToCompositor::Type(_)
            | ToCompositor::Keymap => Takes::Settled,
        }
    }
}

/// Reads the answer of `whose` that `takes` names from `answer`. The agent
/// may have chosen what is in it, so this takes nothing else: for
/// [`Takes::Windows`], at most [`MAX_WINDOWS`] windows, then
/// [`FromCompositor::Done`], for [`Takes::Png`], a PNG of at most
/// [`MAX_PNG`] bytes, then [`FromCompositor::Done`], for [`Takes::Tree`],
/// from 1 to [`MAX_TREE`] bytes of UTF-8, then [`FromCompositor::Done`], for
/// [`Takes::Opened`], one [`FromCompositor::Opened`], and for it and
/// [`Takes::Settled`], then [`FromCompositor::Done`] or
/// [`FromCompositor::Unsettled`]. A refusal is the reason that it gives.
fn read_answer(answer: &mut impl Read, takes: Takes, whose: &str) -> Result<Carried, String> {
    use FromCompositor::{Done, Opened, Png, Refused, Tree, Unsettled};
    let malformed = || format!("{whose}'s answer is malformed");
    let (mut windows, mut bytes, mut opened) = (Vec::new(), Vec::new(), None);
    loop {
        let settled = match (FromCompositor::read(answer), takes) {
            (Ok(Some(FromCompositor::Window(window))), Takes::Windows)
                if windows.len() < MAX_WINDOWS =>
            {
                windows.push(window);
                continue;
            }
            (Ok(Some(Png(part))), Takes::Png) if bytes.len() + part.len() <= MAX_PNG => {
                bytes.extend(part);
                continue;
            }
            (Ok(Some(Tree(part))), Takes::Tree) if bytes.len() + part.len() <= MAX_TREE => {
                bytes.extend(part);
                continue;
            }
            (Ok(Some(Opened(window))), Takes::Opened) if opened.is_none() => {
                opened = Some(window);
                continue;
            }
            (Ok(Some(Done)), Takes::Windows) => return Ok(Carried::Windows(windows)),
            (Ok(Some(Done)), Takes::Png) if !bytes.is_empty() => return Ok(Carried::Png(bytes)),
            (Ok(Some(Done)), Takes::Tree) if !bytes.is_empty() => {
                return String::from_utf8(bytes)
                    .map(Carried::Tree)
                    .map_err(|_| malformed());
            }
            (Ok(Some(Done)), Takes::Opened | Takes::Settled) => true,
            (Ok(Some(Unsettled)), Takes::Opened | Takes::Settled) => false,
            (Ok(Some(Refused(reason))), _) if opened.is_none() => {
                return Err(String::from_utf8_lossy(&reason).into_owned());
            }
            (Ok(None), _) => return Err(format!("{whose} ended with no answer")),
            (Err(crate::protocol::ProtocolError::Io(error)), _) => {
                return Err(format!("can't read {whose}'s answer: {error}"));
            }
            _ => return Err(malformed()),
        };
        return match (takes, opened) {
            (Takes::Opened, Some(window)) => Ok(Carried::Opened { window, settled }),
            (Takes::Opened, None) => Err(malformed()),
            (_, _) if settled => Ok(Carried::Settled),
            (_, _) => Ok(Carried::Unsettled),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp::Error;
    use extensions::json::{self, Value};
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

    /// A host and a compositor that keep each request.
    #[derive(Default)]
    struct FakeHost(RefCell<Vec<Tool>>);

    impl FakeHost {
        fn carry_out(&self, tool: &Tool) -> Result<Carried, String> {
            self.0.borrow_mut().push(tool.clone());
            match tool {
                Tool::Host(Computer::Screenshot) => Ok(Carried::Png(b"\x89PNG".to_vec())),
                Tool::Host(Computer::Type(text)) if text == "spin" => Ok(Carried::Unsettled),
                Tool::Host(_) => Ok(Carried::Settled),
                Tool::Compositor(ToCompositor::Windows) => Ok(Carried::Windows(windows())),
                Tool::Compositor(ToCompositor::Capture(_)) => {
                    Ok(Carried::Png(b"\x89PNG window".to_vec()))
                }
                Tool::Compositor(ToCompositor::UiTree(_)) => Ok(Carried::Tree("{}".to_owned())),
                Tool::Compositor(_) => Ok(Carried::Settled),
                Tool::Launch(_) => Ok(Carried::Opened {
                    window: 3,
                    settled: true,
                }),
                Tool::Call(Call::List) => Ok(Carried::Agents(vec!["reviewer".to_owned()])),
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
    const DESKTOP: Offered = Offered {
        computer: true,
        agents: false,
    };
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
        post_with(&[], body)
    }

    fn post_with(headers: &[(&str, &str)], body: &str) -> String {
        let extra: String = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect();
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:999\r\nContent-Type: application/json\r\n\
             {extra}Content-Length: {}\r\n\r\n{body}",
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
        exchange_offering(sent, step, DESKTOP, &|request, _| host.carry_out(request))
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
        serve(&mut connection, None, &Calls::default(), offered, host);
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
        let host = |tool: &Tool, _: Client| match tool {
            Tool::Call(call) => call_host(&mut *channel.borrow_mut(), call),
            other => panic!("{other:?}"),
        };
        let results = results_offering(&call(1, tool, arguments), CALLING, &host);
        let asked = channel.into_inner().answered;
        let asked = ToHost::read(&mut &asked[..]).unwrap().unwrap();
        (results[0].clone(), asked)
    }

    #[test]
    fn serve_maps_every_tool_and_result_between_guest_and_mcp() {
        let both = Offered {
            computer: true,
            agents: true,
        };
        let host = FakeHost::default();
        let calls = [
            call(1, "screenshot", "{}"),
            call(2, "pointer_move", r#"{"x":1,"y":2}"#),
            call(3, "click", r#"{"x":3,"y":4,"button":"left","count":1}"#),
            call(4, "click", r#"{"x":5,"y":6,"button":"middle","count":2}"#),
            call(5, "click", r#"{"x":7,"y":8,"button":"right","count":3}"#),
            call(6, "drag", r#"{"x":1,"y":2,"to_x":3,"to_y":4}"#),
            call(7, "scroll", r#"{"x":1,"y":2,"dx":-1,"dy":2}"#),
            call(8, "key", r#"{"keys":"ctrl+l"}"#),
            call(9, "type", r#"{"text":"spin"}"#),
            call(10, "windows", "{}"),
            call(11, "launch", r#"{"command":["/app","arg"]}"#),
            call(12, "focus", r#"{"window":1}"#),
            call(
                13,
                "move",
                r#"{"window":1,"x":2,"y":3,"width":4,"height":5}"#,
            ),
            call(14, "close", r#"{"window":1}"#),
            call(15, "capture", r#"{"window":1}"#),
            call(16, "ui_tree", r#"{"window":1}"#),
            call(
                17,
                "ui_act",
                r#"{"window":1,"element":"/a","action":"press"}"#,
            ),
            call(18, "list_agents", "{}"),
            call(19, "start_agent", r#"{"agent":"a","prompt":"p"}"#),
            call(20, "message_agent", r#"{"run":"r","prompt":"q"}"#),
            call(21, "wait_agent", r#"{"run":"r"}"#),
            call(22, "stop_agent", r#"{"run":"r"}"#),
        ];
        let results = results_offering(&calls.concat(), both, &|tool, _| host.carry_out(tool));
        assert_eq!(results.len(), calls.len());
        let at = |x, y| Point { x, y };
        assert_eq!(
            *host.0.borrow(),
            [
                Tool::Host(Computer::Screenshot),
                Tool::Host(Computer::PointerMove(at(1, 2))),
                Tool::Host(Computer::Click {
                    at: at(3, 4),
                    button: Button::Left,
                    count: 1
                }),
                Tool::Host(Computer::Click {
                    at: at(5, 6),
                    button: Button::Middle,
                    count: 2
                }),
                Tool::Host(Computer::Click {
                    at: at(7, 8),
                    button: Button::Right,
                    count: 3
                }),
                Tool::Host(Computer::Drag {
                    from: at(1, 2),
                    to: at(3, 4)
                }),
                Tool::Host(Computer::Scroll {
                    at: at(1, 2),
                    dx: -1,
                    dy: 2
                }),
                Tool::Host(Computer::Key("ctrl+l".to_owned())),
                Tool::Host(Computer::Type("spin".to_owned())),
                Tool::Compositor(ToCompositor::Windows),
                Tool::Launch(vec!["/app".to_owned(), "arg".to_owned()]),
                Tool::Compositor(ToCompositor::Focus(1)),
                Tool::Compositor(ToCompositor::Move {
                    window: 1,
                    to: at(2, 3),
                    size: Some((4, 5))
                }),
                Tool::Compositor(ToCompositor::Close(1)),
                Tool::Compositor(ToCompositor::Capture(1)),
                Tool::Compositor(ToCompositor::UiTree(1)),
                Tool::Compositor(ToCompositor::UiAct {
                    window: 1,
                    element: "/a".to_owned(),
                    action: "press".to_owned()
                }),
                Tool::Call(Call::List),
                Tool::Call(Call::Start {
                    agent: "a".to_owned(),
                    prompt: "p".to_owned()
                }),
                Tool::Call(Call::Message {
                    run: "r".to_owned(),
                    prompt: "q".to_owned()
                }),
                Tool::Call(Call::Wait {
                    run: "r".to_owned()
                }),
                Tool::Call(Call::Stop {
                    run: "r".to_owned()
                }),
            ]
        );
        assert_eq!(text(&results[0], &["content", "0", "type"]), "image");
        assert_eq!(
            text(&results[1], &["content", "0", "text"]),
            "Done. The screen settled."
        );
        assert_eq!(
            text(&results[8], &["content", "0", "text"]),
            "Done. The screen was still changing when the time limit passed."
        );
        assert_eq!(
            json::parse(&text(&results[9], &["content", "0", "text"])).unwrap(),
            json::parse(concat!(
                r#"[{"id":1,"title":"","app_id":"","x":0,"y":0,"width":640,"height":200,"focused":false},"#,
                r#"{"id":2,"title":"a \"b\"\n","app_id":"org.example","x":-5,"y":10,"width":1280,"height":800,"focused":true}]"#
            ))
            .unwrap()
        );
        assert_eq!(
            text(&results[10], &["content", "0", "text"]),
            "Opened window 3. The screen settled."
        );
        assert_eq!(text(&results[15], &["content", "0", "text"]), "{}");
        assert_eq!(
            text(&results[17], &["content", "0", "text"]),
            r#"["reviewer"]"#
        );
        let turn = r#"{"run":"ab12cd34","stop":"end_turn","text":"Done."}"#;
        for result in &results[18..21] {
            assert_eq!(text(result, &["content", "0", "text"]), turn);
        }
        assert_eq!(
            text(&results[21], &["content", "0", "text"]),
            "The run stopped."
        );
    }

    // spec(OS): The `keys` of `key` and the `text` of `type` are each at most 4096 bytes, and a longer one is an error.
    #[test]
    fn key_and_type_carry_out_4096_bytes_and_refuse_one_more() {
        let host = FakeHost::default();
        // A character of two bytes, so the limit isn't one of characters.
        let longest = "é".repeat(2048);
        let sent = [
            call(1, "key", &format!(r#"{{"keys":"{longest}"}}"#)),
            call(2, "type", &format!(r#"{{"text":"{longest}"}}"#)),
            call(3, "key", &format!(r#"{{"keys":"{longest}a"}}"#)),
            call(4, "type", &format!(r#"{{"text":"{longest}a"}}"#)),
        ];
        let results = results_offering(&sent.concat(), DESKTOP, &|tool, _| host.carry_out(tool));
        assert_eq!(
            *host.0.borrow(),
            [
                Tool::Host(Computer::Key(longest.clone())),
                Tool::Host(Computer::Type(longest)),
            ]
        );
        assert_eq!(results.len(), sent.len());
        for carried in &results[..2] {
            assert_eq!(carried.get("isError"), None);
        }
        for (refused, name) in results[2..].iter().zip(["keys", "text"]) {
            assert_eq!(text(refused, &["isError"]), "true");
            assert_eq!(
                text(refused, &["content", "0", "text"]),
                format!("{name} is at most 4096 bytes")
            );
        }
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

    #[test]
    fn a_message_that_is_not_a_request_gets_400_and_the_connection_goes_on() {
        let refused = [("{", Error::PARSE), ("[]", Error::INVALID_REQUEST)];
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

    // spec(Agents calling agents): It speaks the three versions of MCP that [ap mcp](#ap-mcp) does, advertises the same capabilities, and picks a version for each request as `ap mcp` does, unless the request's `MCP-Protocol-Version` header names `2026-07-28`.
    // spec(Agents calling agents): Such a request is served or refused as that version says, whatever its `_meta` names.
    // spec(Agents calling agents): A request whose header names a version that the server doesn't speak is refused with HTTP status 400.
    #[test]
    fn http_protocol_version_dispatch_and_header_validation() {
        let host = FakeHost::default();
        let meta = concat!(
            r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","#,
            r#""io.modelcontextprotocol/clientCapabilities":{}}"#
        );
        let h_2026 = |method| {
            [
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", method),
            ]
        };

        // 2026-07-28 server/discover, tools/list, tools/call with valid headers.
        let discover = post_with(
            &h_2026("server/discover"),
            &format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{{{meta}}}}}"#
            ),
        );
        let [(status, body)] = &exchange(&discover, &host)[..] else {
            panic!("expected one answer");
        };
        assert_eq!(*status, 200, "{body}");
        let parsed = json::parse(body).unwrap();
        assert_eq!(text(&parsed, &["result", "resultType"]), "complete");
        assert_eq!(
            parsed.get("result").unwrap().get("supportedVersions"),
            Some(&Value::Array(vec![Value::String("2026-07-28".to_owned())]))
        );
        assert_eq!(
            parsed.get("result").unwrap().get("capabilities"),
            Some(&Value::Object(vec![(
                "tools".to_owned(),
                Value::Object(Vec::new())
            )]))
        );

        // Case-insensitive header names, OWS trimming, and base64-encoded Mcp-Name.
        let call_body = format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"screenshot","arguments":{{}},{meta}}}}}"#
        );
        for headers in [
            vec![
                ("mcp-protocol-version", "2026-07-28"),
                ("mcp-method", "tools/call"),
                ("mcp-name", "  screenshot  "),
            ],
            vec![
                ("MCP-PROTOCOL-VERSION", "2026-07-28"),
                ("MCP-METHOD", "tools/call"),
                ("MCP-NAME", "=?base64?c2NyZWVuc2hvdA==?="),
            ],
        ] {
            let answers = exchange(&post_with(&headers, &call_body), &host);
            assert_eq!(answers[0].0, 200, "{headers:?}: {}", answers[0].1);
            let parsed = json::parse(&answers[0].1).unwrap();
            assert_eq!(text(&parsed, &["result", "resultType"]), "complete");
            assert_eq!(text(&parsed, &["result", "content", "0", "type"]), "image");
        }

        // MCP-Protocol-Version: 2026-07-28 refuses missing _meta / protocolVersion /
        // clientCapabilities with HTTP 400 and -32602, whatever _meta says.
        for body in [
            r#"{"jsonrpc":"2.0","id":10,"method":"server/discover","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":11,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{}}}}"#,
            r#"{"jsonrpc":"2.0","id":12,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#,
            r#"{"jsonrpc":"2.0","id":13,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#,
        ] {
            let method = if body.contains("initialize") {
                "initialize"
            } else {
                "server/discover"
            };
            let answers = exchange(&post_with(&h_2026(method), body), &host);
            assert_eq!(answers[0].0, 400, "{body}: {}", answers[0].1);
            let parsed = json::parse(&answers[0].1).unwrap();
            assert_eq!(text(&parsed, &["error", "code"]), "-32602", "{body}");
        }

        // Header/body mismatches (version, method, name, bad base64) return HTTP 400 and -32020.
        let mismatch_version = post_with(
            &h_2026("server/discover"),
            r#"{"jsonrpc":"2.0","id":20,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"v999.0.0","io.modelcontextprotocol/clientCapabilities":{}}}}"#,
        );
        let missing_method = post_with(
            &[("MCP-Protocol-Version", "2026-07-28")],
            &format!(r#"{{"jsonrpc":"2.0","id":21,"method":"tools/list","params":{{{meta}}}}}"#),
        );
        let wrong_method = post_with(
            &[
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", "TOOLS/LIST"),
            ],
            &format!(r#"{{"jsonrpc":"2.0","id":22,"method":"tools/list","params":{{{meta}}}}}"#),
        );
        let missing_name = post_with(&h_2026("tools/call"), &call_body);
        let wrong_name = post_with(
            &[
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", "tools/call"),
                ("Mcp-Name", "wrong_tool"),
            ],
            &call_body,
        );
        let bad_base64_name = post_with(
            &[
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", "tools/call"),
                ("Mcp-Name", "=?base64?not!!valid?="),
            ],
            &call_body,
        );
        for req in [
            mismatch_version,
            missing_method,
            wrong_method,
            missing_name,
            wrong_name,
            bad_base64_name,
        ] {
            let answers = exchange(&req, &host);
            assert_eq!(answers[0].0, 400, "{req}: {}", answers[0].1);
            let parsed = json::parse(&answers[0].1).unwrap();
            assert_eq!(text(&parsed, &["error", "code"]), "-32020", "{req}");
        }

        // Removed and unknown methods under 2026-07-28 return HTTP 404 and -32601.
        for removed in ["initialize", "ping", "logging/setLevel", "unknown/method"] {
            let req = post_with(
                &h_2026(removed),
                &format!(r#"{{"jsonrpc":"2.0","id":30,"method":"{removed}","params":{{{meta}}}}}"#),
            );
            let answers = exchange(&req, &host);
            assert_eq!(answers[0].0, 404, "{removed}: {}", answers[0].1);
            let parsed = json::parse(&answers[0].1).unwrap();
            assert_eq!(text(&parsed, &["id"]), "30", "{removed}");
            assert_eq!(text(&parsed, &["error", "code"]), "-32601", "{removed}");
        }

        // Header naming an unsupported version returns HTTP 400 with -32022.
        for unsupported in ["2025-03-26", "v999.0.0", "2024-11-05"] {
            let req = post_with(
                &[
                    ("MCP-Protocol-Version", unsupported),
                    ("Mcp-Method", "server/discover"),
                ],
                &format!(
                    r#"{{"jsonrpc":"2.0","id":40,"method":"server/discover","params":{{"_meta":{{"io.modelcontextprotocol/protocolVersion":"{unsupported}","io.modelcontextprotocol/clientCapabilities":{{}}}}}}}}"#
                ),
            );
            let answers = exchange(&req, &host);
            assert_eq!(answers[0].0, 400, "{unsupported}: {}", answers[0].1);
            let parsed = json::parse(&answers[0].1).unwrap();
            assert_eq!(text(&parsed, &["id"]), "40", "{unsupported}");
            assert_eq!(text(&parsed, &["error", "code"]), "-32022", "{unsupported}");
            assert_eq!(
                text(&parsed, &["error", "data", "requested"]),
                unsupported,
                "{unsupported}"
            );
        }
        // Even a notification with an unsupported MCP-Protocol-Version header gets HTTP 400.
        let notif = post_with(
            &[("MCP-Protocol-Version", "2025-03-26")],
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        );
        assert_eq!(exchange(&notif, &host)[0].0, 400);

        // Legacy versions (2025-11-25 and 2025-06-18) work with their header or no header,
        // and advertise only the tools capability.
        for version in ["2025-11-25", "2025-06-18"] {
            let init = post(&format!(
                r#"{{"jsonrpc":"2.0","id":50,"method":"initialize","params":{{"protocolVersion":"{version}","capabilities":{{}},"clientInfo":{{"name":"c","version":"1"}}}}}}"#
            ));
            let answers = exchange(&init, &host);
            assert_eq!(answers[0].0, 200);
            let parsed = json::parse(&answers[0].1).unwrap();
            assert_eq!(text(&parsed, &["result", "protocolVersion"]), version);
            assert_eq!(
                parsed.get("result").unwrap().get("capabilities"),
                Some(&Value::Object(vec![(
                    "tools".to_owned(),
                    Value::Object(Vec::new())
                )]))
            );

            let list = post_with(
                &[("MCP-Protocol-Version", version)],
                r#"{"jsonrpc":"2.0","id":51,"method":"tools/list"}"#,
            );
            let answers = exchange(&list, &host);
            assert_eq!(answers[0].0, 200);
            let parsed = json::parse(&answers[0].1).unwrap();
            assert!(parsed.get("result").unwrap().get("tools").is_some());
            assert_eq!(parsed.get("result").unwrap().get("resultType"), None);
        }

        // Without MCP-Protocol-Version header, _meta picks 2026-07-28 just as ap mcp does.
        let bare_discover = post(&format!(
            r#"{{"jsonrpc":"2.0","id":60,"method":"server/discover","params":{{{meta}}}}}"#
        ));
        let answers = exchange(&bare_discover, &host);
        assert_eq!(answers[0].0, 200, "{}", answers[0].1);
        let parsed = json::parse(&answers[0].1).unwrap();
        assert_eq!(text(&parsed, &["result", "resultType"]), "complete");

        // Legacy MCP-Protocol-Version header paired with 2026-07-28 _meta is a header mismatch.
        let legacy_header_modern_meta = post_with(
            &[("MCP-Protocol-Version", "2025-11-25")],
            &format!(
                r#"{{"jsonrpc":"2.0","id":61,"method":"server/discover","params":{{{meta}}}}}"#
            ),
        );
        let answers = exchange(&legacy_header_modern_meta, &host);
        assert_eq!(answers[0].0, 400, "{}", answers[0].1);
        assert_eq!(
            text(&json::parse(&answers[0].1).unwrap(), &["error", "code"]),
            "-32020"
        );

        // Repeated singleton MCP headers (differing or identical) are rejected with 400 / -32020.
        for dup_headers in [
            vec![
                ("MCP-Protocol-Version", "2026-07-28"),
                ("MCP-Protocol-Version", "2025-11-25"),
                ("Mcp-Method", "server/discover"),
            ],
            vec![
                ("MCP-Protocol-Version", "2026-07-28"),
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", "server/discover"),
            ],
            vec![
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", "server/discover"),
                ("Mcp-Method", "server/discover"),
            ],
        ] {
            let req = post_with(
                &dup_headers,
                &format!(
                    r#"{{"jsonrpc":"2.0","id":62,"method":"server/discover","params":{{{meta}}}}}"#
                ),
            );
            let answers = exchange(&req, &host);
            assert_eq!(answers[0].0, 400, "{dup_headers:?}: {}", answers[0].1);
            assert_eq!(
                text(&json::parse(&answers[0].1).unwrap(), &["error", "code"]),
                "-32020",
                "{dup_headers:?}"
            );
        }

        // 2026-07-28 notifications must also carry a matching Mcp-Method header.
        let notif_body = r#"{"jsonrpc":"2.0","method":"notifications/cancelled"}"#;
        for bad_notif in [
            post_with(&[("MCP-Protocol-Version", "2026-07-28")], notif_body),
            post_with(&h_2026("tools/call"), notif_body),
        ] {
            let answers = exchange(&bad_notif, &host);
            assert_eq!(answers[0].0, 400, "{bad_notif}: {}", answers[0].1);
            assert_eq!(
                text(&json::parse(&answers[0].1).unwrap(), &["error", "code"]),
                "-32020"
            );
        }
        let good_notif = post_with(&h_2026("notifications/cancelled"), notif_body);
        assert_eq!(exchange(&good_notif, &host), [(202, String::new())]);
    }

    /// What a client that gives up on a call stops. The kernel of a guest
    /// tells of a hang-up in a way that macOS's doesn't.
    #[cfg(target_os = "linux")]
    mod giving_up {
        use super::*;
        use std::os::fd::OwnedFd;
        use std::sync::mpsc::{Sender, channel};

        /// A request of `2026-07-28` to call `tool`.
        fn modern_call(tool: &str, arguments: &str) -> String {
            let headers = [
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", "tools/call"),
                ("Mcp-Name", tool),
            ];
            let meta = concat!(
                r#"{"io.modelcontextprotocol/protocolVersion":"2026-07-28","#,
                r#""io.modelcontextprotocol/clientCapabilities":{}}"#
            );
            post_with(
                &headers,
                &format!(
                    r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments},"_meta":{meta}}}}}"#
                ),
            )
        }

        /// A batch's three steps, and what they ask the host for.
        const STEPS: &str = r#"{"steps":[{"name":"key","arguments":{"keys":"a"}},{"name":"key","arguments":{"keys":"b"}},{"name":"key","arguments":{"keys":"c"}}]}"#;

        fn keys(keys: &[&str]) -> Vec<Tool> {
            let key = |keys: &&str| Tool::Host(Computer::Key((*keys).to_owned()));
            keys.iter().map(key).collect()
        }

        /// The tools that the host is asked for when the client sends `sent`, and
        /// closes the connection during the first.
        fn asked_of_a_client_that_hangs_up(sent: &str) -> Vec<Tool> {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (server, _) = listener.accept().unwrap();
            // A guard against a hang.
            server.set_read_timeout(Some(IDLE)).unwrap();
            client.write_all(sent.as_bytes()).unwrap();
            let (client, asked) = (RefCell::new(Some(client)), RefCell::default());
            let host = |tool: &Tool, _: Client| {
                Vec::push(&mut asked.borrow_mut(), tool.clone());
                if let Some(client) = client.take() {
                    drop(client);
                    // Nothing is ever sent here, so this waits for the hang-up.
                    let (quiet, _open) = UnixStream::pair().unwrap();
                    linux::wait_readable_or_hung_up(quiet.as_fd(), server.as_fd()).unwrap();
                }
                Ok(Carried::Settled)
            };
            serve(
                &mut &server,
                Some(server.as_fd()),
                &Calls::default(),
                DESKTOP,
                &host,
            );
            asked.into_inner()
        }

        // spec(Agents calling agents): A tool call stops once its client gives up on it.
        // spec(Agents calling agents): In version `2026-07-28`, a client gives up on a call by closing the connection that it came on.
        // spec(Agents calling agents): Once a client has given up on a call, the server carries out no later step of its `batch`.
        #[test]
        fn a_2026_07_28_batch_ends_at_the_step_during_which_its_client_hangs_up() {
            let batch = modern_call("batch", STEPS);
            assert_eq!(asked_of_a_client_that_hangs_up(&batch), keys(&["a"]));
            // A request that the client sent behind it, still unread, doesn't
            // hide the hang-up, and isn't carried out.
            let behind = modern_call("key", r#"{"keys":"d"}"#);
            assert_eq!(
                asked_of_a_client_that_hangs_up(&(batch + &behind)),
                keys(&["a"])
            );
        }

        // spec(Agents calling agents): In the other two versions, a closed connection stops nothing.
        #[test]
        fn an_older_version_s_batch_goes_on_after_its_client_hangs_up() {
            let body = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"batch","arguments":{STEPS}}}}}"#
            );
            for version in ["2025-11-25", "2025-06-18"] {
                let headers = [("MCP-Protocol-Version", version), ("Mcp-Session-Id", "s")];
                let batch = post_with(&headers, &body);
                assert_eq!(
                    asked_of_a_client_that_hangs_up(&batch),
                    keys(&["a", "b", "c"]),
                    "{version}"
                );
            }
        }

        // spec(ap mcp): A pixel-level call that is cancelled before its turn does nothing, and one that has started goes on to its end, so no key or button stays pressed.
        #[test]
        fn a_click_whose_app_hung_up_before_its_turn_asks_the_host_for_nothing() {
            let (mut app, init) = UnixStream::pair().unwrap();
            app.shutdown(Shutdown::Write).unwrap();
            let click = Tool::Host(Computer::Click {
                at: Point { x: 1, y: 1 },
                button: Button::Left,
                count: 1,
            });
            let mut init = File::from(OwnedFd::from(init));
            answer_app(&click, &mut init, &|_| panic!("a click launches nothing")).unwrap();
            drop(init);
            let mut answer = Vec::new();
            while let Some(ToHost::Stdout(part)) = ToHost::read(&mut app).unwrap() {
                answer.extend(part);
            }
            // A click that asks the host fails with why it can't reach it.
            assert_eq!(
                app_answer(&mut &answer[..], &click),
                Err(GAVE_UP.to_owned())
            );
        }

        /// Everything that the server answers to `sent`, on a connection that
        /// shares `calls` with others.
        fn answered(sent: &str, calls: &Calls, offered: Offered, host: Host) -> String {
            let mut connection = Connection {
                sent: io::Cursor::new(sent.as_bytes().to_vec()),
                step: usize::MAX,
                answered: Vec::new(),
            };
            serve(&mut connection, None, calls, offered, host);
            String::from_utf8(connection.answered).unwrap()
        }

        /// The session that the server gives a client that starts with
        /// `initialize` in `version`.
        fn session(version: &str) -> String {
            let initialize = post(&format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"{version}","capabilities":{{}},"clientInfo":{{"name":"c","version":"1"}}}}}}"#
            ));
            let calls = Calls::default();
            let answer = answered(&initialize, &calls, DESKTOP, &|tool, _| panic!("{tool:?}"));
            let (_, after) = answer.split_once("Mcp-Session-Id: ").unwrap();
            after.split_once("\r\n").unwrap().0.to_owned()
        }

        /// Calls the tool that `call` names, with the headers `ours`. During its
        /// first step, a `notifications/cancelled` with the params `cancelled`
        /// comes with the headers `theirs`, on a connection of its own, while a
        /// copy of the server's end of the call's socket is open, as a process
        /// that starts holds one from its `fork` until its `exec`. Returns the
        /// tools that the host is asked for, and the call's answer.
        fn cancelled(
            ours: &[(&str, &str)],
            call: &str,
            theirs: &[(&str, &str)],
            cancelled: &str,
        ) -> (Vec<Tool>, String) {
            let calls = Calls::default();
            let (asked, copies) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
            let host = |tool: &Tool, _: Client| {
                asked.borrow_mut().push(tool.clone());
                if asked.borrow().len() == 1 {
                    for (_, _, socket) in calls.lock().iter() {
                        copies.borrow_mut().push(socket.try_clone().unwrap());
                    }
                    assert_eq!(copies.borrow().len(), 1);
                    let cancel = format!(
                        r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{{cancelled}}}}}"#
                    );
                    let cancel = post_with(theirs, &cancel);
                    let taken = answered(&cancel, &calls, DESKTOP, &|tool, _| panic!("{tool:?}"));
                    assert_eq!(taken.as_bytes(), ACCEPTED);
                }
                Ok(Carried::Settled)
            };
            let call = format!(r#"{{"jsonrpc":"2.0","method":"tools/call",{call}}}"#);
            let answer = answered(&post_with(ours, &call), &calls, DESKTOP, &host);
            assert!(calls.lock().is_empty(), "a call is kept after its answer");
            (asked.into_inner(), answer)
        }

        // spec(Agents calling agents): There, a client gives up on a call by sending `notifications/cancelled` with the call's ID, and with the `Mcp-Session-Id` header that the server's answer to `initialize` gave it.
        // spec(Agents calling agents): A call that this stops is answered with an error.
        // spec(Agents calling agents): A computer-use tool that has begun finishes.
        #[test]
        fn an_older_version_s_batch_ends_when_its_client_cancels_it_and_no_other_client_can() {
            for version in ["2025-11-25", "2025-06-18"] {
                let (ours, theirs) = (session(version), session(version));
                assert_ne!(ours, theirs);
                let version = ("MCP-Protocol-Version", version);
                let ours = [version, ("Mcp-Session-Id", ours.as_str())];
                let theirs = [version, ("Mcp-Session-Id", theirs.as_str())];
                let batch = format!(r#""params":{{"name":"batch","arguments":{STEPS}}}"#);

                for id in ["7", r#""a""#] {
                    let batch = format!(r#""id":{id},{batch}"#);
                    let cancel = format!(r#""requestId":{id}"#);
                    let (asked, answer) = cancelled(&ours, &batch, &ours, &cancel);
                    assert_eq!(asked, keys(&["a"]), "{id}");
                    assert!(answer.contains(r#""isError":true"#), "{answer}");
                    assert!(answer.contains(GAVE_UP), "{answer}");
                }

                let batch = format!(r#""id":7,{batch}"#);
                for (from, cancel) in [
                    // Another client's call can have the same ID.
                    (&theirs[..], r#""requestId":7"#),
                    (&[version], r#""requestId":7"#),
                    // Another call of the client's, and none.
                    (&ours, r#""requestId":8"#),
                    (&ours, r#""requestId":"7""#),
                    (&ours, r#""reason":"no ID""#),
                ] {
                    let (asked, answer) = cancelled(&ours, &batch, from, cancel);
                    assert_eq!(asked, keys(&["a", "b", "c"]), "{from:?} {cancel}");
                    assert!(!answer.contains("isError"), "{answer}");
                }

                // The one tool of this call has begun, so it finishes.
                let key = r#""id":7,"params":{"name":"key","arguments":{"keys":"a"}}"#;
                let (asked, answer) = cancelled(&ours, key, &ours, r#""requestId":7"#);
                assert_eq!(asked, keys(&["a"]));
                assert!(answer.contains("Done. The screen settled."), "{answer}");
                assert!(!answer.contains("isError"), "{answer}");
            }
        }

        /// A host that is asked for a call, and never answers it. It gives the
        /// test its end of the connection.
        fn never_answers(
            asked: &Sender<UnixStream>,
            tool: &Tool,
            client: Client,
        ) -> Result<Carried, String> {
            let Tool::Call(call) = tool else {
                panic!("{tool:?}");
            };
            let (guest, host) = UnixStream::pair().unwrap();
            asked.send(host).unwrap();
            call_host(&mut Answering(guest, client), call)
        }

        /// Reads the call on `host`, a host's end of a connection, and then waits
        /// until the server hangs up on it.
        fn await_hang_up(mut host: UnixStream) {
            // A guard against a hang.
            host.set_read_timeout(Some(IDLE)).unwrap();
            assert!(matches!(
                ToHost::read(&mut host),
                Ok(Some(ToHost::Call(Call::Wait { .. })))
            ));
            assert_eq!(host.read(&mut [0]).unwrap(), 0);
        }

        // spec(Agents calling agents): It no longer waits for a called agent's turn either.
        #[test]
        fn a_2026_07_28_wait_agent_ends_when_its_client_hangs_up_and_frees_its_connection() {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let (asked, hosts) = channel();
            let host: Shared =
                Arc::new(move |tool: &Tool, client: Client| never_answers(&asked, tool, client));
            thread::spawn(move || accept(&listener, CALLING, &host));
            let wait = modern_call("wait_agent", r#"{"run":"ab12cd34"}"#);
            let mut waiting: Vec<_> = (0..CONNECTIONS)
                .map(|_| {
                    let mut client = TcpStream::connect(address).unwrap();
                    client.write_all(wait.as_bytes()).unwrap();
                    (client, hosts.recv_timeout(IDLE).unwrap())
                })
                .collect();
            let mut refused = String::new();
            let mut next = TcpStream::connect(address).unwrap();
            next.read_to_string(&mut refused).unwrap();
            assert!(refused.starts_with("HTTP/1.1 503 "), "{refused}");

            let (client, host) = waiting.pop().unwrap();
            drop(client);
            await_hang_up(host);
            // The connection is free a little after the call ends, so this asks
            // again until the server takes another in its place.
            let ping = post(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
            let ping = ping.replacen("Host:", "Connection: close\r\nHost:", 1);
            let deadline = Instant::now() + IDLE;
            loop {
                let mut next = TcpStream::connect(address).unwrap();
                let mut answer = String::new();
                let _ = next.write_all(ping.as_bytes());
                let _ = next.read_to_string(&mut answer);
                if answer.starts_with("HTTP/1.1 200 ") {
                    break;
                }
                assert!(Instant::now() < deadline, "{answer}");
            }
        }

        #[test]
        fn a_call_of_an_agent_reads_the_host_s_answer_until_its_client_gives_up() {
            let calls = Calls::default();
            let id = mcp::Id::Number(1);
            let under_way = calls.begin("session", &id).unwrap();
            let client = Client(Some(under_way.socket.as_fd()));
            let call = Call::Wait {
                run: "ab12cd34".to_owned(),
            };
            let (guest, mut host) = UnixStream::pair().unwrap();
            let turn = ToGuest::Turn {
                run: "ab12cd34".to_owned(),
                stop: None,
            };
            turn.write(&mut host).unwrap();
            assert_eq!(
                call_host(&mut Answering(guest, client), &call),
                Ok(Carried::Turn {
                    run: "ab12cd34".to_owned(),
                    stop: None,
                    text: String::new(),
                })
            );

            let (asked, hosts) = channel();
            thread::scope(|scope| {
                let waits =
                    scope.spawn(|| never_answers(&asked, &Tool::Call(call.clone()), client));
                let host = hosts.recv_timeout(IDLE).unwrap();
                calls.end("session", &id);
                await_hang_up(host);
                assert!(waits.join().unwrap().is_err());
            });
        }

        #[test]
        fn a_pixel_level_tool_does_nothing_if_its_client_gave_up_before_its_turn() {
            assert_eq!(in_turn(Client(None), || Ok(1)), Ok(1));
            let (ours, socket) = UnixStream::pair().unwrap();
            let client = Client(Some(socket.as_fd()));
            assert_eq!(in_turn(client, || Ok(1)), Ok(1));
            ours.shutdown(Shutdown::Both).unwrap();
            let act = || -> Result<(), String> { panic!("the client gave up") };
            assert_eq!(in_turn(client, act), Err(GAVE_UP.to_owned()));
        }
    }
}
