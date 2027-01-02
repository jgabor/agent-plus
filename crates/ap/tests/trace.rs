//! `ap trace` and `ap trace --json`, from SPEC.md's `ap trace` section.
//! Nothing here boots: each test writes a run's transcript into a scratch
//! store and reads it back with `ap trace` and `ap trace --json`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use acp::{
    Answer, Content, Cost, Error, Id, Location, Message, Notification, PlanEntry, PlanStatus,
    Priority, Request, Resource, SessionUpdate, StopReason, ToolCall, ToolCallUpdate, ToolContent,
    ToolKind, ToolStatus, TranscriptMeta, TurnUsage, UsageUpdate, Value,
};
use store::Runs;

#[path = "common/outputs.rs"]
mod outputs;

#[cfg(target_os = "linux")]
use outputs::full;
use outputs::unread;

const TIME: &str = "2026-12-01T10:00:00Z";

/// A test's own directory, which holds a home with a store.
struct Scratch {
    home: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("trace")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        Scratch {
            home: home.canonicalize().unwrap(),
        }
    }

    fn store(&self) -> PathBuf {
        self.home.join(".local/share/ap")
    }

    fn runs(&self) -> Runs {
        Runs::new(self.store())
    }

    /// Runs `ap` with only `HOME` in its environment and no terminal.
    fn ap(&self, args: &[&str]) -> Output {
        self.ap_writing_to(args, Stdio::piped(), Stdio::piped())
    }

    /// Runs `ap` as [`Scratch::ap`] does, with its output going to `stdout`
    /// and `stderr`.
    fn ap_writing_to(&self, args: &[&str], stdout: Stdio, stderr: Stdio) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ap"))
            .args(args)
            .current_dir(&self.home)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .output()
            .unwrap()
    }

    /// Creates a run of `notes` with `lines` as its transcript, and returns
    /// its name.
    fn run_with(&self, lines: &[String]) -> String {
        let runs = self.runs();
        let run = runs.create("notes", 1).unwrap();
        let mut file = runs.create_transcript(&run.name).unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
        run.name
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn prompt_line(id: i64, session_id: &str, prompt: Vec<Content>) -> String {
    Message::Request {
        id: Id::Number(id),
        request: Request::Prompt {
            session_id: session_id.to_owned(),
            prompt,
        },
    }
    .write_with_meta(&TranscriptMeta::at(TIME))
    .unwrap()
}

fn update_line(session_id: &str, update: SessionUpdate) -> String {
    Message::Notification(Notification::Update {
        session_id: session_id.to_owned(),
        update,
    })
    .write_with_meta(&TranscriptMeta::at(TIME))
    .unwrap()
}

fn answer_line(
    id: i64,
    stop_reason: StopReason,
    usage: Option<TurnUsage>,
    model: Option<&str>,
) -> String {
    Message::Response {
        id: Id::Number(id),
        result: Ok(Answer::Prompt { stop_reason }.value()),
    }
    .write_with_meta(&TranscriptMeta {
        time: Some(TIME.to_owned()),
        usage,
        model: model.map(str::to_owned),
    })
    .unwrap()
}

fn error_answer_line(id: i64, message: &str) -> String {
    Message::Response {
        id: Id::Number(id),
        result: Err(Error {
            code: Error::INTERNAL,
            message: message.to_owned(),
            data: None,
        }),
    }
    .write()
    .unwrap()
}

fn tool_call(id: &str, title: &str, status: ToolStatus) -> SessionUpdate {
    SessionUpdate::ToolCall(ToolCall {
        id: id.to_owned(),
        title: title.to_owned(),
        kind: ToolKind::Other,
        status,
        content: Vec::new(),
        locations: Vec::new(),
        raw_input: None,
        raw_output: None,
    })
}

fn tool_update(id: &str, status: ToolStatus) -> SessionUpdate {
    SessionUpdate::ToolCallUpdate(ToolCallUpdate {
        id: id.to_owned(),
        status: Some(status),
        ..ToolCallUpdate::default()
    })
}

// spec(ap trace): `ap trace <run>` shows what the agent did in a run, turn by turn, with the tokens and the cost that its harness reported.
// spec(ap trace): It prints each turn on standard output as `ap logs` prints a session's log, with its prompt, the agent's text, and a line for each tool call (see [`ap logs`](#ap-logs)).
// spec(ap trace): After each turn's answer, it prints a line that reads `turn: <input> in, <output> out, <total> total, model <model>`, with the turn's `inputTokens`, `outputTokens`, and `totalTokens`, and its model.
// spec(ap trace): Last, it prints a line that reads `run: <input> in, <output> out, <total> total, cost <cost>`, with the totals of the turns above it, and the run's cost.
// spec(ap trace): Each total adds up its count over the turns that report it.
// spec(ap trace): `ap trace` prints a cost as its amount, a space, and its unit.
#[test]
fn trace_prints_turns_tokens_model_totals_and_cost() {
    let scratch = Scratch::new("turns");
    let lines = vec![
        prompt_line(
            1,
            "k3x9q2mf",
            vec![Content::Text(
                "Fix the failing test in parser.rs.".to_owned(),
            )],
        ),
        update_line(
            "k3x9q2mf",
            SessionUpdate::AgentMessage(Content::Text(
                "The test expects a trailing comma, ".to_owned(),
            )),
        ),
        update_line(
            "k3x9q2mf",
            SessionUpdate::AgentMessage(Content::Text("so I'll change the parser.".to_owned())),
        ),
        update_line(
            "k3x9q2mf",
            tool_call("c1", "Read parser.rs", ToolStatus::Pending),
        ),
        update_line("k3x9q2mf", tool_update("c1", ToolStatus::Completed)),
        update_line(
            "k3x9q2mf",
            tool_call("c2", "Edit parser.rs", ToolStatus::Completed),
        ),
        update_line(
            "k3x9q2mf",
            SessionUpdate::AgentMessage(Content::Text("The test passes now.".to_owned())),
        ),
        update_line(
            "k3x9q2mf",
            SessionUpdate::UsageUpdate(UsageUpdate {
                used: 49122,
                size: 200000,
                cost: Some(Cost {
                    amount: 0.31,
                    currency: "USD".to_owned(),
                }),
            }),
        ),
        answer_line(
            1,
            StopReason::EndTurn,
            Some(TurnUsage {
                input_tokens: Some(48210),
                output_tokens: Some(912),
                ..TurnUsage::default()
            }),
            Some("claude-opus-5-5"),
        ),
        prompt_line(
            2,
            "k3x9q2mf",
            vec![
                Content::Text("Check this file.".to_owned()),
                Content::Link {
                    uri: "file:///work/parser.rs".to_owned(),
                    name: "parser.rs".to_owned(),
                    mime_type: None,
                    size: None,
                },
                Content::Resource(Resource::Text {
                    uri: "file:///work/test.rs".to_owned(),
                    text: "fn test() {}".to_owned(),
                    mime_type: None,
                }),
            ],
        ),
        update_line(
            "k3x9q2mf",
            tool_call("c3", "Run tests", ToolStatus::InProgress),
        ),
        answer_line(
            2,
            StopReason::EndTurn,
            Some(TurnUsage {
                input_tokens: Some(1000),
                output_tokens: Some(200),
                ..TurnUsage::default()
            }),
            Some("claude-opus-5-5"),
        ),
    ];
    let run = scratch.run_with(&lines);

    let output = scratch.ap(&["trace", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    assert_eq!(
        stdout(&output),
        concat!(
            "> Fix the failing test in parser.rs.\n",
            "The test expects a trailing comma, so I'll change the parser.\n",
            "tool: Read parser.rs (completed)\n",
            "tool: Edit parser.rs (completed)\n",
            "The test passes now.\n",
            "turn: 48210 in, 912 out, 49122 total, model claude-opus-5-5\n",
            "> Check this file.\n",
            "> file:///work/parser.rs\n",
            "> file:///work/test.rs\n",
            "tool: Run tests (in_progress)\n",
            "turn: 1000 in, 200 out, 1200 total, model claude-opus-5-5\n",
            "run: 49210 in, 1112 out, 50322 total, cost 0.31 USD\n",
        )
    );
}

// spec(ap trace): A run's cost is the `cost` of the last `usage_update` in its transcript that has one, in the unit that the harness gave, such as `USD` or `credits`.
// spec(ap trace): `ap` works out no cost of its own, so a run whose harness reported no cost has none, whatever its tokens.
#[test]
fn trace_uses_last_usage_update_with_cost_and_computes_no_cost_of_its_own() {
    let scratch = Scratch::new("cost");
    // Multiple usage_updates: the last one with a `cost` wins even when a later
    // `usage_update` omits `cost`.
    let with_cost = scratch.run_with(&[
        prompt_line(1, "r1", vec![Content::Text("go".to_owned())]),
        update_line(
            "r1",
            SessionUpdate::UsageUpdate(UsageUpdate {
                used: 100,
                size: 1000,
                cost: Some(Cost {
                    amount: 1.25,
                    currency: "credits".to_owned(),
                }),
            }),
        ),
        update_line(
            "r1",
            SessionUpdate::UsageUpdate(UsageUpdate {
                used: 200,
                size: 1000,
                cost: Some(Cost {
                    amount: 2.5,
                    currency: "credits".to_owned(),
                }),
            }),
        ),
        update_line(
            "r1",
            SessionUpdate::UsageUpdate(UsageUpdate {
                used: 250,
                size: 1000,
                cost: None,
            }),
        ),
        answer_line(1, StopReason::EndTurn, None, None),
    ]);
    let output = scratch.ap(&["trace", &with_cost]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).ends_with("run: - in, - out, - total, cost 2.5 credits\n"),
        "{}",
        stdout(&output)
    );

    // Tokens without a harness-reported cost still print `-` for cost.
    let no_cost = scratch.run_with(&[
        prompt_line(1, "r2", vec![Content::Text("go".to_owned())]),
        update_line(
            "r2",
            SessionUpdate::UsageUpdate(UsageUpdate {
                used: 1500,
                size: 10000,
                cost: None,
            }),
        ),
        answer_line(
            1,
            StopReason::EndTurn,
            Some(TurnUsage {
                input_tokens: Some(1000),
                output_tokens: Some(500),
                ..TurnUsage::default()
            }),
            Some("claude-opus-5-5"),
        ),
    ]);
    let output = scratch.ap(&["trace", &no_cost]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).ends_with("run: 1000 in, 500 out, 1500 total, cost -\n"),
        "{}",
        stdout(&output)
    );
}

// spec(ap trace): Where a turn with an answer didn't report a count that the `run:` line shows, `ap trace` says on standard error how many such turns the run's totals leave out.
// spec(ap trace): A count, a model, or a cost that the transcript doesn't hold prints as `-`, and so does a total that no turn reports.
#[test]
fn trace_prints_dashes_for_missing_values_and_reports_omitted_turns_on_stderr() {
    let scratch = Scratch::new("missing");

    // No turn reports tokens, model, or cost: all dashes, nothing on stderr.
    let none = scratch.run_with(&[
        prompt_line(1, "r1", vec![Content::Text("hi".to_owned())]),
        answer_line(1, StopReason::EndTurn, None, None),
    ]);
    let output = scratch.ap(&["trace", &none]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    assert_eq!(
        stdout(&output),
        "> hi\nturn: - in, - out, - total, model -\nrun: - in, - out, - total, cost -\n"
    );

    // Turn 1 reports full usage; turn 2 reports none; turn 3 ends with an error
    // (no usage); turn 4 has no answer yet (doesn't count as answered).
    let partial = scratch.run_with(&[
        prompt_line(1, "r2", vec![Content::Text("one".to_owned())]),
        answer_line(
            1,
            StopReason::EndTurn,
            Some(TurnUsage {
                input_tokens: Some(100),
                output_tokens: Some(25),
                ..TurnUsage::default()
            }),
            Some("m1"),
        ),
        prompt_line(2, "r2", vec![Content::Text("two".to_owned())]),
        answer_line(2, StopReason::EndTurn, None, Some("m1")),
        prompt_line(3, "r2", vec![Content::Text("three".to_owned())]),
        error_answer_line(3, "the agent's turn failed"),
        prompt_line(4, "r2", vec![Content::Text("four".to_owned())]),
    ]);
    let output = scratch.ap(&["trace", &partial]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        concat!(
            "> one\n",
            "turn: 100 in, 25 out, 125 total, model m1\n",
            "> two\n",
            "turn: - in, - out, - total, model m1\n",
            "> three\n",
            "turn: - in, - out, - total, model -\n",
            "> four\n",
            "run: 100 in, 25 out, 125 total, cost -\n",
        )
    );
    assert!(
        stderr(&output).contains("2 turns"),
        "expected 2 omitted turns on stderr, got: {:?}",
        stderr(&output)
    );

    // Both answered turns report only `inputTokens`: `run:` only shows `input`,
    // so neither turn omits a count that `run:` shows -> no stderr notice.
    let input_only = scratch.run_with(&[
        prompt_line(1, "r3", vec![Content::Text("a".to_owned())]),
        answer_line(
            1,
            StopReason::EndTurn,
            Some(TurnUsage {
                input_tokens: Some(40),
                ..TurnUsage::default()
            }),
            None,
        ),
        prompt_line(2, "r3", vec![Content::Text("b".to_owned())]),
        answer_line(
            2,
            StopReason::EndTurn,
            Some(TurnUsage {
                input_tokens: Some(60),
                ..TurnUsage::default()
            }),
            None,
        ),
    ]);
    let output = scratch.ap(&["trace", &input_only]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    assert_eq!(
        stdout(&output),
        concat!(
            "> a\n",
            "turn: 40 in, - out, - total, model -\n",
            "> b\n",
            "turn: 60 in, - out, - total, model -\n",
            "run: 100 in, - out, - total, cost -\n",
        )
    );
}

// spec(ap trace): A newline in a prompt or in the agent's text starts a new line.
// spec(ap trace): Every other control character and bidirectional override that the transcript holds prints escaped, as approval prompts show them (see [Grants](#grants)).
#[test]
fn trace_escapes_control_characters_and_bidirectional_overrides_keeping_newlines() {
    let scratch = Scratch::new("escaped");
    let run = scratch.run_with(&[
        prompt_line(
            1,
            "r1",
            vec![Content::Text(
                "line1\x1b[2J\nline2\u{202e}\t\r\x07".to_owned(),
            )],
        ),
        update_line(
            "r1",
            SessionUpdate::AgentMessage(Content::Text(
                "hello\u{2066}world\nnext\x1b]52;c;aGk=\x07line\u{0085}\u{200f}".to_owned(),
            )),
        ),
        update_line(
            "r1",
            tool_call("t1", "cmd\x1b[31m\nforged\u{202e}x", ToolStatus::Completed),
        ),
        update_line(
            "r1",
            SessionUpdate::UsageUpdate(UsageUpdate {
                used: 10,
                size: 100,
                cost: Some(Cost {
                    amount: 0.5,
                    currency: "USD\x1b[2J\u{202e}".to_owned(),
                }),
            }),
        ),
        answer_line(1, StopReason::EndTurn, None, Some("m\x1b[2J\u{202e}")),
    ]);

    let output = scratch.ap(&["trace", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let shown = stdout(&output);
    assert_eq!(
        shown,
        concat!(
            "> line1\\u{1b}[2J\n",
            "> line2\\u{202e}\\u{9}\\u{d}\\u{7}\n",
            "hello\\u{2066}world\n",
            "next\\u{1b}]52;c;aGk=\\u{7}line\\u{85}\\u{200f}\n",
            "tool: cmd\\u{1b}[31m\\u{a}forged\\u{202e}x (completed)\n",
            "turn: - in, - out, - total, model m\\u{1b}[2J\\u{202e}\n",
            "run: - in, - out, - total, cost 0.5 USD\\u{1b}[2J\\u{202e}\n",
        )
    );
    // No raw control character (other than '\n') or bidirectional override appears.
    for ch in shown.chars() {
        if ch != '\n' {
            assert!(
                !ch.is_control() && !agentfile::changes_direction(ch),
                "raw U+{:04X} in {shown:?}",
                u32::from(ch)
            );
        }
    }
}

// spec(ap trace): It leaves out the agent's reasoning, its plan, each tool call's input and output, each turn's stop reason, and the rest of each message's fields.
#[test]
fn trace_leaves_out_reasoning_plan_tool_io_and_stop_reason() {
    let scratch = Scratch::new("leaves-out");
    let run = scratch.run_with(&[
        prompt_line(1, "r1", vec![Content::Text("do it".to_owned())]),
        update_line(
            "r1",
            SessionUpdate::AgentThought(Content::Text("SECRET_REASONING".to_owned())),
        ),
        update_line(
            "r1",
            SessionUpdate::Plan(vec![PlanEntry {
                content: "SECRET_PLAN_STEP".to_owned(),
                priority: Priority::High,
                status: PlanStatus::InProgress,
            }]),
        ),
        update_line(
            "r1",
            SessionUpdate::ToolCall(ToolCall {
                id: "c1".to_owned(),
                title: "Edit file".to_owned(),
                kind: ToolKind::Edit,
                status: ToolStatus::Pending,
                content: vec![ToolContent::Diff {
                    path: "/host/file.rs".to_owned(),
                    old_text: Some("OLD_SECRET_DIFF".to_owned()),
                    new_text: "NEW_SECRET_DIFF".to_owned(),
                }],
                locations: vec![Location {
                    path: "/host/file.rs".to_owned(),
                    line: Some(42),
                }],
                raw_input: Some(Value::String("RAW_INPUT_SECRET".to_owned())),
                raw_output: Some(Value::String("RAW_OUTPUT_SECRET".to_owned())),
            }),
        ),
        update_line(
            "r1",
            SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                id: "c1".to_owned(),
                status: Some(ToolStatus::Completed),
                content: Some(vec![ToolContent::Content(Content::Text(
                    "TOOL_CONTENT_SECRET".to_owned(),
                ))]),
                raw_output: Some(Value::String("FINAL_RAW_OUTPUT".to_owned())),
                ..ToolCallUpdate::default()
            }),
        ),
        answer_line(
            1,
            StopReason::MaxTokens,
            Some(TurnUsage {
                input_tokens: Some(10),
                cached_read_tokens: Some(5),
                output_tokens: Some(4),
                thought_tokens: Some(2),
                ..TurnUsage::default()
            }),
            Some("m1"),
        ),
    ]);

    let output = scratch.ap(&["trace", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let shown = stdout(&output);
    assert_eq!(
        shown,
        concat!(
            "> do it\n",
            "tool: Edit file (completed)\n",
            "turn: 10 in, 4 out, 14 total, model m1\n",
            "run: 10 in, 4 out, 14 total, cost -\n",
        )
    );
    for omitted in [
        "SECRET_REASONING",
        "SECRET_PLAN_STEP",
        "OLD_SECRET_DIFF",
        "NEW_SECRET_DIFF",
        "RAW_INPUT_SECRET",
        "RAW_OUTPUT_SECRET",
        "TOOL_CONTENT_SECRET",
        "FINAL_RAW_OUTPUT",
        "max_tokens",
        "cachedReadTokens",
        "thoughtTokens",
        "/host/file.rs",
    ] {
        assert!(!shown.contains(omitted), "{omitted} leaked in {shown:?}");
    }
}

// spec(ap trace): `ap trace --json <run>` prints the whole transcript as `ap` keeps it, and nothing else, on standard output.
#[test]
fn trace_json_prints_only_stored_lines() {
    let scratch = Scratch::new("json");
    let lines = vec![
        prompt_line(1, "r1", vec![Content::Text("hi\x1b[2J\u{202e}".to_owned())]),
        update_line(
            "r1",
            SessionUpdate::AgentThought(Content::Text("thinking".to_owned())),
        ),
        update_line(
            "r1",
            SessionUpdate::AgentMessage(Content::Text("done\n".to_owned())),
        ),
        answer_line(1, StopReason::EndTurn, None, Some("m1")),
    ];
    let run = scratch.run_with(&lines);
    let expected = format!("{}\n", lines.join("\n"));

    for args in [&["trace", "--json", &run][..], &["trace", &run, "--json"]] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "");
        let got = stdout(&output);
        assert_eq!(got, expected);
        for line in got.lines() {
            assert!(acp::read_with_meta(line.as_bytes()).is_ok(), "{line}");
            for ch in line.chars() {
                assert!(
                    !ch.is_control() && !agentfile::changes_direction(ch),
                    "raw U+{:04X} in {line}",
                    u32::from(ch)
                );
            }
        }
    }
}

// spec(ap trace): Where turns overlap, as when a client sends a prompt before the last one is answered, each update belongs to the earliest turn that has no answer yet.
// spec(ap trace): An update that comes when no turn is open is kept where it comes, as part of no turn.
// spec(ap trace): A turn that hasn't ended has no answer yet.
// spec(ap trace): It prints a run's transcript from its start, for an active run up to that moment, and exits 0.
#[test]
fn trace_handles_overlapping_turns_out_of_turn_updates_and_active_open_turns() {
    let scratch = Scratch::new("overlap");
    let runs = scratch.runs();
    let run = runs.create("notes", 1).unwrap();
    let _active = runs.hold(&run.name).unwrap();
    let mut file = runs.create_transcript(&run.name).unwrap();
    let lines = vec![
        // Out-of-turn update before any turn opens.
        update_line(
            &run.name,
            SessionUpdate::AgentMessage(Content::Text("before turns\n".to_owned())),
        ),
        // Turn 1 opens.
        prompt_line(1, &run.name, vec![Content::Text("first".to_owned())]),
        update_line(
            &run.name,
            SessionUpdate::AgentMessage(Content::Text("part1-".to_owned())),
        ),
        // Turn 2 opens while turn 1 is still open.
        prompt_line(2, &run.name, vec![Content::Text("second".to_owned())]),
        // This update belongs to turn 1 (earliest open turn).
        update_line(
            &run.name,
            SessionUpdate::AgentMessage(Content::Text("part2\n".to_owned())),
        ),
        // Turn 1 answers -> turn 2 is now earliest open turn.
        answer_line(1, StopReason::EndTurn, None, Some("m1")),
        // This update belongs to turn 2.
        update_line(
            &run.name,
            SessionUpdate::AgentMessage(Content::Text("reply2\n".to_owned())),
        ),
        answer_line(2, StopReason::EndTurn, None, Some("m1")),
        // Out-of-turn update after turn 2 closed.
        update_line(
            &run.name,
            SessionUpdate::AgentMessage(Content::Text("between turns\n".to_owned())),
        ),
        // Turn 3 is still open (no answer yet).
        prompt_line(3, &run.name, vec![Content::Text("in flight".to_owned())]),
        update_line(
            &run.name,
            SessionUpdate::AgentMessage(Content::Text("working...".to_owned())),
        ),
    ];
    for line in &lines {
        writeln!(file, "{line}").unwrap();
    }
    // Simulate a trailing partial line from an active run mid-write.
    write!(file, "{{\"jsonrpc\":\"2.0\"").unwrap();
    file.flush().unwrap();

    let output = scratch.ap(&["trace", &run.name]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    assert_eq!(
        stdout(&output),
        concat!(
            "before turns\n",
            "> first\n",
            "part1-part2\n",
            "turn: - in, - out, - total, model m1\n",
            "> second\n",
            "reply2\n",
            "turn: - in, - out, - total, model m1\n",
            "between turns\n",
            "> in flight\n",
            "working...\n",
            "run: - in, - out, - total, cost -\n",
        )
    );

    // `--json` on the same active run prints all complete lines, skipping the
    // trailing incomplete write.
    let json_output = scratch.ap(&["trace", "--json", &run.name]);
    assert_eq!(
        json_output.status.code(),
        Some(0),
        "{}",
        stderr(&json_output)
    );
    assert_eq!(stdout(&json_output), format!("{}\n", lines.join("\n")));
}

// spec(Commands): A command fails when the agent or the run that it acts on doesn't exist.
// spec(Commands): One that fails says why on standard error, and exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`, `ap boot`, or `ap inspect --network`, and with status 1 if it is any other.
// spec(Commands): `ap logs` does the same for a log that was deleted, and `ap trace` for a transcript that was deleted.
#[test]
fn trace_fails_with_status_1_for_unknown_or_deleted_transcript() {
    let scratch = Scratch::new("missing-run");
    let runs = scratch.runs();

    // Unknown and invalid run names.
    for name in ["nosuchrn", "../escape", "bad\x1bname"] {
        for args in [&["trace", name][..], &["trace", "--json", name]] {
            let output = scratch.ap(args);
            assert_eq!(output.status.code(), Some(1), "{args:?}");
            assert_eq!(stdout(&output), "");
            assert!(stderr(&output).contains("no run is named"), "{output:?}");
            assert!(!stderr(&output).contains('\x1b'), "{output:?}");
        }
    }

    // Run exists, but its transcript was deleted.
    let run = runs.create("notes", 1).unwrap();
    for args in [&["trace", &run.name][..], &["trace", "--json", &run.name]] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(stdout(&output), "");
        assert!(
            stderr(&output).contains("was deleted"),
            "{}",
            stderr(&output)
        );
    }

    // Run name shorter or longer than 8 characters works.
    for name in ["k3x", "k3x9q2mfa1b2c3d4e5f6g7h8"] {
        let mut picks = vec![Ok(name.to_owned())];
        let run = runs
            .create_with("notes", 1, || picks.pop().unwrap())
            .unwrap();
        let mut file = runs.create_transcript(&run.name).unwrap();
        writeln!(
            file,
            "{}",
            prompt_line(1, name, vec![Content::Text(format!("as {name}"))])
        )
        .unwrap();
        let output = scratch.ap(&["trace", name]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(
            stdout(&output),
            format!("> as {name}\nrun: - in, - out, - total, cost -\n")
        );
    }
}

// spec(ap trace): For a transcript that reached its limit, `ap trace` prints what it holds, says on standard error that the transcript stops there, and exits 0.
#[test]
fn trace_prints_limit_notice_on_stderr_and_exits_0() {
    let scratch = Scratch::new("limit");
    let run = scratch.run_with(&[
        prompt_line(1, "r1", vec![Content::Text("before limit".to_owned())]),
        answer_line(1, StopReason::EndTurn, None, None),
    ]);
    scratch
        .runs()
        .mark_transcript(&run, store::TranscriptMark::Limited)
        .unwrap();

    let output = scratch.ap(&["trace", &run]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "> before limit\nturn: - in, - out, - total, model -\nrun: - in, - out, - total, cost -\n"
    );
    assert!(
        stderr(&output).contains("256 MiB") && stderr(&output).contains("stops"),
        "{}",
        stderr(&output)
    );

    let json_output = scratch.ap(&["trace", "--json", &run]);
    assert_eq!(
        json_output.status.code(),
        Some(0),
        "{}",
        stderr(&json_output)
    );
    assert_eq!(stdout(&json_output).lines().count(), 2);
    assert!(
        stderr(&json_output).contains("256 MiB") && stderr(&json_output).contains("stops"),
        "{}",
        stderr(&json_output)
    );
}

// spec(ap trace): Where the adapter's reader left out something that the harness kept, because it doesn't know what it is, `ap trace` says so on standard error.
#[test]
fn trace_says_on_stderr_that_something_was_left_out() {
    let scratch = Scratch::new("left-out");
    let run = scratch.run_with(&[
        prompt_line(1, "r1", vec![Content::Text("hi".to_owned())]),
        answer_line(1, StopReason::EndTurn, None, None),
    ]);
    let plain = scratch.ap(&["trace", &run]);
    assert!(!stderr(&plain).contains("leaves out something"));
    (scratch.runs())
        .mark_transcript(&run, store::TranscriptMark::LeftOut)
        .unwrap();
    for options in [&["trace"][..], &["trace", "--json"]] {
        let output = scratch.ap(&[options, &[&run]].concat());
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let said = format!(
            "ap: transcript of run {run} leaves out something that the harness kept, because ap doesn't know what it is or can't read it\n"
        );
        assert!(stderr(&output).contains(&said), "{}", stderr(&output));
    }
    // What it holds prints as before.
    assert_eq!(stdout(&scratch.ap(&["trace", &run])), stdout(&plain));
}

// spec(ap trace): Where a message in the transcript was cut short (see below), `ap trace` and `ap trace --json` leave it out, wherever it is, and say so on standard error.
// spec(ap trace): When the last message of an active run isn't whole yet, they leave it out and say nothing about it.
// spec(ap trace): When a run has ended and its `ap run` still has to write the end of the transcript, `ap trace` and `ap trace --json` also say nothing about a last message that isn't whole yet.
#[test]
fn trace_leaves_out_a_message_that_was_cut_short() {
    let scratch = Scratch::new("cut");
    let runs = scratch.runs();
    let prompt = prompt_line(1, "r1", vec![Content::Text("hi".to_owned())]);
    let answer = answer_line(1, StopReason::EndTurn, None, Some("m1"));
    let text = SessionUpdate::AgentMessage(Content::Text("caf\u{e9}\n".to_owned()));
    let update = update_line("r1", text);
    // One cut leaves text, and the other part of a character.
    let inside = update.find('\u{e9}').unwrap() + 1;
    let whole = [&prompt, &answer].map(|line| format!("{line}\n")).concat();
    let shown = "> hi\nturn: - in, - out, - total, model m1\nrun: - in, - out, - total, cost -\n";

    for cut in [&update.as_bytes()[..20], &update.as_bytes()[..inside]] {
        let middle = [prompt.as_bytes(), cut, answer.as_bytes(), b""].join(&b'\n');
        let last = [prompt.as_bytes(), answer.as_bytes(), cut].join(&b'\n');
        let both = [prompt.as_bytes(), cut, answer.as_bytes(), cut].join(&b'\n');
        // `ap run` holds the transcript's lock until it is whole.
        for (kept, active, locked, says) in [
            (&middle, false, false, true),
            (&last, false, false, true),
            (&both, false, false, true),
            (&middle, true, false, true),
            (&last, true, false, false),
            (&both, true, false, true),
            (&last, false, true, false),
            (&both, false, true, true),
        ] {
            let run = runs.create("notes", 1).unwrap().name;
            let _held = active.then(|| runs.hold(&run).unwrap());
            let mut file = runs.create_transcript(&run).unwrap();
            file.write_all(kept).unwrap();
            if locked {
                file.lock().unwrap();
            }
            let notice = format!(
                "ap: transcript of run {run} leaves out a message that was cut short, as on a full disk\n"
            );
            for (args, expected) in [
                (&["trace", &run][..], shown),
                (&["trace", "--json", &run], &whole),
            ] {
                let output = scratch.ap(args);
                let case = format!(
                    "{args:?}, active: {active}, locked: {locked}, {}",
                    kept.escape_ascii()
                );
                assert_eq!(output.status.code(), Some(0), "{case}");
                assert_eq!(String::from_utf8_lossy(&output.stdout), expected, "{case}");
                assert_eq!(
                    stderr(&output),
                    if says { &notice[..] } else { "" },
                    "{case}"
                );
            }
        }
    }
}

// spec(ap trace): `ap trace --json <run>` prints the whole transcript as `ap` keeps it, and nothing else, on standard output.
#[test]
fn trace_json_prints_a_whole_message_that_it_does_not_know() {
    let scratch = Scratch::new("unknown");
    let line = r#"{"jsonrpc":"2.0","method":"a/later/one"}"#;
    for ending in ["\n", ""] {
        let run = scratch.runs().create("notes", 1).unwrap().name;
        let mut file = scratch.runs().create_transcript(&run).unwrap();
        write!(file, "{line}{ending}").unwrap();
        let output = scratch.ap(&["trace", "--json", &run]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(stdout(&output), format!("{line}\n"));
        assert_eq!(stderr(&output), "");
    }
}

/// Runs with something for `ap trace` to say on standard error: totals that
/// leave out a turn, a transcript that reached its limit, and one that
/// leaves something out.
fn runs_with_notices(scratch: &Scratch) -> [String; 3] {
    let turn = |id, usage| {
        [
            prompt_line(id, "r1", vec![Content::Text("hi".to_owned())]),
            answer_line(id, StopReason::EndTurn, usage, None),
        ]
    };
    let counted = TurnUsage {
        input_tokens: Some(1),
        ..TurnUsage::default()
    };
    let marked = |mark| {
        let run = scratch.run_with(&turn(1, None));
        scratch.runs().mark_transcript(&run, mark).unwrap();
        run
    };
    [
        scratch.run_with(&[turn(1, Some(counted)), turn(2, None)].concat()),
        marked(store::TranscriptMark::Limited),
        marked(store::TranscriptMark::LeftOut),
    ]
}

// spec(ap trace): When a write to its standard output or standard error fails, `ap trace` does what `ap logs` does (see [Commands](#commands) and [`ap logs`](#ap-logs)).
#[cfg(target_os = "linux")]
#[test]
fn trace_fails_when_it_cannot_write() {
    let scratch = Scratch::new("full");
    for run in runs_with_notices(&scratch) {
        for args in [&["trace", &run][..], &["trace", "--json", &run]] {
            let output = scratch.ap_writing_to(args, full(), Stdio::piped());
            assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
            assert_eq!(
                stderr(&output),
                format!(
                    "ap: can't print the transcript of run {run}: No space left on device (os error 28)\n"
                )
            );

            // A failed write to standard error leaves nowhere to say so.
            let notices = stderr(&scratch.ap(args));
            let output = scratch.ap_writing_to(args, Stdio::piped(), full());
            let failed = i32::from(!notices.is_empty());
            assert_eq!(output.status.code(), Some(failed), "{args:?}: {output:?}");
        }
    }
}

// spec(ap trace): When a write to its standard output or standard error fails, `ap trace` does what `ap logs` does (see [Commands](#commands) and [`ap logs`](#ap-logs)).
#[test]
fn trace_is_done_when_its_reader_goes_away() {
    let scratch = Scratch::new("unread");
    for run in runs_with_notices(&scratch) {
        for args in [&["trace", &run][..], &["trace", "--json", &run]] {
            let whole = scratch.ap(args);
            assert_eq!(whole.status.code(), Some(0), "{args:?}: {whole:?}");

            let output = scratch.ap_writing_to(args, unread(), Stdio::piped());
            assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
            assert_eq!(stderr(&output), "", "{args:?}");

            let output = scratch.ap_writing_to(args, Stdio::piped(), unread());
            assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
            assert_eq!(stdout(&output), stdout(&whole), "{args:?}");
        }
    }
}
