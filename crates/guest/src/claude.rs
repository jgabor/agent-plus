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
//!
//! Claude Code also starts turns of its own, as when a command that it left
//! in the background ends. So each user message has a `uuid`, by which Claude
//! Code's `command_lifecycle` lines say that it started a prompt, or dropped
//! it. A `result` answers a prompt only once that has started, whether in a
//! turn of its own or by joining one of Claude Code's. An interrupt leaves a
//! prompt that hasn't started to run later, so a cancel withdraws it first. A
//! prompt that Claude Code drops before it starts gets no `result`, and ends
//! as cancelled.
//! Each interrupt asks Claude Code to spare the agents that it left in the
//! background, which 2.1.323 does, and 2.1.217 doesn't. So a cancel with no
//! prompt open sends one only while a turn runs, which is from its
//! `system/init` to its `result`.
//! 2.1.217 writes these lines, and 2.1.190 doesn't. The `result` of a version
//! that never wrote one answers the prompt that waits, even if it ends a turn
//! of Claude Code's own.
//!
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
//! error that holds Claude Code's message. That error is ACP's for an agent
//! that isn't signed in when Claude Code said, in the turn, that it couldn't
//! sign in.
//!
//! Claude Code's question about a tool call becomes a
//! `session/request_permission`, and the host's answer becomes Claude
//! Code's allow or deny. A question that wants more than a yes or a no is
//! denied at once, and an MCP server's form or link is declined. The `model`
//! of the first `system/init` event becomes [`Out::Model`], once per session.
//!
//! The driver first asks Claude Code for its commands with `initialize`, which
//! it answers before any prompt, and they become an
//! `available_commands_update`. A `commands_changed` event has the whole list
//! again. Neither says which commands only work in a terminal. Only the
//! `system/init` that starts each turn does, so until the first one the driver
//! leaves out those in [`TERMINAL`].
//! Every other request from Claude Code gets an error, and the driver drops
//! everything else that either side sends.
//!
//! Claude Code writes a call's whole result in one line, with all of the file
//! that `Edit` changed, which can be longer than an ACP message. Of such a
//! line the driver reads only the members in [`OUTLINED`], so the call ends
//! with its status alone. It answers a request that long as no, because Claude
//! Code waits for an answer, and the line that ends the turn then repeats what
//! was denied. It reads a line that nests too deep for the JSON reader, such as
//! one with the input of an MCP server's tool, the same way.
//!
//! A string of Claude Code's may hold half of a surrogate pair, as JavaScript's
//! can, and the JSON reader refuses that. So the driver reads each half as
//! U+FFFD, as [`whole_pairs`] says.

use crate::session::{
    Closing, Drive, Lines, Out, answer, answer_with_usage, ask, call_update, chosen,
    json_line as to_harness, object, options, outlined, prompt_text, reported, string, text,
    update,
};
use acp::{
    AvailableCommand, Content, Cost, Error, Id, MAX_MESSAGE, Message, Notification, OptionKind,
    PlanEntry, PlanStatus, Priority, Request, SessionUpdate, StopReason, ToolCall, ToolCallUpdate,
    ToolContent, ToolKind, ToolStatus, TurnUsage, UsageUpdate, Value,
};
use extensions::json;
use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::mem;

/// What the driver reads of a line that is too long or too deep: how each
/// tool call in it ended, which request it is, or how the turn ended and what
/// it took.
const OUTLINED: [&str; 20] = [
    "type",
    "message",
    "content",
    "tool_use_id",
    "is_error",
    "request_id",
    "request",
    "subtype",
    "stop_reason",
    "terminal_reason",
    "result",
    "errors",
    "total_cost_usd",
    "usage",
    "input_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    "output_tokens",
    "output_tokens_details",
    "thinking_tokens",
];

/// The tools whose calls make a plan, and are no tool call of their own.
const PLAN_TOOLS: [&str; 3] = ["TodoWrite", "TaskCreate", "TaskUpdate"];

/// The ID of the driver's request for Claude Code's commands.
const COMMANDS: &str = "ap-commands";

