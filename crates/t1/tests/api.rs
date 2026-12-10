//! `ap api` on its socket, with the static `ap` in a scratch home, and the
//! fake client in place of a tool of yours. The client starts a session of
//! the fake harness, takes two turns, and closes it. A session also ends
//! when its connection closes, and when `ap api` ends. `ap attach` prints a
//! session's log, and the commands that take a run take a session.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use extensions::json::{self, Value};
use t1::report::string;
use t1::scratch::Scratch;
use t1::started::Started;
use t1::{guest_binary, os};

/// How long each `ap` that a check runs may take.
const TIMEOUT: Duration = Duration::from_secs(120);
/// How long a check waits for the client's next line: a guard against a
/// hang, far past the slowest boot and turn seen.
const LINE_WAIT: Duration = Duration::from_secs(180);
/// A Claude Code agent that reaches nothing.
const AGENTFILE: &str = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\n";

/// A scratch home for the test `test`.
fn scratch(test: &str) -> Scratch {
    Scratch::new(
        env!("CARGO_TARGET_TMPDIR"),
        &format!("api-{test}"),
        os::put,
        TIMEOUT,
    )
}

/// `ap api` in `scratch`, once it printed its socket's path, which it
/// returns. It leads a process group of its own, as a job that your shell
/// starts does, so that a check can send the group what a Ctrl-C at your
/// terminal sends. A job is out of reach of a kill of the test's process
/// group, so `ap api` dies with the thread that starts it. It has no
/// `timeout` around it, which would pass its own signal on to the whole
/// group.
fn api(scratch: &Scratch) -> (Started, String) {
    let mut api = Command::new(guest_binary::ap());
    api.arg("api")
        .env_clear()
        .env("HOME", &scratch.home)
        .env("XDG_RUNTIME_DIR", &scratch.runtime)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    // SAFETY: `prctl` takes and returns plain integers.
    unsafe {
        api.pre_exec(
            || match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            },
        )
    };
    let mut api = Started(api.spawn().unwrap());
    let mut path = String::new();
    let stdout = api.0.stdout.take().unwrap();
    BufReader::new(stdout).read_line(&mut path).unwrap();
    let path = path.strip_suffix('\n').expect("ap api prints its path");
    (api, path.to_owned())
}

/// The fake client on a socket, which reads its script from this check,
/// and whose lines come through a channel, so that the check waits for
/// each with a guard against a hang.
struct Client {
    process: Started,
    script: Option<ChildStdin>,
    lines: Receiver<String>,
    sent: i64,
}

impl Client {
    /// The client on `socket`, once it has sent `initialize`, and read its
    /// answer.
    fn start(socket: &str) -> Client {
        let mut process = Command::new(guest_binary::fake_client());
        process
            .arg(socket)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut process = Started(process.spawn().unwrap());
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
    fn request(&mut self, method: &str, params: &str) -> (Vec<Value>, Value) {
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
            let line = self.lines.recv_timeout(LINE_WAIT).expect("the next line");
            let message = json::parse(&line).unwrap_or_else(|| panic!("not JSON: {line}"));
            let id = Value::Number(self.sent.to_string());
            if message.get("id") == Some(&id) && message.get("method").is_none() {
                return (before, message);
            }
            before.push(message);
        }
    }

