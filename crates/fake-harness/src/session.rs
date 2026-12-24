//! Codex's, Antigravity's, and OpenCode's structured mode, in which the
//! harness speaks ACP itself on standard input and output, one message to a
//! line, as an agent that SPEC.md calls "a harness that speaks ACP itself"
//! does.
//!
//! It answers `initialize` with ACP's version 1 and its `loadSession` and
//! `session/list` capabilities, `session/new` with a new session's ID once it
//! has moved to the `cwd` that it names, `session/list` with recorded replay
//! sessions (and open sessions) filtered by `cwd`, and `session/load` by
//! replaying the session's recorded `session/update` notifications and
//! answering with its modes and configuration options. It answers
//! `session/prompt` once it has taken the steps in the prompt's text, as it
//! takes those in a prompt outside a session, which [`steps`] says. The turn's
//! first update is the report it prints outside a session, as an agent's
//! message. Each step is a tool call, titled by its line: a `tool_call` once
//! the step says something, asks something, or ends, then a `tool_call_update`
//! with all it has said for each line it says, and one that says whether it
//! completed or failed when it ends. A step that fails stops the turn, and
//! the prompt's answer is an error that says why.
//!
//! What a step tells of the model isn't a tool call for the step: `text` is
//! an agent's message, `tool` a tool call that completed, and `cost` a
//! `usage_update`. The turn's `tokens` are in the `_meta` of the prompt's
//! answer, unless that is an error.
//!
//! A `session/cancel` stops the turn once its step ends, and at once while
//! `ask` or `request` waits for its answer, and the prompt's answer says
//! that it was cancelled. So does a permission request's answer that says
//! so. Any other request gets an error. The harness stays open between
//! turns, and exits once its standard input closes.

use crate::steps::{self, Told, Turn};
use acp::{
    AgentCapabilities, Answer, AuthMethod, ConfigOption, ConfigOptionKind, ConfigOptionValue,
    ConfigSelectOption, ConfigSelectOptions, Content, Error, Id, Message, Method, Notification,
    OptionKind, Outcome, PermissionOption, Refusal, Request, RequestPermission, SessionMode,
    SessionModeState, SessionUpdate, StopReason, ToolCall, ToolCallUpdate, ToolContent, ToolKind,
    ToolStatus, TranscriptMeta, TurnUsage, VERSION, Value,
};
use extensions::json;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::process;
use std::sync::mpsc::{self, Receiver};
use std::thread;

/// The IDs of the options that `ask` offers.
const ALLOW: &str = "allow";
const REJECT: &str = "reject";
/// An address that RFC 5737 keeps for documentation, so nothing is there.
const NOWHERE: &str = "192.0.2.1:443";

/// Why a step stops when its turn was cancelled.
const CANCELLED: &str = "the turn was cancelled";

