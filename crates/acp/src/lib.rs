//! The Agent Client Protocol (ACP) messages that `ap`'s control API uses, at
//! ACP's stable version 1, with a strict and bounded reader and a writer for
//! them.
//!
//! [`read`] takes the bytes of one JSON-RPC message, and refuses a message
//! longer than [`MAX_MESSAGE`], one that nests deeper than the JSON reader's
//! limit, one that names a member twice, and a method that `ap` doesn't
//! know. A member that no method reads is ignored, as a newer minor version
//! of ACP may add one. [`Message::write`] writes a message as JSON on one
//! line, as ACP's transport carries it, and refuses one that [`read`] would
//! refuse for its length or its depth.
//!
//! The types hold what `ap` reads or writes of each message, and no more.
//! A response carries no method, so [`Answer::read`] reads one's result by
//! the method of the request it answers.
//!
//! [`Envelope::read`] reads what JSON-RPC 2.0 itself says of a message, for
//! [`read`], and for the guest's built-in MCP server, which reads its own
//! methods.

#![forbid(unsafe_code)]

mod fields;
mod types;

pub use extensions::json::Value;
pub use fields::{Invalid, float, integer, uint};
pub use types::*;

use extensions::json;
use fields::{Members, Object, number, string};
use std::fmt;
use types::{merge_meta, names};

/// The version of ACP that `ap` speaks.
pub const VERSION: u16 = 1;

/// The most bytes that one message takes. A prompt can carry a file that the
/// client put in it, and an update a file's text before and after a change,
/// so this is far more than a turn's text needs. A message is read whole, at
/// a few dozen bytes of memory for each byte at worst.
pub const MAX_MESSAGE: usize = 4 << 20;

names! {
    /// The methods that `ap` uses: ACP's own, and two of `ap`'s.
    Method {
        Initialize = "initialize",
        Authenticate = "authenticate",
        NewSession = "session/new",
        LoadSession = "session/load",
        SetMode = "session/set_mode",
        SetConfigOption = "session/set_config_option",
        Prompt = "session/prompt",
        Cancel = "session/cancel",
        ListSessions = "session/list",
        CloseSession = "session/close",
        Update = "session/update",
        RequestPermission = "session/request_permission",
        Agents = "_ap/agents",
        Runs = "_ap/runs",
    }
}

/// The ID of a JSON-RPC request. A response has a `null` ID when the
/// request's couldn't be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Id {
    Null,
    Number(i64),
    String(String),
}

impl Id {
    /// Reads an ID from the JSON that a message carries it as.
    pub fn read(value: &Value) -> Option<Id> {
        match value {
            Value::Null => Some(Id::Null),
            Value::String(text) => Some(Id::String(text.clone())),
            number => integer(number).map(Id::Number),
        }
    }

    fn value(&self) -> Value {
        match self {
            Id::Null => Value::Null,
            Id::Number(id) => number(*id),
            Id::String(id) => string(id),
        }
    }
}

/// An ID displays as the JSON that a message carries it as.
impl fmt::Display for Id {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str(&json::text(&self.value(), json::Layout::Compact))
    }
}

/// A JSON-RPC 2.0 message, read as far as JSON-RPC itself says. What a
/// method's params or a request's result hold is the protocol's to read.
#[derive(Clone, Debug, PartialEq)]
pub enum Envelope {
    Request {
        id: Id,
        method: String,
        /// The params, unless they are absent or `null`.
        params: Option<Value>,
    },
    Notification {
        method: String,
        params: Option<Value>,
    },
    Response {
        id: Id,
        result: Result<Value, Error>,
    },
}

impl Envelope {
    /// Reads `message` as a JSON-RPC 2.0 message. It refuses a member that
    /// the message's own object names twice, and no other: [`read`] refuses
    /// one at any depth first, and a protocol can read its params as it
    /// likes. Unless it is a response, with an ID, and a result or an error
    /// but not both, it has a method.
    pub fn read(message: Value) -> Result<Envelope, Refusal> {
        let Value::Object(mut members) = message else {
            return Err(Refusal::NotMessage);
        };
        if let Some(member) = json::repeated(&members) {
            return Err(Refusal::Repeated(member.to_string()));
        }
        let mut take = |name: &str| {
            let at = members.iter().position(|(key, _)| key == name)?;
            Some(members.swap_remove(at).1)
        };
        if take("jsonrpc") != Some(string("2.0")) {
            return Err(Refusal::NotMessage);
        }
        let id = match take("id") {
            Some(id) => Some(Id::read(&id).ok_or(Refusal::NotMessage)?),
            None => None,
        };
        let params = take("params").filter(|params| *params != Value::Null);
        match (take("method"), id) {
            (Some(Value::String(method)), Some(id)) => Ok(Envelope::Request { id, method, params }),
            (Some(Value::String(method)), None) => Ok(Envelope::Notification { method, params }),
            (None, Some(id)) => Ok(Envelope::Response {
                id,
                result: response(take("result"), take("error"))?,
            }),
            _ => Err(Refusal::NotMessage),
        }
    }
}

