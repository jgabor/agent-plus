//! Claude Code's driver, against the golden files in `golden/claude/`, as
//! [`driven`] plays them. A line that Claude Code wrote starts with
//! `claude> `.
//!
//! Its tests read `crates/guest/tests/golden/claude/`.

mod driven;

use acp::{
    Content, Message, OptionKind, PlanEntry, PlanStatus, Priority, Request, SessionUpdate,
    StopReason, ToolContent, ToolStatus, Value,
};
use driven::{answers, calls, commands, path, text, updates};
use guest::claude::Claude;
use guest::session::{Drive, Out};
use std::fs;

fn golden(name: &str) -> Vec<Message> {
    driven::golden("claude", name)
}

/// What the driver sent Claude Code in `golden/claude/<name>.txt`, as JSON.
fn to_claude(name: &str) -> Vec<Value> {
    driven::to_harness("claude", name)
}

/// The interrupts among the `lines` that Claude Code got.
fn interrupts(lines: &[Value]) -> Vec<&Value> {
    (lines.iter())
        .filter(|line| text(path(line, &["request", "subtype"])) == Some("interrupt"))
        .collect()
}

/// The models that the driver reported in `golden/claude/<name>.txt`.
fn models(name: &str) -> Vec<String> {
    let golden = fs::read_to_string(driven::file("claude", name)).unwrap();
    golden
        .lines()
        .filter_map(|line| line.strip_prefix("  model: "))
        .map(str::to_owned)
        .collect()
}

