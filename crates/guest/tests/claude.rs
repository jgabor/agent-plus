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
use driven::{answers, path, text, updates};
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

/// The models that the driver reported in `golden/claude/<name>.txt`.
fn models(name: &str) -> Vec<String> {
    let golden = fs::read_to_string(driven::file("claude", name)).unwrap();
    golden
        .lines()
        .filter_map(|line| line.strip_prefix("  model: "))
        .map(str::to_owned)
        .collect()
}

// spec(ap acp): In a session (see [Sessions](#sessions)), the adapter drives its harness through the harness's own structured mode, and translates what the harness writes into ACP's messages, unless the harness speaks ACP itself.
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

// spec(ap acp across harnesses): | A file that a tool call changed, as a `diff` | Only from `Edit`, `Write`, and `NotebookEdit` | Only from `apply_patch` | Only from `write_file` and `edit_file` | Only from `edit` and `patch` |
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

// spec(ap acp across harnesses): | The options of a question it asks | `allow_once` and `reject_once`, and `allow_always` when Claude Code suggests a rule, unless it says not to offer one | `allow_once` and `reject_once`, and `allow_always` when Codex offers to remember the answer for the session, or suggests a rule | `allow_once` and `reject_once` | `allow_once` and `reject_once`, and `allow_always` when OpenCode offers to save a rule |
// spec(ap acp): When a client answers a harness's question with `reject_once`, the harness refuses that one tool call, and the turn goes on, except with Antigravity or OpenCode, whose turn ends there.
// spec(ap acp): A harness's question that wants an answer other than yes or no is declined, because `ap` asks a client for a yes or a no and nothing else, unless the harness writes it as text in the turn.
// spec(ap acp across harnesses): Questions that `ap acp` declines because they want an answer other than yes or no include those of Claude Code's `AskUserQuestion` tool and Codex's `request_user_input` tool, and an MCP server's form with fields to fill in, or a link it asks you to open.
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
    let interrupts = (to_claude("stops").iter())
        .filter(|line| text(path(line, &["request", "subtype"])) == Some("interrupt"))
        .count();
    assert_eq!(interrupts, 1);
}

