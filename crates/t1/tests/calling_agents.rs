//! The guest's built-in MCP server in a run with no desktop, which serves it
//! only when the agent's `POLICY` allows an agent. Each check has a static
//! `ap` build and run an agent of the fake harness with `OS minimal`, on the
//! layer that `guest/os/pin.toml` pins, which `t1::os` fetches once.

#![cfg(target_os = "linux")]

use extensions::json::{self, Value};
use std::process::Output;
use std::time::Duration;
use t1::os;
use t1::scratch::{Run, Scratch};

/// How long `ap build`, `ap run`, or `ap exec` may take before `timeout`
/// stops it, and the VM it holds with it. A guard against a hang, far past
/// the seconds a run takes.
const TIMEOUT: Duration = Duration::from_secs(180);

/// What the guest runs to send its first argument to the server, and print
/// the answer, which ends when the server closes the connection.
const ASK: &str = "exec 3<>/dev/tcp/127.0.0.1/999 && printf %s \"$1\" >&3 && cat <&3";

const LIST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;

/// The tools that call an agent, in the order the server lists them.
const AGENT_TOOLS: [&str; 5] = [
    "list_agents",
    "start_agent",
    "message_agent",
    "wait_agent",
    "stop_agent",
];

fn scratch(test: &str) -> Scratch {
    let name = format!("calling-agents-{test}");
    Scratch::new(env!("CARGO_TARGET_TMPDIR"), &name, os::put, TIMEOUT)
}

/// An agent with `policy`, whose fake harness reports, then sleeps.
fn agentfile(policy: &str) -> String {
    format!("AGENT claude:0.0.0\nOS minimal\nNETWORK -\n{policy}ENV FAKE_HARNESS_SLEEP 300\n")
}

/// A request to the server with `body` and the header lines in `headers`,
/// after which it closes the connection.
fn post(headers: &str, body: &str) -> String {
    format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:999\r\n{headers}Content-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nConnection: close\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// Sends `request` to the server from inside the run `name`.
fn ask(scratch: &Scratch, name: &str, request: &str) -> Output {
    scratch.ap(&["exec", name, "bash", "-c", ASK, "bash", request])
}

/// An answer's status, and its body as JSON, or `Null` if it has none.
fn answer(asked: &Output) -> (u16, Value) {
    let text = String::from_utf8_lossy(&asked.stdout);
    let stderr = String::from_utf8_lossy(&asked.stderr);
    assert_eq!(asked.status.code(), Some(0), "{text}\n{stderr}");
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let body = match head.contains("application/json") {
        true => json::parse(body).unwrap_or_else(|| panic!("{text}")),
        false => Value::Null,
    };
    (status, body)
}

/// The arguments the harness started with, as its report gives them.
fn arguments(report: &str) -> Vec<String> {
    let report = json::parse(report).unwrap_or_else(|| panic!("{report}"));
    let arguments = report.get("arguments").and_then(Value::as_array).unwrap();
    (arguments.iter())
        .map(|argument| argument.as_str().unwrap().to_owned())
        .collect()
}

/// Starts a run of `agentfile`'s agent, and returns it once the harness has
/// reported.
fn started(scratch: &Scratch, agentfile: &str) -> Run {
    scratch.build("caller", agentfile);
    Run::start(
        scratch,
        &mut scratch.command(&["run", "caller", "-p", "Hold on."]),
    )
}

// spec(Agents calling agents): Inside every guest, a built-in MCP server lets the agent list, start, and message the agents that [`POLICY`](#policy) allows.
// spec(Agents calling agents): The server is named `ap`, and serves MCP's streamable HTTP transport at `http://127.0.0.1:999/mcp` in the guest.
// spec(Agents calling agents): It refuses a request that carries an `Origin` header, as a web page's request does, so a page in the guest's browser can't use it.
// spec(Agents calling agents): Outside the `desktop` tier, the guest serves the server only when `POLICY` allows an agent.
#[test]
fn a_run_whose_policy_allows_an_agent_serves_the_tools_that_call_one() {
    let scratch = scratch("allowed");
    let run = started(&scratch, &agentfile("POLICY +helper\n"));
    let arguments = arguments(&run.report);
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == ["--mcp-config", "/etc/ap/mcp.json"]),
        "{arguments:?}"
    );

    let (status, listed) = answer(&ask(&scratch, &run.name, &post("", LIST)));
    assert_eq!(status, 200, "{listed:?}");
    let tools = listed
        .get("result")
        .and_then(|result| result.get("tools"))
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{listed:?}"));
    let names: Vec<&str> = (tools.iter())
        .map(|tool| tool.get("name").and_then(Value::as_str).unwrap())
        .collect();
    assert_eq!(names, AGENT_TOOLS);

    let origin = "Origin: http://127.0.0.1:999\r\n";
    let (status, _) = answer(&ask(&scratch, &run.name, &post(origin, LIST)));
    assert_eq!(status, 403);
}

/// The harness finds the server in the file that the adapter writes, and
/// `ap` refuses each call until it can make one.
#[test]
fn the_fake_harness_calls_list_agents_from_its_prompt_and_ap_refuses_it_for_now() {
    let scratch = scratch("harness");
    scratch.build(
        "caller",
        "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nPOLICY +helper\n",
    );
    let run = scratch.ap(&["run", "caller", "-p", "call ap list_agents {}"]);
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains(
            "fake-harness: the tool list_agents of the MCP server ap failed: \
             ap can't call an agent yet"
        ),
        "{stderr}"
    );
}

// spec(Agents calling agents): When `POLICY` allows no agent, as with no `POLICY` line or `POLICY -`, the server offers none of these tools, so a model's context holds no tool that can only fail.
// spec(Agents calling agents): Outside the `desktop` tier, the guest serves the server only when `POLICY` allows an agent.
#[test]
fn a_run_whose_policy_allows_no_agent_serves_nothing_on_the_server_s_port() {
    let scratch = scratch("denied");
    let run = started(&scratch, &agentfile("POLICY -\n"));
    let arguments = arguments(&run.report);
    assert!(
        !arguments.iter().any(|argument| argument == "--mcp-config"),
        "{arguments:?}"
    );
    let asked = ask(&scratch, &run.name, &post("", LIST));
    let stderr = String::from_utf8_lossy(&asked.stderr);
    assert_eq!(asked.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("Connection refused"), "{stderr}");
}
