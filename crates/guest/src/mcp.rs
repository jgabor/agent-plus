//! The guest's built-in MCP server, which SPEC.md's `Agents calling agents`
//! names. In a boot with a desktop, the init serves it on [`PORT`] of the
//! guest's loopback, over MCP's streamable HTTP transport, at [`PATH`]. It
//! gives the pixel-level computer-use tools that SPEC.md's `OS` table names,
//! and carries out each one through the host, as [`carry_out`] says.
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

use crate::linux;
use crate::protocol::{Button, COMPUTER_PORT, Computer, MAX_TEXT, Point, ToGuest, ToHost};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use extensions::json::{self, Value};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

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
/// or text a tool takes, [`MAX_TEXT`] bytes, at six bytes to each one as
/// JSON escapes it, and room for the rest of the message.
pub const MAX_BODY: usize = 64 * 1024;
/// The most connections the server holds at once. It answers one past that
/// with 503, and closes it.
pub const CONNECTIONS: usize = 16;
/// How long a connection may stay quiet, while it is read or written,
/// before it closes.
pub const IDLE: Duration = Duration::from_secs(60);
/// The most header fields a request may have.
const HEADERS: usize = 32;
/// The versions of MCP the server speaks, newest first. A client that asks
/// for another gets the newest.
const VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;

/// What `tools/list` answers: each pixel-level tool in SPEC.md's `OS`
/// table, with its arguments.
const TOOLS: &str = concat!(
    r#"{"tools":["#,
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
    r#""description":"2 for a double click"}},"#,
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
    r#""required":["text"],"additionalProperties":false}}"#,
    r#"]}"#,
);

/// What the host did with a computer-use request it carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Carried {
    /// A screenshot's PNG.
    Png(Vec<u8>),
    /// The tool sent its input, and the screen settled.
    Settled,
    /// The tool sent its input, and the screen was still changing when the
    /// time limit passed.
    Unsettled,
}

/// Carries out a computer-use request, or says why it wasn't.
pub type Host<'a> = &'a dyn Fn(&Computer) -> Result<Carried, String>;

/// Listens on [`PORT`] of the guest's loopback, and serves each connection
/// from a thread of its own, as the module says, with `host` carrying out
/// each tool.
pub fn start(host: fn(&Computer) -> Result<Carried, String>) -> io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, PORT))?;
    thread::spawn(move || accept(&listener, host));
    Ok(())
}