/// The commands that 2.1.323 says only work in a terminal.
const TERMINAL: [&str; 4] = ["color", "doctor", "focus", "reload-plugins"];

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
    /// The host's prompts that wait for the turn before them.
    queued: VecDeque<(Id, Vec<Content>)>,
    /// The prompt that Claude Code has, and hasn't answered.
    turn: Option<Turn>,
    /// Whether a turn runs, a prompt's or Claude Code's own, that the driver
    /// hasn't interrupted.
    running: bool,
    /// How many prompts Claude Code got.
    prompted: u64,
    /// Whether Claude Code says when it starts or drops a prompt.
    reports: bool,
    /// Whether Claude Code said, since the last turn ended, that it couldn't
    /// sign in.
    signed_out: bool,
    /// The tool calls and plan tasks of the turn, shared with
    /// [`crate::claude_trace`].
    blocks: Blocks,
    /// Claude Code's questions that the host hasn't answered, by the ID of
    /// the driver's request to the host.
    asked: BTreeMap<i64, Asked>,
    /// The ID of the driver's last request, to either side.
    sent: i64,
    /// Every command that Claude Code last listed.
    commands: Vec<AvailableCommand>,
    /// The names of those that only work in a terminal.
    terminal: Vec<String>,
    /// The commands that the host last got.
    offered: Vec<AvailableCommand>,
    /// Whether the first `system/init` event of the session has been seen.
    init_seen: bool,
    /// The model reported by `system/init`, used to look up `contextWindow`.
    model: Option<String>,
    /// The size of the model's context window, or 0 until Claude Code says it.
    context_size: u64,
    /// How much of it the main agent's last request took.
    context_used: u64,
    /// Whether the host's input has ended.
    ended: bool,
    closing: Closing,
}

/// A prompt that Claude Code has.
struct Turn {
    id: Id,
    /// The `uuid` of its user message.
    uuid: String,
    /// Whether Claude Code said that it started.
    started: bool,
    /// Whether the host cancelled it.
    cancelled: bool,
}

/// Tracks open tool calls and plan tasks across Claude Code's `assistant` and
/// `user` (`tool_result`) blocks, shared by the live `stream-json` driver and
/// the session-file transcript reader.
#[derive(Default)]
pub(crate) struct Blocks {
    /// The tool calls of the turn that haven't ended, by Claude Code's ID.
    calls: BTreeMap<String, Call>,
    /// The tasks that `TaskCreate` made, with each one's ID, in order.
    tasks: Vec<(String, PlanEntry)>,
}

/// A tool call that the model made.
struct Call {
    name: String,
    input: Value,
}

impl Blocks {
    pub(crate) fn clear_calls(&mut self) {
        self.calls.clear();
    }

    /// Translates one `assistant` content block (`text`, `thinking`, or
    /// `tool_use`) into an ACP [`SessionUpdate`].
    pub(crate) fn assistant_block(&mut self, block: &Value, main: bool) -> Option<SessionUpdate> {
        let chunk = |key| {
            let said = string(block, key).filter(|said| !said.is_empty())?;
            Some(Content::Text(said.to_owned()))
        };
        match string(block, "type")? {
            "text" if main => Some(SessionUpdate::AgentMessage(chunk("text")?)),
            "thinking" if main => Some(SessionUpdate::AgentThought(chunk("thinking")?)),
            "tool_use" => {
                let id = string(block, "id")?.to_owned();
                let name = string(block, "name")?.to_owned();
                let input = block.get("input").cloned().unwrap_or(Value::Null);
                let call = PLAN_TOOLS
                    .iter()
                    .all(|tool| *tool != name)
                    .then(|| started(&id, &name, &input));
                self.calls.insert(id, Call { name, input });
                Some(SessionUpdate::ToolCall(call?))
            }
            _ => None,
        }
    }