/// One JSON-RPC message of ACP's.
#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    Request {
        id: Id,
        request: Request,
    },
    Notification(Notification),
    /// A result, which [`Answer::read`] reads, or an error.
    Response {
        id: Id,
        result: Result<Value, Error>,
    },
}

/// A request, by its method.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// `initialize`, with the protocol version that the client asks for.
    Initialize {
        protocol_version: u16,
    },
    Authenticate {
        method_id: String,
    },
    NewSession(NewSession),
    LoadSession(LoadSession),
    SetMode {
        session_id: String,
        mode_id: String,
    },
    SetConfigOption {
        session_id: String,
        config_id: String,
        value: ConfigOptionValue,
    },
    Prompt {
        session_id: String,
        prompt: Vec<Content>,
    },
    ListSessions {
        cwd: Option<String>,
        cursor: Option<String>,
    },
    CloseSession {
        session_id: String,
    },
    RequestPermission(RequestPermission),
    Agents,
    Runs,
}

/// A notification, by its method.
#[derive(Clone, Debug, PartialEq)]
pub enum Notification {
    Cancel {
        session_id: String,
    },
    Update {
        session_id: String,
        update: SessionUpdate,
    },
}

/// The result of a request that succeeded, by the request's method.
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Initialize {
        protocol_version: u16,
        capabilities: AgentCapabilities,
        auth_methods: Vec<AuthMethod>,
    },
    Authenticate,
    NewSession {
        session_id: String,
        modes: Option<SessionModeState>,
        config_options: Vec<ConfigOption>,
    },
    LoadSession {
        modes: Option<SessionModeState>,
        config_options: Vec<ConfigOption>,
    },
    SetMode,
    SetConfigOption {
        config_options: Vec<ConfigOption>,
    },
    Prompt {
        stop_reason: StopReason,
    },
    ListSessions {
        sessions: Vec<SessionInfo>,
    },
    CloseSession,
    RequestPermission(Outcome),
    Agents(Vec<AgentInfo>),
    Runs(Vec<RunInfo>),
}

/// A JSON-RPC error.
#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    pub code: i32,
    pub message: String,
    pub data: Option<Value>,
}

impl Error {
    pub const PARSE: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL: i32 = -32603;
    /// ACP's error for an agent that isn't signed in.
    pub const AUTH_REQUIRED: i32 = -32000;
}

/// Why bytes aren't a message that `ap` takes.
#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    /// It is longer than [`MAX_MESSAGE`].
    TooLong,
    /// It isn't JSON, or it nests deeper than the JSON reader allows.
    NotJson,
    /// It names this member twice in one object, after the members it is
    /// in, joined by `.`.
    Repeated(String),
    /// It is JSON, but not a JSON-RPC 2.0 message.
    NotMessage,
    /// Its method isn't one that `ap` knows. A request keeps its ID, so it
    /// can be answered.
    UnknownMethod { id: Option<Id>, method: String },
    /// Its method's members aren't what the method takes.
    Invalid {
        id: Option<Id>,
        method: Method,
        why: Invalid,
    },
}

impl Refusal {
    /// The JSON-RPC error code that answers a request refused this way.
    pub fn code(&self) -> i32 {
        match self {
            Refusal::NotJson => Error::PARSE,
            Refusal::TooLong | Refusal::Repeated(_) | Refusal::NotMessage => Error::INVALID_REQUEST,
            Refusal::UnknownMethod { .. } => Error::METHOD_NOT_FOUND,
            Refusal::Invalid { .. } => Error::INVALID_PARAMS,
        }
    }
}

/// Reads `bytes` as one message.
pub fn read(bytes: &[u8]) -> Result<Message, Refusal> {
    read_inner(bytes, false).map(|(message, _)| message)
}

