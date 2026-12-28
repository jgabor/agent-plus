//! Checks the reader and the writer against two oracles that we didn't
//! write, both from the ACP project: its published JSON schema for version 1,
//! and its Rust types, which `agent-client-protocol` re-exports.
//!
//! `schema/schema.json` and `schema/meta.json` are `schema/v1/schema.json`
//! and `schema/v1/meta.json` of github.com/agentclientprotocol/
//! agent-client-protocol at tag v1.22.0, unchanged. That tag's types are
//! what `agent-client-protocol` 5.6.1 pins.
//!
//! Each file in `messages/` is one message. Its name starts with the method
//! that it is, or that it answers, with the `/` as a `-`.
//!
//! Its tests read `crates/acp/tests/messages/` and `crates/acp/tests/schema/`.

mod theirs;

use acp::{Answer, Message, Method, TranscriptMeta};
use serde_json::{Value as Json, json};
use std::fs;
use std::path::Path;

struct Fixture {
    file: String,
    method: Method,
    text: String,
}

fn fixtures() -> Vec<Fixture> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/messages");
    let mut files: Vec<String> = fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|file| {
            let name = file.split('.').next().unwrap().replacen('-', "/", 1);
            Fixture {
                method: Method::from_name(&name)
                    .unwrap_or_else(|| panic!("{file} names no method")),
                text: fs::read_to_string(directory.join(&file)).unwrap(),
                file,
            }
        })
        .collect()
}

fn schema(file: &str) -> Json {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/schema")
        .join(file);
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// Our reading of `text`, a message of `method`. A result is read as its
/// answer, and its JSON left out, because the answer holds what ours reads.
fn ours(method: Method, text: &str) -> (Message, Option<Answer>, TranscriptMeta) {
    let (message, meta) = acp::read_with_meta(text.trim_end().as_bytes())
        .unwrap_or_else(|refusal| panic!("ours refuses {text}: {refusal:?}"));
    match message {
        Message::Response {
            id,
            result: Ok(result),
        } => {
            let (answer, answer_meta) = Answer::read_with_meta(method, &result)
                .unwrap_or_else(|why| panic!("ours refuses the result of {text}: {why:?}"));
            assert_eq!(
                meta, answer_meta,
                "read_with_meta disagrees with Answer::read_with_meta on {text}"
            );
            let result = Ok(acp::Value::Null);
            (Message::Response { id, result }, Some(answer), answer_meta)
        }
        message => (message, None, meta),
    }
}

/// Their reading of `text`, which they have to take.
fn theirs(method: Method, text: &str) -> Json {
    theirs::written(method, text).unwrap_or_else(|error| panic!("theirs refuses {text}: {error}"))
}

/// What ours writes of `message`, with `answer` as its result and `meta` in
/// its `_meta`.
fn write(message: &Message, answer: Option<&Answer>, meta: &TranscriptMeta) -> String {
    let written = match (message, answer) {
        (Message::Response { id, .. }, Some(answer)) => Message::Response {
            id: id.clone(),
            result: Ok(answer
                .value_with_meta(meta)
                .unwrap_or_else(|why| panic!("ours refuses meta {meta:?}: {why:?}"))),
        }
        .write(),
        _ => message.write_with_meta(meta),
    };
    written.unwrap_or_else(|refusal| panic!("ours refuses to write {message:?}: {refusal:?}"))
}

#[test]
fn every_fixture_reads_writes_and_reads_the_same() {
    for fixture in fixtures() {
        let (message, answer, meta) = ours(fixture.method, &fixture.text);
        let written = write(&message, answer.as_ref(), &meta);
        assert_eq!(
            ours(fixture.method, &written),
            (message, answer, meta),
            "{}",
            fixture.file
        );
        assert!(!written.contains('\n'), "{written}");
    }
}

/// ACP's types read each fixture, and read what ours writes of it as the
/// same message.
#[test]
fn theirs_read_what_ours_writes_as_the_fixture() {
    for fixture in fixtures() {
        let (message, answer, meta) = ours(fixture.method, &fixture.text);
        let written = write(&message, answer.as_ref(), &meta);
        assert_eq!(
            theirs(fixture.method, &written),
            theirs(fixture.method, &fixture.text),
            "{}: ours wrote {written}",
            fixture.file
        );
    }
}

/// Ours reads what ACP's types write of each fixture as the fixture.
#[test]
fn ours_read_what_theirs_write_as_the_fixture() {
    for fixture in fixtures() {
        let written = theirs(fixture.method, &fixture.text).to_string();
        assert_eq!(
            ours(fixture.method, &written),
            ours(fixture.method, &fixture.text),
            "{}: theirs wrote {written}",
            fixture.file
        );
    }
}

#[test]
fn each_method_of_acp_s_is_in_its_schema_and_each_of_ap_s_is_an_extension() {
    let meta = schema("meta.json");
    assert_eq!(meta["version"], json!(acp::VERSION));
    let known: Vec<&Json> = ["agentMethods", "clientMethods"]
        .iter()
        .flat_map(|side| meta[side].as_object().unwrap().values())
        .collect();
    for method in Method::ALL {
        let name = method.name();
        assert!(
            known.contains(&&json!(name)) != name.starts_with('_'),
            "{name}"
        );
    }
}

#[test]
fn each_error_code_is_acp_s() {
    use agent_client_protocol::v1::schema::ErrorCode;
    for (ours, theirs) in [
        (acp::Error::PARSE, ErrorCode::ParseError),
        (acp::Error::INVALID_REQUEST, ErrorCode::InvalidRequest),
        (acp::Error::METHOD_NOT_FOUND, ErrorCode::MethodNotFound),
        (acp::Error::INVALID_PARAMS, ErrorCode::InvalidParams),
        (acp::Error::INTERNAL, ErrorCode::InternalError),
        (acp::Error::AUTH_REQUIRED, ErrorCode::AuthRequired),
    ] {
        assert_eq!(ours, i32::from(theirs));
    }
}

/// The values that the schema's definition `name` lists, one in each branch
/// of its `oneOf`.
fn listed(definitions: &Json, name: &str) -> Vec<String> {
    let mut values: Vec<String> = definitions[name]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|branch| branch["const"].as_str().unwrap().to_string())
        .collect();
    values.sort();
    values
}