    /// Translates one `user` `tool_result` block into a `tool_call_update` or
    /// `plan` [`SessionUpdate`]. `output` is what Claude Code gives beside it
    /// (`tool_use_result` in `stream-json`, `toolUseResult` in session files).
    pub(crate) fn tool_result(
        &mut self,
        block: &Value,
        output: Option<&Value>,
    ) -> Option<SessionUpdate> {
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
        Some(SessionUpdate::ToolCallUpdate(ToolCallUpdate {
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
    fn planned(&mut self, call: &Call, output: Option<&Value>) -> Option<SessionUpdate> {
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
        Some(SessionUpdate::Plan(entries))
    }

    fn entries(&self) -> Vec<PlanEntry> {
        self.tasks.iter().map(|(_, entry)| entry.clone()).collect()
    }
}

/// What an update from [`Blocks`] sends to the host.
pub(crate) fn encode(sent: SessionUpdate) -> Option<Out> {
    match sent {
        SessionUpdate::ToolCall(_) | SessionUpdate::ToolCallUpdate(_) => call_update(sent),
        other => update(other),
    }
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
    /// A driver, and what it sends first.
    pub fn new() -> (Claude, Vec<Out>) {
        let driver = Claude {
            lines: Lines::outlining(&OUTLINED),
            queued: VecDeque::new(),
            turn: None,
            running: false,
            prompted: 0,
            reports: false,
            signed_out: false,
            blocks: Blocks::default(),
            asked: BTreeMap::new(),
            sent: 0,
            commands: Vec::new(),
            terminal: TERMINAL.map(str::to_owned).to_vec(),
            offered: Vec::new(),
            init_seen: false,
            model: None,
            context_size: 0,
            context_used: 0,
            ended: false,
            closing: Closing::default(),
        };
        let initialize = request(COMMANDS, vec![("subtype", text("initialize"))]);
        (driver, initialize.into_iter().collect())
    }
}

impl Drive for Claude {
    fn host_message(&mut self, message: &[u8]) -> Vec<Out> {
        let sent = self.message(message);
        self.closing.pass(sent)
    }

    fn host_ended(&mut self) -> Vec<Out> {
        self.ended = true;
        let sent = match self.queued.is_empty() {
            true => vec![Out::End],
            false => Vec::new(),
        };
        self.closing.pass(sent)
    }

    fn harness_output(&mut self, output: &[u8]) -> Vec<Out> {
        let lines = self.lines.split_checked(output).into_iter();
        let sent = lines
            .flat_map(|line| match line {
                Ok(line) => self.line(&line),
                Err(outline) => self.long_line(&outline),
            })
            .collect();
        self.closing.pass(sent)
    }
}

impl Claude {
    /// What a message from the host sends.
    fn message(&mut self, message: &[u8]) -> Vec<Out> {
        match acp::read(message) {
            Ok(Message::Request {
                id,
                request: Request::Prompt { prompt, .. },
            }) => {
                self.queued.push_back((id, prompt));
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
        if let Some((id, prompt)) = self.queued.pop_front() {
            self.prompted += 1;
            let uuid = uuid(self.prompted);
            sent.push(Out::Harness(user_message(&prompt, &uuid)));
            self.turn = Some(Turn {
                id,
                uuid,
                started: false,
                cancelled: false,
            });
            if self.queued.is_empty() && self.ended {
                sent.push(Out::End);
            }
        }
        sent
    }

    /// Withdraws the prompt that Claude Code has, in case it hasn't started,
    /// interrupts the turn that runs, and ends each prompt that waits as
    /// cancelled. An interrupt with `cancel_queued` would withdraw the prompt
    /// too, but also the notice that a command in the background ended. With
    /// no prompt, interrupts the turn of Claude Code's own that runs, if any.
    fn cancel(&mut self) -> Vec<Out> {
        let mut sent: Vec<Out> = (self.queued.drain(..))
            .filter_map(|(id, _)| answer(id, Ok(StopReason::Cancelled)))
            .collect();
        match &mut self.turn {
            Some(turn) if !turn.cancelled => {
                turn.cancelled = true;
                let withdrawal = vec![
                    ("subtype", text("cancel_async_message")),
                    ("message_uuid", text(&turn.uuid)),
                ];
                sent.extend(request(&turn.uuid, withdrawal));
                sent.extend(self.interrupt());
            }
            None if self.running => sent.extend(self.interrupt()),
            _ => {}
        }
        sent
    }

    /// Interrupts the turn that runs, and spares the agents in the background.
    /// A subagent that the turn itself waits for still ends with it.
    fn interrupt(&mut self) -> Option<Out> {
        self.running = false;
        self.sent += 1;
        let interrupt = vec![
            ("subtype", text("interrupt")),
            ("spare_background_tasks", Value::Bool(true)),
        ];
        request(&format!("ap-{}", self.sent), interrupt)
    }

    /// What Claude Code's news of a prompt sends. If the prompt it has starts
    /// after a cancel, the interrupt may have stopped only the turn that the
    /// prompt was about to join, so it takes another, which does nothing if the
    /// first stopped the prompt too. If that prompt is `cancelled` before it
    /// starts, Claude Code dropped it. Once it has started, that means that its
    /// turn failed or was interrupted, which the `result` says too.
    fn progress(&mut self, message: &Value) -> Vec<Out> {
        self.reports = true;
        let uuid = string(message, "command_uuid");
        let Some(turn) = self.turn.as_mut().filter(|turn| uuid == Some(&turn.uuid)) else {
            return Vec::new();
        };
        match string(message, "state") {
            Some("started") => {
                turn.started = true;
                match turn.cancelled {
                    true => self.interrupt().into_iter().collect(),
                    false => Vec::new(),
                }
            }
            Some("cancelled") if !turn.started => self.dropped(uuid),
            _ => Vec::new(),
        }
    }

    /// What Claude Code's answer to a request of the driver's sends: its
    /// commands, or the end of the prompt it has, if it withdrew that. A
    /// version that says nothing of a prompt's progress says only here that it
    /// dropped one.
    fn answered(&mut self, message: &Value) -> Vec<Out> {
        let Some(response) = message.get("response") else {
            return Vec::new();
        };
        let id = string(response, "request_id");
        let answer = |key| response.get("response").and_then(|answer| answer.get(key));
        match answer("cancelled") {
            _ if id == Some(COMMANDS) => self.listed(answer("commands")).into_iter().collect(),
            Some(Value::Bool(true)) => self.dropped(id),
            _ => Vec::new(),
        }
    }

    /// What a list of Claude Code's `commands` sends.
    fn listed(&mut self, commands: Option<&Value>) -> Option<Out> {
        let command = |command: &Value| {
            let hint = string(command, "argumentHint").filter(|hint| !hint.is_empty());
            Some(AvailableCommand {
                name: string(command, "name")?.to_owned(),
                description: string(command, "description")
                    .unwrap_or_default()
                    .to_owned(),
                hint: hint.map(str::to_owned),
            })
        };
        let commands = commands.and_then(Value::as_array)?;
        self.commands = commands.iter().filter_map(command).collect();
        self.offer()
    }

    /// The commands that work without a terminal, for the host, unless it got
    /// the same ones last.
    fn offer(&mut self) -> Option<Out> {
        let offered: Vec<_> = (self.commands.iter())
            .filter(|command| !self.terminal.contains(&command.name))
            .cloned()
            .collect();
        if offered == self.offered {
            return None;
        }
        self.offered.clone_from(&offered);
        update(SessionUpdate::AvailableCommands(offered))
    }

    /// Ends the prompt that Claude Code has as cancelled, if it is the one
    /// with this `uuid`, and sends the next.
    fn dropped(&mut self, uuid: Option<&str>) -> Vec<Out> {
        let Some(turn) = self.turn.take_if(|turn| uuid == Some(&turn.uuid)) else {
            return Vec::new();
        };
        let mut sent = Vec::from_iter(answer(turn.id, Ok(StopReason::Cancelled)));
        sent.extend(self.next_turn());
        sent
    }

    /// What one line of Claude Code's sends: nothing for a line that
    /// [`Lines::read`] takes for no message.
    fn line(&mut self, line: &[u8]) -> Vec<Out> {
        let line = whole_pairs(line);
        let message = match self.lines.read(&line) {
            Ok(Some(message)) => message,
            // JSON whose names differed only in such halves, and are now the
            // same.
            Ok(None)
                if matches!(line, Cow::Owned(_)) && json::object(&line, MAX_MESSAGE).is_ok() =>
            {
                let outline = self.lines.outline(&line).end();
                return self.long_line(&outline);
            }
            Ok(None) => return Vec::new(),
            Err(outline) => return self.long_line(&outline),
        };
        let blocks = || blocks(&message);
        match string(&message, "type") {
            Some("system") => self.system(&message),
            Some("assistant") => {
                self.signed_out |= string(&message, "error") == Some("authentication_failed");
                // A subagent's text and thinking are its own, and only its
                // tool calls are the turn's.
                let main = matches!(message.get("parent_tool_use_id"), None | Some(Value::Null));
                if main && let Some(used) = context_used(&message) {
                    self.context_used = used;
                }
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
            Some("control_request") => self.asks(&message, false),
            Some("command_lifecycle") => self.progress(&message),
            Some("control_response") => self.answered(&message),
            Some("control_cancel_request") => {
                let request = message.get("request_id");
                self.asked
                    .retain(|_, asked| Some(&asked.request) != request);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// What a line of Claude Code's that is too long or too deep sends, or one
    /// that [`whole_pairs`] leaves with a name twice, from its `outline`: how
    /// each tool call in it ended, or the plan it made, the answer to a
    /// request, or the turn's end. The `result` of a turn holds the input of
    /// each call that was denied, so a no to such a question makes that line so
    /// as well.
    fn long_line(&mut self, outline: &[u8]) -> Vec<Out> {
        let message = outlined(&whole_pairs(outline)).unwrap_or(Value::Null);
        match string(&message, "type") {
            Some("user") => self.long_results(&message),
            // An ID that is too long itself is no string here, and gets no
            // answer.
            Some("control_request") if string(&message, "request_id").is_some() => {
                self.asks(&message, true)
            }
            Some("result") => self.finished(&message),
            _ => Vec::new(),
        }
    }

    /// How each tool call ended in a message that is too long or too deep.
    fn long_results(&mut self, message: &Value) -> Vec<Out> {
        (blocks(message).iter())
            .filter_map(|block| self.blocks.tool_result(block, None))
            .filter_map(|ended| {
                encode(match ended {
                    SessionUpdate::ToolCallUpdate(call) => {
                        SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                            content: None,
                            ..call
                        })
                    }
                    plan => plan,
                })
            })
            .collect()
    }

    /// What a `system` event sends: the commands, when they changed, and the
    /// `model` of the first `system/init` event, once per session. Each
    /// `system/init` starts a turn.
    fn system(&mut self, message: &Value) -> Vec<Out> {
        let mut sent = Vec::new();
        match string(message, "subtype") {
            Some("init") => {
                self.running = true;
                if !mem::replace(&mut self.init_seen, true) {
                    self.model = string(message, "model").map(str::to_owned);
                    sent.extend(self.model.clone().map(Out::Model));
                }
                let terminal = message.get("terminal_slash_commands");
                if let Some(terminal) = terminal.and_then(Value::as_array) {
                    let names = terminal.iter().filter_map(Value::as_str);
                    self.terminal = names.map(str::to_owned).collect();
                    sent.extend(self.offer());
                }
            }
            Some("commands_changed") => sent.extend(self.listed(message.get("commands"))),
            _ => {}
        }
        sent
    }

    /// What one block of the model's message sends.
    fn said(&mut self, block: &Value, main: bool) -> Option<Out> {
        encode(self.blocks.assistant_block(block, main)?)
    }

    /// What the result of a tool call sends. `output` is what Claude Code
    /// gives beside it, such as a file's content before `Write`.
    fn tool_result(&mut self, block: &Value, output: Option<&Value>) -> Option<Out> {
        encode(self.blocks.tool_result(block, output)?)
    }

    /// What a `result` sends: a `usage_update` when cost or context window is
    /// reported, the answer to the prompt whose turn it ends (carrying
    /// `ap/usage` when tokens were reported), and the next prompt. Only the
    /// first, when it ends a turn of Claude Code's own that no prompt joined.
    fn finished(&mut self, result: &Value) -> Vec<Out> {
        self.running = false;
        self.blocks.clear_calls();
        let signed_out = mem::take(&mut self.signed_out);
        let failed = matches!(result.get("is_error"), Some(Value::Bool(true)));
        let window = context_window(result, self.model.as_deref());
        self.context_size = window.unwrap_or(self.context_size);
        let mut sent = Vec::new();
        let cost = result
            .get("total_cost_usd")
            .and_then(acp::float)
            .filter(|amount| *amount >= 0.0)
            .filter(|amount| !(failed && *amount == 0.0))
            .map(|amount| Cost {
                amount,
                currency: "USD".to_owned(),
            });
        if cost.is_some() || window.is_some() {
            sent.extend(update(SessionUpdate::UsageUpdate(UsageUpdate {
                used: self.context_used,
                size: self.context_size,
                cost,
            })));
        }
        let reports = self.reports;
        let Some(turn) = self.turn.take_if(|turn| turn.started || !reports) else {
            return sent;
        };
        let stopped = match string(result, "stop_reason") {
            _ if turn.cancelled => Ok(StopReason::Cancelled),
            Some("max_tokens") => Ok(StopReason::MaxTokens),
            Some("refusal") => Ok(StopReason::Refusal),
            _ if failed => Err(failure(result, signed_out)),
            _ => Ok(StopReason::EndTurn),
        };
        // An answer cut short is in no count of the `result`, so what is left
        // is only a part of the turn's.
        let cut_short = string(result, "terminal_reason") == Some("aborted_streaming");
        let usage = (result.get("usage"))
            .filter(|_| !cut_short)
            .and_then(turn_usage);
        sent.extend(answer_with_usage(turn.id, stopped, usage));
        sent.extend(self.next_turn());
        sent
    }

    /// What a request of Claude Code's sends. The host isn't asked one that is
    /// too `long` or too deep, of which `message` is only an outline.
    fn asks(&mut self, message: &Value, long: bool) -> Vec<Out> {
        let (Some(request_id), Some(request)) = (message.get("request_id"), message.get("request"))
        else {
            return Vec::new();
        };
        let response = match string(request, "subtype") {
            Some("can_use_tool") if long => success(request_id, deny(UNSENT)),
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
        self.sent += 1;
        let Some(sent) = ask(self.sent, full, options(suggests && !suppressed)) else {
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

/// `json` with U+FFFD for each `\u` escape that is half of a surrogate pair
/// without the other, as JavaScript's `toWellFormed` gives it.
/// `JSON.stringify` writes such a half only as an escape.
pub(crate) fn whole_pairs(json: &[u8]) -> Cow<'_, [u8]> {
    let unit = |json: &[u8], at: usize| {
        let digits = json.get(at..at + 6)?.strip_prefix(b"\\u")?;
        u32::from_str_radix(str::from_utf8(digits).ok()?, 16).ok()
    };
    let mut json = Cow::Borrowed(json);
    let mut at = 0;
    while let Some(next) = (json.get(at..)).and_then(|rest| rest.iter().position(|b| *b == b'\\')) {
        at += next;
        at += match (unit(&json, at), unit(&json, at + 6)) {
            (Some(0xd800..0xdc00), Some(0xdc00..0xe000)) => 12,
            (Some(0xd800..0xe000), _) => {
                json.to_mut()[at..at + 6].copy_from_slice(br"\ufffd");
                6
            }
            _ => 2,
        };
    }
    json
}

/// The blocks of the message in one of Claude Code's lines.
fn blocks(line: &Value) -> &[Value] {
    let content = (line.get("message")).and_then(|message| message.get("content"));
    content.and_then(Value::as_array).unwrap_or_default()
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
/// SDK reads it, in ACP's error for an agent that isn't signed in when
/// `signed_out` says that it isn't.
fn failure(result: &Value, signed_out: bool) -> Error {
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
    let code = match signed_out {
        true => Error::AUTH_REQUIRED,
        false => Error::INTERNAL,
    };
    Error {
        code,
        message,
        data: None,
    }
}

/// The driver's request `id` to Claude Code, with these members.
fn request(id: &str, members: Vec<(&str, Value)>) -> Option<Out> {
    to_harness(&object(vec![
        ("type", text("control_request")),
        ("request_id", text(id)),
        ("request", object(members)),
    ]))
}

/// The `uuid` of the user message that brings Claude Code its prompt
/// `number`. Claude Code drops a message whose `uuid` its conversation already
/// has, so this is enough only because each session starts a conversation of
/// its own.
fn uuid(number: u64) -> String {
    format!("00000000-0000-4000-8000-{number:012x}")
}

/// The user message that brings `prompt` to Claude Code, as a line.
fn user_message(prompt: &[Content], uuid: &str) -> Vec<u8> {
    let block = |content: &Content| {
        object(vec![
            ("type", text("text")),
            ("text", text(&prompt_text(content))),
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
        ("uuid", text(uuid)),
    ]);
    // A prompt is one ACP message, so it nests no deeper than one can.
    let line = json::line(&message).unwrap_or_default();
    format!("{line}\n").into_bytes()
}

/// Claude Code's answer to its question `asked`, from the host's answer.
fn answered(asked: Asked, result: Result<Value, Error>) -> Option<Out> {
    let chosen = chosen(result);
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
    // The rules are a level deeper in the answer than in Claude Code's
    // request, and the question holds none, so rules that only just fit
    // there are refused.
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

/// What the model read for one of Claude Code's `usage` objects: its
/// `input_tokens` are only those that it neither read from its cache nor
/// wrote to it.
pub(crate) fn input_tokens(usage: &Value) -> Option<u64> {
    let count = |name| usage.get(name).and_then(acp::uint);
    count("input_tokens")?
        .checked_add(count("cache_read_input_tokens").unwrap_or(0))?
        .checked_add(count("cache_creation_input_tokens").unwrap_or(0))
}

/// The context that the request behind an `assistant` message took. Its
/// `output_tokens` say nothing, because Claude Code writes the message before
/// the API counts them. Claude Code's own messages had no request.
fn context_used(message: &Value) -> Option<u64> {
    let message = message.get("message")?;
    if string(message, "model") == Some("<synthetic>") {
        return None;
    }
    input_tokens(message.get("usage")?)
}

/// The turn's tokens, from the `usage` of its `result`, which leaves out
/// subagents. They are all 0 when the turn asked the model nothing.
fn turn_usage(usage: &Value) -> Option<TurnUsage> {
    let count = |name| usage.get(name).and_then(acp::uint);
    let details = usage.get("output_tokens_details");
    reported(TurnUsage {
        input_tokens: input_tokens(usage),
        cached_read_tokens: count("cache_read_input_tokens"),
        cached_write_tokens: count("cache_creation_input_tokens"),
        output_tokens: count("output_tokens"),
        thought_tokens: details
            .and_then(|details| details.get("thinking_tokens"))
            .and_then(acp::uint),
    })
}

/// The context window size from `result.modelUsage`, preferring `model` when
/// present.
fn context_window(result: &Value, model: Option<&str>) -> Option<u64> {
    let Value::Object(entries) = result.get("modelUsage")? else {
        return None;
    };
    let window = |entry: &Value| {
        entry
            .get("contextWindow")
            .and_then(acp::uint)
            .filter(|size| *size > 0)
    };
    if let Some(model) = model
        && let Some((_, entry)) = entries.iter().find(|(name, _)| name == model)
        && let Some(size) = window(entry)
    {
        return Some(size);
    }
    entries.iter().find_map(|(_, entry)| window(entry))
}
