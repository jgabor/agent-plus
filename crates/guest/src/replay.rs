//! Replays a finished headless or interactive run of an ACP-capable harness
//! through the harness's ACP server (`session/list` and `session/load`) offline,
//! turning replayed `user_message_chunk` updates into `session/prompt` turn
//! boundaries for the host's run transcript.
//!
//! Each replay pass runs inside a bounded time limit ([`TIMEOUT`]) so a
//! stalled or crashing ACP server can never hang a run's exit. On `--resume`,
//! [`baseline`] runs before the harness starts to count the turns already in
//! the session, and [`run`] skips that many turns after the harness exits so
//! the transcript holds only newly added turns.

use crate::linux;
use crate::session::Lines;
use acp::{
    Answer, ConfigOption, Content, Envelope, Error, Id, LoadSession, MAX_MESSAGE, Message, Method,
    Notification, Refusal, Request, SessionUpdate, StopReason, TranscriptMeta, VERSION, Value,
};
use extensions::json;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// How long one replay pass (`initialize` through `session/load`) may run
/// before the guest stops the ACP server and finishes cleanly.
pub const TIMEOUT: Duration = Duration::from_secs(15);

/// How long to wait for the ACP server to exit cleanly after closing its
/// standard input before signaling its process group.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(200);

/// Maximum buffered bytes of replayed transcript messages in guest memory.
const MAX_REPLAY_BYTES: usize = 64 << 20;

/// Read chunk size from the ACP server's standard output.
const READ_CHUNK: usize = 64 << 10;

/// Options that steer one ACP replay pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Working directory passed to `session/list` and `session/load`.
    pub cwd: String,
    /// Optional ACP authentication method ID to use in `authenticate`.
    pub auth_method: Option<String>,
    /// Whether to attach `ap/model` from `session/load`'s `configOptions`
    /// `model`-category entry to each emitted turn's answer.
    pub read_model: bool,
    /// Specific session ID to load (e.g. from `--resume`), or `None` to pick
    /// the newest non-child session from `session/list`.
    pub target_session: Option<String>,
    /// Number of initial turns to skip (pre-run baseline on `--resume`).
    pub skip_turns: usize,
}

/// The outcome of one ACP replay pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The session ID that was loaded, if any session was found and loaded.
    pub session_id: Option<String>,
    /// Total number of turns present in the loaded session (before skipping).
    pub total_turns: usize,
    /// Emitted ACP JSON-RPC messages (each without trailing newline) for the
    /// kept turns, ready to stream as `ToHost::Acp`.
    pub messages: Vec<Vec<u8>>,
    /// Whether the replay completed cleanly (as opposed to timing out, exiting
    /// early, or failing with an ACP error).
    pub completed: bool,
}

impl Outcome {
    fn failed() -> Self {
        Outcome {
            session_id: None,
            total_turns: 0,
            messages: Vec::new(),
            completed: false,
        }
    }
}

/// Captures the pre-run baseline `(session_id, total_turns)` before a resumed
/// run starts, running `command` with `options` within `timeout`. Returns
/// `None` if no baseline could be established.
pub fn baseline(command: Command, options: &Options, timeout: Duration) -> Option<(String, usize)> {
    let mut base = options.clone();
    base.read_model = false;
    base.skip_turns = usize::MAX;
    let outcome = run(command, &base, timeout);
    if !outcome.completed {
        return None;
    }
    Some((outcome.session_id?, outcome.total_turns))
}

/// Runs `command` (the harness's ACP server) offline within `timeout`,
/// authenticates when configured, lists and loads the session, converts
/// `user_message_chunk` updates into `session/prompt` turns, and returns the
/// emitted ACP messages.
pub fn run(mut command: Command, options: &Options, timeout: Duration) -> Outcome {
    command
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, status) = match linux::spawn(&mut command) {
        Ok(spawned) => spawned,
        Err(_) => return Outcome::failed(),
    };
    let pid = child.id();
    let Some(mut stdout) = child.stdout.take() else {
        let _ = linux::kill_group(pid, true);
        let _ = status.recv_timeout(SHUTDOWN_GRACE);
        return Outcome::failed();
    };
    let writer = spawn_writer(child.stdin.take());
    let (mut replayer, initial) = Replayer::new(options.clone());
    for line in initial {
        let _ = writer.send(Some(line));
    }

    let deadline = Instant::now() + timeout;
    let mut buf = vec![0u8; READ_CHUNK];
    while !replayer.is_finished() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let wait_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        match linux::readable_within(stdout.as_fd(), wait_ms) {
            Ok(false) => break,
            Ok(true) => match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(count) => {
                    for line in replayer.feed(&buf[..count]) {
                        let _ = writer.send(Some(line));
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            },
            Err(_) => break,
        }
    }

    // Close stdin and stop the ACP server's process group cleanly.
    drop(writer);
    drop(stdout);
    if replayer.is_completed() {
        if status.recv_timeout(SHUTDOWN_GRACE).is_err() {
            let _ = linux::kill_group(pid, false);
            if status.recv_timeout(Duration::from_millis(100)).is_err() {
                let _ = linux::kill_group(pid, true);
                let _ = status.recv_timeout(SHUTDOWN_GRACE);
            }
        }
    } else if status.try_recv().is_err() {
        let _ = linux::kill_group(pid, true);
        let _ = status.recv_timeout(SHUTDOWN_GRACE);
    }

    replayer.into_outcome()
}