/// Answers ACP's messages on standard input until it closes.
pub fn serve(arguments: &[String]) {
    let (lines, received) = mpsc::channel();
    // A turn reads its client's messages too, as it waits for an answer.
    thread::spawn(move || {
        for line in io::stdin().lock().split(b'\n') {
            if line.ok().is_none_or(|line| lines.send(line).is_err()) {
                return;
            }
        }
    });
    if let Some(pid_file) = env::var_os("FAKE_HARNESS_ACP_SPAWN_CHILD") {
        let mut sleep = process::Command::new("/bin/sleep");
        sleep
            .arg("300")
            .stdin(process::Stdio::null())
            .stdout(process::Stdio::null())
            .stderr(process::Stdio::null());
        // The second is in a process group of its own, as OpenCode's server is.
        let children = [sleep.spawn(), sleep.process_group(0).spawn()];
        let pids = children.map(|child| child.map_or(0, |child| child.id()).to_string());
        let _ = fs::write(pid_file, pids.join("\n"));
    }
    if let Some(write_file) = env::var_os("FAKE_HARNESS_ACP_WRITE_FILE") {
        let _ = fs::write(write_file, r#"{"methodId":"gemini-api-key"}"#);
    }
    if let Some(path) = env::var_os("FAKE_HARNESS_ACP_CONNECT") {
        let went = |connection: io::Result<TcpStream>| match connection {
            Ok(_) => "connected".to_owned(),
            Err(error) => format!("{:?}", error.kind()),
        };
        let own = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| TcpStream::connect(listener.local_addr()?));
        let (own, nowhere) = (went(own), went(TcpStream::connect(NOWHERE)));
        let file = File::options().create(true).append(true).open(path);
        let _ = file.and_then(|mut file| write!(file, "{own}\n{nowhere}\n"));
    }
    let mut client = Client {
        received,
        sent: 0,
        auth_methods: env_auth_methods(),
        auth_required: env_list("FAKE_HARNESS_AUTH_REQUIRED"),
        authenticated: None,
        modes: env_list("FAKE_HARNESS_MODES").unwrap_or_default(),
        refuse_modes: env_list("FAKE_HARNESS_REFUSE_MODES").unwrap_or_default(),
        sessions: Vec::new(),
        calls: 0,
    };
    while let Ok(line) = client.received.recv() {
        match acp::read(&line) {
            Ok(Message::Request { id, request }) => {
                let result = client.answer(request, arguments);
                client.send(&Message::Response { id, result });
            }
            Err(refusal) => client.refuse(refusal),
            // A cancel, or an answer, between turns has nothing to stop.
            Ok(_) => {}
        }
    }
}

/// One open session of the fake harness.
struct Session {
    id: String,
    cwd: String,
    mode: Option<String>,
    config_options: Vec<ConfiguredOption>,
}

/// A session configuration option and how each accepted value resolves.
struct ConfiguredOption {
    option: ConfigOption,
    /// `(offered_value, resolved_current_value)` pairs for `select` options.
    values: Vec<(String, String)>,
}

/// What the harness knows of its client.
struct Client {
    received: Receiver<Vec<u8>>,
    /// The ID of the last request that the harness sent.
    sent: i64,
    /// Authentication methods advertised in `initialize`.
    auth_methods: Vec<AuthMethod>,
    /// When `Some`, `session/new` requires `authenticate` first with one of
    /// these method IDs.
    auth_required: Option<Vec<String>>,
    /// The authentication method accepted by `authenticate`, if any.
    authenticated: Option<String>,
    /// Mode IDs advertised in `session/new`, first being the initial mode.
    modes: Vec<String>,
    /// Mode IDs that `session/set_mode` refuses even when advertised.
    refuse_modes: Vec<String>,
    /// The sessions it started.
    sessions: Vec<Session>,
    /// How many tool calls it has started.
    calls: u64,
}

