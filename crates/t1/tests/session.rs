//! A session of the fake harness, which a client starts through the control
//! API: the client speaks ACP to `control::serve`, whose host starts each
//! session's run with `ap::session::start`, as `ap api` will. The run is the
//! static `ap`'s, in a scratch home, and `ap ps`, `ap logs`, `ap exec`, and
//! `ap stop` take it as they take any run. The client answers the questions
//! that `ap` asks it.

#![cfg(target_os = "linux")]

use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, PipeWriter, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use acp::{AgentInfo, Error, RunInfo};
use agentfile::print_argument;
use ap::session::Session;
use control::{Host, Start, Started};
use extensions::json::{self, Layout, Value};
use t1::report::{array, string};
use t1::scratch::{Scratch, opened_once};
use t1::started::{Stop, children, wait_stopped_or_ended};
use t1::{guest_binary, os, reserve};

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
    Scratch::new(&format!("session-{test}"), os::put, TIMEOUT)
}

/// What the control API needs of your host, with each session's run started
/// by the static `ap`, in a scratch home, and with these variables, such as
/// the `PATH` where it finds your host's opener.
struct Sessions {
    home: PathBuf,
    runtime: PathBuf,
    variables: Vec<(&'static str, OsString)>,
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
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .envs(self.variables.iter().cloned());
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
        Client::start_with(scratch, Vec::new())
    }

