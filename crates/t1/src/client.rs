//! The fake client, in place of a tool of yours or an editor, for the checks
//! of the control API, and what those checks read of what it got.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use extensions::json::{self, Layout, Value};

use crate::guest_binary;
use crate::report::string;
use crate::scratch::Scratch;
use crate::started::Started;

/// How long a check waits for the client's next line: a guard against a
/// hang, far past the slowest boot and turn seen.
pub const LINE_WAIT: Duration = Duration::from_secs(180);

/// The fake client, which reads its script from the check, and whose lines
/// come through a channel, so that the check waits for each with a guard
/// against a hang. Each line it got is one JSON-RPC message, or the check
/// fails.
pub struct Client {
    process: Started,
    script: Option<ChildStdin>,
    lines: Receiver<String>,
    sent: i64,
}

impl Client {
    /// The client that `command` starts, once it has sent `initialize`, and
    /// read its answer.
    pub fn start(command: &mut Command) -> Client {
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut process = Started(command.spawn().unwrap());
        let script = process.0.stdin.take();
        let stdout = BufReader::new(process.0.stdout.take().unwrap());
        let (lines, received) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines() {
                if lines.send(line.unwrap()).is_err() {
                    return;
                }
            }
        });
        let mut client = Client {
            process,
            script,
            lines: received,
            sent: 0,
        };
        client.request("initialize", r#"{"protocolVersion":1}"#);
        client
    }

    /// Has the client send a request for `method` with `params`, and
    /// returns what it got before the answer, and the answer. In `params`,
    /// `{session}` is the ID of the last session that the client started.
    pub fn request(&mut self, method: &str, params: &str) -> (Vec<Value>, Value) {
        self.request_answering(method, params, None)
    }

    /// Sends a prompt with `text` to the session `session`, and answers each
    /// question that comes before the prompt's answer with the option whose
    /// ID is `chosen`. Returns what it got before the answer, and the
    /// answer. Only a client that [`Client::start`] started on `ap acp`
    /// itself can answer then, because the fake client sends its next line
    /// only once its request has an answer.
    pub fn prompt_answering(
        &mut self,
        session: &str,
        text: &str,
        chosen: &str,
    ) -> (Vec<Value>, Value) {
        self.request_answering("session/prompt", &prompt(session, text), Some(chosen))
    }

    /// [`Client::request`], which answers each question that comes before
    /// the answer with the option whose ID is `chosen`, if it is given.
    fn request_answering(
        &mut self,
        method: &str,
        params: &str,
        chosen: Option<&str>,
    ) -> (Vec<Value>, Value) {
        self.sent += 1;
        let script = self.script.as_mut().unwrap();
        writeln!(
            script,
            r#"{{"jsonrpc":"2.0","id":{},"method":"{method}","params":{params}}}"#,
            self.sent
        )
        .unwrap();
        let mut before = Vec::new();
        loop {
            let message = self.read();
            let id = Value::Number(self.sent.to_string());
            if message.get("id") == Some(&id) && message.get("method").is_none() {
                return (before, message);
            }
            let asks = at(&message, &["method"]).as_deref() == Some("session/request_permission");
            if let Some(chosen) = chosen.filter(|_| asks) {
                self.choose(&message, chosen);
            }
            before.push(message);
        }
    }

    /// The next message that the client gets, which it can get with no
    /// request of its own.
    pub fn read(&mut self) -> Value {
        message(&self.lines.recv_timeout(LINE_WAIT).expect("the next line"))
    }

    /// Has the client answer `question`, a request that it got, with the
    /// option whose ID is `chosen`. The answer is no request, so the client
    /// waits for nothing after it.
    pub fn choose(&mut self, question: &Value, chosen: &str) {
        let id = json::text(question.get("id").unwrap(), Layout::Compact);
        let script = self.script.as_mut().unwrap();
        writeln!(
            script,
            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"outcome":{{"outcome":"selected","optionId":{}}}}}}}"#,
            json::string(chosen)
        )
        .unwrap();
    }

    /// Starts a session of `agent` in `cwd`, and returns its ID.
    pub fn new_session(&mut self, agent: &str, cwd: &Path) -> String {
        let params = format!(
            r#"{{"cwd":{},"mcpServers":[],"_meta":{{"ap/agent":{}}}}}"#,
            json::string(cwd.to_str().unwrap()),
            json::string(agent),
        );
        let (_, answer) = self.request("session/new", &params);
        at(&answer, &["result", "sessionId"]).unwrap_or_else(|| panic!("{answer:?}"))
    }

    /// Takes a turn of the last session that the client started, with
    /// `text`, and returns its updates, once it has ended with `end_turn`.
    pub fn turn(&mut self, text: &str) -> Vec<Value> {
        let (updates, answer) = self.request("session/prompt", &prompt("{session}", text));
        assert_eq!(
            at(&answer, &["result", "stopReason"]).as_deref(),
            Some("end_turn"),
            "{answer:?}"
        );
        updates
    }

    /// Takes two turns of the last session that the client started, in
    /// which the fake harness puts a file in its working directory, the
    /// project at `/home/agent/project`. Each reports the agent's text, and
    /// the tool call and its end.
    pub fn put_two_files(&mut self) {
        for text in ["put made.txt by the session", "put again.txt and again"] {
            let updates = self.turn(text);
            let kinds: Vec<String> = (updates.iter())
                .map(|update| at(update, &["params", "update", "sessionUpdate"]).unwrap())
                .collect();
            assert_eq!(
                kinds,
                ["agent_message_chunk", "tool_call", "tool_call_update"]
            );
            assert_eq!(
                string(&report(&updates), &["directory"]),
                "/home/agent/project"
            );
        }
    }

    /// The client's process ID.
    pub fn id(&self) -> u32 {
        self.process.0.id()
    }

    /// Ends the client's script, which ends what it sends, and returns the
    /// status that the client exits with, once the other side hangs up.
    pub fn end(mut self) -> ExitStatus {
        drop(self.script.take());
        // Its output ends as it exits.
        loop {
            match self.lines.recv_timeout(LINE_WAIT) {
                Ok(line) => drop(message(&line)),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!("the client didn't exit"),
            }
        }
        self.process.0.wait().unwrap()
    }

    /// Ends the client's script, as [`Client::end`] does, and the client
    /// exits with status 0.
    pub fn hang_up(self) {
        let status = self.end();
        assert_eq!(status.code(), Some(0), "{status:?}");
    }
}

