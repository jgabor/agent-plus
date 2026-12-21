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

use acp::{
    Answer, Content, MAX_MESSAGE, Message, Method, Notification, Request, SessionUpdate,
    StopReason, ToolContent, ToolKind, ToolStatus,
};
use guest::linux;
use guest::replay::{self, Options, Outcome, Replayer, Snapshot};
use serde_json::Value as Json;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Hang guard far past the slowest normal test run, per HARNESS.md's Flaky
/// tests rule.
const HANG_GUARD: Duration = Duration::from_secs(60);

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

fn default_options(cwd: &str) -> Options {
    Options {
        cwd: cwd.to_owned(),
        auth_method: None,
        read_model: false,
        resume: false,
        target_session: None,
        preserve_files: Vec::new(),
    }
}

fn update_msg(session_id: &str, update: Json) -> Json {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": update
        }
    })
}

fn user_text(session_id: &str, text: &str) -> Json {
    update_msg(
        session_id,
        serde_json::json!({
            "sessionUpdate": "user_message_chunk",
            "content": {"type": "text", "text": text}
        }),
    )
}

fn agent_text(session_id: &str, text: &str) -> Json {
    update_msg(
        session_id,
        serde_json::json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text}
        }),
    )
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
        user_text(sid, "Inspect "),
        user_text(sid, "a.txt."),
        // An update belonging to a different session ID must be ignored.
        agent_text("other-session", "wrong session leak"),
        // Known non-transcript setup notifications are skipped without setting left_out.
        update_msg(
            sid,
            serde_json::json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": [{"name": "help", "description": "Help"}]
            }),
        ),
        update_msg(
            sid,
            serde_json::json!({
                "sessionUpdate": "current_mode_update",
                "currentModeId": "edit"
            }),
        ),
        update_msg(
            sid,
            serde_json::json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": {"type": "text", "text": "Checking file."}
            }),
        ),
        update_msg(
            sid,
            serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "Read a.txt",
                "kind": "read",
                "status": "in_progress",
                "locations": [{"path": "/home/agent/work/a.txt"}]
            }),
        ),
        update_msg(
            sid,
            serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-1",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "ok"}}]
            }),
        ),
        agent_text(sid, "All set."),
        // Compaction session_info_update preserved (and wrong-session ignored).
        update_msg(
            "other-session",
            serde_json::json!({
                "sessionUpdate": "session_info_update",
                "title": "Wrong session title"
            }),
        ),
        update_msg(
            sid,
            serde_json::json!({
                "sessionUpdate": "session_info_update",
                "title": "Inspect a.txt",
                "updatedAt": "2026-12-21T12:00:05Z"
            }),
        ),
        // Second turn.
        user_text(sid, "Follow up."),
        agent_text(sid, "Done."),
    ];
    write_replay_session(&dir, sid, &header, &updates);

    let outcome = replay::run(
        acp_command(&harness, &dir, &[]),
        &default_options(cwd),
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(outcome.completed, "{outcome:?}");
    assert!(!outcome.left_out, "{outcome:?}");
    assert_eq!(outcome.session_ids, vec![sid.to_owned()]);
    assert_valid_acp_messages(&outcome.messages);

    // Turn 1: prompt + thought + tool_call + tool_call_update + agent_msg +
    // session_info_update + answer (7), turn 2: prompt + agent_msg + answer (3).
    assert_eq!(
        outcome.messages.len(),
        10,
        "got: {:?}",
        outcome
            .messages
            .iter()
            .map(|m| String::from_utf8_lossy(m).into_owned())
            .collect::<Vec<_>>()
    );
    let combined: String = outcome
        .messages
        .iter()
        .map(|m| String::from_utf8_lossy(m))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!combined.contains("wrong session leak"), "{combined}");
    assert!(!combined.contains("Wrong session title"), "{combined}");

    let (msg0, _) = acp::read_with_meta(&outcome.messages[0]).unwrap();
    match msg0 {
        Message::Request {
            request: Request::Prompt { session_id, prompt },
            ..
        } => {
            assert_eq!(session_id, sid);
            assert_eq!(prompt, vec![Content::Text("Inspect a.txt.".to_owned())]);
        }
        other => panic!("expected Prompt, got {other:?}"),
    }

    assert!(matches!(
        acp::read(&outcome.messages[1]).unwrap(),
        Message::Notification(Notification::Update {
            update: SessionUpdate::AgentThought(Content::Text(ref t)),
            ..
        }) if t == "Checking file."
    ));
    assert!(matches!(
        acp::read(&outcome.messages[2]).unwrap(),
        Message::Notification(Notification::Update {
            update: SessionUpdate::ToolCall(ref call),
            ..
        }) if call.id == "call-1"
    ));
    assert!(matches!(
        acp::read(&outcome.messages[3]).unwrap(),
        Message::Notification(Notification::Update {
            update: SessionUpdate::ToolCallUpdate(ref upd),
            ..
        }) if upd.id == "call-1"
    ));
    assert!(matches!(
        acp::read(&outcome.messages[4]).unwrap(),
        Message::Notification(Notification::Update {
            update: SessionUpdate::AgentMessage(Content::Text(ref t)),
            ..
        }) if t == "All set."
    ));
    let info: Json = serde_json::from_slice(&outcome.messages[5]).unwrap();
    assert_eq!(
        info["params"]["update"]["sessionUpdate"],
        "session_info_update"
    );
    assert_eq!(info["params"]["update"]["title"], "Inspect a.txt");

    let (ans1, meta1) = acp::read_with_meta(&outcome.messages[6]).unwrap();
    match ans1 {
        Message::Response {
            result: Ok(val), ..
        } => {
            let (answer, inner_meta) = Answer::read_with_meta(Method::Prompt, &val).unwrap();
            assert_eq!(
                answer,
                Answer::Prompt {
                    stop_reason: StopReason::EndTurn
                }
            );
            assert_eq!(inner_meta.model, None);
            assert_eq!(meta1.model, None);
        }
        other => panic!("expected prompt response, got {other:?}"),
    }

    assert!(matches!(
        acp::read(&outcome.messages[7]).unwrap(),
        Message::Request {
            request: Request::Prompt { ref prompt, .. },
            ..
        } if prompt == &[Content::Text("Follow up.".to_owned())]
    ));
    assert!(matches!(
        acp::read(&outcome.messages[8]).unwrap(),
        Message::Notification(Notification::Update {
            update: SessionUpdate::AgentMessage(Content::Text(ref t)),
            ..
        }) if t == "Done."
    ));
    assert!(matches!(
        acp::read(&outcome.messages[9]).unwrap(),
        Message::Response { result: Ok(_), .. }
    ));
}

