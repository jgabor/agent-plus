//! The shared ACP-replaying transcript reader, tested against `fake-harness`
//! in ACP mode (`session/list` and `session/load`) with no VM, and validated
//! against `crates/acp`'s published JSON schema and the `agent-client-protocol`
//! Rust SDK.
//!
//! Its tests read the whole tree, because they build guest programs with cargo.

#![cfg(target_os = "linux")]

#[path = "../../t1/src/guest_binary.rs"]
#[allow(dead_code, reason = "the checks here build only the fake harness")]
mod guest_binary;
#[path = "../../acp/tests/theirs/mod.rs"]
mod theirs;

use acp::{Answer, Content, Message, Method, Notification, Request, SessionUpdate, StopReason};
use guest::replay::{self, Options, Outcome};
use serde_json::Value as Json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Tests run on threads of one process, and `linux::spawn` reaps any child of
/// it, a build's too, so they take turns.
fn turn() -> (MutexGuard<'static, ()>, PathBuf) {
    static TURN: Mutex<()> = Mutex::new(());
    let turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    (turn, guest_binary::fake_harness())
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("replay")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn write_replay_session(dir: &Path, session_id: &str, header: &Json, lines: &[Json]) {
    let mut text = format!("{header}\n");
    for line in lines {
        text.push_str(&format!("{line}\n"));
    }
    fs::write(dir.join(format!("{session_id}.replay.jsonl")), text).unwrap();
}

fn acp_command(harness: &Path, replay_dir: &Path, env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(harness);
    command
        .arg("acp")
        .env_clear()
        .env("FAKE_HARNESS_REPLAY_DIR", replay_dir);
    for (key, value) in env {
        command.env(key, value);
    }
    command
}

fn schema() -> Json {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../acp/tests/schema/schema.json");
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// Validates every emitted ACP line against both `agent-client-protocol`'s
/// Rust SDK types and `crates/acp`'s published JSON schema (`schema.json`).
fn assert_valid_acp_messages(messages: &[Vec<u8>]) {
    let schema = schema();
    let defs = &schema["$defs"];
    for raw in messages {
        let text = std::str::from_utf8(raw).expect("emitted ACP line is UTF-8");
        assert!(!text.contains('\n'), "emitted line holds newline: {text}");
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
            Method::Prompt => {
                check_schema_object(&parsed["result"], defs, "PromptResponse", None, text);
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
                    "session_info_update" => "SessionInfoUpdate",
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

#[test]
fn replay_converts_user_chunks_preserves_updates_and_validates_against_acp_schema_and_sdk() {
    let (_turn, harness) = turn();
    let dir = temp_dir("full-turn");
    let cwd = "/home/agent/work";
    let sid = "ses-replay-1";
    let header = serde_json::json!({
        "sessionId": sid,
        "cwd": cwd,
        "updatedAt": "2026-12-21T12:00:00Z",
    });
    let updates = vec![
        // Two consecutive user_message_chunk notifications merge into turn 1's prompt.
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": "Inspect "}
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": "a.txt."}
                }
            }
        }),
        // Non-transcript setup notifications are skipped cleanly.
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [{"name": "help", "description": "Help"}]
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "Checking the file."}
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "c1",
                    "title": "Read a.txt",
                    "kind": "read",
                    "status": "in_progress",
                    "locations": [{"path": "/home/agent/work/a.txt"}]
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "c1",
                    "status": "completed",
                    "content": [{
                        "type": "diff",
                        "path": "/home/agent/work/a.txt",
                        "oldText": "old\n",
                        "newText": "new\n"
                    }]
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "Updated a.txt."}
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "session_info_update",
                    "title": "Compacted history",
                    "updatedAt": "2026-12-21T12:00:05Z",
                    "_meta": {"opencode/compaction": true}
                }
            }
        }),
        // Turn 2 boundary.
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": "Anything else?"}
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "All done."}
                }
            }
        }),
    ];
    write_replay_session(&dir, sid, &header, &updates);

    let outcome = replay::run(
        acp_command(&harness, &dir, &[]),
        &Options {
            cwd: cwd.to_owned(),
            auth_method: None,
            read_model: false,
            target_session: None,
            skip_turns: 0,
        },
        Duration::from_secs(5),
    );
    assert!(outcome.completed, "{outcome:?}");
    assert_eq!(outcome.session_id.as_deref(), Some(sid));
    assert_eq!(outcome.total_turns, 2);
    assert_valid_acp_messages(&outcome.messages);

    // Inspect exact sequence of emitted messages:
    // Turn 1: prompt, thought, tool_call, tool_call_update, agent_message, session_info_update, answer
    // Turn 2: prompt, agent_message, answer
    assert_eq!(outcome.messages.len(), 10, "{:?}", outcome.messages);

    let parsed: Vec<Json> = outcome
        .messages
        .iter()
        .map(|m| serde_json::from_slice(m).unwrap())
        .collect();

    // Turn 1 prompt merged the two user_message_chunk notifications.
    assert_eq!(parsed[0]["method"], "session/prompt");
    assert_eq!(parsed[0]["params"]["prompt"][0]["text"], "Inspect a.txt.");
    let turn1_id = parsed[0]["id"].clone();

    assert_eq!(
        parsed[1]["params"]["update"]["sessionUpdate"],
        "agent_thought_chunk"
    );
    assert_eq!(
        parsed[1]["params"]["update"]["content"]["text"],
        "Checking the file."
    );
    assert_eq!(parsed[2]["params"]["update"]["sessionUpdate"], "tool_call");
    assert_eq!(parsed[2]["params"]["update"]["toolCallId"], "c1");
    assert_eq!(
        parsed[3]["params"]["update"]["sessionUpdate"],
        "tool_call_update"
    );
    assert_eq!(parsed[3]["params"]["update"]["status"], "completed");
    assert_eq!(
        parsed[4]["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    assert_eq!(
        parsed[4]["params"]["update"]["content"]["text"],
        "Updated a.txt."
    );
    assert_eq!(
        parsed[5]["params"]["update"]["sessionUpdate"],
        "session_info_update"
    );
    assert_eq!(parsed[5]["params"]["update"]["title"], "Compacted history");
    assert_eq!(
        parsed[5]["params"]["update"]["_meta"]["opencode/compaction"],
        true
    );
    assert_eq!(parsed[6]["id"], turn1_id);
    assert_eq!(parsed[6]["result"]["stopReason"], "end_turn");
    assert!(parsed[6]["result"].get("_meta").is_none());

    // Turn 2 prompt, reply, answer.
    assert_eq!(parsed[7]["method"], "session/prompt");
    assert_eq!(parsed[7]["params"]["prompt"][0]["text"], "Anything else?");
    assert_eq!(
        parsed[8]["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    assert_eq!(
        parsed[8]["params"]["update"]["content"]["text"],
        "All done."
    );
    assert_eq!(parsed[9]["id"], parsed[7]["id"]);
    assert_eq!(parsed[9]["result"]["stopReason"], "end_turn");
    assert!(parsed[9]["result"].get("_meta").is_none());
}

#[test]
fn replay_reads_ap_model_from_config_options_when_configured_and_omits_otherwise() {
    let (_turn, harness) = turn();
    let dir = temp_dir("model");
    let cwd = "/home/agent/work";
    let sid = "ses-model";
    let header = serde_json::json!({
        "sessionId": sid,
        "cwd": cwd,
        "updatedAt": "2026-12-21T12:00:00Z",
    });
    let updates = vec![
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": "Hello"}
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "Hi"}
                }
            }
        }),
    ];
    write_replay_session(&dir, sid, &header, &updates);

    let config_env = [(
        "FAKE_HARNESS_CONFIG_OPTIONS",
        "mode:mode=build;model:model=anthropic/claude-haiku-5-5",
    )];

    // With read_model: true, ap/model comes from the model-category select option.
    let with_model = replay::run(
        acp_command(&harness, &dir, &config_env),
        &Options {
            cwd: cwd.to_owned(),
            auth_method: None,
            read_model: true,
            target_session: None,
            skip_turns: 0,
        },
        Duration::from_secs(5),
    );
    assert!(with_model.completed, "{with_model:?}");
    assert_valid_acp_messages(&with_model.messages);
    let (msg, meta) = acp::read_with_meta(with_model.messages.last().unwrap()).unwrap();
    let Message::Response {
        result: Ok(result), ..
    } = msg
    else {
        panic!("expected response: {msg:?}");
    };
    let (answer, _) = Answer::read_with_meta(Method::Prompt, &result).unwrap();
    assert_eq!(
        answer,
        Answer::Prompt {
            stop_reason: StopReason::EndTurn
        }
    );
    assert_eq!(meta.model.as_deref(), Some("anthropic/claude-haiku-5-5"));

    // With read_model: false (e.g. Antigravity), ap/model is left absent.
    let without_model = replay::run(
        acp_command(&harness, &dir, &config_env),
        &Options {
            cwd: cwd.to_owned(),
            auth_method: None,
            read_model: false,
            target_session: None,
            skip_turns: 0,
        },
        Duration::from_secs(5),
    );
    assert!(without_model.completed, "{without_model:?}");
    assert_valid_acp_messages(&without_model.messages);
    let (_, meta) = acp::read_with_meta(without_model.messages.last().unwrap()).unwrap();
    assert_eq!(meta.model, None);

    // With read_model: true but no model-category option, ap/model is absent.
    let no_model_option = replay::run(
        acp_command(
            &harness,
            &dir,
            &[("FAKE_HARNESS_CONFIG_OPTIONS", "mode:mode=build")],
        ),
        &Options {
            cwd: cwd.to_owned(),
            auth_method: None,
            read_model: true,
            target_session: None,
            skip_turns: 0,
        },
        Duration::from_secs(5),
    );
    assert!(no_model_option.completed, "{no_model_option:?}");
    let (_, meta) = acp::read_with_meta(no_model_option.messages.last().unwrap()).unwrap();
    assert_eq!(meta.model, None);
}