impl Client {
    fn answer(&mut self, request: Request, arguments: &[String]) -> Result<Value, Error> {
        let answer = match request {
            Request::Initialize { .. } => {
                maybe_fault("initialize");
                Answer::Initialize {
                    protocol_version: VERSION,
                    capabilities: AgentCapabilities {
                        load_session: true,
                        list: true,
                        ..AgentCapabilities::default()
                    },
                    auth_methods: self.auth_methods.clone(),
                }
            }
            Request::Authenticate { method_id } => {
                maybe_fault("authenticate");
                let allowed = match &self.auth_required {
                    Some(accepted) => accepted.iter().any(|id| id == &method_id),
                    None => self
                        .auth_methods
                        .iter()
                        .any(|method| !method.terminal && method.id == method_id),
                };
                if !allowed {
                    return Err(error(
                        Error::INVALID_PARAMS,
                        format!("unsupported auth method: {method_id}"),
                    ));
                }
                self.authenticated = Some(method_id);
                Answer::Authenticate
            }
            Request::NewSession(new) => {
                self.require_auth()?;
                env::set_current_dir(&new.cwd).map_err(|e| {
                    error(
                        Error::INVALID_PARAMS,
                        format!("couldn't move to {}: {e}", new.cwd),
                    )
                })?;
                let session_id = format!("fake-{}", self.sessions.len() + 1);
                let modes = self.session_modes();
                let configured = env_config_options();
                let config_options: Vec<ConfigOption> = configured
                    .iter()
                    .map(|entry| entry.option.clone())
                    .collect();
                self.sessions.push(Session {
                    id: session_id.clone(),
                    cwd: new.cwd,
                    mode: self.modes.first().cloned(),
                    config_options: configured,
                });
                Answer::NewSession {
                    session_id,
                    modes,
                    config_options,
                }
            }
            Request::ListSessions { cwd, cursor } => {
                maybe_fault("list");
                self.require_auth()?;
                return Ok(self.list_sessions(cwd.as_deref(), cursor.as_deref()));
            }
            Request::LoadSession(load) => {
                maybe_fault("load");
                self.require_auth()?;
                return self.load_session(&load.session_id);
            }
            Request::SetMode {
                session_id,
                mode_id,
            } => {
                let _ = self.session_mut(&session_id)?;
                if self.refuse_modes.iter().any(|id| id == &mode_id) {
                    return Err(error(
                        Error::INVALID_PARAMS,
                        format!("mode {mode_id} is not available"),
                    ));
                }
                if !self.modes.iter().any(|id| id == &mode_id) {
                    return Err(error(
                        Error::INVALID_PARAMS,
                        format!("unknown mode: {mode_id}"),
                    ));
                }
                self.session_mut(&session_id)?.mode = Some(mode_id);
                Answer::SetMode
            }
            Request::SetConfigOption {
                session_id,
                config_id,
                value,
            } => {
                let session = self.session_mut(&session_id)?;
                let Some(entry) = session
                    .config_options
                    .iter_mut()
                    .find(|entry| entry.option.id == config_id)
                else {
                    return Err(error(
                        Error::INVALID_PARAMS,
                        format!("unknown config option: {config_id}"),
                    ));
                };
                match (&mut entry.option.kind, value) {
                    (
                        ConfigOptionKind::Select { current_value, .. },
                        ConfigOptionValue::Select(wanted),
                    ) => {
                        let Some((_, resolved)) =
                            entry.values.iter().find(|(offered, _)| *offered == wanted)
                        else {
                            return Err(error(
                                Error::INVALID_PARAMS,
                                format!("unsupported value {wanted} for {config_id}"),
                            ));
                        };
                        *current_value = resolved.clone();
                    }
                    (
                        ConfigOptionKind::Boolean { current_value },
                        ConfigOptionValue::Boolean(wanted),
                    ) => {
                        *current_value = wanted;
                    }
                    _ => {
                        return Err(error(
                            Error::INVALID_PARAMS,
                            format!("wrong value type for {config_id}"),
                        ));
                    }
                }
                let config_options = session
                    .config_options
                    .iter()
                    .map(|entry| entry.option.clone())
                    .collect();
                Answer::SetConfigOption { config_options }
            }
            Request::Prompt { session_id, prompt }
                if self.sessions.iter().any(|s| s.id == session_id) =>
            {
                return self.turn(&session_id, &prompt, arguments);
            }
            Request::Prompt { session_id, .. } => {
                let why = format!("{session_id} isn't a session of the harness's");
                return Err(error(Error::INVALID_PARAMS, why));
            }
            request => {
                let why = format!("the harness doesn't answer {}", request.method().name());
                return Err(error(Error::METHOD_NOT_FOUND, why));
            }
        };
        Ok(answer.value())
    }

    fn require_auth(&self) -> Result<(), Error> {
        if self.auth_required.is_some() && self.authenticated.is_none() {
            return Err(error(
                Error::AUTH_REQUIRED,
                "Authentication required".to_owned(),
            ));
        }
        Ok(())
    }

