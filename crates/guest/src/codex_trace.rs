//! Translates Codex's `rollout-<time>-<id>.jsonl` session files into ACP
//! transcript messages, as SPEC.md's `ap trace` section specifies.
//!
//! Codex keeps each session in a file of its own under
//! `~/.codex/sessions/<year>/<month>/<day>/`, and appends to it, also when it
//! resumes the session on a later day. Each line has a `type` and a
//! `payload`. The first is a `session_meta`, whose `thread_source` says whose
//! session it is, and only one of the user's is translated: a subagent's file
//! has `subagent` there. Its second line can be a copy of its parent's
//! `session_meta`, so only the first counts.
//!
//! Each `UserMessage` item opens a turn, because Codex keeps one for each
//! message that it takes, even while it works. A `task_complete` or a
//! `turn_aborted` closes it. In between come a `turn_context` with the model,
//! an item for each message, summary of reasoning, and tool call once it
//! ended, and a `token_usage_record` for each response of the model. A tool
//! call is kept in the shape of the app server's items, but for how its
//! members are named, so the driver for a session's Codex says what it holds.
//!
//! Codex keeps most of it twice: a `response_item` is what the model reads,
//! which repeats the items, and holds what Codex tells the model besides.

use crate::claude_trace::is_uuid;
use crate::codex::{ended_call, turn_failure};
use crate::session::{object, string, text};
use crate::transcript::{Event, answered, asked, updated};
use acp::{Content, Error, Id, MAX_MESSAGE, SessionUpdate, StopReason, TurnUsage, Value};
use extensions::json;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

/// How many directories below `~/.codex/sessions` hold a session file: one for
/// its year, one for its month, and one for its day.
pub const DEPTH: usize = 3;

/// Whether `name` is a Codex session file: `rollout-<time>-<id>.jsonl`, where
/// the time is `<date>T<hour>-<minute>-<second>`. A session that went back to
/// an earlier message goes on in a file with an ID of its own after the
/// session's, `<id>_<id>`.
pub fn is_session_file(name: &OsStr) -> bool {
    let name = name.as_bytes().strip_prefix(b"rollout-");
    let Some((time, ids)) = (name.and_then(|name| name.strip_suffix(b".jsonl")))
        .and_then(|name| name.split_at_checked("2026-12-22T11-42-46".len()))
    else {
        return false;
    };
    let timed = (time.iter().enumerate()).all(|(at, byte)| match at {
        4 | 7 | 13 | 16 => *byte == b'-',
        10 => *byte == b'T',
        _ => byte.is_ascii_digit(),
    });
    let ids = ids.strip_prefix(b"-");
    timed && ids.is_some_and(|ids| ids.splitn(2, |byte| *byte == b'_').all(is_uuid))
}

/// The directory in `~/.codex` where Codex makes `<id>.lock` for each session
/// that it starts or resumes, before it writes the session's file.
pub const LOCKS: &str = "thread-writer-locks";

/// The ID of the session that the lock named `name` is for.
pub fn locked(name: &OsStr) -> Option<&[u8]> {
    let id = name.as_bytes().strip_suffix(b".lock")?;
    is_uuid(id).then_some(id)
}

/// The ID of the session in the file named `name`, which [`is_session_file`]
/// says is one: the first of its IDs.
pub fn session_id(name: &OsStr) -> Option<&[u8]> {
    let start = "rollout-2026-12-22T11-42-46-".len();
    let id = name.as_bytes().get(start..start + 36)?;
    is_uuid(id).then_some(id)
}

/// The types of the lines that hold no part of a turn that another line
/// doesn't: each one that Codex 0.171.0 keeps and that [`Reader`] doesn't
/// read.
const IGNORED_LINES: &[&str] = &[
    "compacted",
    "dynamic_tools_updated",
    "inter_agent_communication",
    "inter_agent_communication_metadata",
    "response_item",
    "retained_context",
    "security_risk_score",
    "session_meta",
    "world_state",
];

/// The same for the types of the events that an `event_msg` holds.
const IGNORED_EVENTS: &[&str] = &[
    "thread_goal_updated",
    "thread_rolled_back",
    "thread_settings_applied",
    "token_count",
];

/// The same for the types of the items that an `item_completed` holds, none of
/// which a session shows either.
const IGNORED_ITEMS: &[&str] = &[
    "ContextCompaction",
    "EnteredReviewMode",
    "ExitedReviewMode",
    "FunctionCallOutput",
    "HookPrompt",
    "ImageGeneration",
];

/// Translates one of Codex's session files.
#[derive(Default)]
pub struct Reader {
    /// Whether the session is the user's own, once the first line said.
    ours: Option<bool>,
    turn: Option<Turn>,
    /// The model that Codex last said it asks since it started its turn.
    model: Option<String>,
}