#[test]
fn replay_authenticates_before_list_and_load_when_configured() {
    let (_turn, harness) = turn();
    let dir = temp_dir("auth");
    let cwd = "/home/agent/work";
    let sid = "ses-auth";
    let header = serde_json::json!({
        "sessionId": sid,
        "cwd": cwd,
        "updatedAt": "2026-12-21T12:00:00Z",
    });
    let updates = vec![
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": "Authenticated turn"}
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "Ok"}
                }
            }
        }),
    ];
    write_replay_session(&dir, sid, &header, &updates);

    // Case 1: advertised in `initialize` and required by `session/list` + `session/load`.
    let advertised = [
        ("FAKE_HARNESS_AUTH_METHODS", "oauth@terminal,gemini-api-key"),
        ("FAKE_HARNESS_AUTH_REQUIRED", "gemini-api-key"),
    ];
    let ok = replay::run(
        acp_command(&harness, &dir, &advertised),
        &Options {
            cwd: cwd.to_owned(),
            auth_method: Some("gemini-api-key".to_owned()),
            read_model: false,
            target_session: None,
            skip_turns: 0,
        },
        Duration::from_secs(5),
    );
    assert!(ok.completed, "{ok:?}");
    assert_eq!(ok.total_turns, 1);
    assert_valid_acp_messages(&ok.messages);

    // Case 2: not advertised in `initialize`, but `session/list` returns AUTH_REQUIRED.
    let lazy_auth = [("FAKE_HARNESS_AUTH_REQUIRED", "gemini-api-key")];
    let ok_lazy = replay::run(
        acp_command(&harness, &dir, &lazy_auth),
        &Options {
            cwd: cwd.to_owned(),
            auth_method: Some("gemini-api-key".to_owned()),
            read_model: false,
            target_session: None,
            skip_turns: 0,
        },
        Duration::from_secs(5),
    );
    assert!(ok_lazy.completed, "{ok_lazy:?}");
    assert_eq!(ok_lazy.total_turns, 1);

    // Case 3: auth required, no auth_method configured -> finishes cleanly with no messages.
    let failed = replay::run(
        acp_command(&harness, &dir, &advertised),
        &Options {
            cwd: cwd.to_owned(),
            auth_method: None,
            read_model: false,
            target_session: None,
            skip_turns: 0,
        },
        Duration::from_secs(5),
    );
    assert!(!failed.completed, "{failed:?}");
    assert!(failed.messages.is_empty());
}

