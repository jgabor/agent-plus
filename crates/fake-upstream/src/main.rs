//! A stand-in for a server on your host, which journey step 10 reaches from
//! the guest. It runs on the host, next to `ap`, until it is killed.
//!
//! `fake-upstream <directory>` listens on three ports, writes its
//! certificate authority to `<directory>/ca.pem`, and then prints one line
//! that says where it listens:
//!
//! ```text
//! plain <port> tls <port> address <address> <port>
//! ```
//!
//! - `plain` is plain TCP on your host's loopback.
//! - `tls` is HTTPS on your host's loopback, with a certificate for
//!   `host.ap.internal` that the authority in `ca.pem` signed. A program
//!   whose `SSL_CERT_FILE` names that file trusts it.
//! - `address` is plain TCP on your host's IPv4 address on its route out,
//!   which an IP rule can allow, as it can't allow a loopback address.
//!
//! Plain TCP answers a connection's first line with `upstream:<line>`. When
//! that line asks `address` to `CONNECT` to a host, it stands in for the host
//! instead, as an HTTP proxy that answers the tunnel's HTTPS itself, with a
//! certificate for the host's name from the same authority. So a harness whose
//! API's address nothing in an Agentfile changes still reaches the fake model,
//! through `HTTPS_PROXY`. Only `address` does, because `ap`'s own proxy refuses
//! a `CONNECT` on a connection that a host rule allows.
//! HTTPS answers every request with a 404, except a `POST` to a path that
//! ends in `/responses`, `/v1/messages`, `:streamGenerateContent`, or
//! `:generateContent`, which it answers as a fake model, and a `GET` of
//! `/v1/mcp_servers`, which it answers with the text of
//! `<directory>/connectors` when that file exists, as Anthropic's API lists
//! the connectors of a claude.ai account.
//! The model's tool runs [`COMMAND`], or the text of `<directory>/command`
//! when that file exists as the request arrives.
//!
//! At `:streamGenerateContent` and `:generateContent`, it answers as a model
//! on Google's Gemini API: a call of Antigravity's `run_command` tool (or the
//! raw `functionCall` JSON in `<directory>/tool` when that file exists) while
//! the request offers tools and holds no `functionResponse`, and then a
//! message. It streams as server-sent events for `:streamGenerateContent`, and
//! sends JSON whole for `:generateContent`.
//!
//! At `/responses`, it answers as a model on OpenAI's Responses API: a call
//! of Codex's code-mode `exec` tool while the request holds no tool's
//! output, and then a message, or the message alone when the tool offers no
//! `exec_command`. When `<directory>/escalate` exists, the call asks to run
//! the command outside Codex's sandbox, with the file's text as the reason.
//! When `<directory>/spawn` exists, the model starts a
//! subagent instead: a call of `spawn_agent` with the file's text as its
//! arguments, then, if the subagent started, a call of `wait_agent`, and
//! then a message. It answers a subagent's request, which Codex marks with
//! `x-openai-subagent`, with a message. It refuses a WebSocket there, so Codex
//! asks over HTTPS. The token counts it reports differ from each other.
//!
//! At `/v1/messages`, it answers as a model on Anthropic's Messages API: a
//! call of Claude Code's `Bash` tool while the latest turn holds no tool's
//! result, and then a message. Multi-turn sessions evaluate directives and
//! tool results from the latest user turn only. When `<directory>/unauthorized`
//! exists, it answers with `401 Unauthorized` and Anthropic's
//! `authentication_error`. When a line of the prompt's text blocks starts
//! with `calls: `, the rest of that line is a JSON array of the calls it makes
//! instead, all at once, each with the `name` and the `input` of a tool. So a
//! subagent makes the calls that its own prompt names. With `calls once
//! offered: ` in its place, it first runs `sleep 1` in OpenCode's `shell` tool
//! until a request offers each of those tools. A line starting with
//! `thinking: ` adds a `thinking` block before the final message, and a line
//! starting with `stop: ` sets the final message's `stop_reason`. It streams
//! the answer as server-sent events when the request asks for a stream, and
//! sends it whole when it doesn't.
//!
//! Each line it gets, and each request's target, is noted in
//! `<directory>/seen` as one line, `plain <line>`, `address <line>`, or
//! `tls <target>`, so a check can tell what reached it. Each HTTPS request,
//! its head and body as they arrived, is also kept whole in
//! `<directory>/requests/<n>`, numbered from 1 in the order each one
//! finished arriving.

