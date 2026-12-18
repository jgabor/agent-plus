//! Where a request of the harness under `MODE ask` goes in a session: to the
//! control API client that started it. The client speaks to `ap acp` itself,
//! with the static `ap` in a scratch home, so that it can answer while its
//! prompt waits. Checks in `run.rs` follow the request in an interactive and
//! a headless `ap run`.
//!
//! Its tests build guest programs with cargo, which reads the workspace.
//! Reads the whole tree.

#![cfg(target_os = "linux")]

use std::fs;
use std::time::Duration;

use extensions::json::{self, Layout, Value};
use t1::client::{Client, at, ps};
use t1::os;
use t1::scratch::Scratch;

/// How long each `ap` that the check runs may take, `ap acp` too, which
/// runs for the whole check: a guard against a hang, far past the slowest
/// run seen.
const TIMEOUT: Duration = Duration::from_secs(600);

// spec(MODE): When the harness needs an approval, the request goes to whoever started the run: your terminal for `ap run`, or the control API client.
#[test]
fn a_session_s_harness_asks_the_client_that_started_it() {
    let scratch = Scratch::new(env!("CARGO_TARGET_TMPDIR"), "approval", os::put, TIMEOUT);
    scratch.build(
        "asker",
        "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nMODE ask\n",
    );
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let mut client = Client::start(&mut scratch.command(&["acp", "asker"]));
    let session = client.new_session("asker", &project);

    for (prompt, chosen, said) in [
        ("ask may I?", "allow_once", "allowed may I?"),
        ("ask again?", "reject_once", "rejected again?"),
    ] {
        let (got, answer) = client.prompt_answering(&session, prompt, chosen);
        let stop = at(&answer, &["result", "stopReason"]);
        assert_eq!(stop.as_deref(), Some("end_turn"), "{answer:?}");
        // The client got one question, about its session's tool call.
        let asks = |message: &&Value| {
            at(message, &["method"]).as_deref() == Some("session/request_permission")
        };
        let questions: Vec<&Value> = got.iter().filter(asks).collect();
        let [question] = questions[..] else {
            panic!("{got:?}")
        };
        let about = at(question, &["params", "sessionId"]);
        assert_eq!(about.as_deref(), Some(session.as_str()), "{question:?}");
        let call = at(question, &["params", "toolCall", "toolCallId"]);
        let call = call.unwrap_or_else(|| panic!("{question:?}"));
        let started = got.iter().any(|message| {
            let update = |field| at(message, &["params", "update", field]);
            update("sessionUpdate").as_deref() == Some("tool_call")
                && update("toolCallId").as_deref() == Some(call.as_str())
        });
        assert!(started, "{got:?}");
        // Its answer reached the harness.
        let turn: Vec<String> = (got.iter())
            .map(|message| json::text(message, Layout::Compact))
            .collect();
        assert!(turn.iter().any(|line| line.contains(said)), "{turn:?}");
    }

    client.hang_up();
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
}