#[test]
fn replay_keeps_only_newly_added_turns_on_resume_and_skips_child_sessions() {
    let (_turn, harness) = turn();
    let dir = temp_dir("resume");
    let cwd = "/home/agent/work";
    let parent_id = "ses-parent";
    let child_id = "ses-child";

    let parent_header = serde_json::json!({
        "sessionId": parent_id,
        "cwd": cwd,
        "updatedAt": "2026-12-21T12:00:00Z",
    });
    // Child session has a newer updatedAt, so it must be ignored via `_meta["opencode/child-session"]`.
    let child_header = serde_json::json!({
        "sessionId": child_id,
        "cwd": cwd,
        "updatedAt": "2026-12-21T12:05:00Z",
        "_meta": {"opencode/child-session": true}
    });
    let turn1 = vec![
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": parent_id,
                "update": {
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": "First turn"}
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": parent_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "First reply"}
                }
            }
        }),
    ];
    write_replay_session(&dir, parent_id, &parent_header, &turn1);
    write_replay_session(&dir, child_id, &child_header, &[]);

    let base_options = Options {
        cwd: cwd.to_owned(),
        auth_method: None,
        read_model: false,
        target_session: None,
        skip_turns: 0,
    };
    let (found_id, baseline_turns) = replay::baseline(
        acp_command(&harness, &dir, &[]),
        &base_options,
        Duration::from_secs(5),
    )
    .expect("baseline should find parent session");
    assert_eq!(found_id, parent_id);
    assert_eq!(baseline_turns, 1);

    // Resumed run appends turn 2.
    let mut both_turns = turn1;
    both_turns.push(serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": parent_id,
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "Second turn"}
            }
        }
    }));
    both_turns.push(serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": parent_id,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "Second reply"}
            }
        }
    }));
    write_replay_session(&dir, parent_id, &parent_header, &both_turns);

    let outcome = replay::run(
        acp_command(&harness, &dir, &[]),
        &Options {
            cwd: cwd.to_owned(),
            auth_method: None,
            read_model: false,
            target_session: Some(found_id),
            skip_turns: baseline_turns,
        },
        Duration::from_secs(5),
    );
    assert!(outcome.completed, "{outcome:?}");
    assert_eq!(outcome.total_turns, 2);
    assert_valid_acp_messages(&outcome.messages);

    // Only turn 2 is emitted: prompt, agent_message_chunk, response.
    assert_eq!(outcome.messages.len(), 3, "{:?}", outcome.messages);
    let prompt_msg = acp::read(&outcome.messages[0]).unwrap();
    assert!(matches!(
        prompt_msg,
        Message::Request {
            request: Request::Prompt { prompt, .. },
            ..
        } if prompt == [Content::Text("Second turn".to_owned())]
    ));
    let update_msg = acp::read(&outcome.messages[1]).unwrap();
    assert!(matches!(
        update_msg,
        Message::Notification(Notification::Update {
            update: SessionUpdate::AgentMessage(Content::Text(ref text)),
            ..
        }) if text == "Second reply"
    ));
    assert!(matches!(
        acp::read(&outcome.messages[2]).unwrap(),
        Message::Response { result: Ok(_), .. }
    ));
}