/// The fake client, as an editor that starts `acp`, an `ap acp` that
/// [`Scratch::command`] made, as its agent, under its timeout and with its
/// environment.
pub fn editor(acp: &Command) -> Command {
    let mut editor = Command::new(guest_binary::fake_client());
    editor
        .arg("--")
        .arg(acp.get_program())
        .args(acp.get_args())
        .env_clear()
        .envs(
            acp.get_envs()
                .filter_map(|(key, value)| Some((key, value?))),
        );
    editor
}

/// The params of a `session/prompt` to the session `session` with `text`.
fn prompt(session: &str, text: &str) -> String {
    format!(
        r#"{{"sessionId":{},"prompt":[{{"type":"text","text":{}}}]}}"#,
        json::string(session),
        json::string(text)
    )
}

/// `line`, which must be one JSON-RPC message.
fn message(line: &str) -> Value {
    let message = json::parse(line).unwrap_or_else(|| panic!("not JSON: {line}"));
    let version = message.get("jsonrpc").and_then(Value::as_str);
    assert_eq!(version, Some("2.0"), "not JSON-RPC: {line}");
    message
}

/// The string at `path` in `value`.
pub fn at(value: &Value, path: &[&str]) -> Option<String> {
    let found = path.iter().try_fold(value, |value, name| value.get(name))?;
    found.as_str().map(str::to_owned)
}

/// The fake harness's report, which is the first update of each of its
/// turns, as the agent's text.
pub fn report(updates: &[Value]) -> String {
    at(&updates[0], &["params", "update", "content", "text"]).unwrap()
}

/// The `result` of `answer`, as one line of JSON.
pub fn result(answer: &Value) -> String {
    let result = answer.get("result").unwrap_or_else(|| panic!("{answer:?}"));
    json::line(result).unwrap()
}

/// The rows that `ap ps` lists, each split into its columns, with the runs
/// that ended too if `all`.
pub fn ps(scratch: &Scratch, all: bool) -> Vec<Vec<String>> {
    let listed = scratch.ap(if all { &["ps", "-a"] } else { &["ps"] });
    assert_eq!(listed.status.code(), Some(0), "{listed:?}");
    let stdout = String::from_utf8(listed.stdout).unwrap();
    (stdout.lines().skip(1))
        .map(|row| row.split_whitespace().map(str::to_owned).collect())
        .collect()
}

/// The names of the active runs of `agent`, as `ap ps` lists them.
pub fn runs_of(scratch: &Scratch, agent: &str) -> Vec<String> {
    let rows = ps(scratch, false);
    let rows = rows.iter().filter(|row| row[1] == agent);
    rows.map(|row| row[0].clone()).collect()
}

/// How the run named `run` ended, as `ap ps -a` lists it: `exited`, and its
/// exit status, or `?` if none was recorded. The columns after its status
/// are left out.
pub fn ended(scratch: &Scratch, run: &str) -> Vec<String> {
    let rows = ps(scratch, true);
    let row = rows.iter().find(|row| row[0] == run);
    let row = row.unwrap_or_else(|| panic!("{rows:?}"));
    row[3..].iter().take(2).cloned().collect()
}