fn names(all: &[&'static str]) -> Vec<String> {
    let mut names: Vec<String> = all.iter().map(|name| name.to_string()).collect();
    names.sort();
    names
}

#[test]
fn each_set_of_names_is_the_one_the_schema_lists() {
    use acp::{OptionKind, PlanStatus, Priority, StopReason, ToolKind, ToolStatus};
    let schema = schema("schema.json");
    let definitions = &schema["$defs"];
    let ours: [(&str, Vec<&str>); 6] = [
        (
            "StopReason",
            StopReason::ALL.iter().map(|v| v.name()).collect(),
        ),
        ("ToolKind", ToolKind::ALL.iter().map(|v| v.name()).collect()),
        (
            "ToolCallStatus",
            ToolStatus::ALL.iter().map(|v| v.name()).collect(),
        ),
        (
            "PlanEntryPriority",
            Priority::ALL.iter().map(|v| v.name()).collect(),
        ),
        (
            "PlanEntryStatus",
            PlanStatus::ALL.iter().map(|v| v.name()).collect(),
        ),
        (
            "PermissionOptionKind",
            OptionKind::ALL.iter().map(|v| v.name()).collect(),
        ),
    ];
    for (definition, ours) in ours {
        assert_eq!(
            names(&ours),
            listed(definitions, definition),
            "{definition}"
        );
    }
}

/// Where each object in a fixture is, the schema's definition of it, and
/// the member that picks that definition from the ones its parent allows.
const OBJECTS: [(&str, &str, &str, Option<&str>); 59] = [
    (
        "initialize.request.json",
        "/params",
        "InitializeRequest",
        None,
    ),
    (
        "initialize.response.json",
        "/result",
        "InitializeResponse",
        None,
    ),
    (
        "initialize.response.json",
        "/result/agentCapabilities",
        "AgentCapabilities",
        None,
    ),
    (
        "initialize.auth_methods.json",
        "/result",
        "InitializeResponse",
        None,
    ),
    (
        "initialize.auth_methods.json",
        "/result/authMethods/0",
        "AuthMethodAgent",
        None,
    ),
    (
        "authenticate.request.json",
        "/params",
        "AuthenticateRequest",
        None,
    ),
    (
        "authenticate.response.json",
        "/result",
        "AuthenticateResponse",
        None,
    ),
    (
        "session-new.request.json",
        "/params",
        "NewSessionRequest",
        None,
    ),
    (
        "session-new.directories.json",
        "/params",
        "NewSessionRequest",
        None,
    ),
    (
        "session-new.response.json",
        "/result",
        "NewSessionResponse",
        None,
    ),
    (
        "session-new.modes.json",
        "/result",
        "NewSessionResponse",
        None,
    ),
    (
        "session-new.modes.json",
        "/result/modes",
        "SessionModeState",
        None,
    ),
    (
        "session-new.modes.json",
        "/result/modes/availableModes/0",
        "SessionMode",
        None,
    ),
    (
        "session-new.config_options.json",
        "/result",
        "NewSessionResponse",
        None,
    ),
    (
        "session-new.config_options.json",
        "/result/configOptions/0",
        "SessionConfigOption",
        Some("type"),
    ),
    (
        "session-new.config_options.json",
        "/result/configOptions/0/options/0",
        "SessionConfigSelectOption",
        None,
    ),
    (
        "session-new.config_options.json",
        "/result/configOptions/1/options/0",
        "SessionConfigSelectGroup",
        None,
    ),
    (
        "session-new.config_options.json",
        "/result/configOptions/1/options/0/options/0",
        "SessionConfigSelectOption",
        None,
    ),
    (
        "session-new.config_options.json",
        "/result/configOptions/2",
        "SessionConfigOption",
        Some("type"),
    ),
    (
        "session-set_mode.request.json",
        "/params",
        "SetSessionModeRequest",
        None,
    ),
    (
        "session-set_mode.response.json",
        "/result",
        "SetSessionModeResponse",
        None,
    ),
    (
        "session-set_config_option.request.json",
        "/params",
        "SetSessionConfigOptionRequest",
        None,
    ),
    (
        "session-set_config_option.boolean.json",
        "/params",
        "SetSessionConfigOptionRequest",
        Some("type"),
    ),
    (
        "session-set_config_option.response.json",
        "/result",
        "SetSessionConfigOptionResponse",
        None,
    ),
    (
        "session-set_config_option.response.json",
        "/result/configOptions/0",
        "SessionConfigOption",
        Some("type"),
    ),
    (
        "session-prompt.request.json",
        "/params",
        "PromptRequest",
        None,
    ),
    (
        "session-prompt.request.json",
        "/params/prompt/0",
        "TextContent",
        Some("type"),
    ),
    (
        "session-prompt.request.json",
        "/params/prompt/1",
        "ResourceLink",
        Some("type"),
    ),
    (
        "session-prompt.request.json",
        "/params/prompt/2",
        "EmbeddedResource",
        Some("type"),
    ),
    (
        "session-prompt.request.json",
        "/params/prompt/2/resource",
        "TextResourceContents",
        None,
    ),
    (
        "session-prompt.request.json",
        "/params/prompt/3/resource",
        "BlobResourceContents",
        None,
    ),
    (
        "session-prompt.response.json",
        "/result",
        "PromptResponse",
        None,
    ),
    ("session-prompt.error.json", "/error", "Error", None),
    (
        "session-cancel.notification.json",
        "/params",
        "CancelNotification",
        None,
    ),
    (
        "session-list.request.json",
        "/params",
        "ListSessionsRequest",
        None,
    ),
    (
        "session-list.response.json",
        "/result",
        "ListSessionsResponse",
        None,
    ),
    (
        "session-list.response.json",
        "/result/sessions/0",
        "SessionInfo",
        None,
    ),
    (
        "session-close.request.json",
        "/params",
        "CloseSessionRequest",
        None,
    ),
    (
        "session-update.message.json",
        "/params",
        "SessionNotification",
        None,
    ),
    (
        "session-update.message.json",
        "/params/update",
        "ContentChunk",
        Some("sessionUpdate"),
    ),
    (
        "session-update.plan.json",
        "/params/update",
        "Plan",
        Some("sessionUpdate"),
    ),
    (
        "session-update.plan.json",
        "/params/update/entries/0",
        "PlanEntry",
        None,
    ),
    (
        "session-update.tool_call.json",
        "/params/update",
        "ToolCall",
        Some("sessionUpdate"),
    ),
    (
        "session-update.tool_call.json",
        "/params/update/content/0",
        "Content",
        Some("type"),
    ),
    (
        "session-update.tool_call.json",
        "/params/update/content/1",
        "Diff",
        Some("type"),
    ),
    (
        "session-update.tool_call.json",
        "/params/update/locations/0",
        "ToolCallLocation",
        None,
    ),
    (
        "session-update.tool_call_update.json",
        "/params/update",
        "ToolCallUpdate",
        Some("sessionUpdate"),
    ),
    (
        "session-request_permission.request.json",
        "/params/toolCall",
        "ToolCallUpdate",
        None,
    ),
    (
        "session-request_permission.response.json",
        "/result/outcome",
        "SelectedPermissionOutcome",
        Some("outcome"),
    ),
    (
        "session-load.request.json",
        "/params",
        "LoadSessionRequest",
        None,
    ),
    (
        "session-load.response.json",
        "/result",
        "LoadSessionResponse",
        None,
    ),
    (
        "session-load.response.json",
        "/result/modes",
        "SessionModeState",
        None,
    ),
    (
        "session-load.response.json",
        "/result/configOptions/0",
        "SessionConfigOption",
        Some("type"),
    ),
    (
        "session-update.user_message.json",
        "/params/update",
        "ContentChunk",
        Some("sessionUpdate"),
    ),
    (
        "session-update.usage_update.json",
        "/params/update",
        "UsageUpdate",
        Some("sessionUpdate"),
    ),
    (
        "session-update.usage_update.json",
        "/params/update/cost",
        "Cost",
        None,
    ),
    (
        "session-update.available_commands.json",
        "/params/update",
        "AvailableCommandsUpdate",
        Some("sessionUpdate"),
    ),
    (
        "session-update.available_commands.json",
        "/params/update/availableCommands/0",
        "AvailableCommand",
        None,
    ),
    (
        "session-update.available_commands.json",
        "/params/update/availableCommands/0/input",
        "UnstructuredCommandInput",
        None,
    ),
    (
        "session-prompt.transcript.json",
        "/params",
        "PromptRequest",
        None,
    ),
    (
        "session-update.transcript.json",
        "/params",
        "SessionNotification",
        None,
    ),
    (
        "session-prompt.response_transcript.json",
        "/result",
        "PromptResponse",
        None,
    ),
];

#[test]
fn config_options_round_trip_with_theirs_for_edge_cases() {
    for fixture in [
        r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s","configOptions":[]}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s","configOptions":[{"id":"m","name":"M","category":"model","type":"select","currentValue":"v","options":[]}]}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s","configOptions":[{"id":"x","name":"X","category":"custom","type":"boolean","currentValue":false}]}}"#,
    ] {
        let (message, answer, meta) = ours(Method::NewSession, fixture);
        let written = write(&message, answer.as_ref(), &meta);
        let their_written = theirs(Method::NewSession, &written).to_string();
        assert_eq!(
            ours(Method::NewSession, &their_written),
            (message, answer, meta),
            "{fixture} -> ours: {written} -> theirs: {their_written}"
        );
    }
}