    fn session_modes(&self) -> Option<SessionModeState> {
        (!self.modes.is_empty()).then(|| SessionModeState {
            current_mode_id: self.modes[0].clone(),
            available_modes: self
                .modes
                .iter()
                .map(|id| SessionMode {
                    id: id.clone(),
                    name: id.clone(),
                    description: None,
                })
                .collect(),
        })
    }

    /// Lists recorded replay sessions (from `steps::replay_dir()`) and open
    /// sessions, filtered by `cwd` (or `FAKE_HARNESS_LIST_FILTER_CWD`) when
    /// given, newest first, optionally paginated by
    /// `FAKE_HARNESS_LIST_PAGE_SIZE`.
    fn list_sessions(&self, cwd: Option<&str>, cursor: Option<&str>) -> Value {
        let env_filter = env::var("FAKE_HARNESS_LIST_FILTER_CWD").ok();
        let cwd = cwd.or(env_filter.as_deref());
        let mut entries: Vec<(String, String, Value)> = Vec::new();
        if let Ok(read_dir) = fs::read_dir(steps::replay_dir()) {
            for entry in read_dir.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if !name.ends_with(steps::REPLAY_SUFFIX) {
                    continue;
                }
                let Ok(text) = fs::read_to_string(entry.path()) else {
                    continue;
                };
                let Some(first) = text.lines().next() else {
                    continue;
                };
                let Some(header) = json::parse(first) else {
                    continue;
                };
                let (Some(session_id), Some(session_cwd)) = (
                    header.get("sessionId").and_then(Value::as_str),
                    header.get("cwd").and_then(Value::as_str),
                ) else {
                    continue;
                };
                if cwd.is_some_and(|wanted| session_cwd != wanted) {
                    continue;
                }
                let updated_at = header
                    .get("updatedAt")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                entries.push((updated_at, session_id.to_owned(), header));
            }
        }
        for session in &self.sessions {
            if cwd.is_some_and(|wanted| session.cwd != wanted)
                || entries.iter().any(|(_, id, _)| id == &session.id)
            {
                continue;
            }
            let item = Value::Object(vec![
                ("sessionId".to_owned(), Value::String(session.id.clone())),
                ("cwd".to_owned(), Value::String(session.cwd.clone())),
            ]);
            entries.push((String::new(), session.id.clone(), item));
        }
        // Newest first by updatedAt, then sessionId.
        entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let all: Vec<Value> = entries.into_iter().map(|(_, _, value)| value).collect();
        let page_size = env::var("FAKE_HARNESS_LIST_PAGE_SIZE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0);
        let (sessions, next_cursor) = match page_size {
            Some(size) => {
                let start = cursor
                    .and_then(|c| c.strip_prefix("page:"))
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(0)
                    .min(all.len());
                let end = (start + size).min(all.len());
                let next = (end < all.len()).then(|| format!("page:{end}"));
                (all[start..end].to_vec(), next)
            }
            None => (all, None),
        };
        let mut fields = vec![("sessions".to_owned(), Value::Array(sessions))];
        if let Some(next) = next_cursor {
            fields.push(("nextCursor".to_owned(), Value::String(next)));
        }
        Value::Object(fields)
    }

