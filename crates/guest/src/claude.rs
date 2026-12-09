//! The driver for Claude Code in a session, as SPEC.md's `ap acp` says.
//! Claude Code runs as `claude -p`, with `stream-json` for its input and
//! its output and `--permission-prompt-tool stdio`, and writes one JSON
//! object to a line. The driver translates between those and ACP's
//! messages.
//!
//! Each of the host's prompts goes to Claude Code as a user message, once
//! the turn before it has ended with Claude Code's `result`, so that each
//! prompt has its own turn and its own answer. The prompt's text, links,
//! and files all reach Claude Code as text. A `session/cancel` interrupts
//! the turn, and the prompts that wait behind it end as cancelled at once.
//! When the host's input ends, so does Claude Code's, once every prompt
//! that waits has reached it, and nothing more reaches Claude Code.
//!
//! The main agent's text and thinking become `agent_message_chunk` and
//! `agent_thought_chunk`. Each tool call, a subagent's too, becomes a
//! `tool_call` when the model makes it, and a `tool_call_update` that
//! holds its result when it ends. A call to `Edit`, `Write`, or
//! `NotebookEdit` ends with a `diff` of its file, and a call that fails
//! holds only its error. `Edit`'s starts with the text it replaces, and the
//! others' with none, because a `diff` with no old text is a new file, and
//! only the end says what `Write` replaced. A call to `TodoWrite`, `TaskCreate`, or `TaskUpdate`
//! becomes a `plan` instead, once it succeeds, with each entry's priority
//! `medium`. A `result` answers the prompt with its stop reason, or with an
//! error that holds Claude Code's message.
//!
//! Claude Code's question about a tool call becomes a
//! `session/request_permission`, and the host's answer becomes Claude
//! Code's allow or deny. A question that wants more than a yes or a no is
//! denied at once, and an MCP server's form or link is declined. Every
//! other request from Claude Code gets an error, and the driver drops
//! everything else that either side sends.

use crate::session::{Drive, Lines, Out, to_host};
use acp::{
    Answer, Content, Error, Id, MAX_MESSAGE, Message, Method, Notification, OptionKind, Outcome,
    PermissionOption, PlanEntry, PlanStatus, Priority, Request, RequestPermission, Resource,
    SessionUpdate, StopReason, ToolCall, ToolCallUpdate, ToolContent, ToolKind, ToolStatus, Value,
};
use extensions::json;
use std::collections::{BTreeMap, VecDeque};

/// The tools whose calls make a plan, and are no tool call of their own.
const PLAN_TOOLS: [&str; 3] = ["TodoWrite", "TaskCreate", "TaskUpdate"];

/// What Claude Code's model reads when a question is denied because it
/// wants more than a yes or a no.
const DECLINED: &str = "ap can ask its client only for a yes or a no, so it declined this question";

/// What Claude Code's model reads when the client refuses a tool call.
const REFUSED: &str = "The user refused this tool call";

/// What Claude Code's model reads when `ap` can't pass a question about a
/// tool call, or its answer, on.
const UNSENT: &str =
    "ap couldn't pass this question or its answer on, so it refused this tool call";

/// The driver for Claude Code.
pub struct Claude {
    lines: Lines,
    /// The host's prompts that wait for the turn before them, each with
    /// its user message for Claude Code.
    queued: VecDeque<(Id, Vec<u8>)>,
    /// The prompt whose turn runs, and whether the host cancelled it.
    turn: Option<(Id, bool)>,
    /// The tool calls of the turn that haven't ended, by Claude Code's ID.
    calls: BTreeMap<String, Call>,
    /// Claude Code's questions that the host hasn't answered, by the ID of
    /// the driver's request to the host.
    asked: BTreeMap<i64, Asked>,
    /// The ID of the driver's last request, to either side.
    sent: i64,
    /// The tasks that `TaskCreate` made, with each one's ID, in order.
    tasks: Vec<(String, PlanEntry)>,
    /// Whether the host's input has ended.
    ended: bool,
    /// Whether Claude Code's input has ended, so that nothing more reaches
    /// it.
    closed: bool,
}

/// A tool call that the model made.
struct Call {
    name: String,
    input: Value,
}

