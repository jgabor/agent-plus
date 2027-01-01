//! What the tests of each harness's driver share: playing a golden file in
//! `golden/<harness>/` through the driver. Each golden file is a session:
//! what the host sent and what the harness wrote, a line each, and below
//! each, indented, what the driver sent.
//!
//! A line that starts with `host> ` is a message from the host, and `host>`
//! alone ends its input. One that starts with `<harness>> ` is a line that
//! the harness wrote, where [`LONG`] stands for more text than a message may
//! hold, and [`DEEP`] for an array that nests deeper than the JSON reader
//! goes. One that starts with `#` says what follows.
//!
//! `AP_BLESS=1 cargo test --test <harness>` writes what the driver sent into
//! the golden files, for a change that means to change it. Read the diff
//! before you commit it.

use acp::{Message, Notification, SessionUpdate, StopReason, ToolStatus, Value};
use guest::protocol::Driver;
use guest::session::{self, Out};
use std::fs;
use std::path::{Path, PathBuf};

/// What stands in a golden file for text that makes its line too long for a
/// message.
const LONG: &str = "<over 4 MiB>";

/// What stands in a golden file for arrays that make its line nest too deep.
const DEEP: &str = "<70 arrays deep>";

/// The session in `golden`, played through the driver of `harness`: each of
/// its lines that isn't indented, and below each, what the driver sent.
fn played(harness: &str, golden: &str) -> String {
    let driver = match harness {
        "claude" => Driver::Claude,
        "codex" => Driver::Codex,
        _ => panic!("no driver for {harness}"),
    };
    let (mut driver, sent) = session::start(driver, "/work");
    let wrote = format!("{harness}> ");
    let mut played = String::new();
    write(harness, &mut played, sent);
    for line in golden.lines().filter(|line| !line.starts_with("  ")) {
        played.push_str(line);
        played.push('\n');
        let sent = match (line.strip_prefix("host> "), line.strip_prefix(&wrote)) {
            _ if line == "host>" => driver.host_ended(),
            (Some(message), _) => driver.host_message(message.as_bytes()),
            (_, Some(output)) => {
                let output = output
                    .replace(LONG, &"x".repeat(acp::MAX_MESSAGE))
                    .replace(DEEP, &("[".repeat(70) + &"]".repeat(70)));
                driver.harness_output(format!("{output}\n").as_bytes())
            }
            _ => Vec::new(),
        };
        write(harness, &mut played, sent);
    }
    played
}

fn write(harness: &str, played: &mut String, sent: Vec<Out>) {
    for out in sent {
        let line = match out {
            Out::Harness(line) => {
                let line = String::from_utf8(line).unwrap();
                let line = line
                    .strip_suffix('\n')
                    .expect("a line ends with a line feed");
                assert!(!line.contains('\n'), "{line}");
                format!("to {harness}: {line}")
            }
            Out::Host(message) => format!("to host: {}", String::from_utf8(message).unwrap()),
            Out::Model(model) => format!("model: {model}"),
            Out::Failed(why) => format!("failed: {why}"),
            Out::End => "end".to_string(),
            Out::Await(servers) => format!("await: {} {}", servers.config, servers.started),
        };
        played.push_str(&format!("  {line}\n"));
    }
}

/// The golden file `golden/<harness>/<name>.txt`.
pub fn file(harness: &str, name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(harness)
        .join(format!("{name}.txt"))
}

/// Checks the session in `golden/<harness>/<name>.txt` against what the
/// driver sends, and returns the messages that the driver sent the host.
pub fn golden(harness: &str, name: &str) -> Vec<Message> {
    let path = file(harness, name);
    let read = || fs::read_to_string(&path).unwrap_or_else(|error| panic!("{name}: {error}"));
    let played = played(harness, &read());
    if std::env::var_os("AP_BLESS").is_some() {
        fs::write(&path, &played).unwrap();
    }
    assert_eq!(played, read(), "{name} differs from its golden file");
    let to_host = played
        .lines()
        .filter_map(|line| line.strip_prefix("  to host: "));
    to_host
        .map(|line| acp::read(line.as_bytes()).unwrap())
        .collect()
}

/// What the driver sent the harness in `golden/<harness>/<name>.txt`, as
/// JSON.
pub fn to_harness(harness: &str, name: &str) -> Vec<Value> {
    let golden = fs::read_to_string(file(harness, name)).unwrap();
    let sent = format!("  to {harness}: ");
    let lines = golden.lines().filter_map(|line| line.strip_prefix(&sent));
    let read = |line: &str| extensions::json::parse(line).expect("a line is JSON");
    lines.map(read).collect()
}

pub fn updates(messages: &[Message]) -> Vec<SessionUpdate> {
    let update = |message: &Message| match message {
        Message::Notification(Notification::Update { update, .. }) => Some(update.clone()),
        _ => None,
    };
    messages.iter().filter_map(update).collect()
}

/// The names in each list of the harness's commands.
pub fn commands(messages: &[Message]) -> Vec<Vec<String>> {
    (updates(messages).into_iter())
        .filter_map(|update| match update {
            SessionUpdate::AvailableCommands(commands) => {
                Some(commands.into_iter().map(|command| command.name).collect())
            }
            _ => None,
        })
        .collect()
}

/// Each time that `sent` starts or updates a tool call: the call's ID, its
/// status, and how many pieces of content the message gives it, if any.
pub fn calls(sent: &[Message]) -> Vec<(String, ToolStatus, Option<usize>)> {
    (updates(sent).into_iter())
        .filter_map(|update| match update {
            SessionUpdate::ToolCall(call) => Some((call.id, call.status, Some(call.content.len()))),
            SessionUpdate::ToolCallUpdate(call) => Some((
                call.id,
                call.status.unwrap(),
                call.content.map(|held| held.len()),
            )),
            _ => None,
        })
        .collect()
}

/// Each prompt's answer: its stop reason, or its error's message.
pub fn answers(messages: &[Message]) -> Vec<Result<StopReason, String>> {
    let answer = |message: &Message| match message {
        Message::Response { result, .. } => Some(match result {
            Ok(result) => match acp::Answer::read(acp::Method::Prompt, result).unwrap() {
                acp::Answer::Prompt { stop_reason } => Ok(stop_reason),
                other => panic!("{other:?}"),
            },
            Err(error) => Err(error.message.clone()),
        }),
        _ => None,
    };
    messages.iter().filter_map(answer).collect()
}

pub fn path<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().try_fold(value, |value, key| value.get(key))
}

pub fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}
