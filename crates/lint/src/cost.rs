//! Context cost estimation and table formatting for `ap lint --cost`, from
//! SPEC.md's `ap lint` section.

use std::fmt::Write;

use crate::{BYTES_PER_TOKEN, MAX_FILE, tokens};

/// Estimates the tokens for `bytes` UTF-8 bytes as `bytes` divided by
/// [`BYTES_PER_TOKEN`], rounded up.
fn tokens_for_bytes(bytes: usize) -> usize {
    bytes.div_ceil(BYTES_PER_TOKEN)
}

/// The note in the total row.
pub const TOTAL_NOTE: &str =
    "total at start, estimated, without the harness's own prompt and tools";

/// How a harness loads a part of an agent's context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Loaded in full when a session begins (`START` only).
    Start,
    /// Its name and description load at session start, and its body loads on
    /// use (`START` and `ON USE`).
    SummaryAtStart,
    /// Loaded only when invoked (`ON USE` only).
    OnUse,
    /// Its tools load only when the server connects; neither column is counted.
    Runtime,
}

/// One row of the `ap lint --cost` table, before `ap`'s own tools and the
/// total row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// The line of the part's instruction, or for `SYSTEM`, of the first
    /// `SYSTEM`.
    pub line: usize,
    /// Estimated tokens loaded at session start, or `None` for `-`.
    pub start: Option<usize>,
    /// Estimated tokens loaded on use, or `None` for `-`.
    pub on_use: Option<usize>,
    /// The `WHAT` column, with source-chosen names already escaped.
    pub what: String,
}

impl Row {
    /// Row for the agent's `SYSTEM` text, as the adapter writes it.
    pub fn system(line: usize, written: &[u8]) -> Row {
        Row {
            line,
            start: Some(tokens(written)),
            on_use: None,
            what: "SYSTEM".to_owned(),
        }
    }

    /// Row for `SYSTEM` when one of its files exceeds [`MAX_FILE`].
    pub fn system_over_limit(line: usize) -> Row {
        Row {
            line,
            start: None,
            on_use: None,
            what: format!("SYSTEM, {}", over_limit_note()),
        }
    }

    /// Row for `SYSTEM` when one of its files was not checked.
    pub fn system_not_checked(line: usize) -> Row {
        Row {
            line,
            start: None,
            on_use: None,
            what: "SYSTEM, not checked".to_owned(),
        }
    }

    /// Row for the agent's `PROMPT` text.
    pub fn prompt(line: usize, text: &[u8]) -> Row {
        Row {
            line,
            start: Some(tokens(text)),
            on_use: None,
            what: "PROMPT".to_owned(),
        }
    }

    /// Row for `PROMPT` when its file exceeds [`MAX_FILE`].
    pub fn prompt_over_limit(line: usize) -> Row {
        Row {
            line,
            start: None,
            on_use: None,
            what: format!("PROMPT, {}", over_limit_note()),
        }
    }

    /// Row for `PROMPT` when its file was not checked.
    pub fn prompt_not_checked(line: usize) -> Row {
        Row {
            line,
            start: None,
            on_use: None,
            what: "PROMPT, not checked".to_owned(),
        }
    }

    /// Row for a skill, command, subagent, or MCP server that the harness
    /// takes, loaded according to `mode`.
    pub fn component(
        line: usize,
        kind: &str,
        name: &str,
        description: Option<&str>,
        body_bytes: usize,
        mode: Mode,
    ) -> Row {
        let escaped = agentfile::printable(name);
        let (start, on_use, what) = match mode {
            Mode::Start => (
                Some(tokens_for_bytes(body_bytes)),
                None,
                format!("{kind} {escaped}"),
            ),
            Mode::SummaryAtStart => (
                Some(summary_tokens(name, description)),
                Some(tokens_for_bytes(body_bytes)),
                format!("{kind} {escaped}"),
            ),
            Mode::OnUse => (
                None,
                Some(tokens_for_bytes(body_bytes)),
                format!("{kind} {escaped}"),
            ),
            Mode::Runtime => (None, None, format!("{kind} {escaped}, tools not counted")),
        };
        Row {
            line,
            start,
            on_use,
            what,
        }
    }