// spec(ap acp across harnesses): | A plan, as `plan` | From `TodoWrite`, `TaskCreate`, and `TaskUpdate`, which Claude Code gives only some models | From `update_plan`, which Codex gives a model only when a setting turns it on | Nothing. Its `update_steps` tool comes as a tool call | Nothing |
// spec(ap acp): Each entry of a plan has the `priority` `medium`, because no harness gives one.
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
    let mut driver = Claude::new();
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
    let mut driver = Claude::new();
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
fn claude_accumulates_turn_usage_and_emits_cost_usage_update() {
    let mut driver = Claude::new();
    let prompt = |id: i64| {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"session/prompt","params":{{"sessionId":"s","prompt":[{{"type":"text","text":"hi"}}]}}}}"#
        )
    };
    driver.harness_output(
        b"{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"claude-opus-5-5\"}\n",
    );

    // Turn 1: two requests (the first split across two assistant blocks with
    // the same message.id, counted once; a subagent assistant and a synthetic
    // assistant both ignored), plus cumulative total_cost_usd and contextWindow.
    driver.host_message(prompt(1).as_bytes());
    let turn1 = concat!(
        r#"{"type":"assistant","request_id":"req_1","message":{"id":"msg_1","model":"claude-opus-5-5","content":[{"type":"thinking","thinking":"hmm"}],"usage":{"input_tokens":10,"cache_read_input_tokens":40,"cache_creation_input_tokens":20,"output_tokens":5,"output_tokens_details":{"thinking_tokens":3}}},"parent_tool_use_id":null}"#,
        "\n",
        r#"{"type":"assistant","request_id":"req_1","message":{"id":"msg_1","model":"claude-opus-5-5","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}],"usage":{"input_tokens":10,"cache_read_input_tokens":40,"cache_creation_input_tokens":20,"output_tokens":12,"output_tokens_details":{"thinking_tokens":3}}},"parent_tool_use_id":null}"#,
        "\n",
        r#"{"type":"assistant","request_id":"req_sub","message":{"id":"msg_sub","model":"claude-opus-5-5","content":[{"type":"text","text":"sub"}],"usage":{"input_tokens":999,"output_tokens":999}},"parent_tool_use_id":"t1"}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]},"parent_tool_use_id":null}"#,
        "\n",
        r#"{"type":"assistant","message":{"id":"msg_1","model":"claude-opus-5-5","content":[{"type":"text","text":"done"}],"usage":{"input_tokens":30,"cache_read_input_tokens":10,"cache_creation_input_tokens":0,"output_tokens":8,"output_tokens_details":{"thinking_tokens":0}}},"parent_tool_use_id":null}"#,
        "\n",
        r#"{"type":"assistant","message":{"id":"msg_syn","model":"<synthetic>","content":[{"type":"text","text":"warn"}],"usage":{"input_tokens":0,"output_tokens":0}},"parent_tool_use_id":null}"#,
        "\n",
        r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","total_cost_usd":0.12,"modelUsage":{"claude-opus-5-5":{"contextWindow":200000}}}"#,
        "\n",
    );
    let sent = host_messages(driver.harness_output(turn1.as_bytes()));
    let usage_updates: Vec<_> = updates(&sent)
        .into_iter()
        .filter_map(|u| match u {
            SessionUpdate::UsageUpdate(usage) => Some(usage),
            _ => None,
        })
        .collect();
    assert_eq!(
        usage_updates,
        [acp::UsageUpdate {
            used: 40,
            size: 200_000,
            cost: Some(acp::Cost {
                amount: 0.12,
                currency: "USD".to_owned(),
            }),
        }]
    );
    let [(stop, meta)] = &prompt_meta(&sent)[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(*stop, StopReason::EndTurn);
    let usage = meta.usage.expect("turn 1 ap/usage");
    assert_eq!(
        usage,
        acp::TurnUsage {
            input_tokens: Some(110),
            cached_read_tokens: Some(50),
            cached_write_tokens: Some(20),
            output_tokens: Some(20),
            thought_tokens: Some(3),
        }
    );
    assert_eq!(usage.total_tokens(), Some(130));

    // Turn 2: zero/absent cache and thinking counts are omitted, and cumulative
    // cost updates to the new total.
    driver.host_message(prompt(2).as_bytes());
    let turn2 = concat!(
        r#"{"type":"assistant","message":{"id":"msg_2","model":"claude-opus-5-5","content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":15,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":4}},"parent_tool_use_id":null}"#,
        "\n",
        r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","total_cost_usd":0.25,"modelUsage":{"claude-opus-5-5":{"contextWindow":200000}}}"#,
        "\n",
    );
    let sent = host_messages(driver.harness_output(turn2.as_bytes()));
    let usage_updates: Vec<_> = updates(&sent)
        .into_iter()
        .filter_map(|u| match u {
            SessionUpdate::UsageUpdate(usage) => Some(usage),
            _ => None,
        })
        .collect();
    assert_eq!(
        usage_updates,
        [acp::UsageUpdate {
            used: 15,
            size: 200_000,
            cost: Some(acp::Cost {
                amount: 0.25,
                currency: "USD".to_owned(),
            }),
        }]
    );
    let [(_, meta)] = &prompt_meta(&sent)[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(
        meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(15),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(4),
            thought_tokens: None,
        })
    );

    // Turn 3: no assistant usage, falls back to result.usage; no cost reported.
    driver.host_message(prompt(3).as_bytes());
    let turn3 = concat!(
        r#"{"type":"assistant","message":{"id":"msg_3","model":"claude-opus-5-5","content":[{"type":"text","text":"hi"}]},"parent_tool_use_id":null}"#,
        "\n",
        r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","usage":{"input_tokens":7,"cache_read_input_tokens":3,"output_tokens":2}}"#,
        "\n",
    );
    let sent = host_messages(driver.harness_output(turn3.as_bytes()));
    assert!(
        !updates(&sent)
            .iter()
            .any(|u| matches!(u, SessionUpdate::UsageUpdate(_))),
        "{sent:?}"
    );
    let [(_, meta)] = &prompt_meta(&sent)[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(
        meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(10),
            cached_read_tokens: Some(3),
            cached_write_tokens: None,
            output_tokens: Some(2),
            thought_tokens: None,
        })
    );

    // Turn 4: no tokens reported -> ap/usage is absent.
    driver.host_message(prompt(4).as_bytes());
    let turn4 = r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn"}"#
        .to_owned() + "\n";
    let sent = host_messages(driver.harness_output(turn4.as_bytes()));
    let [(_, meta)] = &prompt_meta(&sent)[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(meta.usage, None);

    // Turn 5: two requests where the second omits `usage` and `result` has no
    // `usage` -> ap/usage is absent rather than a partial sum of request 1.
    driver.host_message(prompt(5).as_bytes());
    let turn5 = concat!(
        r#"{"type":"assistant","request_id":"r5a","message":{"id":"m5a","model":"claude-opus-5-5","content":[{"type":"tool_use","id":"t5","name":"Bash","input":{"command":"true"}}],"usage":{"input_tokens":10,"output_tokens":5}},"parent_tool_use_id":null}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t5","content":"ok"}]},"parent_tool_use_id":null}"#,
        "\n",
        r#"{"type":"assistant","request_id":"r5b","message":{"id":"m5b","model":"claude-opus-5-5","content":[{"type":"text","text":"done"}]},"parent_tool_use_id":null}"#,
        "\n",
        r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn"}"#,
        "\n",
    );
    let sent = host_messages(driver.harness_output(turn5.as_bytes()));
    let [(_, meta)] = &prompt_meta(&sent)[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(meta.usage, None);
}
