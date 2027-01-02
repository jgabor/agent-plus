//! `ap mcp`, from SPEC.md's `ap mcp` section, against a fake run. Nothing
//! here boots: a test makes a run active the way a run process does, by
//! holding the lock on its record, and plays the run's `ap run` on its
//! socket. A desktop in a VM is checked in `t1`, and by the journey.

#![cfg(target_os = "linux")]

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ap::runs::{End, FromExec, FromRun, read_from_exec, send_to_exec};
use common::fake_run::Scratch;
use guest::mcp::{Carried, write_answer};
use guest::protocol::{Computer, MAX_OUTPUT, Point, ToCompositor, Tool, Window};
use serde_json::{Value, json};

/// The seconds that `ap mcp` may run in a test: a guard against a hang, far
/// past the slowest run seen.
const TIMEOUT: &str = "60";
/// How long a test waits for a tool that `ap mcp` asks the run for: a guard
/// against a hang too.
const HANG: Duration = Duration::from_secs(60);
/// The status `ap mcp` exits with when `ap` fails.
const FAILED: Option<i32> = Some(125);
const VERSIONS: [&str; 3] = ["2026-07-28", "2025-11-25", "2025-06-18"];
const OFFERED: mcp::Offered = mcp::Offered {
    computer: true,
    agents: false,
};

/// One of the run's connections that an app's tool came on, and the tool.
type Asked = (Tool, UnixStream);

/// A fake `ap run`, which says yes to each `ap mcp`, and hands the test each
/// tool that one asks for.
struct Run {
    asked: Receiver<Asked>,
    /// The connections that it holds until it ends.
    held: Arc<Mutex<Vec<UnixStream>>>,
}

impl Run {
    fn start(listener: UnixListener) -> Run {
        let (asks, asked) = mpsc::channel();
        let held = Arc::new(Mutex::new(Vec::new()));
        let holding = Arc::clone(&held);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                match read_from_exec(&mut stream).unwrap() {
                    Some(FromExec::Drive) => {
                        holding.lock().unwrap().push(stream.try_clone().unwrap());
                        send_to_exec(&mut stream, &FromRun::Attached(false)).unwrap();
                    }
                    Some(FromExec::Tool(tool)) => {
                        let _ = asks.send((tool, stream));
                    }
                    other => panic!("{other:?}"),
                }
            }
        });
        Run { asked, held }
    }

    /// The next tool that an app asks for.
    fn asked(&self) -> Asked {
        self.asked.recv_timeout(HANG).unwrap()
    }

    /// Ends each connection that an `ap mcp` attached with.
    fn end(&self) {
        for stream in self.held.lock().unwrap().drain(..) {
            stream.shutdown(Shutdown::Both).unwrap();
        }
    }
}

/// Answers an app's tool on `stream`, as the run's init does, until
/// `ap mcp` hangs up, which it may once it has what it takes.
fn answer(mut stream: UnixStream, carried: Result<Carried, String>) {
    let mut bytes = Vec::new();
    write_answer(carried, &mut bytes).unwrap();
    let parts = bytes.chunks(MAX_OUTPUT);
    let _ = (parts.map(|part| FromRun::Stdout(part.to_vec())))
        .chain([FromRun::End(End::Exited(0))])
        .try_for_each(|message| send_to_exec(&mut stream, &message));
}

