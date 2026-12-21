//! Claude Code's structured mode, in which the harness takes `stream-json`
//! on standard input and writes it on standard output, one JSON object to a
//! line, as Claude Code does with `-p --input-format stream-json`.
//!
//! It takes the text of each user message as a prompt, and takes the steps
//! in it, as [`steps`] says. When `FAKE_HARNESS_MODEL_FILE` or
//! `FAKE_HARNESS_MODEL` is set, the first turn starts with a `system/init`
//! event holding that model. The turn's first message is the report it
//! prints outside a session, as the model's text. Each step is a call to the
//! `Bash` tool, whose command is the step's line: a `tool_use` once the step
//! says something, asks something, or ends, then a `tool_result` that holds
//! all it said when it ends, which is an error if the step failed. A step
//! that fails stops the turn. A step that finds the harness isn't signed in
//! says so first as Claude Code does, in a message of the model's whose
//! `error` is `authentication_failed`.
//!
//! What a step tells of the model isn't a call to `Bash`: `text` is the
//! model's text, and `tool` a call to a tool of that name that completed,
//! whose input has the path as its `file_path`. The turn's `tokens` are the
//! `usage` of its `result`, and `cost`, which has to be in USD, is the
//! `total_cost_usd` there.
//!
//! `ask` asks with a `can_use_tool` request, and waits for its answer. An
//! interrupt stops the turn once its step ends, and at once while `ask`
//! waits. `request` fails, because Claude Code sends no request of ACP's.
//! A `result` ends each turn: `error_during_execution` after an interrupt,
//! an error that says why a step failed, or else `end_turn`. It exits once
//! its standard input closes.

use crate::steps::{self, Told, Turn};
use acp::{Error, TurnUsage};
use extensions::json::{self, Value};
use std::io::{self, BufRead, Write};
use std::sync::mpsc::{self, Receiver};
use std::thread;

/// Why a step stops when its turn was interrupted.
const INTERRUPTED: &str = "the turn was interrupted";

/// What Claude Code says when it isn't signed in.
const NOT_LOGGED_IN: &str = "Not logged in · Please run /login";

/// Takes each prompt on standard input until it closes.
pub fn serve(arguments: &[String]) {
    let (lines, received) = mpsc::channel();
    // A turn reads its host's messages too, as it waits for an answer.
    thread::spawn(move || {
        for line in io::stdin().lock().split(b'\n') {
            if line.ok().is_none_or(|line| lines.send(line).is_err()) {
                return;
            }
        }
    });
    let mut harness = Harness {
        received,
        calls: 0,
        started: false,
        cost: None,
    };
    while let Ok(line) = harness.received.recv() {
        let Some(message) = read(&line) else {
            continue;
        };
        match string(&message, "type") {
            Some("user") => harness.turn(&prompt(&message), arguments),
            // An interrupt between turns has nothing to stop.
            Some("control_request") => answer_request(&message),
            _ => {}
        }
    }
}

struct Harness {
    received: Receiver<Vec<u8>>,
    /// How many tool calls and questions it has started.
    calls: u64,
    /// Whether the first turn has started.
    started: bool,
    /// What the session has cost so far, in USD.
    cost: Option<f64>,
}

impl Harness {
    /// Takes the steps in `prompt`, and ends the turn with a `result`.
    fn turn(&mut self, prompt: &str, arguments: &[String]) {
        if !self.started {
            self.started = true;
            if let Some(model) = crate::reported_model() {
                write(&object(vec![
                    ("type", text("system")),
                    ("subtype", text("init")),
                    ("model", text(&model)),
                ]));
            }
        }
        let report = object(vec![
            ("type", text("text")),
            ("text", text(&crate::report(arguments, Some(prompt)))),
        ]);
        assistant(vec![report], None);
        let mut turn = Streaming {
            harness: self,
            step: None,
            interrupted: false,
            tokens: Vec::new(),
        };
        let taken = steps::take(prompt, arguments, &mut turn);
        let tokens = TurnUsage::sum(&turn.tokens);
        let ended = match (turn.interrupted, taken) {
            (true, _) => vec![
                ("subtype", text("error_during_execution")),
                ("is_error", Value::Bool(true)),
                ("errors", Value::Array(vec![text("Request was aborted.")])),
            ],
            (false, Ok(())) => vec![
                ("subtype", text("success")),
                ("is_error", Value::Bool(false)),
                ("result", text("")),
                ("stop_reason", text("end_turn")),
            ],
            (false, Err(why)) => vec![
                ("subtype", text("success")),
                ("is_error", Value::Bool(true)),
                ("result", text(&why)),
            ],
        };
        let mut result = vec![("type", text("result"))];
        result.extend(ended);
        result.extend(tokens.map(|tokens| ("usage", usage(&tokens))));
        let cost = self.cost.map(|cost| Value::Number(cost.to_string()));
        result.extend(cost.map(|cost| ("total_cost_usd", cost)));
        write(&object(result));
    }
}

