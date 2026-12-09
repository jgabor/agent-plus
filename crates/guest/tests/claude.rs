//! Claude Code's driver, against the golden files in `golden/claude/`. Each
//! is a session: what the host sent and what Claude Code wrote, a line each,
//! and below each, indented, what the driver sent.
//!
//! A line that starts with `host> ` is a message from the host, and `host>`
//! alone ends its input. One that starts with `claude> ` is a line that
//! Claude Code wrote. One that starts with `#` says what follows.
//!
//! `AP_BLESS=1 cargo test --test claude` writes what the driver sent into
//! the golden files, for a change that means to change it. Read the diff
//! before you commit it.

use acp::{
    Content, Message, Notification, OptionKind, PlanEntry, PlanStatus, Priority, Request,
    SessionUpdate, StopReason, ToolContent, ToolStatus, Value,
};
use guest::protocol::Driver;
use guest::session::{self, Out};
use std::fs;
use std::path::Path;

/// The session in `golden`, played through the driver: each of its lines
/// that isn't indented, and below each, what the driver sent.
fn played(golden: &str) -> String {
    let (mut driver, sent) = session::start(Driver::Claude, "/work");
    let mut played = String::new();
    write(&mut played, sent);
    for line in golden.lines().filter(|line| !line.starts_with("  ")) {
        played.push_str(line);
        played.push('\n');
        let sent = match (line.strip_prefix("host> "), line.strip_prefix("claude> ")) {
            _ if line == "host>" => driver.host_ended(),
            (Some(message), _) => driver.host_message(message.as_bytes()),
            (_, Some(output)) => driver.harness_output(format!("{output}\n").as_bytes()),
            _ => Vec::new(),
        };
        write(&mut played, sent);
    }
    played
}

fn write(played: &mut String, sent: Vec<Out>) {
    for out in sent {
        let line = match out {
            Out::Harness(line) => {
                let line = String::from_utf8(line).unwrap();
                let line = line
                    .strip_suffix('\n')
                    .expect("a line ends with a line feed");
                assert!(!line.contains('\n'), "{line}");
                format!("to claude: {line}")
            }
            Out::Host(message) => format!("to host: {}", String::from_utf8(message).unwrap()),
            Out::Failed(why) => format!("failed: {why}"),
            Out::End => "end".to_string(),
        };
        played.push_str(&format!("  {line}\n"));
    }
}

/// Checks the session in `golden/claude/<name>.txt` against what the driver
/// sends, and returns the messages that the driver sent the host.
fn golden(name: &str) -> Vec<Message> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/claude")
        .join(format!("{name}.txt"));
    let read = || fs::read_to_string(&path).unwrap_or_else(|error| panic!("{name}: {error}"));
    let played = played(&read());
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

/// What the driver sent Claude Code in `golden/claude/<name>.txt`, as JSON.
fn to_claude(name: &str) -> Vec<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/claude")
        .join(format!("{name}.txt"));
    let golden = fs::read_to_string(path).unwrap();
    let lines = golden
        .lines()
        .filter_map(|line| line.strip_prefix("  to claude: "));
    let read = |line: &str| extensions::json::parse(line).expect("a line is JSON");
    lines.map(read).collect()
}

fn updates(messages: &[Message]) -> Vec<SessionUpdate> {
    let update = |message: &Message| match message {
        Message::Notification(Notification::Update { update, .. }) => Some(update.clone()),
        _ => None,
    };
    messages.iter().filter_map(update).collect()
}

/// Each prompt's answer: its stop reason, or its error's message.
fn answers(messages: &[Message]) -> Vec<Result<StopReason, String>> {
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

fn path<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().try_fold(value, |value, key| value.get(key))
}

fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

