//! The guest's built-in MCP server, which a check reaches from inside a run
//! with `ap exec`, as any code in the agent can: a shell in the guest sends
//! one HTTP request to the server, and prints the answer.

use std::process::Output;

use extensions::json::{self, Value};

use crate::scratch::Scratch;

/// What the guest runs to send its first argument to the server, and print
/// the answer, which ends when the server closes the connection.
pub const ASK: &str = "exec 3<>/dev/tcp/127.0.0.1/999 && printf %s \"$1\" >&3 && cat <&3";

/// A request to the server with `body` and the header lines in `headers`,
/// after which it closes the connection.
pub fn post(headers: &str, body: &str) -> String {
    post_and_go_on(&format!("{headers}Connection: close\r\n"), body)
}

/// A request as [`post`] makes one, after which the connection stays open
/// for the next.
pub fn post_and_go_on(headers: &str, body: &str) -> String {
    format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:999\r\n{headers}Content-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// Sends `request` to the server from inside the run `name`.
pub fn ask(scratch: &Scratch, name: &str, request: &str) -> Output {
    scratch.ap(&["exec", name, "bash", "-c", ASK, "bash", request])
}

/// An answer's status, and its body as JSON, or `Null` if it has none.
pub fn answer(asked: &Output) -> (u16, Value) {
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

/// Calls the server's tool `tool` with `arguments`, a JSON object, from
/// inside the run `name`, and returns the text of its result, and whether
/// the result is an error.
pub fn call(scratch: &Scratch, name: &str, tool: &str, arguments: &str) -> (String, bool) {
    let body = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":{},"arguments":{arguments}}}}}"#,
        json::string(tool)
    );
    let (status, answered) = answer(&ask(scratch, name, &post("", &body)));
    assert_eq!(status, 200, "{answered:?}");
    result(
        answered
            .get("result")
            .unwrap_or_else(|| panic!("{answered:?}")),
    )
}

/// Calls `tool` with `arguments` from inside the run `name`, and returns the
/// text of a result that isn't an error.
pub fn answered(scratch: &Scratch, name: &str, tool: &str, arguments: &str) -> String {
    let (text, failed) = call(scratch, name, tool, arguments);
    assert!(!failed, "{tool} {arguments}: {text}");
    text
}

/// Calls `tool` with `arguments` from inside the run `name`, and returns the
/// text of a result that is an error.
pub fn refused(scratch: &Scratch, name: &str, tool: &str, arguments: &str) -> String {
    let (text, failed) = call(scratch, name, tool, arguments);
    assert!(failed, "{tool} {arguments}: {text}");
    text
}

/// `start_agent` from inside the run `name`, of `agent` with `prompt`, which
/// returns the text of its result once the called run's first turn ends.
pub fn start_agent(scratch: &Scratch, name: &str, agent: &str, prompt: &str) -> String {
    let arguments = format!(
        r#"{{"agent":{},"prompt":{}}}"#,
        json::string(agent),
        json::string(prompt)
    );
    answered(scratch, name, "start_agent", &arguments)
}

/// Starts a run of `agent` from inside the run `name`, with `prompt`, and
/// returns the called run's name once its first turn has ended.
pub fn start(scratch: &Scratch, name: &str, agent: &str, prompt: &str) -> String {
    let (called, stop, _) = turn(&start_agent(scratch, name, agent, prompt));
    assert_eq!(stop.as_deref(), Some("end_turn"));
    called
}

/// The text of a tool's `result`, and whether it is an error.
pub fn result(result: &Value) -> (String, bool) {
    let text = (result.get("content"))
        .and_then(Value::as_array)
        .and_then(|content| content.first()?.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{result:?}"));
    let failed = result.get("isError") == Some(&Value::Bool(true));
    (text.to_owned(), failed)
}

/// A turn's result, as `start_agent`, `message_agent`, and `wait_agent`
/// give it: the run, the stop reason, and the text.
pub fn turn(result: &str) -> (String, Option<String>, String) {
    let turn = json::parse(result).unwrap_or_else(|| panic!("{result}"));
    let field = |name: &str| turn.get(name).unwrap_or_else(|| panic!("{result}"));
    let text = |value: &Value| {
        value
            .as_str()
            .unwrap_or_else(|| panic!("{result}"))
            .to_owned()
    };
    let stop = match field("stop") {
        Value::Null => None,
        stop => Some(text(stop)),
    };
    (text(field("run")), stop, text(field("text")))
}