struct Turn {
    id: Id,
    /// The tokens of each response of the model.
    requests: Vec<TurnUsage>,
}

impl crate::transcript::Reader for Reader {
    fn feed(&mut self, line: &[u8], next_id: &mut i64) -> Vec<Event> {
        if self.ours == Some(false) {
            return Vec::new();
        }
        let entry = json::object(line, MAX_MESSAGE).ok();
        let entry = entry.filter(|entry| entry.repeated().is_none());
        let read = (entry.as_ref())
            .and_then(|entry| Some((string(entry, "type")?, entry.get("payload")?)));
        if self.ours.is_none() {
            // Without it, whose turns the file holds isn't known.
            let Some(("session_meta", payload)) = read else {
                self.ours = Some(false);
                return vec![Event::LeftOut];
            };
            let source = string(payload, "thread_source");
            self.ours = Some(matches!(source, None | Some("user")));
            return Vec::new();
        }
        let Some((kind, payload)) = read else {
            return vec![Event::LeftOut];
        };
        match kind {
            "event_msg" => self.event(payload, next_id),
            "turn_context" => {
                self.model = string(payload, "model").map(str::to_owned);
                Vec::new()
            }
            "token_usage_record" => match (&mut self.turn, payload.get("usage")) {
                (Some(turn), Some(usage)) => {
                    turn.requests.push(tokens(usage));
                    Vec::new()
                }
                // Codex asked the model for something else than a turn, such
                // as a summary, so no turn counts these tokens.
                _ => vec![Event::LeftOut],
            },
            kind if IGNORED_LINES.contains(&kind) => Vec::new(),
            _ => vec![Event::LeftOut],
        }
    }

    /// A turn that hasn't ended was cut short by the run's end, and has no
    /// answer.
    fn finish(&mut self) -> Vec<Event> {
        Vec::new()
    }

    fn wants_first_line(&self) -> bool {
        self.ours.is_none()
    }
}

impl Reader {
    fn event(&mut self, event: &Value, next_id: &mut i64) -> Vec<Event> {
        match string(event, "type") {
            Some("item_completed") => match event.get("item") {
                Some(item) => self.item(item, next_id),
                None => vec![Event::LeftOut],
            },
            Some("task_started") => {
                self.model = None;
                Vec::new()
            }
            Some("task_complete") => self.close(match event.get("error") {
                None | Some(Value::Null) => Ok(StopReason::EndTurn),
                error => Err(turn_failure(error)),
            }),
            Some("turn_aborted") => {
                // Codex reports no tokens for a response that an interrupt
                // cuts short, and doesn't say whether it cut one.
                if let Some(turn) = &mut self.turn {
                    turn.requests.clear();
                }
                self.close(Ok(StopReason::Cancelled))
            }
            Some(kind) if IGNORED_EVENTS.contains(&kind) => Vec::new(),
            _ => vec![Event::LeftOut],
        }
    }

    /// What an item sends. Codex keeps each once, when it ended.
    fn item(&mut self, item: &Value, next_id: &mut i64) -> Vec<Event> {
        let said = |said: String, update: fn(Content) -> SessionUpdate| match said.is_empty() {
            true => Vec::new(),
            false => vec![updated(update(Content::Text(said)))],
        };
        match string(item, "type") {
            Some("UserMessage") => self.open(item, next_id),
            Some("AgentMessage") => {
                let parts = members(item, "content");
                let parts = parts.iter().filter_map(|part| string(part, "text"));
                said(parts.collect(), SessionUpdate::AgentMessage)
            }
            Some("Plan") => {
                let plan = string(item, "text").unwrap_or_default();
                said(plan.to_owned(), SessionUpdate::AgentMessage)
            }
            Some("Reasoning") => {
                let parts = members(item, "summary_text");
                let parts: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
                said(parts.join("\n\n"), SessionUpdate::AgentThought)
            }
            Some("Extension") if is_quiet_extension(item) => Vec::new(),
            // A subagent that ended is no call.
            Some("SubAgentActivity") if string(item, "kind") == Some("completed") => Vec::new(),
            Some(kind) if IGNORED_ITEMS.contains(&kind) => Vec::new(),
            _ => {
                // A patch that failed says why on its standard error.
                let wrote = string(item, "stderr").unwrap_or_default();
                let call = live(item).and_then(|item| ended_call(&item, wrote));
                vec![call.map_or(Event::LeftOut, |call| {
                    updated(SessionUpdate::ToolCall(call))
                })]
            }
        }
    }

