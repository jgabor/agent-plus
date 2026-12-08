//! A session: a run whose harness takes one prompt after another, as
//! SPEC.md's `Sessions` says, in ACP's messages, which cross between the
//! host and the guest one to a frame, as [`ToGuest::Acp`] and
//! [`ToHost::Acp`].
//!
//! A driver passes them between the host and the harness, and does no I/O
//! itself. [`PassThrough`] drives a harness that speaks ACP itself, on its
//! standard input and output, one message to a line. The guest agent is
//! that harness's ACP client: it sends `initialize` and `session/new`
//! itself, with the run's working directory as `cwd`, and offers the
//! harness no files and no terminals, which an `initialize` without the
//! client's capabilities says. What the host sends waits until the
//! harness's session is open.
//!
//! Then the driver passes the host's prompts and cancels to the harness,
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

use acp::{
    Answer, Error, Id, MAX_MESSAGE, Message, Method, NewSession, Notification, Refusal, Request,
    VERSION, Value,
};

/// What a driver sends, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// A line for the harness's standard input, with its line feed.
    Harness(Vec<u8>),
    /// A message for the host, with no line feed.
    Host(Vec<u8>),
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
    /// The harness's output since its last line feed, or `None` while the
    /// rest of a line too long to be a message is skipped.
    line: Option<Vec<u8>>,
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
            line: Some(Vec::new()),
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

    /// What a message from the host sends.
    pub fn from_host(&mut self, message: &[u8]) -> Vec<Out> {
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

    /// What the end of the host's input sends: the end of the harness's,
    /// at once, or once its session opens and what the host sent reaches
    /// it. A session that can't open has ended the harness's input already,
    /// and a harness that never answers keeps its input until the host
    /// stops the run.
    pub fn end(&mut self) -> Vec<Out> {
        self.ended = true;
        match self.stage {
            Stage::Open(_) => vec![Out::End],
            Stage::Initializing | Stage::Opening | Stage::Failed => Vec::new(),
        }
    }

    /// What the harness's output sends, in whatever parts it comes.
    pub fn from_harness(&mut self, mut output: &[u8]) -> Vec<Out> {
        let mut sent = Vec::new();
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
                if let Some(line) = self.line.replace(Vec::new()) {
                    sent.extend(self.message(&line));
                }
            }
        }
        sent
    }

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
                    Ok(Ok(Answer::NewSession { session_id })) => {
                        self.stage = Stage::Open(session_id);
                        let held = std::mem::take(&mut self.held);
                        let mut sent: Vec<Out> = (held.iter())
                            .flat_map(|message| self.from_host(message))
                            .collect();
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

/// `message` as a line for the harness, or nothing if it is too long to
/// write.
fn to_harness(message: &Message) -> Option<Out> {
    let line = message.write().ok()?;
    Some(Out::Harness(format!("{line}\n").into_bytes()))
}

/// `message` for the host, or nothing if it is too long to write.
fn to_host(message: &Message) -> Option<Out> {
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
