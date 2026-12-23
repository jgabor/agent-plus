//! The steps a prompt asks for: `put`, `delete`, `commit`, `mcp`, `call`,
//! `try`, `wait`, `act`, `session`, `say`, `lock`, `sign-in`, `signed-in`,
//! `serve`, `await`, `ask`, `request`, `text`, `tool`, `tokens`, `cost`,
//! `model`, and `unknown`.

use acp::{
    Answer, Content, Cost, Error, Location, Message, Notification, Request, SessionUpdate,
    StopReason, ToolCall, ToolKind, ToolStatus, TranscriptMeta, TurnUsage, UsageUpdate,
};
use extensions::json::{self, Layout, Value};
use git::{Id, Kind, Object, Repository, Target, TreeEntry};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Who makes the commits.
const IDENTITY: &str = "Fake Harness <fake-harness@localhost>";

/// What a prompt's steps say, and whom they ask: standard output, with no
/// one to ask, or a session's client, as [`crate::session`] says.
pub trait Turn {
    /// The step on `line` is next, if `line` is one.
    fn next(&mut self, line: &str);
    /// Says `text`, a line of what the step does.
    fn say(&mut self, text: &str);
    /// The step has ended, as `taken` says. An error stops the steps.
    fn ended(&mut self, taken: Result<(), String>) -> Result<(), String>;
    /// Asks whether the step may go on, and gives back whether it may.
    fn ask(&mut self) -> Result<bool, String>;
    /// Sends a request for `method` with `params`, and gives back its result,
    /// or its error.
    fn request(&mut self, method: &str, params: Value) -> Result<Result<Value, Error>, String>;
    /// Tells what the harness's model did, as `told` says, where the harness
    /// tells of its turns.
    fn tell(&mut self, told: Told) -> Result<(), String>;
    /// Whether standard output carries the turn, so that a program a step
    /// starts can't write there.
    fn holds_output(&self) -> bool;
    /// Says that the harness isn't signed in, as the real harness does, and
    /// gives back why the step fails.
    fn signed_out(&mut self) -> String {
        "not signed in. Run /login to sign in".to_string()
    }
}

/// File suffix for ACP-replayable session logs written by `fake-harness`.
pub const REPLAY_SUFFIX: &str = ".replay.jsonl";

/// The 16-byte SQLite 3 header that Antigravity's `latest_session` checks on
/// `<uuid>.db` files.
const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";

/// Which real harness `fake-harness` is standing in for, by `argv[0]`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HarnessKind {
    Claude,
    Codex,
    Antigravity,
    OpenCode,
}

/// Which real harness `fake-harness` is standing in for.
pub fn harness_kind() -> HarnessKind {
    let program = env::args_os().next().unwrap_or_default();
    match Path::new(&program).file_name().and_then(|n| n.to_str()) {
        Some("codex") => HarnessKind::Codex,
        Some("agy") => HarnessKind::Antigravity,
        Some("opencode") => HarnessKind::OpenCode,
        _ => HarnessKind::Claude,
    }
}

/// Where `fake-harness` stores and reads ACP-replayable session files.
pub fn replay_dir() -> PathBuf {
    if let Some(dir) = env::var_os("FAKE_HARNESS_REPLAY_DIR") {
        return PathBuf::from(dir);
    }
    let home = PathBuf::from(env::var_os("HOME").unwrap_or_default());
    match harness_kind() {
        HarnessKind::Antigravity => home.join(".gemini/antigravity-cli/conversations"),
        HarnessKind::OpenCode => home.join(".local/share/opencode/fake-sessions"),
        HarnessKind::Claude | HarnessKind::Codex => history(),
    }
}

/// Whether headless and interactive turns should be recorded as ACP replay
/// sessions (for `session/list` and `session/load`) instead of `.acp.jsonl`.
fn records_replay() -> bool {
    env::var_os("FAKE_HARNESS_REPLAY_DIR").is_some()
        || matches!(
            harness_kind(),
            HarnessKind::Antigravity | HarnessKind::OpenCode
        )
}

/// What a harness tells of its model's part in a turn.
pub enum Told {
    /// The model wrote this text.
    Text(String),
    /// The model wrote this reasoning text.
    Thought(String),
    /// The model called a tool, which completed.
    Tool {
        /// The file that the call was about.
        path: String,
        title: String,
    },
    /// The tokens of one request to the model.
    Tokens(TurnUsage),
    /// What the session has cost so far.
    Cost(Cost),
    /// The model that took the turn.
    Model(String),
    /// A line that is none of these.
    Unknown(String),
}

/// The call of a tool named `title` that completed on the file at `path`.
pub fn completed(id: String, path: String, title: String) -> SessionUpdate {
    SessionUpdate::ToolCall(ToolCall {
        id,
        title,
        kind: ToolKind::Other,
        status: ToolStatus::Completed,
        content: Vec::new(),
        locations: vec![Location { path, line: None }],
        raw_input: None,
        raw_output: None,
    })
}

/// The update that says what the session has cost. It says nothing of the
/// model's context.
pub fn costing(cost: Cost) -> SessionUpdate {
    SessionUpdate::UsageUpdate(UsageUpdate {
        used: 0,
        size: 0,
        cost: Some(cost),
    })
}

/// The turns of a harness outside a session, which print what their steps
/// say. Nothing can answer a question there, so each is denied, as a headless
/// harness, such as Claude Code in its print mode, denies a call that needs
/// your approval.
///
/// The harness keeps a turn that tells of its model in a file beside its
/// session's, which holds ACP's messages, one to a line, for `ap`'s
/// transcript of the run.
#[derive(Default)]
pub struct Printing {
    file: Option<PathBuf>,
    /// How many turns, and how many tool calls, the file has.
    turns: i64,
    calls: u64,
    turn: Kept,
}

/// The turn that runs, as the file holds it.
#[derive(Default)]
struct Kept {
    prompt: String,
    /// The ID of its request, once the file has it.
    id: Option<acp::Id>,
    tokens: Vec<TurnUsage>,
    model: Option<String>,
}

