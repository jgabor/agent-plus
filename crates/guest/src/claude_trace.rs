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
//! `"<synthetic>"` entries), and a turn's answer is emitted once the turn is
//! over: at a `system/turn_duration` that leaves nothing in the background,
//! an interrupt, `cost-state`, the next prompt, or process exit. A
//! `last-prompt` says nothing about a turn, because Claude Code repeats it as
//! its file grows. A turn cut short before a terminal `stop_reason` has no
//! answer.

use crate::claude::{Blocks, input_tokens};
use crate::replay::parse_rfc3339_utc;
use crate::session::{string, whole_pairs};
use crate::transcript::{Event, answered, asked, updated};
use acp::{
    Content, Cost, Error, Id, MAX_MESSAGE, SessionUpdate, StopReason, TurnUsage, UsageUpdate, Value,
};
use extensions::json;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// The longest name of a [`session_directory`] that Claude Code keeps whole.
pub const SESSION_DIRECTORY: usize = 200;

/// The directory name below `~/.claude/projects/` where Claude Code keeps
/// sessions started in `directory`: each character that isn't an ASCII letter
/// or digit becomes `-`, once per UTF-16 unit. A name longer than
/// [`SESSION_DIRECTORY`] is cut to that many characters, and ends in `-` and
/// the path's hash in base 36.
pub fn session_directory(directory: &str) -> String {
    let mut name = String::new();
    for c in directory.chars() {
        match c.is_ascii_alphanumeric() {
            true => name.push(c),
            false => name.extend(std::iter::repeat_n('-', c.len_utf16())),
        }
    }
    if name.len() > SESSION_DIRECTORY {
        name.truncate(SESSION_DIRECTORY);
        name.push('-');
        name.push_str(&hash(directory));
    }
    name
}

