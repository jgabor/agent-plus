//! Claude Code's session-file transcript reader, against the golden files in
//! `golden/claude/` and live-followed files via [`guest::transcript::Follower`],
//! with every emitted ACP line validated against `crates/acp`'s published JSON
//! schema and the `agent-client-protocol` Rust SDK.
//!
//! Its tests read `crates/guest/tests/golden/claude/` and
//! `crates/acp/tests/schema/schema.json`.

#[path = "../../acp/tests/theirs/mod.rs"]
mod theirs;

use acp::{Answer, Message, Method, StopReason, TranscriptMeta, TurnUsage};
use guest::claude_trace::{Event, Reader};
use serde_json::Value as Json;
use std::fs;
use std::path::{Path, PathBuf};

fn golden_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/claude")
        .join(format!("{name}.txt"))
}

fn schema() -> Json {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../acp/tests/schema/schema.json");
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// Validates every emitted ACP line against `crates/acp`, the official
/// `agent-client-protocol` Rust SDK, and `crates/acp`'s published JSON schema.
fn assert_valid_acp_messages(messages: &[Vec<u8>]) {
    let schema = schema();
    let defs = &schema["$defs"];
    for raw in messages {
        let text = std::str::from_utf8(raw).expect("emitted ACP line is UTF-8");
        assert!(!text.contains('\n'), "emitted line holds newline: {text}");
        // Must pass our own strict ACP parser with transcript _meta.
        let _ = acp::read_with_meta(raw)
            .unwrap_or_else(|refusal| panic!("crates/acp refused {text}: {refusal:?}"));

        let parsed: Json = serde_json::from_str(text).expect("emitted line is JSON");
        assert_eq!(parsed["jsonrpc"], "2.0", "{text}");

        let method = if let Some(method) = parsed.get("method").and_then(Json::as_str) {
            Method::from_name(method).unwrap_or_else(|| panic!("unknown method {method}: {text}"))
        } else {
            Method::Prompt
        };

        // Check against the official `agent-client-protocol` Rust SDK oracle.
        let sdk = theirs::written(method, text)
            .unwrap_or_else(|error| panic!("ACP SDK refused {text}: {error}"));
        assert_eq!(sdk["jsonrpc"], "2.0", "{text}");

        // Check required/defined properties against `crates/acp`'s published schema.
        match method {
            Method::Prompt if parsed.get("method").is_some() => {
                check_schema_object(&parsed["params"], defs, "PromptRequest", None, text);
            }
            Method::Prompt if parsed.get("result").is_some() => {
                check_schema_object(&parsed["result"], defs, "PromptResponse", None, text);
            }
            Method::Prompt => {
                assert!(parsed.get("error").is_some(), "{text}");
            }
            Method::Update => {
                check_schema_object(&parsed["params"], defs, "SessionNotification", None, text);
                let update = &parsed["params"]["update"];
                let kind = update["sessionUpdate"]
                    .as_str()
                    .unwrap_or_else(|| panic!("missing sessionUpdate: {text}"));
                let update_def = match kind {
                    "agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk" => {
                        "ContentChunk"
                    }
                    "tool_call" => "ToolCall",
                    "tool_call_update" => "ToolCallUpdate",
                    "plan" => "Plan",
                    "usage_update" => "UsageUpdate",
                    other => panic!("unexpected sessionUpdate {other}: {text}"),
                };
                check_schema_object(update, defs, update_def, Some("sessionUpdate"), text);
            }
            other => panic!("unexpected emitted method {other:?}: {text}"),
        }
    }
}

fn check_schema_object(
    value: &Json,
    defs: &Json,
    def_name: &str,
    discriminator: Option<&str>,
    raw: &str,
) {
    let def = &defs[def_name];
    let defined = def["properties"]
        .as_object()
        .unwrap_or_else(|| panic!("schema missing $defs.{def_name}.properties"));
    let required = def["required"].as_array().cloned().unwrap_or_default();
    let members = value
        .as_object()
        .unwrap_or_else(|| panic!("expected object for {def_name}: {raw}"));
    for key in members.keys() {
        assert!(
            defined.contains_key(key) || Some(key.as_str()) == discriminator,
            "{def_name} does not define property {key}: {raw}"
        );
    }
    for req in required {
        let name = req.as_str().unwrap();
        assert!(
            members.contains_key(name),
            "{def_name} missing required property {name}: {raw}"
        );
    }
}

/// Plays a golden file through [`Reader`], checks exact output (or blesses with
/// `AP_BLESS=1`), validates every emitted ACP line against schema & SDK, and
/// returns the emitted raw ACP messages.
fn play_golden(name: &str) -> Vec<Vec<u8>> {
    let path = golden_path(name);
    let expected = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
    let mut reader = Reader::new();
    let mut played = String::new();
    let mut emitted = Vec::new();
    for line in expected.lines().filter(|line| !line.starts_with("  ")) {
        played.push_str(line);
        played.push('\n');
        let events = if let Some(jsonl) = line.strip_prefix("file> ") {
            reader.line(jsonl.as_bytes())
        } else if line == "eof" {
            reader.finish()
        } else {
            Vec::new()
        };
        for event in events {
            match event {
                Event::Acp(bytes) => {
                    let text = String::from_utf8(bytes.clone()).unwrap();
                    played.push_str(&format!("  to host: {text}\n"));
                    emitted.push(bytes);
                }
                Event::LeftOut => played.push_str("  left_out\n"),
            }
        }
    }
    if std::env::var_os("AP_BLESS").is_some() {
        fs::write(&path, &played).unwrap();
    }
    assert_eq!(played, expected, "{name} differs from its golden file");
    assert_valid_acp_messages(&emitted);
    emitted
}

fn answers(messages: &[Vec<u8>]) -> Vec<(Result<StopReason, String>, TranscriptMeta)> {
    messages
        .iter()
        .filter_map(|raw| {
            let (msg, meta) = acp::read_with_meta(raw).unwrap();
            match msg {
                Message::Response {
                    result: Ok(val), ..
                } => {
                    let (Answer::Prompt { stop_reason }, answer_meta) =
                        Answer::read_with_meta(Method::Prompt, &val).unwrap()
                    else {
                        panic!("{val:?}");
                    };
                    assert_eq!(meta, answer_meta);
                    Some((Ok(stop_reason), meta))
                }
                Message::Response {
                    result: Err(err), ..
                } => Some((Err(err.message), meta)),
                _ => None,
            }
        })
        .collect()
}

// spec(ap trace): | `claude` | `<session-id>.jsonl` in the working directory's folder under `~/.claude/projects/` (see [PERSIST](#persist)), appended in place including on `--resume` | `assistant` `message.usage`, counted once per `requestRef` and skipping `"<synthetic>"`: `inputTokens` is `input_tokens` + `cache_read_input_tokens` + `cache_creation_input_tokens` (treating omitted cache counts as `0`, since `input_tokens` holds all uncached input); `outputTokens` is `output_tokens` (includes thinking); `totalTokens` is `inputTokens` + `outputTokens`; `cachedReadTokens` (`cache_read_input_tokens`), `cachedWriteTokens` (`cache_creation_input_tokens`), and `thoughtTokens` (`output_tokens_details.thinking_tokens`) are absent when the turn's sum is `0` or omitted, because Claude Code writes `0` when the model omits them | `message.model` of the turn's last non-synthetic `assistant` entry, or that entry's `requestedModel` when absent | `cost-state.totalCostUSD` in `USD`, written at exit; cumulative over the session (includes subagents and earlier resumed runs, even though `run:` tokens leave both out), and absent (`-`) while active or if killed before it exits | `message.stop_reason` of the turn's last non-synthetic `assistant` entry | Subagent turns (kept in `<session-id>/subagents/agent-<id>.jsonl`; the main file keeps only the `Agent` call and its result); thinking text the API doesn't send (headless runs ask the API for none by default with `thinkingDisplay` `"omitted"`, while the file keeps whatever thinking text the API sends). Nothing is left out on compaction: compacted turns stay in the file before a `compact_boundary` marker and an `isCompactSummary: true` summary |
#[test]
fn claude_session_golden_turns_match_spec_and_pass_acp_schema_and_sdk() {
    let emitted = play_golden("trace_turn");
    let got = answers(&emitted);
    assert_eq!(got.len(), 2);
    // Turn 1: req-1 (10+50+100=160 in, 40 out, 100 read, 50 write, 15 thought)
    // + req-w (5+20=25 in, 10 out, 20 read)
    // + req-2 counted once across 2 apiBlockIndex entries (7 in, 12 out)
    // = 192 in, 120 read, 50 write, 62 out, 15 thought, 254 total.
    assert_eq!(got[0].0, Ok(StopReason::EndTurn));
    assert_eq!(got[0].1.model.as_deref(), Some("claude-opus-5-5-test"));
    assert_eq!(
        got[0].1.usage,
        Some(TurnUsage {
            input_tokens: Some(192),
            cached_read_tokens: Some(120),
            cached_write_tokens: Some(50),
            output_tokens: Some(62),
            thought_tokens: Some(15),
        })
    );
    // Turn 2: zero cache/thinking omitted; requestedModel fallback.
    assert_eq!(got[1].0, Ok(StopReason::EndTurn));
    assert_eq!(got[1].1.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(
        got[1].1.usage,
        Some(TurnUsage {
            input_tokens: Some(4),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(9),
            thought_tokens: None,
        })
    );
}

#[test]
fn claude_session_golden_edge_cases_pass_acp_schema_and_sdk() {
    let emitted = play_golden("trace_edge_cases");
    let got = answers(&emitted);
    // 5 answered turns; Turn 6 (cut short at tool_use before EOF) has no answer.
    assert_eq!(got.len(), 5);
    assert_eq!(got[0].0, Ok(StopReason::MaxTokens));
    assert_eq!(got[1].0, Ok(StopReason::Refusal));
    assert_eq!(got[2].0, Ok(StopReason::Cancelled));
    assert_eq!(
        got[3].0,
        Err("Not logged in · Please run /login".to_owned())
    );
    assert_eq!(got[4].0, Ok(StopReason::EndTurn));
    assert_eq!(
        got[4].1.usage,
        Some(TurnUsage {
            input_tokens: Some(3),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(9),
            thought_tokens: None,
        })
    );
}

#[test]
fn partial_missing_usage_member_is_omitted_never_partial() {
    let mut reader = Reader::new();
    let lines = [
        r#"{"type":"user","isSidechain":false,"message":{"role":"user","content":"Check partial."}}"#,
        r#"{"type":"assistant","isSidechain":false,"requestRef":"r1","message":{"model":"m","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"true"}}],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":5}}}"#,
        r#"{"type":"user","isSidechain":false,"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":""}]}}"#,
        // Second request omits output_tokens -> turn outputTokens & totalTokens must be absent.
        r#"{"type":"assistant","isSidechain":false,"requestRef":"r2","message":{"model":"m","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":20}}}"#,
    ];
    let mut emitted = Vec::new();
    for line in lines {
        for ev in reader.line(line.as_bytes()) {
            if let Event::Acp(bytes) = ev {
                emitted.push(bytes);
            }
        }
    }
    for ev in reader.finish() {
        if let Event::Acp(bytes) = ev {
            emitted.push(bytes);
        }
    }
    assert_valid_acp_messages(&emitted);
    let got = answers(&emitted);
    assert_eq!(got.len(), 1);
    assert_eq!(
        got[0].1.usage,
        Some(TurnUsage {
            input_tokens: Some(30),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: None,
            thought_tokens: None,
        })
    );
}

#[cfg(target_os = "linux")]
#[test]
fn follower_streams_claude_session_files_resumes_in_place_and_skips_subagents() {
    use guest::protocol::{SessionFormat, ToHost};
    use guest::transcript::Follower;
    use std::io::{self, Write};
    use std::sync::mpsc::channel;

    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("claude-follower-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let session_id = "6fcfb75c-1296-44b4-819a-93aed013361c";
    let session_path = dir.join(format!("{session_id}.jsonl"));

    // Pre-existing turn from an earlier run (before `--resume`).
    fs::write(
        &session_path,
        concat!(
            r#"{"type":"user","isSidechain":false,"message":{"role":"user","content":"Old turn."}}"#,
            "\n",
            r#"{"type":"assistant","isSidechain":false,"requestRef":"old-1","message":{"model":"m-old","content":[{"type":"text","text":"Old answer."}],"stop_reason":"end_turn","usage":{"input_tokens":99,"output_tokens":99}}}"#,
            "\n",
            r#"{"type":"last-prompt","lastPrompt":"Old turn."}"#,
            "\n",
        ),
    )
    .unwrap();

    let (ended, running) = io::pipe().unwrap();
    let (sent, received) = channel();
    let follower = Follower::before_run(&dir, SessionFormat::Claude).unwrap();
    follower.follow(ended, move |msg| sent.send(msg).is_ok());

    // Subagent file in `<session-id>/subagents/` and non-UUID `.jsonl` are ignored.
    let subagents = dir.join(session_id).join("subagents");
    fs::create_dir_all(&subagents).unwrap();
    fs::write(
        subagents.join("agent-a1.jsonl"),
        concat!(
            r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"Sub prompt."}}"#,
            "\n",
        ),
    )
    .unwrap();
    fs::write(dir.join("notes.jsonl"), "not json\n").unwrap();

    // Append a new resumed turn live and observe `session/prompt` arrive while still active.
    let mut file = fs::File::options()
        .append(true)
        .open(&session_path)
        .unwrap();
    writeln!(
        file,
        r#"{{"type":"user","isSidechain":false,"message":{{"role":"user","content":"New turn."}}}}"#
    )
    .unwrap();
    file.flush().unwrap();
    let first = received.recv().unwrap();
    let ToHost::Acp(prompt_bytes) = first else {
        panic!("expected Acp prompt, got {first:?}");
    };
    assert!(
        std::str::from_utf8(&prompt_bytes)
            .unwrap()
            .contains("New turn.")
    );

    writeln!(
        file,
        r#"{{"type":"assistant","isSidechain":false,"requestRef":"new-1","message":{{"model":"m-new","content":[{{"type":"text","text":"New answer."}}],"stop_reason":"end_turn","usage":{{"input_tokens":3,"output_tokens":7}}}}}}"#
    )
    .unwrap();
    writeln!(
        file,
        r#"{{"type":"cost-state","sessionId":"{session_id}","totalCostUSD":0.05}}"#
    )
    .unwrap();
    file.flush().unwrap();

    // End the run; collect the rest.
    drop(running);
    let mut all = vec![prompt_bytes];
    for msg in received {
        match msg {
            ToHost::Acp(bytes) => all.push(bytes),
            ToHost::LeftOut => panic!("unexpected LeftOut"),
            other => panic!("unexpected ToHost: {other:?}"),
        }
    }

    assert_valid_acp_messages(&all);
    let joined: String = all
        .iter()
        .map(|b| std::str::from_utf8(b).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!joined.contains("Old turn."), "{joined}");
    assert!(!joined.contains("Sub prompt."), "{joined}");
    let got = answers(&all);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, Ok(StopReason::EndTurn));
    assert_eq!(got[0].1.model.as_deref(), Some("m-new"));
    assert_eq!(
        got[0].1.usage,
        Some(TurnUsage {
            input_tokens: Some(3),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(7),
            thought_tokens: None,
        })
    );
    assert!(
        joined.contains(r#""amount":0.05,"currency":"USD""#),
        "{joined}"
    );

    let _ = fs::remove_dir_all(&dir);
}