    /// Starts a session of `agent` in `cwd`, and returns its ID.
    fn new_session(&mut self, agent: &str, cwd: &Path) -> String {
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
    fn turn(&mut self, text: &str) -> Vec<Value> {
        let prompt = format!(
            r#"{{"sessionId":"{{session}}","prompt":[{{"type":"text","text":{}}}]}}"#,
            json::string(text)
        );
        let (updates, answer) = self.request("session/prompt", &prompt);
        assert_eq!(
            at(&answer, &["result", "stopReason"]).as_deref(),
            Some("end_turn"),
            "{answer:?}"
        );
        updates
    }

    /// Ends the client's script, which ends its connection, and waits for
    /// it to exit, which it does once `ap api` hangs up.
    fn hang_up(mut self) {
        drop(self.script.take());
        // Its output ends as it exits.
        loop {
            match self.lines.recv_timeout(LINE_WAIT) {
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!("the client didn't exit"),
            }
        }
        let status = self.process.0.wait().unwrap();
        assert_eq!(status.code(), Some(0), "{status:?}");
    }
}

/// The string at `path` in `value`.
fn at(value: &Value, path: &[&str]) -> Option<String> {
    let found = path.iter().try_fold(value, |value, name| value.get(name))?;
    found.as_str().map(str::to_owned)
}

/// The fake harness's report, which is the first update of each of its
/// turns, as the agent's text.
fn report(updates: &[Value]) -> String {
    at(&updates[0], &["params", "update", "content", "text"]).unwrap()
}

/// The `result` of `answer`, as one line of JSON.
fn result(answer: &Value) -> String {
    let result = answer.get("result").unwrap_or_else(|| panic!("{answer:?}"));
    json::line(result).unwrap()
}

/// The rows that `ap ps` lists, each split into its columns, with the runs
/// that ended too if `all`.
fn ps(scratch: &Scratch, all: bool) -> Vec<Vec<String>> {
    let listed = scratch.ap(if all { &["ps", "-a"] } else { &["ps"] });
    assert_eq!(listed.status.code(), Some(0), "{listed:?}");
    let stdout = String::from_utf8(listed.stdout).unwrap();
    (stdout.lines().skip(1))
        .map(|row| row.split_whitespace().map(str::to_owned).collect())
        .collect()
}

// spec(The socket): `ap api` binds a Unix socket, `ap-api.sock`, in the directory that holds the runs' sockets: `ap` in `$XDG_RUNTIME_DIR`, or else `runtime` in the store.
// spec(The socket): It prints the socket's path on standard output, and runs in the foreground until you end it.
// spec(The socket): When a signal ends `ap api`, it removes its socket and ends each session.
// spec(The socket): Once each session's run has ended, it ends as that signal would.
// spec(The socket): A client connects to the socket and speaks ACP on it as on the standard input and output of `ap acp`: one JSON-RPC message per line, in UTF-8.
// spec(Messages): `_ap/agents` answers with `agents`, an array with an object for each agent in your store, sorted by name, whose fields are `name` and `harness`, the harness that its `AGENT` names.
// spec(Messages): `_ap/runs` answers with `runs`, an array with an object for each active run, newest first, as `ap ps` lists them.
// spec(Messages): Its fields are `run`, the run's name, `agent`, its agent's name, `started`, the time it started in RFC 3339 format, and `caller`, the name of the run that called it, or `null`.
// spec(Sessions): A session that a connection started ends when that connection closes, when `ap api` ends, or when the standard input of `ap acp` closes, so a client that dies leaves no VM running.
#[test]
fn a_client_takes_turns_in_a_session_on_ap_api_s_socket() {
    let scratch = scratch("turns");
    scratch.build("sessions", AGENTFILE);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("seen.txt"), "on your host\n").unwrap();
    let (mut api, socket) = api(&scratch);
    let runtime = scratch.runtime.join("ap");
    assert_eq!(Path::new(&socket), runtime.join("ap-api.sock"));
    let mut client = Client::start(&socket);

    let (_, agents) = client.request("_ap/agents", "{}");
    assert_eq!(
        result(&agents),
        r#"{"agents":[{"name":"sessions","harness":"claude"}]}"#
    );
    let session = client.new_session("sessions", &project);
    // While the session is open, `ap ps` and `_ap/runs` list it.
    let rows = ps(&scratch, false);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][..2], [session.clone(), "sessions".to_owned()]);
    let (_, runs) = client.request("_ap/runs", "{}");
    assert_eq!(
        result(&runs),
        format!(
            r#"{{"runs":[{{"run":"{session}","agent":"sessions","started":"{}","caller":null}}]}}"#,
            rows[0][2]
        )
    );

    for text in ["put made.txt by the session", "put again.txt and again"] {
        let updates = client.turn(text);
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
    let close = format!(r#"{{"sessionId":{}}}"#, json::string(&session));
    let (_, closed) = client.request("session/close", &close);
    assert_eq!(result(&closed), "{}");
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());

    // A session ends when its connection closes.
    client.new_session("sessions", &project);
    assert_eq!(ps(&scratch, false).len(), 1);
    client.hang_up();
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());

    // And when `ap api` ends, as a Ctrl-C at your terminal ends it: the
    // signal goes to each process of its job, its sessions' too, which
    // block it as `ap api` does.
    let mut client = Client::start(&socket);
    let last = client.new_session("sessions", &project);
    assert_eq!(ps(&scratch, false).len(), 1);
    let group = libc::pid_t::try_from(api.0.id()).unwrap();
    // SAFETY: a negative ID names the process group that `ap api` leads.
    assert_eq!(unsafe { libc::kill(-group, libc::SIGINT) }, 0);
    // A second signal changes nothing. Of two that wait, `ap api` takes the
    // lower first, `SIGINT`.
    // SAFETY: as above, with the process ID of `ap api` alone.
    assert_eq!(unsafe { libc::kill(group, libc::SIGTERM) }, 0);
    let status = api.0.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
    // The session stopped its run, as `ap stop` would, and recorded how it
    // ended: the harness's status after `SIGTERM`. A session that died with
    // `ap api` would leave no status, and `?` in its place.
    let ended = ps(&scratch, true);
    let row = (ended.iter().find(|row| row[0] == last)).unwrap_or_else(|| panic!("{ended:?}"));
    assert_eq!(row[3..], ["exited", "143"], "{ended:?}");
    assert!(!Path::new(&socket).exists());
    client.hang_up();
}