/// The hash that Claude Code ends a shortened [`session_directory`] with, in
/// base 36: 31 times the last value, plus the next UTF-16 unit, in a signed
/// 32-bit integer whose sign is dropped.
fn hash(directory: &str) -> String {
    let mut left = directory
        .encode_utf16()
        .fold(0i32, |hash, unit| {
            hash.wrapping_mul(31).wrapping_add(unit.into())
        })
        .unsigned_abs();
    let mut digits = Vec::new();
    loop {
        digits.extend(char::from_digit(left % 36, 36));
        left /= 36;
        if left == 0 {
            return digits.iter().rev().collect();
        }
    }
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

/// The ID of the session in the file named `name`, if it starts with one.
pub fn session_id(name: &OsStr) -> Option<&[u8]> {
    name.as_bytes().get(..36).filter(|id| is_uuid(id))
}

/// The types of the entries that Claude Code keeps for itself, which hold no
/// part of a turn: each one that Claude Code 2.1.323 lists for its session
/// files and that [`Reader`] doesn't read.
const IGNORED_TYPES: &[&str] = &[
    "agent-color",
    "agent-name",
    "agent-setting",
    "ai-title",
    "api-request",
    "api-request-blob",
    "api-request-shape",
    "artifact-autoreact-ledger",
    "artifact-comment-monitor",
    "atis-latch",
    "attribution-snapshot",
    "bridge-session",
    "content-replacement",
    "continued-in",
    "custom-title",
    "data-flow-incomplete",
    "data-flow-records",
    "derived-from",
    "dev-mods",
    "ended-by-model",
    "file-history-delta",
    "file-history-snapshot",
    "fork-context-ref",
    "frame-link",
    "history-suppression",
    "isolation-latch",
    "last-prompt",
    "memory-mode",
    "mode",
    "observer-ref",
    "permission-mode",
    "pr-link",
    "progress",
    "queue-operation",
    "relocated",
    "repl-mode",
    "resume-head-vouch",
    "session-owner",
    "summary",
    "tag",
    "tools-used",
    "worktree-state",
];

/// The most entries whose `uuid` is kept, so that no number of them fills the
/// guest's memory. They take 9 MiB, and 13 MiB while the set last grows.
const MOST_KEPT: usize = 1 << 18;

/// How many seconds the clocks can be apart that a run's start, an older
/// session's entries, and its file's time come from.
const APART: i64 = 60;

/// What tells an entry that Claude Code copied from another session from one
/// that the run added. The readers of a run's files share it.
///
/// `/branch` names where each entry came from. `--fork-session` doesn't, but
/// either keeps the entry's `uuid` and `timestamp`.
#[derive(Clone, Default)]
pub struct Copies {
    /// When the run started, in seconds and nanoseconds since 1970.
    start: (i64, u32),
    /// The `uuid` of each entry that the run's files had so far, and of each
    /// that [`Older`] read, up to [`MOST_KEPT`].
    had: Arc<Mutex<HashSet<u128>>>,
}

impl Copies {
    /// An entry from before `start`, when the run started, is a copy. Claude
    /// Code writes a time to the millisecond, rounded down, and so is `start`.
    pub fn since(start: SystemTime) -> Copies {
        let since = start.duration_since(UNIX_EPOCH).unwrap_or_default();
        Copies {
            start: (
                since.as_secs().cast_signed(),
                since.subsec_millis() * 1_000_000,
            ),
            had: Arc::default(),
        }
    }

    /// Whether a session file that isn't the run's, last written at `modified`,
    /// can hold an entry whose `timestamp` doesn't say that it is older than
    /// the run, because a clock was behind or stepped back.
    pub fn can_be_in(&self, modified: SystemTime) -> bool {
        let since = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
        since.as_secs().cast_signed() >= self.start.0 - APART
    }

    /// Whether `entry` is a copy. It notes the `uuid`, so that the same entry
    /// is a copy when it comes again.
    fn is_copy(&self, entry: &Value) -> bool {
        let written = string(entry, "timestamp").and_then(parse_rfc3339_utc);
        let uuid = string(entry, "uuid")
            .filter(|uuid| is_uuid(uuid.as_bytes()))
            .and_then(|uuid| u128::from_str_radix(&uuid.replace('-', ""), 16).ok());
        let mut had = self.had.lock().unwrap_or_else(PoisonError::into_inner);
        entry.get("forkedFrom").is_some()
            || written.is_some_and(|written| written < self.start)
            || uuid.is_some_and(|uuid| match had.len() < MOST_KEPT {
                true => !had.insert(uuid),
                false => had.contains(&uuid),
            })
    }
}

/// Reads the entries that a session file held before the run wrote there. It
/// gives none, and notes each, so that one that the run copies is known.
pub struct Older(pub Copies);

impl crate::transcript::Reader for Older {
    fn feed(&mut self, line: &[u8], _: &mut i64) -> Vec<Event> {
        if let Ok(entry) = json::object(&whole_pairs(line), MAX_MESSAGE) {
            self.0.is_copy(&entry);
        }
        Vec::new()
    }

    fn finish(&mut self) -> Vec<Event> {
        Vec::new()
    }
}

/// Stateful line-by-line translator for one Claude Code `<session-id>.jsonl`
/// file.
#[derive(Default)]
pub struct Reader {
    copies: Copies,
    blocks: Blocks,
    turn: Option<Turn>,
    context_used: u64,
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
    /// The reader of a file of the run whose copied entries `copies` tells.
    pub fn new(copies: Copies) -> Reader {
        Reader {
            copies,
            ..Reader::default()
        }
    }
}

impl Turn {
    /// How the turn ended, once Claude Code has kept its last answer.
    fn outcome(&self) -> Option<Result<StopReason, Error>> {
        self.pending_stop
            .map(Ok)
            .or_else(|| self.api_error.clone().map(Err))
    }
}

impl crate::transcript::Reader for Reader {
    fn feed(&mut self, line: &[u8], next_id: &mut i64) -> Vec<Event> {
        let Ok(entry) = json::object(&whole_pairs(line), MAX_MESSAGE) else {
            return vec![Event::LeftOut];
        };
        let Some(kind) = string(&entry, "type") else {
            return vec![Event::LeftOut];
        };
        if is_true(&entry, "isSidechain") || self.copies.is_copy(&entry) {
            return Vec::new();
        }
        if entry.repeated().is_some() {
            return vec![Event::LeftOut];
        }
        match kind {
            "user" => self.user(&entry, next_id),
            "assistant" => self.assistant(&entry),
            "cost-state" => self.cost_state(&entry),
            "attachment" => self.attachment(&entry, next_id),
            "system" => {
                let pending = |name| entry.get(name).and_then(acp::uint).unwrap_or(0) > 0;
                let over = string(&entry, "subtype") == Some("turn_duration")
                    && !pending("pendingBackgroundAgentCount")
                    && !pending("pendingWorkflowCount");
                if !over {
                    return Vec::new();
                }
                let closed = self.close_if_finished();
                // A hook or a tool can end a turn with no last answer. The
                // turn stays open, because Claude Code can also write this
                // entry late, in the next turn.
                self.stops(StopReason::EndTurn);
                closed
            }
            kind if IGNORED_TYPES.contains(&kind) => Vec::new(),
            _ => vec![Event::LeftOut],
        }
    }

    /// Flushes a completed turn. A turn that was cut short before a terminal
    /// `stop_reason` is left without an answer.
    fn finish(&mut self) -> Vec<Event> {
        self.close_if_finished()
    }
}

impl Reader {
    fn user(&mut self, entry: &Value, next_id: &mut i64) -> Vec<Event> {
        if is_internal(entry) {
            return Vec::new();
        }
        let Some(content) = entry.get("message").and_then(|m| m.get("content")) else {
            return vec![Event::LeftOut];
        };
        let results: Vec<&Value> = (content.as_array().into_iter().flatten())
            .filter(|block| string(block, "type") == Some("tool_result"))
            .collect();
        if !results.is_empty() {
            let asks = is_true(entry, "toolEndsTurn")
                || (entry.get("mcpMeta").and_then(|meta| meta.get("_meta")))
                    .is_some_and(|meta| is_true(meta, "claude/endTurn"));
            // A tool that failed ends no turn, but a denied one can.
            let failed = results.iter().any(|result| is_true(result, "is_error"));
            let ends = asks && !failed || is_true(entry, "toolDenialEndsTurn");
            if ends {
                self.stops(StopReason::EndTurn);
            }
            let output = entry.get("toolUseResult");
            return results
                .into_iter()
                .filter_map(|block| self.blocks.tool_result(block, output))
                .map(updated)
                .collect();
        }
        // The run's end cut the turn short, so it has no answer.
        if is_true(entry, "interruptedByShutdown") {
            return Vec::new();
        }
        self.prompt(content, next_id)
    }

    /// What Claude Code adds to the conversation beside a message, such as a
    /// prompt that it took while it worked.
    fn attachment(&mut self, entry: &Value, next_id: &mut i64) -> Vec<Event> {
        let Some(attachment) = entry.get("attachment") else {
            return vec![Event::LeftOut];
        };
        match string(attachment, "type") {
            Some("queued_command")
                if matches!(string(attachment, "commandMode"), None | Some("prompt"))
                    && !is_internal(attachment) =>
            {
                match attachment.get("prompt") {
                    Some(prompt) => self.prompt(prompt, next_id),
                    None => vec![Event::LeftOut],
                }
            }
            Some("max_turns_reached") => {
                if let Some(turn) = &mut self.turn {
                    turn.pending_stop = Some(StopReason::MaxTurnRequests);
                }
                Vec::new()
            }
            Some("hook_stopped_continuation" | "hook_deferred_tool") => {
                self.stops(StopReason::EndTurn);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Notes why Claude Code ends a turn whose last answer called a tool. An
    /// response that comes all the same says for itself.
    fn stops(&mut self, reason: StopReason) {
        if let Some(turn) = &mut self.turn {
            turn.pending_stop.get_or_insert(reason);
        }
    }

    /// Opens a turn with the text of `content`, unless it is a command's
    /// output or an interrupt.
    fn prompt(&mut self, content: &Value, next_id: &mut i64) -> Vec<Event> {
        let (texts, others): (Vec<&str>, bool) = match content {
            Value::String(text) => (vec![text], false),
            Value::Array(blocks) => {
                let text = |block| match string(block, "type") {
                    Some("text") => string(block, "text"),
                    _ => None,
                };
                let texts: Vec<&str> = blocks.iter().filter_map(text).collect();
                let others = texts.len() < blocks.len();
                (texts, others)
            }
            _ => return vec![Event::LeftOut],
        };
        let mut out = match texts.as_slice() {
            [] => Vec::new(),
            [only] if is_local_command(only) => Vec::new(),
            [only] if is_interrupt_marker(only) => self.cancel_open_turn(),
            _ => {
                let prompt = texts.into_iter().map(|text| Content::Text(text.to_owned()));
                self.open_turn(prompt.collect(), next_id)
            }
        };
        out.extend(others.then_some(Event::LeftOut));
        out
    }

    fn open_turn(&mut self, prompt: Vec<Content>, next_id: &mut i64) -> Vec<Event> {
        let mut out = Vec::new();
        if let Some(previous) = self.turn.as_ref() {
            let outcome = previous.outcome().unwrap_or(Ok(StopReason::Cancelled));
            out.extend(self.close_turn(outcome));
        }
        self.blocks.clear_calls();
        *next_id += 1;
        let id = Id::Number(*next_id);
        match asked(&id, prompt) {
            Some(event) => {
                out.push(event);
                self.turn = Some(Turn {
                    id,
                    requests: Vec::new(),
                    model: None,
                    pending_stop: None,
                    api_error: None,
                });
            }
            None => out.push(Event::LeftOut),
        }
        out
    }

    fn assistant(&mut self, entry: &Value) -> Vec<Event> {
        let Some(message) = entry.get("message").filter(|m| m.as_object().is_some()) else {
            return vec![Event::LeftOut];
        };
        let synthetic = string(message, "model") == Some("<synthetic>");
        if synthetic {
            if !is_true(entry, "isApiErrorMessage") {
                return Vec::new();
            }
            let mut out = Vec::new();
            if let Some(Value::Array(blocks)) = message.get("content") {
                for block in blocks {
                    if string(block, "type") == Some("text")
                        && let Some(sent) = self.blocks.assistant_block(block, true)
                    {
                        out.push(updated(sent));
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
                turn.pending_stop = None;
                turn.api_error = Some(Error {
                    code,
                    message: text.unwrap_or_else(|| "Claude Code's turn failed".to_owned()),
                    data: None,
                });
            } else {
                out.push(Event::LeftOut);
            }
            return out;
        }
        let mut out = Vec::new();
        match message.get("content") {
            Some(Value::Array(blocks)) => {
                for block in blocks {
                    match string(block, "type") {
                        Some("text" | "thinking" | "tool_use") => {
                            if let Some(sent) = self.blocks.assistant_block(block, true) {
                                out.push(updated(sent));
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
        if let Some(usage) = message.get("usage")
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
            // Claude Code can keep a call's result before the next call of the
            // same response.
            let same = key.is_some_and(|key| {
                (turn.requests.last()).is_some_and(|(last, _)| last.as_deref() == Some(key))
            });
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
                Some("tool_use" | "pause_turn") | None if same => {}
                Some("tool_use" | "pause_turn") | None => turn.pending_stop = None,
                Some(_) => {
                    turn.pending_stop = Some(StopReason::EndTurn);
                    out.push(Event::LeftOut);
                }
            }
        } else if message.get("usage").is_some() {
            // Claude Code answered a notice of its own after the turn, so no
            // turn counts these tokens.
            out.push(Event::LeftOut);
        }
        out
    }

    fn cost_state(&mut self, entry: &Value) -> Vec<Event> {
        let mut out = self.close_if_finished();
        match entry.get("totalCostUSD") {
            None | Some(Value::Null) => {}
            Some(value) => match acp::float(value).filter(|amount| *amount >= 0.0) {
                Some(amount) => {
                    out.push(updated(SessionUpdate::UsageUpdate(UsageUpdate {
                        used: self.context_used,
                        // The file doesn't say how much the model can read.
                        size: 0,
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
        match self.turn.as_ref().and_then(Turn::outcome) {
            Some(outcome) => self.close_turn(outcome),
            None => Vec::new(),
        }
    }

    fn close_turn(&mut self, outcome: Result<StopReason, Error>) -> Vec<Event> {
        let Some(turn) = self.turn.take() else {
            return Vec::new();
        };
        self.blocks.clear_calls();
        let counts: Vec<TurnUsage> = turn.requests.into_iter().map(|(_, u)| u).collect();
        answered(&turn.id, outcome, &counts, turn.model)
    }

    fn cancel_open_turn(&mut self) -> Vec<Event> {
        self.close_turn(Ok(StopReason::Cancelled))
    }
}

fn is_true(entry: &Value, name: &str) -> bool {
    matches!(entry.get(name), Some(Value::Bool(true)))
}

/// Whether Claude Code wrote `entry` itself, and nobody asked it.
fn is_internal(entry: &Value) -> bool {
    is_true(entry, "isMeta")
        || is_true(entry, "isCompactSummary")
        || is_true(entry, "isVisibleInTranscriptOnly")
        || string(entry, "promptSource") == Some("system")
        || entry.get("origin").and_then(|o| string(o, "kind")) == Some("task-notification")
}

/// Whether `text` is a command that Claude Code ran itself, or what one or a
/// `!` command printed.
fn is_local_command(text: &str) -> bool {
    text.starts_with("<local-command-stdout>")
        || text.starts_with("<local-command-stderr>")
        || text.starts_with("<local-command-caveat>")
        || text.starts_with("<bash-stdout>")
        || text.starts_with("<bash-stderr>")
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

    #[test]
    fn no_number_of_entries_fills_the_guest_s_memory() {
        let copies = Copies {
            had: Arc::new(Mutex::new((1..MOST_KEPT as u128).collect())),
            ..Copies::default()
        };
        let entry = |number: usize| {
            let line = format!(r#"{{"uuid":"a0000000-0000-4000-8000-{number:012}"}}"#);
            json::object(line.as_bytes(), MAX_MESSAGE).unwrap()
        };
        // The first is the last that is kept.
        assert!(!copies.is_copy(&entry(1)));
        assert!(!copies.is_copy(&entry(2)));
        assert!(copies.is_copy(&entry(1)));
        assert_eq!(copies.had.lock().unwrap().len(), MOST_KEPT);
    }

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
