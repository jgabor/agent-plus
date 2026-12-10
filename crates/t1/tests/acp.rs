//! `ap acp` with the static `ap` in a scratch home, and the fake client in
//! place of an editor, which starts `ap acp` as its agent. The client opens
//! two sessions, takes two turns in the first, and then ends its input, as
//! an editor that quits does.

#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::process::Command;
use std::time::Duration;

use extensions::json;
use t1::client::{Client, at, ps, report};
use t1::report::string;
use t1::scratch::Scratch;
use t1::{guest_binary, os};

/// How long each `ap` that the check runs may take, `ap acp` too, which
/// runs for the whole check: a guard against a hang, far past the slowest
/// run seen.
const TIMEOUT: Duration = Duration::from_secs(600);
/// A Claude Code agent that reaches nothing.
const AGENTFILE: &str = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\n";

// spec(ap acp): `ap acp <agent>` exposes an agent over the Agent Client Protocol.
// spec(ap acp): It is the server of [`ap api`](#ap-api), on its standard input and output, with `<agent>` fixed, so an editor that speaks ACP starts it as it starts any ACP agent.
// spec(ap acp): It reads and writes one JSON-RPC message per line, in UTF-8, as ACP's transport on standard input and output says, and writes nothing else to standard output.
// spec(ap acp): It writes its own messages, such as a warning, to standard error.
// spec(ap acp): Each session that the editor opens is a new run of `<agent>`.
// spec(ap acp): When its standard input closes, `ap acp` ends, and every run it started ends with it.
// spec(Sessions): A session that a connection started ends when that connection closes, when `ap api` ends, or when the standard input of `ap acp` closes, so a client that dies leaves no VM running.
#[test]
fn an_editor_takes_turns_in_sessions_of_ap_acp() {
    let scratch = Scratch::new(env!("CARGO_TARGET_TMPDIR"), "acp-turns", os::put, TIMEOUT);
    scratch.build("sessions", AGENTFILE);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    // The client starts `ap acp`, under its timeout, as an editor starts its
    // agent, and `ap acp` writes to the client's standard error.
    let acp = scratch.command(&["acp", "sessions"]);
    let errors = scratch.root.join("acp-errors");
    let mut editor = Command::new(guest_binary::fake_client());
    editor
        .arg("--")
        .arg(acp.get_program())
        .args(acp.get_args())
        .env_clear()
        .envs(
            acp.get_envs()
                .filter_map(|(key, value)| Some((key, value?))),
        )
        .stderr(File::create(&errors).unwrap());
    // Each line the client got is one JSON-RPC message, or it fails.
    let mut client = Client::start(&mut editor);

    // An editor names no agent, and sends its own MCP servers, which `ap
    // acp` warns of.
    let params = format!(
        r#"{{"cwd":{},"mcpServers":[{{"name":"editor's","command":"/bin/true","args":[],"env":[]}}]}}"#,
        json::string(project.to_str().unwrap()),
    );
    let (_, answer) = client.request("session/new", &params);
    let first = at(&answer, &["result", "sessionId"]).unwrap_or_else(|| panic!("{answer:?}"));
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
    // A second session, which names the same agent, is a run of its own.
    let second = client.new_session("sessions", &project);
    assert_ne!(first, second);
    let rows = ps(&scratch, false);
    let mut listed: Vec<&[String]> = rows.iter().map(|row| &row[..2]).collect();
    listed.sort();
    let mut sessions = [first, second];
    sessions.sort();
    let expected = sessions
        .clone()
        .map(|session| [session, "sessions".to_owned()]);
    assert_eq!(listed, expected, "{rows:?}");

    // The client ends `ap acp`'s input, and exits with its status once it
    // has ended, after each of its runs.
    client.hang_up();
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
    // `ap acp` stopped each run, as `ap stop` would, and the session
    // recorded how it ended: the harness's status after `SIGTERM`.
    let ended = ps(&scratch, true);
    for session in &sessions {
        let row = ended.iter().find(|row| row[0] == *session);
        let row = row.unwrap_or_else(|| panic!("{ended:?}"));
        assert_eq!(row[3..], ["exited", "143"], "{ended:?}");
    }
    let errors = fs::read_to_string(&errors).unwrap();
    let warning = "ap: ap starts none of the 1 MCP servers that the client sent, because an agent's MCP servers come from its Agentfile\n";
    assert!(errors.contains(warning), "{errors}");
}