/// `ap mcp` with `run`, under a timeout.
fn command(scratch: &Scratch, run: &str) -> Command {
    let mut command = Command::new("timeout");
    command
        .args(["-k", "10", TIMEOUT, env!("CARGO_BIN_EXE_ap"), "mcp", run])
        .env_clear()
        .env("HOME", &scratch.home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// An app that `ap mcp` serves.
struct App {
    child: Child,
    to: ChildStdin,
    from: BufReader<ChildStdout>,
}

impl App {
    fn start(scratch: &Scratch, run: &str) -> App {
        let mut child = command(scratch, run).spawn().unwrap();
        App {
            to: child.stdin.take().unwrap(),
            from: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    fn send(&mut self, line: &str) {
        self.to.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    /// The next message that `ap mcp` sends, which has to be one line that
    /// is a JSON-RPC message.
    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.from.read_line(&mut line).unwrap();
        assert!(line.ends_with('\n'), "{line:?}");
        let message: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(message["jsonrpc"], "2.0", "{message}");
        message
    }

    fn ask(&mut self, line: &str) -> Value {
        self.send(line);
        self.read()
    }

    /// Closes what `ap mcp` reads, and returns what it did from then on.
    fn close(self) -> Output {
        drop(self.to);
        let mut stdout = Vec::new();
        let mut from = self.from;
        from.read_to_end(&mut stdout).unwrap();
        let mut output = self.child.wait_with_output().unwrap();
        output.stdout = stdout;
        output
    }
}

/// A request in the form of `version`.
fn request(version: &str, id: u32, method: &str, mut params: Value) -> String {
    if version == VERSIONS[0] {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientCapabilities": {},
        });
    }
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

fn call(id: u32, tool: &str, arguments: Value) -> String {
    let params = json!({"name": tool, "arguments": arguments});
    request(VERSIONS[1], id, "tools/call", params)
}

fn cancel(id: u32) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {"requestId": id},
    })
    .to_string()
}

/// The text of a call's result, and whether it is an error.
fn said(message: &Value) -> (&str, bool) {
    let result = &message["result"];
    let text = result["content"][0]["text"].as_str();
    (text.unwrap_or_default(), result["isError"] == true)
}

fn window() -> Window {
    Window {
        id: 7,
        title: "Notes \u{1b}[2J".to_owned(),
        app_id: "org.notes".to_owned(),
        x: -4,
        y: 5,
        width: 640,
        height: 480,
        focused: true,
    }
}

/// Each tool with arguments, what it asks the run for, and what became of
/// it.
fn tools() -> Vec<(&'static str, Value, Tool, Carried)> {
    let at = |x, y| Point { x, y };
    let opened = Carried::Opened {
        window: 7,
        settled: true,
    };
    let compositor = Tool::Compositor;
    vec![
        (
            "screenshot",
            json!({}),
            Tool::Host(Computer::Screenshot),
            // More than one message from the run holds.
            Carried::Png(vec![0x89; 3 * MAX_OUTPUT + 1]),
        ),
        (
            "pointer_move",
            json!({"x": 1, "y": 2}),
            Tool::Host(Computer::PointerMove(at(1, 2))),
            Carried::Settled,
        ),
        (
            "type",
            json!({"text": "héllo"}),
            Tool::Host(Computer::Type("héllo".to_owned())),
            Carried::Unsettled,
        ),
        (
            "windows",
            json!({}),
            compositor(ToCompositor::Windows),
            Carried::Windows(vec![window(), window()]),
        ),
        (
            "launch",
            json!({"command": ["xterm", "-e", "a b"]}),
            Tool::Launch(vec!["xterm".to_owned(), "-e".to_owned(), "a b".to_owned()]),
            opened,
        ),
        (
            "capture",
            json!({"window": 7}),
            compositor(ToCompositor::Capture(7)),
            Carried::Png(b"\x89PNG".to_vec()),
        ),
        (
            "ui_tree",
            json!({"window": 7}),
            compositor(ToCompositor::UiTree(7)),
            Carried::Tree("[]".to_owned()),
        ),
    ]
}

