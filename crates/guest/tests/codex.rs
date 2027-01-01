//! Codex's driver, against the golden files in `golden/codex/`, as
//! [`driven`] plays them. A line that Codex's app server wrote starts with
//! `codex> `. Codex's lines have the shapes that `codex app-server` 0.171.0
//! writes, less a few fields that the driver doesn't read.
//!
//! Its tests read `crates/guest/tests/golden/codex/`.

mod driven;

use acp::{
    Content, Message, OptionKind, PlanEntry, PlanStatus, Priority, Request, SessionUpdate,
    StopReason, ToolContent, ToolKind, ToolStatus, Value,
};
use driven::{answers, calls, commands, path, text, updates};
use guest::codex::SHOWN;
use guest::protocol::Driver;
use guest::session::{self, Drive, Out};

fn golden(name: &str) -> Vec<Message> {
    driven::golden("codex", name)
}

/// What the driver sent Codex in `golden/codex/<name>.txt`, as JSON.
fn to_codex(name: &str) -> Vec<Value> {
    driven::to_harness("codex", name)
}

/// The methods of what the driver sent Codex, or `answer` for an answer.
fn methods(sent: &[Value]) -> Vec<&str> {
    (sent.iter())
        .map(|line| text(line.get("method")).unwrap_or("answer"))
        .collect()
}

// spec(ap acp across harnesses): | The harness's commands, as `available_commands_update` | Its commands and skills, without those that it marks as only for a terminal | Its enabled skills. Its app server lists no slash commands, and gives one such as `/compact` to the model as text | The commands that it lists | The commands that it lists |
// spec(ap acp across harnesses): The commands of Claude Code and Codex also reach the client without a prompt, and the whole list comes again each time that it changes.
// spec(ap acp across harnesses): A prompt to Codex that starts with `/` and the name of a listed skill, alone or before whitespace, gives Codex that skill beside the prompt's text.
#[test]
fn the_host_gets_codexs_skills_as_commands_and_a_prompt_runs_one() {
    let sent = golden("commands");
    assert_eq!(
        commands(&sent),
        [vec!["deploy", "skill-creator"], vec!["deploy"]]
    );
    let skills: Vec<_> = (to_codex("commands").iter())
        .filter(|sent| text(sent.get("method")) == Some("turn/start"))
        .map(|sent| {
            let input = path(sent, &["params", "input"]).and_then(Value::as_array);
            let skill = input.unwrap().last().unwrap();
            text(skill.get("path")).map(str::to_owned)
        })
        .collect();
    let deploy = "/work/.agents/skills/deploy/SKILL.md".to_owned();
    let deploy = || Some(deploy.clone());
    assert_eq!(skills, [deploy(), None, deploy(), None, deploy()]);
    assert_eq!(answers(&sent), vec![Ok(StopReason::EndTurn); 5]);
}

// spec(ap acp across harnesses): | The model's reasoning, as `agent_thought_chunk` | A summary of it, which the adapter asks for with `--thinking-display summarized` | A summary of it | A summary of it | What the model's provider sends of it |
// spec(ap acp under Codex): Codex reports a call that starts a subagent as a tool call, and none of the subagent's own text, reasoning, or tool calls.
// spec(Run under Codex): In a session, where `codex app-server` takes no such flag, the session's driver turns on the same setting (`bypass_hook_trust`) as Codex's thread starts, so Codex runs such a hook without asking you to review it there too.
#[test]
fn the_agents_text_and_the_summary_of_its_reasoning_become_chunks() {
    let sent = golden("text");
    let chunks: Vec<(&str, String)> = (updates(&sent).into_iter())
        .map(|update| match update {
            SessionUpdate::AgentMessage(Content::Text(said)) => ("message", said),
            SessionUpdate::AgentThought(Content::Text(said)) => ("thought", said),
            other => panic!("{other:?}"),
        })
        .collect();
    let chunk = |kind, said: &str| (kind, said.to_string());
    assert_eq!(
        chunks,
        [
            chunk("thought", "The notes "),
            chunk("thought", "are short."),
            chunk("thought", "\n\n"),
            chunk("thought", "They want it shipped."),
            chunk("message", "They say "),
            chunk("message", "to ship it."),
            chunk("thought", "Nothing else."),
            chunk("message", "I shipped it."),
        ]
    );
    assert_eq!(answers(&sent), [Ok(StopReason::EndTurn)]);
    let sent = to_codex("text");
    assert_eq!(
        methods(&sent),
        [
            "initialize",
            "initialized",
            "thread/start",
            "skills/list",
            "turn/start"
        ]
    );
    let start = &sent[2];
    assert_eq!(text(path(start, &["params", "cwd"])), Some("/work"));
    assert_eq!(
        path(start, &["params", "config", "bypass_hook_trust"]),
        Some(&Value::Bool(true))
    );
    let input = path(&sent[4], &["params", "input"]).and_then(Value::as_array);
    let input: Vec<_> = (input.unwrap().iter())
        .map(|block| (text(block.get("type")), text(block.get("text"))))
        .collect();
    assert_eq!(
        input,
        [
            (Some("text"), Some("Read the notes")),
            (Some("text"), Some("/work/notes.md")),
            (
                Some("text"),
                Some("<context ref=\"/work/todo.txt\">\nship it\n</context>")
            ),
        ]
    );
}