impl Printing {
    /// Takes the steps in `prompt`, as [`take`] says. A turn that a step
    /// fails has no answer in the file, as one that the harness's end cut
    /// short has none.
    pub fn turn(&mut self, prompt: &str, arguments: &[String]) -> Result<(), String> {
        self.turn = Kept {
            prompt: prompt.to_owned(),
            ..Kept::default()
        };
        take(prompt, arguments, self)?;
        let Some(id) = self.turn.id.take() else {
            return Ok(());
        };
        if records_replay() {
            // Touch `<id>.db` so Antigravity's host-side `latest_session`
            // picks up this session on `--resume`.
            if harness_kind() == HarnessKind::Antigravity {
                let db = replay_dir().join(format!("{}.db", session_id()?));
                let _ = fs::write(&db, SQLITE_HEADER);
            }
            return Ok(());
        }
        let meta = TranscriptMeta {
            time: None,
            usage: TurnUsage::sum(&self.turn.tokens),
            model: self.turn.model.take().or_else(super::reported_model),
        };
        let stop_reason = StopReason::EndTurn;
        let result = Answer::Prompt { stop_reason }.value_with_meta(&meta);
        self.keep(&Message::Response {
            id,
            result: Ok(result.map_err(|why| why.0)?),
        })
    }

    /// Adds `message` to the file.
    fn keep(&mut self, message: &Message) -> Result<(), String> {
        let line = (message.write()).map_err(|_| "a message is too long to keep".to_string())?;
        self.keep_line(&line)
    }

    fn keep_line(&mut self, line: &str) -> Result<(), String> {
        if records_replay() {
            let id = session_id()?;
            let file = match &self.file {
                Some(file) => file,
                None => {
                    let path = replay_dir().join(format!("{id}{REPLAY_SUFFIX}"));
                    self.file.insert(path)
                }
            };
            let cwd = env::current_dir()
                .map(|d| d.to_string_lossy().into_owned())
                .unwrap_or_default();
            let header = format!(
                "{{\"sessionId\":{},\"cwd\":{},\"updatedAt\":{}}}",
                super::quote(id),
                super::quote(&cwd),
                super::quote(&now_rfc3339())
            );
            return append(file, Some(&header), line);
        }
        let file = match &self.file {
            Some(file) => file,
            None => {
                let id = session_id()?;
                let file = session_file(id, format!("rollout-{}-{id}.jsonl", now().1))?;
                self.file.insert(file.with_extension("acp.jsonl"))
            }
        };
        append(file, None, line)
    }

    fn update(&mut self, update: SessionUpdate) -> Result<(), String> {
        self.keep(&Message::Notification(Notification::Update {
            session_id: session_id()?.to_owned(),
            update,
        }))
    }
}

impl Turn for Printing {
    fn next(&mut self, _: &str) {}

    fn say(&mut self, text: &str) {
        println!("{text}");
    }

    fn ended(&mut self, taken: Result<(), String>) -> Result<(), String> {
        taken
    }

    fn ask(&mut self) -> Result<bool, String> {
        Ok(false)
    }

    fn request(&mut self, _: &str, _: Value) -> Result<Result<Value, Error>, String> {
        Err(NO_CLIENT.to_string())
    }

    fn tell(&mut self, told: Told) -> Result<(), String> {
        if self.turn.id.is_none() {
            self.turns += 1;
            let id = acp::Id::Number(self.turns);
            self.turn.id = Some(id.clone());
            if records_replay() {
                self.update(SessionUpdate::UserMessage(Content::Text(
                    self.turn.prompt.clone(),
                )))?;
            } else {
                let prompt = vec![Content::Text(self.turn.prompt.clone())];
                let session_id = session_id()?.to_owned();
                self.keep(&Message::Request {
                    id,
                    request: Request::Prompt { session_id, prompt },
                })?;
            }
        }
        match told {
            Told::Text(text) => {
                self.say(&text);
                self.update(SessionUpdate::AgentMessage(Content::Text(text)))
            }
            Told::Thought(text) => self.update(SessionUpdate::AgentThought(Content::Text(text))),
            Told::Tool { path, title } => {
                self.calls += 1;
                self.update(completed(format!("call-{}", self.calls), path, title))
            }
            Told::Cost(cost) => self.update(costing(cost)),
            Told::Tokens(tokens) => {
                self.turn.tokens.push(tokens);
                Ok(())
            }
            Told::Model(model) => {
                self.turn.model = Some(model);
                Ok(())
            }
            Told::Unknown(line) => self.keep_line(&line),
        }
    }

    fn holds_output(&self) -> bool {
        false
    }
}

const NO_CLIENT: &str = "only a session has a client to ask";

/// Why `unknown` fails in a session.
pub const NO_FILE: &str = "a session has no file of messages";

/// Takes each step in `prompt`, one per line, in order, and stops at the
/// first one that fails, or when `turn` says to. A line that starts with no
/// step's word is left alone, so a prompt can say other things too.
/// `arguments` are the harness's own, which name its MCP configuration.
pub fn take(prompt: &str, arguments: &[String], turn: &mut dyn Turn) -> Result<(), String> {
    // What changed since the last commit, by path: a file's mode in git and
    // its new contents, or `None` for a deleted file.
    let mut changes: Changes = BTreeMap::new();
    for line in prompt.lines() {
        let line = line.trim_end_matches('\r');
        turn.next(line);
        match step(line, arguments, &mut changes, turn) {
            Ok(false) => {}
            taken => turn.ended(taken.map(drop))?,
        }
    }
    Ok(())
}

