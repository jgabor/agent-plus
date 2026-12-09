//! A session of the fake harness, which a client starts through the control
//! API: the client speaks ACP to `control::serve`, whose host starts each
//! session's run with `ap::session::start`, as `ap api` will. The run is the
//! static `ap`'s, in a scratch home, and `ap ps`, `ap logs`, `ap exec`, and
//! `ap stop` take it as they take any run.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{self, BufRead, BufReader, PipeWriter, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use acp::{AgentInfo, Error, RunInfo};
use ap::session::Session;
use control::{Host, Start, Started};
use extensions::json::{self, Value};
use t1::report::{array, string};
use t1::scratch::Scratch;
use t1::{guest_binary, os};

/// How long each `ap` that a check runs may take.
const TIMEOUT: Duration = Duration::from_secs(120);
/// How long a check waits for the server's next line: a guard against a
/// hang, far past the slowest boot and turn seen.
const LINE_WAIT: Duration = Duration::from_secs(180);
/// A Claude Code agent with a `PROMPT` of its own, which reaches nothing
/// that a session's rules don't allow.
const AGENTFILE: &str =
    "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nPROMPT put from-the-prompt.txt never\n";

/// A scratch home for the test `test`.
fn scratch(test: &str) -> Scratch {
    Scratch::new(
        env!("CARGO_TARGET_TMPDIR"),
        &format!("session-{test}"),
        os::put,
        TIMEOUT,
    )
}

/// What the control API needs of your host, with each session's run started
/// by the static `ap`, in a scratch home.
struct Sessions {
    home: PathBuf,
    runtime: PathBuf,
}

impl Host for Sessions {
    type Run = Session;

    fn agents(&self) -> Vec<AgentInfo> {
        Vec::new()
    }

    fn runs(&self) -> Vec<RunInfo> {
        Vec::new()
    }

    fn start(&self, start: &Start) -> Result<Started<Session>, Error> {
        let mut command = Command::new(guest_binary::ap());
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_RUNTIME_DIR", &self.runtime);
        ap::session::start(command, start)
    }

    fn warn(&self, warning: &str) {
        eprintln!("{warning}");
    }
}

/// A client of the control API, served on a thread of its own.
struct Client {
    to_server: Option<PipeWriter>,
    lines: Receiver<String>,
    server: Option<JoinHandle<()>>,
    sent: i64,
}

impl Client {
    /// A client that has sent `initialize`, and read its answer.
    fn start(scratch: &Scratch) -> Client {
        let (from_client, to_server) = io::pipe().unwrap();
        let (from_server, to_client) = io::pipe().unwrap();
        let host = Sessions {
            home: scratch.home.clone(),
            runtime: scratch.runtime.clone(),
        };
        let server = thread::spawn(move || control::serve(&host, None, from_client, to_client));
        let (lines, received) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(from_server).lines() {
                if lines.send(line.unwrap()).is_err() {
                    return;
                }
            }
        });
        let mut client = Client {
            to_server: Some(to_server),
            lines: received,
            server: Some(server),
            sent: 0,
        };
        let initialize = client.request("initialize", r#"{"protocolVersion":1}"#);
        client.answer(initialize);
        client
    }

    /// Sends a request for `method` with `params`, and returns its ID.
    fn request(&mut self, method: &str, params: &str) -> i64 {
        self.sent += 1;
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":{},"method":"{method}","params":{params}}}"#,
            self.sent
        );
        let to_server = self.to_server.as_mut().unwrap();
        writeln!(to_server, "{line}").unwrap();
        self.sent
    }

    /// The next message from the server.
    fn next(&self) -> Value {
        let line = (self.lines.recv_timeout(LINE_WAIT)).expect("the server's next line");
        json::parse(&line).unwrap_or_else(|| panic!("not JSON: {line}"))
    }

    /// The messages from the server before the answer to the request `id`,
    /// and the answer.
    fn answer(&self, id: i64) -> (Vec<Value>, Value) {
        let mut before = Vec::new();
        loop {
            let message = self.next();
            if message.get("id").and_then(number) == Some(id) && message.get("method").is_none() {
                return (before, message);
            }
            before.push(message);
        }
    }

    /// Starts a session of `agent` in `cwd`, with `meta` in the `_meta` of
    /// its `session/new` too, and returns the answer.
    fn new_session(&mut self, agent: &str, cwd: &Path, meta: &str) -> Value {
        let params = format!(
            r#"{{"cwd":{},"mcpServers":[],"_meta":{{"ap/agent":{}{meta}}}}}"#,
            json::string(cwd.to_str().unwrap()),
            json::string(agent),
        );
        let id = self.request("session/new", &params);
        self.answer(id).1
    }

    /// Sends `text` as a prompt to `session`, and returns the request's ID.
    fn prompt(&mut self, session: &str, text: &str) -> i64 {
        let params = format!(
            r#"{{"sessionId":{},"prompt":[{{"type":"text","text":{}}}]}}"#,
            json::string(session),
            json::string(text),
        );
        self.request("session/prompt", &params)
    }

    /// Closes `session`, and returns the answer.
    fn close(&mut self, session: &str) -> Value {
        let params = format!(r#"{{"sessionId":{}}}"#, json::string(session));
        let id = self.request("session/close", &params);
        self.answer(id).1
    }

    /// Takes a turn of `session` with `text`, and returns its updates and
    /// its stop reason.
    fn turn(&mut self, session: &str, text: &str) -> (Vec<Value>, String) {
        let id = self.prompt(session, text);
        let (updates, answer) = self.answer(id);
        let reason = at(&answer, &["result", "stopReason"]);
        (updates, reason.unwrap_or_else(|| panic!("{answer:?}")))
    }
}

