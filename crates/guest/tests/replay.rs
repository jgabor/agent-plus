//! The shared ACP-replaying transcript reader, tested against `fake-harness`
//! in ACP mode (`session/list` and `session/load`) with no VM, and validated
//! against `crates/acp`'s published JSON schema and the `agent-client-protocol`
//! Rust SDK.
//!
//! What the real Antigravity and OpenCode replay is in `golden/antigravity/` and
//! `golden/opencode/`.
//!
//! Its tests read `crates/guest/tests/golden/antigravity/`,
//! `crates/guest/tests/golden/opencode/`, and
//! `crates/acp/tests/schema/schema.json`.

#![cfg(target_os = "linux")]

#[path = "../../t1/src/guest_binary.rs"]
#[allow(dead_code, reason = "the checks here build only the fake harness")]
mod guest_binary;
#[path = "../../t1/src/target.rs"]
mod target;
#[path = "../../acp/tests/theirs/mod.rs"]
mod theirs;

use acp::{
    Answer, Content, MAX_MESSAGE, Message, Method, Notification, Request, SessionUpdate, StopReason,
};
use guest::replay::{self, Options, Outcome, Snapshot};
use serde_json::Value as Json;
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
    let dir = target::tmp().join("replay").join(name);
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

/// Checks that `snapshot` has a resumed session `id`, which replayed as many
/// `updates` and gave its prompts no ID.
fn assert_resumed(snapshot: &Snapshot, id: &str, updates: usize) {
    let resumed = snapshot.resumed.as_ref().expect("a resumed session");
    assert_eq!((resumed.id.as_str(), resumed.updates.len()), (id, updates));
    assert!(
        resumed.prompts.is_empty() && resumed.unread == 0,
        "{resumed:?}"
    );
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

/// A prompt as OpenCode replays it, with the ID of its message.
fn user_message(session_id: &str, id: &str, content: Json) -> Json {
    update_msg(
        session_id,
        serde_json::json!({
            "sessionUpdate": "user_message_chunk",
            "messageId": id,
            "content": content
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

/// What OpenCode replays where it compacted a session.
fn compaction(session_id: &str) -> Json {
    update_msg(
        session_id,
        serde_json::json!({
            "sessionUpdate": "session_info_update",
            "_meta": {"opencode/compaction": {"status": "completed"}}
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
    let path = target::workspace().join("crates/acp/tests/schema/schema.json");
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
        // Known notifications that are no part of a turn are skipped without
        // setting left_out.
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
    // answer (6), turn 2: prompt + agent_msg + answer (3).
    assert_eq!(
        outcome.messages.len(),
        9,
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

    let (ans1, meta1) = acp::read_with_meta(&outcome.messages[5]).unwrap();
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
        acp::read(&outcome.messages[6]).unwrap(),
        Message::Request {
            request: Request::Prompt { ref prompt, .. },
            ..
        } if prompt == &[Content::Text("Follow up.".to_owned())]
    ));
    assert!(matches!(
        acp::read(&outcome.messages[7]).unwrap(),
        Message::Notification(Notification::Update {
            update: SessionUpdate::AgentMessage(Content::Text(ref t)),
            ..
        }) if t == "Done."
    ));
    assert!(matches!(
        acp::read(&outcome.messages[8]).unwrap(),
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
        // Counted neither here nor in the replay.
        compaction(parent_id),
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
    assert_resumed(&snap, parent_id, 3);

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

/// The messages of a run that resumed the session `sid`, and whether something
/// was left out. The session replayed `before` ahead of the run, and replays
/// `after` since. Its last update is `minutes` newer.
fn replay_resumed(
    harness: &Path,
    dir: &Path,
    sid: &str,
    before: &[Json],
    after: &[Json],
    minutes: i32,
) -> (Vec<String>, bool) {
    let options = Options {
        resume: true,
        ..default_options("/home/agent/work")
    };
    let write = |minute: i32, updates: &[Json]| {
        let header = serde_json::json!({
            "sessionId": sid,
            "cwd": "/home/agent/work",
            "updatedAt": format!("2026-12-21T12:{minute:02}:00Z"),
        });
        write_replay_session(dir, sid, &header, updates);
    };
    write(30, before);
    let snapshot = replay::snapshot(acp_command(harness, dir, &[]), &options, HANG_GUARD)
        .expect("pre-run snapshot succeeds");
    write(30 + minutes, after);
    let command = acp_command(harness, dir, &[]);
    let outcome = replay::run(command, &options, &snapshot, HANG_GUARD);
    assert!(outcome.completed, "{outcome:?}");
    assert_valid_acp_messages(&outcome.messages);
    let messages = (outcome.messages.iter())
        .map(|message| String::from_utf8_lossy(message).into_owned())
        .collect();
    (messages, outcome.left_out)
}

// spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
#[test]
fn replay_keeps_the_new_turns_of_a_resumed_session_that_lost_an_earlier_one() {
    let (_turn, harness) = turn();
    let dir = temp_dir("resume-undo");
    let sid = "ses-undo";
    let text = |text: &str| serde_json::json!({"type": "text", "text": text});
    let image = serde_json::json!({"type": "image", "data": "", "mimeType": "image/png"});
    let turn_of = |id: &str| {
        [
            user_message(sid, id, text(&format!("Prompt {id}"))),
            agent_text(sid, &format!("Reply {id}")),
        ]
    };
    let [kept, undone, undone_too, new] = ["kept", "undone", "undone too", "new"].map(turn_of);
    // `acp` can't read an image, which came before the run.
    let old_image = user_message(sid, "kept", image.clone());
    let kept = [kept[0].clone(), old_image, kept[1].clone()];
    let before = [&kept[..], &undone, &undone_too].concat();
    let replay = |updates: &[Json]| replay_resumed(&harness, &dir, sid, &before, updates, 1);

    // The replay is shorter than the one before the run.
    let (messages, left_out) = replay(&[&kept[..], &new].concat());
    assert!(!left_out, "{messages:?}");
    let [prompt, reply, _answer] = &messages[..] else {
        panic!("{messages:?}");
    };
    assert!(prompt.contains("Prompt new"), "{prompt}");
    assert!(reply.contains("Reply new"), "{reply}");

    // Without a new prompt, the run added nothing.
    assert_eq!(replay(&kept), (Vec::new(), false));

    // A part of a new prompt that `acp` can't read is reported.
    let new_image = user_message(sid, "new", image);
    let with_image = [new[0].clone(), new_image, new[1].clone()];
    let (messages, left_out) = replay(&[&kept[..], &with_image].concat());
    assert!(left_out, "{messages:?}");
    assert_eq!(messages.len(), 3, "{messages:?}");

    // So is one that follows every earlier update, without a new prompt.
    let unread = serde_json::json!({"sessionUpdate": "agent_message_chunk", "content": {}});
    let longer = [&kept[..], &undone, &undone_too, &[update_msg(sid, unread)]].concat();
    assert_eq!(replay(&longer), (Vec::new(), true));
}

// spec(ap trace under Antigravity): So the turns that a resumed run added are those from the first one that Antigravity didn't replay the same before the run, also after you rewind the conversation with `/rewind`.
// spec(ap trace under Antigravity): When you rewind the conversation and a turn comes out exactly as the one it replaced, the transcript leaves that turn out.
// spec(ap trace under Antigravity): If the run added no other turn, `ap trace` then says on standard error that the transcript leaves something out.
#[test]
fn replay_keeps_the_new_turns_after_a_rewind_when_prompts_have_no_id() {
    let (_turn, harness) = turn();
    let dir = temp_dir("resume-rewind");
    let sid = "ses-rewind";
    let said = |name: &str| {
        vec![
            user_text(sid, &format!("Prompt {name}")),
            agent_text(sid, &format!("Reply {name}")),
        ]
    };
    // Every call has an ID of its own, also when nothing else is new.
    let called = |id: &str| {
        let call = serde_json::json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": "ls",
            "kind": "execute",
            "status": "completed",
        });
        let [part, more] = ["Part one, ", "part two"].map(|text| user_text(sid, text));
        let thought = agent_text(sid, "I'll look.");
        vec![part, more, thought, update_msg(sid, call)]
    };
    let [one, two, three, new] = ["one", "two", "three", "new"].map(said);
    let before = [one.clone(), called("call-1"), two.clone(), three.clone()].concat();
    let replay =
        |after: &[Json], minutes| replay_resumed(&harness, &dir, sid, &before, after, minutes);
    let prompts = |messages: &[String]| -> Vec<String> {
        (messages.iter())
            .filter_map(|message| {
                serde_json::from_str::<Json>(message)
                    .unwrap()
                    .pointer("/params/prompt/0/text")
                    .cloned()
            })
            .map(|text| text.as_str().unwrap().to_owned())
            .collect()
    };

    // The replay is shorter than the one before the run, or as long, or longer.
    let first = [one.clone(), called("call-1")].concat();
    for more in [
        vec![],
        vec![two.clone()],
        vec![two.clone(), three.clone(), one.clone()],
    ] {
        let after = [&first[..], &new, &more.concat()].concat();
        let (messages, left_out) = replay(&after, 1);
        assert!(!left_out, "{messages:?}");
        assert_eq!(messages.len(), 3 * (1 + more.len()), "{messages:?}");
        assert_eq!(prompts(&messages)[0], "Prompt new");
    }

    // A prompt that you send again makes a new turn, which starts as the old.
    let (messages, left_out) = replay(&[one.clone(), called("call-2")].concat(), 1);
    assert!(!left_out, "{messages:?}");
    assert_eq!(prompts(&messages), ["Part one, part two"]);
    assert_eq!(messages.len(), 4, "{messages:?}");
    assert!(messages[2].contains("call-2"), "{messages:?}");

    // So does one whose later part is another, also if `acp` can't read it.
    let image = serde_json::json!({"type": "image", "data": "", "mimeType": "image/png"});
    let image = serde_json::json!({"sessionUpdate": "user_message_chunk", "content": image});
    let part = called("call-1")[0].clone();
    for (other, text, is_unread) in [
        (user_text(sid, "part three"), "Part one, part three", false),
        (update_msg(sid, image), "Part one, ", true),
    ] {
        let after = [&one[..], &[part.clone(), other, agent_text(sid, "Reply")]].concat();
        let (messages, left_out) = replay(&after, 1);
        assert_eq!(left_out, is_unread, "{messages:?}");
        assert_eq!(prompts(&messages), [text]);
        assert_eq!(messages.len(), 3, "{messages:?}");
    }

    // So does one that got no answer before the run.
    let asked = [one.clone(), vec![two[0].clone()]].concat();
    let answered = [one.clone(), two.clone()].concat();
    let (messages, left_out) = replay_resumed(&harness, &dir, sid, &asked, &answered, 1);
    assert!(!left_out, "{messages:?}");
    assert_eq!(prompts(&messages), ["Prompt two"]);
    assert_eq!(messages.len(), 3, "{messages:?}");

    // A part of a new turn that `acp` can't read is reported, also where the
    // old turn had the same.
    let unread = serde_json::json!({
        "sessionUpdate": "agent_message_chunk",
        "content": {},
        "messageId": "step-1",
    });
    let with_unread = |reply: &str| {
        vec![
            two[0].clone(),
            update_msg(sid, unread.clone()),
            agent_text(sid, reply),
        ]
    };
    let [old, new] = ["Old", "New"].map(with_unread);
    let (messages, left_out) = replay_resumed(&harness, &dir, sid, &old, &new, 1);
    assert!(left_out, "{messages:?}");
    assert_eq!(messages.len(), 3, "{messages:?}");

    // One in an earlier turn isn't.
    let after = [&old[..], &one].concat();
    let (messages, left_out) = replay_resumed(&harness, &dir, sid, &old, &after, 1);
    assert!(!left_out, "{messages:?}");
    assert_eq!(prompts(&messages), ["Prompt one"]);

    // The session goes back in time when you only rewind it.
    assert_eq!(replay(&one, -1), (Vec::new(), false));
    // It's newer when the same prompt got the same answer.
    for after in [&before, &one] {
        assert_eq!(replay(after, 1), (Vec::new(), true));
    }
}

#[test]
fn the_session_that_a_run_resumes_is_the_first_line_of_the_command_that_finds_it() {
    let (_turn, _) = turn();
    let find = |script: &str, timeout, stopped: bool| {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        replay::find_session(command, timeout, || stopped)
    };
    let id = Some("ses_1".to_owned());
    assert_eq!(find("echo ses_1; echo more", HANG_GUARD, false), id);
    // As when there is no session, and then the run fails too.
    for finds_none in ["exit 125", "printf ses_1", "echo"] {
        assert_eq!(find(finds_none, HANG_GUARD, false), None, "{finds_none}");
    }
    let started = Instant::now();
    let hangs = "exec sleep 600";
    assert_eq!(find(hangs, Duration::from_millis(50), false), None);
    assert_eq!(find(hangs, HANG_GUARD, true), None);
    assert!(started.elapsed() < HANG_GUARD);
}

// spec(ap trace across harnesses): An unfinished replayed turn followed by another turn is recorded with stop reason `cancelled`.
// spec(ap trace across harnesses): When a non-resumed run modifies an earlier persisted session, `ap` skips that session and `ap trace` says on standard error that the transcript leaves something out.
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
    // order. Session A ends on an unanswered prompt, after which the harness only
    // marks a compaction; it closes with `cancelled` so session B's reply does not
    // attach to session A's prompt.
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
        &[
            user_text("ses-new-a", "Unanswered first session"),
            compaction("ses-new-a"),
        ],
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
    assert_resumed(&snap_other, old_other, 2);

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

// spec(ap trace across harnesses): Where a transcript holds several replayed sessions, they come one after another, from the earliest `updatedAt` that the harness's `session/list` gives to the latest, whatever the UTC offset of each.
// spec(ap trace across harnesses): A session that `session/list` gives no `updatedAt` comes before every one that has it.
// spec(ap trace across harnesses): A session whose `updatedAt` isn't a valid RFC 3339 time comes before every one whose `updatedAt` is, and several of them are in the byte order of that text.
// spec(ap trace across harnesses): Replayed sessions that these rules leave level are in the byte order of their IDs.
#[test]
fn replayed_sessions_come_in_the_order_of_their_updated_at() {
    let (_turn, harness) = turn();
    let dir = temp_dir("session-order");
    let cwd = "/home/agent/work";
    let write = |id: &str, cwd: &str, updated_at: Option<&str>, turns: &[&str]| {
        let mut header = serde_json::json!({"sessionId": id, "cwd": cwd});
        if let Some(updated_at) = updated_at {
            header["updatedAt"] = updated_at.into();
        }
        let updates: Vec<_> = (turns.iter())
            .flat_map(|turn| {
                [
                    user_text(id, &format!("Prompt {turn}")),
                    agent_text(id, &format!("Reply {turn}")),
                ]
            })
            .collect();
        write_replay_session(&dir, id, &header, &updates);
    };

    // The run resumes a session of another directory, so `session/list` leaves
    // it out.
    let resumed = "ses-5-resumed";
    let elsewhere = "/home/agent/other";
    let late = Some("2026-12-21T23:00:00Z");
    write(resumed, elsewhere, late, &["earlier"]);
    let options = Options {
        resume: true,
        target_session: Some(resumed.to_owned()),
        ..default_options(cwd)
    };
    let command = || acp_command(&harness, &dir, &[("FAKE_HARNESS_LIST_FILTER_CWD", cwd)]);
    let snapshot =
        replay::snapshot(command(), &options, HANG_GUARD).expect("pre-run snapshot succeeds");
    write(resumed, elsewhere, late, &["earlier", resumed]);

    // In the order that the transcript has them, after the resumed one.
    let new = [
        ("ses-6-undated", None),
        ("ses-4-no-offset", Some("2026-12-21T09:00:00")),
        ("ses-3-upper", Some("Yesterday")),
        ("ses-3-lower", Some("today")),
        ("ses-2-offset", Some("2026-12-21T12:00:00+05:00")),
        ("ses-1-B", Some("2026-12-21T09:00:00+01:00")),
        ("ses-1-a", Some("2026-12-21T08:00:00Z")),
        ("ses-0-latest", Some("2026-12-21T08:00:00.5Z")),
    ];
    for (id, updated_at) in new {
        write(id, cwd, updated_at, &[id]);
    }

    let outcome = replay::run(command(), &options, &snapshot, HANG_GUARD);
    assert!(outcome.completed && !outcome.left_out, "{outcome:?}");
    let messages: Vec<_> = (outcome.messages.iter())
        .map(|message| String::from_utf8_lossy(message))
        .collect();
    let ids: Vec<_> = [resumed].into_iter().chain(new.map(|(id, _)| id)).collect();
    // Each turn is its prompt, its reply, and its answer.
    assert_eq!(messages.len(), 3 * ids.len(), "{messages:#?}");
    for (turn, id) in messages.chunks(3).zip(ids) {
        assert!(turn[0].contains(&format!("Prompt {id}")), "{messages:#?}");
        assert!(turn[1].contains(&format!("Reply {id}")), "{messages:#?}");
    }
}

// spec(ap trace across harnesses): A replayed turn that finished without a harness stop reason is recorded with stop reason `end_turn`, while the run's last turn has no answer if it has no agent update or an unfinished tool call.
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
            compaction(sid1),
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

#[test]
fn only_a_test_that_asks_gets_a_longer_limit() {
    for usual in [replay::BEFORE_RUN, replay::AFTER_RUN] {
        let limit = |key: &str, value: &str| replay::limit(usual, &[(key.into(), value.into())]);
        assert_eq!(replay::limit(usual, &[]), usual);
        assert_eq!(limit("SECONDS", "600"), usual);
        assert_eq!(limit(replay::TEST_SECONDS, "soon"), usual);
        // Users run a release build, which gives no run a longer one.
        let given = if cfg!(debug_assertions) {
            Duration::from_secs(600)
        } else {
            usual
        };
        assert_eq!(limit(replay::TEST_SECONDS, "600"), given);
    }
}

// spec(ap trace across harnesses): After the harness ends, the replay of the run's sessions gets at most 60 seconds, so a stalled server can't hang the run.
// spec(ap trace across harnesses): Before the harness starts, the replay of sessions from earlier runs gets at most 8 seconds, because you wait for it.
// spec(ap trace across harnesses): `ap stop` ends a replay early.
#[test]
fn replay_enforces_time_limit_aborts_on_stop_handles_early_exit_and_kills_child_processes() {
    assert_eq!(replay::AFTER_RUN, Duration::from_secs(60));
    assert_eq!(replay::BEFORE_RUN, Duration::from_secs(8));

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
    let pid_file = dir.join("children.pid");
    let pid_file_str = pid_file.to_str().unwrap();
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
                ("FAKE_HARNESS_ACP_SPAWN_CHILD", pid_file_str),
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
    assert_children_ended(&pid_file);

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
    assert_children_ended(&pid_file);
}

/// Waits until both children whose PIDs the fake harness wrote to `pid_file`
/// have ended, and removes the file. One of them has a process group of its
/// own.
fn assert_children_ended(pid_file: &Path) {
    let pids = fs::read_to_string(pid_file).expect("server recorded its children's PIDs");
    fs::remove_file(pid_file).unwrap();
    let pids: Vec<u32> = pids.lines().map(|pid| pid.parse().unwrap()).collect();
    assert_eq!(pids.len(), 2, "{pids:?}");
    let reap_limit = Instant::now() + HANG_GUARD;
    for pid in pids {
        assert_ne!(pid, 0, "the server started no child");
        while Path::new(&format!("/proc/{pid}")).exists() {
            assert!(
                Instant::now() < reap_limit,
                "child {pid} outlived the ACP server"
            );
            #[expect(
                clippy::disallowed_methods,
                reason = "waits for the SIGKILLed child process to vanish from the process table"
            )]
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// `cat` of what the harness's ACP server sent in the golden file `name`, such
/// as `antigravity/headless`, on the lines that start with the harness's
/// prompt. The replay numbers its requests from 1, as the recorded one did, so
/// the answers in the file answer them.
fn recorded(dir: &Path, name: &str) -> Command {
    let sent: String = (fs::read_to_string(golden(name)).unwrap().lines())
        .filter(|line| !line.starts_with(['#', ' ']))
        .filter_map(|line| line.split_once("> "))
        .flat_map(|(_, line)| [line, "\n"])
        .collect();
    let path = dir.join("sent");
    fs::write(&path, sent).unwrap();
    let mut command = Command::new("cat");
    command.arg(path);
    command
}

fn golden(name: &str) -> PathBuf {
    target::workspace()
        .join("crates/guest/tests/golden")
        .join(format!("{name}.txt"))
}

/// Replays the golden file `name` after `snapshot`, and checks that the
/// messages that come out are those that the file holds, which `AP_BLESS=1`
/// writes.
fn assert_golden(dir: &Path, name: &str, options: &Options, snapshot: &Snapshot) {
    let outcome = replay::run(recorded(dir, name), options, snapshot, HANG_GUARD);
    assert!(outcome.completed && !outcome.left_out, "{outcome:?}");
    assert_valid_acp_messages(&outcome.messages);
    let path = golden(name);
    let expected = fs::read_to_string(&path).unwrap();
    let mut played: String = (expected.lines())
        .filter(|line| !line.starts_with("  "))
        .flat_map(|line| [line, "\n"])
        .collect();
    for message in &outcome.messages {
        let message = std::str::from_utf8(message).unwrap();
        played.push_str(&format!("  to host: {message}\n"));
    }
    if std::env::var_os("AP_BLESS").is_some() {
        fs::write(&path, &played).unwrap();
    }
    assert_eq!(played, expected, "{name} differs from its golden file");
}

// spec(ap trace across harnesses): | `antigravity` | `agy acp` `session/list` and `session/load` run offline in the guest after `agy` exits, reading `<id>.db` under `~/.gemini/antigravity-cli/conversations/` (see [PERSIST](#persist)); requires `authenticate` (`gemini-api-key`) with a `GEMINI_API_KEY` (a placeholder works offline with no sign-in), replays `user_message_chunk`, `agent_thought_chunk`, `tool_call` (one update per call with final status, locations, input, output, and `diff` for file edits), and `agent_message_chunk`, and replays the whole conversation from turn 1 including on `--resume` | None (prints `-`): `session/load` emits no `usage_update` and no token counts | None (prints `-`): `session/load` returns `agy acp`'s default model in `models.currentModelId` and `configOptions` rather than the model the run used | None (prints `-`) | None (`session/load` emits no per-turn stop reason; an executor error such as exhausted output-token retries replays as an `agent_message_chunk`) | The transcript while active or if killed before exit (replay runs only after `agy` exits); original per-message timestamps (`session/list` carries only a session-level `updatedAt`); subagent turns (each subagent keeps its own `.db` hidden from `session/list`; the parent replay keeps only the `invoke_subagent` `tool_call` with no output); `plan` updates (`update_steps` replays as a `tool_call`); tool-call progress updates before completion. Nothing is left out of earlier turns on compaction: compacted turns replay in full, while the compaction checkpoint summary itself is omitted |
// spec(ap trace under Antigravity): Antigravity replays a prompt with no ID and no time.
// spec(ap trace under Antigravity): An image that you add to a prompt isn't in the transcript, and `ap trace` doesn't say that it's missing, because Antigravity replays only the prompt's text.
#[test]
fn replay_reads_what_antigravity_replays() {
    let (_turn, _) = turn();
    let dir = temp_dir("antigravity");
    let mut options = Options {
        auth_method: Some("gemini-api-key".to_owned()),
        ..default_options("/home/agent/work")
    };
    assert_golden(&dir, "antigravity/headless", &options, &Snapshot::empty());

    // The next run resumes that session, so the guest replays it before the
    // run too, and keeps only what the run added.
    options.resume = true;
    let snapshot = replay::snapshot(recorded(&dir, "antigravity/headless"), &options, HANG_GUARD)
        .expect("the snapshot before the run succeeds");
    assert_golden(&dir, "antigravity/resume", &options, &snapshot);

    // The run after that rewinds the session first.
    let snapshot = replay::snapshot(recorded(&dir, "antigravity/resume"), &options, HANG_GUARD)
        .expect("the snapshot before the rewind succeeds");
    assert!(snapshot.resumed.as_ref().unwrap().prompts.is_empty());
    assert_golden(&dir, "antigravity/rewind", &options, &snapshot);

    options.resume = false;
    assert_golden(&dir, "antigravity/left-out", &options, &Snapshot::empty());
    let kept = fs::read_to_string(golden("antigravity/left-out")).unwrap();
    for left_out in ["From the helper.", "What came before, in short."] {
        assert_eq!(kept.matches(left_out).count(), 1, "only the header has it");
    }

    assert_golden(&dir, "antigravity/image", &options, &Snapshot::empty());
    let kept = fs::read_to_string(golden("antigravity/image")).unwrap();
    assert_eq!(
        kept.matches("image/png").count(),
        1,
        "only the header has it"
    );
}

// spec(ap trace across harnesses): | `opencode` | `opencode acp` `session/list` and `session/load` run offline in the guest after `opencode` exits, reading `~/.local/share/opencode/opencode.db` (see [PERSIST](#persist)); requires no `authenticate` (needs at least one model in OpenCode's catalog, so free models must stay enabled when no provider is configured), replays `user_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update` (with `diff` for completed file edits), `agent_message_chunk`, and compaction `session_info_update`, and replays the whole session from turn 1 including on `--resume` | None (prints `-`): `session/load` emits no `usage_update` and no token counts | The `model`-category entry's `currentValue` in `session/load`'s `configOptions`, which names the session's last selected model (not per-turn when a session switches models) | None (prints `-`): `session/load` emits no `usage_update` and no cost, even when OpenCode's database records a session cost | None (`session/load` emits no per-turn stop reason) | The transcript while active or if killed before exit (replay runs only after `opencode` exits); original per-message timestamps (`session/list` carries only a session-level `updatedAt`); subagent turns (each subagent keeps its own child session, listed by `session/list` with `_meta["opencode/child-session"]`; the parent `session/load` keeps only the `subagent` `tool_call` and its result); `plan` updates; `diff` content on file edits when the file on disk was later deleted or changed so the stored patch no longer reverse-applies. Nothing is left out on compaction: earlier turns stay in the session and replay alongside a compaction `session_info_update` |
// spec(ap trace across harnesses): An unfinished replayed turn followed by another turn is recorded with stop reason `cancelled`.
// spec(ap trace under OpenCode): OpenCode doesn't replay whether you interrupted a turn, its run's end cut it short, or an error ended it.
// spec(ap trace under OpenCode): So, even then, the turn has stop reason `end_turn`, if the agent sent an update in it and left no tool call unfinished.
// spec(ap trace under OpenCode): A `!` command that you give OpenCode isn't in the transcript, because OpenCode doesn't replay it.
// spec(ap trace under OpenCode): The `session_info_update` with which OpenCode marks a compaction isn't in the transcript, because it is none of a turn's updates.
#[test]
fn replay_reads_what_opencode_replays() {
    let (_turn, _) = turn();
    let dir = temp_dir("opencode");
    let mut options = Options {
        read_model: true,
        ..default_options("/home/agent/work")
    };
    let empty = Snapshot::empty();
    assert_golden(&dir, "opencode/headless", &options, &empty);

    // The next run resumes that session, with another model.
    options.resume = true;
    let before = recorded(&dir, "opencode/headless");
    let snapshot = replay::snapshot(before, &options, HANG_GUARD)
        .expect("the snapshot before the run succeeds");
    assert_golden(&dir, "opencode/resume", &options, &snapshot);

    options.resume = false;
    assert_golden(&dir, "opencode/cut-short", &options, &empty);
    assert_golden(&dir, "opencode/fork", &options, &empty);
    assert_golden(&dir, "opencode/left-out", &options, &empty);
    let kept = fs::read_to_string(golden("opencode/left-out")).unwrap();
    for left_out in [
        "From the helper to its",
        "echo typed",
        "What came before, in short.",
    ] {
        assert_eq!(kept.matches(left_out).count(), 1, "only the header has it");
    }
}

// spec(ap trace under OpenCode): Where OpenCode replays half of a surrogate pair, the transcript has U+FFFD in its place.
// spec(ap trace under OpenCode): Where that makes two names in one object the same, the transcript leaves the update out, and `ap trace` says so on standard error.
#[test]
fn half_of_a_surrogate_pair_that_opencode_replays_is_replaced() {
    let (_turn, _) = turn();
    let dir = temp_dir("halves");
    let options = Options {
        read_model: true,
        ..default_options("/home/agent/work")
    };
    let empty = Snapshot::empty();
    assert_golden(&dir, "opencode/halves", &options, &empty);

    let run = |command| replay::run(command, &options, &empty, HANG_GUARD);
    let mut expected = run(recorded(&dir, "opencode/halves")).messages;
    expected.retain(|message| !message.windows(11).any(|part| part == b"\"tool_call\""));
    let command = recorded(&dir, "opencode/halves");
    let sent = fs::read_to_string(dir.join("sent")).unwrap();
    let same_names = sent.replace(r#"{"a":"\ud83d"}"#, r#"{"a\ud83d":1,"a\ud83e":2}"#);
    assert_ne!(same_names, sent);
    fs::write(dir.join("sent"), same_names).unwrap();
    let outcome = run(command);
    assert!(outcome.completed && outcome.left_out, "{outcome:?}");
    assert_eq!(outcome.messages, expected);
}

// spec(ap trace under OpenCode): A conversation that OpenCode copies into a new session, as `/fork` does, isn't in the transcript a second time.
// spec(ap trace under OpenCode): A turn that only such a copy still has, as after you undo it in the first session, isn't in the transcript either.
// spec(ap trace under OpenCode): When OpenCode answers in such a session before you prompt it there, the transcript leaves that answer out.
// spec(ap trace under OpenCode): `ap trace` says so on standard error, unless the answer has only tool calls, because OpenCode replays those with no ID.
#[test]
fn replay_leaves_out_what_opencode_copied_into_a_fork() {
    let (_turn, harness) = turn();
    let cwd = "/home/agent/work";
    let text = |text: &str| serde_json::json!({"type": "text", "text": text});
    let image = serde_json::json!({"type": "image", "data": "", "mimeType": "image/png"});
    let copied = |seq: u32| format!("msg_2bf2ffb81001N5NoxbfhbJgMJq_{seq}");
    let own = "msg_2bf2fff60001uagpj7NXjr4w4o";
    let answer = |sid: &str, id: &str, said: &str| {
        let content = text(said);
        let kind = "agent_message_chunk";
        let update =
            serde_json::json!({"sessionUpdate": kind, "messageId": id, "content": content});
        update_msg(sid, update)
    };
    let call = |sid: &str| {
        let update = serde_json::json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call",
            "title": "Early call",
            "status": "completed",
        });
        update_msg(sid, update)
    };
    let source = [
        call("ses-source"),
        answer("ses-source", "msg_a", "Early answer"),
        user_message("ses-source", "msg_b", text("Old prompt")),
        answer("ses-source", "msg_c", "Old answer"),
    ];
    // An agent can start a session with no prompt, `acp` can't read an image,
    // and a tool call has no `messageId`.
    let copies = [
        call("ses-fork"),
        answer("ses-fork", &copied(1), "Early answer"),
        user_message("ses-fork", &copied(2), text("Old prompt")),
        user_message("ses-fork", &copied(2), image),
        answer("ses-fork", &copied(3), "Old answer"),
    ];
    let new = [
        user_message("ses-fork", own, text("New prompt")),
        answer("ses-fork", "msg_d", "New answer"),
    ];
    // What a run adds that forks the session `source`, which has `kept` since.
    let replay = |resume: bool, kept: &[Json], fork: &[Json]| {
        let dir = temp_dir("fork");
        let options = Options {
            resume,
            ..default_options(cwd)
        };
        let write = |sid: &str, minute: u32, updates: &[Json]| {
            let header = serde_json::json!({
                "sessionId": sid,
                "cwd": cwd,
                "updatedAt": format!("2026-12-21T12:{minute:02}:00Z"),
            });
            write_replay_session(&dir, sid, &header, updates);
        };
        write("ses-source", 1, &source);
        let snapshot = replay::snapshot(acp_command(&harness, &dir, &[]), &options, HANG_GUARD)
            .expect("the snapshot before the run succeeds");
        write("ses-source", 1, kept);
        write("ses-fork", 2, fork);
        let command = acp_command(&harness, &dir, &[]);
        let outcome = replay::run(command, &options, &snapshot, HANG_GUARD);
        assert!(outcome.completed, "{outcome:?}");
        assert_valid_acp_messages(&outcome.messages);
        let messages: Vec<String> = (outcome.messages.iter())
            .map(|message| String::from_utf8_lossy(message).into_owned())
            .collect();
        (messages, outcome.left_out)
    };

    // The run opened the session, or resumed it, and it can have lost a turn
    // since.
    let forked = [&copies[..], &new].concat();
    for (resume, kept) in [(false, &source[..]), (true, &source), (true, &source[..2])] {
        let (messages, left_out) = replay(resume, kept, &forked);
        assert!(!left_out, "{messages:?}");
        let [prompt, reply, _answer] = &messages[..] else {
            panic!("{messages:?}");
        };
        assert!(prompt.contains("New prompt"), "{prompt}");
        assert!(reply.contains("New answer"), "{reply}");
    }

    // A fork that got no prompt adds nothing, and an answer in one is reported,
    // unless it looks like a copy.
    assert_eq!(replay(false, &source, &copies), (Vec::new(), false));
    let called = [&copies[..], &[call("ses-fork")]].concat();
    assert_eq!(replay(false, &source, &called), (Vec::new(), false));
    let answered = [&copies[..], &new[1..]].concat();
    assert_eq!(replay(false, &source, &answered), (Vec::new(), true));
}