/// Takes the step on `line`, and says whether `line` is one that the harness
/// does, and not one that tells of its model.
fn step(
    line: &str,
    arguments: &[String],
    changes: &mut Changes,
    turn: &mut dyn Turn,
) -> Result<bool, String> {
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    match word {
        "put" => {
            let (path, text) = rest
                .split_once(' ')
                .filter(|(_, text)| !text.is_empty())
                .ok_or_else(|| format!("`{line}` needs a path and some text"))?;
            let parts = parts(path)?;
            let contents = format!("{text}\n").into_bytes();
            if let Some(parent) = Path::new(path).parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("couldn't make {}: {e}", parent.display()))?;
            }
            let mode = fs::write(path, &contents)
                .and_then(|()| fs::metadata(path))
                .map_err(|e| format!("couldn't put {path}: {e}"))?
                .permissions()
                .mode();
            // `put` keeps the mode of a file it replaces, and git keeps
            // only whether it is executable.
            let mode = if mode & 0o111 == 0 {
                0o100644
            } else {
                0o100755
            };
            changes.insert(parts, Some((mode, contents)));
        }
        "delete" => {
            let parts = parts(rest)?;
            fs::remove_file(rest).map_err(|e| format!("couldn't delete {rest}: {e}"))?;
            changes.insert(parts, None);
        }
        "commit" => {
            if rest.is_empty() {
                return Err(format!("`{line}` needs a message"));
            }
            commit(changes, rest).map_err(|e| format!("couldn't commit: {e}"))?;
            changes.clear();
        }
        "mcp" => start_server(arguments, rest, turn)?,
        "call" => call(arguments, line, rest, turn)?,
        "try" => try_call(arguments, line, rest, turn)?,
        "wait" => wait(arguments, line, rest, turn)?,
        "act" => act(arguments, line, rest, turn)?,
        "session" => {
            let (id, text) = rest
                .split_once(' ')
                .filter(|(id, text)| !id.is_empty() && !id.contains('/') && !text.is_empty())
                .ok_or_else(|| format!("`{line}` needs a session ID and some text"))?;
            let file = session_file(id, format!("rollout-{id}.jsonl"))?;
            append(&file, None, text)?;
        }
        "say" if !rest.is_empty() => say(rest)?,
        "say" => return Err(format!("`{line}` needs some text")),
        "lock" => lock(rest)?,
        "sign-in" if !rest.is_empty() => sign_in(rest)?,
        "sign-in" => return Err(format!("`{line}` needs some text")),
        "signed-in" => signed_in(turn)?,
        "serve" => serve(line, rest, turn)?,
        "await" if !rest.is_empty() => await_file(rest)?,
        "await" => return Err(format!("`{line}` needs a path")),
        "ask" if !rest.is_empty() => {
            let answer = match turn.ask()? {
                true => "allowed",
                false => "rejected",
            };
            turn.say(&format!("{answer} {rest}"));
        }
        "ask" => return Err(format!("`{line}` needs some text")),
        "request" => request_of_client(line, rest, turn)?,
        _ => {
            if let Some(told) = told(line, word, rest)? {
                turn.tell(told)?;
            }
            return Ok(false);
        }
    }
    Ok(true)
}

/// What the step on `line`, `word` and then `rest`, tells of the model, if
/// it is one that does.
fn told(line: &str, word: &str, rest: &str) -> Result<Option<Told>, String> {
    let needs = |what: &str| format!("`{line}` needs {what}");
    let told = match word {
        "text" if !rest.is_empty() => Told::Text(rest.to_owned()),
        "text" => return Err(needs("some text")),
        "thought" if !rest.is_empty() => Told::Thought(rest.to_owned()),
        "thought" => return Err(needs("some text")),
        "tool" => (rest.split_once(' '))
            .filter(|(path, title)| !path.is_empty() && !title.is_empty())
            .map(|(path, title)| Told::Tool {
                path: path.to_owned(),
                title: title.to_owned(),
            })
            .ok_or_else(|| needs("a path and a title"))?,
        "tokens" => {
            let counts = json::parse(rest).ok_or_else(|| needs("its counts as JSON"))?;
            Told::Tokens(TurnUsage::read(&counts, "tokens").map_err(|why| why.0)?)
        }
        "cost" => (rest.split_once(' '))
            .and_then(|(amount, unit)| {
                Some(Told::Cost(Cost {
                    amount: amount.parse().ok()?,
                    currency: unit.to_owned(),
                }))
            })
            .ok_or_else(|| needs("an amount and its unit"))?,
        "model" if !rest.is_empty() => Told::Model(rest.to_owned()),
        "model" => return Err(needs("a name")),
        "unknown" => Told::Unknown(rest.to_owned()),
        _ => return Ok(None),
    };
    Ok(Some(told))
}

/// Sends a request from `rest`, a `<method> <params>`, where the params are
/// a JSON value, and prints `answered`, the method, and its result, or
/// `refused`, the method, and its error, as JSON on that line. `line` is the
/// whole step.
fn request_of_client(line: &str, rest: &str, turn: &mut dyn Turn) -> Result<(), String> {
    let request = (rest.split_once(' '))
        .filter(|(method, _)| !method.is_empty())
        .and_then(|(method, params)| Some((method, json::parse(params)?)));
    let Some((method, params)) = request else {
        return Err(format!("`{line}` needs a method and its params as JSON"));
    };
    let said = match turn.request(method, params)? {
        Ok(result) => format!("answered {method} {}", json::text(&result, Layout::Compact)),
        Err(error) => {
            let error = Value::Object(vec![
                ("code".to_string(), Value::Number(error.code.to_string())),
                ("message".to_string(), Value::String(error.message)),
            ]);
            format!("refused {method} {}", json::text(&error, Layout::Compact))
        }
    };
    turn.say(&said);
    Ok(())
}

/// Takes an exclusive `flock` on the file at `path` without waiting, making
/// the file and the directories above it if they are absent, and holds the
/// lock until the harness exits.
fn lock(path: &str) -> Result<(), String> {
    let failed = |e: &dyn std::fmt::Display| format!("couldn't lock {path}: {e}");
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent).map_err(|e| failed(&e))?;
    }
    let file =
        (fs::OpenOptions::new().create(true).append(true).open(path)).map_err(|e| failed(&e))?;
    file.try_lock().map_err(|e| failed(&e))?;
    // The lock ends when its file closes, so keep it open.
    std::mem::forget(file);
    Ok(())
}