/// Reads `bytes` as one message together with its transcript `_meta`
/// (`ap/time`, and on a turn's successful answer, `ap/usage` and `ap/model`).
///
/// Refuses `ap/usage` and `ap/model` on requests, notifications, and non-turn
/// answers, refuses invalid `ap/time` values, and refuses `_meta` on an error
/// response.
pub fn read_with_meta(bytes: &[u8]) -> Result<(Message, TranscriptMeta), Refusal> {
    read_inner(bytes, true)
}

fn read_inner(bytes: &[u8], with_meta: bool) -> Result<(Message, TranscriptMeta), Refusal> {
    use extensions::json::Refusal as Json;
    let message = json::object(bytes, MAX_MESSAGE).map_err(|refusal| match refusal {
        Json::TooLong => Refusal::TooLong,
        Json::NotJson => Refusal::NotJson,
        Json::NotObject => Refusal::NotMessage,
    })?;
    if let Some(member) = message.repeated() {
        return Err(Refusal::Repeated(member));
    }
    let error_has_meta = with_meta
        && message
            .get("error")
            .and_then(Value::as_object)
            .is_some_and(|members| members.iter().any(|(key, _)| key == "_meta"));
    let (id, method, params) = match Envelope::read(message)? {
        Envelope::Request { id, method, params } => (Some(id), method, params),
        Envelope::Notification { method, params } => (None, method, params),
        Envelope::Response { id, result } => {
            let meta = if with_meta {
                match &result {
                    Ok(value) => match Object::new(value, "result") {
                        Ok(object) => TranscriptMeta::read(&object, is_turn_answer(value))
                            .map_err(|_| Refusal::NotMessage)?,
                        Err(_) => TranscriptMeta::default(),
                    },
                    Err(_) if error_has_meta => return Err(Refusal::NotMessage),
                    Err(_) => TranscriptMeta::default(),
                }
            } else {
                TranscriptMeta::default()
            };
            return Ok((Message::Response { id, result }, meta));
        }
    };
    let Some(known) = Method::from_name(&method) else {
        return Err(Refusal::UnknownMethod { id, method });
    };
    let params = params.unwrap_or(Value::Object(Vec::new()));
    let invalid = |why| Refusal::Invalid {
        id: id.clone(),
        method: known,
        why,
    };
    let params = Object::new(&params, "params").map_err(invalid)?;
    let meta = if with_meta {
        TranscriptMeta::read(&params, false).map_err(invalid)?
    } else {
        TranscriptMeta::default()
    };
    let parsed = match id.clone() {
        Some(id) => Message::Request {
            request: request(known, &params).map_err(invalid)?,
            id,
        },
        None => Message::Notification(notification(known, &params).map_err(invalid)?),
    };
    Ok((parsed, meta))
}

/// A response's result, or its error, of which it has one.
fn response(result: Option<Value>, error: Option<Value>) -> Result<Result<Value, Error>, Refusal> {
    match (result, error) {
        (Some(result), None) => Ok(Ok(result)),
        (None, Some(error)) => {
            let error = Object::new(&error, "error").map_err(|_| Refusal::NotMessage)?;
            let read = || {
                Ok::<_, Invalid>(Error {
                    code: error.integer("code", i32::MIN.into(), i32::MAX.into())? as i32,
                    message: error.string("message")?,
                    data: error.get("data").cloned(),
                })
            };
            Ok(Err(read().map_err(|_| Refusal::NotMessage)?))
        }
        _ => Err(Refusal::NotMessage),
    }
}

fn request(method: Method, params: &Object) -> Result<Request, Invalid> {
    let session_id = || params.string("sessionId");
    Ok(match method {
        Method::Initialize => Request::Initialize {
            protocol_version: params.integer("protocolVersion", 0, u16::MAX.into())? as u16,
        },
        Method::Authenticate => Request::Authenticate {
            method_id: params.string("methodId")?,
        },
        Method::NewSession => Request::NewSession(NewSession::read(params)?),
        Method::LoadSession => Request::LoadSession(LoadSession::read(params)?),
        Method::SetMode => Request::SetMode {
            session_id: session_id()?,
            mode_id: params.string("modeId")?,
        },
        Method::SetConfigOption => Request::SetConfigOption {
            session_id: session_id()?,
            config_id: params.string("configId")?,
            value: ConfigOptionValue::read(params)?,
        },
        Method::Prompt => Request::Prompt {
            session_id: session_id()?,
            prompt: params.each("prompt", Content::read)?,
        },
        Method::ListSessions => Request::ListSessions {
            cwd: params.optional_string("cwd")?,
            cursor: params.optional_string("cursor")?,
        },
        Method::CloseSession => Request::CloseSession {
            session_id: session_id()?,
        },
        Method::RequestPermission => Request::RequestPermission(RequestPermission::read(params)?),
        Method::Agents => Request::Agents,
        Method::Runs => Request::Runs,
        Method::Cancel | Method::Update => {
            return Err(Invalid(format!("{} is a notification", method.name())));
        }
    })
}