    /// A client as [`Client::start`] makes one, whose sessions' runs have
    /// `variables` in their environment too.
    fn start_with(scratch: &Scratch, variables: Vec<(&'static str, OsString)>) -> Client {
        let (from_client, to_server) = io::pipe().unwrap();
        let (from_server, to_client) = io::pipe().unwrap();
        let host = Sessions {
            home: scratch.home.clone(),
            runtime: scratch.runtime.clone(),
            variables,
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
        self.send(&line);
        self.sent
    }

    fn send(&mut self, line: &str) {
        let to_server = self.to_server.as_mut().unwrap();
        writeln!(to_server, "{line}").unwrap();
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

    /// The next message from the server, which is a question about
    /// `session`.
    fn question(&self, session: &str) -> Value {
        let asked = self.next();
        let method = at(&asked, &["method"]);
        assert_eq!(
            method.as_deref(),
            Some("session/request_permission"),
            "{asked:?}"
        );
        let about = at(&asked, &["params", "sessionId"]);
        assert_eq!(about.as_deref(), Some(session), "{asked:?}");
        asked
    }

    /// Answers `question` with the option whose ID is `chosen`.
    fn choose(&mut self, question: &Value, chosen: &str) {
        let id = json::text(question.get("id").unwrap(), Layout::Compact);
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"outcome":{{"outcome":"selected","optionId":{}}}}}}}"#,
            json::string(chosen)
        );
        self.send(&line);
    }

    /// The ID of a new session of `agent` in `cwd`.
    fn session(&mut self, agent: &str, cwd: &Path) -> String {
        let started = self.new_session(agent, cwd, "");
        at(&started, &["result", "sessionId"]).unwrap_or_else(|| panic!("{started:?}"))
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

/// The title of the tool call that `question` is about, and its options,
/// as JSON.
fn asked(question: &Value) -> (String, String) {
    let title = at(question, &["params", "toolCall", "title"]).unwrap();
    let options = question
        .get("params")
        .and_then(|params| params.get("options"));
    (title, json::text(options.unwrap(), Layout::Compact))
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
// spec(Sessions): `ap ps`, `ap logs`, `ap exec`, `ap stop`, `ap attach`, `ap diff`, `ap apply`, and `ap discard` take it as they take any run.
// spec(ap logs): A session's log holds each turn's prompt, with each of its lines started by `> `, then the agent's text, and a line for each tool call, which reads `tool: <title> (<status>)` with the call's last status in ACP's words, such as `completed`.
// spec(ap logs): `ap logs` writes it to standard output.
// spec(What `ap` leaves out of ACP): An agent's files and commands stay in its VM.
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
// spec(Sessions): `ap ps`, `ap logs`, `ap exec`, `ap stop`, `ap attach`, `ap diff`, `ap apply`, and `ap discard` take it as they take any run.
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

/// The one process that `parent` started whose command line holds
/// `argument`.
fn child_with(parent: u32, argument: &str) -> u32 {
    let has = |pid: &u32| {
        let line = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        (line.split(|byte| *byte == 0)).any(|part| part == argument.as_bytes())
    };
    let found: Vec<u32> = children(parent).into_iter().filter(has).collect();
    match found[..] {
        [child] => child,
        ref others => panic!("{others:?} were started with {argument}"),
    }
}

// spec(Questions): A session's run ends once its guest leaves between 16 and 32 MiB of prompts and answers unread, and `session/prompt` answers with an error that says so.
#[test]
fn a_run_whose_guest_reads_none_of_its_messages_ends_with_an_error_that_says_so() {
    let scratch = scratch("unread");
    scratch.build("sessions", AGENTFILE);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let mut client = Client::start(&scratch);
    let session = client.session("sessions", &project);
    // With its run process stopped, the VM reads nothing.
    let holder = child_with(std::process::id(), project.to_str().unwrap());
    let held = Stop::new(child_with(holder, ap::runs::RUN_PROCESS));
    // Five of these are more than can wait. The server takes each message in
    // turn, so once it answers what follows the sixth, the session has them.
    let text = format!("await /home/agent/never\n{}", "x".repeat(3_500_000));
    let prompts: Vec<i64> = (0..6).map(|_| client.prompt(&session, &text)).collect();
    let listed = client.request("session/list", "{}");
    let (before, _) = client.answer(listed);
    assert!(before.is_empty(), "{before:?}");
    drop(held);
    for prompt in prompts {
        let (_, answer) = client.answer(prompt);
        let message = at(&answer, &["error", "message"]).unwrap_or_else(|| panic!("{answer:?}"));
        assert_eq!(
            message,
            "the session's run ended: its guest left more than 16 MiB of prompts and answers unread"
        );
    }
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
}

/// `ap run` writes the answer of a turn that the run's end cut short once the
/// run process has exited, so the run is active until then.
#[test]
fn a_run_stays_active_until_its_transcript_is_written() {
    let scratch = scratch("last-write");
    scratch.build("sessions", AGENTFILE);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let mut client = Client::start(&scratch);
    // With no share, no share server holds the run's record.
    let started = client.new_session("sessions", &project, r#","ap/share":false"#);
    let session = at(&started, &["result", "sessionId"]).unwrap_or_else(|| panic!("{started:?}"));
    let id = client.prompt(&session, "await /home/agent/never");
    // The turn has started once the harness reports.
    client.next();
    let answers = || {
        let traced = scratch.ap(&["trace", "--json", &session]);
        assert_eq!(traced.status.code(), Some(0), "{traced:?}");
        (String::from_utf8(traced.stdout).unwrap().lines())
            .filter(|line| {
                let read = acp::read_with_meta(line.as_bytes()).unwrap();
                matches!(read.0, acp::Message::Response { .. })
            })
            .count()
    };

    let ap_run = child_with(std::process::id(), project.to_str().unwrap());
    let run_process = child_with(ap_run, ap::runs::RUN_PROCESS);
    let held = Stop::new(ap_run);
    kill(run_process);
    wait_stopped_or_ended(run_process);
    assert_eq!(answers(), 0);
    let active = ps(&scratch, false);
    drop(held);
    let (_, answer) = client.answer(id);
    assert!(answer.get("error").is_some(), "{answer:?}");
    assert_eq!(answers(), 1);
    assert_eq!(active.len(), 1, "{active:?}");
    assert_eq!(active[0][0], session);

    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
    for args in [&["stop", &session][..], &["rm", "sessions"]] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
    }
}

/// Ends process `pid`, which this test's `ap run` started and hasn't reaped.
fn kill(pid: u32) {
    let status = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "kill {pid}");
}

// spec(Sessions): When the agent isn't signed in, its run ends with the harness's error, and `session/prompt` answers with an error that says so, except under OpenCode with no `MODEL` (see [MODEL under OpenCode](#model-under-opencode)).
// spec(Sessions): With `AUTH login`, that error names `ap run <agent> -p ""`, where you sign in.
// spec(Sessions): With `AUTH key` or `AUTH token`, that error names the host variable that `ap` reads the credential from.
// spec(Sessions): With no `AUTH` line, that error names `AUTH login`, which keeps a sign-in between runs.
#[test]
fn a_session_whose_agent_isn_t_signed_in_ends_and_names_what_signs_it_in() {
    let scratch = scratch("signed-out");
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let mut client = Client::start_with(
        &scratch,
        vec![
            ("ANTHROPIC_API_KEY", "a bad key".into()),
            ("CLAUDE_CODE_OAUTH_TOKEN", "a bad token".into()),
        ],
    );
    let fixes = [
        ("AUTH login\n", "`ap run sessions -p \"\"`"),
        ("AUTH key\n", "`ANTHROPIC_API_KEY`"),
        ("AUTH token\n", "`CLAUDE_CODE_OAUTH_TOKEN`"),
        ("", "`AUTH login`"),
    ];
    for (auth, fix) in fixes {
        scratch.build("sessions", &format!("{AGENTFILE}{auth}"));
        let session = client.session("sessions", &project);
        let id = client.prompt(&session, "signed-in");
        let (_, answer) = client.answer(id);
        let message = at(&answer, &["error", "message"]).unwrap_or_else(|| panic!("{answer:?}"));
        let named = (message.strip_prefix("sessions isn't signed in. "))
            // The harness's own error, as the fake says it the way Claude
            // Code does.
            .and_then(|rest| rest.strip_suffix(": Not logged in · Please run /login"))
            .unwrap_or_else(|| panic!("{message}"));
        assert!(named.contains(fix), "{auth}{message}");
        assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
        let later = client.prompt(&session, "say again");
        let (_, answer) = client.answer(later);
        assert!(answer.get("error").is_some(), "{answer:?}");
    }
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

// spec(Sessions): Wherever a session's `cwd` moves the working directory, a relative `PERMISSIONS` rule applies in both places, as with `ap run --share` (see [PERMISSIONS](#permissions)).
#[test]
fn a_session_applies_a_relative_permissions_rule_where_it_starts_and_where_the_agentfile_does() {
    let scratch = scratch("ruled");
    let project = scratch.root.join("project");
    let inside = project.join("src");
    let elsewhere = scratch.root.join("elsewhere");
    for dir in [&project, &inside, &elsewhere] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(".env"), "secret\n").unwrap();
    }
    scratch.build(
        "ruled",
        "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nSHARE ../project /work rw\nPERMISSIONS -read:.env\n",
    );
    let mut client = Client::start(&scratch);
    for (cwd, starts) in [
        (&inside, "/work/src"),
        (&elsewhere, "/home/agent/elsewhere"),
    ] {
        let session = client.session("ruled", cwd);
        for denied in [format!("{starts}/.env"), "/work/.env".to_owned()] {
            let read = scratch.ap(&["exec", &session, "cat", &denied]);
            let stderr = String::from_utf8_lossy(&read.stderr);
            assert!(stderr.contains("Permission denied"), "{denied}: {read:?}");
        }
    }
}