// spec(ap acp): In a session (see [Sessions](#sessions)), the adapter drives its harness through the harness's own structured mode, and translates what the harness writes into ACP's messages.
// spec(ap acp): | The model's reasoning, as `agent_thought_chunk` | A summary of it, which the adapter asks for with `--thinking-display summarized` | A summary of it |
// spec(ap acp): Claude Code reports a subagent's tool calls, and not its text or its reasoning.
#[test]
fn the_agents_text_and_its_reasoning_become_chunks() {
    let sent = golden("text");
    let chunks: Vec<(&str, String)> = (updates(&sent).into_iter())
        .map(|update| match update {
            SessionUpdate::AgentMessage(Content::Text(said)) => ("message", said),
            SessionUpdate::AgentThought(Content::Text(said)) => ("thought", said),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        chunks,
        [
            ("thought", "The notes are short.".to_string()),
            ("message", "They say to ship it.".to_string()),
        ]
    );
    let prompt = &to_claude("text")[0];
    assert_eq!(text(prompt.get("type")), Some("user"));
    let blocks = path(prompt, &["message", "content"]).and_then(Value::as_array);
    let blocks: Vec<_> = blocks
        .unwrap()
        .iter()
        .map(|block| text(block.get("text")))
        .collect();
    assert_eq!(
        blocks,
        [
            Some("Read the notes"),
            Some("/work/notes.md"),
            Some("<context ref=\"/work/todo.txt\">\nship it\n</context>"),
        ]
    );
    assert_eq!(answers(&sent), [Ok(StopReason::EndTurn)]);
}

// spec(ap acp): Both harnesses report the agent's text, a tool call's start, and its result.
// spec(ap acp): | A tool call's output while it runs | Nothing, until the call ends | A command's output, and an MCP server's progress messages |
// spec(ap acp): Claude Code reports a subagent's tool calls, and not its text or its reasoning.
#[test]
fn a_tool_call_is_reported_when_it_starts_and_when_it_ends() {
    let sent = golden("tools");
    let calls: Vec<String> = (updates(&sent).into_iter())
        .map(|update| match update {
            SessionUpdate::ToolCall(call) => {
                assert_eq!(call.status, ToolStatus::Pending);
                format!("start {} {} {}", call.id, call.kind.name(), call.title)
            }
            SessionUpdate::ToolCallUpdate(call) => {
                format!("end {} {}", call.id, call.status.unwrap().name())
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        calls,
        [
            "start toolu_1 execute ls | wc -l",
            "end toolu_1 completed",
            "start toolu_2 read Read /work/notes.md",
            "end toolu_2 completed",
            "start toolu_3 search Search for TODO",
            "end toolu_3 failed",
            "start toolu_4 fetch Fetch https://example.com/",
            "start toolu_5 other mcp__notes__find",
            "end toolu_4 completed",
            "end toolu_5 completed",
        ]
    );
}

// spec(ap acp): | A file that a tool call changed, as a `diff` | Only from `Edit`, `Write`, and `NotebookEdit` | Only from `apply_patch` |
// spec(ap acp): A file that a shell command changes, such as with `sed -i`, is in no `diff`.
#[test]
fn edit_write_and_notebook_edit_give_a_diff_of_the_file_they_changed() {
    let sent = golden("diffs");
    let ends: Vec<(String, Vec<ToolContent>)> = (updates(&sent).into_iter())
        .filter_map(|update| match update {
            SessionUpdate::ToolCallUpdate(call) => Some((call.id, call.content.unwrap())),
            _ => None,
        })
        .collect();
    let diff = |path: &str, old: Option<&str>, new: &str| {
        vec![ToolContent::Diff {
            path: path.to_string(),
            old_text: old.map(str::to_string),
            new_text: new.to_string(),
        }]
    };
    let said = |text: &str| vec![ToolContent::Content(Content::Text(text.to_string()))];
    assert_eq!(
        ends,
        [
            (
                "toolu_1".to_string(),
                diff("/work/notes.md", Some("ship it"), "ship it today")
            ),
            (
                "toolu_2".to_string(),
                diff("/work/new.txt", None, "hello\n")
            ),
            (
                "toolu_3".to_string(),
                diff("/work/notes.md", Some("ship it today\n"), "rewritten\n")
            ),
            (
                "toolu_4".to_string(),
                diff("/work/a.ipynb", Some("{\"cells\":[1]}"), "{\"cells\":[2]}")
            ),
            (
                "toolu_5".to_string(),
                said("<tool_use_error>String to replace not found in file.</tool_use_error>")
            ),
            ("toolu_6".to_string(), said("")),
        ]
    );
    let sed = updates(&sent).into_iter().find_map(|update| match update {
        SessionUpdate::ToolCall(call) if call.id == "toolu_6" => Some(call),
        _ => None,
    });
    assert_eq!(sed.unwrap().content, []);
}

// spec(ap acp): | The options of a question it asks | `allow_once` and `reject_once`, and `allow_always` when Claude Code suggests a rule, unless it says not to offer one | `allow_once` and `reject_once`, and `allow_always` when Codex offers to remember the answer for the session, or suggests a rule |
// spec(ap acp): When a client answers a harness's question with `reject_once`, the harness refuses that one tool call, and the turn goes on.
// spec(ap acp): A harness's question that wants an answer other than yes or no is declined, because `ap` asks a client for a yes or a no and nothing else.
// spec(ap acp): Such questions include those of Claude Code's `AskUserQuestion` tool and Codex's `request_user_input` tool, and an MCP server's form with fields to fill in, or a link it asks you to open.
#[test]
fn each_answer_to_a_question_reaches_claude_code() {
    let sent = golden("questions");
    let options: Vec<Vec<OptionKind>> = (sent.iter())
        .filter_map(|message| match message {
            Message::Request {
                request: Request::RequestPermission(asked),
                ..
            } => Some(asked.options.iter().map(|option| option.kind).collect()),
            _ => None,
        })
        .collect();
    use OptionKind::{AllowAlways, AllowOnce, RejectOnce};
    assert_eq!(
        options,
        [
            vec![AllowOnce, AllowAlways, RejectOnce],
            vec![AllowOnce, RejectOnce],
            vec![AllowOnce, AllowAlways, RejectOnce],
            vec![AllowOnce, RejectOnce],
            vec![AllowOnce, RejectOnce],
            vec![AllowOnce, RejectOnce],
        ]
    );
    let responses: Vec<String> = (to_claude("questions").iter())
        .filter(|line| text(line.get("type")) == Some("control_response"))
        .map(|line| {
            let response = path(line, &["response", "response"]);
            let behavior = text(response.and_then(|response| response.get("behavior")));
            let action = text(response.and_then(|response| response.get("action")));
            let rules = response.and_then(|response| response.get("updatedPermissions"));
            let interrupt = response.and_then(|response| response.get("interrupt"));
            assert_eq!(interrupt, None, "a deny lets the turn go on");
            match (behavior, action, rules) {
                (Some(behavior), _, None) => behavior.to_string(),
                (Some(behavior), _, Some(_)) => format!("{behavior} always"),
                (_, Some(action), _) => action.to_string(),
                _ => text(path(line, &["response", "subtype"]))
                    .unwrap()
                    .to_string(),
            }
        })
        .collect();
    assert_eq!(
        responses,
        [
            "deny",
            "allow",
            "allow always",
            "deny",
            "deny",
            "deny",
            "decline",
            "decline",
            "deny",
            "error"
        ]
    );
    // An answer too deep to write is a deny that says why.
    let deep = (to_claude("questions").into_iter())
        .find(|line| text(path(line, &["response", "request_id"])) == Some("r11"))
        .unwrap();
    assert_eq!(
        text(path(&deep, &["response", "response", "message"])),
        Some("ap couldn't pass this question or its answer on, so it refused this tool call")
    );
    // The turn goes on after the refusal, to its end.
    assert_eq!(answers(&sent), [Ok(StopReason::EndTurn)]);
}

// spec(ap acp): | A turn's stop reason | `end_turn`, `max_tokens`, `refusal`, or `cancelled` | `end_turn` or `cancelled` |
// spec(ap acp): When the harness ends a turn with an error and goes on running, `session/prompt` answers with an error that holds the harness's message, and the session takes the next prompt.
#[test]
fn each_turn_ends_with_its_stop_reason_or_claude_codes_error() {
    let sent = golden("stops");
    assert_eq!(
        answers(&sent),
        [
            Ok(StopReason::EndTurn),
            Ok(StopReason::MaxTokens),
            Ok(StopReason::Refusal),
            Ok(StopReason::Cancelled),
            Err("API Error: 529 Overloaded".to_string()),
            Err("Reached maximum number of turns (3)".to_string()),
            Ok(StopReason::EndTurn),
        ]
    );
    let interrupts = (to_claude("stops").iter())
        .filter(|line| text(path(line, &["request", "subtype"])) == Some("interrupt"))
        .count();
    assert_eq!(interrupts, 1);
}

// spec(ap acp): | A plan, as `plan` | From `TodoWrite`, `TaskCreate`, and `TaskUpdate`, which Claude Code gives only some models | From `update_plan`, which Codex gives a model only when a setting turns it on |
// spec(ap acp): Each entry of a plan has the `priority` `medium`, because neither harness gives one.
#[test]
fn todo_write_task_create_and_task_update_make_a_plan() {
    let sent = golden("plans");
    let plans: Vec<Vec<PlanEntry>> = (updates(&sent).into_iter())
        .map(|update| match update {
            SessionUpdate::Plan(entries) => entries,
            other => panic!("only plans, and no tool call: {other:?}"),
        })
        .collect();
    let entry = |content: &str, status| PlanEntry {
        content: content.to_string(),
        priority: Priority::Medium,
        status,
    };
    use PlanStatus::{Completed, InProgress, Pending};
    assert_eq!(
        plans,
        [
            vec![
                entry("Read the notes", Completed),
                entry("Ship it", InProgress),
                entry("Tell the team", Pending),
            ],
            vec![entry("Write the tests", Pending)],
            vec![
                entry("Write the tests", Pending),
                entry("Fix the bug", Pending)
            ],
            vec![
                entry("Write the tests", InProgress),
                entry("Fix the bug", Pending)
            ],
            vec![entry("Write the tests", InProgress)],
            vec![entry("Write the tests first", Completed)],
        ]
    );
}

/// A prompt waits for the turn before it, so that each has its own answer,
/// and a cancel ends those that wait.
// spec(ap acp): A prompt that Claude Code gets during a turn waits for that turn to end, so each `session/prompt` answers for its own turn.
#[test]
fn prompts_take_turns() {
    let sent = golden("turns");
    assert_eq!(
        answers(&sent),
        [
            Ok(StopReason::EndTurn),
            Ok(StopReason::Cancelled),
            Ok(StopReason::Cancelled),
            Ok(StopReason::EndTurn),
            Ok(StopReason::EndTurn),
        ]
    );
}