/// A question of Claude Code's about a tool call.
struct Asked {
    /// The ID of Claude Code's request.
    request: Value,
    /// The tool call's input, which an allow gives back.
    input: Value,
    /// The rules that Claude Code suggests, which `allow_always` adds.
    suggestions: Value,
}

impl Claude {
    pub fn new() -> Claude {
        Claude {
            lines: Lines::new(),
            queued: VecDeque::new(),
            turn: None,
            calls: BTreeMap::new(),
            asked: BTreeMap::new(),
            sent: 0,
            tasks: Vec::new(),
            ended: false,
            closed: false,
        }
    }
}

impl Default for Claude {
    fn default() -> Claude {
        Claude::new()
    }
}

impl Drive for Claude {
    fn host_message(&mut self, message: &[u8]) -> Vec<Out> {
        let sent = self.message(message);
        self.closing(sent)
    }

    fn host_ended(&mut self) -> Vec<Out> {
        self.ended = true;
        let sent = match self.queued.is_empty() {
            true => vec![Out::End],
            false => Vec::new(),
        };
        self.closing(sent)
    }

    fn harness_output(&mut self, output: &[u8]) -> Vec<Out> {
        let lines = self.lines.split(output);
        let sent = lines.iter().flat_map(|line| self.line(line)).collect();
        self.closing(sent)
    }
}

impl Claude {
    /// `sent`, without what would reach Claude Code once its input has
    /// ended.
    fn closing(&mut self, sent: Vec<Out>) -> Vec<Out> {
        let open = |out: &Out| {
            let kept = !self.closed || matches!(out, Out::Host(_));
            self.closed |= matches!(out, Out::End);
            kept
        };
        sent.into_iter().filter(open).collect()
    }

