//! Translates Claude Code's `<session-id>.jsonl` session files into ACP
//! transcript messages, as SPEC.md's `ap trace` section specifies.
//!
//! Claude Code appends JSONL records in place under
//! `~/.claude/projects/<project-dir>/<session-id>.jsonl`, including on
//! `--resume`. Each `user` prompt opens a turn, `assistant` entries emit
//! thinking, text, and tool calls, `user` `tool_result` entries complete tool
//! calls and plan updates, and `cost-state` (written at exit) emits a
//! `usage_update` with the cumulative session cost in `USD`.
//!
//! Because Claude Code writes one `assistant` line per API content block
//! (`apiBlockIndex`) that all share `requestRef` and repeat `message.usage`
//! and `message.stop_reason`, usage is counted once per `requestRef` (skipping
//! `"<synthetic>"` entries), and a turn's answer is emitted once a turn
//! boundary arrives (`last-prompt`, `system/turn_duration`, `cost-state`, the
//! next user prompt, or process exit) so multi-block responses stay inside
//! their turn. A turn cut short before a terminal `stop_reason` has no answer.

use crate::claude::{Blocks, context_window, input_tokens};
use crate::session::{Out, call_update, reported, string, update};
use acp::{
    Answer, Content, Cost, Error, Id, MAX_MESSAGE, Message, Request, SessionUpdate, StopReason,
    TranscriptMeta, TurnUsage, UsageUpdate, Value,
};
use extensions::json;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

/// One item emitted by [`Reader`] while translating a Claude Code session file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// One ACP JSON-RPC transcript message, with no trailing line feed.
    Acp(Vec<u8>),
    /// Something in the session file was malformed or unknown and left out.
    LeftOut,
}

/// The directory name below `~/.claude/projects/` where Claude Code keeps
/// sessions started in `directory`: each character that isn't an ASCII letter
/// or digit becomes `-`, once per UTF-16 unit.
pub fn session_directory(directory: &str) -> String {
    let mut name = String::new();
    for c in directory.chars() {
        match c.is_ascii_alphanumeric() {
            true => name.push(c),
            false => name.extend(std::iter::repeat_n('-', c.len_utf16())),
        }
    }
    name
}