/// One connection the server holds, until it drops.
struct Held(Arc<AtomicUsize>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn accept(listener: &TcpListener, host: fn(&Computer) -> Result<Carried, String>) {
    let open = Arc::new(AtomicUsize::new(0));
    loop {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            // A failure such as too many open files passes, so the server
            // waits a little for it to pass, rather than spin.
            Err(_) => {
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
        // A thread that can't start drops `held` with its closure.
        let _ = thread::Builder::new().spawn(move || {
            let _held = held;
            let timed = (stream.set_read_timeout(Some(IDLE)))
                .and_then(|()| stream.set_write_timeout(Some(IDLE)));
            if timed.is_ok() {
                serve(&mut stream, &host);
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

/// Answers each request on `stream`, as the module says, until the client
/// hangs up, asks to close, or sends a request the server refuses.
pub fn serve(stream: &mut (impl Read + Write), host: Host) {
    let mut held = Vec::new();
    loop {
        let (answer, close) = match read_request(stream, &mut held) {
            Ok(Some(request)) => (respond(&request.body, host), request.close),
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
fn respond(body: &[u8], host: Host) -> Vec<u8> {
    let (status, json) = match answer(body, host) {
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
    /// An error for a message that isn't a request.
    Refused(String),
}

/// The answer to the JSON-RPC message in `body`, or `None` for one that
/// takes none: a notification, or a client's answer.
fn answer(body: &[u8], host: Host) -> Option<Answer> {
    let message = std::str::from_utf8(body).ok().and_then(json::parse);
    let Some(message) = message else {
        let error = error("null", PARSE_ERROR, "the body isn't JSON");
        return Some(Answer::Refused(error));
    };
    let invalid = |id: &str| {
        let error = error(id, INVALID_REQUEST, "the body isn't a JSON-RPC 2.0 message");
        Some(Answer::Refused(error))
    };
    match message.as_object() {
        Some(members) if json::repeated(members).is_none() => {}
        _ => return invalid("null"),
    }
    let id = match message.get("id") {
        None => None,
        Some(Value::String(id)) => Some(json::string(id)),
        Some(Value::Number(id)) if whole(id).is_some() => Some(id.clone()),
        Some(_) => return invalid("null"),
    };
    let named = id.as_deref().unwrap_or("null");
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return invalid(named);
    }
    let method = match message.get("method") {
        Some(Value::String(method)) => method,
        None if id.is_some() && (message.get("result").or(message.get("error"))).is_some() => {
            return None;
        }
        _ => return invalid(named),
    };
    let id = id?;
    let params = match message.get("params") {
        None | Some(Value::Null) => None,
        Some(params @ Value::Object(members)) if json::repeated(members).is_none() => Some(params),
        Some(_) => {
            let error = error(&id, INVALID_PARAMS, "params is an object");
            return Some(Answer::Result(error));
        }
    };
    let result = match method.as_str() {
        "initialize" => Ok(initialize(params)),
        "ping" => Ok("{}".to_owned()),
        "tools/list" => Ok(TOOLS.to_owned()),
        "tools/call" => call(params, host),
        _ => Err((METHOD_NOT_FOUND, format!("no method is named {method:?}"))),
    };
    Some(Answer::Result(match result {
        Ok(result) => format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#),
        Err((code, message)) => error(&id, code, &message),
    }))
}

/// A JSON-RPC error, for the request `id`, as JSON.
fn error(id: &str, code: i32, message: &str) -> String {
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

/// What `tools/call` answers: the tool's result, a tool error, or a
/// JSON-RPC error for a call that names no tool the server has.
fn call(params: Option<&Value>, host: Host) -> Result<String, (i32, String)> {
    let name = params.and_then(|params| params.get("name"));
    let Some(name) = name.and_then(Value::as_str) else {
        return Err((
            INVALID_PARAMS,
            "tools/call needs the tool's name".to_owned(),
        ));
    };
    let arguments = params.and_then(|params| params.get("arguments"));
    let request = match computer(name, arguments) {
        None => return Err((INVALID_PARAMS, format!("no tool is named {name:?}"))),
        Some(Err(reason)) => return Ok(tool_error(&reason)),
        Some(Ok(request)) => request,
    };
    let done = |text: &str| format!(r#"{{"content":[{{"type":"text","text":"{text}"}}]}}"#);
    Ok(match host(&request) {
        Ok(Carried::Png(png)) => format!(
            r#"{{"content":[{{"type":"image","data":"{}","mimeType":"image/png"}}]}}"#,
            STANDARD.encode(png)
        ),
        Ok(Carried::Settled) => done("Done. The screen settled."),
        Ok(Carried::Unsettled) => {
            done("Done. The screen was still changing when the time limit passed.")
        }
        Err(reason) => tool_error(&reason),
    })
}

/// A tool's result that says it failed, and why.
fn tool_error(reason: &str) -> String {
    let reason = json::string(reason);
    format!(r#"{{"content":[{{"type":"text","text":{reason}}}],"isError":true}}"#)
}

/// The request that the tool `name` makes with `arguments`, or why the
/// arguments are wrong, or `None` if no tool has that name.
fn computer(name: &str, arguments: Option<&Value>) -> Option<Result<Computer, String>> {
    let names: &[&str] = match name {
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
            Ok(match name {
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
                _ => Computer::Type(arguments.text("text")?),
            })
        }),
    )
}

/// A point from coordinates that [`Arguments::number`] has kept to a
/// `u16`'s range.
fn point(x: i64, y: i64) -> Point {
    Point {
        x: x as u16,
        y: y as u16,
    }
}

/// A JSON number's text as a whole number, if it is one.
fn whole(number: &str) -> Option<i64> {
    number.parse().ok()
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
            Some(Value::Number(number)) => (whole(number))
                .filter(|number| (min..=max).contains(number))
                .ok_or_else(wrong),
            Some(_) => Err(wrong()),
        }
    }

    /// The text `name`, of at most [`MAX_TEXT`] bytes.
    fn text(&self, name: &str) -> Result<String, String> {
        match self.get(name) {
            None => Err(format!("{} needs {name}", self.tool)),
            Some(Value::String(text)) if text.len() <= MAX_TEXT => Ok(text.clone()),
            Some(Value::String(_)) => Err(format!("{name} is at most {MAX_TEXT} bytes")),
            Some(_) => Err(format!("{name} is text")),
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

/// Asks the host to carry out `request`, on a connection of its own to
/// [`COMPUTER_PORT`], and returns what it did, or its reason for refusing.
/// The host answers a tool that sends input once the screen settles, or
/// once the time limit passes.
pub fn carry_out(request: &Computer) -> Result<Carried, String> {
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
            Ok(Some(ToGuest::Refused(reason))) => {
                return Err(String::from_utf8_lossy(&reason).into_owned());
            }
            _ => return Err("the host ended the request with no answer".to_owned()),
        }
    }
}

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

    /// A host that keeps each request, and refuses a point past 1279 as the
    /// real one does.
    #[derive(Default)]
    struct FakeHost(RefCell<Vec<Computer>>);

    impl FakeHost {
        fn carry_out(&self, request: &Computer) -> Result<Carried, String> {
            self.0.borrow_mut().push(request.clone());
            match request {
                Computer::Screenshot => Ok(Carried::Png(b"\x89PNG".to_vec())),
                Computer::PointerMove(Point { x: 1280.., .. }) => {
                    Err("(1280, 0) is outside the 1280 by 800 screen".to_owned())
                }
                // Text that starts a spinner.
                Computer::Type(text) if text == "spin" => Ok(Carried::Unsettled),
                _ => Ok(Carried::Settled),
            }
        }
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

    /// Serves what a client sends, `step` bytes a read, and returns each
    /// answer's status and body.
    fn exchange_in_steps(sent: &str, step: usize, host: &FakeHost) -> Vec<(u16, String)> {
        let mut connection = Connection {
            sent: io::Cursor::new(sent.as_bytes().to_vec()),
            step,
            answered: Vec::new(),
        };
        serve(&mut connection, &|request| host.carry_out(request));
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

    #[test]
    fn tools_list_names_each_pixel_level_tool_and_its_arguments() {
        let answer = result(&post(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#));
        let tools: Vec<(String, Vec<String>, Vec<String>)> = (answer.get("tools").unwrap())
            .as_array()
            .unwrap()
            .iter()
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
            .collect();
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
            ]
        );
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
        assert_eq!(
            *host.0.borrow(),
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
                "click",
                r#"{"x":1,"y":1,"count":0}"#,
                "count is a whole number from 1 to 3",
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
        ];
        let mut sent: String = (calls.iter().zip(1..))
            .map(|((tool, arguments, _), id)| call(id, tool, arguments))
            .collect();
        sent += &call(
            99,
            "type",
            &format!(r#"{{"text":"{}"}}"#, "a".repeat(MAX_TEXT + 1)),
        );
        let answers = exchange(&sent, &host);
        assert_eq!(*host.0.borrow(), []);
        let mut reasons = calls.map(|(_, _, reason)| reason.to_owned()).to_vec();
        reasons.push(format!("text is at most {MAX_TEXT} bytes"));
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
            error(&call(1, "launch", "{}")),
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

    #[test]
    fn a_message_that_is_not_a_request_gets_400_and_the_connection_goes_on() {
        let refused = [
            ("{", PARSE_ERROR),
            ("\u{ff}", PARSE_ERROR),
            ("[]", INVALID_REQUEST),
            (
                r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
                INVALID_REQUEST,
            ),
            (r#"{"id":1,"method":"ping"}"#, INVALID_REQUEST),
            (
                r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
                INVALID_REQUEST,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
                INVALID_REQUEST,
            ),
            (r#"{"jsonrpc":"2.0","id":1,"method":7}"#, INVALID_REQUEST),
            (r#"{"jsonrpc":"2.0","id":1}"#, INVALID_REQUEST),
            (
                r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#,
                INVALID_REQUEST,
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