#[test]
fn replay_reads_ap_model_from_config_options_when_configured_and_omits_otherwise() {
    let (_turn, harness) = turn();
    let dir = temp_dir("model-option");
    let cwd = "/home/agent/work";
    let sid = "ses-model-1";
    let header = serde_json::json!({
        "sessionId": sid,
        "cwd": cwd,
        "updatedAt": "2026-12-21T12:00:00Z",
    });
    let updates = vec![user_text(sid, "Hi"), agent_text(sid, "Hello")];
    write_replay_session(&dir, sid, &header, &updates);

    let env = [(
        "FAKE_HARNESS_CONFIG_OPTIONS",
        "reasoning:thought_level=medium;model:model=openai/gpt-5.4",
    )];

    let with_model = replay::run(
        acp_command(&harness, &dir, &env),
        &Options {
            read_model: true,
            ..default_options(cwd)
        },
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(with_model.completed, "{with_model:?}");
    assert_valid_acp_messages(&with_model.messages);
    let (_, meta) = acp::read_with_meta(with_model.messages.last().unwrap()).unwrap();
    assert_eq!(meta.model.as_deref(), Some("openai/gpt-5.4"));

    let without_model = replay::run(
        acp_command(&harness, &dir, &env),
        &default_options(cwd),
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(without_model.completed, "{without_model:?}");
    assert_valid_acp_messages(&without_model.messages);
    let (_, meta_absent) = acp::read_with_meta(without_model.messages.last().unwrap()).unwrap();
    assert_eq!(meta_absent.model, None);
}

#[test]
fn replay_authenticates_before_list_and_load_when_configured() {
    let (_turn, harness) = turn();
    let dir = temp_dir("auth");
    let cwd = "/home/agent/work";
    let sid = "ses-auth-1";
    let header = serde_json::json!({
        "sessionId": sid,
        "cwd": cwd,
        "updatedAt": "2026-12-21T12:00:00Z",
    });
    let updates = vec![user_text(sid, "Ping"), agent_text(sid, "Pong")];
    write_replay_session(&dir, sid, &header, &updates);

    let auth_env = [
        ("FAKE_HARNESS_AUTH_METHODS", "gemini-api-key"),
        ("FAKE_HARNESS_AUTH_REQUIRED", "gemini-api-key"),
    ];

    let unauthed = replay::run(
        acp_command(&harness, &dir, &auth_env),
        &default_options(cwd),
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(!unauthed.completed && unauthed.left_out, "{unauthed:?}");
    assert!(unauthed.messages.is_empty());

    let authed_opts = Options {
        auth_method: Some("gemini-api-key".to_owned()),
        ..default_options(cwd)
    };
    let authed = replay::run(
        acp_command(&harness, &dir, &auth_env),
        &authed_opts,
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(authed.completed && !authed.left_out, "{authed:?}");
    assert_eq!(authed.session_ids, vec![sid.to_owned()]);
    assert_eq!(authed.messages.len(), 3);
    assert_valid_acp_messages(&authed.messages);

    let fallback_env = [("FAKE_HARNESS_AUTH_REQUIRED", "gemini-api-key")];
    let fallback = replay::run(
        acp_command(&harness, &dir, &fallback_env),
        &authed_opts,
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(fallback.completed, "{fallback:?}");
    assert_eq!(fallback.messages.len(), 3);
    assert_valid_acp_messages(&fallback.messages);
}

#[test]
fn replay_keeps_only_newly_added_turns_on_resume_including_after_unanswered_prompt_and_skips_children()
 {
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
    let initial_updates = vec![
        user_text(parent_id, "First prompt"),
        agent_text(parent_id, "First reply"),
        user_text(parent_id, "Unanswered prompt"),
    ];
    write_replay_session(&dir, parent_id, &parent_header, &initial_updates);

    let child_header = serde_json::json!({
        "sessionId": child_id,
        "cwd": cwd,
        "updatedAt": "2026-12-21T12:05:00Z",
        "_meta": {"opencode/child-session": true}
    });
    let child_updates = vec![
        user_text(child_id, "Subagent prompt"),
        agent_text(child_id, "Subagent reply"),
    ];
    write_replay_session(&dir, child_id, &child_header, &child_updates);

    let base_options = Options {
        resume: true,
        ..default_options(cwd)
    };
    let snap = replay::snapshot(acp_command(&harness, &dir, &[]), &base_options, HANG_GUARD)
        .expect("pre-run snapshot succeeds");
    assert_eq!(snap.resumed, Some((parent_id.to_owned(), 3)));

    let mut updated = initial_updates;
    updated.push(user_text(parent_id, "Second prompt"));
    updated.push(agent_text(parent_id, "Second reply"));
    let parent_header_after = serde_json::json!({
        "sessionId": parent_id,
        "cwd": cwd,
        "updatedAt": "2026-12-21T12:06:00Z",
    });
    write_replay_session(&dir, parent_id, &parent_header_after, &updated);

    let outcome = replay::run(
        acp_command(&harness, &dir, &[]),
        &base_options,
        &snap,
        HANG_GUARD,
    );
    assert!(outcome.completed && !outcome.left_out, "{outcome:?}");
    assert_eq!(outcome.session_ids, vec![parent_id.to_owned()]);
    assert_eq!(outcome.messages.len(), 3, "{outcome:?}");
    assert_valid_acp_messages(&outcome.messages);

    let text: String = outcome
        .messages
        .iter()
        .map(|m| String::from_utf8_lossy(m))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.contains("First prompt"), "{text}");
    assert!(!text.contains("Unanswered prompt"), "{text}");
    assert!(!text.contains("Subagent"), "{text}");
    assert!(text.contains("Second prompt"), "{text}");
    assert!(text.contains("Second reply"), "{text}");
}

// spec(ap trace): An unfinished replayed turn followed by another turn is recorded with stop reason `cancelled`.
// spec(ap trace): When a non-resumed run modifies an earlier persisted session, `ap` skips that session and `ap trace` says on standard error that the transcript leaves something out.
#[test]
fn replay_handles_pagination_cross_cwd_resume_reopened_prior_and_multiple_new_sessions() {
    let (_turn, harness) = turn();
    let dir = temp_dir("snapshot-selection");
    let run_cwd = "/home/agent/current";
    let other_cwd = "/home/agent/other";

    let old_other = "ses-old-other";
    let old_here = "ses-old-here";
    write_replay_session(
        &dir,
        old_other,
        &serde_json::json!({
            "sessionId": old_other,
            "cwd": other_cwd,
            "updatedAt": "2026-12-21T10:00:00Z",
        }),
        &[
            user_text(old_other, "Old other"),
            agent_text(old_other, "R0"),
        ],
    );
    write_replay_session(
        &dir,
        old_here,
        &serde_json::json!({
            "sessionId": old_here,
            "cwd": run_cwd,
            "updatedAt": "2026-12-21T11:00:00Z",
        }),
        &[user_text(old_here, "Old here"), agent_text(old_here, "R1")],
    );

    // 1. Non-resumed run with PERSIST sessions that creates/changes nothing emits empty transcript.
    let non_resume = default_options(run_cwd);
    let page_env = [("FAKE_HARNESS_LIST_PAGE_SIZE", "1")];
    let snap = replay::snapshot(
        acp_command(&harness, &dir, &page_env),
        &non_resume,
        HANG_GUARD,
    )
    .expect("paginated snapshot succeeds");
    assert_eq!(snap.prior.len(), 2);

    let noop = replay::run(
        acp_command(&harness, &dir, &page_env),
        &non_resume,
        &snap,
        HANG_GUARD,
    );
    assert!(noop.completed && !noop.left_out, "{noop:?}");
    assert!(noop.messages.is_empty() && noop.session_ids.is_empty());

    // 2. An unbaselined older session modified during a non-resumed run is skipped
    // (old turns are never duplicated) and reported via `left_out: true`.
    write_replay_session(
        &dir,
        old_here,
        &serde_json::json!({
            "sessionId": old_here,
            "cwd": run_cwd,
            "updatedAt": "2026-12-21T11:30:00Z",
        }),
        &[
            user_text(old_here, "Old here"),
            agent_text(old_here, "R1"),
            user_text(old_here, "Reopened mid-run"),
            agent_text(old_here, "R1b"),
        ],
    );
    let reopened = replay::run(
        acp_command(&harness, &dir, &page_env),
        &non_resume,
        &snap,
        HANG_GUARD,
    );
    assert!(reopened.completed && reopened.left_out, "{reopened:?}");
    assert!(reopened.messages.is_empty(), "{reopened:?}");

    // Restore old_here timestamp so it is unchanged for the multi-session check.
    write_replay_session(
        &dir,
        old_here,
        &serde_json::json!({
            "sessionId": old_here,
            "cwd": run_cwd,
            "updatedAt": "2026-12-21T11:00:00Z",
        }),
        &[user_text(old_here, "Old here"), agent_text(old_here, "R1")],
    );

    // 3. Multiple new sessions created in one run replay in chronological RFC 3339
    // order. Session A ends on an unanswered prompt; it closes with `cancelled` so
    // session B's reply does not attach to session A's prompt.
    write_replay_session(
        &dir,
        "ses-new-b",
        &serde_json::json!({
            "sessionId": "ses-new-b",
            "cwd": run_cwd,
            "updatedAt": "2026-12-21T12:00:05.123Z",
        }),
        &[
            user_text("ses-new-b", "Second new"),
            agent_text("ses-new-b", "Reply B"),
        ],
    );
    write_replay_session(
        &dir,
        "ses-new-a",
        &serde_json::json!({
            "sessionId": "ses-new-a",
            "cwd": run_cwd,
            "updatedAt": "2026-12-21T12:00:05Z",
        }),
        &[user_text("ses-new-a", "Unanswered first session")],
    );

    let multi = replay::run(
        acp_command(&harness, &dir, &page_env),
        &non_resume,
        &snap,
        HANG_GUARD,
    );
    assert!(multi.completed && !multi.left_out, "{multi:?}");
    assert_eq!(
        multi.session_ids,
        vec!["ses-new-a".to_owned(), "ses-new-b".to_owned()]
    );
    // Session A: prompt + cancelled answer (2); Session B: prompt + reply + end_turn (3).
    assert_eq!(multi.messages.len(), 5);
    let (ans_a, _) = acp::read_with_meta(&multi.messages[1]).unwrap();
    match ans_a {
        Message::Response {
            result: Ok(val), ..
        } => {
            assert_eq!(
                Answer::read(Method::Prompt, &val).unwrap(),
                Answer::Prompt {
                    stop_reason: StopReason::Cancelled
                }
            );
        }
        other => panic!("expected cancelled response for earlier session, got {other:?}"),
    }
    assert_valid_acp_messages(&multi.messages);

    // 4. Explicit --resume targeting a session from another cwd works even if
    // the ACP server filters session/list by run_cwd (hiding old_other).
    let filter_env = [("FAKE_HARNESS_LIST_FILTER_CWD", run_cwd)];
    let resume_other = Options {
        resume: true,
        target_session: Some(old_other.to_owned()),
        ..default_options(run_cwd)
    };
    let snap_other = replay::snapshot(
        acp_command(&harness, &dir, &filter_env),
        &resume_other,
        HANG_GUARD,
    )
    .expect("direct target snapshot succeeds even when hidden from session/list");
    assert_eq!(snap_other.resumed, Some((old_other.to_owned(), 2)));

    write_replay_session(
        &dir,
        old_other,
        &serde_json::json!({
            "sessionId": old_other,
            "cwd": other_cwd,
            "updatedAt": "2026-12-21T13:00:00Z",
        }),
        &[
            user_text(old_other, "Old other"),
            agent_text(old_other, "R0"),
            user_text(old_other, "Added after resume"),
            agent_text(old_other, "R-new"),
        ],
    );
    let resumed_other = replay::run(
        acp_command(&harness, &dir, &filter_env),
        &resume_other,
        &snap_other,
        HANG_GUARD,
    );
    assert!(
        resumed_other.completed && !resumed_other.left_out,
        "{resumed_other:?}"
    );
    assert_eq!(resumed_other.session_ids, vec![old_other.to_owned()]);
    assert_eq!(resumed_other.messages.len(), 3);
    let body = String::from_utf8_lossy(&resumed_other.messages[0]);
    assert!(body.contains("Added after resume"), "{body}");
    assert_valid_acp_messages(&resumed_other.messages);
}

// spec(ap trace): A replayed turn that finished without a harness stop reason is recorded with stop reason `end_turn`, while the run's last turn has no answer if it has no agent update or an unfinished tool call.
#[test]
fn replay_omits_answer_for_cut_short_last_turn_and_records_end_turn_for_finished_turns() {
    let (_turn, harness) = turn();
    let dir = temp_dir("cut-short");
    let cwd = "/home/agent/work";

    let sid1 = "ses-no-reply";
    write_replay_session(
        &dir,
        sid1,
        &serde_json::json!({"sessionId": sid1, "cwd": cwd, "updatedAt": "2026-12-21T12:00:00Z"}),
        &[
            user_text(sid1, "Finished"),
            agent_text(sid1, "Done"),
            user_text(sid1, "Cut off before reply"),
        ],
    );
    let out1 = replay::run(
        acp_command(&harness, &dir, &[]),
        &Options {
            target_session: Some(sid1.to_owned()),
            ..default_options(cwd)
        },
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(out1.completed && !out1.left_out, "{out1:?}");
    assert_eq!(out1.messages.len(), 4);
    assert!(matches!(
        acp::read(&out1.messages[2]).unwrap(),
        Message::Response { result: Ok(_), .. }
    ));
    assert!(matches!(
        acp::read(&out1.messages[3]).unwrap(),
        Message::Request {
            request: Request::Prompt { .. },
            ..
        }
    ));
    assert_valid_acp_messages(&out1.messages);

    let sid2 = "ses-open-tool";
    write_replay_session(
        &dir,
        sid2,
        &serde_json::json!({"sessionId": sid2, "cwd": cwd, "updatedAt": "2026-12-21T12:01:00Z"}),
        &[
            user_text(sid2, "Run tool"),
            update_msg(
                sid2,
                serde_json::json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-open",
                    "title": "Long command",
                    "kind": "execute",
                    "status": "in_progress"
                }),
            ),
        ],
    );
    let out2 = replay::run(
        acp_command(&harness, &dir, &[]),
        &Options {
            target_session: Some(sid2.to_owned()),
            ..default_options(cwd)
        },
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(out2.completed && !out2.left_out, "{out2:?}");
    assert_eq!(out2.messages.len(), 2);
    assert_valid_acp_messages(&out2.messages);
}

#[test]
fn replay_marks_left_out_on_unparseable_and_oversized_updates_and_preserves_files() {
    let (_turn, harness) = turn();
    let dir = temp_dir("left-out-and-preserve");
    let cwd = "/home/agent/work";

    // 1. Unsupported content kind (image chunk) sets left_out: true.
    let sid_img = "ses-image";
    write_replay_session(
        &dir,
        sid_img,
        &serde_json::json!({"sessionId": sid_img, "cwd": cwd, "updatedAt": "2026-12-21T12:00:00Z"}),
        &[
            user_text(sid_img, "Look at this"),
            update_msg(
                sid_img,
                serde_json::json!({
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "image", "data": "AA==", "mimeType": "image/png"}
                }),
            ),
            agent_text(sid_img, "Saw it"),
        ],
    );
    let out_img = replay::run(
        acp_command(&harness, &dir, &[]),
        &Options {
            target_session: Some(sid_img.to_owned()),
            ..default_options(cwd)
        },
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(out_img.completed && out_img.left_out, "{out_img:?}");
    assert_eq!(out_img.messages.len(), 3);

    // 2. Oversized update line (> MAX_MESSAGE) sets left_out: true.
    let sid_big = "ses-oversized";
    let huge = "x".repeat(MAX_MESSAGE + 1024);
    write_replay_session(
        &dir,
        sid_big,
        &serde_json::json!({"sessionId": sid_big, "cwd": cwd, "updatedAt": "2026-12-21T12:01:00Z"}),
        &[
            user_text(sid_big, "Hi"),
            agent_text(sid_big, &huge),
            agent_text(sid_big, "After huge"),
        ],
    );
    let out_big = replay::run(
        acp_command(&harness, &dir, &[]),
        &Options {
            target_session: Some(sid_big.to_owned()),
            ..default_options(cwd)
        },
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(out_big.completed && out_big.left_out, "{out_big:?}");
    assert_eq!(out_big.messages.len(), 3);

    // 3. `preserve_files` restores an existing file overwritten by the ACP server
    // and deletes a newly created file that did not exist before the pass.
    let existing = dir.join("acp-auth-state.json");
    let original = br#"{"methodId":"google-login"}"#;
    fs::write(&existing, original).unwrap();
    let opts_restore = Options {
        target_session: Some(sid_img.to_owned()),
        preserve_files: vec![existing.clone()],
        ..default_options(cwd)
    };
    let res = replay::run(
        acp_command(
            &harness,
            &dir,
            &[("FAKE_HARNESS_ACP_WRITE_FILE", existing.to_str().unwrap())],
        ),
        &opts_restore,
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(res.completed, "{res:?}");
    assert_eq!(fs::read(&existing).unwrap(), original);

    let absent = dir.join("nested").join("created-by-replay.json");
    assert!(!absent.exists());
    let opts_remove = Options {
        target_session: Some(sid_img.to_owned()),
        preserve_files: vec![absent.clone()],
        ..default_options(cwd)
    };
    fs::create_dir_all(absent.parent().unwrap()).unwrap();
    let res2 = replay::run(
        acp_command(
            &harness,
            &dir,
            &[("FAKE_HARNESS_ACP_WRITE_FILE", absent.to_str().unwrap())],
        ),
        &opts_remove,
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(res2.completed, "{res2:?}");
    assert!(!absent.exists(), "created file should have been removed");

    // 4. Symlink safety: a pre-existing symlink is left alone (its target is
    // untouched), and a regular file replaced by a symlink during replay is
    // restored by rename without touching the symlink's target.
    let outside = dir.join("outside-target.txt");
    fs::write(&outside, b"secret-root-data").unwrap();
    let pre_link = dir.join("pre-existing-link");
    std::os::unix::fs::symlink(&outside, &pre_link).unwrap();
    let res_link = replay::run(
        acp_command(&harness, &dir, &[]),
        &Options {
            target_session: Some(sid_img.to_owned()),
            preserve_files: vec![pre_link.clone()],
            ..default_options(cwd)
        },
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(res_link.completed, "{res_link:?}");
    assert!(
        fs::symlink_metadata(&pre_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&outside).unwrap(), b"secret-root-data");

    // Regular file replaced with a symlink during the pass: capture original,
    // swap to symlink via shell wrapper, verify restore replaces symlink by
    // rename and leaves `outside` untouched.
    let swapped = dir.join("swapped-to-symlink");
    fs::write(&swapped, b"original-auth").unwrap();
    let swap_script = dir.join("swap-and-acp.sh");
    fs::write(
        &swap_script,
        format!(
            "#!/bin/sh\nrm -f '{}'\nln -s '{}' '{}'\nexec '{}' acp\n",
            swapped.display(),
            outside.display(),
            swapped.display(),
            harness.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&swap_script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut swap_cmd = Command::new(&swap_script);
    swap_cmd.env_clear().env("FAKE_HARNESS_REPLAY_DIR", &dir);
    let res_swap = replay::run(
        swap_cmd,
        &Options {
            target_session: Some(sid_img.to_owned()),
            preserve_files: vec![swapped.clone()],
            ..default_options(cwd)
        },
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(res_swap.completed, "{res_swap:?}");
    assert!(
        !fs::symlink_metadata(&swapped)
            .unwrap()
            .file_type()
            .is_symlink(),
        "symlink should have been replaced by regular file"
    );
    assert_eq!(fs::read(&swapped).unwrap(), b"original-auth");
    assert_eq!(fs::read(&outside).unwrap(), b"secret-root-data");

    // 5. Parent-directory symlink safety: a pre-existing parent symlink is left
    // alone (even when the file behind it changes during replay, nothing is
    // restored through the symlink), and a real parent directory swapped for a
    // symlink during replay restores the original inside the real directory
    // without touching the symlink target directory.
    let outside_dir = dir.join("outside-dir");
    fs::create_dir_all(&outside_dir).unwrap();
    let outside_dir_file = outside_dir.join("state.json");
    fs::write(&outside_dir_file, b"untouched-dir-secret").unwrap();
    let parent_link = dir.join("parent-link");
    std::os::unix::fs::symlink(&outside_dir, &parent_link).unwrap();
    let res_parent_pre = replay::run(
        acp_command(
            &harness,
            &dir,
            &[(
                "FAKE_HARNESS_ACP_WRITE_FILE",
                outside_dir_file.to_str().unwrap(),
            )],
        ),
        &Options {
            target_session: Some(sid_img.to_owned()),
            preserve_files: vec![parent_link.join("state.json")],
            ..default_options(cwd)
        },
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(res_parent_pre.completed, "{res_parent_pre:?}");
    assert_eq!(
        fs::read(&outside_dir_file).unwrap(),
        br#"{"methodId":"gemini-api-key"}"#
    );
    fs::write(&outside_dir_file, b"untouched-dir-secret").unwrap();

    let real_parent = dir.join("real-parent");
    let moved_parent = dir.join("moved-parent");
    fs::create_dir_all(&real_parent).unwrap();
    fs::write(real_parent.join("state.json"), b"real-original").unwrap();
    let parent_swap_script = dir.join("swap-parent.sh");
    fs::write(
        &parent_swap_script,
        format!(
            "#!/bin/sh\nprintf 'mutated' > '{}/state.json'\nmv '{}' '{}'\nln -s '{}' '{}'\nexec '{}' acp\n",
            real_parent.display(),
            real_parent.display(),
            moved_parent.display(),
            outside_dir.display(),
            real_parent.display(),
            harness.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&parent_swap_script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut parent_swap_cmd = Command::new(&parent_swap_script);
    parent_swap_cmd
        .env_clear()
        .env("FAKE_HARNESS_REPLAY_DIR", &dir);
    let res_parent_swap = replay::run(
        parent_swap_cmd,
        &Options {
            target_session: Some(sid_img.to_owned()),
            preserve_files: vec![real_parent.join("state.json")],
            ..default_options(cwd)
        },
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(res_parent_swap.completed, "{res_parent_swap:?}");
    assert_eq!(
        fs::read(&outside_dir_file).unwrap(),
        b"untouched-dir-secret"
    );
    assert_eq!(
        fs::read(moved_parent.join("state.json")).unwrap(),
        b"real-original"
    );

    // 6. FIFO at preserve_files path must neither hang capture nor be removed.
    let fifo = dir.join("trap.fifo");
    let mkfifo = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(mkfifo.success());
    let res_fifo = replay::run(
        acp_command(&harness, &dir, &[]),
        &Options {
            target_session: Some(sid_img.to_owned()),
            preserve_files: vec![fifo.clone()],
            ..default_options(cwd)
        },
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(res_fifo.completed, "{res_fifo:?}");
    assert!(
        fs::symlink_metadata(&fifo).is_ok(),
        "FIFO should stay intact"
    );
}

// spec(ap trace): A transcript replayed through a harness's ACP server gives each replay pass at most 8 seconds and ends early on `ap stop`, so a stalled server can't hang the run.
#[test]
fn replay_enforces_time_limit_aborts_on_stop_handles_early_exit_and_kills_child_processes() {
    assert_eq!(replay::TIMEOUT, Duration::from_secs(8));

    let (_turn, harness) = turn();
    let dir = temp_dir("faults");
    let cwd = "/home/agent/work";
    let sid = "ses-fault";
    let header = serde_json::json!({
        "sessionId": sid,
        "cwd": cwd,
        "updatedAt": "2026-12-21T12:00:00Z",
    });
    let updates = vec![user_text(sid, "Hello"), agent_text(sid, "World")];
    write_replay_session(&dir, sid, &header, &updates);

    let options = Options {
        auth_method: Some("gemini-api-key".to_owned()),
        ..default_options(cwd)
    };

    // 1. Stall timeout finishes cleanly within the bounded time limit without
    // assuming how fast the server boots under load.
    let started = Instant::now();
    let stalled: Outcome = replay::run(
        acp_command(&harness, &dir, &[("FAKE_HARNESS_REPLAY_STALL", "load")]),
        &options,
        &Snapshot::empty(),
        Duration::from_millis(200),
    );
    assert!(!stalled.completed && stalled.left_out, "{stalled:?}");
    assert!(started.elapsed() < HANG_GUARD);

    // 2. Deterministic stop cancellation: background thread waits for the stall
    // marker and only then triggers stop, proving replay aborts at the stage.
    let stop_mark = dir.join("stall-stop.mark");
    let stop_mark_str = stop_mark.to_str().unwrap();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let watcher_flag = Arc::clone(&stop_flag);
    let watcher_mark = stop_mark.clone();
    let watcher = thread::spawn(move || {
        let limit = Instant::now() + HANG_GUARD;
        while !watcher_mark.exists() && Instant::now() < limit {
            #[expect(
                clippy::disallowed_methods,
                reason = "waits for fake-harness to write its stall marker before signalling stop"
            )]
            thread::sleep(Duration::from_millis(5));
        }
        watcher_flag.store(true, Ordering::SeqCst);
    });
    let stopped_flag = Arc::clone(&stop_flag);
    let stopped = replay::run_with_stop(
        acp_command(
            &harness,
            &dir,
            &[
                ("FAKE_HARNESS_REPLAY_STALL", "after_chunk"),
                ("FAKE_HARNESS_STALL_MARK", stop_mark_str),
            ],
        ),
        &options,
        &Snapshot::empty(),
        HANG_GUARD,
        move || stopped_flag.load(Ordering::SeqCst),
    );
    watcher.join().unwrap();
    assert!(stop_mark.exists());
    assert!(!stopped.completed && stopped.left_out, "{stopped:?}");

    // 3. Early exits at every stage (including authenticate) finish cleanly with left_out: true.
    for point in ["initialize", "authenticate", "list", "load", "after_chunk"] {
        let early = replay::run(
            acp_command(
                &harness,
                &dir,
                &[
                    ("FAKE_HARNESS_AUTH_METHODS", "gemini-api-key"),
                    ("FAKE_HARNESS_REPLAY_EXIT_EARLY", point),
                ],
            ),
            &options,
            &Snapshot::empty(),
            HANG_GUARD,
        );
        assert!(
            !early.completed && early.left_out,
            "point {point}: {early:?}"
        );
    }

    // 4. Surviving child processes spawned by the ACP server are killed even after a clean exit.
    let pid_file = dir.join("child.pid");
    let pid_file_str = pid_file.to_str().unwrap();
    let with_child = replay::run(
        acp_command(
            &harness,
            &dir,
            &[("FAKE_HARNESS_ACP_SPAWN_CHILD", pid_file_str)],
        ),
        &options,
        &Snapshot::empty(),
        HANG_GUARD,
    );
    assert!(with_child.completed, "{with_child:?}");
    let child_pid: u32 = fs::read_to_string(&pid_file)
        .expect("server recorded spawned child PID")
        .trim()
        .parse()
        .unwrap();
    let reap_limit = Instant::now() + HANG_GUARD;
    while linux::terminate(child_pid).is_ok() && Instant::now() < reap_limit {
        #[expect(
            clippy::disallowed_methods,
            reason = "waits for the SIGKILLed child process to vanish from the process table"
        )]
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        linux::terminate(child_pid).is_err(),
        "spawned child {child_pid} outlived the ACP server"
    );
}

/// Plays a golden file in `tests/golden/<harness>/<name>.txt` through
/// [`Replayer`], returning the emitted ACP transcript messages and outcome.
/// Lines prefixed with `<tag>> ` are fed as stdout from the ACP server;
/// indented lines (`  to <tag>: ` and `  to host: `) are compared against what
/// [`Replayer`] sends and emits (or written when `AP_BLESS` is set).
fn play_golden(
    harness: &str,
    tag: &str,
    name: &str,
    options: Options,
    snapshot: Snapshot,
) -> (Vec<Vec<u8>>, Outcome) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(harness)
        .join(format!("{name}.txt"));
    let expected = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{name}: {error}"));
    let prefix = format!("{tag}> ");
    let (mut replayer, initial) = Replayer::new_replay(options, snapshot);
    let mut emitted = Vec::new();
    let mut played = String::new();
    let mut wrote_initial = false;
    let push_to_server = |buf: &mut String, lines: Vec<Vec<u8>>| {
        for line in lines {
            let text = String::from_utf8(line).unwrap();
            let text = text.strip_suffix('\n').unwrap_or(&text);
            assert!(!text.contains('\n'), "{text}");
            buf.push_str(&format!("  to {tag}: {text}\n"));
        }
    };
    let push_to_host = |buf: &mut String, all: &mut Vec<Vec<u8>>, added: Vec<Vec<u8>>| {
        for msg in added {
            let text = String::from_utf8(msg.clone()).unwrap();
            assert!(!text.contains('\n'), "{text}");
            buf.push_str(&format!("  to host: {text}\n"));
            all.push(msg);
        }
    };
    for line in expected.lines().filter(|line| !line.starts_with("  ")) {
        if !wrote_initial && !line.starts_with('#') {
            push_to_server(&mut played, initial.clone());
            wrote_initial = true;
        }
        played.push_str(line);
        played.push('\n');
        if let Some(raw) = line.strip_prefix(&prefix) {
            let mut step_emitted = Vec::new();
            let sent = replayer.feed(format!("{raw}\n").as_bytes(), &mut |msg| {
                step_emitted.push(msg);
                true
            });
            push_to_server(&mut played, sent);
            push_to_host(&mut played, &mut emitted, step_emitted);
        }
    }
    if !wrote_initial {
        push_to_server(&mut played, initial);
    }
    let mut final_emitted = Vec::new();
    replayer.flush_final(&mut |msg| {
        final_emitted.push(msg);
        true
    });
    push_to_host(&mut played, &mut emitted, final_emitted);
    let outcome = replayer.into_outcome();

    if std::env::var_os("AP_BLESS").is_some() {
        fs::write(&path, &played).unwrap();
    }
    assert_eq!(played, expected, "{name} differs from its golden file");
    (emitted, outcome)
}

// spec(ap trace): | `antigravity` | `agy acp` `session/list` and `session/load` run offline in the guest after `agy` exits, reading `<id>.db` under `~/.gemini/antigravity-cli/conversations/` (see [PERSIST](#persist)); requires `authenticate` (`gemini-api-key`) with a `GEMINI_API_KEY` (a placeholder works offline with no sign-in), replays `user_message_chunk`, `agent_thought_chunk`, `tool_call` (one update per call with final status, locations, input, output, and `diff` for file edits), and `agent_message_chunk`, and replays the whole conversation from turn 1 including on `--resume` | None (prints `-`): `session/load` emits no `usage_update` and no token counts | None (prints `-`): `session/load` returns `agy acp`'s default model in `models.currentModelId` and `configOptions` rather than the model the run used | None (prints `-`) | None (`session/load` emits no per-turn stop reason; an executor error such as exhausted output-token retries replays as an `agent_message_chunk`) | The transcript while active or if killed before exit (replay runs only after `agy` exits); original per-message timestamps (`session/list` carries only a session-level `updatedAt`); subagent turns (each subagent keeps its own `.db` hidden from `session/list`; the parent replay keeps only the `invoke_subagent` `tool_call` with no output); `plan` updates (`update_steps` replays as a `tool_call`); tool-call progress updates before completion. Nothing is left out of earlier turns on compaction: compacted turns replay in full, while the compaction checkpoint summary itself is omitted |
#[test]
fn antigravity_golden_replays_pass_acp_schema_and_sdk_checks() {
    let agy_options = |resume: bool, target: Option<&str>| Options {
        cwd: "/home/agent/work".to_owned(),
        auth_method: Some("gemini-api-key".to_owned()),
        read_model: false,
        resume,
        target_session: target.map(str::to_owned),
        preserve_files: Vec::new(),
    };

    // 1. Headless run with `write_file` (diff, locations, rawInput, rawOutput, completed).
    let (write_msgs, write_out) = play_golden(
        "antigravity",
        "agy",
        "headless-write-file",
        agy_options(false, None),
        Snapshot::empty(),
    );
    assert!(write_out.completed && !write_out.left_out, "{write_out:?}");
    assert_eq!(
        write_out.session_ids,
        vec!["c43eb222-24ed-49e8-89c6-db1346ec0da0".to_owned()]
    );
    assert_valid_acp_messages(&write_msgs);
    assert_eq!(write_msgs.len(), 4);
    assert!(matches!(
        acp::read(&write_msgs[1]).unwrap(),
        Message::Notification(Notification::Update {
            update: SessionUpdate::ToolCall(ref call),
            ..
        }) if call.kind == ToolKind::Edit
            && call.status == ToolStatus::Completed
            && call.locations.len() == 1
            && call.locations[0].path == "/home/agent/work/hello.txt"
            && matches!(
                call.content.as_slice(),
                [ToolContent::Diff { path, old_text: None, new_text }]
                    if path == "/home/agent/work/hello.txt" && new_text == "hello from agy\n"
            )
    ));
    let (answer, meta) = acp::read_with_meta(&write_msgs[3]).unwrap();
    assert_eq!(meta.usage, None);
    assert_eq!(meta.model, None);
    assert!(matches!(
        answer,
        Message::Response { result: Ok(val), .. }
            if Answer::read(Method::Prompt, &val).unwrap()
                == Answer::Prompt { stop_reason: StopReason::EndTurn }
    ));

    // 2. Headless run with `run_command` (execute, text output, rawInput, rawOutput).
    let (cmd_msgs, cmd_out) = play_golden(
        "antigravity",
        "agy",
        "headless-run-command",
        agy_options(false, None),
        Snapshot::empty(),
    );
    assert!(cmd_out.completed && !cmd_out.left_out, "{cmd_out:?}");
    assert_valid_acp_messages(&cmd_msgs);
    assert_eq!(cmd_msgs.len(), 4);
    assert!(matches!(
        acp::read(&cmd_msgs[1]).unwrap(),
        Message::Notification(Notification::Update {
            update: SessionUpdate::ToolCall(ref call),
            ..
        }) if call.kind == ToolKind::Execute
            && call.status == ToolStatus::Completed
            && call.title == "echo resumed-ok"
    ));

    // 3. Resumed run: `agy acp` replays from turn 1 (3 prior updates), reader emits only turn 2.
    let sid = "c43eb222-24ed-49e8-89c6-db1346ec0da0";
    let snapshot = Snapshot {
        prior: BTreeMap::from([(sid.to_owned(), Some("2026-12-21T21:18:16Z".to_owned()))]),
        resumed: Some((sid.to_owned(), 3)),
    };
    let (resume_msgs, resume_out) = play_golden(
        "antigravity",
        "agy",
        "resume",
        agy_options(true, Some(sid)),
        snapshot,
    );
    assert!(
        resume_out.completed && !resume_out.left_out,
        "{resume_out:?}"
    );
    assert_valid_acp_messages(&resume_msgs);
    assert_eq!(resume_msgs.len(), 3);
    assert!(matches!(
        acp::read(&resume_msgs[0]).unwrap(),
        Message::Request {
            request: Request::Prompt { ref prompt, .. },
            ..
        } if prompt == &[Content::Text("Follow up.".to_owned())]
    ));
}