/// Starts the stdio MCP server `name` that [`server`] finds with
/// `arguments`, as a harness does: its `command`, with its
/// `args`, and its `env` added to the harness's own. Its output follows the
/// harness's, or is what the step says when `turn` holds standard output,
/// and it fails unless the server exits 0.
fn start_server(arguments: &[String], name: &str, turn: &mut dyn Turn) -> Result<(), String> {
    let server = server(arguments, name)?;
    let command = (server.get("command").and_then(Value::as_str))
        .ok_or_else(|| format!("the MCP server {name} has no command"))?;
    let strings = |values: &[Value]| -> Vec<String> {
        (values.iter().filter_map(Value::as_str))
            .map(str::to_string)
            .collect()
    };
    let args = strings(
        server
            .get("args")
            .and_then(Value::as_array)
            .unwrap_or_default(),
    );
    let env = (server
        .get("env")
        .and_then(Value::as_object)
        .unwrap_or_default()
        .iter())
    .filter_map(|(key, value)| Some((key, value.as_str()?)));
    // The report went out first, so the server's output follows it.
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut server = Command::new(command);
    server.args(args).envs(env).stdin(Stdio::null());
    let failed = |e: io::Error| format!("couldn't start the MCP server {name}: {e}");
    let status = match turn.holds_output() {
        true => {
            let output = (server.stderr(Stdio::inherit()).output()).map_err(failed)?;
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                turn.say(line);
            }
            output.status
        }
        false => server.status().map_err(failed)?,
    };
    match status.success() {
        true => Ok(()),
        false => Err(format!("the MCP server {name} ended with {status}")),
    }
}

/// The MCP server `name` in the file that follows `--mcp-config` in
/// `arguments`, or else in the `.mcp.json` of the project in the working
/// directory, which Claude Code finds on its own unless `arguments` has
/// `--strict-mcp-config`.
fn server(arguments: &[String], name: &str) -> Result<Value, String> {
    let given = (arguments.windows(2))
        .find(|pair| pair[0] == "--mcp-config")
        .map(|pair| pair[1].as_str());
    let strict = arguments.iter().any(|one| one == "--strict-mcp-config");
    let found = (!strict && Path::new(PROJECT_MCP).exists()).then_some(PROJECT_MCP);
    if given.or(found).is_none() {
        return Err(format!(
            "there is no --mcp-config, and no {PROJECT_MCP}, to find an MCP server in"
        ));
    }
    for config in given.into_iter().chain(found) {
        let text =
            fs::read_to_string(config).map_err(|e| format!("couldn't read {config}: {e}"))?;
        let servers = json::parse(&text)
            .and_then(|value| value.get("mcpServers").cloned())
            .ok_or_else(|| format!("{config} has no mcpServers"))?;
        if let Some(server) = servers.get(name) {
            return Ok(server.clone());
        }
    }
    Err(format!("no MCP server is named {name}"))
}

/// The file in a project that declares its MCP servers.
const PROJECT_MCP: &str = ".mcp.json";

/// How long a call may wait for its answer: past the 10 seconds that the
/// built-in server's `launch` waits for a window, and the desktop's start.
const CALL_WAIT: Duration = Duration::from_secs(60);

/// Calls the tool that [`tool_input`] reads from `rest`, as [`called`] does.
/// `line` is the whole step.
fn call(arguments: &[String], line: &str, rest: &str, turn: &mut dyn Turn) -> Result<(), String> {
    let (name, tool, input) = tool_input(line, rest)?;
    called(arguments, name, tool, input, turn)
}

/// Calls a tool as [`call`] does, and prints its result even when it is an
/// error, as a model that reads the error goes on.
fn try_call(
    arguments: &[String],
    line: &str,
    rest: &str,
    turn: &mut dyn Turn,
) -> Result<(), String> {
    let (name, tool, input) = tool_input(line, rest)?;
    let result = request(arguments, name, tool, input)?;
    say_called(name, tool, &result, turn);
    Ok(())
}

/// The server, the tool, and its arguments in `rest`, a `<server> <tool>
/// <arguments>`, where the arguments are a JSON object. `line` is the whole
/// step.
fn tool_input<'a>(line: &str, rest: &'a str) -> Result<(&'a str, &'a str, &'a str), String> {
    let mut words = rest.splitn(3, ' ');
    let (Some(name), Some(tool), Some(input)) = (words.next(), words.next(), words.next()) else {
        return Err(format!(
            "`{line}` needs a server, a tool, and its arguments"
        ));
    };
    if !matches!(json::parse(input), Some(Value::Object(_))) {
        return Err(format!("`{line}` needs its arguments as a JSON object"));
    }
    Ok((name, tool, input))
}

/// When `wait`, `act`, and `await` stop looking again: as long as a call
/// waits from now, far past the time an app takes to react, unless
/// `FAKE_HARNESS_WAIT` says how many seconds.
fn deadline() -> Result<Instant, String> {
    let wait = match env::var("FAKE_HARNESS_WAIT") {
        Err(_) => Some(CALL_WAIT),
        Ok(seconds) => seconds.parse().ok().map(Duration::from_secs),
    };
    (wait.and_then(|wait| Instant::now().checked_add(wait))).ok_or_else(|| {
        let seconds = env::var("FAKE_HARNESS_WAIT").unwrap_or_default();
        format!("FAKE_HARNESS_WAIT isn't a number of seconds the clock can wait: {seconds}")
    })
}

/// How long `wait`, `act`, and `await` wait before they look again.
const LOOK_AGAIN: Duration = Duration::from_millis(250);