#![forbid(unsafe_code)]

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, UdpSocket};
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

use ap::network::Authority;
use extensions::json::{self, Layout, Value};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

/// The name the guest reaches your host by.
const HOST: &str = "host.ap.internal";
/// How long a connection may stay quiet before the upstream drops it.
const QUIET: Duration = Duration::from_secs(60);

/// The command the fake model's tool runs, unless `<directory>/command`
/// names another. It writes `tool-ran` in the harness's working directory.
const COMMAND: &str = "echo the tool ran > tool-ran";

/// Where each line that reached the upstream is noted.
type Seen = Arc<Mutex<File>>;

/// Where each HTTPS request is kept whole, how many came so far, the file
/// that can name the command the fake model's tool runs, the file that can
/// hold a raw Gemini `functionCall` JSON, the file that can say why it runs
/// outside the sandbox, the file that can hold the arguments it starts a
/// subagent with, and the file that can list a claude.ai account's connectors.
struct Requests {
    directory: PathBuf,
    count: AtomicUsize,
    command: PathBuf,
    tool: PathBuf,
    escalate: PathBuf,
    spawn: PathBuf,
    unauthorized: PathBuf,
    connectors: PathBuf,
}

impl Requests {
    fn keep(&self, request: &[u8]) -> io::Result<()> {
        let number = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        fs::write(self.directory.join(number.to_string()), request)
    }

    /// The command the fake model's tool runs now.
    fn command(&self) -> io::Result<String> {
        Ok(read(&self.command)?.unwrap_or_else(|| COMMAND.to_owned()))
    }
}

/// The APIs the fake model answers on.
enum Api {
    /// OpenAI's Responses API, which Codex calls.
    Responses,
    /// Anthropic's Messages API, which Claude Code calls.
    Messages,
    /// Google's Gemini API, which Antigravity calls.
    Gemini { stream: bool },
}

fn main() -> ExitCode {
    let mut arguments = env::args_os().skip(1);
    let (Some(directory), None) = (arguments.next(), arguments.next()) else {
        eprintln!("usage: fake-upstream <directory>");
        return ExitCode::from(2);
    };
    match serve(Path::new(&directory)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("fake-upstream: {error}");
            ExitCode::FAILURE
        }
    }
}

fn serve(directory: &Path) -> io::Result<()> {
    let seen: Seen = Arc::new(Mutex::new(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join("seen"))?,
    ));
    let now = SystemTime::now();
    let authority = Authority::generate(now)?;
    let config = tls_config(&authority, HOST)?;
    fs::write(directory.join("ca.pem"), authority.certificate_pem())?;
    let requests = Arc::new(Requests {
        directory: directory.join("requests"),
        count: AtomicUsize::new(0),
        command: directory.join("command"),
        tool: directory.join("tool"),
        escalate: directory.join("escalate"),
        spawn: directory.join("spawn"),
        unauthorized: directory.join("unauthorized"),
        connectors: directory.join("connectors"),
    });
    fs::create_dir_all(&requests.directory)?;

    let plain = TcpListener::bind("127.0.0.1:0")?;
    let tls = TcpListener::bind("127.0.0.1:0")?;
    let address = TcpListener::bind((outward_address()?, 0))?;
    let at = |listener: &TcpListener| listener.local_addr().map(|a| a.port());
    let outward = address.local_addr()?;
    let mut stdout = io::stdout();
    writeln!(
        stdout,
        "plain {} tls {} address {} {}",
        at(&plain)?,
        at(&tls)?,
        outward.ip(),
        outward.port()
    )?;
    stdout.flush()?;

    let kept = Arc::clone(&requests);
    accept(tls, &seen, move |stream, seen| {
        https(stream, Arc::clone(&config), seen, &kept)
    });
    accept(address, &seen, move |stream, seen| {
        let (reader, line) = first_line(stream, "address", seen)?;
        match line.strip_prefix("CONNECT ") {
            Some(target) => tunnel(reader, target, &authority, seen, &requests),
            None => echo(reader, &line),
        }
    });
    let seen = Arc::clone(&seen);
    for stream in plain.incoming() {
        let seen = Arc::clone(&seen);
        thread::spawn(move || {
            let (reader, line) = first_line(stream?, "plain", &seen)?;
            echo(reader, &line)
        });
    }
    Ok(())
}

