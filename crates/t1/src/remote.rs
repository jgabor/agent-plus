//! An MCP server on your host, which an agent reaches over the network: it
//! speaks MCP's streamable HTTP transport over plain HTTP, on the loopback,
//! and has one tool, `note`.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use extensions::json::{self, Layout, Value};

/// How long a connection may stay quiet before the server drops it.
const QUIET: Duration = Duration::from_secs(60);

/// A server that answers until the test's process ends.
pub struct Remote {
    /// The port it took on your host's loopback.
    pub port: u16,
    heard: Arc<Mutex<Vec<String>>>,
}

impl Remote {
    /// Starts a server on a free port.
    pub fn start() -> Remote {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let heard = Arc::<Mutex<Vec<String>>>::default();
        let hears = Arc::clone(&heard);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let heard = Arc::clone(&hears);
                heard.lock().unwrap().push("connected".to_owned());
                thread::spawn(move || answer(stream, &heard));
            }
        });
        Remote { port, heard }
    }

    /// What reached the server, in order: `connected` for each connection,
    /// and the method of each MCP message.
    pub fn heard(&self) -> Vec<String> {
        self.heard.lock().unwrap().clone()
    }
}

/// Answers the one request on `stream`: a `POST` with the result of its MCP
/// message, and any other with a 405, which says that the server opens no
/// stream of its own.
fn answer(stream: TcpStream, heard: &Mutex<Vec<String>>) -> io::Result<()> {
    stream.set_read_timeout(Some(QUIET))?;
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line)?;
    let mut length = 0;
    let mut header = String::new();
    while stream.read_line(&mut header)? > 0 && header != "\r\n" {
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().map_err(io::Error::other)?;
        }
        header.clear();
    }
    let mut body = String::new();
    (&mut stream).take(length).read_to_string(&mut body)?;
    let (status, body) = match json::parse(&body) {
        Some(message) if line.starts_with("POST ") => {
            let method = message.get("method").and_then(Value::as_str);
            let method = method.unwrap_or_default().to_owned();
            let answer = message.get("id").map(|id| result(&method, id));
            heard.lock().unwrap().push(method);
            match answer {
                Some(answer) => ("200 OK", answer),
                // A notification has no answer.
                None => ("202 Accepted", String::new()),
            }
        }
        _ => ("405 Method Not Allowed", String::new()),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.get_mut().write_all((head + &body).as_bytes())
}

/// The answer to the request `id` for `method`.
fn result(method: &str, id: &Value) -> String {
    let id = json::text(id, Layout::Compact);
    let result = match method {
        "initialize" => {
            r#"{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"remote","version":"1"}}"#
        }
        "tools/list" => {
            r#"{"tools":[{"name":"note","description":"Takes a note.","inputSchema":{"type":"object"}}]}"#
        }
        "tools/call" => r#"{"content":[{"type":"text","text":"noted"}]}"#,
        _ => {
            return format!(
                r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32601,"message":"Method not found"}}}}"#
            );
        }
    };
    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#)
}