/// An agent on the fake harness that shares `data`, a directory in its build
/// context, which reaches nothing that a session's rules don't allow.
const SHARING: &str = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nSHARE data /data\n";

// spec(Grants): Without a terminal, a build or run that needs approval fails, unless the run is a session, which asks its client (see [Questions](#questions)).
// spec(Questions): Three questions reach the client as ACP's `session/request_permission`.
// spec(Questions): | A grant that needs approval at a run's start, such as a share that now resolves somewhere new (see [Grants](#grants)) | In the session's first turn, before the VM starts |
// spec(Questions): For a grant or a URL, `ap` names a tool call of its own, whose title shows what is asked, escaped as approval prompts are.
// spec(Questions): A grant's question offers `allow_always` and `reject_once`, because a grant approved at a run's start is added to the Agentfile's approval.
// spec(Questions): When nothing needs approval, the VM starts with `session/new`.
// spec(Questions): A no to a grant's question ends the session's run, and `session/prompt` answers with an error that names the grant.
#[test]
fn a_share_that_resolves_somewhere_new_is_asked_about_in_the_first_turn() {
    let scratch = scratch("grant");
    let context = scratch.root.join("sharing");
    fs::create_dir_all(context.join("data")).unwrap();
    scratch.build("sharing", SHARING);
    // Once the agent is built, `data` becomes a link to a directory outside
    // its build context, whose name holds a character that would turn the
    // text after it around.
    let elsewhere = scratch.root.join("else\u{202e}where");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("seen.txt"), "from elsewhere\n").unwrap();
    fs::remove_dir(context.join("data")).unwrap();
    symlink(&elsewhere, context.join("data")).unwrap();
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let grant = format!("PATH {}", print_argument(elsewhere.to_str().unwrap()));
    assert!(grant.ends_with("else\\u{202e}where"), "{grant}");
    let agentfile = print_argument(context.join("Agentfile").to_str().unwrap());
    let title = format!("{agentfile} asks for more than you approved:\n  {grant}\nApprove them?");
    let options = r#"[{"optionId":"yes","name":"Yes","kind":"allow_always"},{"optionId":"no","name":"No","kind":"reject_once"}]"#;
    let mut client = Client::start(&scratch);

    // The session starts before its VM does, and its first prompt asks.
    let refused = client.session("sharing", &project);
    assert_eq!(ps(&scratch, true), Vec::<Vec<String>>::new());
    let id = client.prompt(&refused, "put made.txt never");
    let question = client.question(&refused);
    assert_eq!(asked(&question), (title.clone(), options.to_owned()));
    assert_eq!(ps(&scratch, true), Vec::<Vec<String>>::new());
    client.choose(&question, "no");
    let (_, answer) = client.answer(id);
    let message = at(&answer, &["error", "message"]).unwrap_or_else(|| panic!("{answer:?}"));
    assert!(message.contains(&grant), "{message}");
    assert_eq!(ps(&scratch, true), Vec::<Vec<String>>::new());
    // A run that never started leaves no record behind.
    let runs = scratch.home.join(".local/share/ap/runs");
    assert!(!runs.join(&refused).exists());

    // Yes starts the VM, and adds the grant to the Agentfile's approval.
    let approved = client.session("sharing", &project);
    let id = client.prompt(&approved, "put made.txt by the session");
    let question = client.question(&approved);
    assert_eq!(asked(&question), (title, options.to_owned()));
    client.choose(&question, "yes");
    let (updates, answer) = client.answer(id);
    assert_eq!(
        at(&answer, &["result", "stopReason"]).as_deref(),
        Some("end_turn"),
        "{answer:?}"
    );
    assert_eq!(
        kinds(&updates),
        ["agent_message_chunk", "tool_call", "tool_call_update"]
    );
    let seen = scratch.ap(&["exec", &approved, "cat", "/data/seen.txt"]);
    assert_eq!(seen.stdout, b"from elsewhere\n", "{seen:?}");

    // So the next session asks nothing, and its VM starts with `session/new`.
    let next = client.session("sharing", &project);
    let rows = ps(&scratch, false);
    assert!(rows.iter().any(|row| row[0] == next), "{rows:?}");
    let (updates, reason) = client.turn(&next, "put made.txt again");
    assert_eq!(reason, "end_turn");
    assert_eq!(
        kinds(&updates),
        ["agent_message_chunk", "tool_call", "tool_call_update"]
    );
}