// spec(ap attach): For a session (see [ap api](#ap-api)), it prints the session's log from then on, as `ap logs` prints it, and sends no input.
// spec(Sessions): `ap ps`, `ap logs`, `ap exec`, `ap stop`, `ap attach`, `ap diff`, `ap apply`, and `ap discard` take it as they take any run.
#[test]
fn ap_attach_prints_a_session_s_log_from_then_on_and_sends_no_input() {
    let scratch = scratch("attach");
    scratch.build("sessions", AGENTFILE);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let (_api, socket) = api(&scratch);
    let mut client = Client::start(&socket);
    let session = client.new_session("sessions", &project);
    let rows = ps(&scratch, false);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][0], session);
    // Its log holds this turn before `ap attach` starts.
    let before = "before ap attach";
    client.turn(before);

    let mut attach = scratch.command(&["attach", &session]);
    attach.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut attach = Started(attach.spawn().unwrap());
    // Typed into `ap attach`, a prompt that would put a file in the share,
    // if it reached the harness.
    let mut keys = attach.0.stdin.take().unwrap();
    writeln!(
        keys,
        r#"{{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{{"sessionId":{},"prompt":[{{"type":"text","text":"put typed.txt by ap attach"}}]}}}}"#,
        json::string(&session)
    )
    .unwrap();
    let mut stdout = attach.0.stdout.take().unwrap();
    let (pieces, printed) = mpsc::channel();
    thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(count @ 1..) = stdout.read(&mut buffer) {
            if pieces.send(buffer[..count].to_vec()).is_err() {
                return;
            }
        }
    });

    // Nothing says when `ap attach` has attached, so the client takes turns
    // until it prints one.
    let mut shown = Vec::new();
    let deadline = Instant::now() + LINE_WAIT;
    while shown.is_empty() {
        assert!(Instant::now() < deadline, "`ap attach` printed no turn");
        assert_eq!(attach.0.try_wait().unwrap(), None, "`ap attach` exited");
        client.turn("hello");
        shown.extend(printed.try_iter().flatten());
    }
    // It was attached before this turn, so it prints all of it.
    let text = "put made.txt by the session";
    let turn = format!(
        "> {text}\n{}\ntool: {text} (completed)\n",
        report(&client.turn(text))
    );
    while !shown.ends_with(turn.as_bytes()) {
        let piece = printed.recv_timeout(LINE_WAIT);
        shown.extend(piece.unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&shown))));
    }
    let logged = scratch.ap(&["logs", &session]);
    assert_eq!(logged.status.code(), Some(0), "{logged:?}");
    let logged = String::from_utf8(logged.stdout).unwrap();
    let shown = String::from_utf8(shown).unwrap();
    assert!(logged.starts_with(&format!("> {before}\n")), "{logged}");
    assert!(logged.ends_with(&shown), "{logged}");
    assert!(!shown.contains(before), "{shown}");

    // What was typed never reached the harness.
    let listed = scratch.ap(&["exec", &session, "ls", "/home/agent/project"]);
    assert_eq!(listed.stdout, b"made.txt\n", "{listed:?}");
    let diff = scratch.ap(&["diff", &session]);
    assert_eq!(diff.status.code(), Some(0), "{diff:?}");
    let diff = String::from_utf8(diff.stdout).unwrap();
    assert!(diff.lines().any(|line| line == "+by the session"), "{diff}");

    // `ap attach` exits with the run's status once the session ends.
    let stopped = scratch.ap(&["stop", &session]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let status = attach.0.wait().unwrap();
    let ended = ps(&scratch, true);
    let row = (ended.iter().find(|row| row[0] == session)).unwrap_or_else(|| panic!("{ended:?}"));
    assert_eq!(row[3], "exited", "{ended:?}");
    assert_eq!(
        status.code().map(|code| code.to_string()),
        Some(row[4].clone())
    );
    drop(keys);
    client.hang_up();

    let applied = scratch.ap(&["apply", &session]);
    assert_eq!(applied.status.code(), Some(0), "{applied:?}");
    assert_eq!(
        fs::read_to_string(project.join("made.txt")).unwrap(),
        "by the session\n"
    );
    let discarded = scratch.ap(&["discard", &session]);
    assert_eq!(discarded.status.code(), Some(0), "{discarded:?}");
}
