//! The rules of `ap lint`, from SPEC.md's `ap lint` section: what each one
//! flags in the text that an agent's context gets, and what its finding
//! says. They take text and names, and read nothing, so a test reaches every
//! rule without a store.
//!
//! - `system-size` flags a `SYSTEM` text, as the adapter writes it, of more
//!   than [`SYSTEM_LINES`] lines.
//! - `skill-size` flags a skill whose `SKILL.md` has more than
//!   [`SKILL_LINES`] lines.
//! - `duplicate-text` flags a paragraph of [`PARAGRAPH_WORDS`] words or more
//!   that is twice in the `SYSTEM` text and the skills' bodies.
//!
//! A text past [`MAX_FILE`] gets the size finding of its rule, and no other
//! rule reads it.

#![forbid(unsafe_code)]

use std::collections::HashMap;

/// The most bytes of a file that `ap lint` reads.
pub const MAX_FILE: usize = 1 << 20;

/// The first bytes of `text`, as many as a rule reads: [`MAX_FILE`], and one
/// more, which tells a text that fits from one that doesn't.
pub fn head(text: &[u8]) -> &[u8] {
    &text[..text.len().min(MAX_FILE + 1)]
}

/// The most lines that the `SYSTEM` text has before `system-size` flags it.
/// Claude Code's page on memory, <https://code.claude.com/docs/en/memory>,
/// says "target under 200 lines per CLAUDE.md file".
pub const SYSTEM_LINES: usize = 200;

/// The most lines that a `SKILL.md` has before `skill-size` flags it. The
/// Agent Skills specification, <https://agentskills.io/specification>, says
/// "Keep your main `SKILL.md` under 500 lines".
pub const SKILL_LINES: usize = 500;

/// The fewest words of a paragraph that `duplicate-text` flags. This limit
/// is ours.
pub const PARAGRAPH_WORDS: usize = 20;

/// A `SYSTEM` value, which the adapter joins with the others into the
/// `SYSTEM` text.
pub struct Value<'a> {
    /// The line of its `SYSTEM`.
    pub line: usize,
    /// The file that a bare path names, as written, or `None` for text in
    /// the Agentfile.
    pub file: Option<&'a str>,
    /// Its bytes, of which a reader needs no more than [`MAX_FILE`] + 1.
    pub text: &'a [u8],
}

/// A skill that the harness takes.
pub struct Skill<'a> {
    /// The line of the instruction that brought it in.
    pub line: usize,
    pub name: &'a str,
    /// Its `SKILL.md`, of which a reader needs no more than [`MAX_FILE`] + 1
    /// bytes.
    pub text: &'a [u8],
}

/// What a rule found: a warning about the instruction on `line`, whose
/// message starts with the rule's name and a colon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub line: usize,
    pub message: String,
}

/// What the rules find in an agent whose `SYSTEM` values are `system`,
/// which the adapter writes as `written`, and whose skills are `skills`, in
/// the order of their lines, then of their messages. Leave out every
/// `SYSTEM` value when one of them wasn't read, so that no rule reads a part
/// of the `SYSTEM` text.
pub fn check(system: &[Value], written: &[u8], skills: &[Skill]) -> Vec<Finding> {
    let mut found = Vec::new();
    // Each value past the size gets a finding, and stands for the `SYSTEM`
    // text, which no other rule reads.
    let past = || system.iter().filter(|value| value.text.len() > MAX_FILE);
    let system = match system.first() {
        Some(first) if past().next().is_some() => {
            found.extend(past().map(|past| Finding {
                line: first.line,
                message: format!("system-size: {} {}", value_name(past), past_size()),
            }));
            &[]
        }
        Some(first) => {
            let lines = lines(written);
            if lines > SYSTEM_LINES {
                found.push(Finding {
                    line: first.line,
                    message: format!("system-size: SYSTEM has {lines} lines, over {SYSTEM_LINES}"),
                });
            }
            system
        }
        None => system,
    };
    let mut read = Vec::new();
    for skill in skills {
        let name = skill.name;
        let message = if skill.text.len() > MAX_FILE {
            format!("skill-size: the SKILL.md of skill {name} {}", past_size())
        } else {
            read.push(skill);
            match lines(skill.text) {
                lines if lines > SKILL_LINES => {
                    format!("skill-size: skill {name} has {lines} lines, over {SKILL_LINES}")
                }
                _ => continue,
            }
        };
        found.push(Finding {
            line: skill.line,
            message,
        });
    }
    found.extend(duplicate_text(system, &read));
    found.sort_by(|a, b| (a.line, &a.message).cmp(&(b.line, &b.message)));
    found
}

