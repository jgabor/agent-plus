//! The ACP project's reading of a message, through its own Rust types, which
//! `agent-client-protocol` re-exports. Its author didn't write `crates/acp`,
//! so the crate's tests and the nightly fuzzer both compare against it.

use acp::Method;
use agent_client_protocol::v1::schema as acp_types;
use serde_json::{Value as Json, json};

/// The JSON of what their reading returned, or why it failed.
macro_rules! to_json {
    ($read:expr) => {
        serde_json::to_value($read.map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?
    };
}

/// Whether `method` is one that a client sends, and an agent answers.
fn from_client(method: Method) -> bool {
    !matches!(method, Method::Update | Method::RequestPermission)
}

/// Their reading of `text`, a message that is `method` or answers it, as
/// their writer writes it back: the whole message, with its payload in their
/// types. An error if they refuse it.
pub fn written(method: Method, text: &str) -> Result<Json, String> {
    let message: Json = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let name = method.name();
    let mut written = json!({"jsonrpc": "2.0"});
    if let Some(id) = message.get("id") {
        let id: acp_types::RequestId =
            serde_json::from_value(id.clone()).map_err(|error| error.to_string())?;
        written["id"] = serde_json::to_value(id).map_err(|error| error.to_string())?;
    }
    if message.get("method").is_some() {
        written["method"] = json!(name);
        let params = message.get("params").cloned().unwrap_or(Json::Null);
        written["params"] = match (message.get("id").is_some(), from_client(method)) {
            (true, true) => to_json!(acp_types::ClientRequest::from_method_and_params(
                name, &params,
            )),
            (true, false) => to_json!(acp_types::AgentRequest::from_method_and_params(
                name, &params,
            )),
            (false, true) => to_json!(acp_types::ClientNotification::from_method_and_params(
                name, &params,
            )),
            (false, false) => to_json!(acp_types::AgentNotification::from_method_and_params(
                name, &params,
            )),
        };
    } else if let Some(result) = message.get("result") {
        let result = result.clone();
        written["result"] = match from_client(method) {
            true => to_json!(acp_types::AgentResponse::from_method_and_result(
                name, result,
            )),
            false => to_json!(acp_types::ClientResponse::from_method_and_result(
                name, result,
            )),
        };
    } else {
        let error: acp_types::Error =
            serde_json::from_value(message["error"].clone()).map_err(|error| error.to_string())?;
        written["error"] = serde_json::to_value(error).map_err(|error| error.to_string())?;
    }
    Ok(written)
}