// spec(ap acp across harnesses): | The model's reasoning, as `agent_thought_chunk` | A summary of it, which the adapter asks for with `--thinking-display summarized` | A summary of it | A summary of it | What the model's provider sends of it |
// spec(ap acp under Claude Code): Claude Code reports a subagent's tool calls, and not its text or its reasoning.
#[test]
fn the_agents_text_and_its_reasoning_become_chunks() {
    let sent = golden("text");
    let chunks: Vec<(&str, String)> = (updates(&sent).into_iter())
        .filter_map(|update| match update {
            SessionUpdate::AgentMessage(Content::Text(said)) => Some(("message", said)),
            SessionUpdate::AgentThought(Content::Text(said)) => Some(("thought", said)),
            SessionUpdate::UsageUpdate(_) => None,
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
    let prompt = &to_claude("text")[1];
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

// spec(ap acp across harnesses): | The harness's commands, as `available_commands_update` | Its commands and skills, without those that it marks as only for a terminal | Its enabled skills. Its app server lists no slash commands, and gives one such as `/compact` to the model as text | The commands that it lists | The commands that it lists |
// spec(ap acp across harnesses): The commands of Claude Code and Codex also reach the client without a prompt, and the whole list comes again each time that it changes.
#[test]
fn the_host_gets_the_commands_that_work_without_a_terminal() {
    let sent = golden("commands");
    assert_eq!(
        commands(&sent),
        [
            vec!["tidy", "hello", "compact", "wallpaper"],
            vec!["tidy", "hello", "compact"],
            vec!["tidy", "notes:find"],
        ]
    );
    assert_eq!(answers(&sent), [Ok(StopReason::EndTurn)]);
}

// spec(ap acp): Each harness reports the agent's text, a tool call's start, and its result.
// spec(ap acp across harnesses): | A tool call's output while it runs | Nothing, until the call ends | A command's output, and an MCP server's progress messages | Nothing, until the call ends | Nothing, until the call ends |
// spec(ap acp under Claude Code): Claude Code reports a subagent's tool calls, and not its text or its reasoning.
#[test]
fn a_tool_call_is_reported_when_it_starts_and_when_it_ends() {
    let sent = golden("tools");
    let calls: Vec<String> = (updates(&sent).into_iter())
        .filter_map(|update| match update {
            SessionUpdate::ToolCall(call) => {
                assert_eq!(call.status, ToolStatus::Pending);
                Some(format!(
                    "start {} {} {}",
                    call.id,
                    call.kind.name(),
                    call.title
                ))
            }
            SessionUpdate::ToolCallUpdate(call) => {
                Some(format!("end {} {}", call.id, call.status.unwrap().name()))
            }
            SessionUpdate::UsageUpdate(_) => None,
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

// spec(ap acp across harnesses): Where the line in which Claude Code or Codex ends a tool call is longer than 4 MiB, `ap` sends only the call's status, so what the call already showed stays.
#[test]
fn a_call_ends_when_claude_codes_line_that_ends_it_is_too_long() {
    let sent = golden("long");
    assert_eq!(
        calls(&sent),
        [
            ("toolu_1".to_owned(), ToolStatus::Pending, Some(1)),
            ("toolu_1".to_owned(), ToolStatus::Completed, None),
            ("toolu_2".to_owned(), ToolStatus::Pending, Some(0)),
            ("toolu_2".to_owned(), ToolStatus::Failed, None),
            ("toolu_4".to_owned(), ToolStatus::Pending, Some(0)),
            ("toolu_4".to_owned(), ToolStatus::Failed, Some(1)),
        ]
    );
    assert_eq!(answers(&sent), [Ok(StopReason::EndTurn)]);
}

// spec(Messages): A longer question is answered as no, and a longer update is dropped.
// spec(Messages): So is a question of Claude Code's or Codex's that nests that deep as the harness writes it.
// spec(Turns): A turn ends with the answer to `session/prompt`, which holds ACP's stop reason.
#[test]
fn a_question_of_claude_codes_that_is_too_long_or_too_deep_is_denied_and_its_turn_ends() {
    for name in ["long", "deep"] {
        let sent = golden(name);
        let asks = |message: &&Message| matches!(message, Message::Request { .. });
        assert_eq!(sent.iter().find(asks), None);
        let no: Vec<String> = (to_claude(name).iter())
            .filter_map(|sent| sent.get("response"))
            .map(|response| extensions::json::line(response).unwrap())
            .collect();
        assert_eq!(
            no,
            [
                r#"{"subtype":"success","request_id":"r1","response":{"behavior":"deny","message":"ap couldn't pass this question or its answer on, so it refused this tool call"}}"#,
                r#"{"subtype":"success","request_id":"r2","response":{"action":"decline"}}"#,
                r#"{"subtype":"error","request_id":"r3","error":"ap doesn't answer request_user_dialog"}"#,
            ]
        );
        // The turn's end repeats the input that was denied, so it is too long
        // or too deep as well, and still says what the turn took.
        let Some(Message::Response { result, .. }) = sent.last() else {
            panic!("the turn didn't end");
        };
        assert_eq!(
            extensions::json::line(result.as_ref().unwrap()).unwrap(),
            r#"{"stopReason":"end_turn","_meta":{"ap/usage":{"inputTokens":123,"cachedReadTokens":100,"cachedWriteTokens":20,"outputTokens":40,"thoughtTokens":7,"totalTokens":163}}}"#
        );
    }

    // Its ID may be as long as a message, and what it holds may nest deeper
    // than a message may.
    let id = "r".repeat(5000);
    let deep = "[".repeat(70) + &"]".repeat(70);
    let input = "x".repeat(acp::MAX_MESSAGE);
    let question = format!(
        r#"{{"type":"control_request","request_id":"{id}","request":{{"subtype":"can_use_tool","tool_name":"Bash","message":{deep},"input":{{"command":"{input}"}},"tool_use_id":"t"}}}}"#
    );
    let sent = Claude::new().0.harness_output((question + "\n").as_bytes());
    let [Out::Harness(no)] = &sent[..] else {
        panic!("{} messages for one question", sent.len());
    };
    let no = String::from_utf8_lossy(no);
    assert!(
        no.contains(&id) && no.contains(r#""behavior":"deny""#),
        "{no}"
    );

    // One that nests as deep as a message may is asked.
    let asked = |arrays: usize| {
        let deep = "[".repeat(arrays) + &"]".repeat(arrays);
        let question = format!(
            r#"{{"type":"control_request","request_id":"r","request":{{"subtype":"can_use_tool","tool_name":"Bash","input":{{"command":"[[[["}},"decision_reason":{deep},"tool_use_id":"t"}}}}"#
        );
        let sent = Claude::new().0.harness_output((question + "\n").as_bytes());
        matches!(sent[..], [Out::Host(_)])
    };
    assert_eq!((asked(62), asked(63)), (true, false));
}

// spec(Messages): Where Claude Code writes half of a surrogate pair, which UTF-8 can't hold, the client gets U+FFFD in its place.
// spec(Messages): A tool call that the client then allows gets it too.
// spec(Messages): Where that makes two names in one object the same, `ap` handles the line as one that nests more than 64 arrays and objects deep.
#[test]
fn a_question_of_claude_codes_with_half_of_a_surrogate_pair_is_answered_and_its_turn_ends() {
    let sent = golden("halves");
    let asked: Vec<String> = (sent.iter())
        .filter_map(|message| match message {
            Message::Request {
                request: Request::RequestPermission(asked),
                ..
            } => asked.tool_call.raw_input.as_ref(),
            _ => None,
        })
        .map(|input| text(input.get("a")).unwrap().to_owned())
        .collect();
    assert_eq!(asked, ["\u{fffd}", "\u{fffd}\u{fffd}\u{1f600}\\ud83d"]);

    let answered: Vec<String> = (to_claude("halves").iter())
        .filter_map(|sent| path(sent, &["response", "response"]))
        .map(|response| extensions::json::line(response).unwrap())
        .collect();
    assert_eq!(
        answered,
        [
            "{\"behavior\":\"allow\",\"updatedInput\":{\"a\":\"\u{fffd}\"}}",
            r#"{"behavior":"deny","message":"The user refused this tool call"}"#,
            r#"{"behavior":"deny","message":"ap couldn't pass this question or its answer on, so it refused this tool call"}"#,
        ]
    );

    let ended = updates(&sent).into_iter().find_map(|update| match update {
        SessionUpdate::ToolCallUpdate(call) => call.content,
        _ => None,
    });
    let found = Content::Text("found \u{fffd}".to_owned());
    assert_eq!(ended, Some(vec![ToolContent::Content(found)]));
    assert_eq!(
        answers(&sent),
        [
            Ok(StopReason::EndTurn),
            Err("API Error \u{fffd}".to_owned())
        ]
    );

    // The names in the start of the third call are the same, and so are those
    // beside the fourth's result.
    assert_eq!(
        calls(&sent),
        [
            ("toolu_1".to_owned(), ToolStatus::Pending, Some(0)),
            ("toolu_1".to_owned(), ToolStatus::Completed, Some(1)),
            ("toolu_3".to_owned(), ToolStatus::Failed, Some(1)),
            ("toolu_4".to_owned(), ToolStatus::Pending, Some(0)),
            ("toolu_4".to_owned(), ToolStatus::Completed, None),
        ]
    );

    // A line that isn't JSON gets no answer, with such a half or without.
    for broken in [r"\ud83d", r#""\ud83d","#, "x"] {
        let line = format!(
            r#"{{"type":"control_request","request_id":"r","request":{{"subtype":"can_use_tool"}},"x":{broken}}}"#
        );
        let sent = Claude::new().0.harness_output((line + "\n").as_bytes());
        assert_eq!(sent, [], "{broken}");
    }
}

// spec(ap acp across harnesses): The same goes for such a line that nests more than 64 arrays and objects deep.
// spec(ap acp across harnesses): `ap` sends no `tool_call` for a call that Claude Code starts in such a line, only how it ended.
#[test]
fn a_call_of_claude_codes_still_ends_when_a_line_of_it_nests_too_deep() {
    let sent = golden("deep");
    assert_eq!(
        calls(&sent),
        [
            ("toolu_1".to_owned(), ToolStatus::Failed, Some(1)),
            ("toolu_2".to_owned(), ToolStatus::Pending, Some(0)),
            ("toolu_2".to_owned(), ToolStatus::Completed, None),
        ]
    );
}

// spec(Messages): An answer that would be longer than 4 MiB is an error that says so instead.
// spec(ap acp under Claude Code): Where the line in which Claude Code ends a turn is longer than 4 MiB, the context window keeps the size that it had, and an error leaves out each text that is longer than 4 KiB.
// spec(ap acp under Claude Code): If that leaves none, it holds Claude Code's name for the error, such as `error_max_turns`.
// spec(ap acp under Claude Code): The same goes for such a line that nests more than 64 arrays and objects deep.
#[test]
fn a_prompt_gets_its_answer_when_claude_codes_line_that_ends_the_turn_is_too_long_or_too_deep() {
    let long = format!(r#""{}""#, "x".repeat(acp::MAX_MESSAGE));
    let deep = "[".repeat(70) + &"]".repeat(70);
    for denied in [long, deep] {
        let (mut driver, _) = Claude::new();
        let mut turn = |end: String| {
            driver.host_message(
                br#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":"hi"}]}}"#,
            );
            let sent = host_messages(driver.harness_output((end + "\n").as_bytes()));
            let size = updates(&sent).into_iter().find_map(|update| match update {
                SessionUpdate::UsageUpdate(usage) => Some(usage.size),
                _ => None,
            });
            let Some(Message::Response { result, .. }) = sent.into_iter().last() else {
                panic!("the turn didn't end");
            };
            (size, result.err().map(|error| error.message))
        };
        let ends = |window: u64, input: &str| {
            format!(
                r#"{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","total_cost_usd":0.1,"modelUsage":{{"claude-opus-5-5":{{"contextWindow":{window}}}}},"permission_denials":[{{"tool_input":{{"command":{input}}}}}]}}"#
            )
        };
        assert_eq!(turn(ends(200_000, "0")), (Some(200_000), None));
        assert_eq!(turn(ends(100_000, &denied)), (Some(200_000), None));

        let long = format!(r#""{}""#, "x".repeat(5000));
        let fails = |errors: &[&str]| {
            let errors = errors.join(",");
            format!(
                r#"{{"type":"result","subtype":"error_max_turns","is_error":true,"errors":[{errors}],"permission_denials":[{{"tool_input":{{"command":{denied}}}}}]}}"#
            )
        };
        let mut why = |errors: &[&str]| turn(fails(errors)).1.unwrap();
        assert_eq!(why(&[&long, r#""too many""#]), "too many");
        assert_eq!(why(&[&long]), "error_max_turns");
        let fits = format!(r#""{}""#, "x".repeat(4000));
        assert_eq!(
            why(&[fits.as_str(); 1100]),
            "the answer is longer than 4194304 bytes"
        );
    }
}

// spec(ap acp across harnesses): | A file that a tool call changed, as a `diff` | Only from `Edit`, `Write`, and `NotebookEdit` | Only from `apply_patch` | Only from `write_file` and `edit_file` | Only from `edit` and `patch` |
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

// spec(ap acp across harnesses): | The options of a question it asks | `allow_once` and `reject_once`, and `allow_always` when Claude Code suggests a rule, unless it says not to offer one | `allow_once` and `reject_once`, and `allow_always` when Codex offers to remember the answer for the session, or suggests a rule | `allow_once` and `reject_once` | `allow_once` and `reject_once`, and `allow_always` when OpenCode offers to save a rule |
// spec(ap acp across harnesses): When a client answers a harness's question with `reject_once`, the harness refuses that one tool call, and the turn goes on, except with Antigravity or OpenCode, whose turn ends there.
// spec(ap acp): A harness's question that wants an answer other than yes or no is declined, because `ap` asks a client for a yes or a no and nothing else, unless the harness writes it as text in the turn.
// spec(ap acp across harnesses): Questions that `ap acp` declines because they want an answer other than yes or no include those of Claude Code's `AskUserQuestion` tool and Codex's `request_user_input` tool, and an MCP server's form with fields to fill in, or a link it asks you to open.
// spec(Messages): A harness's question that nests more than 64 arrays and objects deep once its adapter has translated it is answered as no.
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
            vec![AllowOnce, AllowAlways, RejectOnce],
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
            "deny",
            "error"
        ]
    );
    // A question or an answer too deep to write is a deny that says why.
    for id in ["r11", "r12"] {
        let deep = (to_claude("questions").into_iter())
            .find(|line| text(path(line, &["response", "request_id"])) == Some(id))
            .unwrap();
        assert_eq!(
            text(path(&deep, &["response", "response", "message"])),
            Some("ap couldn't pass this question or its answer on, so it refused this tool call")
        );
    }
    // The turn goes on after the refusal, to its end.
    assert_eq!(answers(&sent), [Ok(StopReason::EndTurn)]);
}

// spec(ap acp across harnesses): | A turn's stop reason | `end_turn`, `max_tokens`, `refusal`, or `cancelled` | `end_turn` or `cancelled` | `end_turn` or `cancelled` | `end_turn`, `refusal`, or `cancelled` |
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
            Err("Not logged in · Please run /login".to_string()),
        ]
    );
    assert_eq!(interrupts(&to_claude("stops")).len(), 1);
}

// spec(ap acp across harnesses): | A plan, as `plan` | From `TodoWrite`, `TaskCreate`, and `TaskUpdate`, which Claude Code gives only some models | From `update_plan`, which Codex gives a model only when a setting turns it on | Nothing. Its `update_steps` tool comes as a tool call | Nothing |
// spec(ap acp across harnesses): Each entry of a plan has the `priority` `medium`, because no harness gives one.
#[test]
fn todo_write_task_create_and_task_update_make_a_plan() {
    let sent = golden("plans");
    let plans: Vec<Vec<PlanEntry>> = (updates(&sent).into_iter())
        .filter_map(|update| match update {
            SessionUpdate::Plan(entries) => Some(entries),
            SessionUpdate::UsageUpdate(_) => None,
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
// spec(ap acp under Claude Code): A prompt that Claude Code gets during a turn waits for that turn to end, so each `session/prompt` answers for its own turn.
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

// spec(ap acp under Claude Code): Claude Code starts turns of its own, such as when a command that it left in the background ends.
// spec(ap acp under Claude Code): Such a turn answers no `session/prompt`, except one that Claude Code lets join it, which ends with it.
// spec(ap acp under Claude Code): A `session/cancel` for a prompt that waits behind such a turn stops both.
#[test]
fn a_turn_of_claude_codes_own_answers_no_prompt_unless_one_joins_it() {
    let sent = golden("own_turns");
    assert_eq!(
        answers(&sent),
        [
            Ok(StopReason::Cancelled),
            Ok(StopReason::EndTurn),
            Ok(StopReason::MaxTokens),
            Ok(StopReason::EndTurn),
            Ok(StopReason::Cancelled),
            Ok(StopReason::Refusal),
            Ok(StopReason::Cancelled),
            Err("The session failed".to_string()),
            Err("API Error: 529 Overloaded".to_string()),
            Ok(StopReason::Cancelled),
        ]
    );
}

// The session has one turn of Claude Code's own that is cancelled with no
// prompt open, and one that is cancelled with a prompt behind it. Its other
// cancels come while no turn runs, or after one that stopped the turn.
// spec(ap acp under Claude Code): A `session/cancel` stops such a turn when no `session/prompt` is open, too.
// spec(ap acp under Claude Code): While Claude Code runs no turn and no `session/prompt` is open, a `session/cancel` stops nothing, neither the agents that Claude Code left in the background nor the next `session/prompt`.
#[test]
fn a_cancel_with_no_prompt_open_stops_only_a_turn_of_claude_codes_own() {
    assert_eq!(
        answers(&golden("own_turn_cancels")),
        [
            Ok(StopReason::EndTurn),
            Ok(StopReason::EndTurn),
            Ok(StopReason::Cancelled),
        ]
    );
    assert_eq!(interrupts(&to_claude("own_turn_cancels")).len(), 2);
}

// A cancel interrupts a prompt's turn, one of Claude Code's own, and one that a
// prompt waits behind.
// spec(ap acp under Claude Code): A `session/cancel` that stops a turn leaves running the agents that Claude Code left in the background, except with a version that can't spare them, such as 2.1.217.
#[test]
fn each_cancel_asks_claude_code_to_spare_the_agents_in_the_background() {
    for name in ["turns", "stops", "own_turns", "own_turn_cancels"] {
        golden(name);
        let sent = to_claude(name);
        let interrupts = interrupts(&sent);
        assert!(!interrupts.is_empty(), "{name}");
        for interrupt in interrupts {
            let spares = path(interrupt, &["request", "spare_background_tasks"]);
            assert_eq!(spares, Some(&Value::Bool(true)), "{name}: {interrupt:?}");
        }
    }
}

// spec(ap acp under Claude Code): A run's cost includes such a turn, even when no `session/prompt` follows it.
#[test]
fn the_cost_of_a_turn_of_claude_codes_own_reaches_the_host() {
    let costs: Vec<f64> = (updates(&golden("own_turns")).into_iter())
        .filter_map(|update| match update {
            SessionUpdate::UsageUpdate(usage) => usage.cost.map(|cost| cost.amount),
            _ => None,
        })
        .collect();
    assert_eq!(
        costs,
        [
            0.01, 0.02, 0.03, 0.04, 0.04, 0.05, 0.06, 0.07, 0.08, 0.09, 0.12
        ]
    );
}

/// Claude Code 2.1.190 doesn't say when it starts a prompt, not even one
/// that joined a turn of its own, so its `result` answers the prompt that
/// waits, which might get no other. It says that it dropped a prompt only
/// when it answers the request to withdraw it.
// spec(ap acp under Claude Code): With a version of Claude Code that doesn't say when it starts a prompt, such as 2.1.190, the end of such a turn answers the `session/prompt` that waits.
#[test]
fn a_version_that_reports_no_prompt_answers_the_one_that_waits() {
    let (mut driver, _) = Claude::new();
    let prompt = br#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":"hi"}]}}"#;
    let says = |driver: &mut Claude, line: &str| {
        let sent = driver.harness_output(format!("{line}\n").as_bytes());
        answers(&host_messages(sent))
    };
    driver.host_message(prompt);
    let result = r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","origin":{"kind":"task-notification"}}"#;
    assert_eq!(says(&mut driver, result), [Ok(StopReason::EndTurn)]);

    driver.host_message(prompt);
    driver
        .host_message(br#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}"#);
    let withdrew = r#"{"type":"control_response","response":{"subtype":"success","request_id":"00000000-0000-4000-8000-000000000002","response":{"cancelled":true}}}"#;
    assert_eq!(says(&mut driver, withdrew), [Ok(StopReason::Cancelled)]);
}

// spec(AGENT across harnesses): | `claude` | The `model` of the first `system/init` event that `stream-json` writes, which comes as the session's first turn starts |
#[test]
fn the_first_system_init_event_reports_the_model_once() {
    let sent = golden("model");
    assert_eq!(models("model"), ["claude-opus-5-5"]);
    assert_eq!(
        answers(&sent),
        [Ok(StopReason::EndTurn), Ok(StopReason::EndTurn)]
    );

    // If the first system/init has no string model, a later system/init still
    // reports nothing.
    let (mut driver, _) = Claude::new();
    assert_eq!(
        driver.harness_output(br#"{"type":"system","subtype":"init","model":null}"#),
        []
    );
    assert_eq!(driver.harness_output(b"\n"), []);
    assert_eq!(
        driver.harness_output(br#"{"type":"system","subtype":"init","model":"claude-sonnet-5-5"}"#),
        []
    );
    assert_eq!(driver.harness_output(b"\n"), []);

    // Ending the host's input before the first system/init still lets the
    // model report through.
    let (mut driver, _) = Claude::new();
    assert_eq!(driver.host_ended(), [Out::End]);
    assert_eq!(
        driver.harness_output(
            b"{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"claude-opus-5-5\"}\n"
        ),
        [Out::Model("claude-opus-5-5".to_owned())]
    );
}

fn host_messages(sent: Vec<Out>) -> Vec<Message> {
    sent.into_iter()
        .filter_map(|out| match out {
            Out::Host(bytes) => Some(acp::read(&bytes).unwrap()),
            _ => None,
        })
        .collect()
}

fn prompt_meta(messages: &[Message]) -> Vec<(StopReason, acp::TranscriptMeta)> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Response {
                result: Ok(result), ..
            } => {
                let (acp::Answer::Prompt { stop_reason }, meta) =
                    acp::Answer::read_with_meta(acp::Method::Prompt, result).unwrap()
                else {
                    panic!("{result:?}");
                };
                Some((stop_reason, meta))
            }
            _ => None,
        })
        .collect()
}

// spec(ap trace): `ap/usage` holds the turn's tokens, added up over each request that the harness made to its model for the turn.
// spec(ap trace): `ap/model` is absent where the harness reported no model, and `ap/usage` where it reported no tokens.
// spec(ap trace): | `inputTokens` | The tokens that the model read, with those that it read from its cache or wrote to it |
// spec(ap trace): | `cachedReadTokens` | Those of `inputTokens` that the model read from its cache |
// spec(ap trace): | `cachedWriteTokens` | Those of `inputTokens` that the model wrote to its cache |
// spec(ap trace): | `outputTokens` | The tokens that the model wrote, with its reasoning |
// spec(ap trace): | `thoughtTokens` | Those of `outputTokens` that were its reasoning |
// spec(ap trace): A run's cost is the `cost` of the last `usage_update` in its transcript that has one, in the unit that the harness gave, such as `USD` or `credits`.
#[test]
fn a_turn_s_answer_has_the_tokens_of_its_result_and_its_update_the_cost() {
    let (mut driver, _) = Claude::new();
    driver.harness_output(
        b"{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"claude-opus-5-5\"}\n",
    );
    let mut id = 0;
    let mut turn = |cancelled: bool, lines: &[&str]| {
        id += 1;
        let prompt = format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"session/prompt","params":{{"sessionId":"s","prompt":[{{"type":"text","text":"hi"}}]}}}}"#
        );
        driver.host_message(prompt.as_bytes());
        if cancelled {
            driver.host_message(
                br#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}"#,
            );
        }
        let sent = host_messages(driver.harness_output((lines.join("\n") + "\n").as_bytes()));
        let context: Vec<_> = updates(&sent)
            .into_iter()
            .filter_map(|update| match update {
                SessionUpdate::UsageUpdate(usage) => Some((usage.used, usage.size, usage.cost)),
                _ => None,
            })
            .collect();
        let [(_, meta)] = &prompt_meta(&sent)[..] else {
            panic!("{sent:?}");
        };
        (context, meta.usage)
    };
    let tokens = |input, read, write, output, thought| {
        Some(acp::TurnUsage {
            input_tokens: Some(input),
            cached_read_tokens: read,
            cached_write_tokens: write,
            output_tokens: Some(output),
            thought_tokens: thought,
        })
    };
    let usd = |amount| {
        Some(acp::Cost {
            amount,
            currency: "USD".to_owned(),
        })
    };

    // Claude Code writes an `assistant` line as each block ends, before the
    // API says what the answer took, so a line's `output_tokens` is only the
    // count that the answer opened with. The `result` has the turn's own,
    // over both requests and without the subagent's.
    let (context, usage) = turn(
        false,
        &[
            r#"{"type":"assistant","request_id":"req_1","message":{"id":"msg_1","model":"claude-opus-5-5","content":[{"type":"text","text":"a"}],"usage":{"input_tokens":10,"cache_read_input_tokens":100,"cache_creation_input_tokens":20,"output_tokens":3}},"parent_tool_use_id":null}"#,
            r#"{"type":"assistant","request_id":"req_1","message":{"id":"msg_1","model":"claude-opus-5-5","content":[{"type":"tool_use","id":"t1","name":"Agent","input":{}}],"usage":{"input_tokens":10,"cache_read_input_tokens":100,"cache_creation_input_tokens":20,"output_tokens":3}},"parent_tool_use_id":null}"#,
            r#"{"type":"assistant","request_id":"req_2","message":{"id":"msg_2","model":"claude-opus-5-5","content":[{"type":"text","text":"sub"}],"usage":{"input_tokens":999,"output_tokens":3}},"parent_tool_use_id":"t1"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]},"parent_tool_use_id":null}"#,
            r#"{"type":"assistant","request_id":"req_3","message":{"id":"msg_3","model":"claude-opus-5-5","content":[{"type":"text","text":"b"}],"usage":{"input_tokens":15,"cache_read_input_tokens":120,"cache_creation_input_tokens":0,"output_tokens":3}},"parent_tool_use_id":null}"#,
            r#"{"type":"assistant","message":{"id":"msg_4","model":"<synthetic>","content":[{"type":"text","text":"warn"}],"usage":{"input_tokens":0,"output_tokens":0}},"parent_tool_use_id":null}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","terminal_reason":"completed","total_cost_usd":0.12,"usage":{"input_tokens":25,"cache_read_input_tokens":220,"cache_creation_input_tokens":20,"output_tokens":1100,"output_tokens_details":{"thinking_tokens":14}},"modelUsage":{"claude-haiku-5-5":{"contextWindow":100000},"claude-opus-5-5":{"contextWindow":200000}}}"#,
        ],
    );
    assert_eq!(context, [(135, 200_000, usd(0.12))]);
    assert_eq!(usage, tokens(265, Some(220), Some(20), 1100, Some(14)));
    assert_eq!(usage.unwrap().total_tokens(), Some(1365));

    // The cost is the session's so far. Claude Code writes 0 for a part that
    // the model left out, so a part of 0 is absent.
    let (context, usage) = turn(
        false,
        &[
            r#"{"type":"assistant","request_id":"req_4","message":{"id":"msg_5","model":"claude-opus-5-5","content":[{"type":"text","text":"c"}],"usage":{"input_tokens":15,"output_tokens":1}},"parent_tool_use_id":null}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","terminal_reason":"completed","total_cost_usd":0.25,"usage":{"input_tokens":15,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":4,"output_tokens_details":{"thinking_tokens":0}},"modelUsage":{"claude-opus-5-5":{"contextWindow":200000}}}"#,
        ],
    );
    assert_eq!(context, [(15, 200_000, usd(0.25))]);
    assert_eq!(usage, tokens(15, None, None, 4, None));

    // A cancel while a tool runs leaves every answer counted. One that cuts
    // an answer short leaves that answer out of the `result`, whose counts
    // are then only a part of the turn's.
    let (_, usage) = turn(
        true,
        &[
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"stop_reason":"tool_use","terminal_reason":"aborted_tools","usage":{"input_tokens":10,"output_tokens":500}}"#,
        ],
    );
    assert_eq!(usage, tokens(10, None, None, 500, None));
    let (_, usage) = turn(
        true,
        &[
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"stop_reason":null,"terminal_reason":"aborted_streaming","usage":{"input_tokens":10,"output_tokens":500}}"#,
        ],
    );
    assert_eq!(usage, None);

    // A turn that asked the model nothing has counts of 0, and here no cost.
    let (context, usage) = turn(
        false,
        &[
            r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":null,"usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0,"output_tokens_details":{"thinking_tokens":0}}}"#,
        ],
    );
    assert_eq!(context, []);
    assert_eq!(usage, None);
}