    /// Opens a turn with the text of the message `item`, and closes the one
    /// that the message cuts short.
    fn open(&mut self, item: &Value, next_id: &mut i64) -> Vec<Event> {
        let mut sent = self.close(Ok(StopReason::Cancelled));
        let parts = members(item, "content");
        let prompt: Vec<Content> = (parts.iter())
            .filter(|part| string(part, "type") == Some("text"))
            .filter_map(|part| string(part, "text"))
            .map(|text| Content::Text(text.to_owned()))
            .collect();
        let whole = prompt.len() == parts.len();
        *next_id += 1;
        let id = Id::Number(*next_id);
        let prompt = asked(&id, prompt);
        if prompt.is_some() {
            let requests = Vec::new();
            self.turn = Some(Turn { id, requests });
        }
        if prompt.is_none() || !whole {
            sent.push(Event::LeftOut);
        }
        sent.extend(prompt);
        sent
    }

    fn close(&mut self, outcome: Result<StopReason, Error>) -> Vec<Event> {
        let Some(Turn { id, requests }) = self.turn.take() else {
            // No answer can hold the error that ended what was no turn.
            return outcome.err().map(|_| Event::LeftOut).into_iter().collect();
        };
        answered(&id, outcome, &requests, self.model.clone())
    }
}

/// The values in the array `name` of `value`, if it has one.
fn members<'a>(value: &'a Value, name: &str) -> &'a [Value] {
    let values = value.get(name).and_then(Value::as_array);
    values.unwrap_or_default()
}

/// The tokens of one response. Codex keeps every count, but leaves out the
/// ones for the cache and for reasoning from older versions, which count as
/// none.
fn tokens(usage: &Value) -> TurnUsage {
    let count = |name| usage.get(name).and_then(acp::uint);
    TurnUsage {
        input_tokens: count("input_tokens"),
        cached_read_tokens: Some(count("cached_input_tokens").unwrap_or(0)),
        cached_write_tokens: Some(count("cache_write_input_tokens").unwrap_or(0)),
        output_tokens: count("output_tokens"),
        thought_tokens: Some(count("reasoning_output_tokens").unwrap_or(0)),
    }
}

/// Whether `item`, one of an extension's, is a tool call that a session
/// doesn't show either: an image that it made, or a wait.
fn is_quiet_extension(item: &Value) -> bool {
    matches!(
        string(item, "kind"),
        Some("image_gen.generation" | "clock.sleep")
    )
}

/// The tool call `item` as the app server would send it, or `None` if it is
/// something else. Only what [`ended_call`] reads is in it.
fn live(item: &Value) -> Option<Value> {
    let same = |name: &str| item.get(name).cloned().unwrap_or(Value::Null);
    let kind = match string(item, "type")? {
        "Extension" if string(item, "kind") == Some("web.search") => "WebSearch",
        kind => kind,
    };
    let (kind, more) = match kind {
        "CommandExecution" => {
            let words = members(item, "command").iter().filter_map(Value::as_str);
            let words: Vec<String> = words.map(shell_word).collect();
            // Codex keeps an empty output, which it doesn't send.
            let output = string(item, "aggregated_output").filter(|output| !output.is_empty());
            let more = vec![
                ("command", text(&words.join(" "))),
                ("cwd", text(&path(string(item, "cwd")?))),
                ("commandActions", actions(item)),
                ("aggregatedOutput", output.map_or(Value::Null, text)),
            ];
            ("commandExecution", more)
        }
        "FileChange" => ("fileChange", vec![("changes", changes(item)?)]),
        "McpToolCall" => {
            let names = ["server", "tool", "arguments", "result", "error"];
            let more = names.map(|name| (name, same(name)));
            ("mcpToolCall", more.to_vec())
        }
        "DynamicToolCall" => {
            let more = vec![
                ("tool", same("tool")),
                ("arguments", same("arguments")),
                (
                    "success",
                    item.get("success").cloned().unwrap_or(Value::Bool(true)),
                ),
                ("contentItems", same("content_items")),
            ];
            ("dynamicToolCall", more)
        }
        "CollabAgentToolCall" => {
            let tool = text(&camel(string(item, "tool")?));
            ("collabAgentToolCall", vec![("tool", tool)])
        }
        // Codex's newer tools for subagents, each kept once it succeeded.
        "SubAgentActivity" => {
            let tool = match string(item, "kind")? {
                "started" => "spawnAgent",
                "interacted" => "sendMessage",
                "interrupted" => "interruptAgent",
                _ => return None,
            };
            ("collabAgentToolCall", vec![("tool", text(tool))])
        }
        "WebSearch" => ("webSearch", vec![("query", same("query"))]),
        "ImageView" => {
            let path = text(&path(string(item, "path")?));
            ("imageView", vec![("path", path)])
        }
        _ => return None,
    };
    let status = string(item, "status").map_or(Value::Null, |status| text(&camel(status)));
    let mut members = vec![("type", text(kind)), ("id", same("id")), ("status", status)];
    members.extend(more);
    Some(object(members))
}

