//! The rules of `ap lint`, from SPEC.md's `ap lint` section: what each one
//! flags in the text that an agent's context gets, and what its finding
//! says. They take text and names, and read nothing, so a test reaches every
//! rule without a store.
//!
//! - `system-size` flags a `SYSTEM` text, as the adapter writes it, of more
//!   than [`SYSTEM_LINES`] lines.
//! - `system-unread` flags a `SYSTEM` text, as the adapter writes it, of more
//!   bytes than the harness reads.
//! - `skill-size` flags a skill whose `SKILL.md` has more than
//!   [`SKILL_LINES`] lines. [`past_skill_size`] words it for any `SKILL.md`
//!   past [`MAX_FILE`].
//! - `duplicate-text` flags a paragraph of [`PARAGRAPH_WORDS`] words or more
//!   that is twice in the `SYSTEM` text and the skills' bodies.
//! - `rule-conflict` flags two lines in the `SYSTEM` text and the skills'
//!   bodies that contradict each other.
//! - `trigger-overlap` flags two skills whose descriptions share at least
//!   [`OVERLAP_SHARE`] of their words, among the first [`OVERLAP_SKILLS`].
//!
//! A text past [`MAX_FILE`] gets the size finding of its rule, and no other
//! rule reads it. [`tokens`] estimates the token count of a text for
//! `ap lint --cost`.

#![forbid(unsafe_code)]

pub mod cost;
mod tokens;

pub use tokens::{BYTES_PER_TOKEN, tokens};

use std::collections::{HashMap, HashSet};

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

/// The smallest share of words that `trigger-overlap` flags, as a fraction
/// `(numerator, denominator)`: two thirds. This limit is ours.
pub const OVERLAP_SHARE: (usize, usize) = (2, 3);