/// Calls a tool from `rest`, a `<server> <tool> <arguments> holds <text>`,
/// or `lacks <text>`, where the arguments are a JSON object, until one of
/// its result's texts holds `<text>`, or none does, and prints the result
/// as [`called`] does. A result that is an error does neither. It calls the
/// tool again until the [`deadline`]. `line` is the whole step.
fn wait(arguments: &[String], line: &str, rest: &str, turn: &mut dyn Turn) -> Result<(), String> {
    let words = rest.split_once(' ').and_then(|(server, rest)| {
        let (tool, rest) = rest.split_once(' ')?;
        // The arguments end where one of the words does, after a whole JSON
        // object, so neither the object nor the text has to lack the words.
        let mut ends: Vec<(usize, &str)> = rest.match_indices(" holds ").collect();
        ends.extend(rest.match_indices(" lacks "));
        ends.sort();
        ends.into_iter().find_map(|(at, word)| {
            let (input, text) = (&rest[..at], &rest[at + word.len()..]);
            let object = matches!(json::parse(input), Some(Value::Object(_)));
            (object && !text.is_empty()).then_some((server, tool, input, word.trim(), text))
        })
    });
    let Some((server, tool, input, word, text)) = words else {
        return Err(format!(
            "`{line}` needs a server, a tool, its arguments as a JSON object, \
             and `holds` or `lacks` with a text"
        ));
    };
    let deadline = deadline()?;
    loop {
        let result = request(arguments, server, tool, input)?;
        let held = texts(&result).iter().any(|held| held.contains(text));
        if failure(&result).is_none() && held == (word == "holds") {
            say_called(server, tool, &result, turn);
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the tool {tool} of the MCP server {server} gave no result that \
                 {word} `{text}`. The last was {}",
                json::text(&result, Layout::Compact)
            ));
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(LOOK_AGAIN);
    }
}

/// Waits until there is a file at `path`, as a harness that waits for you
/// does. It looks again until the [`deadline`].
fn await_file(path: &str) -> Result<(), String> {
    let deadline = deadline()?;
    loop {
        match Path::new(path).try_exists() {
            Ok(true) => return Ok(()),
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            Ok(false) if Instant::now() < deadline => thread::sleep(LOOK_AGAIN),
            Ok(false) => return Err(format!("no file is at {path}")),
            Err(e) => return Err(format!("couldn't look for {path}: {e}")),
        }
    }
}