// spec(ap mcp): It is an MCP server on its standard input and output, so the app starts it as it starts any local MCP server.
// spec(Commands): `ap acp` and `ap mcp` read and write one JSON-RPC message per line, in UTF-8, as their protocol's transport on standard input and output says, and write nothing else to standard output.
// spec(ap mcp): `ap mcp` speaks MCP's versions `2026-07-28`, `2025-11-25`, and `2025-06-18`.
// spec(ap mcp): It offers the computer-use tools that the guest's built-in MCP server gives the agent, the ones that [OS](#os) lists, with the same arguments and results.
// spec(ap mcp): It offers none of the tools that call agents.
// spec(ap mcp): In each version, `ap mcp` advertises MCP's `tools` capability, and no other capability or extension.
// spec(ap mcp): What the guest shows reaches the app, in screenshots, window titles, and UI trees.
#[test]
fn an_app_gets_the_desktop_s_tools_and_their_results_in_each_version() {
    let scratch = Scratch::new("tools");
    let (name, _record, listener) = scratch.run();
    let run = Run::start(listener);
    for version in VERSIONS {
        let mut app = App::start(&scratch, &name);
        let hello = match version {
            "2026-07-28" => request(version, 1, "server/discover", json!({})),
            _ => {
                let params = json!({
                    "protocolVersion": version,
                    "capabilities": {},
                    "clientInfo": {"name": "app", "version": "1"},
                });
                request(version, 1, "initialize", params)
            }
        };
        let greeted = app.ask(&hello);
        let capabilities = &greeted["result"]["capabilities"];
        let names: Vec<_> = capabilities.as_object().unwrap().keys().collect();
        assert_eq!(names, ["tools"], "{greeted}");
        if version != "2026-07-28" {
            assert_eq!(greeted["result"]["protocolVersion"], version);
            app.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        }

        // The tools are the ones that the guest's server lists for an agent
        // that may call none.
        let list = request(version, 2, "tools/list", json!({}));
        let listed = app.ask(&list);
        let served = |line: &str, carried: Option<&Carried>| -> Value {
            let answer = mcp::answer(line.as_bytes(), OFFERED, &|_| {
                Ok(guest::mcp::mcp_carried(carried.unwrap().clone()))
            });
            serde_json::from_str(answer.unwrap().json()).unwrap()
        };
        assert_eq!(listed, served(&list, None));
        let tools_listed = listed["result"]["tools"].as_array().unwrap();
        let listed: Vec<_> = (tools_listed.iter())
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        for (tool, ..) in tools() {
            assert!(listed.contains(&tool), "{tool}: {listed:?}");
        }
        assert!(!listed.iter().any(|tool| tool.contains("agent")));

        for (id, (tool, arguments, asks, carried)) in (3..).zip(tools()) {
            let params = json!({"name": tool, "arguments": arguments});
            let line = request(version, id, "tools/call", params);
            app.send(&line);
            let (asked, stream) = run.asked();
            assert_eq!(asked, asks);
            answer(stream, Ok(carried.clone()));
            assert_eq!(app.read(), served(&line, Some(&carried)), "{tool}");
        }
        // A tool that calls an agent isn't there.
        let agents = app.ask(&call(90, "list_agents", json!({})));
        assert!(agents.get("error").is_some(), "{agents}");

        let output = app.close();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
    }
}

/// What `ap mcp` does with a message on its standard input, which stays
/// open.
fn refused(scratch: &Scratch, run: &str) -> Output {
    let mut child = command(scratch, run).spawn().unwrap();
    let mut to = child.stdin.take().unwrap();
    // `ap mcp` may have ended before this.
    let _ = to.write_all(format!("{}\n", call(1, "windows", json!({}))).as_bytes());
    let output = child.wait_with_output().unwrap();
    drop(to);
    output
}