fn notification(method: Method, params: &Object) -> Result<Notification, Invalid> {
    match method {
        Method::Cancel => Ok(Notification::Cancel {
            session_id: params.string("sessionId")?,
        }),
        Method::Update => Ok(Notification::Update {
            session_id: params.string("sessionId")?,
            update: SessionUpdate::read(&params.object("update")?)?,
        }),
        _ => Err(Invalid(format!("{} is a request", method.name()))),
    }
}

impl Request {
    pub fn method(&self) -> Method {
        match self {
            Request::Initialize { .. } => Method::Initialize,
            Request::Authenticate { .. } => Method::Authenticate,
            Request::NewSession(_) => Method::NewSession,
            Request::LoadSession(_) => Method::LoadSession,
            Request::SetMode { .. } => Method::SetMode,
            Request::SetConfigOption { .. } => Method::SetConfigOption,
            Request::Prompt { .. } => Method::Prompt,
            Request::ListSessions { .. } => Method::ListSessions,
            Request::CloseSession { .. } => Method::CloseSession,
            Request::RequestPermission(_) => Method::RequestPermission,
            Request::Agents => Method::Agents,
            Request::Runs => Method::Runs,
        }
    }

    fn params(&self) -> Option<Value> {
        let session = |session_id: &str| Members::new().with("sessionId", string(session_id));
        Some(match self {
            Request::Initialize { protocol_version } => Members::new()
                .with("protocolVersion", number((*protocol_version).into()))
                .into(),
            Request::Authenticate { method_id } => {
                Members::new().with("methodId", string(method_id)).into()
            }
            Request::NewSession(new) => new.value(),
            Request::LoadSession(load) => load.value(),
            Request::SetMode {
                session_id,
                mode_id,
            } => session(session_id).with("modeId", string(mode_id)).into(),
            Request::SetConfigOption {
                session_id,
                config_id,
                value,
            } => session(session_id)
                .with("configId", string(config_id))
                .extend(value.members())
                .into(),
            Request::Prompt { session_id, prompt } => session(session_id)
                .with(
                    "prompt",
                    Value::Array(prompt.iter().map(Content::value).collect()),
                )
                .into(),
            Request::ListSessions { cwd, cursor } => Members::new()
                .maybe("cwd", cwd.as_deref().map(string))
                .maybe("cursor", cursor.as_deref().map(string))
                .into(),
            Request::CloseSession { session_id } => session(session_id).into(),
            Request::RequestPermission(request) => request.value(),
            Request::Agents | Request::Runs => return None,
        })
    }
}

impl Notification {
    pub fn method(&self) -> Method {
        match self {
            Notification::Cancel { .. } => Method::Cancel,
            Notification::Update { .. } => Method::Update,
        }
    }

    fn params(&self) -> Option<Value> {
        let members = match self {
            Notification::Cancel { session_id } => {
                Members::new().with("sessionId", string(session_id))
            }
            Notification::Update { session_id, update } => Members::new()
                .with("sessionId", string(session_id))
                .with("update", update.value()?),
        };
        Some(members.into())
    }
}

impl Answer {
    /// Reads `result`, the result of a request whose method was `method`.
    pub fn read(method: Method, result: &Value) -> Result<Answer, Invalid> {
        let result = Object::new(result, "result")?;
        read_answer(method, &result)
    }

    /// Reads `result`, the result of a request whose method was `method`,
    /// together with its transcript `_meta`. `ap/usage` and `ap/model` are
    /// accepted only when `method` is [`Method::Prompt`].
    pub fn read_with_meta(
        method: Method,
        result: &Value,
    ) -> Result<(Answer, TranscriptMeta), Invalid> {
        let result = Object::new(result, "result")?;
        let answer = read_answer(method, &result)?;
        let meta = TranscriptMeta::read(&result, method == Method::Prompt)?;
        Ok((answer, meta))
    }

