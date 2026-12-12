//! A session: a run whose harness takes one prompt after another, as
//! SPEC.md's `Sessions` says, in ACP's messages, which cross between the
//! host and the guest one to a frame, as [`ToGuest::Acp`] and
//! [`ToHost::Acp`].
//!
//! A driver passes them between the host and the harness, and does no I/O
//! itself. [`start`] makes the one that a [`Driver`] names. [`Claude`]
//! drives Claude Code, and [`Codex`] drives Codex, as their modules say.
//!
//! [`PassThrough`] drives a harness that speaks ACP itself, on its standard
//! input and output, one message to a line. It is that harness's ACP
//! client: it sends `initialize` and `session/new` itself, with the run's
//! working directory as `cwd`, and offers the harness no files and no
//! terminals, which an `initialize` without the client's capabilities says.
//! What the host sends waits until the harness's session is open.
//!
//! Then it passes the host's prompts and cancels to the harness,
//! each for the harness's session, and the host's answer to each of the
//! harness's permission requests. When the host's input ends, so does the
//! harness's, once what the host sent has reached it. It passes to the
//! host only a session's update, a permission request, and the answer to
//! one of the host's prompts, each as the harness wrote it. It answers
//! every other request from the harness with an error, and drops
//! everything else that either side sends.
//!
//! [`ToGuest::Acp`]: crate::protocol::ToGuest::Acp
//! [`ToHost::Acp`]: crate::protocol::ToHost::Acp

use crate::claude::Claude;
use crate::codex::Codex;
use crate::protocol::Driver;
use acp::{
    Answer, ConfigOption, Content, Error, Id, MAX_MESSAGE, Message, Method, NewSession,
    Notification, OptionKind, Outcome, PermissionOption, Refusal, Request, RequestPermission,
    Resource, SessionUpdate, StopReason, ToolCall, ToolCallUpdate, VERSION, Value,
};
use extensions::json;

/// What each side of a session sends a driver, and what that sends.
pub trait Drive {
    /// What a message from the host sends.
    fn host_message(&mut self, message: &[u8]) -> Vec<Out>;
    /// What the end of the host's input sends.
    fn host_ended(&mut self) -> Vec<Out>;
    /// What the harness's output sends, in whatever parts it comes.
    fn harness_output(&mut self, output: &[u8]) -> Vec<Out>;
}

/// The driver that `driver` names, for a session whose working directory
/// is `cwd`, and what it sends first.
pub fn start(driver: Driver, cwd: &str) -> (Box<dyn Drive>, Vec<Out>) {
    match driver {
        Driver::PassThrough => {
            let (driver, sent) = PassThrough::new(cwd);
            (Box::new(driver), sent)
        }
        Driver::Claude => (Box::new(Claude::new()), Vec::new()),
        Driver::Codex => {
            let (driver, sent) = Codex::new(cwd);
            (Box::new(driver), sent)
        }
    }
}

/// What a driver sends, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// A line for the harness's standard input, with its line feed.
    Harness(Vec<u8>),
    /// A message for the host, with no line feed.
    Host(Vec<u8>),
    /// The model that the harness reported as the session started.
    Model(String),
    /// The session couldn't open, for this reason, and the harness's input
    /// ends.
    Failed(String),
    /// The harness's input ends.
    End,
}

/// The driver for a harness that speaks ACP itself.
pub struct PassThrough {
    stage: Stage,
    cwd: String,
    /// What the host sent before the harness's session opened, in order.
    held: Vec<Vec<u8>>,
    /// The IDs of the host's prompts that the harness hasn't answered.
    prompts: Vec<Id>,
    /// The IDs of the harness's permission requests that the host hasn't
    /// answered.
    asked: Vec<Id>,
    lines: Lines,
    /// Whether the host's input has ended.
    ended: bool,
}

enum Stage {
    /// `initialize` waits for its answer.
    Initializing,
    /// `session/new` waits for its answer.
    Opening,
    /// The harness's session is open, with this ID.
    Open(String),
    /// The session couldn't open.
    Failed,
}

/// The IDs of the driver's own requests to the harness. The host's come
/// only once both are answered.
const INITIALIZE: i64 = 0;
const NEW_SESSION: i64 = 1;

impl PassThrough {
    /// A driver for a session whose working directory is `cwd`, and what it
    /// sends first.
    pub fn new(cwd: &str) -> (PassThrough, Vec<Out>) {
        let driver = PassThrough {
            stage: Stage::Initializing,
            cwd: cwd.to_owned(),
            held: Vec::new(),
            prompts: Vec::new(),
            asked: Vec::new(),
            lines: Lines::new(),
            ended: false,
        };
        let initialize = Message::Request {
            id: Id::Number(INITIALIZE),
            request: Request::Initialize {
                protocol_version: VERSION,
            },
        };
        (driver, to_harness(&initialize).into_iter().collect())
    }
}