// spec(Questions): Three questions reach the client as ACP's `session/request_permission`.
// spec(Questions): | The guest's request to open a URL (see [Run](#run)) | When the guest asks |
// spec(Questions): For a grant or a URL, `ap` names a tool call of its own, whose title shows what is asked, escaped as approval prompts are.
// spec(Questions): A URL's question offers `allow_once` and `reject_once`.
// spec(Questions): On yes to a URL, `ap` opens it and relays its callback, as `ap run` does.
#[test]
fn a_url_the_guest_asks_to_open_opens_on_yes_and_its_callback_reaches_the_guest() {
    let scratch = scratch("open");
    scratch.build("sessions", AGENTFILE);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let (opened, path) = scratch.fake_opener();
    // The callback's port, held on your host until the check ends, so that
    // nothing else takes it. `ap` can bind it all the same.
    let (_held, port) = reserve(0, true).unwrap();
    let mut client = Client::start_with(&scratch, vec![("PATH", path)]);
    let session = client.session("sessions", &project);

    // The harness listens for the callback in the guest, as a harness that
    // signs in does, then asks to open a page whose URL names it. Claude
    // Code reports a tool call's output only once it ends, and the step's
    // call starts once it listens.
    let step = format!("serve {port} signed in");
    let id = client.prompt(&session, &step);
    while at(&client.next(), &["params", "update", "title"]).as_ref() != Some(&step) {}
    let url = format!(
        "https://sign-in.example/authorize?client_id=ap&redirect_uri=http://localhost:{port}/callback"
    );
    let asks = scratch.ap(&["exec", &session, "xdg-open", &url]);
    assert_eq!(asks.status.code(), Some(0), "{asks:?}");
    let question = client.question(&session);
    let title = format!("ap: open in your browser? {}", print_argument(&url));
    let options = r#"[{"optionId":"yes","name":"Yes","kind":"allow_once"},{"optionId":"no","name":"No","kind":"reject_once"}]"#;
    assert_eq!(asked(&question), (title, options.to_owned()));
    assert!(!opened.exists());
    client.choose(&question, "yes");
    let given = opened_once(&opened, 2, LINE_WAIT);
    assert!(given.starts_with(&format!("1\n{url}\n")), "{given:?}");

    // The callback is bound before the opener starts, so your browser's
    // redirect reaches the harness.
    let mut callback = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    callback.set_read_timeout(Some(LINE_WAIT)).unwrap();
    let request =
        "GET /callback?code=fake HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    callback.write_all(request.as_bytes()).unwrap();
    let mut answered = String::new();
    callback.read_to_string(&mut answered).unwrap();
    assert!(answered.ends_with("\r\n\r\nsigned in\n"), "{answered:?}");
    let (_, answer) = client.answer(id);
    assert_eq!(
        at(&answer, &["result", "stopReason"]).as_deref(),
        Some("end_turn"),
        "{answer:?}"
    );
}