// spec(Commands): A command fails when the agent or the run that it acts on doesn't exist.
// spec(Commands): One that fails says why on standard error, and exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`, `ap boot`, or `ap inspect --network`, and with status 1 if it is any other.
// spec(Commands): `ap acp` and `ap mcp` do so before they read a message.
// spec(Commands): `ap attach`, `ap exec`, and `ap mcp` do the same for a run that has finished.
// spec(Commands): They write their own messages, such as a warning, to standard error.
#[test]
fn ap_mcp_for_a_run_that_has_finished_or_was_never_there_says_so_and_fails() {
    let scratch = Scratch::new("gone");
    let (name, record, listener) = scratch.run();
    drop(record);
    drop(listener);
    for (run, why) in [
        (name.as_str(), format!("ap: run {name} has finished\n")),
        ("absent", "ap: no run is named absent\n".to_owned()),
        ("../x", "ap: no run is named ../x\n".to_owned()),
    ] {
        let output = refused(&scratch, run);
        assert_eq!(output.status.code(), FAILED, "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), why);
    }
}

// spec(Commands): One that fails says why on standard error, and exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`, `ap boot`, or `ap inspect --network`, and with status 1 if it is any other.
#[test]
fn ap_mcp_that_the_run_refuses_says_why_and_fails_before_it_reads_a_message() {
    let scratch = Scratch::new("refused");
    let (name, _record, listener) = scratch.run();
    let run = thread::spawn(move || {
        // It asks for nothing but to attach.
        let mut stream = listener.accept().unwrap().0;
        let asked = read_from_exec(&mut stream).unwrap();
        let why = FromRun::End(End::Failed(125, "no\u{1b}desktop".to_owned()));
        send_to_exec(&mut stream, &why).unwrap();
        (asked, read_from_exec(&mut stream).unwrap())
    });
    let output = refused(&scratch, &name);
    assert_eq!(output.status.code(), FAILED, "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr, "ap: no\\u{1b}desktop\n");
    assert_eq!(run.join().unwrap(), (Some(FromExec::Drive), None));
}

/// An app that no longer reads is another reason.
#[test]
fn ap_mcp_that_can_t_write_to_the_app_says_so_and_fails() {
    let scratch = Scratch::new("unread");
    let (name, _record, listener) = scratch.run();
    let _run = Run::start(listener);
    let mut app = App::start(&scratch, &name);
    app.ask(&request(VERSIONS[1], 1, "ping", json!({})));
    drop(app.from);
    // Another test's child holds a copy of the pipe until it is its own
    // program, so the first of these may still be written.
    let ping = format!("{}\n", request(VERSIONS[1], 2, "ping", json!({})));
    while app.to.write_all(ping.as_bytes()).is_ok() {}
    let output = app.child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), FAILED, "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("ap: can't write to standard output: "));
}

// spec(ap mcp): If the run ends while the app is connected, `ap mcp` says so on standard error and exits with status 125.
#[test]
fn ap_mcp_ends_with_the_run() {
    let scratch = Scratch::new("ended");
    let (name, _record, listener) = scratch.run();
    let run = Run::start(listener);
    let mut app = App::start(&scratch, &name);
    // A call is under way, and what `ap mcp` reads stays open.
    app.send(&call(1, "screenshot", json!({})));
    let (_, _stream) = run.asked();
    run.end();
    let output = app.child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), FAILED, "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr, format!("ap: run {name} has ended\n"));
    drop(app.to);
}