impl Drive for PassThrough {
    fn host_message(&mut self, message: &[u8]) -> Vec<Out> {
        let session = match &self.stage {
            Stage::Open(session) => session.clone(),
            Stage::Initializing | Stage::Opening => {
                self.held.push(message.to_vec());
                return Vec::new();
            }
            Stage::Failed => return Vec::new(),
        };
        let sent = match acp::read(message) {
            Ok(Message::Request {
                id,
                request: Request::Prompt { prompt, .. },
            }) => {
                let prompt = Message::Request {
                    id: id.clone(),
                    request: Request::Prompt {
                        session_id: session,
                        prompt,
                    },
                };
                match to_harness(&prompt) {
                    Some(sent) => {
                        self.prompts.push(id);
                        Some(sent)
                    }
                    None => to_host(&refusal(
                        id,
                        Error::INVALID_REQUEST,
                        "the prompt is longer than ACP allows, once it names the harness's session",
                    )),
                }
            }
            Ok(Message::Notification(Notification::Cancel { .. })) => {
                let cancel = Notification::Cancel {
                    session_id: session,
                };
                to_harness(&Message::Notification(cancel))
            }
            Ok(Message::Response { id, result }) => {
                let asked = self.asked.iter().position(|asked| *asked == id);
                asked.and_then(|at| {
                    self.asked.remove(at);
                    to_harness(&Message::Response { id, result })
                })
            }
            _ => None,
        };
        sent.into_iter().collect()
    }

    /// The end of the harness's input, at once, or once its session opens
    /// and what the host sent reaches it. A session that can't open has
    /// ended the harness's input already, and a harness that never answers
    /// keeps its input until the host stops the run.
    fn host_ended(&mut self) -> Vec<Out> {
        self.ended = true;
        match self.stage {
            Stage::Open(_) => vec![Out::End],
            Stage::Initializing | Stage::Opening | Stage::Failed => Vec::new(),
        }
    }

    fn harness_output(&mut self, output: &[u8]) -> Vec<Out> {
        let lines = self.lines.split(output);
        lines.iter().flat_map(|line| self.message(line)).collect()
    }
}

impl PassThrough {
    /// What one message from the harness sends.
    fn message(&mut self, bytes: &[u8]) -> Vec<Out> {
        let open = matches!(self.stage, Stage::Open(_));
        let sent = match acp::read(bytes) {
            Ok(Message::Response { id, result }) => return self.answered(bytes, id, result),
            Ok(Message::Notification(Notification::Update { .. })) if open => {
                Some(Out::Host(bytes.to_vec()))
            }
            Ok(Message::Request {
                id,
                request: Request::RequestPermission(_),
            }) if open => {
                self.asked.push(id);
                Some(Out::Host(bytes.to_vec()))
            }
            Ok(Message::Request { id, request }) => {
                let why = format!("ap doesn't answer {}", request.method().name());
                to_harness(&refusal(id, Error::METHOD_NOT_FOUND, &why))
            }
            Err(Refusal::UnknownMethod {
                id: Some(id),
                method,
            }) => {
                let why = format!("ap doesn't answer {method}");
                to_harness(&refusal(id, Error::METHOD_NOT_FOUND, &why))
            }
            Err(Refusal::Invalid {
                id: Some(id), why, ..
            }) => to_harness(&refusal(id, Error::INVALID_PARAMS, &why.0)),
            _ => None,
        };
        sent.into_iter().collect()
    }