    pub fn method(&self) -> Method {
        match self {
            Answer::Initialize { .. } => Method::Initialize,
            Answer::Authenticate => Method::Authenticate,
            Answer::NewSession { .. } => Method::NewSession,
            Answer::LoadSession { .. } => Method::LoadSession,
            Answer::SetMode => Method::SetMode,
            Answer::SetConfigOption { .. } => Method::SetConfigOption,
            Answer::Prompt { .. } => Method::Prompt,
            Answer::ListSessions { .. } => Method::ListSessions,
            Answer::CloseSession => Method::CloseSession,
            Answer::RequestPermission(_) => Method::RequestPermission,
            Answer::Agents(_) => Method::Agents,
            Answer::Runs(_) => Method::Runs,
        }
    }

    /// The result, as a [`Message::Response`] holds it.
    pub fn value(&self) -> Value {
        let list = |name, items: Vec<Value>| Members::new().with(name, Value::Array(items));
        let session_setup = |members: Members,
                             modes: &Option<SessionModeState>,
                             config_options: &[ConfigOption]| {
            members
                .maybe("modes", modes.as_ref().map(SessionModeState::value))
                .maybe(
                    "configOptions",
                    (!config_options.is_empty()).then(|| {
                        Value::Array(config_options.iter().map(ConfigOption::value).collect())
                    }),
                )
        };
        match self {
            Answer::Initialize {
                protocol_version,
                capabilities,
                auth_methods,
            } => Members::new()
                .with("protocolVersion", number((*protocol_version).into()))
                .with("agentCapabilities", capabilities.value())
                .with(
                    "authMethods",
                    Value::Array(auth_methods.iter().map(AuthMethod::value).collect()),
                ),
            Answer::Authenticate => Members::new(),
            Answer::NewSession {
                session_id,
                modes,
                config_options,
            } => session_setup(
                Members::new().with("sessionId", string(session_id)),
                modes,
                config_options,
            ),
            Answer::LoadSession {
                modes,
                config_options,
            } => session_setup(Members::new(), modes, config_options),
            Answer::SetMode => Members::new(),
            Answer::SetConfigOption { config_options } => list(
                "configOptions",
                config_options.iter().map(ConfigOption::value).collect(),
            ),
            Answer::Prompt { stop_reason } => Members::new().with("stopReason", *stop_reason),
            Answer::ListSessions { sessions } => list(
                "sessions",
                sessions.iter().map(SessionInfo::value).collect(),
            ),
            Answer::CloseSession => Members::new(),
            Answer::RequestPermission(outcome) => return outcome.value(),
            Answer::Agents(agents) => list("agents", agents.iter().map(AgentInfo::value).collect()),
            Answer::Runs(runs) => list("runs", runs.iter().map(RunInfo::value).collect()),
        }
        .into()
    }

    /// The result with transcript `_meta` attached. `ap/usage` and `ap/model`
    /// are allowed only on [`Answer::Prompt`].
    pub fn value_with_meta(&self, meta: &TranscriptMeta) -> Result<Value, Invalid> {
        let mut value = self.value();
        let extra = meta.members("result", matches!(self, Answer::Prompt { .. }))?;
        merge_meta(&mut value, extra, "result")?;
        Ok(value)
    }
}