/// What a size finding says of a text past [`MAX_FILE`].
fn past_size() -> String {
    format!(
        "is over {} MiB, the most that `ap lint` reads",
        MAX_FILE >> 20
    )
}

/// The lines of `text`. A last line with no newline is one.
fn lines(text: &[u8]) -> usize {
    let ended = text.iter().filter(|byte| **byte == b'\n').count();
    ended + usize::from(!text.is_empty() && !text.ends_with(b"\n"))
}

/// What a message calls a `SYSTEM` value.
fn value_name(value: &Value) -> String {
    match value.file {
        Some(file) => file.to_string(),
        None => format!("the SYSTEM text on line {}", value.line),
    }
}

/// A text that `duplicate-text` reads: a `SYSTEM` value, or a skill's body.
struct Piece<'a> {
    line: usize,
    name: String,
    /// The text, which starts on line `first` of its file.
    text: &'a [u8],
    first: usize,
}

/// A paragraph's first and last line in a piece, by the piece's index.
type Place = (usize, usize, usize);

/// `duplicate-text`'s findings: one for each paragraph of
/// [`PARAGRAPH_WORDS`] words or more that an earlier piece, or an earlier
/// paragraph of the same one, holds too. The pieces come in the order of
/// their lines, then of their names, and the finding names the first place
/// that holds the paragraph. Two paragraphs are the same when their words,
/// the runs of characters between whitespace, are the same, so a paragraph
/// wrapped in another place is the same paragraph.
fn duplicate_text(system: &[Value], skills: &[&Skill]) -> Vec<Finding> {
    let values = system.iter().map(|value| Piece {
        line: value.line,
        name: value_name(value),
        text: value.text,
        first: 1,
    });
    let bodies = skills.iter().map(|skill| {
        let body = extensions::skill::body(skill.text);
        Piece {
            line: skill.line,
            name: format!("skill {}", skill.name),
            text: &skill.text[body..],
            first: lines(&skill.text[..body]) + 1,
        }
    });
    let mut pieces: Vec<Piece> = values.chain(bodies).collect();
    pieces.sort_by(|a, b| (a.line, &a.name).cmp(&(b.line, &b.name)));
    let mut seen: HashMap<Vec<u8>, Place> = HashMap::new();
    let mut found = Vec::new();
    for (index, piece) in pieces.iter().enumerate() {
        for (words, start, end) in paragraphs(piece.text, piece.first) {
            if words.split(|byte| *byte == b' ').count() < PARAGRAPH_WORDS {
                continue;
            }
            let Some(&(other, from, to)) = seen.get(&words) else {
                seen.insert(words, (index, start, end));
                continue;
            };
            let (span, verb) = match start == end {
                true => (format!("line {start}"), "repeats"),
                false => (format!("lines {start} to {end}"), "repeat"),
            };
            let of = match other == index {
                true => String::new(),
                false => format!(" of {}", pieces[other].name),
            };
            let repeated = match from == to {
                true => format!("line {from}"),
                false => format!("lines {from} to {to}"),
            };
            found.push(Finding {
                line: piece.line,
                message: format!(
                    "duplicate-text: {span} of {} {verb} {repeated}{of}",
                    piece.name
                ),
            });
        }
    }
    found
}

/// The paragraphs of `text`, whose first line is line `first`: each run of
/// lines that aren't blank, as its words joined by one space, with its first
/// and last line.
fn paragraphs(text: &[u8], first: usize) -> Vec<(Vec<u8>, usize, usize)> {
    let mut found = Vec::new();
    let mut open: Option<(Vec<u8>, usize, usize)> = None;
    for (index, line) in text.split(|byte| *byte == b'\n').enumerate() {
        let number = first + index;
        let line = String::from_utf8_lossy(line);
        let mut words = line.split_whitespace().peekable();
        if words.peek().is_none() {
            found.extend(open.take());
            continue;
        }
        let (joined, _, end) = open.get_or_insert_with(|| (Vec::new(), number, number));
        *end = number;
        for word in words {
            if !joined.is_empty() {
                joined.push(b' ');
            }
            joined.extend_from_slice(word.as_bytes());
        }
    }
    found.extend(open);
    found
}