/// Writes outgoing lines to the ACP server on a dedicated thread so a stalled
/// server that stops reading stdin can never block the replay loop.
fn spawn_writer(stdin: Option<ChildStdin>) -> Sender<Option<Vec<u8>>> {
    let (tx, rx) = mpsc::channel::<Option<Vec<u8>>>();
    thread::spawn(move || {
        let Some(mut stdin) = stdin else {
            return;
        };
        while let Ok(Some(line)) = rx.recv() {
            if stdin.write_all(&line).is_err() || stdin.flush().is_err() {
                return;
            }
        }
    });
    tx
}

/// Buffered turn accumulated from replayed `session/update` notifications.
struct Turn {
    prompt: Vec<Content>,
    updates: Vec<Vec<u8>>,
    /// True once any non-user update has been attached to this turn, so a
    /// subsequent `user_message_chunk` begins the next turn.
    has_updates: bool,
}

/// Pure ACP replay state machine: takes bytes from the ACP server's stdout
/// and returns lines to send to its stdin until finished.
struct Replayer {
    options: Options,
    stage: Stage,
    next_id: i64,
    authenticated: bool,
    terminal_auth: Vec<String>,
    lines: Lines,
    preamble: Vec<Vec<u8>>,
    turns: Vec<Turn>,
    buffered_bytes: usize,
    overflowed: bool,
}

enum Stage {
    Initializing { id: i64 },
    Authenticating { id: i64 },
    Listing { id: i64 },
    Loading { id: i64, session_id: String },
    Done(Outcome),
    Failed,
}

impl Replayer {
    fn new(options: Options) -> (Self, Vec<Vec<u8>>) {
        let mut replayer = Replayer {
            options,
            stage: Stage::Failed,
            next_id: 0,
            authenticated: false,
            terminal_auth: Vec::new(),
            lines: Lines::new(),
            preamble: Vec::new(),
            turns: Vec::new(),
            buffered_bytes: 0,
            overflowed: false,
        };
        let id = replayer.alloc_id();
        replayer.stage = Stage::Initializing { id };
        let request = Message::Request {
            id: Id::Number(id),
            request: Request::Initialize {
                protocol_version: VERSION,
            },
        };
        let initial = encode_line(&request).into_iter().collect();
        (replayer, initial)
    }