fn read_answer(method: Method, result: &Object) -> Result<Answer, Invalid> {
    let session_setup = || {
        let modes = result
            .optional_object("modes")?
            .map(|modes| SessionModeState::read(&modes))
            .transpose()?;
        let config_options = result
            .optional_each("configOptions", ConfigOption::read)?
            .unwrap_or_default();
        Ok::<_, Invalid>((modes, config_options))
    };
    Ok(match method {
        Method::Initialize => Answer::Initialize {
            protocol_version: result.integer("protocolVersion", 0, u16::MAX.into())? as u16,
            capabilities: AgentCapabilities::read(result.optional_object("agentCapabilities")?)?,
            auth_methods: result
                .optional_each("authMethods", AuthMethod::read)?
                .unwrap_or_default(),
        },
        Method::Authenticate => Answer::Authenticate,
        Method::NewSession => {
            let session_id = result.string("sessionId")?;
            let (modes, config_options) = session_setup()?;
            Answer::NewSession {
                session_id,
                modes,
                config_options,
            }
        }
        Method::LoadSession => {
            let (modes, config_options) = session_setup()?;
            Answer::LoadSession {
                modes,
                config_options,
            }
        }
        Method::SetMode => Answer::SetMode,
        Method::SetConfigOption => Answer::SetConfigOption {
            config_options: result.each("configOptions", ConfigOption::read)?,
        },
        Method::Prompt => Answer::Prompt {
            stop_reason: result.name("stopReason", StopReason::from_name)?,
        },
        Method::ListSessions => Answer::ListSessions {
            sessions: result.each("sessions", SessionInfo::read)?,
        },
        Method::CloseSession => Answer::CloseSession,
        Method::RequestPermission => Answer::RequestPermission(Outcome::read(result)?),
        Method::Agents => Answer::Agents(result.each("agents", AgentInfo::read)?),
        Method::Runs => Answer::Runs(result.each("runs", RunInfo::read)?),
        Method::Cancel | Method::Update => {
            return Err(Invalid(format!("{} has no answer", method.name())));
        }
    })
}

impl Message {
    /// The message as JSON on one line, with no line feed at its end. It is
    /// refused as [`read`] would refuse it, if it is longer than
    /// [`MAX_MESSAGE`], or nests deeper than the JSON reader allows, as a
    /// tool's input can.
    pub fn write(&self) -> Result<String, Refusal> {
        self.write_with_meta(&TranscriptMeta::default())
    }

    /// The message as JSON on one line with transcript `_meta` attached to its
    /// `params` (or `result` for a successful answer). Refuses `ap/usage` and
    /// `ap/model` on requests, notifications, and non-turn answers, and refuses
    /// any `_meta` on an error response.
    pub fn write_with_meta(&self, meta: &TranscriptMeta) -> Result<String, Refusal> {
        let message = Members::new().with("jsonrpc", string("2.0"));
        let message = match self {
            Message::Request { id, request } => {
                let method = request.method();
                let invalid = |why| Refusal::Invalid {
                    id: Some(id.clone()),
                    method,
                    why,
                };
                let extra = meta.members("params", false).map_err(invalid)?;
                let params = match (request.params(), extra.is_empty()) {
                    (Some(mut params), false) => {
                        merge_meta(&mut params, extra, "params").map_err(invalid)?;
                        Some(params)
                    }
                    (None, false) => Some(Members::new().with("_meta", extra).into()),
                    (params, true) => params,
                };
                message
                    .with("id", id.value())
                    .with("method", string(method.name()))
                    .maybe("params", params)
            }
            Message::Notification(notification) => {
                let method = notification.method();
                let invalid = |why| Refusal::Invalid {
                    id: None,
                    method,
                    why,
                };
                let extra = meta.members("params", false).map_err(invalid)?;
                let mut params = notification.params().ok_or(Refusal::NotJson)?;
                merge_meta(&mut params, extra, "params").map_err(invalid)?;
                message
                    .with("method", string(method.name()))
                    .with("params", params)
            }
            Message::Response { id, result } => {
                let message = message.with("id", id.value());
                match result {
                    Ok(result) => {
                        let mut result = result.clone();
                        if !meta.is_empty() {
                            let extra = meta
                                .members("result", is_turn_answer(&result))
                                .map_err(|_| Refusal::NotMessage)?;
                            merge_meta(&mut result, extra, "result")
                                .map_err(|_| Refusal::NotMessage)?;
                        }
                        message.with("result", result)
                    }
                    Err(error) => {
                        if !meta.is_empty() {
                            return Err(Refusal::NotMessage);
                        }
                        message.with(
                            "error",
                            Members::new()
                                .with("code", number(error.code.into()))
                                .with("message", string(&error.message))
                                .maybe("data", error.data.clone()),
                        )
                    }
                }
            }
        };
        let text = extensions::json::line(&message.into()).ok_or(Refusal::NotJson)?;
        match text.len() {
            0..=MAX_MESSAGE => Ok(text),
            _ => Err(Refusal::TooLong),
        }
    }
}

/// Whether `result` carries a valid ACP `stopReason`, identifying it as a
/// turn's answer (`session/prompt` response).
fn is_turn_answer(result: &Value) -> bool {
    result
        .get("stopReason")
        .and_then(Value::as_str)
        .and_then(StopReason::from_name)
        .is_some()
}