// spec(ap acp): Each harness reports the agent's text, a tool call's start, and its result.
// spec(ap acp across harnesses): | A tool call's output while it runs | Nothing, until the call ends | A command's output, and an MCP server's progress messages | Nothing, until the call ends | Nothing, until the call ends |
// spec(ap acp under Codex): Codex reports a call that starts a subagent as a tool call, and none of the subagent's own text, reasoning, or tool calls.
#[test]
fn a_tool_call_is_reported_when_it_starts_while_it_runs_and_when_it_ends() {
    let sent = golden("tools");
    let said = |content: &[ToolContent]| match content {
        [] => String::new(),
        [ToolContent::Content(Content::Text(said))] => format!(" {said:?}"),
        other => panic!("{other:?}"),
    };
    let calls: Vec<String> = (updates(&sent).into_iter())
        .filter_map(|update| match update {
            SessionUpdate::ToolCall(call) => Some(format!(
                "start {} {} {} {}{}",
                call.id,
                call.status.name(),
                call.kind.name(),
                call.title,
                said(&call.content),
            )),
            SessionUpdate::ToolCallUpdate(call) => Some(format!(
                "{} {}{}",
                call.status.unwrap().name(),
                call.id,
                said(&call.content.unwrap()),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        [
            "start call_1 pending execute printf 'a\\n'; sleep 1; printf 'b\\n'",
            "in_progress call_1 \"a\\n\"",
            "in_progress call_1 \"a\\nb\\n\"",
            "completed call_1 \"a\\nb\\n\"",
            "start call_2 pending read cat notes.md",
            "completed call_2 \"ship it\\n\"",
            "start call_3 pending search ls /nowhere",
            "failed call_3 \"ls: cannot access '/nowhere': No such file or directory\\n\"",
            "start call_4 pending execute echo one > one.txt; echo written",
            "in_progress call_4 \"written\\n\"",
            "completed call_4 \"written\\n\"",
            "start call_5 pending other notes.find",
            "in_progress call_5 \"Searching 3 files\"",
            "completed call_5 \"notes.md:1: TODO ship it\"",
            "start call_6 pending other notes.find",
            "failed call_6 \"notes isn't running\"",
            "start ws_1 pending fetch Search the web",
            "completed ws_1",
            "start call_7 pending other lookup",
            "completed call_7 \"42\"",
            "start call_8 pending other spawnAgent",
            "completed call_8",
            "start iv_1 completed read View /work/chart.png",
        ]
    );
    let searched = updates(&sent).into_iter().find_map(|update| match update {
        SessionUpdate::ToolCallUpdate(call) if call.id == "ws_1" => call.title,
        _ => None,
    });
    assert_eq!(
        searched.as_deref(),
        Some("Search the web for ship it checklist")
    );
    assert_eq!(answers(&sent), [Ok(StopReason::EndTurn)]);
}

// spec(ap acp under Codex): Codex reports a call that starts a subagent as a tool call, and none of the subagent's own text, reasoning, or tool calls.
// spec(ap acp under Codex): A call that messages or interrupts a subagent of Codex's is a tool call in a session too.
#[test]
fn a_call_of_codex_s_newer_tools_for_subagents_is_a_tool_call() {
    let sent = golden("subagents");
    let calls: Vec<(String, String)> = (updates(&sent).into_iter())
        .filter_map(|update| match update {
            SessionUpdate::ToolCall(call) => Some((call.id, call.title)),
            _ => None,
        })
        .collect();
    let call = |id: &str, title: &str| (id.to_string(), title.to_string());
    assert_eq!(
        calls,
        [
            call("call_spawn_agent_0", "spawnAgent"),
            call("call_send_message_2", "sendMessage"),
            call("call_wait_agent_3", "wait"),
            call("call_spawn_agent_4", "spawnAgent"),
            call("call_interrupt_agent_5", "interruptAgent"),
        ]
    );
    assert_eq!(answers(&sent), [Ok(StopReason::EndTurn)]);
}

/// A command that writes more than [`SHOWN`] bytes shows the last of them,
/// cut where a character starts, and its result is what Codex kept.
// spec(ap acp under Codex): While a Codex command runs, its tool call shows at most the last 4 KiB of what the command has written so far, cut where a character starts.
#[test]
fn a_running_command_shows_the_end_of_what_it_wrote() {
    assert_eq!(SHOWN, 4096);
    let (mut driver, _) = session::start(Driver::Codex, "/work");
    let lines = [
        r#"{"id":0,"result":{}}"#,
        r#"{"id":1,"result":{"thread":{"id":"t"}}}"#,
        r#"{"id":2,"result":{"turn":{"id":"u"}}}"#,
        r#"{"method":"item/started","params":{"threadId":"t","turnId":"u","item":{"type":"commandExecution","id":"c","command":"yes","cwd":"/work","status":"inProgress","commandActions":[]}}}"#,
    ];
    let prompt = r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":"Go"}]}}"#;
    driver.host_message(prompt.as_bytes());
    for line in lines {
        driver.harness_output(format!("{line}\n").as_bytes());
    }
    let mut delta = |delta: &str| {
        let line = format!(
            r#"{{"method":"item/commandExecution/outputDelta","params":{{"threadId":"t","turnId":"u","itemId":"c","delta":"{delta}"}}}}"#
        );
        let sent = driver.harness_output(format!("{line}\n").as_bytes());
        let [Out::Host(message)] = &sent[..] else {
            panic!("{sent:?}");
        };
        let shown = match acp::read(message).unwrap() {
            Message::Notification(acp::Notification::Update {
                update: SessionUpdate::ToolCallUpdate(call),
                ..
            }) => call.content.unwrap(),
            other => panic!("{other:?}"),
        };
        match &shown[..] {
            [ToolContent::Content(Content::Text(shown))] => shown.clone(),
            other => panic!("{other:?}"),
        }
    };
    let start = "é".repeat(SHOWN / 2 - 1);
    assert_eq!(delta(&start), start);
    let shown = delta("abc");
    assert_eq!(shown.len(), SHOWN - 1, "a character isn't cut in two");
    assert!(shown.ends_with("éabc"));
}

// spec(ap acp across harnesses): | A file that a tool call changed, as a `diff` | Only from `Edit`, `Write`, and `NotebookEdit` | Only from `apply_patch` | Only from `write_file` and `edit_file` | Only from `edit` and `patch` |
#[test]
fn apply_patch_gives_a_diff_of_each_file_it_changes() {
    let sent = golden("diffs");
    let diff = |path: &str, old: Option<&str>, new: &str| ToolContent::Diff {
        path: path.to_string(),
        old_text: old.map(str::to_string),
        new_text: new.to_string(),
    };
    let said = |text: &str| ToolContent::Content(Content::Text(text.to_string()));
    let ends: Vec<(String, ToolStatus, Vec<ToolContent>)> = (updates(&sent).into_iter())
        .filter_map(|update| match update {
            SessionUpdate::ToolCallUpdate(call) => {
                Some((call.id, call.status.unwrap(), call.content.unwrap()))
            }
            _ => None,
        })
        .collect();
    use ToolStatus::{Completed, Failed};
    assert_eq!(
        ends,
        [
            (
                "call_1".to_string(),
                Completed,
                vec![
                    diff("/work/new.txt", None, "hello\n"),
                    diff(
                        "/work/notes.md",
                        Some("ship it\nlater\n"),
                        "ship it today\nlater\n"
                    ),
                    diff("/work/notes.md", Some("context\nold\n"), "context\nnew\n"),
                ]
            ),
            (
                "call_2".to_string(),
                Completed,
                vec![
                    diff("/work/moved.md", Some("a\n"), "b\n"),
                    diff("/work/gone.txt", Some("bye\n"), ""),
                ]
            ),
            (
                "call_3".to_string(),
                Failed,
                vec![said("Failed to find expected lines in /work/notes.md")]
            ),
            ("call_4".to_string(), Failed, vec![]),
            ("call_5".to_string(), Completed, vec![said("")]),
        ]
    );
    // A patch's call holds its diffs from its start, and the command's none.
    let starts: Vec<(String, usize)> = (updates(&sent).into_iter())
        .filter_map(|update| match update {
            SessionUpdate::ToolCall(call) => Some((call.id, call.content.len())),
            _ => None,
        })
        .collect();
    let start = |id: &str, diffs| (id.to_string(), diffs);
    assert_eq!(
        starts,
        [
            start("call_1", 3),
            start("call_2", 2),
            start("call_3", 1),
            start("call_4", 1),
            start("call_5", 0)
        ]
    );
}

// spec(ap acp across harnesses): | The options of a question it asks | `allow_once` and `reject_once`, and `allow_always` when Claude Code suggests a rule, unless it says not to offer one | `allow_once` and `reject_once`, and `allow_always` when Codex offers to remember the answer for the session, or suggests a rule | `allow_once` and `reject_once` | `allow_once` and `reject_once`, and `allow_always` when OpenCode offers to save a rule |
// spec(ap acp across harnesses): When a client answers a harness's question with `reject_once`, the harness refuses that one tool call, and the turn goes on, except with Antigravity or OpenCode, whose turn ends there.
// spec(ap acp): A harness's question that wants an answer other than yes or no is declined, because `ap` asks a client for a yes or a no and nothing else, unless the harness writes it as text in the turn.
// spec(ap acp across harnesses): Questions that `ap acp` declines because they want an answer other than yes or no include those of Claude Code's `AskUserQuestion` tool and Codex's `request_user_input` tool, and an MCP server's form with fields to fill in, or a link it asks you to open.
// spec(ap acp under Codex): A question that the subagent asks still goes to the client.
// spec(ap acp under Codex): When Codex asks about a patch, and names a directory that it also asks to write in for the rest of the session, the question's `rawInput` holds that directory as `grantRoot`.
#[test]
fn each_answer_to_a_question_reaches_codex() {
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
    let always = || vec![AllowOnce, AllowAlways, RejectOnce];
    let once = || vec![AllowOnce, RejectOnce];
    assert_eq!(
        options,
        [
            always(),
            always(),
            always(),
            once(),
            always(),
            always(),
            always(),
            always(),
            once(),
            once(),
            once(),
            always()
        ]
    );
    let roots: Vec<Option<&str>> = (sent.iter())
        .filter_map(|message| match message {
            Message::Request {
                request: Request::RequestPermission(asked),
                ..
            } if asked.tool_call.kind == Some(ToolKind::Edit) => Some(&asked.tool_call),
            _ => None,
        })
        .map(|call| text(call.raw_input.as_ref()?.get("grantRoot")))
        .collect();
    assert_eq!(roots, [None, Some("/srv/data")]);
    let answers_to_codex: Vec<String> = (to_codex("questions").iter())
        .filter(|line| line.get("method").is_none())
        .map(|line| {
            let result = line.get("result");
            let decision = result.and_then(|result| result.get("decision"));
            let rule = decision.and_then(|decision| decision.get("acceptWithExecpolicyAmendment"));
            let scope = text(result.and_then(|result| result.get("scope")));
            let granted =
                path(line, &["result", "permissions"]).and_then(|granted| match granted {
                    Value::Object(members) => Some(members.len()),
                    _ => None,
                });
            match (text(decision), rule, scope, granted) {
                (Some(decision), _, _, _) => decision.to_string(),
                (_, Some(_), _, _) => "the rule".to_string(),
                (_, _, Some(scope), Some(granted)) => format!("{granted} for the {scope}"),
                _ => match text(path(line, &["error", "message"])) {
                    Some(error) => error.to_string(),
                    None => extensions::json::line(result.unwrap()).unwrap(),
                },
            }
        })
        .collect();
    assert_eq!(
        answers_to_codex,
        [
            "decline",
            "acceptForSession",
            "the rule",
            "accept",
            "acceptForSession",
            "1 for the turn",
            "1 for the session",
            "0 for the turn",
            "decline",
            "accept",
            "accept",
            "{\"answers\":{}}",
            "{\"action\":\"decline\",\"content\":null,\"_meta\":null}",
            "{\"action\":\"decline\",\"content\":null,\"_meta\":null}",
            "ap doesn't answer item/tool/call",
            "acceptForSession",
        ]
    );
    // The turn goes on after the refusal, to its end.
    assert_eq!(answers(&sent), [Ok(StopReason::EndTurn)]);
}

// spec(Messages): So is a question of Claude Code's or Codex's that nests that deep as the harness writes it.
// spec(ap acp across harnesses): The same goes for such a line that nests more than 64 arrays and objects deep.
// spec(ap acp across harnesses): Where the line in which Codex starts a tool call nests that deep, the call has no content and no input.
#[test]
fn a_question_of_codexs_that_nests_too_deep_is_declined_and_its_call_ends() {
    let sent = golden("deep");
    assert_eq!(
        calls(&sent),
        [
            ("call_1".to_owned(), ToolStatus::Pending, Some(0)),
            ("call_1".to_owned(), ToolStatus::Failed, None),
        ]
    );
    let input = (updates(&sent).into_iter()).find_map(|update| match update {
        SessionUpdate::ToolCall(call) => Some(call.raw_input),
        _ => None,
    });
    assert_eq!(input, Some(None));
    let asks = |message: &&Message| matches!(message, Message::Request { .. });
    assert_eq!(sent.iter().find(asks), None);
    let no: Vec<String> = (to_codex("deep").iter())
        .filter(|sent| sent.get("method").is_none())
        .map(|sent| extensions::json::line(sent).unwrap())
        .collect();
    assert_eq!(
        no,
        [
            r#"{"id":0,"result":{"action":"decline","content":null,"_meta":null}}"#,
            r#"{"id":1,"result":{"decision":"decline"}}"#,
            r#"{"id":2,"result":{"decision":"decline"}}"#,
            r#"{"id":3,"result":{"permissions":{},"scope":"turn"}}"#,
            r#"{"id":4,"result":{"answers":{}}}"#,
            r#"{"id":"five","error":{"code":-32601,"message":"ap doesn't answer item/tool/call"}}"#,
        ]
    );
    assert_eq!(answers(&sent), [Ok(StopReason::EndTurn)]);
}

// spec(ap acp across harnesses): Where the line in which Claude Code or Codex ends a tool call is longer than 4 MiB, `ap` sends only the call's status, so what the call already showed stays.
// spec(Messages): A longer question is answered as no, and a longer update is dropped.
// spec(Messages): Where a harness's update about a tool call is too long once its adapter has translated it, `ap` sends one with no content and no input in its place, if that fits.
#[test]
fn a_call_ends_when_codexs_line_that_ends_it_is_too_long() {
    let sent = golden("long");
    assert_eq!(
        calls(&sent),
        [
            ("call_1".to_owned(), ToolStatus::Pending, Some(0)),
            ("call_1".to_owned(), ToolStatus::InProgress, Some(1)),
            ("call_1".to_owned(), ToolStatus::Completed, None),
            ("call_2".to_owned(), ToolStatus::Pending, Some(0)),
            ("call_2".to_owned(), ToolStatus::Failed, None),
            ("call_3".to_owned(), ToolStatus::Pending, Some(0)),
            ("call_3".to_owned(), ToolStatus::Completed, None),
            ("call_6".to_owned(), ToolStatus::Pending, Some(0)),
            ("call_6".to_owned(), ToolStatus::Failed, None),
            ("call_4".to_owned(), ToolStatus::Pending, Some(0)),
            ("call_4".to_owned(), ToolStatus::Failed, None),
            ("call_7".to_owned(), ToolStatus::Pending, Some(0)),
            ("call_7".to_owned(), ToolStatus::Failed, Some(0)),
        ]
    );
    // Each question gets a no, whether it is too long or the patch that it
    // asks about is, and the host is asked nothing.
    let asks = |message: &&Message| matches!(message, Message::Request { .. });
    assert_eq!(sent.iter().find(asks), None);
    let no: Vec<String> = (to_codex("long").iter())
        .filter(|sent| sent.get("method").is_none())
        .map(|sent| extensions::json::line(sent).unwrap())
        .collect();
    assert_eq!(
        no,
        [
            r#"{"id":0,"result":{"decision":"decline"}}"#,
            r#"{"id":1,"result":{"decision":"decline"}}"#,
            r#"{"id":2,"result":{"decision":"decline"}}"#,
            r#"{"id":3,"result":{"permissions":{},"scope":"turn"}}"#,
            r#"{"id":4,"result":{"action":"decline","content":null,"_meta":null}}"#,
            r#"{"id":5,"result":{"answers":{}}}"#,
            r#"{"id":"six","error":{"code":-32601,"message":"ap doesn't answer item/tool/call"}}"#,
        ]
    );
    assert_eq!(answers(&sent), [Ok(StopReason::EndTurn)]);
}

/// A session in the middle of a turn, for messages too long for a golden
/// file.
fn in_a_turn() -> Box<dyn Drive> {
    let (mut driver, _) = session::start(Driver::Codex, "/work");
    driver.harness_output(b"{\"id\":0,\"result\":{}}\n");
    driver.harness_output(b"{\"id\":1,\"result\":{\"thread\":{\"id\":\"thr_1\"}}}\n");
    driver.host_message(br#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":"Go"}]}}"#);
    driver.harness_output(b"{\"id\":2,\"result\":{\"turn\":{\"id\":\"turn_1\"}}}\n");
    driver
}

/// Codex's `item/<event>` line for a patch of `path`, with `context` bytes of
/// context. A `diff` holds its context in both its old and its new text, so a
/// patch that fits in a message as Codex writes it can be too long as ACP.
fn patch(event: &str, id: &str, path: &str, context: usize) -> Vec<u8> {
    let context = "x".repeat(context);
    let status = match event {
        "started" => "inProgress",
        other => other,
    };
    let line = format!(
        r#"{{"method":"item/{event}","params":{{"threadId":"thr_1","turnId":"turn_1","item":{{"type":"fileChange","id":"{id}","changes":[{{"path":"{path}","kind":{{"type":"update","move_path":null}},"diff":"@@ -1,2 +1,2 @@\n {context}\n-old\n+new\n"}}],"status":"{status}"}}}}}}"#
    );
    assert!(line.len() < acp::MAX_MESSAGE);
    format!("{line}\n").into_bytes()
}

// spec(Messages): A longer question is answered as no, and a longer update is dropped.
#[test]
fn a_patch_whose_question_is_too_long_as_acp_is_declined() {
    let mut driver = in_a_turn();
    let mut ask = |id: usize, context: usize| {
        let call = format!("call_{id}");
        driver.harness_output(&patch("started", &call, "/work/notes.md", context));
        let asked = format!(
            r#"{{"method":"item/fileChange/requestApproval","id":{id},"params":{{"threadId":"thr_1","turnId":"turn_1","itemId":"{call}","reason":null,"grantRoot":"/srv"}}}}"#
        );
        driver.harness_output(format!("{asked}\n").as_bytes())
    };
    // One that fits is asked with its diff.
    let sent = ask(7, acp::MAX_MESSAGE / 4);
    let [Out::Host(asked)] = &sent[..] else {
        panic!("{} outputs", sent.len());
    };
    let Message::Request {
        request: Request::RequestPermission(asked),
        ..
    } = acp::read(asked).unwrap()
    else {
        panic!("not a question");
    };
    assert_eq!(asked.tool_call.content.unwrap().len(), 1);
    // One that doesn't fit is declined, and not asked without its diff.
    let sent = ask(8, acp::MAX_MESSAGE / 4 * 3);
    let declined = "{\"id\":8,\"result\":{\"decision\":\"decline\"}}\n";
    let sent: Vec<String> = (sent.into_iter())
        .map(|out| match out {
            Out::Harness(line) => String::from_utf8(line).unwrap(),
            Out::Host(message) => format!("to host: {}", String::from_utf8(message).unwrap()),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(sent, [declined]);
}

// spec(Messages): A longer question is answered as no, and a longer update is dropped.
// spec(Messages): Where a harness's update about a tool call is too long once its adapter has translated it, `ap` sends one with no content and no input in its place, if that fits.
#[test]
fn a_tool_call_too_long_as_acp_starts_and_ends_with_no_content_and_no_input() {
    let mut driver = in_a_turn();
    // Each update that a line of Codex's sends: whether it starts the call,
    // how many pieces of content it holds, and whether it holds an input.
    let mut seen = |line: &[u8]| -> Vec<(bool, usize, bool)> {
        let sent = driver
            .harness_output(line)
            .into_iter()
            .map(|out| match out {
                Out::Host(message) => acp::read(&message).unwrap(),
                other => panic!("{other:?}"),
            });
        let sent: Vec<Message> = sent.collect();
        (updates(&sent).into_iter())
            .map(|update| match update {
                SessionUpdate::ToolCall(call) => {
                    (true, call.content.len(), call.raw_input.is_some())
                }
                SessionUpdate::ToolCallUpdate(call) => {
                    assert_eq!(call.status, Some(ToolStatus::Completed));
                    (false, call.content.unwrap().len(), call.raw_input.is_some())
                }
                _ => panic!("not a tool call"),
            })
            .collect()
    };
    let (fits, long) = (acp::MAX_MESSAGE / 4, acp::MAX_MESSAGE / 4 * 3);
    // A patch holds its diff while that fits, and goes without it after that.
    let path = "/work/notes.md";
    for (id, context, held) in [("call_1", fits, 1), ("call_2", long, 0)] {
        assert_eq!(
            seen(&patch("started", id, path, context)),
            [(true, held, false)]
        );
        let ended = seen(&patch("completed", id, path, context));
        assert_eq!(ended, [(false, held, false)]);
    }
    // A search's query is both the call's title and its input.
    for (id, length, held) in [("call_3", fits, true), ("call_4", long, false)] {
        for (event, letter, starts) in [("started", "x", true), ("completed", "y", false)] {
            let query = letter.repeat(length);
            let line = format!(
                r#"{{"method":"item/{event}","params":{{"threadId":"thr_1","turnId":"turn_1","item":{{"type":"webSearch","id":"{id}","query":"{query}","action":null}}}}}}"#
            );
            assert!(line.len() < acp::MAX_MESSAGE);
            let sent = seen(format!("{line}\n").as_bytes());
            assert_eq!(sent, [(starts, 0, held)]);
        }
    }
    // A path is in the call's title and its location, so one this long leaves
    // no start that fits.
    let path = format!("/work/{}", "p".repeat(long));
    assert_eq!(seen(&patch("started", "call_5", &path, 0)), []);
}

// spec(ap acp across harnesses): | A turn's stop reason | `end_turn`, `max_tokens`, `refusal`, or `cancelled` | `end_turn` or `cancelled` | `end_turn` or `cancelled` | `end_turn`, `refusal`, or `cancelled` |
// spec(ap acp): When the harness ends a turn with an error and goes on running, `session/prompt` answers with an error that holds the harness's message, and the session takes the next prompt.
#[test]
fn each_turn_ends_with_its_stop_reason_or_codexs_error() {
    let sent = golden("stops");
    let failure = "{\"error\": {\"message\": \"The model `gpt-5.5` does not exist or you do not have access to it.\", \"type\": \"invalid_request_error\", \"code\": null}}";
    assert_eq!(
        answers(&sent),
        [
            Ok(StopReason::EndTurn),
            Ok(StopReason::Cancelled),
            Ok(StopReason::Cancelled),
            Err(failure.to_string()),
            Err("input exceeds the maximum length".to_string()),
            Ok(StopReason::EndTurn),
            Err("unexpected status 401 Unauthorized: Missing bearer or basic authentication in header, url: https://api.openai.com/v1/responses, cf-ray: c1, request id: req_1".to_string()),
            Err("unauthorized".to_string()),
        ]
    );
    let sent = to_codex("stops");
    let interrupts: Vec<_> = (sent.iter())
        .filter(|line| text(line.get("method")) == Some("turn/interrupt"))
        .map(|line| text(path(line, &["params", "turnId"])))
        .collect();
    assert_eq!(interrupts, [Some("turn_2")]);
}

// spec(ap acp across harnesses): | A plan, as `plan` | From `TodoWrite`, `TaskCreate`, and `TaskUpdate`, which Claude Code gives only some models | From `update_plan`, which Codex gives a model only when a setting turns it on | Nothing. Its `update_steps` tool comes as a tool call | Nothing |
// spec(ap acp across harnesses): Each entry of a plan has the `priority` `medium`, because no harness gives one.
#[test]
fn update_plan_makes_a_plan() {
    let sent = golden("plans");
    let plans: Vec<Vec<PlanEntry>> = (updates(&sent).into_iter())
        .filter_map(|update| match update {
            SessionUpdate::Plan(entries) => Some(entries),
            _ => None,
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
            vec![
                entry("Read the notes", Completed),
                entry("Ship it", Completed),
                entry("Tell the team", InProgress),
            ],
            vec![],
        ]
    );
}

/// A prompt waits for the turn before it, so that each has its own answer,
/// and a cancel ends those that wait. Codex's input ends only once no turn
/// runs, because the app server stops a turn when its input ends.
// spec(ap acp under Codex): A prompt that Codex gets during a turn waits for that turn to end, because Codex would add it to that turn.
#[test]
fn a_prompt_waits_for_the_turn_codex_runs() {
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
    let starts = methods(&to_codex("turns"))
        .into_iter()
        .filter(|method| *method == "turn/start")
        .count();
    assert_eq!(starts, 4, "a cancelled prompt that waited never starts");
    let golden = std::fs::read_to_string(driven::file("codex", "turns")).unwrap();
    let lines: Vec<&str> = golden.lines().collect();
    let end = lines.iter().position(|line| *line == "  end").unwrap();
    let last_answer = (lines.iter())
        .rposition(|line| line.starts_with("  to host: ") && line.contains("\"result\""))
        .unwrap();
    assert!(end > last_answer, "the input ends once the last turn ends");
}

#[test]
fn a_thread_that_cant_start_fails_the_session() {
    let sent = golden("start");
    assert!(sent.is_empty(), "{sent:?}");
    assert_eq!(
        methods(&to_codex("start")),
        ["initialize", "initialized", "thread/start"]
    );
}

/// The models that the driver reported in `golden/codex/<name>.txt`, in order.
fn models(name: &str) -> Vec<String> {
    let golden = std::fs::read_to_string(driven::file("codex", name)).unwrap();
    golden
        .lines()
        .filter_map(|line| line.strip_prefix("  model: "))
        .map(str::to_owned)
        .collect()
}

// spec(AGENT across harnesses): | `codex` | The `model` in the result of `thread/start` |
#[test]
fn codex_reports_the_model_from_thread_start_once_and_ignores_later_changes() {
    let sent = golden("model");
    assert_eq!(answers(&sent), [Ok(StopReason::EndTurn)]);
    assert_eq!(models("model"), ["gpt-5.5"]);

    // Missing or non-string `model` in `thread/start` reports no model and
    // still opens the thread.
    for result in [
        r#"{"thread":{"id":"t"}}"#,
        r#"{"thread":{"id":"t"},"model":null}"#,
        r#"{"thread":{"id":"t"},"model":42}"#,
    ] {
        let (mut driver, _) = session::start(Driver::Codex, "/work");
        driver.harness_output(b"{\"id\":0,\"result\":{}}\n");
        let out = driver.harness_output(format!("{{\"id\":1,\"result\":{result}}}\n").as_bytes());
        assert!(matches!(&out[..], [Out::Harness(_)]), "{result}: {out:?}");
        assert_eq!(driver.host_ended(), [Out::End], "{result}");
    }

    // A `thread/start` result without a thread ID fails and reports no model.
    let (mut driver, _) = session::start(Driver::Codex, "/work");
    driver.harness_output(b"{\"id\":0,\"result\":{}}\n");
    let out = driver.harness_output(b"{\"id\":1,\"result\":{\"model\":\"gpt-5.5\"}}\n");
    assert!(matches!(&out[..], [Out::Failed(_)]), "{out:?}");

    // If the host ends input before `thread/start` answers, the model report
    // still comes before the end of Codex's input.
    let (mut driver, _) = session::start(Driver::Codex, "/work");
    assert_eq!(driver.host_ended(), []);
    driver.harness_output(b"{\"id\":0,\"result\":{}}\n");
    let out = driver.harness_output(
        b"{\"id\":1,\"result\":{\"thread\":{\"id\":\"t\"},\"model\":\"gpt-5.5\"}}\n",
    );
    let [Out::Model(model), Out::Harness(_), Out::End] = &out[..] else {
        panic!("{out:?}");
    };
    assert_eq!(model, "gpt-5.5");
}

// spec(ap trace): `ap/usage` holds the turn's tokens, added up over each request that the harness made to its model for the turn.
// spec(ap trace): `ap/model` is absent where the harness reported no model, and `ap/usage` where it reported no tokens.
// spec(ap trace): `ap` works out no cost of its own, so a run whose harness reported no cost has none, whatever its tokens.
#[test]
fn codex_accumulates_turn_usage_and_emits_context_usage_update_without_cost() {
    let (mut driver, _) = session::start(Driver::Codex, "/work");
    driver.harness_output(b"{\"id\":0,\"result\":{}}\n");
    driver.harness_output(b"{\"id\":1,\"result\":{\"thread\":{\"id\":\"thr_1\"}}}\n");

    let send_prompt = |driver: &mut Box<dyn guest::session::Drive>, id: i64| {
        let prompt = format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"session/prompt","params":{{"sessionId":"s","prompt":[{{"type":"text","text":"Go"}}]}}}}"#
        );
        driver.host_message(prompt.as_bytes());
    };
    let host_msgs = |sent: Vec<Out>| -> Vec<Message> {
        sent.into_iter()
            .filter_map(|out| match out {
                Out::Host(bytes) => Some(acp::read(&bytes).unwrap()),
                _ => None,
            })
            .collect()
    };
    let prompt_meta = |sent: &[Message]| -> acp::TranscriptMeta {
        sent.iter()
            .find_map(|m| match m {
                Message::Response {
                    result: Ok(result), ..
                } => Some(
                    acp::Answer::read_with_meta(acp::Method::Prompt, result)
                        .unwrap()
                        .1,
                ),
                _ => None,
            })
            .unwrap()
    };
    let usage_updates_of = |sent: &[Message]| -> Vec<acp::UsageUpdate> {
        updates(sent)
            .into_iter()
            .filter_map(|u| match u {
                SessionUpdate::UsageUpdate(usage) => Some(usage),
                _ => None,
            })
            .collect()
    };

    // Turn 1: two model responses plus a duplicate notification and an
    // unrelated subagent thread's notification.
    send_prompt(&mut driver, 1);
    let turn1 = concat!(
        r#"{"id":2,"result":{"turn":{"id":"turn_1"}}}"#,
        "\n",
        r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"thr_1","turnId":"turn_1","tokenUsage":{"total":{"totalTokens":120,"inputTokens":100,"cachedInputTokens":40,"cacheWriteInputTokens":10,"outputTokens":20,"reasoningOutputTokens":5},"last":{"totalTokens":120,"inputTokens":100,"cachedInputTokens":40,"cacheWriteInputTokens":10,"outputTokens":20,"reasoningOutputTokens":5},"modelContextWindow":258400}}}"#,
        "\n",
        // Duplicate of the same total is ignored.
        r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"thr_1","turnId":"turn_1","tokenUsage":{"total":{"totalTokens":120,"inputTokens":100,"cachedInputTokens":40,"cacheWriteInputTokens":10,"outputTokens":20,"reasoningOutputTokens":5},"last":{"totalTokens":120,"inputTokens":100,"cachedInputTokens":40,"cacheWriteInputTokens":10,"outputTokens":20,"reasoningOutputTokens":5},"modelContextWindow":258400}}}"#,
        "\n",
        // Subagent thread is ignored.
        r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"thr_sub","turnId":"turn_sub","tokenUsage":{"total":{"totalTokens":999,"inputTokens":900,"cachedInputTokens":0,"outputTokens":99,"reasoningOutputTokens":0},"last":{"totalTokens":999,"inputTokens":900,"cachedInputTokens":0,"outputTokens":99,"reasoningOutputTokens":0},"modelContextWindow":258400}}}"#,
        "\n",
        // Second response in the same turn.
        r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"thr_1","turnId":"turn_1","tokenUsage":{"total":{"totalTokens":285,"inputTokens":250,"cachedInputTokens":90,"cacheWriteInputTokens":10,"outputTokens":35,"reasoningOutputTokens":12},"last":{"totalTokens":165,"inputTokens":150,"cachedInputTokens":50,"cacheWriteInputTokens":0,"outputTokens":15,"reasoningOutputTokens":7},"modelContextWindow":258400}}}"#,
        "\n",
        r#"{"method":"turn/completed","params":{"threadId":"thr_1","turn":{"id":"turn_1","status":"completed"}}}"#,
        "\n",
    );
    let sent = host_msgs(driver.harness_output(turn1.as_bytes()));
    assert_eq!(
        usage_updates_of(&sent),
        [
            acp::UsageUpdate {
                used: 120,
                size: 258_400,
                cost: None,
            },
            acp::UsageUpdate {
                used: 165,
                size: 258_400,
                cost: None,
            },
        ]
    );
    assert_eq!(
        prompt_meta(&sent).usage,
        Some(acp::TurnUsage {
            input_tokens: Some(250),
            cached_read_tokens: Some(90),
            cached_write_tokens: Some(10),
            output_tokens: Some(35),
            thought_tokens: Some(12),
        })
    );

    // Turn 2: zero cached/write/reasoning counts are omitted, and Turn 1's
    // tokens don't leak into Turn 2.
    send_prompt(&mut driver, 2);
    let turn2 = concat!(
        r#"{"id":3,"result":{"turn":{"id":"turn_2"}}}"#,
        "\n",
        r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"thr_1","turnId":"turn_2","tokenUsage":{"total":{"totalTokens":305,"inputTokens":265,"cachedInputTokens":90,"cacheWriteInputTokens":10,"outputTokens":40,"reasoningOutputTokens":12},"last":{"totalTokens":20,"inputTokens":15,"cachedInputTokens":0,"cacheWriteInputTokens":0,"outputTokens":5,"reasoningOutputTokens":0},"modelContextWindow":null}}}"#,
        "\n",
        r#"{"method":"turn/completed","params":{"threadId":"thr_1","turn":{"id":"turn_2","status":"completed"}}}"#,
        "\n",
    );
    let sent = host_msgs(driver.harness_output(turn2.as_bytes()));
    assert!(
        usage_updates_of(&sent).is_empty(),
        "null modelContextWindow emits no usage_update: {sent:?}"
    );
    assert_eq!(
        prompt_meta(&sent).usage,
        Some(acp::TurnUsage {
            input_tokens: Some(15),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(5),
            thought_tokens: None,
        })
    );

    // Turn 3: no token usage events -> ap/usage is absent.
    send_prompt(&mut driver, 3);
    let turn3 = concat!(
        r#"{"id":4,"result":{"turn":{"id":"turn_3"}}}"#,
        "\n",
        r#"{"method":"turn/completed","params":{"threadId":"thr_1","turn":{"id":"turn_3","status":"completed"}}}"#,
        "\n",
    );
    let sent = host_msgs(driver.harness_output(turn3.as_bytes()));
    assert_eq!(prompt_meta(&sent).usage, None);

    // Turns 4 to 7 each have a first response of 8 tokens in and 2 out, 4 of
    // the 8 from the cache. What Codex didn't report in full is absent.
    let mut turn = |id: i64, second: &str, status: &str| {
        send_prompt(&mut driver, id);
        let lines = [
            format!(
                r#"{{"id":{},"result":{{"turn":{{"id":"turn_{id}"}}}}}}"#,
                id + 1
            ),
            format!(
                r#"{{"method":"thread/tokenUsage/updated","params":{{"threadId":"thr_1","turnId":"turn_{id}","tokenUsage":{{"total":{{"totalTokens":{id}001}},"last":{{"totalTokens":10,"inputTokens":8,"cachedInputTokens":4,"outputTokens":2}}}}}}}}"#
            ),
            format!(
                r#"{{"method":"thread/tokenUsage/updated","params":{{"threadId":"thr_1","turnId":"turn_{id}","tokenUsage":{second}}}}}"#
            ),
            format!(
                r#"{{"method":"turn/completed","params":{{"threadId":"thr_1","turn":{{"id":"turn_{id}","status":"{status}"}}}}}}"#
            ),
        ];
        let sent = driver.harness_output((lines.join("\n") + "\n").as_bytes());
        prompt_meta(&host_msgs(sent)).usage
    };
    let tokens = |input, cached, output| {
        Some(acp::TurnUsage {
            input_tokens: Some(input),
            cached_read_tokens: cached,
            output_tokens: Some(output),
            ..acp::TurnUsage::default()
        })
    };
    let whole = r#"{"total":{"totalTokens":2},"last":{"totalTokens":5,"inputTokens":4,"cachedInputTokens":1,"outputTokens":1}}"#;
    assert_eq!(turn(4, whole, "completed"), tokens(12, Some(5), 3));
    let no_cached =
        r#"{"total":{"totalTokens":3},"last":{"totalTokens":5,"inputTokens":4,"outputTokens":1}}"#;
    assert_eq!(turn(5, no_cached, "completed"), tokens(12, None, 3));
    let no_counts = r#"{"total":{"totalTokens":4},"last":{}}"#;
    assert_eq!(turn(6, no_counts, "completed"), None);
    // Codex reports no tokens for an answer that an interrupt cuts short, and
    // doesn't say whether it cut one.
    assert_eq!(turn(7, whole, "interrupted"), None);
}
