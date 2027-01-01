//! The driver for Codex in a session, as SPEC.md's `ap acp` says. Codex
//! runs as `codex app-server`, which speaks JSON-RPC on its standard input
//! and output, one message to a line, with no `jsonrpc` member. The driver
//! is its client, and translates between its messages and ACP's.
//!
//! The driver sends `initialize`, then `initialized` and `thread/start` for
//! a thread in the session's working directory, which runs hooks without
//! asking you to trust them, as the adapter's other runs of Codex do. The
//! adapter gives the app server everything else on its command line. The
//! result of `thread/start` reports the session's model once, and later model
//! changes are ignored. What the host sends waits until the thread has
//! started. If it can't start, the session fails, and nothing more passes
//! either way.
//!
//! Each of the host's prompts starts a turn with `turn/start`, once the turn
//! before it has ended with `turn/completed`, because a `turn/start` during
//! a turn joins that turn. The prompt's text, links, and files all reach
//! Codex as text. A `session/cancel` interrupts the turn with
//! `turn/interrupt`, and the prompts that wait behind it end as cancelled
//! at once. When the host's input ends, so does Codex's, once no turn runs
//! and no prompt waits, because the app server stops a turn when its input
//! ends. Nothing more reaches Codex then.
//!
//! Of what Codex writes about the thread, the agent's text and the summary
//! of its reasoning become `agent_message_chunk` and `agent_thought_chunk`,
//! and `update_plan`'s plan becomes a `plan`, with each entry's priority
//! `medium`. Each tool call becomes a `tool_call` when it starts, and a
//! `tool_call_update` that holds its result when it ends: a command, a
//! patch, a call of an MCP server's tool or of a dynamic tool, a subagent's
//! tool, a web search, and a look at an image. While a command runs, each
//! part of its output becomes an update that holds the last [`SHOWN`] bytes
//! of what it wrote so far, and an MCP server's progress message becomes one
//! that holds the message. A patch's call holds a `diff` of each part of
//! each file it changes, from its start, and ends with them once it
//! applied. A `turn/completed` answers the prompt with `end_turn`, or with
//! `cancelled` once the host cancelled the turn or Codex interrupted it, or
//! with an error that holds Codex's message. That error is ACP's for an
//! agent that isn't signed in when Codex says the turn was unauthorized, or
//! that the model's provider answered it with HTTP's 401, as it does when
//! Codex isn't signed in. What Codex writes about another thread, such as a
//! subagent's, goes nowhere.
//!
//! Codex's app server lists no slash commands, only its skills. The driver
//! asks for those with `skills/list` once the thread has started, and again
//! when Codex says that they changed, and they become an
//! `available_commands_update`. Codex takes `/` and a skill's name for text,
//! so the driver adds the skill to the input of a prompt that starts with
//! that. Such a prompt waits for the list.
//!
//! Codex's question about a command, a patch, or more permissions becomes a
//! `session/request_permission`, and the host's answer becomes Codex's
//! decision. `reject_once` declines that one call, and the turn goes on. A
//! question that wants more than a yes or a no is declined at once:
//! `request_user_input` gets no answers, and an MCP server's form or link
//! is declined. Every other request from Codex gets an error, and the
//! driver drops everything else that either side sends.
//!
//! Codex writes all of a command's output, and all of a file that a patch
//! deletes, in one line, which can be longer than an ACP message. Of such a
//! line the driver reads only the members in [`OUTLINED`]: a call ends with
//! its status alone, and one starts without its content and its input, such as
//! a patch without its `diff`s. A question about such a call is declined,
//! because the client couldn't see what it would allow, and so is a question
//! that is that long itself. The driver reads a line that nests too deep for
//! the JSON reader, such as one with the input of an MCP server's tool, the
//! same way.

use crate::session::{
    Closing, Drive, Lines, Out, answer, answer_with_usage, ask, call_update, chosen,
    json_line as to_codex, object, options, outlined, prompt_text, reported, string, text, update,
};
use acp::{
    AvailableCommand, Content, Error, Id, MAX_MESSAGE, Message, Notification, OptionKind,
    PlanEntry, PlanStatus, Priority, Request, SessionUpdate, StopReason, ToolCall, ToolCallUpdate,
    ToolContent, ToolKind, ToolStatus, TurnUsage, UsageUpdate, Value,
};
use extensions::json;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// How much of a running command's output an update holds: its last 4 KiB.
/// Each update replaces the one before, so a command that writes a byte at
/// a time costs no more than this for each part.
pub const SHOWN: usize = 4 << 10;

/// The IDs of the driver's own requests to start the thread. Those for
/// Codex's skills count down from -1, and the others up from
/// [`THREAD_START`].
const INITIALIZE: i64 = 0;
const THREAD_START: i64 = 1;

/// What the driver reads of a line that is too long or too deep: which
/// request it is, or how a tool call ended, which tool it called, and which
/// files a patch changes.
const OUTLINED: [&str; 14] = [
    "method",
    "params",
    "threadId",
    "item",
    "id",
    "type",
    "status",
    "success",
    "server",
    "tool",
    "changes",
    "path",
    "kind",
    "move_path",
];

/// The driver for Codex.
pub struct Codex {
    lines: Lines,
    cwd: String,
    stage: Stage,
    /// The host's prompts that wait for the thread, for Codex's skills, or for
    /// the turn before them.
    queued: VecDeque<(Id, Vec<Content>)>,
    turn: Option<Turn>,
    /// The tool calls of the turn that haven't ended, by Codex's item ID.
    calls: BTreeMap<String, Call>,
    /// The turn's messages and reasoning that Codex has written a part of,
    /// by item ID, so that their ends send nothing more.
    streamed: BTreeSet<String>,
    /// Codex's questions that the host hasn't answered, by the ID of the
    /// driver's request to the host.
    asked: BTreeMap<i64, Asked>,
    /// The ID of the driver's last request, to either side.
    sent: i64,
    /// How many times the driver has asked for Codex's skills.
    lists: i64,
    /// Whether the last of those has no answer yet.
    listing: bool,
    /// The skills that the host last got as commands.
    skills: Vec<Skill>,
    /// The thread's tokens as Codex last reported them, because it can report
    /// the same response again.
    last_total: Option<Value>,
    /// Whether the host's input has ended.
    ended: bool,
    closing: Closing,
}