    /// Row for a skill, command, or subagent whose file exceeds [`MAX_FILE`].
    pub fn component_over_limit(line: usize, kind: &str, name: &str) -> Row {
        Row {
            line,
            start: None,
            on_use: None,
            what: format!(
                "{kind} {}, {}",
                agentfile::printable(name),
                over_limit_note()
            ),
        }
    }

    /// Row for an MCP server that the harness registers.
    pub fn mcp_server(line: usize, name: &str) -> Row {
        Row::component(line, "MCP", name, None, 0, Mode::Runtime)
    }

    /// Row for a source (`SKILL`, `MCP`, or `PLUGIN`) that was not checked.
    pub fn not_checked_source(line: usize, kind: &str, source: &str) -> Row {
        Row {
            line,
            start: None,
            on_use: None,
            what: format!("{kind} {}, not checked", agentfile::printable(source)),
        }
    }

    /// Row for a single unchecked item named `label` (such as an oversized
    /// `Agentfile`).
    pub fn not_checked(line: usize, label: &str) -> Row {
        Row {
            line,
            start: None,
            on_use: None,
            what: format!("{}, not checked", agentfile::printable(label)),
        }
    }
}

/// Estimates the tokens a harness loads at session start for a component with
/// `name` and optional `description`: `"{name}: {description}"` when
/// `description` is non-empty, or `name` alone otherwise.
pub fn summary_tokens(name: &str, description: Option<&str>) -> usize {
    let bytes = match description.filter(|desc| !desc.is_empty()) {
        Some(desc) => name.len() + 2 + desc.len(),
        None => name.len(),
    };
    tokens_for_bytes(bytes)
}

/// Short note for a part with a file past [`MAX_FILE`].
fn over_limit_note() -> String {
    format!("over {} MiB", MAX_FILE >> 20)
}

fn opt(count: Option<usize>) -> String {
    match count {
        Some(n) => n.to_string(),
        None => "-".to_owned(),
    }
}

/// Renders the `ap lint --cost` table for `rows` (sorted by line, then `WHAT`),
/// an optional `ap_tools` JSON payload of tools offered by `ap`'s own MCP
/// server (`None` when it offers none), and the total row at the end.
pub fn table(rows: &[Row], ap_tools: Option<&[u8]>) -> String {
    let mut sorted: Vec<&Row> = rows.iter().collect();
    sorted.sort_by(|a, b| (a.line, &a.what).cmp(&(b.line, &b.what)));

    let ap_tokens = ap_tools.map(tokens);
    let total: usize = sorted
        .iter()
        .filter_map(|row| row.start)
        .chain(ap_tokens)
        .sum();

    let mut formatted: Vec<(String, String, String, &str)> = Vec::with_capacity(sorted.len() + 1);
    for row in &sorted {
        formatted.push((
            opt(row.start),
            opt(row.on_use),
            row.line.to_string(),
            row.what.as_str(),
        ));
    }
    if let Some(count) = ap_tokens {
        formatted.push((
            count.to_string(),
            "-".to_owned(),
            "-".to_owned(),
            "ap's own tools",
        ));
    }

    let total_str = total.to_string();
    let start_w = formatted
        .iter()
        .map(|(s, ..)| s.len())
        .chain([5, total_str.len()])
        .max()
        .unwrap_or(5);
    let on_use_w = formatted
        .iter()
        .map(|(_, u, ..)| u.len())
        .chain([6])
        .max()
        .unwrap_or(6);
    let line_w = formatted
        .iter()
        .map(|(_, _, l, _)| l.len())
        .chain([4])
        .max()
        .unwrap_or(4);

    let mut out = format!(
        "{:>start_w$}  {:>on_use_w$}  {:>line_w$}  WHAT\n",
        "START", "ON USE", "LINE"
    );
    for (start, on_use, line, what) in &formatted {
        let _ = writeln!(
            out,
            "{start:>start_w$}  {on_use:>on_use_w$}  {line:>line_w$}  {what}"
        );
    }
    let _ = writeln!(
        out,
        "{total_str:>start_w$}  {:on_use_w$}  {:line_w$}  {TOTAL_NOTE}",
        "", ""
    );
    out
}