/// Presses an element by its name, from `rest`, a `<server> <window>
/// <name> <action>`, as a model would: it reads the window's tree with
/// `ui_tree`, and calls `ui_act` with the ID of the first element named
/// `<name>`, and `<action>`, as [`called`] calls a tool. An app puts a new
/// window's elements in its tree after the window opens, so it reads the
/// tree again until it holds the element, or until the [`deadline`].
/// `<name>` may hold spaces. `line` is the whole step.
fn act(arguments: &[String], line: &str, rest: &str, turn: &mut dyn Turn) -> Result<(), String> {
    let words = rest.split_once(' ').and_then(|(server, rest)| {
        let (window, rest) = rest.split_once(' ')?;
        let (element, action) = rest.rsplit_once(' ')?;
        let window = window.parse::<u64>().ok()?;
        (!element.is_empty() && !action.is_empty()).then_some((server, window, element, action))
    });
    let Some((server, window, element, action)) = words else {
        return Err(format!(
            "`{line}` needs a server, a window's ID, an element's name, and an action"
        ));
    };
    let deadline = deadline()?;
    let id = loop {
        let tree = request(
            arguments,
            server,
            "ui_tree",
            &format!(r#"{{"window":{window}}}"#),
        )?;
        let missing = match failure(&tree) {
            Some(text) => format!("the tool ui_tree of the MCP server {server} failed: {text}"),
            None => match texts(&tree).first().and_then(|text| json::parse(text)) {
                Some(root) => match named(&root, element) {
                    Some(id) => break id,
                    None => format!("the window {window} has no element named {element}"),
                },
                None => format!("the tool ui_tree of the MCP server {server} gave no tree"),
            },
        };
        if Instant::now() >= deadline {
            return Err(missing);
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(LOOK_AGAIN);
    };
    let input = format!(
        r#"{{"window":{window},"element":{},"action":{}}}"#,
        json::string(&id),
        json::string(action)
    );
    called(arguments, server, "ui_act", &input, turn)
}

/// The ID of the first element named `name`, in `element` or under it, as
/// `ui_tree` gives them, the element before those under it.
fn named(element: &Value, name: &str) -> Option<String> {
    let id = element.get("id").and_then(Value::as_str);
    match id.filter(|_| element.get("name").and_then(Value::as_str) == Some(name)) {
        Some(id) => Some(id.to_owned()),
        None => (element.get("children").and_then(Value::as_array))
            .unwrap_or_default()
            .iter()
            .find_map(|child| named(child, name)),
    }
}

/// Calls `tool` of the MCP server `name` with `input`, a JSON object, as
/// [`request`] does, and prints its result as [`say_called`] does. A tool
/// that answers with an error fails, with the text it gave.
fn called(
    arguments: &[String],
    name: &str,
    tool: &str,
    input: &str,
    turn: &mut dyn Turn,
) -> Result<(), String> {
    let result = request(arguments, name, tool, input)?;
    if let Some(text) = failure(&result) {
        return Err(format!(
            "the tool {tool} of the MCP server {name} failed: {text}"
        ));
    }
    say_called(name, tool, &result, turn);
    Ok(())
}

/// Prints `called`, the MCP server `name`, its `tool`, and the tool's
/// `result`, as one line of JSON.
fn say_called(name: &str, tool: &str, result: &Value, turn: &mut dyn Turn) {
    turn.say(&format!(
        "called {name} {tool} {}",
        json::text(result, Layout::Compact)
    ));
}

/// The result of `tool` of the MCP server `name`, called with `input`, a
/// JSON object. It finds the server as [`start_server`] does, and sends one
/// `tools/call` request to its `url`, over MCP's streamable HTTP transport,
/// as the built-in server takes it: plain `http`, with no session, and an
/// answer in JSON. A result can be a tool's error, which [`failure`] reads.
fn request(arguments: &[String], name: &str, tool: &str, input: &str) -> Result<Value, String> {
    let server = server(arguments, name)?;
    let url = (server.get("url").and_then(Value::as_str))
        .ok_or_else(|| format!("the MCP server {name} has no url"))?;
    let (address, path) = (url.strip_prefix("http://"))
        .map(|rest| rest.find('/').map_or((rest, "/"), |at| rest.split_at(at)))
        .ok_or_else(|| format!("the MCP server {name} isn't at an http:// URL: {url}"))?;
    let failed = |e: &dyn std::fmt::Display| format!("couldn't call the MCP server {name}: {e}");
    let body = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":{},"arguments":{input}}}}}"#,
        json::string(tool)
    );
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let mut connection = TcpStream::connect(address).map_err(|e| failed(&e))?;
    connection
        .set_read_timeout(Some(CALL_WAIT))
        .map_err(|e| failed(&e))?;
    connection
        .write_all(request.as_bytes())
        .map_err(|e| failed(&e))?;
    let mut answer = String::new();
    (connection.read_to_string(&mut answer)).map_err(|e| failed(&e))?;
    let (head, body) = (answer.split_once("\r\n\r\n")).ok_or_else(|| failed(&"no answer"))?;
    let status = head.lines().next().unwrap_or_default();
    let message = (status.split(' ').nth(1) == Some("200"))
        .then(|| json::parse(body))
        .flatten()
        .ok_or_else(|| failed(&format!("{status}: {}", body.trim_end())))?;
    match message.get("result") {
        Some(result) => Ok(result.clone()),
        None => {
            let reason = message.get("error").and_then(|error| error.get("message"));
            Err(failed(&reason.and_then(Value::as_str).unwrap_or(body)))
        }
    }
}

/// The text of a tool's `result`, if it is an error.
fn failure(result: &Value) -> Option<String> {
    (result.get("isError") == Some(&Value::Bool(true))).then(|| texts(result).join(" "))
}

/// The texts in a tool's `result`.
fn texts(result: &Value) -> Vec<&str> {
    let content = result.get("content").and_then(Value::as_array);
    (content.unwrap_or_default().iter())
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .collect()
}

/// Where the harness keeps its conversation history, as SPEC.md's
/// `PERSIST` says the real one does: in `sessions` in its [`configuration`]
/// when it runs as Codex, which its program's name says, and in `projects`
/// there when it runs as Claude Code.
pub fn history() -> PathBuf {
    configuration().join(match codex() {
        true => "sessions",
        false => "projects",
    })
}

/// The directory the harness keeps its files in, as the real one does:
/// `CODEX_HOME` for Codex, and `CLAUDE_CONFIG_DIR` for Claude Code, or
/// `~/.codex` and `~/.claude` when it is unset.
fn configuration() -> PathBuf {
    let (variable, otherwise) = match codex() {
        true => ("CODEX_HOME", ".codex"),
        false => ("CLAUDE_CONFIG_DIR", ".claude"),
    };
    match env::var_os(variable) {
        Some(directory) => PathBuf::from(directory),
        None => PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(otherwise),
    }
}

/// The file that holds the harness's sign-in, where SPEC.md's `PERSIST`
/// says the real one keeps it: `auth.json` for Codex, and
/// `.credentials.json` for Claude Code, in its [`configuration`].
fn credentials() -> PathBuf {
    configuration().join(match codex() {
        true => "auth.json",
        false => ".credentials.json",
    })
}

/// Signs in with `text`, as the real harness does once its login flow
/// ends: it replaces its [`credentials`] by rename with `text` and a
/// newline. Claude Code also records the account in its first-launch state,
/// `.claude.json`, which it replaces by rename too. That is in
/// `CLAUDE_CONFIG_DIR`, or in the home when it is unset. Codex holds both
/// its locks, `auth.lock` and `auth.json.lock`, while it writes.
fn sign_in(text: &str) -> Result<(), String> {
    let credentials = credentials();
    let failed = |path: &Path, e: io::Error| format!("couldn't sign in at {}: {e}", path.display());
    let held = match codex() {
        true => ["auth.lock", "auth.json.lock"]
            .map(|name| configuration().join(name))
            .into_iter()
            .map(|path| {
                let file = (fs::OpenOptions::new().create(true).append(true).open(&path))
                    .map_err(|e| failed(&path, e))?;
                file.lock().map_err(|e| failed(&path, e))?;
                Ok(file)
            })
            .collect::<Result<Vec<_>, String>>()?,
        false => {
            let state = match env::var_os("CLAUDE_CONFIG_DIR") {
                Some(directory) => PathBuf::from(directory),
                None => PathBuf::from(env::var_os("HOME").unwrap_or_default()),
            }
            .join(".claude.json");
            let account = format!("{{\"oauthAccount\":\"{text}\"}}\n");
            replace(&state, account.as_bytes()).map_err(|e| failed(&state, e))?;
            Vec::new()
        }
    };
    replace(&credentials, format!("{text}\n").as_bytes()).map_err(|e| failed(&credentials, e))?;
    drop(held);
    Ok(())
}

/// Says what the harness signed in with, or fails, as a real harness that
/// isn't signed in does when it runs headless.
fn signed_in(turn: &mut dyn Turn) -> Result<(), String> {
    match fs::read_to_string(credentials()) {
        Ok(text) => {
            turn.say(&format!("signed in as {}", text.trim_end()));
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(turn.signed_out()),
        Err(e) => Err(format!("couldn't read the sign-in: {e}")),
    }
}

/// Serves `<text>` from `rest`, a `<port> <text>`, as a web server the
/// agent starts would: it listens on `<port>` of the loopback, or a free
/// port for 0, prints `serving` and its URL, and answers one request with
/// `<text>` and a newline. It reads the request up to its blank line first,
/// and ends what it sends. Then it prints `answered` and its URL, and goes
/// on once the client hangs up. A server outlives its request, so a run
/// doesn't end while the answer is on its way to the host. `line` is the
/// whole step.
fn serve(line: &str, rest: &str, turn: &mut dyn Turn) -> Result<(), String> {
    let (port, text) = rest
        .split_once(' ')
        .filter(|(_, text)| !text.is_empty())
        .and_then(|(port, text)| Some((port.parse::<u16>().ok()?, text)))
        .ok_or_else(|| format!("`{line}` needs a port and some text"))?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .map_err(|e| format!("couldn't serve on port {port}: {e}"))?;
    let port = (listener.local_addr())
        .map_err(|e| format!("couldn't serve on port {port}: {e}"))?
        .port();
    let failed = |e: io::Error| format!("couldn't serve on port {port}: {e}");
    turn.say(&format!("serving http://127.0.0.1:{port}/"));
    let (mut connection, _) = listener.accept().map_err(failed)?;
    let mut request = BufReader::new((&connection).take(64 * 1024));
    let mut line = String::new();
    while request.read_line(&mut line).map_err(failed)? > 0 && !line.trim_end().is_empty() {
        line.clear();
    }
    let body = format!("{text}\n");
    let answer = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    connection.write_all(answer.as_bytes()).map_err(failed)?;
    // A client that resets the connection has hung up, even before it is
    // shut down, and what a client sends now is passed over.
    let _ = connection.shutdown(Shutdown::Write);
    turn.say(&format!("answered http://127.0.0.1:{port}/"));
    let _ = io::copy(&mut connection, &mut io::sink());
    Ok(())
}

/// Whether the harness runs as Codex.
fn codex() -> bool {
    harness_kind() == HarnessKind::Codex
}

/// The file of the session `id`, where the real harness keeps it. Claude
/// Code keeps a session in a directory for the working directory, named
/// for its path with each character that isn't an ASCII letter or digit as
/// `-`, once for each UTF-16 unit, though not shortened past 200
/// characters, as the real one is. Codex keeps one file for a session,
/// whose name ends in `-<id>.jsonl`, in a directory for the day it started,
/// and goes on writing that file. A new one is named `new`.
fn session_file(id: &str, new: String) -> Result<PathBuf, String> {
    let history = history();
    match codex() {
        true => {
            let ending = format!("-{id}.jsonl");
            let mut kept = Vec::new();
            super::list_files(&history, "", &mut kept);
            let found = kept.iter().find(|path| {
                (Path::new(path).file_name())
                    .is_some_and(|name| name.to_string_lossy().ends_with(&ending))
            });
            Ok(match found {
                Some(found) => history.join(found),
                None => history.join(now().0).join(new),
            })
        }
        false => {
            let directory = env::current_dir().map_err(|e| e.to_string())?;
            let mut named = String::new();
            for c in directory.to_string_lossy().chars() {
                match c.is_ascii_alphanumeric() {
                    true => named.push(c),
                    false => named.extend(std::iter::repeat_n('-', c.len_utf16())),
                }
            }
            Ok(history.join(named).join(format!("{id}.jsonl")))
        }
    }
}

/// Appends `text` and a newline to `file`, in place, as the real harness
/// appends to a session, after `first` and a newline when `file` is new.
fn append(file: &Path, first: Option<&str>, text: &str) -> Result<(), String> {
    let failed = |e: io::Error| format!("couldn't write the session {}: {e}", file.display());
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(failed)?;
    }
    let mut session = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .map_err(failed)?;
    let mut lines = String::new();
    if let Some(first) = first.filter(|_| session.metadata().is_ok_and(|kept| kept.len() == 0)) {
        lines.push_str(&format!("{first}\n"));
    }
    lines.push_str(&format!("{text}\n"));
    session.write_all(lines.as_bytes()).map_err(failed)
}

/// Says `text` in the conversation, as you would type it: appends it as a
/// message from you to the harness's session, in the real harness's format,
/// as [`session_file`] says.
fn say(text: &str) -> Result<(), String> {
    let id = session_id()?;
    let directory = env::current_dir().map_err(|e| e.to_string())?;
    let directory = super::quote(&directory.to_string_lossy());
    let (quoted, text) = (super::quote(id), super::quote(text));
    match codex() {
        true => {
            let (_, stamp) = now();
            let file = session_file(id, format!("rollout-{stamp}-{id}.jsonl"))?;
            let meta = format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":{quoted},\"cwd\":{directory},\"source\":\"exec\"}}}}"
            );
            let message = format!(
                "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":{text}}}]}}}}"
            );
            append(&file, Some(&meta), &message)
        }
        false => {
            let file = session_file(id, String::new())?;
            // `isMeta` keeps the guest from reading a turn here, because the
            // harness writes each turn itself in its `.acp.jsonl` file.
            let message = format!(
                "{{\"type\":\"user\",\"isMeta\":true,\"sessionId\":{quoted},\"cwd\":{directory},\"message\":{{\"role\":\"user\",\"content\":{text}}}}}"
            );
            append(&file, None, &message)
        }
    }
}