/// What a server for `name` answers TLS with: a certificate that `authority`
/// signs.
fn tls_config(authority: &Authority, name: &str) -> io::Result<Arc<ServerConfig>> {
    let leaf = authority.issue(name, SystemTime::now())?;
    let provider = Arc::new(rustls_graviola::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(vec![leaf.certificate], leaf.key)
        .map_err(io::Error::other)?;
    Ok(Arc::new(config))
}

/// Serves each connection to `listener` with `serve`, on a thread of its
/// own.
fn accept<F>(listener: TcpListener, seen: &Seen, serve: F)
where
    F: Fn(TcpStream, &Seen) -> io::Result<()> + Send + Sync + 'static,
{
    let seen = Arc::clone(seen);
    let serve = Arc::new(serve);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (seen, serve) = (Arc::clone(&seen), Arc::clone(&serve));
            thread::spawn(move || serve(stream, &seen));
        }
    });
}

/// Notes `line` as one line of `seen`.
fn note(seen: &Seen, line: &str) {
    let mut file = seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let _ = file.write_all(format!("{line}\n").as_bytes());
}

/// The connection, and its first line, which it notes after `label`.
fn first_line(
    stream: TcpStream,
    label: &str,
    seen: &Seen,
) -> io::Result<(BufReader<TcpStream>, String)> {
    stream.set_read_timeout(Some(QUIET))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    line.truncate(line.trim_end().len());
    note(seen, &format!("{label} {line}"));
    Ok((reader, line))
}

/// Answers the connection's first line, then reads it to its end.
fn echo(mut reader: BufReader<TcpStream>, line: &str) -> io::Result<()> {
    (reader.get_mut()).write_all(format!("upstream:{line}\n").as_bytes())?;
    io::copy(&mut reader, &mut io::sink())?;
    Ok(())
}

/// Opens the tunnel that a client asked for with `CONNECT <target>`, and
/// answers HTTPS in it as the target's host. The client sends nothing after
/// its request's head until the tunnel is open.
fn tunnel(
    mut reader: BufReader<TcpStream>,
    target: &str,
    authority: &Authority,
    seen: &Seen,
    requests: &Requests,
) -> io::Result<()> {
    let mut header = String::new();
    while reader.read_line(&mut header)? > 0 && header != "\r\n" {
        header.clear();
    }
    let host = target.split(':').next().unwrap_or_default();
    let config = tls_config(authority, host)?;
    let mut stream = reader.into_inner();
    stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n")?;
    https(stream, config, seen, requests)
}

/// Answers each HTTPS request on the connection, and keeps it.
fn https(
    stream: TcpStream,
    config: Arc<ServerConfig>,
    seen: &Seen,
    requests: &Requests,
) -> io::Result<()> {
    stream.set_read_timeout(Some(QUIET))?;
    let server = ServerConnection::new(config).map_err(io::Error::other)?;
    let mut stream = BufReader::new(StreamOwned::new(server, stream));
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let target = line.split(' ').nth(1).unwrap_or_default();
        note(seen, &format!("tls {target}"));
        let path = target.split('?').next().unwrap_or_default();
        let websocket = line.starts_with("GET ") && path.ends_with("/responses");
        let connectors = line.starts_with("GET ") && path == "/v1/mcp_servers";
        let api = match line.starts_with("POST ") {
            true if path.ends_with("/responses") => Some(Api::Responses),
            true if path.ends_with("/v1/messages") => Some(Api::Messages),
            true if path.ends_with(":streamGenerateContent") => Some(Api::Gemini { stream: true }),
            true if path.ends_with(":generateContent") => Some(Api::Gemini { stream: false }),
            _ => None,
        };
        let mut request = line.into_bytes();
        let mut length = 0;
        let mut subagent = false;
        let mut header = String::new();
        while stream.read_line(&mut header)? > 0 {
            request.extend_from_slice(header.as_bytes());
            if header == "\r\n" {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().map_err(io::Error::other)?;
            }
            if let Some((name, _)) = header.split_once(':') {
                subagent |= name.eq_ignore_ascii_case("x-openai-subagent");
            }
            header.clear();
        }
        let start = request.len();
        (&mut stream).take(length).read_to_end(&mut request)?;
        requests.keep(&request)?;
        let body = &request[start..];
        let answer = match api {
            Some(Api::Responses) => {
                let item = match (subagent, read(&requests.spawn)?) {
                    (true, _) => MESSAGE.to_owned(),
                    (false, Some(arguments)) => spawn_item(body, &arguments),
                    (false, None) => {
                        let escalate = read(&requests.escalate)?;
                        exec_item(body, &requests.command()?, escalate.as_deref())
                    }
                };
                model_answer(&item)
            }
            Some(Api::Messages) => match requests.unauthorized.exists() {
                true => unauthorized(),
                false => messages_answer(body, &requests.command()?),
            },
            Some(Api::Gemini { stream }) => {
                let tool = read(&requests.tool)?;
                gemini_answer(body, &requests.command()?, tool.as_deref(), stream)
            }
            // The status at which Codex 0.171.0 falls back to HTTPS at once.
            None if websocket => {
                b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\n\r\n".to_vec()
            }
            None => match read(&requests.connectors)?.filter(|_| connectors) {
                Some(listed) => ok("application/json", &listed),
                None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
            },
        };
        stream.get_mut().write_all(&answer)?;
    }
}