    /// Replays a recorded session's `session/update` notifications and returns
    /// `Answer::LoadSession`.
    fn load_session(&mut self, session_id: &str) -> Result<Value, Error> {
        let valid_name = !session_id.is_empty()
            && !session_id.contains('/')
            && session_id != "."
            && session_id != "..";
        let replay_path = valid_name
            .then(|| steps::replay_dir().join(format!("{session_id}{}", steps::REPLAY_SUFFIX)));
        if let Some(path) = replay_path.filter(|path| path.is_file()) {
            let text = fs::read_to_string(&path).map_err(|e| {
                error(
                    Error::INTERNAL,
                    format!("couldn't read {}: {e}", path.display()),
                )
            })?;
            let mut sent_any = false;
            for line in text.lines().skip(1) {
                if line.is_empty() {
                    continue;
                }
                write_line(line);
                if !sent_any {
                    sent_any = true;
                    maybe_fault("after_chunk");
                }
            }
        } else if !self.sessions.iter().any(|s| s.id == session_id) {
            return Err(error(
                Error::INVALID_PARAMS,
                format!("{session_id} isn't a session of the harness's"),
            ));
        }
        let configured = env_config_options();
        let config_options: Vec<ConfigOption> = configured
            .iter()
            .map(|entry| entry.option.clone())
            .collect();
        let modes = self.session_modes();
        Ok(Answer::LoadSession {
            modes,
            config_options,
        }
        .value())
    }

    fn session_mut(&mut self, session_id: &str) -> Result<&mut Session, Error> {
        self.sessions
            .iter_mut()
            .find(|session| session.id == session_id)
            .ok_or_else(|| {
                error(
                    Error::INVALID_PARAMS,
                    format!("{session_id} isn't a session of the harness's"),
                )
            })
    }