    /// What a message from the host sends.
    fn message(&mut self, message: &[u8]) -> Vec<Out> {
        match acp::read(message) {
            Ok(Message::Request {
                id,
                request: Request::Prompt { prompt, .. },
            }) => {
                self.queued.push_back((id, user_message(&prompt)));
                match self.turn {
                    None => self.next_turn(),
                    Some(_) => Vec::new(),
                }
            }
            Ok(Message::Notification(Notification::Cancel { .. })) => self.cancel(),
            Ok(Message::Response {
                id: Id::Number(id),
                result,
            }) => match self.asked.remove(&id) {
                Some(asked) => answered(asked, result).into_iter().collect(),
                None => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// Sends Claude Code the prompt that waits first, if there is one, and
    /// ends its input once none waits and the host's has ended.
    fn next_turn(&mut self) -> Vec<Out> {
        let mut sent = Vec::new();
        if let Some((id, line)) = self.queued.pop_front() {
            self.turn = Some((id, false));
            sent.push(Out::Harness(line));
            if self.queued.is_empty() && self.ended {
                sent.push(Out::End);
            }
        }
        sent
    }

    /// Interrupts the turn, and ends each prompt that waits as cancelled.
    fn cancel(&mut self) -> Vec<Out> {
        let mut sent: Vec<Out> = (self.queued.drain(..))
            .filter_map(|(id, _)| answer(id, Ok(StopReason::Cancelled)))
            .collect();
        if let Some((_, cancelled @ false)) = &mut self.turn {
            *cancelled = true;
            self.sent += 1;
            let interrupt = object(vec![
                ("type", text("control_request")),
                ("request_id", text(&format!("ap-{}", self.sent))),
                ("request", object(vec![("subtype", text("interrupt"))])),
            ]);
            sent.extend(to_harness(&interrupt));
        }
        sent
    }

    /// What one line of Claude Code's sends. A line that names a member
    /// twice sends nothing, as ACP's reader takes no such message.
    fn line(&mut self, line: &[u8]) -> Vec<Out> {
        let message = json::object(line, MAX_MESSAGE);
        let Some(message) = message.ok().filter(|message| message.repeated().is_none()) else {
            return Vec::new();
        };
        let blocks = || {
            let content = message
                .get("message")
                .and_then(|inner| inner.get("content"));
            content.and_then(Value::as_array).unwrap_or_default()
        };
        match string(&message, "type") {
            Some("assistant") => {
                // A subagent's text and thinking are its own, and only its
                // tool calls are the turn's.
                let main = matches!(message.get("parent_tool_use_id"), None | Some(Value::Null));
                (blocks().iter())
                    .filter_map(|block| self.said(block, main))
                    .collect()
            }
            Some("user") => {
                let output = message.get("tool_use_result");
                (blocks().iter())
                    .filter_map(|block| self.tool_result(block, output))
                    .collect()
            }
            Some("result") => self.finished(&message),
            Some("control_request") => self.asks(&message),
            Some("control_cancel_request") => {
                let request = message.get("request_id");
                self.asked
                    .retain(|_, asked| Some(&asked.request) != request);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// What one block of the model's message sends.
    fn said(&mut self, block: &Value, main: bool) -> Option<Out> {
        let chunk = |key| {
            let said = string(block, key).filter(|said| !said.is_empty())?;
            Some(Content::Text(said.to_owned()))
        };
        match string(block, "type")? {
            "text" if main => update(SessionUpdate::AgentMessage(chunk("text")?)),
            "thinking" if main => update(SessionUpdate::AgentThought(chunk("thinking")?)),
            "tool_use" => {
                let id = string(block, "id")?.to_owned();
                let name = string(block, "name")?.to_owned();
                let input = block.get("input").cloned().unwrap_or(Value::Null);
                let call = PLAN_TOOLS
                    .iter()
                    .all(|tool| *tool != name)
                    .then(|| started(&id, &name, &input));
                self.calls.insert(id, Call { name, input });
                call_update(SessionUpdate::ToolCall(call?))
            }
            _ => None,
        }
    }

    /// What the result of a tool call sends. `output` is what Claude Code
    /// gives beside it, such as a file's content before `Write`.
    fn tool_result(&mut self, block: &Value, output: Option<&Value>) -> Option<Out> {
        if string(block, "type")? != "tool_result" {
            return None;
        }
        let id = string(block, "tool_use_id")?;
        let failed = matches!(block.get("is_error"), Some(Value::Bool(true)));
        let call = self.calls.remove(id);
        if let Some(call) = call
            .as_ref()
            .filter(|call| PLAN_TOOLS.contains(&&*call.name))
        {
            return match failed {
                true => None,
                false => self.planned(call, output),
            };
        }
        let changed = (call.as_ref())
            .filter(|_| !failed)
            .and_then(|call| changed(call, output));
        let content = match changed {
            Some(diff) => vec![diff],
            None => texts(block.get("content")),
        };
        call_update(SessionUpdate::ToolCallUpdate(ToolCallUpdate {
            id: id.to_owned(),
            status: Some(match failed {
                true => ToolStatus::Failed,
                false => ToolStatus::Completed,
            }),
            content: Some(content),
            ..ToolCallUpdate::default()
        }))
    }

    /// The plan, once a call to one of [`PLAN_TOOLS`] has changed it.
    fn planned(&mut self, call: &Call, output: Option<&Value>) -> Option<Out> {
        let entries = match &*call.name {
            "TodoWrite" => {
                let todos = call.input.get("todos").and_then(Value::as_array);
                let entry = |todo: &Value| entry(string(todo, "content")?, todo.get("status"));
                todos?.iter().filter_map(entry).collect()
            }
            "TaskCreate" => {
                let task = output?.get("task")?;
                let id = task_id(task.get("id")?)?;
                let created = entry(string(task, "subject")?, None)?;
                self.tasks.push((id, created));
                self.entries()
            }
            _ => {
                let id = task_id(call.input.get("taskId")?)?;
                let at = self.tasks.iter().position(|(task, _)| *task == id)?;
                match string(&call.input, "status") {
                    Some("deleted") => drop(self.tasks.remove(at)),
                    status => {
                        let task = &mut self.tasks[at].1;
                        task.status = status
                            .and_then(PlanStatus::from_name)
                            .unwrap_or(task.status);
                        if let Some(subject) = string(&call.input, "subject") {
                            task.content = subject.to_owned();
                        }
                    }
                }
                self.entries()
            }
        };
        update(SessionUpdate::Plan(entries))
    }

    fn entries(&self) -> Vec<PlanEntry> {
        self.tasks.iter().map(|(_, entry)| entry.clone()).collect()
    }

    /// What a `result` sends: the answer to the prompt whose turn it ends,
    /// and the next prompt.
    fn finished(&mut self, result: &Value) -> Vec<Out> {
        self.calls.clear();
        let Some((id, cancelled)) = self.turn.take() else {
            return Vec::new();
        };
        let failed = matches!(result.get("is_error"), Some(Value::Bool(true)));
        let stopped = match string(result, "stop_reason") {
            _ if cancelled => Ok(StopReason::Cancelled),
            Some("max_tokens") => Ok(StopReason::MaxTokens),
            Some("refusal") => Ok(StopReason::Refusal),
            _ if failed => Err(failure(result)),
            _ => Ok(StopReason::EndTurn),
        };
        let mut sent: Vec<Out> = answer(id, stopped).into_iter().collect();
        sent.extend(self.next_turn());
        sent
    }

    /// What a request of Claude Code's sends.
    fn asks(&mut self, message: &Value) -> Vec<Out> {
        let (Some(request_id), Some(request)) = (message.get("request_id"), message.get("request"))
        else {
            return Vec::new();
        };
        let response = match string(request, "subtype") {
            Some("can_use_tool") => return self.question(request_id, request),
            Some("elicitation") => success(request_id, object(vec![("action", text("decline"))])),
            subtype => {
                let why = format!("ap doesn't answer {}", subtype.unwrap_or("this request"));
                object(vec![
                    ("type", text("control_response")),
                    (
                        "response",
                        object(vec![
                            ("subtype", text("error")),
                            ("request_id", request_id.clone()),
                            ("error", text(&why)),
                        ]),
                    ),
                ])
            }
        };
        to_harness(&response).into_iter().collect()
    }

    /// What Claude Code's question about a tool call sends: the question,
    /// for the host, or a deny, if it wants more than a yes or a no.
    fn question(&mut self, request_id: &Value, request: &Value) -> Vec<Out> {
        let input = request.get("input").cloned().unwrap_or(Value::Null);
        let interactive = matches!(
            request.get("requires_user_interaction"),
            Some(Value::Bool(true))
        );
        let (Some(tool), Some(id)) = (string(request, "tool_name"), string(request, "tool_use_id"))
        else {
            return to_harness(&success(request_id, deny(DECLINED)))
                .into_iter()
                .collect();
        };
        if interactive || tool == "AskUserQuestion" {
            return to_harness(&success(request_id, deny(DECLINED)))
                .into_iter()
                .collect();
        }
        let suggestions = request.get("permission_suggestions").cloned();
        let suggests = suggestions
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|rules| !rules.is_empty());
        let suppressed = matches!(
            request.get("suppress_always_allow_rule"),
            Some(Value::Bool(true))
        );
        let option = |kind: OptionKind, name: &str| PermissionOption {
            id: kind.name().to_owned(),
            name: name.to_owned(),
            kind,
        };
        let mut options = vec![option(OptionKind::AllowOnce, "Allow")];
        if suggests && !suppressed {
            options.push(option(OptionKind::AllowAlways, "Always allow"));
        }
        options.push(option(OptionKind::RejectOnce, "Reject"));
        let call = started(id, tool, &input);
        let full = ToolCallUpdate {
            id: call.id,
            title: Some(call.title),
            kind: Some(call.kind),
            status: None,
            content: Some(call.content),
            locations: Some(call.locations),
            raw_input: call.raw_input,
            raw_output: None,
        };
        let bare = bare(&full);
        self.sent += 1;
        let ask = |tool_call| Message::Request {
            id: Id::Number(self.sent),
            request: Request::RequestPermission(RequestPermission {
                session_id: String::new(),
                tool_call,
                options: options.clone(),
            }),
        };
        let Some(sent) = to_host(&ask(full)).or_else(|| to_host(&ask(bare))) else {
            return to_harness(&success(request_id, deny(UNSENT)))
                .into_iter()
                .collect();
        };
        let asked = Asked {
            request: request_id.clone(),
            input,
            suggestions: suggestions.unwrap_or(Value::Array(Vec::new())),
        };
        self.asked.insert(self.sent, asked);
        vec![sent]
    }
}

/// The `tool_call` that starts a call to `tool`, with this input.
fn started(id: &str, tool: &str, input: &Value) -> ToolCall {
    let field = |key| string(input, key);
    let path = field("file_path").or(field("notebook_path"));
    let titled = |verb: &str, what: Option<&str>| match what {
        Some(what) => format!("{verb} {what}"),
        None => tool.to_owned(),
    };
    let (title, kind) = match tool {
        "Bash" => (
            field("command").unwrap_or(tool).to_owned(),
            ToolKind::Execute,
        ),
        "Read" => (titled("Read", path), ToolKind::Read),
        "Edit" | "NotebookEdit" => (titled("Edit", path), ToolKind::Edit),
        "Write" => (titled("Write", path), ToolKind::Edit),
        "Glob" | "Grep" => (titled("Search for", field("pattern")), ToolKind::Search),
        "WebFetch" => (titled("Fetch", field("url")), ToolKind::Fetch),
        "WebSearch" => (
            titled("Search the web for", field("query")),
            ToolKind::Fetch,
        ),
        _ => (tool.to_owned(), ToolKind::Other),
    };
    let content = match (tool, path, field("old_string"), field("new_string")) {
        ("Edit", Some(path), Some(old), Some(new)) => Some(ToolContent::Diff {
            path: path.to_owned(),
            old_text: Some(old.to_owned()),
            new_text: new.to_owned(),
        }),
        _ => None,
    };
    let line = (input.get("offset"))
        .and_then(acp::integer)
        .and_then(|line| u32::try_from(line).ok());
    let location = path.map(|path| acp::Location {
        path: path.to_owned(),
        line: line.filter(|_| tool == "Read"),
    });
    ToolCall {
        id: id.to_owned(),
        title,
        kind,
        status: ToolStatus::Pending,
        content: content.into_iter().collect(),
        locations: location.into_iter().collect(),
        raw_input: Some(input.clone()),
        raw_output: None,
    }
}

/// The `diff` of the file that a call to `Edit`, `Write`, or
/// `NotebookEdit` changed, from its input and from `output`, what Claude
/// Code gives beside its result.
fn changed(call: &Call, output: Option<&Value>) -> Option<ToolContent> {
    let field = |key| string(&call.input, key).map(str::to_owned);
    let output = |key| {
        output
            .and_then(|output| string(output, key))
            .map(str::to_owned)
    };
    let (path, old_text, new_text) = match &*call.name {
        "Edit" => (field("file_path"), field("old_string"), field("new_string")),
        "Write" => (field("file_path"), output("originalFile"), field("content")),
        "NotebookEdit" => (
            field("notebook_path"),
            output("original_file"),
            output("updated_file"),
        ),
        _ => return None,
    };
    Some(ToolContent::Diff {
        path: path?,
        old_text,
        new_text: new_text?,
    })
}

/// The text of a tool call's result, which is text, or blocks of it.
fn texts(content: Option<&Value>) -> Vec<ToolContent> {
    let text = |text: &str| ToolContent::Content(Content::Text(text.to_owned()));
    match content {
        Some(Value::String(said)) => vec![text(said)],
        Some(Value::Array(blocks)) => (blocks.iter())
            .filter(|block| string(block, "type") == Some("text"))
            .filter_map(|block| string(block, "text"))
            .map(text)
            .collect(),
        _ => Vec::new(),
    }
}

/// An entry of a plan, which is pending unless `status` says otherwise.
fn entry(content: &str, status: Option<&Value>) -> Option<PlanEntry> {
    let status = status.and_then(Value::as_str);
    Some(PlanEntry {
        content: content.to_owned(),
        priority: Priority::Medium,
        status: status
            .and_then(PlanStatus::from_name)
            .unwrap_or(PlanStatus::Pending),
    })
}

/// A task's ID, which Claude Code writes as a string or a number.
fn task_id(id: &Value) -> Option<String> {
    match id {
        Value::String(id) | Value::Number(id) => Some(id.clone()),
        _ => None,
    }
}

/// The message of a `result` that ended a turn with an error, as the Agent
/// SDK reads it.
fn failure(result: &Value) -> Error {
    let errors = (result.get("errors").and_then(Value::as_array)).map(|errors| {
        let errors = errors.iter().filter_map(Value::as_str);
        errors.collect::<Vec<_>>().join("; ")
    });
    let message = match string(result, "subtype") {
        Some("success") => string(result, "result").map(str::to_owned),
        _ => errors,
    };
    let message = (message.filter(|message| !message.is_empty()))
        .or_else(|| string(result, "subtype").map(str::to_owned))
        .unwrap_or_else(|| "Claude Code's turn failed".to_owned());
    Error {
        code: Error::INTERNAL,
        message,
        data: None,
    }
}

/// The user message that brings `prompt` to Claude Code, as a line.
fn user_message(prompt: &[Content]) -> Vec<u8> {
    let block = |content: &Content| {
        let said = match content {
            Content::Text(said) => said.clone(),
            Content::Link { uri, .. } | Content::Resource(Resource::Blob { uri, .. }) => {
                uri.clone()
            }
            Content::Resource(Resource::Text { uri, text, .. }) => {
                format!("<context ref=\"{uri}\">\n{text}\n</context>")
            }
        };
        object(vec![
            ("type", self::text("text")),
            ("text", self::text(&said)),
        ])
    };
    let message = object(vec![
        ("type", text("user")),
        (
            "message",
            object(vec![
                ("role", text("user")),
                ("content", Value::Array(prompt.iter().map(block).collect())),
            ]),
        ),
        ("parent_tool_use_id", Value::Null),
        ("session_id", text("")),
    ]);
    // A prompt is one ACP message, so it nests no deeper than one can.
    let line = json::line(&message).unwrap_or_default();
    format!("{line}\n").into_bytes()
}

/// Claude Code's answer to its question `asked`, from the host's answer.
fn answered(asked: Asked, result: Result<Value, Error>) -> Option<Out> {
    let chosen = result.map(|result| Answer::read(Method::RequestPermission, &result));
    let chosen = match chosen {
        Ok(Ok(Answer::RequestPermission(Outcome::Selected(option)))) => {
            OptionKind::from_name(&option)
        }
        _ => None,
    };
    let allow = |rules: Option<Value>| {
        let mut allow = vec![
            ("behavior", text("allow")),
            ("updatedInput", asked.input.clone()),
        ];
        allow.extend(rules.map(|rules| ("updatedPermissions", rules)));
        object(allow)
    };
    let response = match chosen {
        Some(OptionKind::AllowOnce) => allow(None),
        Some(OptionKind::AllowAlways) => allow(Some(asked.suggestions.clone())),
        _ => deny(REFUSED),
    };
    // The input is a level deeper in the answer than in Claude Code's
    // request, so an input that only just fit there is refused.
    to_harness(&success(&asked.request, response))
        .or_else(|| to_harness(&success(&asked.request, deny(UNSENT))))
}

/// A deny that lets the turn go on, with what the model reads.
fn deny(why: &str) -> Value {
    object(vec![("behavior", text("deny")), ("message", text(why))])
}

/// Claude Code's `control_response` that answers its request `request_id`.
fn success(request_id: &Value, response: Value) -> Value {
    object(vec![
        ("type", text("control_response")),
        (
            "response",
            object(vec![
                ("subtype", text("success")),
                ("request_id", request_id.clone()),
                ("response", response),
            ]),
        ),
    ])
}

/// The answer to the prompt `id`.
fn answer(id: Id, stopped: Result<StopReason, Error>) -> Option<Out> {
    let result = stopped.map(|stop_reason| Answer::Prompt { stop_reason }.value());
    to_host(&Message::Response { id, result })
}

/// A session's update, for the host.
fn update(update: SessionUpdate) -> Option<Out> {
    to_host(&Message::Notification(Notification::Update {
        session_id: String::new(),
        update,
    }))
}

/// A tool call's update, or, if that is too long for a message, the same
/// with no content and no input.
fn call_update(call: SessionUpdate) -> Option<Out> {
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

fn bare(call: &ToolCallUpdate) -> ToolCallUpdate {
    ToolCallUpdate {
        content: call.content.as_ref().map(|_| Vec::new()),
        raw_input: None,
        ..call.clone()
    }
}

/// `value` as a line for Claude Code.
fn to_harness(value: &Value) -> Option<Out> {
    let line = json::line(value)?;
    Some(Out::Harness(format!("{line}\n").into_bytes()))
}

fn object(members: Vec<(&str, Value)>) -> Value {
    let members = members.into_iter();
    Value::Object(
        members
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

fn text(text: &str) -> Value {
    Value::String(text.to_owned())
}

/// The string that `value` holds as `key`, if it is one.
fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}
