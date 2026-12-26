//! What the tests of the readers of harnesses' session files share: the
//! checks that each emitted message passes, golden files, and a run that
//! follows a directory.
//!
//! Its tests read `crates/acp/tests/schema/schema.json`.

#[path = "../../../acp/tests/theirs/mod.rs"]
mod theirs;

use acp::{Answer, Message, Method, StopReason, TranscriptMeta};
use guest::transcript::{Event, Reader};
use serde_json::Value as Json;
use std::fs;
use std::path::Path;

fn schema() -> Json {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../acp/tests/schema/schema.json");
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// Validates every emitted ACP line against `crates/acp`, the official
/// `agent-client-protocol` Rust SDK, and `crates/acp`'s published JSON schema.
pub fn assert_valid_acp_messages(messages: &[Vec<u8>]) {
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

/// Plays the golden file `name` of `harness` through `reader`, checks exact
/// output (or blesses with `AP_BLESS=1`), validates every emitted ACP line
/// against schema & SDK, and returns the emitted raw ACP messages.
pub fn play_golden(harness: &str, name: &str, reader: &mut dyn Reader) -> Vec<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(harness)
        .join(format!("{name}.txt"));
    let expected = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
    let mut next_id = 0;
    let mut played = String::new();
    let mut emitted = Vec::new();
    for line in expected.lines().filter(|line| !line.starts_with("  ")) {
        played.push_str(line);
        played.push('\n');
        let events = if let Some(jsonl) = line.strip_prefix("file> ") {
            reader.feed(jsonl.as_bytes(), &mut next_id)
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

/// How each turn in `messages` ended, and what its answer reports.
pub fn answers(messages: &[Vec<u8>]) -> Vec<(Result<StopReason, String>, TranscriptMeta)> {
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

/// Starts a run that keeps its sessions in the directory `watched` of the
/// directory it returns, which nothing else uses. Codex's locks go beside it.
/// The run goes on until the pipe drops.
#[cfg(target_os = "linux")]
pub fn followed(
    name: &str,
    format: guest::protocol::SessionFormat,
) -> (
    std::path::PathBuf,
    std::io::PipeWriter,
    std::sync::mpsc::Receiver<guest::protocol::ToHost>,
) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("watched")).unwrap();
    fs::create_dir(dir.join(guest::codex_trace::LOCKS)).unwrap();
    let (running, received) = follow(&dir.join("watched"), format);
    (dir, running, received)
}

/// Starts a run that keeps its sessions in `directory`.
#[cfg(target_os = "linux")]
pub fn follow(
    directory: &Path,
    format: guest::protocol::SessionFormat,
) -> (
    std::io::PipeWriter,
    std::sync::mpsc::Receiver<guest::protocol::ToHost>,
) {
    let (ended, running) = std::io::pipe().unwrap();
    let (sent, received) = std::sync::mpsc::channel();
    let follower = guest::transcript::Follower::before_run(directory, format).unwrap();
    follower.follow(ended, move |message| sent.send(message).is_ok());
    (running, received)
}