#[test]
fn replay_enforces_time_limit_and_handles_early_exit_without_hanging() {
    let (_turn, harness) = turn();
    let dir = temp_dir("faults");
    let cwd = "/home/agent/work";
    let sid = "ses-fault";
    let header = serde_json::json!({
        "sessionId": sid,
        "cwd": cwd,
        "updatedAt": "2026-12-21T12:00:00Z",
    });
    let updates = vec![serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": sid,
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "Hello"}
            }
        }
    })];
    write_replay_session(&dir, sid, &header, &updates);

    let options = Options {
        cwd: cwd.to_owned(),
        auth_method: None,
        read_model: false,
        target_session: None,
        skip_turns: 0,
    };

    // Stalling at every stage must finish within the bounded timeout.
    for stage in ["initialize", "list", "load", "after_chunk"] {
        let start = Instant::now();
        let outcome: Outcome = replay::run(
            acp_command(&harness, &dir, &[("FAKE_HARNESS_REPLAY_STALL", stage)]),
            &options,
            Duration::from_millis(200),
        );
        let elapsed = start.elapsed();
        assert!(!outcome.completed, "stall at {stage}: {outcome:?}");
        assert!(outcome.messages.is_empty(), "stall at {stage}: {outcome:?}");
        assert!(
            elapsed >= Duration::from_millis(150) && elapsed < Duration::from_secs(3),
            "stall at {stage} took unexpected time: {elapsed:?}"
        );
    }

    // Exiting early at every stage must finish promptly with no hang and no partial transcript.
    for stage in ["initialize", "list", "load", "after_chunk"] {
        let start = Instant::now();
        let outcome = replay::run(
            acp_command(&harness, &dir, &[("FAKE_HARNESS_REPLAY_EXIT_EARLY", stage)]),
            &options,
            Duration::from_secs(5),
        );
        assert!(!outcome.completed, "early exit at {stage}: {outcome:?}");
        assert!(
            outcome.messages.is_empty(),
            "early exit at {stage}: {outcome:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "early exit at {stage} took too long"
        );
    }
}