/// The ID of the session that the harness speaks in from its start to its
/// end: the one that it resumes, or else a new one.
fn session_id() -> Result<&'static str, String> {
    static ID: OnceLock<Result<String, String>> = OnceLock::new();
    let id = ID.get_or_init(|| {
        let arguments: Vec<String> = (env::args_os().skip(1))
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        match resumed(&arguments) {
            Some(id) => Ok(id.to_owned()),
            None => fs::read_to_string("/proc/sys/kernel/random/uuid")
                .map(|id| id.trim().to_owned())
                .map_err(|e| format!("couldn't make a session ID: {e}")),
        }
    });
    id.as_deref().map_err(Clone::clone)
}

/// The ID of the session that `arguments` resume, if they resume one: the
/// one after Claude Code's `--resume`, or after Codex's `resume`, before
/// the prompt.
fn resumed(arguments: &[String]) -> Option<&str> {
    let options = arguments.split(|argument| argument == "--").next()?;
    let flag = if codex() { "resume" } else { "--resume" };
    (options.windows(2))
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].as_str())
}

/// Current UTC timestamp in RFC 3339 format with millisecond precision.
fn now_rfc3339() -> String {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let (year, month, day, hour, minute, second) = utc_parts(since.as_secs());
    let millis = since.subsec_millis();
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// The UTC day and time now, as Codex names a session's day directory,
/// `<year>/<month>/<day>`, and its file, `<year>-<month>-<day>T<hour>-<minute>-<second>`.
fn now() -> (String, String) {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (year, month, day, hour, minute, second) = utc_parts(seconds);
    (
        format!("{year:04}/{month:02}/{day:02}"),
        format!("{year:04}-{month:02}-{day:02}T{hour:02}-{minute:02}-{second:02}"),
    )
}

fn utc_parts(seconds: u64) -> (i64, i64, i64, u64, u64, u64) {
    let of_day = seconds % 86_400;
    let (hour, minute, second) = (of_day / 3600, of_day / 60 % 60, of_day % 60);
    // Howard Hinnant's `civil_from_days`, for days since 1970-01-01.
    let days = (seconds / 86_400) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day, hour, minute, second)
}