enum Stage {
    /// `initialize` waits for its answer.
    Initializing,
    /// `thread/start` waits for its answer.
    Starting,
    /// The thread has started, with this ID.
    Open(String),
    /// The thread couldn't start.
    Failed,
}

/// A skill of Codex's, as a command.
#[derive(PartialEq)]
struct Skill {
    command: AvailableCommand,
    /// Its `SKILL.md`, by which Codex tells it from another of that name.
    path: String,
}

/// The turn of one of the host's prompts.
struct Turn {
    prompt: Id,
    /// The ID of the driver's `turn/start`.
    request: i64,
    /// Codex's ID for the turn, once Codex has said it.
    id: Option<String>,
    /// Whether the host cancelled it.
    cancelled: bool,
    /// Whether the driver has asked Codex to interrupt it.
    interrupted: bool,
    /// Per-response token usages accumulated during this turn.
    requests: Vec<TurnUsage>,
}

/// A tool call that has started, as the host got it, with the last
/// [`SHOWN`] bytes of what it wrote so far.
struct Call {
    started: ToolCall,
    output: String,
    /// Whether the host got it without its content, because the line that
    /// started it was too long.
    bare: bool,
}

/// A question of Codex's.
struct Asked {
    /// The ID of Codex's request.
    request: Value,
    question: Question,
}

/// What Codex asks about, and so how its answer is written.
enum Question {
    /// A command or a patch, with the decision that remembers the answer,
    /// if Codex offers one.
    Decision(Option<Value>),
    /// More permissions, which a yes grants as asked.
    Permissions(Value),
}

/// What Codex's model reads when a client refuses a tool call, or when `ap`
/// can't pass a question on: `decline`, which refuses that call and goes
/// on with the turn.
const DECLINE: &str = "decline";

impl Codex {
    /// A driver for a session whose working directory is `cwd`, and what it
    /// sends first.
    pub fn new(cwd: &str) -> (Codex, Vec<Out>) {
        let driver = Codex {
            lines: Lines::outlining(&OUTLINED),
            cwd: cwd.to_owned(),
            stage: Stage::Initializing,
            queued: VecDeque::new(),
            turn: None,
            calls: BTreeMap::new(),
            streamed: BTreeSet::new(),
            asked: BTreeMap::new(),
            sent: THREAD_START,
            lists: 0,
            listing: false,
            skills: Vec::new(),
            last_total: None,
            ended: false,
            closing: Closing::default(),
        };
        let client = object(vec![
            ("name", text("ap")),
            ("version", text(env!("CARGO_PKG_VERSION"))),
        ]);
        let initialize = request(INITIALIZE, "initialize", vec![("clientInfo", client)]);
        (driver, initialize.into_iter().collect())
    }
}

impl Drive for Codex {
    fn host_message(&mut self, message: &[u8]) -> Vec<Out> {
        let sent = self.message(message);
        self.closing.pass(sent)
    }

    fn host_ended(&mut self) -> Vec<Out> {
        self.ended = true;
        let sent = self.ending();
        self.closing.pass(sent)
    }

    fn harness_output(&mut self, output: &[u8]) -> Vec<Out> {
        let lines = self.lines.split_checked(output).into_iter();
        let sent = lines
            .flat_map(|line| match line {
                // Nothing passes once the thread couldn't start.
                _ if matches!(self.stage, Stage::Failed) => Vec::new(),
                Ok(line) => self.line(&line),
                Err(outline) => self.long_line(&outline),
            })
            .collect();
        self.closing.pass(sent)
    }
}