/// A turn as it takes its steps.
struct Streaming<'a> {
    harness: &'a mut Harness,
    step: Option<Step>,
    interrupted: bool,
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

impl Streaming<'_> {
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
        self.harness.calls += 1;
        let id = format!("toolu_{}", self.harness.calls);
        step.call = Some(id.clone());
        let call = object(vec![
            ("type", text("tool_use")),
            ("id", text(&id)),
            ("name", text("Bash")),
            ("input", command(&step.line)),
        ]);
        assistant(vec![call], None);
        id
    }

    /// Hears a message from the host while the turn runs, and gives back
    /// the answer of one to the request `awaited`.
    fn hear(&mut self, line: &[u8], awaited: Option<&str>) -> Option<Value> {
        let message = read(line)?;
        match string(&message, "type")? {
            "control_request" => {
                let request = message.get("request")?;
                if string(request, "subtype") == Some("interrupt") {
                    self.interrupted = true;
                }
                answer_request(&message);
                None
            }
            "control_response" => {
                let response = message.get("response")?;
                let answers = string(response, "request_id").is_some_and(|id| Some(id) == awaited);
                answers.then(|| response.get("response").cloned().unwrap_or(Value::Null))
            }
            _ => None,
        }
    }
}

impl Turn for Streaming<'_> {
    fn next(&mut self, line: &str) {
        self.step = Some(Step {
            line: line.to_string(),
            call: None,
            said: String::new(),
        });
    }

    fn say(&mut self, text: &str) {
        self.call();
        if let Some(step) = &mut self.step {
            step.said.push_str(text);
            step.said.push('\n');
        }
    }

    fn ended(&mut self, taken: Result<(), String>) -> Result<(), String> {
        let id = self.call();
        let said = self.step.as_ref().map_or("", |step| &step.said);
        let said = match &taken {
            Ok(()) => said.to_string(),
            Err(why) => format!("{said}{why}"),
        };
        tool_result(&id, &said, taken.is_err());
        // An interrupt that came while the step ran stops the turn now.
        while let Ok(line) = self.harness.received.try_recv() {
            self.hear(&line, None);
        }
        match self.interrupted {
            true => Err(INTERRUPTED.to_string()),
            false => taken,
        }
    }

    fn ask(&mut self) -> Result<bool, String> {
        let call = self.call();
        self.harness.calls += 1;
        let asked = format!("ask-{}", self.harness.calls);
        let line = self.step.as_ref().map_or("", |step| &step.line);
        write(&object(vec![
            ("type", text("control_request")),
            ("request_id", text(&asked)),
            (
                "request",
                object(vec![
                    ("subtype", text("can_use_tool")),
                    ("tool_name", text("Bash")),
                    ("input", command(line)),
                    ("permission_suggestions", Value::Array(Vec::new())),
                    ("tool_use_id", text(&call)),
                ]),
            ),
        ]));
        while !self.interrupted {
            let Ok(line) = self.harness.received.recv() else {
                // With no input, no answer can come.
                self.interrupted = true;
                break;
            };
            if let Some(answer) = self.hear(&line, Some(&asked)) {
                return match string(&answer, "behavior") {
                    Some("allow") => Ok(true),
                    Some("deny") => Ok(false),
                    _ => Err(format!(
                        "the host's answer isn't an allow or a deny: {answer:?}"
                    )),
                };
            }
        }
        Err(INTERRUPTED.to_string())
    }

    fn request(&mut self, _: &str, _: Value) -> Result<Result<Value, Error>, String> {
        Err("Claude Code's structured mode sends no request of ACP's".to_string())
    }

    fn tell(&mut self, told: Told) -> Result<(), String> {
        match told {
            Told::Text(said) => {
                let said = object(vec![("type", text("text")), ("text", text(&said))]);
                assistant(vec![said], None);
            }
            Told::Thought(thought) => {
                let thought = object(vec![
                    ("type", text("thinking")),
                    ("thinking", text(&thought)),
                ]);
                assistant(vec![thought], None);
            }
            Told::Tool { path, title } => {
                self.harness.calls += 1;
                let id = format!("toolu_{}", self.harness.calls);
                let call = object(vec![
                    ("type", text("tool_use")),
                    ("id", text(&id)),
                    ("name", text(&title)),
                    ("input", object(vec![("file_path", text(&path))])),
                ]);
                assistant(vec![call], None);
                tool_result(&id, "", false);
            }
            Told::Tokens(tokens) => self.tokens.push(tokens),
            Told::Cost(cost) if cost.currency == "USD" => self.harness.cost = Some(cost.amount),
            Told::Cost(_) => return Err("Claude Code counts its cost in USD".to_string()),
            Told::Model(_) => {}
            Told::Unknown(_) => return Err(steps::NO_FILE.to_string()),
        }
        Ok(())
    }

    fn holds_output(&self) -> bool {
        true
    }

    fn signed_out(&mut self) -> String {
        let said = object(vec![("type", text("text")), ("text", text(NOT_LOGGED_IN))]);
        assistant(vec![said], Some("authentication_failed"));
        NOT_LOGGED_IN.to_string()
    }
}