/// What the command `item` does, as Codex parsed it.
fn actions(item: &Value) -> Value {
    let action = |action: &Value| {
        let kind = camel(string(action, "type").unwrap_or_default());
        let command = string(action, "cmd").map_or(Value::Null, text);
        object(vec![("type", text(&kind)), ("command", command)])
    };
    Value::Array(members(item, "parsed_cmd").iter().map(action).collect())
}

/// What the patch `item` changes, by path, because Codex keeps its files in no
/// order.
fn changes(item: &Value) -> Option<Value> {
    let files = item.get("changes")?.as_object()?;
    let mut files: Vec<_> = files.iter().collect();
    files.sort_by(|(one, _), (other, _)| one.cmp(other));
    let changes = files.into_iter().map(|(path, change)| {
        let diff = string(change, "content").or_else(|| string(change, "unified_diff"));
        object(vec![
            ("path", text(path)),
            ("kind", change.clone()),
            ("diff", text(diff.unwrap_or_default())),
        ])
    });
    Some(Value::Array(changes.collect()))
}

/// `name`, whose words `_` separates, in camel case.
fn camel(name: &str) -> String {
    let mut words = name.split('_');
    let mut camel = words.next().unwrap_or_default().to_owned();
    for word in words {
        let mut rest = word.chars();
        camel.extend(rest.next().map(|first| first.to_ascii_uppercase()));
        camel.push_str(rest.as_str());
    }
    camel
}

/// The path that `uri` names, which Codex keeps some of its paths as.
fn path(uri: &str) -> String {
    let Some(escaped) = uri.strip_prefix("file://") else {
        return uri.to_owned();
    };
    let mut bytes = Vec::new();
    let mut rest = escaped.as_bytes();
    while let [first, after @ ..] = rest {
        let digit = |at: usize| char::from(*after.get(at)?).to_digit(16);
        let escape = digit(0).zip(digit(1)).filter(|_| *first == b'%');
        rest = match escape {
            Some((high, low)) => {
                bytes.push((high * 16 + low) as u8);
                &after[2..]
            }
            None => {
                bytes.push(*first);
                after
            }
        };
    }
    String::from_utf8(bytes).unwrap_or_else(|_| escaped.to_owned())
}

/// `word` as a shell reads it back.
fn shell_word(word: &str) -> String {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"+-./:=@_".contains(&byte);
    match !word.is_empty() && word.bytes().all(plain) {
        true => word.to_owned(),
        false => format!("'{}'", word.replace('\'', r"'\''")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_file_has_a_time_and_an_id() {
        let id = "01a29d8f-a657-7a42-bf1e-b1ed5ff646c5";
        for (name, expected) in [
            (format!("rollout-2026-12-22T11-42-46-{id}.jsonl"), true),
            (format!("rollout-2026-12-22T11-42-46-{id}_{id}.jsonl"), true),
            (format!("rollout-2026-12-22T11-42-46-{id}_.jsonl"), false),
            (
                format!("rollout-2026-12-22T11-42-46-{id}_{id}_{id}.jsonl"),
                false,
            ),
            (format!("rollout-2026-12-22T11-42-46{id}.jsonl"), false),
            (format!("rollout-2026-12-22 11-42-46-{id}.jsonl"), false),
            (format!("rollout-{id}.jsonl"), false),
            (format!("rollout-2026-12-22T11-42-46-{id}.jsonl.zst"), false),
            (format!("2026-12-22T11-42-46-{id}.jsonl"), false),
            ("rollout-é.jsonl".to_owned(), false),
        ] {
            assert_eq!(is_session_file(OsStr::new(&name)), expected, "{name}");
        }
    }

    #[test]
    fn a_path_loses_its_uri() {
        for (uri, expected) in [
            ("file:///home/agent/w", "/home/agent/w"),
            (
                "file:///home/agent/My%20notes/%C3%A9",
                "/home/agent/My notes/é",
            ),
            ("file:///a%2", "/a%2"),
            ("file:///a%zz%", "/a%zz%"),
            ("file:///a%ff", "/a%ff"),
            ("/home/agent/a%20b", "/home/agent/a%20b"),
        ] {
            assert_eq!(path(uri), expected, "{uri}");
        }
    }

    #[test]
    fn a_word_is_quoted_when_a_shell_would_read_it_otherwise() {
        for (word, expected) in [
            ("/usr/bin/bash", "/usr/bin/bash"),
            ("-lc", "-lc"),
            ("", "''"),
            ("echo a > b", "'echo a > b'"),
            ("it's", r"'it'\''s'"),
        ] {
            assert_eq!(shell_word(word), expected);
        }
    }
}
