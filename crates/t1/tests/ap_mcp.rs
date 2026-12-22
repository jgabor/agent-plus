//! `ap mcp`, from SPEC.md's `ap mcp` section, on runs of the fake harness
//! that a static `ap` builds and starts, with the layers that
//! `guest/os/pin.toml` pins, which `t1::os` fetches once. The checks are the
//! apps. What `ap mcp` does with what an app or a run sends it is checked in
//! `crates/ap/tests/mcp.rs`, against a fake run.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "linux")]

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use extensions::json::{self, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::time::Duration;
use t1::scratch::{Run, Scratch};
use t1::{guest_binary, os, server};

/// How long each `ap` may take before `timeout` stops it, and the VM it
/// holds with it. A guard against a hang, far past the seconds a run takes.
const TIMEOUT: Duration = Duration::from_secs(180);

fn scratch(test: &str, layers: fn(&Path)) -> Scratch {
    let name = format!("ap-mcp-{test}");
    Scratch::new(env!("CARGO_TARGET_TMPDIR"), &name, layers, TIMEOUT)
}

/// Starts a run of an agent with the tier `os` and the lines `more`, whose
/// harness reports, then sleeps.
fn started(scratch: &Scratch, os: &str, more: &str) -> Run {
    let agentfile =
        format!("AGENT claude:0.0.0\nOS {os}\nNETWORK -\n{more}ENV FAKE_HARNESS_SLEEP 300\n");
    scratch.build("shown", &agentfile);
    Run::start(
        scratch,
        &mut scratch.command(&["run", "shown", "-p", "Hold on."]),
    )
}

/// An app that `ap mcp` serves.
struct App {
    child: Child,
    to: ChildStdin,
    from: BufReader<ChildStdout>,
}

impl App {
    /// Starts `ap mcp` without the `XDG_RUNTIME_DIR` that the run has, as an
    /// app that passes its servers few variables does.
    fn start(scratch: &Scratch, run: &str) -> App {
        App::start_with(scratch.command(&["mcp", run]).env_remove("XDG_RUNTIME_DIR"))
    }

    fn start_with(command: &mut Command) -> App {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        App {
            to: child.stdin.take().unwrap(),
            from: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    /// The result of the tool `tool` with `arguments`, a JSON object.
    fn call(&mut self, tool: &str, arguments: &str) -> Value {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
        );
        self.to.write_all(format!("{line}\n").as_bytes()).unwrap();
        let mut answer = String::new();
        self.from.read_line(&mut answer).unwrap();
        let answer = json::parse(&answer).unwrap_or_else(|| panic!("{answer:?}"));
        (answer.get("result"))
            .unwrap_or_else(|| panic!("{answer:?}"))
            .clone()
    }

    /// The text of the result of a call that isn't an error.
    fn answered(&mut self, tool: &str, arguments: &str) -> String {
        let (text, failed) = server::result(&self.call(tool, arguments));
        assert!(!failed, "{tool} {arguments}: {text}");
        text
    }

    /// Closes what `ap mcp` reads, and returns how it ended.
    fn close(self) -> Output {
        drop(self.to);
        self.child.wait_with_output().unwrap()
    }
}

/// The runs that `ap ps` lists.
fn listed(scratch: &Scratch) -> String {
    String::from_utf8(scratch.ap(&["ps"]).stdout).unwrap()
}

// spec(ap mcp): `ap mcp <run>` lets an app on your host, such as Claude Desktop, Cursor, VS Code, or Codex, drive the desktop of an active run.
// spec(ap mcp): It attaches to a run that is already going, and never starts or stops a VM.
// spec(ap mcp): It finds the run whatever `XDG_RUNTIME_DIR` the app starts it with, if any.
// spec(ap mcp): Ending `ap mcp` leaves the run running.
// spec(ap mcp): If the run ends while the app is connected, `ap mcp` says so on standard error and exits with status 125.
// spec(ap mcp): The agent and each app attached to its run share one desktop, so each sees what the others do there.
// spec(ap mcp): Starting `ap mcp` is your approval, so it needs no grant, and `ap` asks nothing before an app connects.
#[test]
fn two_apps_and_the_agent_share_the_desktop_of_a_run_that_outlives_an_app() {
    let scratch = scratch("shared", os::put_desktop);
    let context = scratch.root.join("shown");
    fs::create_dir_all(&context).unwrap();
    let client = guest_binary::build("window-client");
    fs::copy(client, context.join("window-client")).unwrap();
    let run = started(
        &scratch,
        "desktop",
        "ADD window-client /home/agent/window-client\n",
    );
    let before = listed(&scratch);

    let mut first = App::start(&scratch, &run.name);
    let mut second = App::start_with(
        (scratch.command(&["mcp", &run.name])).env("XDG_RUNTIME_DIR", scratch.root.join("other")),
    );
    let opened = first.answered(
        "launch",
        r#"{"command":["/home/agent/window-client","640","200"]}"#,
    );
    assert_eq!(opened, "Opened window 1. The screen settled.");
    // The other app and the agent both see the window that it opened.
    let windows = second.answered("windows", "{}");
    assert!(windows.contains(r#""title":"pattern""#), "{windows}");
    assert_eq!(
        server::answered(&scratch, &run.name, "windows", "{}"),
        windows
    );
    let click = second.answered("click", r#"{"x":5,"y":5}"#);
    assert_eq!(click, "Done. The screen settled.");
    let shown = first.call("screenshot", "{}");
    let png = (shown.get("content").and_then(Value::as_array))
        .and_then(|content| content[0].get("data")?.as_str())
        .unwrap_or_else(|| panic!("{shown:?}"));
    let png = STANDARD.decode(png).unwrap();
    // The width and the height in a PNG's header.
    assert_eq!(png[16..24], [0, 0, 5, 0, 0, 0, 3, 32]);
    // The apps see what the agent does.
    server::answered(&scratch, &run.name, "close", r#"{"window":1}"#);
    assert_eq!(first.answered("windows", "{}"), "[]");

    // One app ends, and the run and the other app go on.
    let ended = first.close();
    assert_eq!(ended.status.code(), Some(0), "{ended:?}");
    assert!(ended.stderr.is_empty(), "{ended:?}");
    assert_eq!(second.answered("windows", "{}"), "[]");
    let status = |listed: &str| listed.lines().count();
    assert_eq!(status(&listed(&scratch)), status(&before));

    let stopped = scratch.ap(&["stop", &run.name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let App { child, to, from: _ } = second;
    let ended = child.wait_with_output().unwrap();
    drop(to);
    assert_eq!(ended.status.code(), Some(125), "{ended:?}");
    assert_eq!(
        String::from_utf8_lossy(&ended.stderr),
        format!("ap: run {} has ended\n", run.name)
    );
}

// spec(ap mcp): If the run's agent has any tier but `desktop`, `ap mcp` names that tier on standard error and exits with status 125, before it reads a message.
#[test]
fn a_run_with_no_desktop_refuses_an_app_and_names_its_tier() {
    let scratch = scratch("tier", os::put);
    let run = started(&scratch, "minimal", "");
    // What `ap mcp` reads stays open, so it doesn't end for its end.
    let App { child, to, from } = App::start(&scratch, &run.name);
    let refused = child.wait_with_output().unwrap();
    drop(to);
    assert_eq!(refused.status.code(), Some(125), "{refused:?}");
    assert_eq!(from.lines().count(), 0);
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        "ap: `ap mcp` needs `OS desktop`, and agent shown has `OS minimal`\n"
    );
    let stopped = scratch.ap(&["stop", &run.name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
}