    /// What the harness's answer to a request sends: an answer to one of
    /// the driver's own goes on with the session's start, and one to a
    /// prompt of the host's goes to the host as it is.
    fn answered(&mut self, bytes: &[u8], id: Id, result: Result<Value, Error>) -> Vec<Out> {
        match (&self.stage, id) {
            (Stage::Initializing, Id::Number(INITIALIZE)) => {
                match result.map(|result| Answer::read(Method::Initialize, &result)) {
                    Ok(Ok(Answer::Initialize {
                        protocol_version: VERSION,
                        ..
                    })) => self.open(),
                    Ok(Ok(Answer::Initialize {
                        protocol_version, ..
                    })) => self.fail(format!(
                        "the harness speaks ACP version {protocol_version}, not {VERSION}"
                    )),
                    Ok(answer) => {
                        let why = answer.err().map(|why| why.0).unwrap_or_default();
                        self.fail(format!(
                            "the harness's answer to initialize isn't ACP's: {why}"
                        ))
                    }
                    Err(error) => {
                        self.fail(format!("the harness refused initialize: {}", error.message))
                    }
                }
            }
            (Stage::Opening, Id::Number(NEW_SESSION)) => {
                match result.map(|result| Answer::read(Method::NewSession, &result)) {
                    Ok(Ok(Answer::NewSession {
                        session_id,
                        config_options,
                    })) => {
                        self.stage = Stage::Open(session_id);
                        let mut sent: Vec<Out> = config_options
                            .iter()
                            .find_map(ConfigOption::model)
                            .map(|model| Out::Model(model.to_owned()))
                            .into_iter()
                            .collect();
                        let held = std::mem::take(&mut self.held);
                        sent.extend(held.iter().flat_map(|message| self.host_message(message)));
                        sent.extend(self.ended.then_some(Out::End));
                        sent
                    }
                    Ok(answer) => {
                        let why = answer.err().map(|why| why.0).unwrap_or_default();
                        self.fail(format!(
                            "the harness's answer to session/new isn't ACP's: {why}"
                        ))
                    }
                    Err(error) => self.fail(format!(
                        "the harness couldn't start a session: {}",
                        error.message
                    )),
                }
            }
            (Stage::Open(_), id) => match self.prompts.iter().position(|prompt| *prompt == id) {
                Some(at) => {
                    self.prompts.remove(at);
                    vec![Out::Host(bytes.to_vec())]
                }
                None => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// Asks the harness for a session in the working directory.
    fn open(&mut self) -> Vec<Out> {
        let open = Message::Request {
            id: Id::Number(NEW_SESSION),
            request: Request::NewSession(NewSession {
                cwd: self.cwd.clone(),
                mcp_servers: Vec::new(),
                additional_directories: Vec::new(),
                system_prompt: None,
                agent: None,
                network: Vec::new(),
                share: true,
            }),
        };
        match to_harness(&open) {
            Some(sent) => {
                self.stage = Stage::Opening;
                vec![sent]
            }
            None => self.fail("the working directory is longer than ACP allows".to_owned()),
        }
    }

    fn fail(&mut self, why: String) -> Vec<Out> {
        self.stage = Stage::Failed;
        self.held.clear();
        vec![Out::Failed(why)]
    }
}

/// A harness's output, cut into lines. A line longer than an ACP message
/// is skipped, so a driver never holds more than one message's bytes.
pub(crate) struct Lines {
    /// The output since its last line feed, or `None` while the rest of a
    /// line that is too long is skipped.
    line: Option<Vec<u8>>,
}

impl Lines {
    pub(crate) fn new() -> Lines {
        Lines {
            line: Some(Vec::new()),
        }
    }

    /// Each line that `output` ends, without its line feed.
    pub(crate) fn split(&mut self, mut output: &[u8]) -> Vec<Vec<u8>> {
        let mut lines = Vec::new();
        while !output.is_empty() {
            let end = output.iter().position(|byte| *byte == b'\n');
            let (part, rest) = output.split_at(end.unwrap_or(output.len()));
            if let Some(line) = &mut self.line {
                match line.len() + part.len() > MAX_MESSAGE {
                    true => self.line = None,
                    false => line.extend_from_slice(part),
                }
            }
            output = rest;
            if let Some((_, rest)) = output.split_first() {
                output = rest;
                lines.extend(self.line.replace(Vec::new()));
            }
        }
        lines
    }
}

/// `message` as a line for the harness, or nothing if it is too long to
/// write.
fn to_harness(message: &Message) -> Option<Out> {
    let line = message.write().ok()?;
    Some(Out::Harness(format!("{line}\n").into_bytes()))
}

/// `message` for the host, or nothing if it is too long to write.
pub(crate) fn to_host(message: &Message) -> Option<Out> {
    Some(Out::Host(message.write().ok()?.into_bytes()))
}

/// The error that answers the request `id`.
fn refusal(id: Id, code: i32, why: &str) -> Message {
    let error = Error {
        code,
        message: why.to_owned(),
        data: None,
    };
    Message::Response {
        id,
        result: Err(error),
    }
}

/// What a translating driver sends, with nothing more for the harness once
/// it has sent [`Out::End`].
#[derive(Default)]
pub(crate) struct Closing {
    closed: bool,
}

impl Closing {
    /// `sent`, without what would reach the harness once its input has
    /// ended.
    pub(crate) fn pass(&mut self, sent: Vec<Out>) -> Vec<Out> {
        let open = |out: &Out| {
            let kept = !self.closed || matches!(out, Out::Host(_) | Out::Model(_));
            self.closed |= matches!(out, Out::End);
            kept
        };
        sent.into_iter().filter(open).collect()
    }
}

/// What one block of a prompt reaches a translating driver's harness as:
/// text, a link's address, or a file's text, inside a tag that names it.
pub(crate) fn prompt_text(content: &Content) -> String {
    match content {
        Content::Text(said) => said.clone(),
        Content::Link { uri, .. } | Content::Resource(Resource::Blob { uri, .. }) => uri.clone(),
        Content::Resource(Resource::Text { uri, text, .. }) => {
            format!("<context ref=\"{uri}\">\n{text}\n</context>")
        }
    }
}

/// The answer to the prompt `id`.
pub(crate) fn answer(id: Id, stopped: Result<StopReason, Error>) -> Option<Out> {
    let result = stopped.map(|stop_reason| Answer::Prompt { stop_reason }.value());
    to_host(&Message::Response { id, result })
}

/// A session's update, for the host.
pub(crate) fn update(update: SessionUpdate) -> Option<Out> {
    to_host(&Message::Notification(Notification::Update {
        session_id: String::new(),
        update,
    }))
}

/// A tool call's update, or, if that is too long for a message, the same
/// with no content and no input.
pub(crate) fn call_update(call: SessionUpdate) -> Option<Out> {
    let bare = match &call {
        SessionUpdate::ToolCall(call) => SessionUpdate::ToolCall(ToolCall {
            content: Vec::new(),
            raw_input: None,
            ..call.clone()
        }),
        SessionUpdate::ToolCallUpdate(call) => SessionUpdate::ToolCallUpdate(bare(call)),
        other => other.clone(),
    };
    update(call).or_else(|| update(bare))
}

/// `call`, with no content and no input.
fn bare(call: &ToolCallUpdate) -> ToolCallUpdate {
    ToolCallUpdate {
        content: call.content.as_ref().map(|_| Vec::new()),
        raw_input: None,
        ..call.clone()
    }
}

/// The options of a harness's question about a tool call: allow it once,
/// always too if `always`, or reject it.
pub(crate) fn options(always: bool) -> Vec<PermissionOption> {
    let option = |kind: OptionKind, name: &str| PermissionOption {
        id: kind.name().to_owned(),
        name: name.to_owned(),
        kind,
    };
    let mut options = vec![option(OptionKind::AllowOnce, "Allow")];
    if always {
        options.push(option(OptionKind::AllowAlways, "Always allow"));
    }
    options.push(option(OptionKind::RejectOnce, "Reject"));
    options
}

/// The request `id` that asks the host about the tool call `call`, or, if
/// that is too long for a message, about the same call with no content
/// and no input. Nothing, if even that is too long.
pub(crate) fn ask(id: i64, call: ToolCallUpdate, options: Vec<PermissionOption>) -> Option<Out> {
    let request = |tool_call| Message::Request {
        id: Id::Number(id),
        request: Request::RequestPermission(RequestPermission {
            session_id: String::new(),
            tool_call,
            options: options.clone(),
        }),
    };
    let bare = bare(&call);
    to_host(&request(call)).or_else(|| to_host(&request(bare)))
}

/// The kind of the option that the host's answer `result` to a question
/// chose, if it chose one.
pub(crate) fn chosen(result: Result<Value, Error>) -> Option<OptionKind> {
    let chosen = result.map(|result| Answer::read(Method::RequestPermission, &result));
    match chosen {
        Ok(Ok(Answer::RequestPermission(Outcome::Selected(option)))) => {
            OptionKind::from_name(&option)
        }
        _ => None,
    }
}

/// `value` as a line for a translating driver's harness, or nothing if it
/// nests too deep to write.
pub(crate) fn json_line(value: &Value) -> Option<Out> {
    let line = json::line(value)?;
    Some(Out::Harness(format!("{line}\n").into_bytes()))
}

/// A JSON object with `members`, in order.
pub(crate) fn object(members: Vec<(&str, Value)>) -> Value {
    let members = members.into_iter();
    Value::Object(
        members
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

pub(crate) fn text(text: &str) -> Value {
    Value::String(text.to_owned())
}

/// The string that `value` holds as `key`, if it is one.
pub(crate) fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_keeps_host_and_model_outputs_after_end_and_drops_harness_writes() {
        let mut closing = Closing::default();
        let kept = closing.pass(vec![
            Out::Harness(b"first\n".to_vec()),
            Out::End,
            Out::Harness(b"dropped\n".to_vec()),
            Out::Model("claude-opus-5-5".to_owned()),
            Out::Host(b"msg".to_vec()),
            Out::End,
        ]);
        assert_eq!(
            kept,
            vec![
                Out::Harness(b"first\n".to_vec()),
                Out::End,
                Out::Model("claude-opus-5-5".to_owned()),
                Out::Host(b"msg".to_vec()),
            ]
        );
    }
}