/// The `file:` URI of `path`, with each byte of it escaped but a `/` and
/// those that a URI leaves unreserved.
fn file_uri(path: &Path) -> String {
    let mut uri = "file://".to_owned();
    for byte in path.as_os_str().as_encoded_bytes() {
        match byte.is_ascii_alphanumeric() || b"-._~/".contains(byte) {
            true => uri.push(char::from(*byte)),
            false => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

// spec(Sessions): A prompt takes text, links to files, and files that the client put in it, which reach the harness as text.
// spec(Sessions): A link to a file inside a share reaches the harness as the file's guest path, and any other link as the client sent it.
// spec(Sessions): Each symlink in a link's path is followed first, so where the file really is decides whether a share holds it.
#[test]
fn a_prompt_s_text_links_and_files_reach_the_harness_as_text() {
    let scratch = scratch("prompt");
    scratch.build("sessions", AGENTFILE);
    let project = scratch.root.join("my project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("seen.txt"), "on your host\n").unwrap();
    // The path you opened goes through a symlink.
    let opened = scratch.root.join("opened");
    symlink(&project, &opened).unwrap();
    symlink(&scratch.home, project.join("out")).unwrap();
    let mut client = Client::start(&scratch);
    let session = client.session("sessions", &opened);

    let elsewhere = file_uri(&opened.join("out/elsewhere.txt"));
    let notes = file_uri(&opened.join("notes.md"));
    let link = |uri: &str| {
        format!(
            r#"{{"type":"resource_link","uri":{},"name":"a"}}"#,
            json::string(uri)
        )
    };
    let prompt = [
        r#"{"type":"text","text":"read these"}"#.to_owned(),
        link(&file_uri(&project.join("seen.txt"))),
        link(&file_uri(&opened.join("seen.txt"))),
        link(&elsewhere),
        link("https://example.com/notes"),
        format!(
            r#"{{"type":"resource","resource":{{"uri":{},"text":"held by the client"}}}}"#,
            json::string(&notes)
        ),
    ];
    let params = format!(
        r#"{{"sessionId":{},"prompt":[{}]}}"#,
        json::string(&session),
        prompt.join(","),
    );
    let id = client.request("session/prompt", &params);
    let (updates, answer) = client.answer(id);
    let reason = at(&answer, &["result", "stopReason"]);
    assert_eq!(reason.as_deref(), Some("end_turn"), "{answer:?}");
    // The harness got one block of text each, which it reports a line each.
    assert_eq!(
        string(&report(&updates), &["prompt"]),
        format!(
            "read these\n/home/agent/my project/seen.txt\n/home/agent/my project/seen.txt\n\
             {elsewhere}\nhttps://example.com/notes\n\
             <context ref=\"{notes}\">\nheld by the client\n</context>"
        )
    );
}

/// A Claude Code agent that reaches nothing, whose harness edits its files
/// without asking, and asks before it runs a command.
const EDITING: &str = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nMODE edit\n";

// spec(Questions): Three questions reach the client as ACP's `session/request_permission`.
// spec(Questions): | A request by the harness under [`MODE`](#mode) | When the harness asks |
// spec(Questions): A harness's request names the harness's own tool call.
// spec(Questions): A harness's offers what the harness does.
#[test]
fn what_the_harness_asks_under_its_mode_reaches_the_client_about_its_own_tool_call() {
    let scratch = scratch("ask");
    scratch.build("editing", EDITING);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let in_mode = |seen: &str| {
        let arguments = array(seen, &["arguments"]);
        (arguments.windows(2)).any(|pair| pair == ["--permission-mode", "acceptEdits"])
    };
    // A run that isn't a session has its harness in that mode.
    let headless = scratch.ap(&["run", "editing", "-p", "say what you see"]);
    assert_eq!(headless.status.code(), Some(0), "{headless:?}");
    assert!(in_mode(&String::from_utf8(headless.stdout).unwrap()));

    let mut client = Client::start(&scratch);
    let session = client.session("editing", &project);
    for (chosen, heard) in [("allow_once", "allowed"), ("reject_once", "rejected")] {
        let step = "ask to run make";
        let id = client.prompt(&session, step);
        let mut before = Vec::new();
        let question = loop {
            let message = client.next();
            if at(&message, &["method"]).as_deref() == Some("session/request_permission") {
                break message;
            }
            before.push(message);
        };
        assert!(in_mode(&report(&before)), "{before:?}");
        // The question is about the tool call that the harness started.
        let started = (before.iter())
            .find(|update| {
                at(update, &["params", "update", "sessionUpdate"]).as_deref() == Some("tool_call")
            })
            .unwrap_or_else(|| panic!("{before:?}"));
        let call = at(started, &["params", "update", "toolCallId"]);
        assert!(call.is_some(), "{started:?}");
        assert_eq!(at(&question, &["params", "toolCall", "toolCallId"]), call);
        // Claude Code asks to allow the call once or to reject it, and
        // suggests no rule that would allow it always.
        let options = r#"[{"optionId":"allow_once","name":"Allow","kind":"allow_once"},{"optionId":"reject_once","name":"Reject","kind":"reject_once"}]"#;
        assert_eq!(asked(&question), (step.to_owned(), options.to_owned()));
        client.choose(&question, chosen);
        let (updates, answer) = client.answer(id);
        let reason = at(&answer, &["result", "stopReason"]);
        assert_eq!(reason.as_deref(), Some("end_turn"), "{answer:?}");
        let ended = json::text(updates.last().unwrap(), Layout::Compact);
        assert!(ended.contains(&format!("{heard} to run make")), "{ended}");
    }
}

// spec(MODEL): A recorded model changes nothing that a run passes to the harness.
// spec(MODEL): An interactive or a headless `ap run` neither records nor compares a model.
#[test]
fn a_recorded_model_changes_nothing_passed_to_the_harness_and_headless_run_leaves_lockfile_alone() {
    let scratch = scratch("model-lock");
    let agentfile = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nMODEL fast\n";
    scratch.build("aliased", agentfile);
    let lockfile = scratch.root.join("aliased/Agentfile.lock");
    let before = fs::read_to_string(&lockfile).unwrap();
    assert!(!before.contains("MODEL "), "{before}");

    // A headless `ap run` leaves the lockfile with no `MODEL` line.
    let first = scratch.ap(&["run", "aliased", "-p", "say hi"]);
    assert_eq!(first.status.code(), Some(0), "{first:?}");
    assert_eq!(fs::read_to_string(&lockfile).unwrap(), before);
    let args_before = array(&String::from_utf8(first.stdout).unwrap(), &["arguments"]);
    assert!(
        args_before.windows(2).any(|w| w == ["--model", "fast"]),
        "{args_before:?}"
    );

    // Adding a `MODEL` line to `Agentfile.lock` changes nothing passed to the
    // harness in either a headless `ap run` or a session, and headless `ap run`
    // prints nothing about the model.
    let with_model = format!("{before}MODEL fast claude-opus-5-5\n");
    fs::write(&lockfile, &with_model).unwrap();
    let second = scratch.ap(&["run", "aliased", "-p", "say hi"]);
    assert_eq!(second.status.code(), Some(0), "{second:?}");
    assert!(
        second.stderr.is_empty(),
        "{:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(fs::read_to_string(&lockfile).unwrap(), with_model);
    let args_after = array(&String::from_utf8(second.stdout).unwrap(), &["arguments"]);
    assert_eq!(args_after, args_before);

    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let mut client = Client::start(&scratch);
    let session = client.session("aliased", &project);
    let (updates, stop) = client.turn(&session, "say hi");
    assert_eq!(stop, "end_turn");
    let session_args = array(&report(&updates), &["arguments"]);
    assert!(
        session_args.windows(2).any(|w| w == ["--model", "fast"]),
        "{session_args:?}"
    );
    assert!(
        !session_args.iter().any(|arg| arg == "claude-opus-5-5"),
        "{session_args:?}"
    );
}

// spec(ap trace): `ap trace` takes a session's ID as it takes any run's name, because a session's ID is its run's name (see [Sessions](#sessions)).
// spec(ap trace): A run's transcript holds its turns as the Agent Client Protocol's (ACP) messages, as a session of [`ap api`](#ap-api) has them.
// spec(ap trace): A transcript holds no other message.
// spec(ap trace): In a session, a turn that its run's end cut short has the answer that its client got, if it got one (see [Turns](#turns)).
#[test]
fn a_session_persists_its_transcript_for_ap_trace_and_omits_questions() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = scratch("trace");
    let agentfile = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nMODE edit\nENV FAKE_HARNESS_MODEL claude-opus-5-5\n";
    scratch.build("traced", agentfile);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let mut client = Client::start(&scratch);
    let session = client.session("traced", &project);

    // Turn 1 asks a permission question and completes.
    let step = "put hello.txt hi\nask to run make";
    let id1 = client.prompt(&session, step);
    let question = loop {
        let message = client.next();
        if at(&message, &["method"]).as_deref() == Some("session/request_permission") {
            break message;
        }
    };
    client.choose(&question, "allow_once");
    let (_, answer1) = client.answer(id1);
    assert_eq!(
        at(&answer1, &["result", "stopReason"]).as_deref(),
        Some("end_turn"),
        "{answer1:?}"
    );

    // While the session is active, `ap trace` and `ap trace --json` print turn 1,
    // omit the permission request/answer, stamp ap/time and ap/model, and store
    // the transcript with mode 0600.
    let path = scratch
        .home
        .join(".local/share/ap/transcripts")
        .join(&session);
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "{}", path.display());

    let traced = scratch.ap(&["trace", &session]);
    assert_eq!(traced.status.code(), Some(0), "{traced:?}");
    let text = String::from_utf8(traced.stdout).unwrap();
    assert!(
        text.contains("> put hello.txt hi\n> ask to run make\n"),
        "{text}"
    );
    assert!(
        text.contains("tool: put hello.txt hi (completed)\n"),
        "{text}"
    );
    assert!(
        text.contains("tool: ask to run make (completed)\n"),
        "{text}"
    );
    assert!(
        text.contains("turn: - in, - out, - total, model claude-opus-5-5\n"),
        "{text}"
    );
    assert!(
        text.ends_with("run: - in, - out, - total, cost -\n"),
        "{text}"
    );
    assert!(
        traced.stderr.is_empty(),
        "{:?}",
        String::from_utf8_lossy(&traced.stderr)
    );

    let json_out = scratch.ap(&["trace", "--json", &session]);
    assert_eq!(json_out.status.code(), Some(0), "{json_out:?}");
    let json_text = String::from_utf8(json_out.stdout).unwrap();
    assert!(
        !json_text.contains("session/request_permission"),
        "{json_text}"
    );
    let mut saw_prompt = false;
    let mut saw_answer = false;
    for line in json_text.lines() {
        let (msg, meta) = acp::read_with_meta(line.as_bytes())
            .unwrap_or_else(|e| panic!("invalid transcript line {line}: {e:?}"));
        assert!(
            meta.time.as_deref().is_some_and(acp::is_rfc3339_utc),
            "{line}"
        );
        match msg {
            acp::Message::Request {
                request: acp::Request::Prompt { session_id, .. },
                ..
            } => {
                assert_eq!(session_id, session);
                saw_prompt = true;
            }
            acp::Message::Notification(acp::Notification::Update { session_id, .. }) => {
                assert_eq!(session_id, session);
            }
            acp::Message::Response { result: Ok(_), .. } => {
                assert_eq!(meta.model.as_deref(), Some("claude-opus-5-5"));
                saw_answer = true;
            }
            other => panic!("unexpected transcript message: {other:?}"),
        }
    }
    assert!(saw_prompt && saw_answer, "{json_text}");

    // Turn 2 is cut short by `ap stop` while in flight; the client gets an
    // error answer, and the transcript records that answer with no `_meta`.
    let id2 = client.prompt(&session, "await never.txt");
    // Wait deterministically for the turn's first update before stopping.
    let first_update = client.next();
    assert_eq!(
        at(&first_update, &["method"]).as_deref(),
        Some("session/update"),
        "{first_update:?}"
    );
    let stopped = scratch.ap(&["stop", &session]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let (_, answer2) = client.answer(id2);
    assert!(answer2.get("error").is_some(), "{answer2:?}");

    let json_after = scratch.ap(&["trace", "--json", &session]);
    assert_eq!(json_after.status.code(), Some(0), "{json_after:?}");
    let after_lines: Vec<_> = String::from_utf8(json_after.stdout)
        .unwrap()
        .lines()
        .map(|line| acp::read_with_meta(line.as_bytes()).unwrap())
        .collect();
    let last = after_lines.last().unwrap();
    assert!(
        matches!(last.0, acp::Message::Response { result: Err(_), .. }),
        "{last:?}"
    );
    assert_eq!(last.1, acp::TranscriptMeta::default());

    let traced_after = scratch.ap(&["trace", &session]);
    assert_eq!(traced_after.status.code(), Some(0), "{traced_after:?}");
    let text_after = String::from_utf8(traced_after.stdout).unwrap();
    assert!(text_after.contains("> await never.txt\n"), "{text_after}");
    assert!(
        text_after.contains("turn: - in, - out, - total, model -\n"),
        "{text_after}"
    );

    // When a client hangs up during an in-flight turn, the client receives no
    // answer, so the transcript ends without an answer for that turn.
    drop(client);
    let mut client2 = Client::start(&scratch);
    let session2 = client2.session("traced", &project);
    client2.prompt(&session2, "await never.txt");
    let first_update2 = client2.next();
    assert_eq!(
        at(&first_update2, &["method"]).as_deref(),
        Some("session/update"),
        "{first_update2:?}"
    );
    drop(client2);
    let json_hung_up = scratch.ap(&["trace", "--json", &session2]);
    assert_eq!(json_hung_up.status.code(), Some(0), "{json_hung_up:?}");
    let hung_lines: Vec<_> = String::from_utf8(json_hung_up.stdout)
        .unwrap()
        .lines()
        .map(|line| acp::read_with_meta(line.as_bytes()).unwrap())
        .collect();
    assert!(
        hung_lines.iter().any(|(msg, _)| matches!(
            msg,
            acp::Message::Request {
                request: acp::Request::Prompt { .. },
                ..
            }
        )),
        "expected prompt in hung-up transcript: {hung_lines:?}"
    );
    assert!(
        !hung_lines
            .iter()
            .any(|(msg, _)| matches!(msg, acp::Message::Response { .. })),
        "hung-up client got no answer, so transcript must hold no response: {hung_lines:?}"
    );

    // `ap rm --force` removes the finished runs' transcripts, and `ap trace` then exits 1.
    let removed = scratch.ap(&["rm", "--force", "traced"]);
    assert_eq!(removed.status.code(), Some(0), "{removed:?}");
    let missing = scratch.ap(&["trace", &session]);
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");
}