/// The fake model's last answer on the Responses API, a message.
const MESSAGE: &str = r#"{"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done","annotations":[]}]}"#;

/// The text of the file at `path`, or `None` when it doesn't exist.
fn read(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        text => text.map(Some),
    }
}

/// How many outputs of a tool's call a request's body holds.
fn outputs(body: &[u8]) -> usize {
    let output = b"_call_output\"";
    (body.windows(output.len()))
        .filter(|window| window == output)
        .count()
}

/// The fake model's answer to a request with this body: a call of Codex's
/// code-mode `exec` tool that runs `command` with `exec_command`, until the
/// body holds the output of a tool's call, and then a message. A request
/// whose `exec` offers no `exec_command` gets the message at once. One is
/// the request in which an interactive Codex 0.171.0 asks for a title for
/// its session. With `escalate`, the call asks to run the command outside
/// the sandbox, for that reason, as `exec_command`'s `sandbox_permissions`
/// and `justification` do. Each text is a JSON string in the call's
/// JavaScript, which reads it as one of its own.
fn exec_item(body: &[u8], command: &str, escalate: Option<&str>) -> String {
    let offered = String::from_utf8_lossy(body).contains("declare const tools: { exec_command(");
    let escalate = escalate.map_or(String::new(), |reason| {
        format!(
            r#", sandbox_permissions: "require_escalated", justification: {}"#,
            json::string(reason)
        )
    });
    match (outputs(body), offered) {
        (0, true) => format!(
            r#"{{"type":"custom_tool_call","id":"ctc_1","call_id":"call_1","namespace":"functions","name":"exec","status":"completed","input":{}}}"#,
            json::string(&format!(
                "text(JSON.stringify(await tools.exec_command({{cmd: {}{escalate}}})));",
                json::string(command)
            ))
        ),
        _ => MESSAGE.to_owned(),
    }
}