// spec(ap mcp): It answers no call that the app has cancelled.
// spec(ap mcp): When its standard input closes, `ap mcp` answers each request it has read that the app hasn't cancelled, and exits 0.
#[test]
fn a_call_under_way_is_answered_once_the_input_closes_unless_it_was_cancelled() {
    let scratch = Scratch::new("closed");
    let (name, _record, listener) = scratch.run();
    let run = Run::start(listener);
    let mut app = App::start(&scratch, &name);
    app.send(&call(1, "screenshot", json!({})));
    let (_, answered) = run.asked();
    app.send(&call(2, "windows", json!({})));
    let (_, mut cancelled) = run.asked();
    app.send(&cancel(2));
    // `ap mcp` hangs up on what was cancelled, which tells the run.
    assert_eq!(read_from_exec(&mut cancelled).unwrap(), None);
    // The last line needs no line feed.
    let last = request(VERSIONS[1], 3, "ping", json!({}));
    app.to.write_all(last.as_bytes()).unwrap();
    let App { child, to, from } = app;
    drop(to);
    let mut lines = from.lines();
    let mut next = || -> Option<Value> {
        let line = lines.next()?.unwrap();
        Some(serde_json::from_str(&line).unwrap())
    };
    assert_eq!(next().unwrap()["id"], 3);
    answer(answered, Ok(Carried::Png(b"\x89PNG".to_vec())));
    assert_eq!(next().unwrap()["id"], 1);
    assert_eq!(next(), None);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

/// A `batch` that is cancelled runs none of the steps it hasn't come to, and
/// a cancellation of a call that isn't there does nothing.
#[test]
fn a_cancelled_batch_asks_for_none_of_its_later_steps() {
    let scratch = Scratch::new("batch");
    let (name, _record, listener) = scratch.run();
    let run = Run::start(listener);
    let mut app = App::start(&scratch, &name);
    let step = json!({"name": "pointer_move", "arguments": {"x": 1, "y": 1}});
    let steps = json!({"steps": [step, step, step]});
    app.send(&cancel(1));
    app.send(&call(1, "batch", steps));
    answer(run.asked().1, Ok(Carried::Settled));
    let (_, mut second) = run.asked();
    app.send(&cancel(1));
    assert_eq!(read_from_exec(&mut second).unwrap(), None);
    // The next that the run is asked for is another call's.
    app.send(&call(2, "windows", json!({})));
    let (asked, stream) = run.asked();
    assert_eq!(asked, Tool::Compositor(ToCompositor::Windows));
    answer(stream, Ok(Carried::Windows(Vec::new())));
    assert_eq!(app.read()["id"], 2);
    let output = app.close();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(run.asked.try_recv().is_err());
}

// spec(ap mcp): More than one `ap mcp` can be attached to a run at once.
#[test]
fn an_app_that_waits_or_reads_nothing_holds_up_no_other_call_and_no_other_app() {
    let scratch = Scratch::new("apps");
    let (name, _record, listener) = scratch.run();
    let run = Run::start(listener);
    let mut slow = App::start(&scratch, &name);
    let mut quick = App::start(&scratch, &name);

    // A call that takes long holds up nothing else of its own app.
    slow.send(&call(1, "launch", json!({"command": ["slow"]})));
    let (_, launching) = run.asked();
    let ping = request(VERSIONS[1], 2, "ping", json!({}));
    assert_eq!(slow.ask(&ping)["id"], 2);

    // This app reads nothing of answers that no pipe holds, and the run has
    // each of them taken all the same.
    let screenshot = || Ok(Carried::Png(vec![0x89; 1 << 20]));
    for id in 3..8 {
        slow.send(&call(id, "screenshot", json!({})));
        answer(run.asked().1, screenshot());
    }
    for id in 1..4 {
        quick.send(&call(id, "screenshot", json!({})));
        answer(run.asked().1, screenshot());
        assert_eq!(quick.read()["id"], id);
    }
    assert_eq!(quick.close().status.code(), Some(0));

    answer(launching, Err("too slow".to_owned()));
    let mut ids: Vec<_> = (0..6)
        .map(|_| slow.read()["id"].as_u64().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, [1, 3, 4, 5, 6, 7]);
    assert_eq!(slow.close().status.code(), Some(0));
}

// spec(ap mcp): It answers a line longer than 4 MiB with an error, and does nothing else with it.
#[test]
fn a_line_that_is_too_long_or_no_message_gets_an_error_and_the_next_is_served() {
    let scratch = Scratch::new("lines");
    let (name, _record, listener) = scratch.run();
    let _run = Run::start(listener);
    let mut app = App::start(&scratch, &name);
    let padded = |length: usize| {
        let ping = request(VERSIONS[1], 1, "ping", json!({}));
        format!("{ping}{}", " ".repeat(length - ping.len()))
    };
    assert_eq!(app.ask(&padded(4 << 20))["id"], 1);
    let long = app.ask(&padded((4 << 20) + 1));
    assert_eq!(long["id"], Value::Null, "{long}");
    assert_eq!(long["error"]["code"], -32600, "{long}");
    let bad = app.ask("{");
    assert_eq!(bad["error"]["code"], -32700, "{bad}");
    app.to.write_all(b"\xff\n").unwrap();
    assert_eq!(app.read()["error"]["code"], -32700);
    let ping = request(VERSIONS[1], 2, "ping", json!({}));
    assert_eq!(app.ask(&ping)["id"], 2);
    assert_eq!(app.close().status.code(), Some(0));
}

// spec(ap mcp): It carries out at most 16 of the app's calls at once, and answers one past that with an error.
#[test]
fn a_call_past_the_most_at_once_gets_an_error() {
    let scratch = Scratch::new("many");
    let (name, _record, listener) = scratch.run();
    let run = Run::start(listener);
    let mut app = App::start(&scratch, &name);
    let mut under_way: Vec<_> = (0..16)
        .map(|id| {
            app.send(&call(id, "windows", json!({})));
            run.asked().1
        })
        .collect();
    let refused = app.ask(&call(16, "windows", json!({})));
    assert_eq!(refused["id"], 16, "{refused}");
    assert_eq!(refused["error"]["code"], -32603, "{refused}");
    // The id is the app's, and leaves the answer longer than a line may be.
    let id = "i".repeat((4 << 20) - 60);
    let long = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call"});
    let refused = app.ask(&long.to_string());
    assert!(refused["id"] == id, "the answer has another id");
    assert_eq!(refused["error"]["code"], -32603);
    answer(under_way.remove(0), Ok(Carried::Windows(Vec::new())));
    assert_eq!(app.read()["id"], 0);
    app.send(&call(17, "windows", json!({})));
    answer(run.asked().1, Ok(Carried::Windows(Vec::new())));
    assert_eq!(app.read()["id"], 17);
    drop(under_way);
    let output = app.close();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout.split(|byte| *byte == b'\n').count(), 15 + 1);
}