impl Drop for Client {
    /// Hangs up, which stops each run that the client started, and waits
    /// for the server, which returns once each one has ended.
    fn drop(&mut self) {
        drop(self.to_server.take());
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

fn number(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.parse().ok(),
        _ => None,
    }
}

/// The string at `path` in `value`.
fn at(value: &Value, path: &[&str]) -> Option<String> {
    let found = path.iter().try_fold(value, |value, name| value.get(name))?;
    found.as_str().map(str::to_owned)
}

/// The kind of each of `updates`, which are `session/update`s.
fn kinds(updates: &[Value]) -> Vec<String> {
    (updates.iter())
        .map(|update| at(update, &["params", "update", "sessionUpdate"]).unwrap())
        .collect()
}

/// The fake harness's report, which is the first update of each of its
/// turns, as the agent's text.
fn report(updates: &[Value]) -> String {
    at(&updates[0], &["params", "update", "content", "text"]).unwrap()
}

/// The rows that `ap ps` lists, each split into its columns.
fn ps(scratch: &Scratch, all: bool) -> Vec<Vec<String>> {
    let listed = scratch.ap(if all { &["ps", "-a"] } else { &["ps"] });
    assert_eq!(listed.status.code(), Some(0), "{listed:?}");
    let stdout = String::from_utf8(listed.stdout).unwrap();
    (stdout.lines().skip(1))
        .map(|row| row.split_whitespace().map(str::to_owned).collect())
        .collect()
}

/// What `ap logs` prints of `run` on standard output.
fn logs(scratch: &Scratch, run: &str) -> String {
    let logged = scratch.ap(&["logs", run]);
    assert_eq!(logged.status.code(), Some(0), "{logged:?}");
    String::from_utf8(logged.stdout).unwrap()
}

/// Listens on this host's loopback, and answers the first connection with
/// a line.
fn answering_listener() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.write_all(b"from your host\n");
        }
    });
    port
}

