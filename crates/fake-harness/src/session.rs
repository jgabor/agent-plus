//! Codex's structured mode, in which the harness speaks ACP itself on
//! standard input and output, one message to a line, as an agent that
//! SPEC.md calls "a harness that speaks ACP itself" does.
//!
//! It answers `initialize` with ACP's version 1 and none of its
//! capabilities, and `session/new` with a new session's ID, once it has
//! moved to the `cwd` that it names. It answers `session/prompt` once it
//! has taken the steps in the prompt's text, as it takes those in a prompt
//! outside a session, which [`steps`] says. The turn's first update is the
//! report it prints outside a session, as an agent's message. Each step is
//! a tool call, titled by its line: a `tool_call` once the step says
//! something, asks something, or ends, then a `tool_call_update` with all
//! it has said for each line it says, and one that says whether it
//! completed or failed when it ends. A step that fails stops the turn, and
//! the prompt's answer is an error that says why.
//!
//! A `session/cancel` stops the turn once its step ends, and at once while
//! `ask` or `request` waits for its answer, and the prompt's answer says
//! that it was cancelled. So does a permission request's answer that says
//! so. Any other request gets an error. The harness stays open between
//! turns, and exits once its standard input closes.

use crate::steps::{self, Turn};
use acp::{
    AgentCapabilities, Answer, ConfigOption, ConfigOptionKind, ConfigSelectOption,
    ConfigSelectOptions, Content, Error, Id, Message, Method, Notification, OptionKind, Outcome,
    PermissionOption, Refusal, Request, RequestPermission, SessionUpdate, StopReason, ToolCall,
    ToolCallUpdate, ToolContent, ToolKind, ToolStatus, VERSION, Value,
};
use extensions::json;
use std::env;
use std::fs;
use std::io::{self, BufRead, Write};
use std::sync::mpsc::{self, Receiver};
use std::thread;

/// The IDs of the options that `ask` offers.
const ALLOW: &str = "allow";
const REJECT: &str = "reject";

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
    let mut client = Client {
        received,
        sent: 0,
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

/// What the harness knows of its client.
struct Client {
    received: Receiver<Vec<u8>>,
    /// The ID of the last request that the harness sent.
    sent: i64,
    /// The IDs of the sessions it started.
    sessions: Vec<String>,
    /// How many tool calls it has started.
    calls: u64,
}

impl Client {
    fn answer(&mut self, request: Request, arguments: &[String]) -> Result<Value, Error> {
        let answer = match request {
            Request::Initialize { .. } => Answer::Initialize {
                protocol_version: VERSION,
                capabilities: AgentCapabilities::default(),
            },
            Request::NewSession(new) => {
                env::set_current_dir(&new.cwd).map_err(|e| {
                    error(
                        Error::INVALID_PARAMS,
                        format!("couldn't move to {}: {e}", new.cwd),
                    )
                })?;
                let session_id = format!("fake-{}", self.sessions.len() + 1);
                self.sessions.push(session_id.clone());
                let config_options = reported_model()
                    .map(|model| {
                        vec![ConfigOption {
                            id: "model".to_owned(),
                            name: "Model".to_owned(),
                            description: None,
                            category: Some("model".to_owned()),
                            kind: ConfigOptionKind::Select {
                                current_value: model.clone(),
                                options: ConfigSelectOptions::Ungrouped(vec![ConfigSelectOption {
                                    value: model.clone(),
                                    name: model,
                                    description: None,
                                }]),
                            },
                        }]
                    })
                    .unwrap_or_default();
                Answer::NewSession {
                    session_id,
                    config_options,
                }
            }
            Request::Prompt { session_id, prompt } if self.sessions.contains(&session_id) => {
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
        let report = Content::Text(crate::report(arguments, Some(&text)));
        self.update(session, SessionUpdate::AgentMessage(report));
        let mut turn = Taking {
            client: self,
            session,
            step: None,
            cancelled: false,
        };
        let taken = steps::take(&text, arguments, &mut turn);
        let stop_reason = match (turn.cancelled, taken) {
            (true, _) => StopReason::Cancelled,
            (false, Ok(())) => StopReason::EndTurn,
            (false, Err(why)) => return Err(error(Error::INTERNAL, why)),
        };
        Ok(Answer::Prompt { stop_reason }.value())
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

/// The model this session reports in `session/new`'s `configOptions`, if
/// configured: the contents of `FAKE_HARNESS_MODEL_FILE` (with one trailing
/// newline stripped, so internal newlines and spaces stay intact), or else
/// `FAKE_HARNESS_MODEL`.
fn reported_model() -> Option<String> {
    if let Some(path) = env::var_os("FAKE_HARNESS_MODEL_FILE") {
        let text = fs::read_to_string(path).ok()?;
        let model = text.strip_suffix('\n').unwrap_or(&text);
        return Some(model.to_owned());
    }
    env::var("FAKE_HARNESS_MODEL").ok()
}

/// A line on standard output, which a client may wait for.
fn write_line(line: &str) {
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{line}").and_then(|()| stdout.flush());
}

fn error(code: i32, message: String) -> Error {
    Error {
        code,
        message,
        data: None,
    }
}

/// A turn as it takes its steps.
struct Taking<'a> {
    client: &'a mut Client,
    session: &'a str,
    /// The step it takes.
    step: Option<Step>,
    cancelled: bool,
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

    fn holds_output(&self) -> bool {
        true
    }
}