/// Whether `text` is a 36-byte UUID (`8-4-4-4-12` ASCII hex digits with
/// hyphens), as Claude Code and other harnesses name session files.
pub fn is_uuid(text: &[u8]) -> bool {
    text.len() == 36
        && (text.iter().enumerate()).all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// Whether `name` is a Claude Code session file (`<uuid>.jsonl`).
pub fn is_session_file(name: &OsStr) -> bool {
    name.as_bytes().strip_suffix(b".jsonl").is_some_and(is_uuid)
}

/// Known Claude Code session-file entry types that carry internal metadata or
/// request diagnostics rather than transcript turns.
const IGNORED_TYPES: &[&str] = &[
    "queue-operation",
    "attachment",
    "atis-latch",
    "api-request-shape",
    "api-request-blob",
    "api-request",
    "tools-used",
    "progress",
    "file-history-snapshot",
    "summary",
    "custom-title",
    "agent-name",
    "agent-color",
    "agent-setting",
    "permission-mode",
    "pr-link",
    "tag",
    "mode",
    "attribution-snapshot",
    "content-replacement",
    "worktree-state",
    "task-summary",
    "session-metadata",
    "rate-limit",
    "rate_limit_event",
    "result",
];

/// Stateful line-by-line translator for one Claude Code `<session-id>.jsonl`
/// file.
#[derive(Default)]
pub struct Reader {
    blocks: Blocks,
    turn: Option<Turn>,
    next_id: i64,
    context_used: u64,
    context_size: u64,
}

struct Turn {
    id: Id,
    /// Per-request usage entries in request order, deduplicated by
    /// `requestRef` (or `requestId` when absent).
    requests: Vec<(Option<String>, TurnUsage)>,
    model: Option<String>,
    pending_stop: Option<StopReason>,
    api_error: Option<Error>,
}

impl Reader {
    pub fn new() -> Reader {
        Reader::default()
    }

    /// Translates one JSONL line using the reader's internal turn ID counter.
    pub fn line(&mut self, line: &[u8]) -> Vec<Event> {
        let mut id = self.next_id;
        let out = self.feed(line, &mut id);
        self.next_id = id;
        out
    }

    /// Translates one JSONL line, allocating new turn IDs from `next_id` so
    /// multiple files in one run never collide on turn IDs.
    pub fn feed(&mut self, line: &[u8], next_id: &mut i64) -> Vec<Event> {
        let Ok(entry) = json::object(line, MAX_MESSAGE) else {
            return vec![Event::LeftOut];
        };
        if entry.repeated().is_some() {
            return vec![Event::LeftOut];
        }
        let Some(kind) = string(&entry, "type") else {
            return vec![Event::LeftOut];
        };
        if matches!(entry.get("isSidechain"), Some(Value::Bool(true))) {
            return Vec::new();
        }
        match kind {
            "user" => self.user(&entry, next_id),
            "assistant" => self.assistant(&entry),
            "cost-state" => self.cost_state(&entry),
            "last-prompt" => self.close_if_finished(),
            "system" => {
                if string(&entry, "subtype") == Some("turn_duration") {
                    self.close_if_finished()
                } else {
                    Vec::new()
                }
            }
            kind if IGNORED_TYPES.contains(&kind) => Vec::new(),
            _ => vec![Event::LeftOut],
        }
    }

    /// Flushes a completed turn when the harness process exits. A turn that
    /// was cut short before a terminal `stop_reason` is left without an answer.
    pub fn finish(&mut self) -> Vec<Event> {
        self.close_if_finished()
    }

    fn user(&mut self, entry: &Value, next_id: &mut i64) -> Vec<Event> {
        if is_internal_user(entry) {
            return Vec::new();
        }
        let Some(message) = entry.get("message").filter(|m| m.as_object().is_some()) else {
            return vec![Event::LeftOut];
        };
        let Some(content) = message.get("content") else {
            return vec![Event::LeftOut];
        };
        match content {
            Value::String(text) => {
                if is_local_command(text) {
                    return Vec::new();
                }
                if is_interrupt_marker(text) {
                    return self.cancel_open_turn();
                }
                self.open_turn(vec![Content::Text(text.clone())], next_id)
            }
            Value::Array(blocks) => {
                if blocks
                    .iter()
                    .any(|block| string(block, "type") == Some("tool_result"))
                {
                    let output = entry
                        .get("toolUseResult")
                        .or_else(|| entry.get("tool_use_result"));
                    let mut out = Vec::new();
                    for block in blocks {
                        if string(block, "type") == Some("tool_result")
                            && let Some(sent) = self.blocks.tool_result(block, output)
                        {
                            out.push(encode_update(sent));
                        }
                    }
                    return out;
                }
                if let [only] = blocks.as_slice()
                    && string(only, "type") == Some("text")
                    && let Some(text) = string(only, "text")
                {
                    if is_local_command(text) {
                        return Vec::new();
                    }
                    if is_interrupt_marker(text) {
                        return self.cancel_open_turn();
                    }
                }
                let mut prompt = Vec::new();
                let mut had_unknown = false;
                for block in blocks {
                    if string(block, "type") == Some("text")
                        && let Some(text) = string(block, "text")
                    {
                        prompt.push(Content::Text(text.to_owned()));
                    } else {
                        had_unknown = true;
                    }
                }
                if prompt.is_empty() {
                    return if had_unknown {
                        vec![Event::LeftOut]
                    } else {
                        Vec::new()
                    };
                }
                let mut out = self.open_turn(prompt, next_id);
                if had_unknown {
                    out.push(Event::LeftOut);
                }
                out
            }
            _ => vec![Event::LeftOut],
        }
    }

    fn open_turn(&mut self, prompt: Vec<Content>, next_id: &mut i64) -> Vec<Event> {
        let mut out = Vec::new();
        if let Some(previous) = self.turn.as_ref() {
            let result = match (previous.pending_stop, previous.api_error.clone()) {
                (Some(stop), _) => Ok(stop),
                (None, Some(error)) => Err(error),
                (None, None) => Ok(StopReason::Cancelled),
            };
            out.extend(self.close_turn(result));
        }
        self.blocks.clear_calls();
        *next_id += 1;
        let id = Id::Number(*next_id);
        let request = Message::Request {
            id: id.clone(),
            request: Request::Prompt {
                session_id: String::new(),
                prompt,
            },
        };
        match request.write() {
            Ok(line) => {
                out.push(Event::Acp(line.into_bytes()));
                self.turn = Some(Turn {
                    id,
                    requests: Vec::new(),
                    model: None,
                    pending_stop: None,
                    api_error: None,
                });
            }
            Err(_) => out.push(Event::LeftOut),
        }
        out
    }

    fn assistant(&mut self, entry: &Value) -> Vec<Event> {
        let Some(message) = entry.get("message").filter(|m| m.as_object().is_some()) else {
            return vec![Event::LeftOut];
        };
        let main = matches!(entry.get("parent_tool_use_id"), None | Some(Value::Null));
        let synthetic = string(message, "model") == Some("<synthetic>");
        if synthetic {
            let is_api_error = matches!(entry.get("isApiErrorMessage"), Some(Value::Bool(true)))
                || matches!(entry.get("is_api_error_message"), Some(Value::Bool(true)));
            if !is_api_error {
                return Vec::new();
            }
            let mut out = Vec::new();
            if let Some(Value::Array(blocks)) = message.get("content") {
                for block in blocks {
                    if string(block, "type") == Some("text")
                        && let Some(sent) = self.blocks.assistant_block(block, main)
                    {
                        out.push(encode_update(sent));
                    }
                }
            }
            if let Some(turn) = &mut self.turn {
                let text = assistant_text(message);
                let code = if string(entry, "error") == Some("authentication_failed") {
                    Error::AUTH_REQUIRED
                } else {
                    Error::INTERNAL
                };
                turn.api_error = Some(Error {
                    code,
                    message: text.unwrap_or_else(|| "Claude Code's turn failed".to_owned()),
                    data: None,
                });
            }
            return out;
        }
        let mut out = Vec::new();
        match message.get("content") {
            Some(Value::Array(blocks)) => {
                for block in blocks {
                    match string(block, "type") {
                        Some("text" | "thinking" | "tool_use") => {
                            if let Some(sent) = self.blocks.assistant_block(block, main) {
                                out.push(encode_update(sent));
                            }
                        }
                        Some("redacted_thinking") => {}
                        _ => out.push(Event::LeftOut),
                    }
                }
            }
            Some(_) => out.push(Event::LeftOut),
            None => {}
        }
        if main
            && let Some(usage) = message.get("usage")
            && let Some(used) = input_tokens(usage)
        {
            self.context_used = used;
        }
        if let Some(turn) = &mut self.turn {
            let key = string(entry, "requestRef").or_else(|| string(entry, "requestId"));
            let usage = match message.get("usage") {
                Some(usage @ Value::Object(_)) => request_usage(usage),
                _ => TurnUsage::default(),
            };
            record_request(&mut turn.requests, key, usage);
            let model = string(message, "model")
                .filter(|m| !m.is_empty())
                .or_else(|| string(entry, "requestedModel").filter(|m| !m.is_empty()));
            turn.model = model.map(str::to_owned);
            turn.api_error = None;
            match string(message, "stop_reason") {
                Some("end_turn" | "stop_sequence") => turn.pending_stop = Some(StopReason::EndTurn),
                Some("max_tokens" | "model_context_window_exceeded") => {
                    turn.pending_stop = Some(StopReason::MaxTokens);
                }
                Some("refusal") => turn.pending_stop = Some(StopReason::Refusal),
                Some("tool_use" | "pause_turn") | None => turn.pending_stop = None,
                Some(_) => {
                    turn.pending_stop = Some(StopReason::EndTurn);
                    out.push(Event::LeftOut);
                }
            }
        }
        out
    }

    fn cost_state(&mut self, entry: &Value) -> Vec<Event> {
        let mut out = self.close_if_finished();
        if let Some(size) = context_window(entry, None) {
            self.context_size = size;
        }
        match entry.get("totalCostUSD") {
            None | Some(Value::Null) => {}
            Some(value) => match acp::float(value).filter(|amount| *amount >= 0.0) {
                Some(amount) => {
                    out.push(encode_update(SessionUpdate::UsageUpdate(UsageUpdate {
                        used: self.context_used,
                        size: self.context_size,
                        cost: Some(Cost {
                            amount,
                            currency: "USD".to_owned(),
                        }),
                    })));
                }
                None => out.push(Event::LeftOut),
            },
        }
        out
    }

    fn close_if_finished(&mut self) -> Vec<Event> {
        let Some(turn) = self.turn.as_ref() else {
            return Vec::new();
        };
        let result = match (turn.pending_stop, turn.api_error.clone()) {
            (Some(stop), _) => Ok(stop),
            (None, Some(error)) => Err(error),
            (None, None) => return Vec::new(),
        };
        self.close_turn(result)
    }

    fn cancel_open_turn(&mut self) -> Vec<Event> {
        if self.turn.is_none() {
            return Vec::new();
        }
        self.close_turn(Ok(StopReason::Cancelled))
    }

    fn close_turn(&mut self, result: Result<StopReason, Error>) -> Vec<Event> {
        let Some(turn) = self.turn.take() else {
            return Vec::new();
        };
        self.blocks.clear_calls();
        let response = match result {
            Ok(stop_reason) => {
                let counts: Vec<TurnUsage> = turn.requests.into_iter().map(|(_, u)| u).collect();
                let usage = TurnUsage::sum(&counts).and_then(reported).filter(|u| {
                    !(u.input_tokens.is_some()
                        && u.output_tokens.is_some()
                        && u.total_tokens().is_none())
                });
                let meta = TranscriptMeta {
                    time: None,
                    usage,
                    model: turn.model.filter(|m| !m.is_empty()),
                };
                let answer = Answer::Prompt { stop_reason };
                let value = answer
                    .value_with_meta(&meta)
                    .unwrap_or_else(|_| answer.value());
                Message::Response {
                    id: turn.id.clone(),
                    result: Ok(value),
                }
            }
            Err(error) => Message::Response {
                id: turn.id.clone(),
                result: Err(error),
            },
        };
        match response.write() {
            Ok(line) => vec![Event::Acp(line.into_bytes())],
            Err(_) => {
                // If an oversized model string prevented encoding, fall back to
                // the bare response and signal LeftOut.
                let bare = match response {
                    Message::Response {
                        id,
                        result: Ok(ref val),
                    } => {
                        let stop = Answer::read(acp::Method::Prompt, val)
                            .ok()
                            .and_then(|a| match a {
                                Answer::Prompt { stop_reason } => Some(stop_reason),
                                _ => None,
                            })
                            .unwrap_or(StopReason::EndTurn);
                        Message::Response {
                            id,
                            result: Ok(Answer::Prompt { stop_reason: stop }.value()),
                        }
                        .write()
                        .ok()
                    }
                    _ => None,
                };
                let mut out = Vec::new();
                if let Some(line) = bare {
                    out.push(Event::Acp(line.into_bytes()));
                }
                out.push(Event::LeftOut);
                out
            }
        }
    }
}

fn encode_update(sent: SessionUpdate) -> Event {
    let encoded = match sent {
        SessionUpdate::ToolCall(_) | SessionUpdate::ToolCallUpdate(_) => call_update(sent),
        other => update(other),
    };
    match encoded {
        Some(Out::Host(bytes)) => Event::Acp(bytes),
        _ => Event::LeftOut,
    }
}

fn is_internal_user(entry: &Value) -> bool {
    matches!(entry.get("isMeta"), Some(Value::Bool(true)))
        || matches!(entry.get("isCompactSummary"), Some(Value::Bool(true)))
        || matches!(
            entry.get("isVisibleInTranscriptOnly"),
            Some(Value::Bool(true))
        )
        || string(entry, "promptSource") == Some("system")
        || entry.get("origin").and_then(|o| string(o, "kind")) == Some("task-notification")
}

fn is_local_command(text: &str) -> bool {
    text.starts_with("<local-command-stdout>")
        || text.starts_with("<local-command-stderr>")
        || text.starts_with("<local-command-caveat>")
        || (text.starts_with("<command-name>") && text.contains("<command-message>"))
}

fn is_interrupt_marker(text: &str) -> bool {
    text == "[Request interrupted by user]" || text == "[Request interrupted by user for tool use]"
}

fn assistant_text(message: &Value) -> Option<String> {
    let blocks = message.get("content")?.as_array()?;
    let parts: Vec<&str> = blocks
        .iter()
        .filter(|b| string(b, "type") == Some("text"))
        .filter_map(|b| string(b, "text"))
        .filter(|t| !t.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// Extracts one request's token counts from Claude Code's `message.usage`.
/// Omitted cache and thinking sub-counts default to `0` so per-turn sums keep
/// non-zero sub-counts across requests while [`session::reported`] omits any
/// sub-count whose turn sum is `0`.
fn request_usage(usage: &Value) -> TurnUsage {
    let count = |name| usage.get(name).and_then(acp::uint);
    let details = usage.get("output_tokens_details");
    TurnUsage {
        input_tokens: input_tokens(usage),
        cached_read_tokens: Some(count("cache_read_input_tokens").unwrap_or(0)),
        cached_write_tokens: Some(count("cache_creation_input_tokens").unwrap_or(0)),
        output_tokens: count("output_tokens"),
        thought_tokens: Some(
            details
                .and_then(|details| details.get("thinking_tokens"))
                .and_then(acp::uint)
                .unwrap_or(0),
        ),
    }
}

fn record_request(
    requests: &mut Vec<(Option<String>, TurnUsage)>,
    key: Option<&str>,
    usage: TurnUsage,
) {
    if let Some(key) = key
        && let Some((_, existing)) = requests
            .iter_mut()
            .find(|(seen, _)| seen.as_deref() == Some(key))
    {
        *existing = usage;
        return;
    }
    requests.push((key.map(str::to_owned), usage));
}

#[cfg(test)]
mod tests {
    use super::*;

    // The expected names are what Claude Code 2.1.323's own function gives in
    // Node.js.
    #[test]
    fn a_long_session_directory_ends_in_claude_code_s_hash() {
        let kept = format!("/{}", "a".repeat(199));
        assert_eq!(session_directory(&kept), format!("-{}", "a".repeat(199)));
        let negative = format!("/home/agent/{}", "a".repeat(200));
        assert_eq!(
            session_directory(&negative),
            format!("-home-agent-{}-ngtx5h", "a".repeat(188))
        );
        let utf16 = format!("/home/agent/{}", "é😀/".repeat(60));
        assert_eq!(
            session_directory(&utf16),
            format!("-home-agent-{}-1zoxi7", "-".repeat(188))
        );
    }

    #[test]
    fn session_file_name_requires_uuid_jsonl() {
        assert!(is_session_file(OsStr::new(
            "0d95c9ee-15f1-4030-880b-c01d47f4a154.jsonl"
        )));
        assert!(!is_session_file(OsStr::new(
            "0d95c9ee-15f1-4030-880b-c01d47f4a154.acp.jsonl"
        )));
        assert!(!is_session_file(OsStr::new("s1.jsonl")));
        assert!(!is_session_file(OsStr::new("agent-abc.jsonl")));
        assert!(!is_session_file(OsStr::new(
            "0d95c9ee-15f1-4030-880b-c01d47f4a154.jsonl.tmp"
        )));
    }
}