// spec(Sessions): A session is a run, and its ACP session ID is its run name.
// spec(Sessions): A session is neither headless nor interactive, even for an agent with a `PROMPT`.
// spec(Sessions): Its harness starts in its own structured mode, takes one prompt after another, and stays open between turns.
// spec(Sessions): A session never sends the agent's `PROMPT`.
// spec(Sessions): Each turn's prompt is the one that its client sent, as `-p` replaces `PROMPT`.
// spec(Sessions): A session's `cwd` is what `--share <cwd>` is to `ap run`: a copy-on-write share that becomes the harness's working directory, and needs no approval, because your client sent it for you, as your shell would (see [SHARE](#share)).
// spec(Sessions): `ap/network` in the same `_meta` is an array of rules, each as `ap run --network` takes one, and does for the session what that option does for a run.
// spec(ap ps): A session (see [ap api](#ap-api)) is listed as any run is.
// spec(ap logs): A session's log holds each turn's prompt, with each of its lines started by `> `, then the agent's text, and a line for each tool call, which reads `tool: <title> (<status>)` with the call's last status in ACP's words, such as `completed`.
// spec(ap logs): `ap logs` writes it to standard output.
#[test]
fn a_session_takes_turns_in_a_copy_of_its_cwd_until_it_closes() {
    let scratch = scratch("turns");
    scratch.build("sessions", AGENTFILE);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("seen.txt"), "on your host\n").unwrap();
    let port = answering_listener();
    let mut client = Client::start(&scratch);

    let started = client.new_session(
        "sessions",
        &project,
        r#","ap/network":["+host.ap.internal"]"#,
    );
    let session = at(&started, &["result", "sessionId"]).unwrap_or_else(|| panic!("{started:?}"));
    let rows = ps(&scratch, false);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][..2], [session.clone(), "sessions".to_owned()]);

    let first = "put made.txt by the session";
    let (updates, reason) = client.turn(&session, first);
    assert_eq!(reason, "end_turn");
    assert_eq!(
        kinds(&updates),
        ["agent_message_chunk", "tool_call", "tool_call_update"]
    );
    let seen = report(&updates);
    // The harness took its prompts as ACP's, in no terminal, and was given
    // no prompt to start with.
    assert_eq!(string(&seen, &["directory"]), "/home/agent/project");
    assert!(seen.contains(r#""terminal":null"#), "{seen}");
    let arguments = array(&seen, &["arguments"]);
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == ["--input-format", "stream-json"])
    );
    assert_eq!(
        arguments.last().map(String::as_str),
        Some("--"),
        "{arguments:?}"
    );
    assert!(
        array(&seen, &["files"]).contains(&"seen.txt".to_owned()),
        "{seen}"
    );
    // The share is copy-on-write: the guest sees what it wrote, and your
    // host's directory is unchanged.
    let made = "/home/agent/project/made.txt";
    let exec = scratch.ap(&["exec", &session, "cat", made]);
    assert_eq!(exec.status.code(), Some(0), "{exec:?}");
    assert_eq!(exec.stdout, b"by the session\n");
    assert!(!project.join("made.txt").exists());
    // `ap/network` let the guest reach your host, which `NETWORK -` doesn't.
    let reach = format!("exec 3<>/dev/tcp/host.ap.internal/{port} && timeout 20 head -n 1 <&3");
    let reached = scratch.ap(&["exec", &session, "bash", "-c", &reach]);
    assert_eq!(reached.stdout, b"from your host\n", "{reached:?}");

    let second = "put again.txt and again";
    let (updates, reason) = client.turn(&session, second);
    assert_eq!(reason, "end_turn");
    assert_eq!(
        string(&report(&updates), &["directory"]),
        "/home/agent/project"
    );
    assert!(!report(&updates).contains("from-the-prompt"));
    let logged = logs(&scratch, &session);
    let expected = format!(
        "> {first}\n{seen}\ntool: {first} (completed)\n> {second}\n{}\ntool: {second} (completed)\n",
        report(&updates),
    );
    assert_eq!(logged, expected);

    let closed = client.close(&session);
    assert!(closed.get("result").is_some(), "{closed:?}");
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
    assert_eq!(logs(&scratch, &session), expected);
}