/// The most skills that `trigger-overlap` compares, because its time grows
/// with the square of their number. This limit is ours.
pub const OVERLAP_SKILLS: usize = 1_000;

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
/// which the adapter writes as `written` (with the harness reading at most
/// `system_limit` bytes, if it has a limit), and whose skills are `skills`, in
/// the order of their lines, then of their messages. Leave out every
/// `SYSTEM` value when one of them wasn't read, so that no rule reads a part
/// of the `SYSTEM` text.
pub fn check(
    system: &[Value],
    written: &[u8],
    system_limit: Option<usize>,
    skills: &[Skill],
) -> Vec<Finding> {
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
            if let Some(limit) = system_limit
                && written.len() > limit
            {
                found.push(Finding {
                    line: first.line,
                    message: format!(
                        "system-unread: SYSTEM has {} bytes, over {limit}",
                        written.len()
                    ),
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
            past_skill_size("skill", name)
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
    let pieces = pieces(system, &read);
    found.extend(duplicate_text(&pieces));
    found.extend(rule_conflict(&pieces));
    found.extend(trigger_overlap(&read));
    found.sort_by(|a, b| (a.line, &a.message).cmp(&(b.line, &b.message)));
    found
}

/// What `skill-size` says of a `SKILL.md` past [`MAX_FILE`], which is that of
/// the `kind` of component named `name`, such as a `skill`.
pub fn past_skill_size(kind: &str, name: &str) -> String {
    format!("skill-size: the SKILL.md of {kind} {name} {}", past_size())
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

/// A text that `duplicate-text` and `rule-conflict` read: a `SYSTEM` value,
/// or a skill's body.
struct Piece<'a> {
    line: usize,
    name: String,
    /// The text, which starts on line `first` of its file.
    text: &'a [u8],
    first: usize,
}

/// The `SYSTEM` values and skill bodies that `duplicate-text` and
/// `rule-conflict` read, in the order of their lines, then of their names.
fn pieces<'a>(system: &[Value<'a>], skills: &[&Skill<'a>]) -> Vec<Piece<'a>> {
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
    pieces
}

/// ` of <name>` when `other` is a different piece from `index`, and empty
/// within the same piece.
fn of_piece(pieces: &[Piece], index: usize, other: usize) -> String {
    match other == index {
        true => String::new(),
        false => format!(" of {}", pieces[other].name),
    }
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
fn duplicate_text(pieces: &[Piece]) -> Vec<Finding> {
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
            let of = of_piece(pieces, index, other);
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

/// A line's piece index and 1-based line number in its file.
type Line = (usize, usize);

/// `rule-conflict`'s findings: one for each line outside a code fence that
/// contradicts an earlier line in `pieces`. Each finding has the later
/// piece's line and names the first earlier line it contradicts.
fn rule_conflict(pieces: &[Piece]) -> Vec<Finding> {
    let mut positives: HashMap<String, Line> = HashMap::new();
    let mut negatives: HashMap<String, Line> = HashMap::new();
    let mut found = Vec::new();
    for (index, piece) in pieces.iter().enumerate() {
        let mut fence: Option<(u8, usize)> = None;
        for (offset, raw) in piece.text.split(|byte| *byte == b'\n').enumerate() {
            let number = piece.first + offset;
            let line = String::from_utf8_lossy(raw);
            let trimmed = line.trim();
            if let Some(open) = fence {
                if closes_fence(trimmed, open) {
                    fence = None;
                }
                continue;
            }
            if let Some(open) = opens_fence(trimmed) {
                fence = Some(open);
                continue;
            }
            let normalized = normalize(trimmed);
            if normalized.is_empty() {
                continue;
            }
            let here = (index, number);
            let conflict = if let Some(rest) = negative_rest(&normalized) {
                let hit = earlier(
                    positives.get(rest).copied(),
                    negatives.get(&normalized).copied(),
                );
                negatives.entry(rest.to_string()).or_insert(here);
                positives.entry(normalized).or_insert(here);
                hit
            } else {
                let stripped = positive_rest(&normalized);
                let hit = earlier(
                    negatives.get(&normalized).copied(),
                    stripped.and_then(|rest| negatives.get(rest).copied()),
                );
                if let Some(rest) = stripped {
                    positives.entry(rest.to_string()).or_insert(here);
                }
                positives.entry(normalized).or_insert(here);
                hit
            };
            if let Some((other, other_line)) = conflict {
                let of = of_piece(pieces, index, other);
                found.push(Finding {
                    line: piece.line,
                    message: format!(
                        "rule-conflict: line {number} of {} contradicts line {other_line}{of}",
                        piece.name
                    ),
                });
            }
        }
    }
    found
}

fn earlier(a: Option<Line>, b: Option<Line>) -> Option<Line> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The fence character and length that open a fenced code block at the start
/// of `line`, if it opens one. Per CommonMark, a backtick fence's info string
/// cannot hold a backtick, so inline triple-backtick code is not a fence.
fn opens_fence(line: &str) -> Option<(u8, usize)> {
    let byte = *line.as_bytes().first()?;
    if byte != b'`' && byte != b'~' {
        return None;
    }
    let length = line.bytes().take_while(|b| *b == byte).count();
    let valid = length >= 3 && (byte == b'~' || !line[length..].contains('`'));
    valid.then_some((byte, length))
}

/// Whether `line` closes a fenced code block that opened with `length` copies
/// of `byte`.
fn closes_fence(line: &str, (byte, length): (u8, usize)) -> bool {
    let run = line.bytes().take_while(|b| *b == byte).count();
    run >= length && line[run..].trim().is_empty()
}

/// `line` without a leading Markdown list marker (`-`, `*`, `+`, or digits
/// followed by `.` or `)`) and the whitespace after it.
fn strip_list_marker(line: &str) -> &str {
    let rest = if let Some(rest) = line.strip_prefix(['-', '*', '+']) {
        Some(rest)
    } else {
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        (digits > 0)
            .then(|| line[digits..].strip_prefix(['.', ')']))
            .flatten()
    };
    match rest {
        Some(rest) if rest.is_empty() || rest.starts_with(char::is_whitespace) => rest.trim_start(),
        _ => line,
    }
}

/// `line` in lowercase, without a leading list marker or trailing end
/// punctuation, with whitespace runs collapsed to a single space.
fn normalize(line: &str) -> String {
    let stripped = strip_list_marker(line).trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, '.' | '!' | '?' | ';' | ':' | ',')
    });
    let mut words = stripped.split_whitespace();
    let Some(first) = words.next() else {
        return String::new();
    };
    let mut out = first.to_lowercase();
    for word in words {
        out.push(' ');
        out.push_str(&word.to_lowercase());
    }
    out
}

/// The rest of a negative line after its leading `never`, `do not`, `don't`,
/// or `must not`, if it is negative and has text after that prefix.
fn negative_rest(line: &str) -> Option<&str> {
    ["never ", "do not ", "don't ", "must not "]
        .into_iter()
        .find_map(|prefix| line.strip_prefix(prefix))
}

/// `line` without a leading `always`, `must`, or `do`, if it starts with one
/// and has text after it, excluding bare negative phrases `do not` and
/// `must not`.
fn positive_rest(line: &str) -> Option<&str> {
    if matches!(line, "do not" | "must not") {
        return None;
    }
    ["always ", "must ", "do "]
        .into_iter()
        .find_map(|prefix| line.strip_prefix(prefix))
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

/// `trigger-overlap`'s findings: one for each skill whose description shares
/// at least [`OVERLAP_SHARE`] of its unique lowercase alphanumeric words with
/// an earlier one's, in the order of their lines, then of their names. Each
/// finding has the later skill's line and names the first such skill and the
/// later one, escaped as approval prompts do. It compares the first
/// [`OVERLAP_SKILLS`], and one more finding names the first skill past them.
fn trigger_overlap(skills: &[&Skill]) -> Vec<Finding> {
    let mut described: Vec<(usize, String, String)> = skills
        .iter()
        .filter_map(|skill| {
            let text = extensions::skill::description(skill.text)?;
            Some((skill.line, agentfile::printable(skill.name), text))
        })
        .collect();
    described.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let mut found = Vec::new();
    if let Some((line, name, _)) = described.get(OVERLAP_SKILLS) {
        found.push(Finding {
            line: *line,
            message: format!(
                "trigger-overlap: compares only the first {OVERLAP_SKILLS} of {} skills, and none from {name} on",
                described.len()
            ),
        });
        described.truncate(OVERLAP_SKILLS);
    }
    let (num, den) = OVERLAP_SHARE;
    // The skills so far that have each word, and how many words each has, so
    // that a skill is compared only by the words that it shares.
    let mut having: HashMap<String, Vec<usize>> = HashMap::new();
    let mut sizes: Vec<usize> = Vec::new();
    for (index, (line, name, text)) in described.iter().enumerate() {
        let words = words(text);
        let size = words.len();
        let mut shares = vec![0; index];
        for word in words {
            let earlier = having.entry(word).or_default();
            for other in earlier.iter() {
                shares[*other] += 1;
            }
            earlier.push(index);
        }
        sizes.push(size);
        let total = |other: usize, shared: usize| size + sizes[other] - shared;
        let first = (shares.into_iter().enumerate())
            .find(|&(other, shared)| shared > 0 && shared * den >= total(other, shared) * num);
        let Some((other, shared)) = first else {
            continue;
        };
        let total = total(other, shared);
        let unit = match total == 1 {
            true => "word",
            false => "words",
        };
        found.push(Finding {
            line: *line,
            message: format!(
                "trigger-overlap: skills {} and {name} share {shared} of {total} {unit}",
                described[other].1
            ),
        });
    }
    found
}

/// The unique words of `text`, each a run of letters and digits, in
/// lowercase.
fn words(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}