impl Codex {
    /// What a message from the host sends: nothing, once the thread
    /// couldn't start, as for a line of Codex's.
    fn message(&mut self, message: &[u8]) -> Vec<Out> {
        if let Stage::Failed = self.stage {
            return Vec::new();
        }
        match acp::read(message) {
            Ok(Message::Request {
                id,
                request: Request::Prompt { prompt, .. },
            }) => {
                self.queued.push_back((id, prompt));
                self.next_turn()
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

    /// Starts a turn with the prompt that waits first, once the thread has
    /// started and no turn runs, and ends Codex's input once none waits and
    /// the host's has ended. A prompt that may name a skill waits for them.
    fn next_turn(&mut self) -> Vec<Out> {
        let Stage::Open(thread) = &self.stage else {
            return Vec::new();
        };
        if self.turn.is_some() {
            return Vec::new();
        }
        let named = |(_, prompt): &(Id, Vec<Content>)| command(prompt).is_some();
        if self.listing && self.queued.front().is_some_and(named) {
            return Vec::new();
        }
        let Some((prompt, content)) = self.queued.pop_front() else {
            return self.ending();
        };
        let mut input: Vec<Value> = content.iter().map(input).collect();
        let skill = |name| self.skills.iter().find(|skill| skill.command.name == name);
        input.extend(command(&content).and_then(skill).map(|skill| {
            object(vec![
                ("type", text("skill")),
                ("name", text(&skill.command.name)),
                ("path", text(&skill.path)),
            ])
        }));
        self.sent += 1;
        let start = vec![("threadId", text(thread)), ("input", Value::Array(input))];
        match request(self.sent, "turn/start", start) {
            Some(sent) => {
                self.turn = Some(Turn {
                    prompt,
                    request: self.sent,
                    id: None,
                    cancelled: false,
                    interrupted: false,
                    requests: Vec::new(),
                });
                vec![sent]
            }
            None => {
                let why = "the prompt nests too deep to pass on to Codex";
                let mut sent: Vec<Out> = answer(prompt, Err(failure(why))).into_iter().collect();
                sent.extend(self.next_turn());
                sent
            }
        }
    }

    /// The end of Codex's input, once the host's has ended, the thread has
    /// started, and no turn runs or waits. A thread that couldn't start has
    /// ended Codex's input already, and one that never starts keeps it
    /// until the host stops the run.
    fn ending(&self) -> Vec<Out> {
        let idle = self.turn.is_none() && self.queued.is_empty();
        match (&self.stage, self.ended && idle) {
            (Stage::Open(_), true) => vec![Out::End],
            _ => Vec::new(),
        }
    }

    /// Interrupts the turn, and ends each prompt that waits as cancelled.
    fn cancel(&mut self) -> Vec<Out> {
        let mut sent: Vec<Out> = (self.queued.drain(..))
            .filter_map(|(id, _)| answer(id, Ok(StopReason::Cancelled)))
            .collect();
        if let Some(turn) = &mut self.turn {
            turn.cancelled = true;
        }
        sent.extend(self.interrupt());
        sent
    }

    /// `turn/interrupt` for a turn that the host cancelled, once Codex has
    /// named it, and only once.
    fn interrupt(&mut self) -> Option<Out> {
        let Stage::Open(thread) = &self.stage else {
            return None;
        };
        let turn = self.turn.as_mut()?;
        let id = turn
            .id
            .as_ref()
            .filter(|_| turn.cancelled && !turn.interrupted)?;
        turn.interrupted = true;
        let params = vec![("threadId", text(thread)), ("turnId", text(id))];
        self.sent += 1;
        request(self.sent, "turn/interrupt", params)
    }

    /// What one line of Codex's sends: nothing for a line that names a member
    /// twice, as ACP's reader takes no such message.
    fn line(&mut self, line: &[u8]) -> Vec<Out> {
        let Ok(message) = json::object(line, MAX_MESSAGE) else {
            let outline = self.lines.outline_deep(line);
            return outline.map_or(Vec::new(), |outline| self.long_line(&outline));
        };
        if message.repeated().is_some() {
            return Vec::new();
        }
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        // A line whose `method` isn't a string is neither a request nor an
        // answer.
        match (message.get("method"), message.get("id")) {
            (Some(Value::String(method)), Some(id)) => self.asks(id, method, Some(&params)),
            (Some(Value::String(method)), None) => self.notified(method, &params),
            (None, Some(Value::Number(id))) => {
                let result = match (message.get("result"), message.get("error")) {
                    (Some(result), None) => Ok(result),
                    (None, Some(error)) => Err(string(error, "message").unwrap_or_default()),
                    _ => return Vec::new(),
                };
                match id.parse() {
                    Ok(id) => self.answered(id, result),
                    Err(_) => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    /// What a line of Codex's that is too long or too deep sends, from its
    /// `outline`: a tool call's start, how one ended, or the answer to a
    /// request. If a list of skills is too long, the host keeps those it has.
    fn long_line(&mut self, outline: &[u8]) -> Vec<Out> {
        let Some(message) = outlined(outline) else {
            return Vec::new();
        };
        match (message.get("method"), message.get("id")) {
            (None, Some(Value::Number(id))) if self.lists(id.parse().ok()) => self.listed(None),
            // An ID that is too long itself is an array here, and gets no
            // answer.
            (Some(Value::String(method)), Some(id @ (Value::Number(_) | Value::String(_)))) => {
                self.asks(id, method, None)
            }
            (_, None) => self.long_item(&message).into_iter().collect(),
            _ => Vec::new(),
        }
    }

    /// What a notification that is too long or too deep sends.
    fn long_item(&mut self, message: &Value) -> Option<Out> {
        let params = message.get("params").filter(|params| self.runs(params))?;
        let item = params.get("item")?;
        match string(message, "method")? {
            "item/started" => self.started(item, true),
            "item/completed" => {
                let (status, _) = result(item, "")?;
                let call = self.calls.remove(string(item, "id")?)?;
                call_update(SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                    id: call.started.id,
                    status: Some(status),
                    ..ToolCallUpdate::default()
                }))
            }
            _ => None,
        }
    }

    /// Whether `params`, a notification's, are about the thread, while a turn
    /// of it runs.
    fn runs(&self, params: &Value) -> bool {
        match &self.stage {
            Stage::Open(thread) => {
                self.turn.is_some() && string(params, "threadId") == Some(thread)
            }
            _ => false,
        }
    }

    /// What Codex's answer to the driver's request `id` sends.
    fn answered(&mut self, id: i64, result: Result<&Value, &str>) -> Vec<Out> {
        match (&self.stage, id) {
            (Stage::Initializing, INITIALIZE) => match result {
                Ok(_) => {
                    self.stage = Stage::Starting;
                    let initialized = object(vec![("method", text("initialized"))]);
                    let config = object(vec![("bypass_hook_trust", Value::Bool(true))]);
                    let start = vec![("cwd", text(&self.cwd)), ("config", config)];
                    let mut sent: Vec<Out> = to_codex(&initialized).into_iter().collect();
                    match request(THREAD_START, "thread/start", start) {
                        Some(start) => sent.push(start),
                        None => return self.fail("the working directory can't be written".into()),
                    }
                    sent
                }
                Err(why) => self.fail(format!("Codex refused initialize: {why}")),
            },
            (Stage::Starting, THREAD_START) => match result {
                Ok(result) => match result.get("thread").and_then(|t| string(t, "id")) {
                    Some(thread) => {
                        self.stage = Stage::Open(thread.to_owned());
                        let mut sent: Vec<Out> = string(result, "model")
                            .map(|model| Out::Model(model.to_owned()))
                            .into_iter()
                            .collect();
                        sent.extend(self.list());
                        sent.extend(self.next_turn());
                        sent
                    }
                    None => self.fail("Codex's answer to thread/start names no thread".into()),
                },
                Err(why) => self.fail(format!("Codex couldn't start a thread: {why}")),
            },
            (Stage::Open(_), id) if self.lists(Some(id)) => self.listed(result.ok()),
            (Stage::Open(_), id) if self.turn.as_ref().is_some_and(|t| t.request == id) => {
                match result {
                    Ok(started) => {
                        let id = started.get("turn").and_then(|turn| string(turn, "id"));
                        self.named(id);
                        self.interrupt().into_iter().collect()
                    }
                    Err(why) => {
                        self.calls.clear();
                        let turn = self.turn.take().map(|turn| turn.prompt);
                        let mut sent: Vec<Out> = (turn.into_iter())
                            .filter_map(|prompt| answer(prompt, Err(failure(why))))
                            .collect();
                        sent.extend(self.next_turn());
                        sent
                    }
                }
            }
            _ => Vec::new(),
        }
    }

    /// The request for Codex's skills.
    fn list(&mut self) -> Option<Out> {
        self.lists += 1;
        let cwds = Value::Array(vec![text(&self.cwd)]);
        let sent = request(-self.lists, "skills/list", vec![("cwds", cwds)]);
        self.listing = sent.is_some();
        sent
    }

    /// Whether an answer to the request `id` is the one that the driver's last
    /// request for Codex's skills waits for.
    fn lists(&self, id: Option<i64>) -> bool {
        self.listing && id == Some(-self.lists)
    }

    /// What Codex's `answer` to that request sends: its skills as commands, if
    /// they changed, and the prompt that waited for them. Codex lists first
    /// the nearest of the skills that have one name. If it couldn't list them,
    /// the host keeps those it has.
    fn listed(&mut self, answer: Option<&Value>) -> Vec<Out> {
        self.listing = false;
        let data = answer.and_then(|answer| answer.get("data")?.as_array());
        let mut sent = Vec::new();
        if let Some(data) = data {
            let mut skills: Vec<Skill> = Vec::new();
            let listed = data.iter().filter_map(|of| of.get("skills")?.as_array());
            for listed in listed.flatten() {
                let (Some(name), Some(path), Some(Value::Bool(true))) = (
                    string(listed, "name"),
                    string(listed, "path"),
                    listed.get("enabled"),
                ) else {
                    continue;
                };
                if skills.iter().any(|skill| skill.command.name == name) {
                    continue;
                }
                skills.push(Skill {
                    command: AvailableCommand {
                        name: name.to_owned(),
                        description: string(listed, "description").unwrap_or_default().to_owned(),
                        hint: None,
                    },
                    path: path.to_owned(),
                });
            }
            if skills != self.skills {
                let commands = skills.iter().map(|skill| skill.command.clone()).collect();
                sent.extend(update(SessionUpdate::AvailableCommands(commands)));
                self.skills = skills;
            }
        }
        sent.extend(self.next_turn());
        sent
    }

    /// Records Codex's ID for the turn, if it hasn't one.
    fn named(&mut self, id: Option<&str>) {
        if let (Some(turn), Some(id)) = (&mut self.turn, id) {
            turn.id.get_or_insert_with(|| id.to_owned());
        }
    }

    fn fail(&mut self, why: String) -> Vec<Out> {
        self.stage = Stage::Failed;
        self.queued.clear();
        vec![Out::Failed(why)]
    }

    /// What a notification of Codex's sends: only those about the thread's
    /// turn, while one runs, and that its skills changed.
    fn notified(&mut self, method: &str, params: &Value) -> Vec<Out> {
        if method == "skills/changed" && matches!(self.stage, Stage::Open(_)) {
            return self.list().into_iter().collect();
        }
        if !self.runs(params) {
            return Vec::new();
        }
        let item = || params.get("item");
        let delta = || string(params, "delta").filter(|delta| !delta.is_empty());
        let chunk = |said: &str| Content::Text(said.to_owned());
        let sent = match method {
            "turn/started" => {
                let id = params.get("turn").and_then(|turn| string(turn, "id"));
                self.named(id);
                return self.interrupt().into_iter().collect();
            }
            "turn/completed" => return self.completed(params.get("turn")),
            "item/agentMessage/delta" => {
                let said = delta();
                self.streaming(said.and(string(params, "itemId")));
                update(SessionUpdate::AgentMessage(chunk(said.unwrap_or_default())))
                    .filter(|_| said.is_some())
            }
            "item/reasoning/summaryTextDelta" => {
                let said = delta();
                self.streaming(said.and(string(params, "itemId")));
                update(SessionUpdate::AgentThought(chunk(said.unwrap_or_default())))
                    .filter(|_| said.is_some())
            }
            // A summary's parts read as paragraphs.
            "item/reasoning/summaryPartAdded" => {
                let later = (params.get("summaryIndex"))
                    .and_then(acp::integer)
                    .is_some_and(|index| index > 0);
                update(SessionUpdate::AgentThought(chunk("\n\n"))).filter(|_| later)
            }
            "turn/plan/updated" => {
                let steps = params.get("plan").and_then(Value::as_array);
                let entries = steps.unwrap_or_default().iter().filter_map(entry).collect();
                update(SessionUpdate::Plan(entries))
            }
            "item/started" => item().and_then(|item| self.started(item, false)),
            "item/completed" => item().and_then(|item| self.ended(item)),
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                let running = method.starts_with("item/command");
                self.wrote(string(params, "itemId"), delta(), running)
            }
            "item/mcpToolCall/progress" => {
                let said = string(params, "message").unwrap_or_default();
                let id = string(params, "itemId").filter(|id| self.calls.contains_key(*id));
                id.and_then(|id| progress(id, said))
            }
            "serverRequest/resolved" => {
                let request = params.get("requestId");
                self.asked
                    .retain(|_, asked| Some(&asked.request) != request);
                None
            }
            "thread/tokenUsage/updated" => self.token_usage(params),
            _ => None,
        };
        sent.into_iter().collect()
    }

    /// Records that Codex wrote a part of the message or reasoning `id`.
    fn streaming(&mut self, id: Option<&str>) {
        if let Some(id) = id {
            self.streamed.insert(id.to_owned());
        }
    }

    /// What `turn/completed` sends: the answer to the prompt whose turn it
    /// ends, and the next prompt.
    fn completed(&mut self, ended: Option<&Value>) -> Vec<Out> {
        let ended = ended.unwrap_or(&Value::Null);
        let ours = match (&self.turn, string(ended, "id")) {
            (Some(Turn { id: Some(id), .. }), Some(ended)) => id == ended,
            (Some(_), _) => true,
            (None, _) => false,
        };
        let Some(turn) = self.turn.take_if(|_| ours) else {
            return Vec::new();
        };
        self.calls.clear();
        self.streamed.clear();
        let stopped = match string(ended, "status") {
            _ if turn.cancelled => Ok(StopReason::Cancelled),
            Some("interrupted") => Ok(StopReason::Cancelled),
            Some("failed") => Err(turn_failure(ended.get("error"))),
            _ => Ok(StopReason::EndTurn),
        };
        // Codex reports no tokens for a response that an interrupt cuts short,
        // and doesn't say whether it cut one.
        let usage = (string(ended, "status") != Some("interrupted"))
            .then(|| TurnUsage::sum(&turn.requests))
            .flatten()
            .and_then(reported);
        let mut sent: Vec<Out> = answer_with_usage(turn.prompt, stopped, usage)
            .into_iter()
            .collect();
        sent.extend(self.next_turn());
        sent
    }

    /// Accumulates per-response token counts from `thread/tokenUsage/updated`
    /// and emits a `usage_update` (with no cost) when Codex reports a context
    /// window size.
    fn token_usage(&mut self, params: &Value) -> Option<Out> {
        let turn = self.turn.as_mut()?;
        if let (Some(expected), Some(got)) = (turn.id.as_deref(), string(params, "turnId"))
            && expected != got
        {
            return None;
        }
        let token_usage = params.get("tokenUsage")?;
        let total = token_usage.get("total");
        if total.is_some() && total == self.last_total.as_ref() {
            return None;
        }
        self.last_total = total.cloned();
        let last = token_usage.get("last");
        let count = |name| last?.get(name).and_then(acp::uint);
        turn.requests.push(TurnUsage {
            input_tokens: count("inputTokens"),
            cached_read_tokens: count("cachedInputTokens"),
            cached_write_tokens: count("cacheWriteInputTokens"),
            output_tokens: count("outputTokens"),
            thought_tokens: count("reasoningOutputTokens"),
        });
        let size = token_usage
            .get("modelContextWindow")
            .and_then(acp::uint)
            .filter(|size| *size > 0)?;
        update(SessionUpdate::UsageUpdate(UsageUpdate {
            used: count("totalTokens")?,
            size,
            cost: None,
        }))
    }

    /// What an item's start sends: a tool call's start. It is `bare` if the
    /// item is only what an outline holds of it.
    fn started(&mut self, item: &Value, bare: bool) -> Option<Out> {
        let call = started(item)?;
        let sent = call_update(SessionUpdate::ToolCall(call.clone()));
        let call = Call {
            started: call,
            output: String::new(),
            bare,
        };
        self.calls.insert(call.started.id.clone(), call);
        sent
    }

    /// What an item's end sends: the rest of a message or of reasoning that
    /// Codex wrote none of yet, or the end of a tool call. A call that
    /// didn't start ends with all of it.
    fn ended(&mut self, item: &Value) -> Option<Out> {
        let id = string(item, "id")?;
        let unsaid = !self.streamed.remove(id);
        match string(item, "type")? {
            "agentMessage" => {
                let said = string(item, "text").filter(|said| unsaid && !said.is_empty())?;
                update(SessionUpdate::AgentMessage(Content::Text(said.to_owned())))
            }
            "reasoning" => {
                let parts = item.get("summary").and_then(Value::as_array)?;
                let parts: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
                let said = parts.join("\n\n");
                let said = Some(said).filter(|said| unsaid && !said.is_empty())?;
                update(SessionUpdate::AgentThought(Content::Text(said)))
            }
            _ => {
                let call = self.calls.remove(id);
                let output = call.as_ref().map_or("", |call| &call.output);
                let now = ended_call(item, output)?;
                match call {
                    // The end holds what Codex says of the call only once it
                    // ended, such as a web search's query.
                    Some(Call { started, .. }) => {
                        call_update(SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                            id: id.to_owned(),
                            title: Some(now.title).filter(|title| *title != started.title),
                            status: Some(now.status),
                            content: Some(now.content),
                            raw_input: (now.raw_input)
                                .filter(|now| started.raw_input.as_ref() != Some(now)),
                            ..ToolCallUpdate::default()
                        }))
                    }
                    None => call_update(SessionUpdate::ToolCall(now)),
                }
            }
        }
    }

    /// What a part of a call's output sends: for a command, which `running`
    /// says it is, an update that holds the last [`SHOWN`] bytes of what it
    /// wrote so far. A patch's output is kept for its end.
    fn wrote(&mut self, id: Option<&str>, delta: Option<&str>, running: bool) -> Option<Out> {
        let call = self.calls.get_mut(id?)?;
        call.output.push_str(delta?);
        if call.output.len() > SHOWN {
            let mut cut = call.output.len() - SHOWN;
            while !call.output.is_char_boundary(cut) {
                cut += 1;
            }
            call.output.drain(..cut);
        }
        running.then(|| progress(&call.started.id, &call.output))?
    }

    /// What a request of Codex's sends. The host isn't asked one that is too
    /// long or too deep, which has no `params` here.
    fn asks(&mut self, request: &Value, method: &str, params: Option<&Value>) -> Vec<Out> {
        let response = match method {
            "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/permissions/requestApproval" => match params {
                Some(params) => return self.question(request, method, params),
                None => Ok(refusal(method)),
            },
            "item/tool/requestUserInput" => {
                Ok(object(vec![("answers", Value::Object(Vec::new()))]))
            }
            "mcpServer/elicitation/request" => Ok(object(vec![
                ("action", text(DECLINE)),
                ("content", Value::Null),
                ("_meta", Value::Null),
            ])),
            _ => Err(format!("ap doesn't answer {method}")),
        };
        respond(request, response).into_iter().collect()
    }

    /// What Codex's question about a tool call sends: the question, for the
    /// host, or a decline, if it can't be asked.
    fn question(&mut self, request: &Value, method: &str, params: &Value) -> Vec<Out> {
        let Some(id) = string(params, "itemId") else {
            return respond(request, Ok(refusal(method))).into_iter().collect();
        };
        let question = match method {
            "item/permissions/requestApproval" => {
                Question::Permissions(params.get("permissions").cloned().unwrap_or(Value::Null))
            }
            // Codex takes a patch's answer for the rest of the session.
            "item/fileChange/requestApproval" => Question::Decision(Some(text("acceptForSession"))),
            _ => Question::Decision(always(params)),
        };
        let always = match &question {
            Question::Decision(always) => always.is_some(),
            Question::Permissions(_) => true,
        };
        let mut call = match self.calls.get(id) {
            Some(Call { bare: true, .. }) => {
                return respond(request, Ok(refusal(method))).into_iter().collect();
            }
            Some(call) => asked_about(&call.started),
            None => asked_about(&ToolCall {
                status: ToolStatus::Pending,
                ..unstarted(id, method, params)
            }),
        };
        // The directory that a patch's question also asks to write in, which
        // the patch's item doesn't hold.
        if let ("item/fileChange/requestApproval", Some(root)) =
            (method, string(params, "grantRoot"))
        {
            call.raw_input = Some(object(vec![("grantRoot", text(root))]));
        }
        self.sent += 1;
        let Some(sent) = ask(self.sent, call, options(always)) else {
            return respond(request, Ok(refusal(method))).into_iter().collect();
        };
        let asked = Asked {
            request: request.clone(),
            question,
        };
        self.asked.insert(self.sent, asked);
        vec![sent]
    }
}

/// The name of the command that a prompt's text starts with, if it does.
fn command(prompt: &[Content]) -> Option<&str> {
    let Some(Content::Text(said)) = prompt.first() else {
        return None;
    };
    let name = said.strip_prefix('/')?.split(char::is_whitespace).next();
    name.filter(|name| !name.is_empty())
}

/// One block of a prompt, as Codex's input: text.
fn input(content: &Content) -> Value {
    object(vec![
        ("type", text("text")),
        ("text", text(&prompt_text(content))),
        ("text_elements", Value::Array(Vec::new())),
    ])
}

/// The request `id` for `method`, with `params`, as a line for Codex.
fn request(id: i64, method: &str, params: Vec<(&str, Value)>) -> Option<Out> {
    to_codex(&object(vec![
        ("id", Value::Number(id.to_string())),
        ("method", text(method)),
        ("params", object(params)),
    ]))
}

/// The answer to Codex's request `id`: its result, or an error that says
/// why there is none.
fn respond(id: &Value, response: Result<Value, String>) -> Option<Out> {
    let member = match response {
        Ok(result) => ("result", result),
        Err(why) => (
            "error",
            object(vec![
                ("code", Value::Number(Error::METHOD_NOT_FOUND.to_string())),
                ("message", text(&why)),
            ]),
        ),
    };
    to_codex(&object(vec![("id", id.clone()), member]))
}

/// The error that answers the prompt of a turn that `error`, Codex's own,
/// ended. It is ACP's for an agent that isn't signed in when Codex calls the
/// turn unauthorized, or names HTTP's 401, which the model's provider
/// answered. The app server and a session file spell the same members in
/// their own ways.
pub(crate) fn turn_failure(error: Option<&Value>) -> Error {
    let member = |name| error.and_then(|error| error.get(name));
    let why = member("message").and_then(Value::as_str);
    let mut failed = failure(why.unwrap_or("Codex's turn failed"));
    let refused = |details: &Value| {
        let code = (details.get("httpStatusCode")).or_else(|| details.get("http_status_code"));
        matches!(code, Some(Value::Number(code)) if code == "401")
    };
    let signed_out = match member("codexErrorInfo").or_else(|| member("codex_error_info")) {
        Some(Value::String(info)) => info == "unauthorized",
        Some(Value::Object(info)) => info.iter().any(|(_, details)| refused(details)),
        _ => false,
    };
    if signed_out {
        failed.code = Error::AUTH_REQUIRED;
    }
    failed
}

/// The error that answers a prompt whose turn failed.
fn failure(why: &str) -> Error {
    Error {
        code: Error::INTERNAL,
        message: why.to_owned(),
        data: None,
    }
}

/// The decision that remembers a yes to a command, if Codex offers one:
/// for the rest of the session, or else as the rule it suggests.
fn always(params: &Value) -> Option<Value> {
    let offered = params.get("availableDecisions").and_then(Value::as_array)?;
    let session = text("acceptForSession");
    let rule = |decision: &&Value| decision.get("acceptWithExecpolicyAmendment").is_some();
    (offered.iter().find(|decision| **decision == session))
        .or_else(|| offered.iter().find(rule))
        .cloned()
}

/// The answer to a question about `method` that refuses it.
fn refusal(method: &str) -> Value {
    match method {
        "item/permissions/requestApproval" => granted(Value::Object(Vec::new()), "turn"),
        _ => object(vec![("decision", text(DECLINE))]),
    }
}

/// The answer that grants `permissions` for the `scope`.
fn granted(permissions: Value, scope: &str) -> Value {
    object(vec![("permissions", permissions), ("scope", text(scope))])
}

/// Codex's answer to its question `asked`, from the host's answer.
fn answered(asked: Asked, result: Result<Value, Error>) -> Option<Out> {
    let chosen = chosen(result);
    let response = match (asked.question, chosen) {
        (Question::Decision(_), Some(OptionKind::AllowOnce)) => {
            object(vec![("decision", text("accept"))])
        }
        (Question::Decision(Some(always)), Some(OptionKind::AllowAlways)) => {
            object(vec![("decision", always)])
        }
        (Question::Permissions(asked), Some(kind @ OptionKind::AllowOnce))
        | (Question::Permissions(asked), Some(kind @ OptionKind::AllowAlways)) => {
            // A grant names what was asked, and leaves out what wasn't.
            let asked = match asked {
                Value::Object(members) => {
                    let asked = members
                        .into_iter()
                        .filter(|(_, value)| *value != Value::Null);
                    Value::Object(asked.collect())
                }
                _ => Value::Object(Vec::new()),
            };
            let scope = match kind {
                OptionKind::AllowAlways => "session",
                _ => "turn",
            };
            granted(asked, scope)
        }
        (Question::Permissions(_), _) => refusal("item/permissions/requestApproval"),
        (Question::Decision(_), _) => refusal(""),
    };
    respond(&asked.request, Ok(response))
}

/// An entry of `update_plan`'s plan.
fn entry(step: &Value) -> Option<PlanEntry> {
    let status = match string(step, "status") {
        Some("inProgress") => PlanStatus::InProgress,
        Some("completed") => PlanStatus::Completed,
        _ => PlanStatus::Pending,
    };
    Some(PlanEntry {
        content: string(step, "step")?.to_owned(),
        priority: Priority::Medium,
        status,
    })
}

/// The update of a running call that holds `said`.
fn progress(id: &str, said: &str) -> Option<Out> {
    call_update(SessionUpdate::ToolCallUpdate(ToolCallUpdate {
        id: id.to_owned(),
        status: Some(ToolStatus::InProgress),
        content: Some(vec![said_content(said)]),
        ..ToolCallUpdate::default()
    }))
}

fn said_content(said: &str) -> ToolContent {
    ToolContent::Content(Content::Text(said.to_owned()))
}

/// `call` as the tool call a question is about.
fn asked_about(call: &ToolCall) -> ToolCallUpdate {
    ToolCallUpdate {
        id: call.id.clone(),
        title: Some(call.title.clone()),
        kind: Some(call.kind),
        status: None,
        content: Some(call.content.clone()),
        locations: Some(call.locations.clone()),
        raw_input: call.raw_input.clone(),
        raw_output: None,
    }
}

/// The tool call that a question is about, when its item hasn't started:
/// what the question itself says of it.
fn unstarted(id: &str, method: &str, params: &Value) -> ToolCall {
    let call = |title: &str, kind| ToolCall {
        id: id.to_owned(),
        title: title.to_owned(),
        kind,
        status: ToolStatus::Pending,
        content: Vec::new(),
        locations: Vec::new(),
        raw_input: None,
        raw_output: None,
    };
    match method {
        "item/commandExecution/requestApproval" => {
            let command = string(params, "command").unwrap_or("A command");
            let (title, kind) = command_title(command, params.get("commandActions"));
            ToolCall {
                raw_input: Some(object(vec![
                    ("command", text(command)),
                    ("cwd", params.get("cwd").cloned().unwrap_or(Value::Null)),
                ])),
                ..call(&title, kind)
            }
        }
        "item/fileChange/requestApproval" => call("Edit files", ToolKind::Edit),
        _ => ToolCall {
            raw_input: params.get("permissions").cloned(),
            ..call(
                string(params, "reason").unwrap_or("Grant more permissions"),
                ToolKind::Other,
            )
        },
    }
}

/// A command's title, and its kind: what it runs, as Codex parsed it when
/// it is one action, and else all of it.
fn command_title(command: &str, actions: Option<&Value>) -> (String, ToolKind) {
    let actions = actions.and_then(Value::as_array).unwrap_or_default();
    let [action] = actions else {
        return (command.to_owned(), ToolKind::Execute);
    };
    let kind = match string(action, "type") {
        Some("read") => ToolKind::Read,
        Some("listFiles" | "search") => ToolKind::Search,
        _ => ToolKind::Execute,
    };
    (
        string(action, "command").unwrap_or(command).to_owned(),
        kind,
    )
}

/// The `tool_call` that starts the item `item`, if it is a tool call.
fn started(item: &Value) -> Option<ToolCall> {
    let id = string(item, "id")?.to_owned();
    let field = |key| string(item, key);
    let input = |key| item.get(key).cloned();
    let call = |title: String, kind| ToolCall {
        id: id.clone(),
        title,
        kind,
        status: ToolStatus::Pending,
        content: Vec::new(),
        locations: Vec::new(),
        raw_input: None,
        raw_output: None,
    };
    Some(match field("type")? {
        "commandExecution" => {
            let command = field("command")?;
            let (title, kind) = command_title(command, item.get("commandActions"));
            ToolCall {
                raw_input: Some(object(vec![
                    ("command", text(command)),
                    ("cwd", input("cwd").unwrap_or(Value::Null)),
                ])),
                ..call(title, kind)
            }
        }
        "fileChange" => {
            let changes = item.get("changes").and_then(Value::as_array);
            let changes = changes.unwrap_or_default();
            let paths: Vec<&str> = changes.iter().filter_map(leaves).collect();
            let locations = (paths.iter())
                .map(|path| acp::Location {
                    path: (*path).to_owned(),
                    line: None,
                })
                .collect();
            ToolCall {
                content: changes.iter().flat_map(diffs).collect(),
                locations,
                ..call(format!("Edit {}", paths.join(", ")), ToolKind::Edit)
            }
        }
        "mcpToolCall" => ToolCall {
            raw_input: input("arguments"),
            ..call(
                format!("{}.{}", field("server")?, field("tool")?),
                ToolKind::Other,
            )
        },
        "dynamicToolCall" => ToolCall {
            raw_input: input("arguments"),
            ..call(field("tool")?.to_owned(), ToolKind::Other)
        },
        "collabAgentToolCall" => call(field("tool")?.to_owned(), ToolKind::Other),
        // Codex's newer tools for subagents, each sent once it succeeded.
        "subAgentActivity" => {
            let tool = match field("kind")? {
                "started" => "spawnAgent",
                "interacted" => "sendMessage",
                "interrupted" => "interruptAgent",
                // A subagent that ended is no call.
                _ => return None,
            };
            call(tool.to_owned(), ToolKind::Other)
        }
        "webSearch" => {
            let title = match field("query")? {
                "" => "Search the web".to_owned(),
                query => format!("Search the web for {query}"),
            };
            ToolCall {
                raw_input: Some(object(vec![("query", input("query")?)])),
                ..call(title, ToolKind::Fetch)
            }
        }
        "imageView" => {
            let path = field("path")?;
            ToolCall {
                locations: vec![acp::Location {
                    path: path.to_owned(),
                    line: None,
                }],
                ..call(format!("View {path}"), ToolKind::Read)
            }
        }
        _ => return None,
    })
}

/// The whole `tool_call` of the item `item`, if it is a tool call, once it
/// ended. `output` is what Codex has said that it wrote.
pub(crate) fn ended_call(item: &Value, output: &str) -> Option<ToolCall> {
    let (status, content) = result(item, output)?;
    Some(ToolCall {
        status,
        content,
        ..started(item)?
    })
}

/// How a tool call that the item `item` holds ended, and what it holds
/// then: a command's output, which is `output` if Codex gave none whole, a
/// patch's `diff`s, an MCP tool's text or error, or a dynamic tool's text.
/// A patch that failed holds what it wrote, which is `output`.
fn result(item: &Value, output: &str) -> Option<(ToolStatus, Vec<ToolContent>)> {
    let status = match string(item, "status") {
        Some("failed" | "declined" | "interrupted") => ToolStatus::Failed,
        Some("inProgress") => ToolStatus::InProgress,
        _ => ToolStatus::Completed,
    };
    let succeeded = matches!(item.get("success"), None | Some(Value::Bool(true)));
    let status = match succeeded {
        true => status,
        false => ToolStatus::Failed,
    };
    let texts = |blocks: Option<&Value>, kind: &str| -> Vec<ToolContent> {
        let blocks = blocks.and_then(Value::as_array).unwrap_or_default();
        (blocks.iter())
            .filter(|block| string(block, "type") == Some(kind))
            .filter_map(|block| string(block, "text"))
            .map(said_content)
            .collect()
    };
    let held = || match output {
        "" => Vec::new(),
        output => vec![said_content(output)],
    };
    let content = match string(item, "type")? {
        "commandExecution" => match string(item, "aggregatedOutput") {
            Some(whole) => vec![said_content(whole)],
            None => held(),
        },
        "fileChange" => match status {
            ToolStatus::Completed => {
                let changes = item.get("changes").and_then(Value::as_array);
                changes.unwrap_or_default().iter().flat_map(diffs).collect()
            }
            _ => held(),
        },
        "mcpToolCall" => match item.get("error").and_then(|error| string(error, "message")) {
            Some(error) => vec![said_content(error)],
            None => texts(item.get("result").and_then(|r| r.get("content")), "text"),
        },
        "dynamicToolCall" => texts(item.get("contentItems"), "inputText"),
        _ => Vec::new(),
    };
    Some((status, content))
}

/// The `diff`s of one file that a patch changes, in the file the patch
/// leaves: the file's text when the patch adds or deletes it, and else each
/// hunk's text before and after.
fn diffs(change: &Value) -> Vec<ToolContent> {
    let (Some(path), Some(diff)) = (leaves(change), string(change, "diff")) else {
        return Vec::new();
    };
    let kind = change.get("kind");
    let diff_of = |path: &str, old_text: Option<&str>, new_text: &str| ToolContent::Diff {
        path: path.to_owned(),
        old_text: old_text.map(str::to_owned),
        new_text: new_text.to_owned(),
    };
    match kind.and_then(|kind| string(kind, "type")) {
        Some("add") => vec![diff_of(path, None, diff)],
        Some("delete") => vec![diff_of(path, Some(diff), "")],
        Some("update") => (hunks(diff).iter())
            .map(|(old, new)| diff_of(path, Some(old), new))
            .collect(),
        _ => Vec::new(),
    }
}

/// The path of the file that a patch's change leaves: where it moves the
/// file, if it does.
fn leaves(change: &Value) -> Option<&str> {
    let moved = change
        .get("kind")
        .and_then(|kind| string(kind, "move_path"));
    moved.or_else(|| string(change, "path"))
}

/// The text before and after each hunk of a unified diff, from its context
/// and its removed and added lines.
fn hunks(diff: &str) -> Vec<(String, String)> {
    let mut hunks = Vec::new();
    let mut hunk: Option<(String, String)> = None;
    for line in diff.split_inclusive('\n') {
        if line.starts_with("@@") {
            hunks.extend(hunk.replace((String::new(), String::new())));
            continue;
        }
        let Some((old, new)) = &mut hunk else {
            continue;
        };
        let mut rest = line.chars();
        let mark = rest.next();
        let rest = rest.as_str();
        match mark {
            Some(' ') => {
                old.push_str(rest);
                new.push_str(rest);
            }
            Some('-') => old.push_str(rest),
            Some('+') => new.push_str(rest),
            _ => {}
        }
    }
    hunks.extend(hunk);
    hunks
}