    /// Takes the steps in `prompt`'s text, and answers how the turn ended.
    fn turn(
        &mut self,
        session: &str,
        prompt: &[Content],
        arguments: &[String],
    ) -> Result<Value, Error> {
        let text: Vec<&str> = (prompt.iter())
            .filter_map(|content| match content {
                Content::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let text = text.join("\n");
        let report = Content::Text(self.session_report(session, arguments, &text));
        self.update(session, SessionUpdate::AgentMessage(report));
        let mut turn = Taking {
            client: self,
            session,
            step: None,
            cancelled: false,
            tokens: Vec::new(),
        };
        let taken = steps::take(&text, arguments, &mut turn);
        let stop_reason = match (turn.cancelled, taken) {
            (true, _) => StopReason::Cancelled,
            (false, Ok(())) => StopReason::EndTurn,
            (false, Err(why)) => return Err(error(Error::INTERNAL, why)),
        };
        let meta = TranscriptMeta {
            usage: TurnUsage::sum(&turn.tokens),
            ..TranscriptMeta::default()
        };
        (Answer::Prompt { stop_reason }.value_with_meta(&meta))
            .map_err(|why| error(Error::INTERNAL, why.0))
    }

    /// The regular report JSON with the session's active auth method, mode, and
    /// configuration options attached under `"session"`.
    fn session_report(&self, session_id: &str, arguments: &[String], prompt: &str) -> String {
        let base = crate::report(arguments, Some(prompt));
        let auth = self
            .authenticated
            .as_deref()
            .map_or_else(|| "null".to_owned(), crate::quote);
        let session = self.sessions.iter().find(|s| s.id == session_id);
        let mode = session
            .and_then(|s| s.mode.as_deref())
            .map_or_else(|| "null".to_owned(), crate::quote);
        let config: Vec<String> = session
            .map(|s| {
                s.config_options
                    .iter()
                    .map(|entry| {
                        let value = match &entry.option.kind {
                            ConfigOptionKind::Select { current_value, .. } => {
                                crate::quote(current_value)
                            }
                            ConfigOptionKind::Boolean { current_value } => {
                                current_value.to_string()
                            }
                        };
                        format!("{}:{value}", crate::quote(&entry.option.id))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let prefix = base.strip_suffix('}').unwrap_or(&base);
        format!(
            "{prefix},\"session\":{{\"auth\":{auth},\"mode\":{mode},\"config\":{{{}}}}}}}",
            config.join(",")
        )
    }

    fn update(&mut self, session: &str, update: SessionUpdate) {
        let update = Notification::Update {
            session_id: session.to_string(),
            update,
        };
        self.send(&Message::Notification(update));
    }

    /// Answers a request that `acp::read` refused with an error, and lets
    /// anything else it refused go.
    fn refuse(&mut self, refusal: Refusal) {
        let code = refusal.code();
        let (id, why) = match refusal {
            Refusal::UnknownMethod {
                id: Some(id),
                method,
            } => (id, format!("the harness doesn't answer {method}")),
            Refusal::Invalid {
                id: Some(id), why, ..
            } => (id, why.0),
            _ => return,
        };
        let result = Err(error(code, why));
        self.send(&Message::Response { id, result });
    }

    fn send(&mut self, message: &Message) {
        if let Ok(line) = message.write() {
            write_line(&line);
        }
    }
}

/// A line on standard output, which a client may wait for.
fn write_line(line: &str) {
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{line}").and_then(|()| stdout.flush());
}

/// Comma-separated non-empty items from `name`, or `None` if the variable is
/// unset.
fn env_list(name: &str) -> Option<Vec<String>> {
    let raw = env::var(name).ok()?;
    Some(
        raw.split(',')
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// Parses `FAKE_HARNESS_AUTH_METHODS`, where an entry ending in `@terminal` is
/// advertised as a terminal auth method.
fn env_auth_methods() -> Vec<AuthMethod> {
    env_list("FAKE_HARNESS_AUTH_METHODS")
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            let (id, terminal) = match entry.strip_suffix("@terminal") {
                Some(id) => (id.to_owned(), true),
                None => (entry, false),
            };
            AuthMethod {
                name: id.clone(),
                id,
                description: None,
                terminal,
            }
        })
        .collect()
}

/// Parses `FAKE_HARNESS_CONFIG_OPTIONS` (`<id>[:<category>]=<val>[=><resolved>],...`
/// separated by `;`) and appends the `FAKE_HARNESS_MODEL[_FILE]` option if no
/// `model` option was configured.
fn env_config_options() -> Vec<ConfiguredOption> {
    let mut options = Vec::new();
    if let Ok(raw) = env::var("FAKE_HARNESS_CONFIG_OPTIONS") {
        for spec in raw.split(';').filter(|spec| !spec.is_empty()) {
            let Some((left, right)) = spec.split_once('=') else {
                continue;
            };
            let (id, category) = match left.split_once(':') {
                Some((id, category)) if !category.is_empty() => {
                    (id.to_owned(), Some(category.to_owned()))
                }
                _ => (left.to_owned(), None),
            };
            let values: Vec<(String, String)> = right
                .split(',')
                .filter(|item| !item.is_empty())
                .map(|item| match item.split_once("=>") {
                    Some((offered, resolved)) => (offered.to_owned(), resolved.to_owned()),
                    None => (item.to_owned(), item.to_owned()),
                })
                .collect();
            let Some((_, initial)) = values.first() else {
                continue;
            };
            let select = values
                .iter()
                .map(|(offered, _)| ConfigSelectOption {
                    value: offered.clone(),
                    name: offered.clone(),
                    description: None,
                })
                .collect();
            options.push(ConfiguredOption {
                option: ConfigOption {
                    name: id.clone(),
                    id,
                    description: None,
                    category,
                    kind: ConfigOptionKind::Select {
                        current_value: initial.clone(),
                        options: ConfigSelectOptions::Ungrouped(select),
                    },
                },
                values,
            });
        }
    }
    if !options.iter().any(|entry| entry.option.id == "model")
        && let Some(model) = crate::reported_model()
    {
        options.push(ConfiguredOption {
            option: ConfigOption {
                id: "model".to_owned(),
                name: "Model".to_owned(),
                description: None,
                category: Some("model".to_owned()),
                kind: ConfigOptionKind::Select {
                    current_value: model.clone(),
                    options: ConfigSelectOptions::Ungrouped(vec![ConfigSelectOption {
                        value: model.clone(),
                        name: model.clone(),
                        description: None,
                    }]),
                },
            },
            values: vec![(model.clone(), model)],
        });
    }
    options
}

fn error(code: i32, message: String) -> Error {
    Error {
        code,
        message,
        data: None,
    }
}

/// Triggers a test-configured stall or early exit at `point` (`"initialize"`,
/// `"authenticate"`, `"list"`, `"load"`, or `"after_chunk"`).
fn maybe_fault(point: &str) {
    if env::var("FAKE_HARNESS_REPLAY_EXIT_EARLY").ok().as_deref() == Some(point) {
        process::exit(0);
    }
    if env::var("FAKE_HARNESS_REPLAY_STALL").ok().as_deref() == Some(point) {
        if let Some(mark) = env::var_os("FAKE_HARNESS_STALL_MARK") {
            let _ = fs::write(mark, point);
        }
        let (hold, wait) = mpsc::channel::<()>();
        let _ = wait.recv();
        drop(hold);
    }
}

/// A turn as it takes its steps.
struct Taking<'a> {
    client: &'a mut Client,
    session: &'a str,
    /// The step it takes.
    step: Option<Step>,
    cancelled: bool,
    /// The tokens of each request to the model.
    tokens: Vec<TurnUsage>,
}

struct Step {
    line: String,
    /// The ID of its tool call, once it has started.
    call: Option<String>,
    /// What it has said.
    said: String,
}

impl Taking<'_> {
    /// The ID of the step's tool call, which starts if it hasn't.
    fn call(&mut self) -> String {
        let step = self.step.get_or_insert_with(|| Step {
            line: String::new(),
            call: None,
            said: String::new(),
        });
        if let Some(call) = &step.call {
            return call.clone();
        }
        self.client.calls += 1;
        let id = format!("call-{}", self.client.calls);
        step.call = Some(id.clone());
        let call = ToolCall {
            id: id.clone(),
            title: step.line.clone(),
            kind: ToolKind::Other,
            status: ToolStatus::InProgress,
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
        };
        self.client
            .update(self.session, SessionUpdate::ToolCall(call));
        id
    }

    fn update_call(&mut self, update: ToolCallUpdate) {
        let update = SessionUpdate::ToolCallUpdate(update);
        self.client.update(self.session, update);
    }

    /// The text of what the step has said, and of `more`.
    fn said(&self, more: &str) -> Vec<ToolContent> {
        let said = self.step.as_ref().map_or("", |step| &step.said);
        vec![ToolContent::Content(Content::Text(format!("{said}{more}")))]
    }

    /// Sends `line`, the request `id`, and waits for its answer.
    fn ask_client(&mut self, id: Id, line: &str) -> Result<Result<Value, Error>, String> {
        write_line(line);
        while !self.cancelled {
            let Ok(line) = self.client.received.recv() else {
                // With no input, no answer can come.
                self.cancelled = true;
                break;
            };
            if let Some(result) = self.hear(&line, Some(&id)) {
                return Ok(result);
            }
        }
        Err(CANCELLED.to_string())
    }

    /// Hears a message from the client while the turn runs, and gives back
    /// the result of an answer to the request `awaited`.
    fn hear(&mut self, line: &[u8], awaited: Option<&Id>) -> Option<Result<Value, Error>> {
        match acp::read(line) {
            Ok(Message::Response { id, result }) if Some(&id) == awaited => return Some(result),
            Ok(Message::Notification(Notification::Cancel { .. })) => self.cancelled = true,
            Ok(Message::Request { id, .. }) => {
                let result = Err(error(Error::INVALID_REQUEST, "a turn runs".to_string()));
                self.client.send(&Message::Response { id, result });
            }
            Err(refusal) => self.client.refuse(refusal),
            Ok(_) => {}
        }
        None
    }

    /// The ID of the next request that the harness sends.
    fn next_id(&mut self) -> i64 {
        self.client.sent += 1;
        self.client.sent
    }
}

impl Turn for Taking<'_> {
    fn next(&mut self, line: &str) {
        self.step = Some(Step {
            line: line.to_string(),
            call: None,
            said: String::new(),
        });
    }

    fn say(&mut self, text: &str) {
        let id = self.call();
        if let Some(step) = &mut self.step {
            step.said.push_str(text);
            step.said.push('\n');
        }
        let content = Some(self.said(""));
        self.update_call(ToolCallUpdate {
            id,
            content,
            ..ToolCallUpdate::default()
        });
    }

    fn ended(&mut self, taken: Result<(), String>) -> Result<(), String> {
        let id = self.call();
        let (status, content) = match &taken {
            Ok(()) => (ToolStatus::Completed, None),
            Err(why) => (ToolStatus::Failed, Some(self.said(why))),
        };
        self.update_call(ToolCallUpdate {
            id,
            status: Some(status),
            content,
            ..ToolCallUpdate::default()
        });
        // A cancel that came while the step ran stops the turn now.
        while let Ok(line) = self.client.received.try_recv() {
            self.hear(&line, None);
        }
        match self.cancelled {
            true => Err(CANCELLED.to_string()),
            false => taken,
        }
    }

    fn ask(&mut self) -> Result<bool, String> {
        let call = self.call();
        let option = |id: &str, name: &str, kind| PermissionOption {
            id: id.to_string(),
            name: name.to_string(),
            kind,
        };
        let request = Request::RequestPermission(RequestPermission {
            session_id: self.session.to_string(),
            tool_call: ToolCallUpdate {
                id: call,
                ..ToolCallUpdate::default()
            },
            options: vec![
                option(ALLOW, "Allow", OptionKind::AllowOnce),
                option(REJECT, "Reject", OptionKind::RejectOnce),
            ],
        });
        let id = Id::Number(self.next_id());
        let line = (Message::Request {
            id: id.clone(),
            request,
        })
        .write()
        .map_err(|_| "the permission request is too long to send".to_string())?;
        let answer = match self.ask_client(id, &line)? {
            Ok(result) => Answer::read(Method::RequestPermission, &result).map_err(|why| why.0)?,
            Err(error) => return Err(format!("the client refused to answer: {}", error.message)),
        };
        match answer {
            Answer::RequestPermission(Outcome::Selected(option)) if option == ALLOW => Ok(true),
            Answer::RequestPermission(Outcome::Selected(option)) if option == REJECT => Ok(false),
            Answer::RequestPermission(Outcome::Selected(option)) => {
                Err(format!("the client chose {option}, which wasn't offered"))
            }
            _ => {
                self.cancelled = true;
                Err(CANCELLED.to_string())
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Result<Value, Error>, String> {
        self.call();
        let id = self.next_id();
        let request = Value::Object(vec![
            ("jsonrpc".to_string(), Value::String("2.0".to_string())),
            ("id".to_string(), Value::Number(id.to_string())),
            ("method".to_string(), Value::String(method.to_string())),
            ("params".to_string(), params),
        ]);
        let line = json::line(&request).ok_or("the request nests too deep to send")?;
        self.ask_client(Id::Number(id), &line)
    }

    fn tell(&mut self, told: Told) -> Result<(), String> {
        let update = match told {
            Told::Text(text) => SessionUpdate::AgentMessage(Content::Text(text)),
            Told::Thought(text) => SessionUpdate::AgentThought(Content::Text(text)),
            Told::Tool { path, title } => {
                self.client.calls += 1;
                steps::completed(format!("call-{}", self.client.calls), path, title)
            }
            Told::Cost(cost) => steps::costing(cost),
            Told::Tokens(tokens) => {
                self.tokens.push(tokens);
                return Ok(());
            }
            Told::Model(_) => return Ok(()),
            Told::Unknown(_) => return Err(steps::NO_FILE.to_string()),
        };
        self.client.update(self.session, update);
        Ok(())
    }

    fn holds_output(&self) -> bool {
        true
    }
}