/// The components of a relative path, which stays below the working
/// directory.
fn parts(path: &str) -> Result<Vec<String>, String> {
    let parts: Vec<String> = path.split('/').map(str::to_string).collect();
    if path.is_empty() || parts.iter().any(|p| matches!(p.as_str(), "" | "." | "..")) {
        return Err(format!("{path:?} isn't a path below the working directory"));
    }
    Ok(parts)
}

/// The files changed since the last commit.
type Changes = BTreeMap<Vec<String>, Option<(u32, Vec<u8>)>>;

/// Commits `changes` on top of the commit `HEAD` names, in `.git` in the
/// working directory, and moves `HEAD`, or the branch it names, to it. The
/// index stays as it was, as nothing reads it here.
fn commit(changes: &Changes, message: &str) -> Result<(), String> {
    if changes.is_empty() {
        return Err("nothing changed since the last commit".to_string());
    }
    let git_dir = PathBuf::from(".git");
    let repository = Repository::at(&git_dir);
    let failed = |e: git::Error| e.to_string();
    let (name, parent) = match repository.find_ref("HEAD").map_err(failed)? {
        None => return Err("there is no repository in .git".to_string()),
        Some(Target::Symbolic(name)) => {
            let parent = repository.resolve(&name).map_err(failed)?;
            (name, parent)
        }
        Some(Target::Object(id)) => ("HEAD".to_string(), Some(id)),
    };
    let mut tree = match parent {
        None => None,
        Some(parent) => Some(
            read(&repository, &parent, Kind::Commit)?
                .commit()
                .map_err(failed)?
                .tree,
        ),
    };
    for (parts, contents) in changes {
        let blob = match contents {
            None => None,
            Some((mode, contents)) => {
                let blob = Object {
                    kind: Kind::Blob,
                    data: contents.clone(),
                };
                Some((*mode, write(&git_dir, &repository, &blob)?))
            }
        };
        tree = edit(&git_dir, &repository, tree, parts, blob)?;
    }
    let tree = match tree {
        Some(tree) => tree,
        None => write(&git_dir, &repository, &Object::tree(Vec::new()))?,
    };
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
    let parents: Vec<Id> = parent.into_iter().collect();
    let commit = Object::new_commit(tree, &parents, IDENTITY, time, &format!("{message}\n"));
    let id = write(&git_dir, &repository, &commit)?;
    replace(&git_dir.join(&name), format!("{id}\n").as_bytes())
        .map_err(|e| format!("couldn't move {name}: {e}"))
}

/// The tree `tree` with the file at `parts` set to `blob`, a mode and an
/// object, or removed for
/// `None`. An empty tree is `None`, because git keeps no empty directory.
fn edit(
    git_dir: &Path,
    repository: &Repository,
    tree: Option<Id>,
    parts: &[String],
    blob: Option<(u32, Id)>,
) -> Result<Option<Id>, String> {
    let mut entries = match tree {
        None => Vec::new(),
        Some(tree) => read(repository, &tree, Kind::Tree)?
            .entries()
            .map_err(|e| e.to_string())?,
    };
    let name = parts[0].as_bytes();
    let old = entries.iter().position(|entry| entry.name == name);
    let old = old.map(|at| entries.remove(at));
    let new = if parts.len() == 1 {
        blob
    } else {
        let below = old.filter(|old| old.mode == 0o40000).map(|old| old.id);
        edit(git_dir, repository, below, &parts[1..], blob)?.map(|id| (0o40000, id))
    };
    if let Some((mode, id)) = new {
        entries.push(TreeEntry {
            mode,
            name: name.to_vec(),
            id,
        });
    }
    if entries.is_empty() {
        return Ok(None);
    }
    write(git_dir, repository, &Object::tree(entries)).map(Some)
}

/// The object `id`, which must be a `kind`.
fn read(repository: &Repository, id: &Id, kind: Kind) -> Result<Object, String> {
    match repository.object(id).map_err(|e| e.to_string())? {
        Some(object) if object.kind == kind => Ok(object),
        Some(object) => Err(format!("{id} is a {}, not a {kind}", object.kind)),
        None => Err(format!("{id} is missing")),
    }
}

/// Writes `object` as a loose object, unless the repository has it. It
/// renames a temporary file into place, because a copy-on-write share
/// refuses the hard link that [`Repository::write`] makes.
fn write(git_dir: &Path, repository: &Repository, object: &Object) -> Result<Id, String> {
    let id = object.id();
    if repository.contains(&id).map_err(|e| e.to_string())? {
        return Ok(id);
    }
    let hex = id.to_string();
    let mut raw = format!("{} {}\0", object.kind, object.data.len()).into_bytes();
    raw.extend_from_slice(&object.data);
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
    let dir = git_dir.join("objects").join(&hex[..2]);
    fs::create_dir_all(&dir)
        .and_then(|()| replace(&dir.join(&hex[2..]), &compressed))
        .map_err(|e| format!("couldn't write {hex}: {e}"))?;
    Ok(id)
}

/// Writes `contents` beside `path`, then renames it into place.
fn replace(path: &Path, contents: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".tmp.{}", std::process::id()));
    fs::write(&temp, contents)?;
    fs::rename(&temp, path)
}