/// The guest chose what is in an answer, so `ap mcp` takes only what
/// answers the call, and tells the app of anything else.
#[test]
fn an_answer_that_the_tool_doesn_t_take_is_an_error() {
    let scratch = Scratch::new("malformed");
    let (name, _record, listener) = scratch.run();
    let run = Run::start(listener);
    let mut app = App::start(&scratch, &name);
    let mut told = |answered: &dyn Fn(UnixStream)| {
        app.send(&call(1, "windows", json!({})));
        answered(run.asked().1);
        let message = app.read();
        let (text, failed) = said(&message);
        assert!(failed, "{message}");
        text.to_owned()
    };
    let malformed = "the run's answer is malformed";
    let png = |stream| answer(stream, Ok(Carried::Png(b"\x89PNG".to_vec())));
    assert_eq!(told(&png), malformed);
    let many = |stream| answer(stream, Ok(Carried::Windows(vec![window(); 1025])));
    assert_eq!(told(&many), malformed);
    let send = |message: FromRun| {
        move |mut stream: UnixStream| send_to_exec(&mut stream, &message).unwrap()
    };
    assert_eq!(
        told(&send(FromRun::Stdout(vec![1, 0, 0, 0, 99]))),
        malformed
    );
    let empty = told(&send(FromRun::Stdout(Vec::new())));
    assert!(
        empty.starts_with("can't read the run's answer: "),
        "{empty}"
    );
    let ended = told(&send(FromRun::End(End::Exited(0))));
    assert_eq!(ended, "the run ended with no answer");
    let failed = told(&send(FromRun::End(End::Failed(125, "why".to_owned()))));
    assert_eq!(failed, "can't read the run's answer: why");
    let refused = told(&|stream| answer(stream, Err("no window has the ID 7".to_owned())));
    assert_eq!(refused, "no window has the ID 7");
    assert_eq!(app.close().status.code(), Some(0));
}