/// The fake model's answer to a request with this body when it starts a
/// subagent: a call of `spawn_agent` with `arguments`, then, once its output
/// is an object, which says the subagent started, a call of `wait_agent`,
/// which ends once the subagent does, and then a message. Codex offers both
/// tools in a namespace that depends on the model, so each call names the
/// namespace whose tools hold `spawn_agent`'s definition in the body: the
/// nearest one before it, which is where Codex 0.171.0 puts it. Without
/// one, the call names no namespace.
fn spawn_item(body: &[u8], arguments: &str) -> String {
    let body = String::from_utf8_lossy(body);
    let started = body.contains(r#""call_id":"call_spawn_agent","output":"{"#);
    let (name, arguments) = match (outputs(body.as_bytes()), started) {
        (0, _) => ("spawn_agent", arguments),
        (1, true) => ("wait_agent", r#"{"timeout_ms":300000}"#),
        _ => return MESSAGE.to_owned(),
    };
    let namespace = "\"type\":\"namespace\",\"name\":";
    let offered = (body.find(r#""type":"function","name":"spawn_agent""#)).unwrap_or(0);
    let namespace = (body[..offered].rfind(namespace))
        .and_then(|at| body[at + namespace.len()..].split(',').next())
        .map_or(String::new(), |name| format!(r#""namespace":{name},"#));
    format!(
        r#"{{"type":"function_call","id":"fc_1","call_id":"call_{name}",{namespace}"name":"{name}","status":"completed","arguments":{}}}"#,
        json::string(arguments)
    )
}

/// The fake model's answer with `item`, as a stream of server-sent events.
fn model_answer(item: &str) -> Vec<u8> {
    let usage = r#"{"input_tokens":17,"output_tokens":11,"total_tokens":28,"input_tokens_details":{"cached_tokens":5,"cache_write_tokens":3},"output_tokens_details":{"reasoning_tokens":2}}"#;
    let events = [
        (
            "response.created",
            r#"{"type":"response.created","response":{"id":"resp_1"}}"#.to_string(),
        ),
        (
            "response.output_item.done",
            format!(r#"{{"type":"response.output_item.done","output_index":0,"item":{item}}}"#),
        ),
        (
            "response.completed",
            format!(
                r#"{{"type":"response.completed","response":{{"id":"resp_1","object":"response","status":"completed","output":[{item}],"usage":{usage}}}}}"#
            ),
        ),
    ];
    event_stream(&events)
}

/// The text of the fake model's last answer on the Messages and Gemini APIs.
const TEXT: &str = "done";

/// What a line of a prompt starts with when it names the calls that the fake
/// model on the Messages API makes.
const CALLS: &str = "calls: ";

/// What it starts with instead when the model makes the calls only once it is
/// offered each tool, because OpenCode offers an MCP server's tools in the first
/// request after the server has started.
const CALLS_ONCE_OFFERED: &str = "calls once offered: ";

/// How many calls the fake model may make before it stops waiting for a tool.
/// Each waits for a second, and T2 stops a run after 600, so a run whose tool
/// never appears can end on its own first.
const PATIENCE: usize = 300;

/// What a line of a prompt starts with when the fake model on the Messages API
/// adds a `thinking` block before its final text message.
const THINKING: &str = "thinking: ";

/// What a line of a prompt starts with when the fake model on the Messages API
/// ends its final text message with that `stop_reason`.
const STOP_REASON: &str = "stop: ";

/// OpenCode's automatic retry prompt after a `max_tokens` (`length`) response,
/// which continues the current turn instead of starting a new one.
const LENGTH_RETRY: &str = "Your last response hit the output token limit";

/// Text segments carried by a `user` message, whether its `content` is a plain
/// string or an array of content blocks.
fn user_texts(message: &Value) -> Vec<&str> {
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return Vec::new();
    }
    match message.get("content") {
        Some(content) => match content.as_str() {
            Some(text) => vec![text],
            None => content
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|block| block.get("text")?.as_str())
                .collect(),
        },
        None => Vec::new(),
    }
}

/// The first line in any user text block of `messages` that starts with
/// `prefix`, without that prefix.
fn directive<'a>(messages: &'a [Value], prefix: &str) -> Option<&'a str> {
    messages
        .iter()
        .flat_map(user_texts)
        .flat_map(str::lines)
        .find_map(|line| line.strip_prefix(prefix))
}

/// The calls that the first of `messages` to name any asks for, after
/// `prefix`, each as a tool's name and its input.
fn named_calls(messages: &[Value], prefix: &str) -> Option<Vec<(String, String)>> {
    let calls = json::parse(directive(messages, prefix)?)?;
    (calls.as_array()?.iter())
        .map(|call| {
            let name = call.get("name")?.as_str()?.to_owned();
            Some((name, json::text(call.get("input")?, Layout::Compact)))
        })
        .collect()
}

/// The fake model's answer on Anthropic's Messages API to a request with
/// this body: the calls that its prompt names, from [`named_calls`], or a call
/// of Claude Code's `Bash` tool that runs `command`, until the body holds a
/// tool's result, and then a message. With [`CALLS_ONCE_OFFERED`], it waits for
/// the tools first. A request that names calls and offers no tool, as OpenCode's
/// for a session's title, gets the message at once. It is a stream of
/// server-sent events when the body asks for one, and whole otherwise.
fn messages_answer(body: &[u8], command: &str) -> Vec<u8> {
    let request = std::str::from_utf8(body).ok().and_then(json::parse);
    let member = |name| request.as_ref().and_then(|request| request.get(name));
    let array = |name| member(name).and_then(Value::as_array).unwrap_or_default();
    let messages = array("messages");
    let text = |value: &Value, name| Some(value.get(name)?.as_str()?.to_owned());
    fn blocks_of(slice: &[Value]) -> Vec<&Value> {
        slice
            .iter()
            .filter_map(|message| message.get("content")?.as_array())
            .flatten()
            .collect()
    }
    let all_blocks = blocks_of(messages);
    let total_called = all_blocks
        .iter()
        .filter(|block| text(block, "type").as_deref() == Some("tool_use"))
        .count();
    // Slice to the latest turn so multi-turn sessions evaluate each prompt
    // independently of earlier turns' directives and tool results.
    let turn_start = messages
        .iter()
        .rposition(|message| {
            let texts = user_texts(message);
            let has_tool_result = message
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|b| text(b, "type").as_deref() == Some("tool_result"))
                });
            !has_tool_result && texts.iter().any(|t| !t.starts_with(LENGTH_RETRY))
        })
        .unwrap_or(0);
    let turn = &messages[turn_start..];
    let blocks = blocks_of(turn);
    let result = (blocks.iter()).any(|block| text(block, "type").as_deref() == Some("tool_result"));
    // The names of the tools that the model called in this turn, and of those
    // it is offered.
    let called: Vec<String> = (blocks.iter())
        .filter(|block| text(block, "type").as_deref() == Some("tool_use"))
        .filter_map(|block| text(block, "name"))
        .collect();
    let offered: Vec<String> = (array("tools").iter())
        .filter_map(|tool| text(tool, "name"))
        .collect();
    let shell = |tool: &str, command| {
        let input = format!(r#"{{"command":{}}}"#, json::string(command));
        vec![(tool.to_owned(), input)]
    };
    let awaited = named_calls(turn, CALLS_ONCE_OFFERED);
    let named = named_calls(turn, CALLS);
    let thinking = (!offered.is_empty())
        .then(|| directive(turn, THINKING))
        .flatten();
    let custom_stop = (!offered.is_empty())
        .then(|| directive(turn, STOP_REASON))
        .flatten();
    let calls = match (awaited, named) {
        (Some(_), _) | (_, Some(_)) if offered.is_empty() => Vec::new(),
        (Some(calls), _) => {
            let each_in = |names: &[String]| calls.iter().all(|(name, _)| names.contains(name));
            if each_in(&called) || called.len() >= PATIENCE {
                Vec::new()
            } else if each_in(&offered) {
                calls
            } else {
                shell("shell", "sleep 1")
            }
        }
        _ if result => Vec::new(),
        (None, Some(calls)) => calls,
        (None, None) if thinking.is_some() || custom_stop.is_some() => Vec::new(),
        (None, None) => shell("Bash", command),
    };
    let stop = match calls.is_empty() {
        true => custom_stop.unwrap_or("end_turn"),
        false => "tool_use",
    };
    // Each content block whole, as it starts in a stream, and the one delta
    // that completes it there.
    let mut blocks: Vec<[String; 3]> = (calls.iter().zip(total_called + 1..))
        .map(|((name, input), number)| {
            let name = json::string(name);
            let tool = format!(r#""type":"tool_use","id":"toolu_{number}","name":{name}"#);
            [
                format!(r#"{{{tool},"input":{input}}}"#),
                format!(r#"{{{tool},"input":{{}}}}"#),
                format!(
                    r#"{{"type":"input_json_delta","partial_json":{}}}"#,
                    json::string(input)
                ),
            ]
        })
        .collect();
    if blocks.is_empty() {
        if let Some(thought) = thinking {
            let thought = json::string(thought);
            blocks.push([
                format!(r#"{{"type":"thinking","thinking":{thought}}}"#),
                r#"{"type":"thinking","thinking":""}"#.to_owned(),
                format!(r#"{{"type":"thinking_delta","thinking":{thought}}}"#),
            ]);
        }
        let text = json::string(TEXT);
        blocks.push([
            format!(r#"{{"type":"text","text":{text}}}"#),
            r#"{"type":"text","text":""}"#.to_owned(),
            format!(r#"{{"type":"text_delta","text":{text}}}"#),
        ]);
    }
    // The real API never gives two messages one ID. Claude Code merges those
    // that share one, which moves a later prompt into an earlier turn.
    let id = 1
        + (messages.iter())
            .filter(|message| text(message, "role").as_deref() == Some("assistant"))
            .count();
    let message = |content: &str, stop: &str, output: u64| {
        format!(
            r#"{{"id":"msg_{id}","type":"message","role":"assistant","model":"fake","content":[{content}],"stop_reason":{stop},"stop_sequence":null,"usage":{{"input_tokens":1,"output_tokens":{output}}}}}"#
        )
    };
    if member("stream") != Some(&Value::Bool(true)) {
        let whole: Vec<&str> = blocks.iter().map(|[whole, ..]| whole.as_str()).collect();
        return ok(
            "application/json",
            &message(&whole.join(","), &format!(r#""{stop}""#), 3),
        );
    }
    // As the real API does, the stream opens with a count of 1, and only its
    // `message_delta` has what the whole answer took.
    let message = message("", "null", 1);
    let mut events = vec![(
        "message_start",
        format!(r#"{{"type":"message_start","message":{message}}}"#),
    )];
    for (index, [_, start, delta]) in blocks.iter().enumerate() {
        let at = format!(r#""index":{index}"#);
        events.extend([
            (
                "content_block_start",
                format!(r#"{{"type":"content_block_start",{at},"content_block":{start}}}"#),
            ),
            (
                "content_block_delta",
                format!(r#"{{"type":"content_block_delta",{at},"delta":{delta}}}"#),
            ),
            (
                "content_block_stop",
                format!(r#"{{"type":"content_block_stop",{at}}}"#),
            ),
        ]);
    }
    events.extend([
        (
            "message_delta",
            format!(
                r#"{{"type":"message_delta","delta":{{"stop_reason":"{stop}","stop_sequence":null}},"usage":{{"output_tokens":3}}}}"#
            ),
        ),
        ("message_stop", r#"{"type":"message_stop"}"#.to_owned()),
    ]);
    event_stream(&events)
}

/// The fake model's answer on Google's Gemini API to a request with this body:
/// a call of Antigravity's `run_command` tool that runs `command` (or the raw
/// `functionCall` JSON in `tool` when present), while the request offers tools
/// and holds no `functionResponse`, and then the text [`TEXT`]. Streams as
/// server-sent events when `stream` is true, and sends JSON whole otherwise.
fn gemini_answer(body: &[u8], command: &str, tool: Option<&str>, stream: bool) -> Vec<u8> {
    let request = std::str::from_utf8(body).ok().and_then(json::parse);
    let member = |name| request.as_ref().and_then(|request| request.get(name));
    let contents = member("contents")
        .and_then(Value::as_array)
        .unwrap_or_default();
    let offered = member("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty());
    let result = (contents.iter())
        .filter_map(|content| content.get("parts")?.as_array())
        .flatten()
        .any(|part| part.get("functionResponse").is_some());
    let part = match (result, offered) {
        (false, true) => {
            let call = match tool {
                Some(tool) => tool.trim().to_owned(),
                None => format!(
                    r#"{{"name":"run_command","args":{{"CommandLine":{},"WaitMsBeforeAsync":5000,"toolSummary":"Run command"}}}}"#,
                    json::string(command)
                ),
            };
            format!(r#"{{"functionCall":{call}}}"#)
        }
        _ => format!(r#"{{"text":{}}}"#, json::string(TEXT)),
    };
    let chunk = format!(
        r#"{{"candidates":[{{"content":{{"role":"model","parts":[{part}]}},"finishReason":"STOP"}}],"usageMetadata":{{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}}}}"#
    );
    match stream {
        true => ok("text/event-stream", &format!("data: {chunk}\n\n")),
        false => ok("application/json", &chunk),
    }
}

/// An answer that streams `events`, each a name and its data, as
/// server-sent events.
fn event_stream(events: &[(&str, String)]) -> Vec<u8> {
    let mut body = String::new();
    for (event, data) in events {
        body.push_str(&format!("event: {event}\ndata: {data}\n\n"));
    }
    ok("text/event-stream", &body)
}

/// An answer of `200 OK` with `body`, whose media type is `kind`.
fn ok(kind: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// An answer of `401 Unauthorized` with Anthropic's `authentication_error`.
fn unauthorized() -> Vec<u8> {
    let body =
        r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
    format!(
        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// This host's IPv4 address on its route out, which isn't a loopback
/// address. Connecting a UDP socket sends nothing.
fn outward_address() -> io::Result<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect("192.0.2.1:9")?;
    match socket.local_addr()?.ip() {
        address @ IpAddr::V4(_) => Ok(address),
        address => Err(io::Error::other(format!(
            "the route out has no IPv4 address, only {address}"
        ))),
    }
}