// spec(Sessions): `ap/share` set to false in the `_meta` of `session/new` leaves `cwd` unshared, and then the Agentfile's shares alone decide, as with `ap run` and no `--share`.
// spec(Sessions): A `session/new` that `ap run` would refuse, such as one that names an agent that isn't in your store, or a `cwd` that isn't a directory, is an error, and starts nothing.
// spec(Turns): When a session's run ends during a turn, for any other reason, `session/prompt` answers with an error that says the run ended.
// spec(Turns): A later request with its session ID is an error.
// spec(Sessions): A session also ends with `session/close`, with `ap stop`, and after the 24 hours of [Run](#run), as any run does.
#[test]
fn a_session_that_ap_stop_ends_during_a_turn_answers_the_prompt_with_an_error() {
    let scratch = scratch("stopped");
    scratch.build("sessions", AGENTFILE);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("seen.txt"), "on your host\n").unwrap();
    let mut client = Client::start(&scratch);

    let missing = client.new_session("missing", &project, "");
    let message = at(&missing, &["error", "message"]).unwrap_or_else(|| panic!("{missing:?}"));
    assert!(message.contains("no agent is named missing"), "{message}");
    let file = client.new_session("sessions", &project.join("seen.txt"), "");
    let message = at(&file, &["error", "message"]).unwrap_or_else(|| panic!("{file:?}"));
    assert!(message.contains("isn't a directory"), "{message}");
    assert_eq!(ps(&scratch, true), Vec::<Vec<String>>::new());

    let started = client.new_session("sessions", &project, r#","ap/share":false"#);
    let session = at(&started, &["result", "sessionId"]).unwrap_or_else(|| panic!("{started:?}"));
    let id = client.prompt(&session, "await /home/agent/never");
    // The turn has started once the harness reports.
    let update = client.next();
    let seen = at(&update, &["params", "update", "content", "text"]).unwrap();
    assert_eq!(string(&seen, &["directory"]), "/home/agent");
    assert!(
        !array(&seen, &["files"]).contains(&"seen.txt".to_owned()),
        "{seen}"
    );
    let stopped = scratch.ap(&["stop", &session]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let (_, answer) = client.answer(id);
    let message = at(&answer, &["error", "message"]).unwrap_or_else(|| panic!("{answer:?}"));
    assert!(message.contains("the session's run ended"), "{message}");
    let later = client.prompt(&session, "say again");
    let (_, answer) = client.answer(later);
    assert!(answer.get("error").is_some(), "{answer:?}");
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());

    // The time limit is any run's, so `session/close` is the other end to
    // show.
    let started = client.new_session("sessions", &project, "");
    let other = at(&started, &["result", "sessionId"]).unwrap_or_else(|| panic!("{started:?}"));
    assert_eq!(ps(&scratch, false).len(), 1);
    let closed = client.close(&other);
    assert!(closed.get("result").is_some(), "{closed:?}");
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
}

// spec(Sessions): Where the Agentfile already shares `cwd`, its own share and mode stand, and the harness starts in that share.
// spec(Sessions): A `cwd` inside a directory that the Agentfile shares is shared already, and the harness starts at its place in the innermost such share.
#[test]
fn a_session_in_a_directory_that_the_agentfile_shares_starts_in_that_share() {
    let scratch = scratch("shared");
    let project = scratch.root.join("project");
    let cwd = project.join("src");
    fs::create_dir_all(&cwd).unwrap();
    scratch.build(
        "shares",
        "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nSHARE ../project /work rw\n",
    );
    let mut client = Client::start(&scratch);

    let started = client.new_session("shares", &cwd, "");
    let session = at(&started, &["result", "sessionId"]).unwrap_or_else(|| panic!("{started:?}"));
    let (updates, reason) = client.turn(&session, "put made.txt through the share");
    assert_eq!(reason, "end_turn");
    assert_eq!(string(&report(&updates), &["directory"]), "/work/src");
    // The share is `rw`, so the file is on your host already.
    let made = fs::read_to_string(cwd.join("made.txt")).unwrap();
    assert_eq!(made, "through the share\n");
    // And `cwd` has no share of its own beside it.
    let unshared = scratch.ap(&["exec", &session, "test", "!", "-e", "/home/agent/src"]);
    assert_eq!(unshared.status.code(), Some(0), "{unshared:?}");
}