/// The text of a user message's blocks, a line each.
fn prompt(message: &Value) -> String {
    let content = message
        .get("message")
        .and_then(|inner| inner.get("content"));
    let blocks = content.and_then(Value::as_array).unwrap_or_default();
    let texts = (blocks.iter()).filter_map(|block| string(block, "text"));
    texts.collect::<Vec<_>>().join("\n")
}

/// Answers a request of the host's: an interrupt with a success, and any
/// other with an error.
fn answer_request(message: &Value) {
    let Some(id) = message.get("request_id") else {
        return;
    };
    let subtype = message
        .get("request")
        .and_then(|request| string(request, "subtype"));
    let response = match subtype {
        Some("interrupt") => vec![("subtype", text("success")), ("request_id", id.clone())],
        _ => vec![
            ("subtype", text("error")),
            ("request_id", id.clone()),
            ("error", text("the harness doesn't answer this request")),
        ],
    };
    write(&object(vec![
        ("type", text("control_response")),
        ("response", object(response)),
    ]));
}

/// A message of the model's that holds `content`, and names `error`, as
/// Claude Code's message about an error of its own does.
fn assistant(content: Vec<Value>, error: Option<&str>) {
    let mut members = vec![
        ("type", text("assistant")),
        (
            "message",
            object(vec![
                ("role", text("assistant")),
                ("content", Value::Array(content)),
            ]),
        ),
        ("parent_tool_use_id", Value::Null),
    ];
    members.extend(error.map(|error| ("error", text(error))));
    write(&object(members));
}

/// What the tool call `id` gave the model.
fn tool_result(id: &str, said: &str, is_error: bool) {
    let result = object(vec![
        ("type", text("tool_result")),
        ("tool_use_id", text(id)),
        ("content", text(said)),
        ("is_error", Value::Bool(is_error)),
    ]);
    write(&object(vec![
        ("type", text("user")),
        (
            "message",
            object(vec![
                ("role", text("user")),
                ("content", Value::Array(vec![result])),
            ]),
        ),
        ("parent_tool_use_id", Value::Null),
    ]));
}

/// `tokens` as Claude Code counts them: `input_tokens` leaves out those that
/// it read from its cache or wrote there. It counts 0 for what it doesn't
/// know.
fn usage(tokens: &TurnUsage) -> Value {
    let read = tokens.cached_read_tokens.unwrap_or_default();
    let written = tokens.cached_write_tokens.unwrap_or_default();
    let input = tokens.input_tokens.unwrap_or_default();
    let count = |count: u64| Value::Number(count.to_string());
    object(vec![
        ("input_tokens", count(input.saturating_sub(read + written))),
        ("cache_read_input_tokens", count(read)),
        ("cache_creation_input_tokens", count(written)),
        (
            "output_tokens",
            count(tokens.output_tokens.unwrap_or_default()),
        ),
    ])
}

/// The input of a call to `Bash` that runs `line`.
fn command(line: &str) -> Value {
    object(vec![("command", text(line))])
}

fn read(line: &[u8]) -> Option<Value> {
    json::parse(std::str::from_utf8(line).ok()?)
}

/// `value` on a line of standard output, which the host may wait for.
fn write(value: &Value) {
    let Some(line) = json::line(value) else {
        return;
    };
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{line}").and_then(|()| stdout.flush());
}

fn object(members: Vec<(&str, Value)>) -> Value {
    let members = members.into_iter();
    Value::Object(
        members
            .map(|(name, value)| (name.to_string(), value))
            .collect(),
    )
}

fn text(text: &str) -> Value {
    Value::String(text.to_string())
}

fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}