    fn alloc_id(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn is_finished(&self) -> bool {
        matches!(self.stage, Stage::Done(_) | Stage::Failed)
    }

    fn is_completed(&self) -> bool {
        matches!(self.stage, Stage::Done(_))
    }

    fn into_outcome(self) -> Outcome {
        match self.stage {
            Stage::Done(outcome) => outcome,
            _ => Outcome::failed(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let lines = self.lines.split(bytes);
        let mut out = Vec::new();
        for line in lines {
            if self.is_finished() {
                break;
            }
            out.extend(self.handle_line(&line));
        }
        out
    }

    fn handle_line(&mut self, line: &[u8]) -> Vec<Vec<u8>> {
        match acp::read(line) {
            Ok(Message::Response { id, result }) => self.handle_response(id, result),
            Ok(Message::Notification(Notification::Update { update, .. })) => {
                if let Stage::Loading { session_id, .. } = &self.stage {
                    let session_id = session_id.clone();
                    self.record_update(&session_id, update);
                }
                Vec::new()
            }
            Ok(Message::Request { id, request }) => {
                let why = format!("ap replay doesn't answer {}", request.method().name());
                encode_line(&refusal(id, Error::METHOD_NOT_FOUND, &why))
                    .into_iter()
                    .collect()
            }
            Err(Refusal::UnknownMethod {
                id: Some(id),
                method,
            }) => {
                let why = format!("ap replay doesn't answer {method}");
                encode_line(&refusal(id, Error::METHOD_NOT_FOUND, &why))
                    .into_iter()
                    .collect()
            }
            Err(Refusal::Invalid {
                id: Some(id), why, ..
            }) => encode_line(&refusal(id, Error::INVALID_PARAMS, &why.0))
                .into_iter()
                .collect(),
            Err(Refusal::Invalid {
                id: None,
                method: Method::Update,
                ..
            }) => {
                if let Stage::Loading { session_id, .. } = &self.stage
                    && let Some(preserved) = parse_session_info_update(line, session_id)
                {
                    self.push_update_bytes(preserved);
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_response(&mut self, id: Id, result: Result<Value, Error>) -> Vec<Vec<u8>> {
        match (&self.stage, id) {
            (Stage::Initializing { id: expected }, Id::Number(got)) if got == *expected => {
                match result.map(|val| Answer::read(Method::Initialize, &val)) {
                    Ok(Ok(Answer::Initialize {
                        protocol_version: VERSION,
                        auth_methods,
                        ..
                    })) => {
                        self.terminal_auth = auth_methods
                            .iter()
                            .filter(|method| method.terminal)
                            .map(|method| method.id.clone())
                            .collect();
                        if let Some(method_id) = self.options.auth_method.clone()
                            && auth_methods
                                .iter()
                                .any(|method| !method.terminal && method.id == method_id)
                        {
                            self.send_authenticate(method_id)
                        } else {
                            self.send_list()
                        }
                    }
                    _ => self.fail(),
                }
            }
            (Stage::Authenticating { id: expected }, Id::Number(got)) if got == *expected => {
                match result.map(|val| Answer::read(Method::Authenticate, &val)) {
                    Ok(Ok(Answer::Authenticate)) => self.send_list(),
                    _ => self.fail(),
                }
            }
            (Stage::Listing { id: expected }, Id::Number(got)) if got == *expected => {
                match result {
                    Ok(val) => {
                        if Answer::read(Method::ListSessions, &val).is_err() {
                            return self.fail();
                        }
                        match select_session(
                            &val,
                            &self.options.cwd,
                            self.options.target_session.as_deref(),
                        ) {
                            Some(session_id) => self.send_load(session_id),
                            None => {
                                self.stage = Stage::Done(Outcome {
                                    session_id: None,
                                    total_turns: 0,
                                    messages: Vec::new(),
                                    completed: true,
                                });
                                Vec::new()
                            }
                        }
                    }
                    Err(error) if error.code == Error::AUTH_REQUIRED && !self.authenticated => {
                        if let Some(method_id) = self.options.auth_method.clone()
                            && !self.terminal_auth.iter().any(|id| id == &method_id)
                        {
                            self.send_authenticate(method_id)
                        } else {
                            self.fail()
                        }
                    }
                    Err(_) => self.fail(),
                }
            }
            (Stage::Loading { id: expected, .. }, Id::Number(got)) if got == *expected => {
                let Stage::Loading { session_id, .. } =
                    std::mem::replace(&mut self.stage, Stage::Failed)
                else {
                    unreachable!();
                };
                match result.map(|val| Answer::read(Method::LoadSession, &val)) {
                    Ok(Ok(Answer::LoadSession { config_options, .. })) => {
                        let model = if self.options.read_model {
                            config_options
                                .iter()
                                .find_map(ConfigOption::model)
                                .filter(|model| !model.is_empty())
                                .map(str::to_owned)
                        } else {
                            None
                        };
                        self.finish(session_id, model);
                        Vec::new()
                    }
                    _ => self.fail(),
                }
            }
            _ => Vec::new(),
        }
    }

    fn send_authenticate(&mut self, method_id: String) -> Vec<Vec<u8>> {
        self.authenticated = true;
        let id = self.alloc_id();
        let request = Message::Request {
            id: Id::Number(id),
            request: Request::Authenticate { method_id },
        };
        match encode_line(&request) {
            Some(line) => {
                self.stage = Stage::Authenticating { id };
                vec![line]
            }
            None => self.fail(),
        }
    }

    fn send_list(&mut self) -> Vec<Vec<u8>> {
        let id = self.alloc_id();
        let request = Message::Request {
            id: Id::Number(id),
            request: Request::ListSessions {
                cwd: Some(self.options.cwd.clone()),
                cursor: None,
            },
        };
        match encode_line(&request) {
            Some(line) => {
                self.stage = Stage::Listing { id };
                vec![line]
            }
            None => self.fail(),
        }
    }

    fn send_load(&mut self, session_id: String) -> Vec<Vec<u8>> {
        let id = self.alloc_id();
        let request = Message::Request {
            id: Id::Number(id),
            request: Request::LoadSession(LoadSession {
                session_id: session_id.clone(),
                cwd: self.options.cwd.clone(),
                mcp_servers: Vec::new(),
                additional_directories: Vec::new(),
                system_prompt: None,
            }),
        };
        match encode_line(&request) {
            Some(line) => {
                self.stage = Stage::Loading { id, session_id };
                vec![line]
            }
            None => self.fail(),
        }
    }

    fn fail(&mut self) -> Vec<Vec<u8>> {
        self.stage = Stage::Failed;
        Vec::new()
    }

    fn record_update(&mut self, session_id: &str, update: SessionUpdate) {
        if self.overflowed {
            return;
        }
        match update {
            SessionUpdate::UserMessage(content) => {
                let size = content_size(&content);
                if self.buffered_bytes.saturating_add(size) > MAX_REPLAY_BYTES {
                    self.overflowed = true;
                    return;
                }
                self.buffered_bytes += size;
                if let Some(turn) = self.turns.last_mut()
                    && !turn.has_updates
                {
                    match (turn.prompt.last_mut(), content) {
                        (Some(Content::Text(existing)), Content::Text(more)) => {
                            existing.push_str(&more);
                        }
                        (_, content) => turn.prompt.push(content),
                    }
                    return;
                }
                self.turns.push(Turn {
                    prompt: vec![content],
                    updates: Vec::new(),
                    has_updates: false,
                });
            }
            other => {
                let message = Message::Notification(Notification::Update {
                    session_id: session_id.to_owned(),
                    update: other,
                });
                if let Ok(line) = message.write() {
                    self.push_update_bytes(line.into_bytes());
                }
            }
        }
    }

    fn push_update_bytes(&mut self, bytes: Vec<u8>) {
        if self.overflowed {
            return;
        }
        if self.buffered_bytes.saturating_add(bytes.len()) > MAX_REPLAY_BYTES {
            self.overflowed = true;
            return;
        }
        self.buffered_bytes += bytes.len();
        match self.turns.last_mut() {
            Some(turn) => {
                turn.has_updates = true;
                turn.updates.push(bytes);
            }
            None => self.preamble.push(bytes),
        }
    }

    fn finish(&mut self, session_id: String, model: Option<String>) {
        let total_turns = self.turns.len();
        let mut messages = Vec::new();
        if self.options.skip_turns == 0 {
            messages.extend(std::mem::take(&mut self.preamble));
        }
        let meta = TranscriptMeta {
            time: None,
            usage: None,
            model,
        };
        let mut emitted_id: i64 = 0;
        for turn in std::mem::take(&mut self.turns)
            .into_iter()
            .skip(self.options.skip_turns)
        {
            emitted_id += 1;
            let id = Id::Number(emitted_id);
            let prompt_msg = Message::Request {
                id: id.clone(),
                request: Request::Prompt {
                    session_id: session_id.clone(),
                    prompt: turn.prompt,
                },
            };
            let Ok(prompt_line) = prompt_msg.write() else {
                continue;
            };
            messages.push(prompt_line.into_bytes());
            messages.extend(turn.updates);
            let answer_result = Answer::Prompt {
                stop_reason: StopReason::EndTurn,
            }
            .value_with_meta(&meta);
            if let Ok(result) = answer_result
                && let Ok(answer_line) = (Message::Response {
                    id,
                    result: Ok(result),
                })
                .write()
            {
                messages.push(answer_line.into_bytes());
            }
        }
        self.stage = Stage::Done(Outcome {
            session_id: Some(session_id),
            total_turns,
            messages,
            completed: true,
        });
    }
}

/// Picks the session to load from a validated `session/list` response,
/// skipping child sessions marked with `_meta["opencode/child-session"]`.
fn select_session(result: &Value, cwd: &str, target: Option<&str>) -> Option<String> {
    let sessions = result.get("sessions")?.as_array()?;
    let mut candidates: Vec<(&str, &str, Option<&str>)> = Vec::new();
    for entry in sessions {
        let is_child = entry
            .get("_meta")
            .and_then(|meta| meta.get("opencode/child-session"))
            .is_some_and(|val| !matches!(val, Value::Null | Value::Bool(false)));
        if is_child {
            continue;
        }
        let (Some(id), Some(session_cwd)) = (
            entry.get("sessionId").and_then(Value::as_str),
            entry.get("cwd").and_then(Value::as_str),
        ) else {
            continue;
        };
        let updated_at = entry.get("updatedAt").and_then(Value::as_str);
        candidates.push((id, session_cwd, updated_at));
    }
    if let Some(wanted) = target {
        return candidates
            .into_iter()
            .find(|(id, ..)| *id == wanted)
            .map(|(id, ..)| id.to_owned());
    }
    let matching_cwd: Vec<_> = candidates
        .iter()
        .copied()
        .filter(|(_, session_cwd, _)| *session_cwd == cwd)
        .collect();
    let pool = if matching_cwd.is_empty() {
        &candidates[..]
    } else {
        &matching_cwd[..]
    };
    let mut best: Option<(&str, Option<&str>)> = None;
    for &(id, _, updated_at) in pool {
        best = match best {
            None => Some((id, updated_at)),
            Some((_, best_time)) if updated_at > best_time => Some((id, updated_at)),
            other => other,
        };
    }
    best.map(|(id, _)| id.to_owned())
}

/// Validates and normalizes an ACP `session_info_update` notification (which
/// `crates/acp`'s `SessionUpdate` leaves out for live control sessions, but
/// OpenCode emits on compaction replay). Returns normalized JSON bytes
/// compliant with ACP v1's `SessionInfoUpdate` schema, or `None` if `line` is
/// not a valid `session_info_update`.
fn parse_session_info_update(line: &[u8], session_id: &str) -> Option<Vec<u8>> {
    let value = json::object(line, MAX_MESSAGE).ok()?;
    if value.repeated().is_some() {
        return None;
    }
    let Envelope::Notification {
        method,
        params: Some(params),
    } = Envelope::read(value).ok()?
    else {
        return None;
    };
    if method != Method::Update.name() {
        return None;
    }
    let update = params.get("update")?;
    if update.get("sessionUpdate").and_then(Value::as_str) != Some("session_info_update") {
        return None;
    }
    let mut out_update = vec![(
        "sessionUpdate".to_owned(),
        Value::String("session_info_update".to_owned()),
    )];
    if let Some(title) = update.get("title") {
        if !matches!(title, Value::String(_) | Value::Null) {
            return None;
        }
        out_update.push(("title".to_owned(), title.clone()));
    }
    if let Some(updated_at) = update.get("updatedAt") {
        if !matches!(updated_at, Value::String(_) | Value::Null) {
            return None;
        }
        out_update.push(("updatedAt".to_owned(), updated_at.clone()));
    }
    if let Some(meta) = update.get("_meta") {
        if !matches!(meta, Value::Object(_) | Value::Null) {
            return None;
        }
        out_update.push(("_meta".to_owned(), meta.clone()));
    }
    let normalized = Value::Object(vec![
        ("jsonrpc".to_owned(), Value::String("2.0".to_owned())),
        (
            "method".to_owned(),
            Value::String(Method::Update.name().to_owned()),
        ),
        (
            "params".to_owned(),
            Value::Object(vec![
                ("sessionId".to_owned(), Value::String(session_id.to_owned())),
                ("update".to_owned(), Value::Object(out_update)),
            ]),
        ),
    ]);
    let text = json::line(&normalized)?;
    (text.len() <= MAX_MESSAGE).then(|| text.into_bytes())
}

fn content_size(content: &Content) -> usize {
    match content {
        Content::Text(text) => text.len(),
        Content::Link { uri, name, .. } => uri.len() + name.len(),
        Content::Resource(acp::Resource::Text { uri, text, .. }) => uri.len() + text.len(),
        Content::Resource(acp::Resource::Blob { uri, blob, .. }) => uri.len() + blob.len(),
    }
}

fn encode_line(message: &Message) -> Option<Vec<u8>> {
    let mut line = message.write().ok()?.into_bytes();
    line.push(b'\n');
    Some(line)
}

fn refusal(id: Id, code: i32, why: &str) -> Message {
    Message::Response {
        id,
        result: Err(Error {
            code,
            message: why.to_owned(),
            data: None,
        }),
    }
}