#[test]
fn new_messages_and_transcript_meta_round_trip_with_theirs_for_edge_cases() {
    for (method, fixture) in [
        (
            Method::LoadSession,
            r#"{"jsonrpc":"2.0","id":2,"result":{}}"#,
        ),
        (
            Method::Update,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"usage_update","used":0,"size":18446744073709551615,"cost":{"amount":0,"currency":"credits"}}}}"#,
        ),
        (
            Method::Prompt,
            r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn","_meta":{"ap/time":"2026-12-01T10:00:02Z","ap/usage":{"inputTokens":42}}}}"#,
        ),
    ] {
        let (message, answer, meta) = ours(method, fixture);
        let written = write(&message, answer.as_ref(), &meta);
        let their_written = theirs(method, &written).to_string();
        assert_eq!(
            ours(method, &their_written),
            (message, answer, meta),
            "{fixture} -> ours: {written} -> theirs: {their_written}"
        );
    }
}

/// Each member of each object above is one that the schema defines. Without
/// one that the schema requires, ours refuses the message, and without any
/// other, ours reads it.
#[test]
fn ours_requires_what_the_schema_requires_and_nothing_else() {
    let schema = schema("schema.json");
    let fixtures = fixtures();
    for (file, pointer, definition, picks) in OBJECTS {
        let fixture = fixtures
            .iter()
            .find(|fixture| fixture.file == file)
            .unwrap();
        let message: Json = serde_json::from_str(&fixture.text).unwrap();
        let definition_json = &schema["$defs"][definition];
        let mut defined = definition_json["properties"].as_object().unwrap().clone();
        let mut required = definition_json["required"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let members = message.pointer(pointer).unwrap().as_object().unwrap();
        // Merge properties and required fields from the matching `oneOf` or
        // `anyOf` branch (e.g. `SessionConfigOption`'s `select` / `boolean`,
        // or `SetSessionConfigOptionRequest`'s `value_id` / `boolean`).
        let branches = definition_json["oneOf"]
            .as_array()
            .or_else(|| definition_json["anyOf"].as_array());
        if let Some(branches) = branches {
            for branch in branches {
                let matches = match picks {
                    Some(pick) => members
                        .get(pick)
                        .is_some_and(|chosen| branch["properties"][pick]["const"] == *chosen),
                    None => branch["properties"].get("type").is_none(),
                };
                if !matches {
                    continue;
                }
                if let Some(props) = branch["properties"].as_object() {
                    defined.extend(props.clone());
                }
                if let Some(reqs) = branch["required"].as_array() {
                    required.extend(reqs.iter().cloned());
                }
                if let Some(all_of) = branch["allOf"].as_array() {
                    for part in all_of {
                        if let Some(name) = part["$ref"]
                            .as_str()
                            .and_then(|r| r.strip_prefix("#/$defs/"))
                        {
                            let target = &schema["$defs"][name];
                            if let Some(props) = target["properties"].as_object() {
                                defined.extend(props.clone());
                            }
                            if let Some(reqs) = target["required"].as_array() {
                                required.extend(reqs.iter().cloned());
                            }
                        }
                    }
                }
            }
        }
        for name in members.keys() {
            assert!(
                defined.contains_key(name) || Some(name.as_str()) == picks,
                "{file}: {definition} defines no {name}"
            );
            let mut without = message.clone();
            without
                .pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(name);
            let read = acp::read(without.to_string().as_bytes())
                .map_err(|_| ())
                .and_then(|message| match message {
                    Message::Response {
                        result: Ok(result), ..
                    } => Answer::read(fixture.method, &result)
                        .map(|_| ())
                        .map_err(|_| ()),
                    _ => Ok(()),
                });
            let needed = required.contains(&json!(name)) || Some(name.as_str()) == picks;
            assert_eq!(read.is_err(), needed, "{file}: {definition} without {name}");
        }
    }
}
