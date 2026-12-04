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

use acp::{Answer, Message, Method};
use agent_client_protocol::v1::schema as theirs;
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

/// Whether `method` is one that a client sends, and an agent answers.
fn from_client(method: Method) -> bool {
    !matches!(method, Method::Update | Method::RequestPermission)
}

/// Our reading of `text`, a message of `method`. A result is read as its
/// answer, and its JSON left out, because the answer holds what ours reads.
fn ours(method: Method, text: &str) -> (Message, Option<Answer>) {
    let message = acp::read(text.trim_end().as_bytes())
        .unwrap_or_else(|refusal| panic!("ours refuses {text}: {refusal:?}"));
    match message {
        Message::Response {
            id,
            result: Ok(result),
        } => {
            let answer = Answer::read(method, &result)
                .unwrap_or_else(|why| panic!("ours refuses the result of {text}: {why:?}"));
            let result = Ok(acp::Value::Null);
            (Message::Response { id, result }, Some(answer))
        }
        message => (message, None),
    }
}

/// Their reading of `text`, a message of `method`, as their writer writes
/// it back: the whole message, with its payload in their types.
fn theirs(method: Method, text: &str) -> Json {
    let message: Json = serde_json::from_str(text).unwrap();
    let name = method.name();
    let mut written = json!({"jsonrpc": "2.0"});
    if let Some(id) = message.get("id") {
        let id: theirs::RequestId = serde_json::from_value(id.clone()).unwrap();
        written["id"] = serde_json::to_value(id).unwrap();
    }
    if message.get("method").is_some() {
        written["method"] = json!(name);
        let params = message.get("params").cloned().unwrap_or(Json::Null);
        written["params"] = match (message.get("id").is_some(), from_client(method)) {
            (true, true) => serde_json::to_value(taken(
                theirs::ClientRequest::from_method_and_params(name, &params),
                text,
            )),
            (true, false) => serde_json::to_value(taken(
                theirs::AgentRequest::from_method_and_params(name, &params),
                text,
            )),
            (false, true) => serde_json::to_value(taken(
                theirs::ClientNotification::from_method_and_params(name, &params),
                text,
            )),
            (false, false) => serde_json::to_value(taken(
                theirs::AgentNotification::from_method_and_params(name, &params),
                text,
            )),
        }
        .unwrap();
    } else if let Some(result) = message.get("result") {
        let result = result.clone();
        written["result"] = match from_client(method) {
            true => serde_json::to_value(taken(
                theirs::AgentResponse::from_method_and_result(name, result),
                text,
            )),
            false => serde_json::to_value(taken(
                theirs::ClientResponse::from_method_and_result(name, result),
                text,
            )),
        }
        .unwrap();
    } else {
        let error: theirs::Error = serde_json::from_value(message["error"].clone()).unwrap();
        written["error"] = serde_json::to_value(error).unwrap();
    }
    written
}

/// The value in `result`, which their reading of `text` returned.
fn taken<T, E: std::fmt::Display>(result: Result<T, E>, text: &str) -> T {
    result.unwrap_or_else(|error| panic!("theirs refuses {text}: {error}"))
}

/// What ours writes of `message`, with `answer` as its result.
fn write(message: &Message, answer: Option<&Answer>) -> String {
    match (message, answer) {
        (Message::Response { id, .. }, Some(answer)) => Message::Response {
            id: id.clone(),
            result: Ok(answer.value()),
        }
        .write(),
        _ => message.write(),
    }
}

#[test]
fn every_fixture_reads_writes_and_reads_the_same() {
    for fixture in fixtures() {
        let (message, answer) = ours(fixture.method, &fixture.text);
        let written = write(&message, answer.as_ref());
        assert_eq!(
            ours(fixture.method, &written),
            (message, answer),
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
        let (message, answer) = ours(fixture.method, &fixture.text);
        let written = write(&message, answer.as_ref());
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
const OBJECTS: [(&str, &str, &str, Option<&str>); 29] = [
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
        "session-new.request.json",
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
];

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
        let defined = definition_json["properties"].as_object().unwrap();
        let required = definition_json["required"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let members = message.pointer(pointer).unwrap().as_object().unwrap();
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
