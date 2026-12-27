//! Extracts the units of SPEC.md, by the rule in HARNESS.md.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    pub heading: String,
    pub text: String,
    /// The kind of its waiver, or `None` if it has none.
    pub waived: Option<&'static str>,
}

/// The units of SPEC.md, and what is wrong with its waivers.
#[derive(Debug)]
pub struct Extracted {
    pub units: Vec<Unit>,
    /// Each waiver that waives no sentence, names no kind on the list, or
    /// starts a line with text after it, by its line.
    pub findings: Vec<(usize, String)>,
}

const MARKERS: [&str; 3] = ["*Proposed*", "*Proposed:*", "**Planned.**"];

/// What a waiver, `<!-- waived: <kind> -->`, can say its sentence is.
/// HARNESS.md says what each means.
pub const KINDS: [&str; 10] = [
    "advice", "example", "intro", "label", "pointer", "policy", "summary", "term", "vendor", "why",
];

const MISPLACED: &str = "this waiver isn't directly before a sentence. Put it on a line of its own above a paragraph or a list item, to waive its first sentence, or just before a sentence inside a line";
const CUTS: &str = "this waiver ends the paragraph above it in the middle of a sentence, which would change that sentence. Put it just before the sentence it waives";
const SECOND: &str = "another waiver follows this one before the same sentence. Keep one of them";
const STARTS_LINE: &str = "a waiver at the start of a line with text after it turns that line into raw HTML. Put the waiver on a line of its own, or at the end of the line before";

/// Returns the units that are promises or waived, in document order, and
/// what is wrong with the waivers. Marked units are left out.
pub fn extract(spec: &str) -> Result<Extracted, String> {
    extract_with(spec, false)
}

/// Returns every unit, marked or not, in document order.
pub fn extract_all(spec: &str) -> Result<Vec<Unit>, String> {
    extract_with(spec, true).map(|extracted| extracted.units)
}

fn extract_with(spec: &str, keep_marked: bool) -> Result<Extracted, String> {
    let lines: Vec<&str> = spec.lines().collect();
    let mut extractor = Extractor {
        keep_marked,
        ..Extractor::default()
    };
    let mut headings = HashSet::new();
    let mut fence: Option<(u8, usize)> = None;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if let Some(open) = fence {
            if closes_fence(trimmed, open) {
                fence = None;
            }
            continue;
        }
        if !trimmed.is_empty() && !line.starts_with("  ") {
            extractor.marked_item = false;
        }
        // A line left of the open numbered item's text ends that item, unless
        // it only continues the paragraph. A numbered line there starts its
        // sibling, and sets the column again.
        let indent = line.len() - trimmed.len();
        let left = extractor
            .numbered
            .take_if(|column| !trimmed.is_empty() && indent < *column);
        if let Some(open) = opens_fence(trimmed) {
            extractor.flush();
            fence = Some(open);
        } else if matches!(trimmed.trim_end(), "" | ">") {
            // A bare `>` is a blank line inside a blockquote.
            extractor.flush();
        } else if let Some(title) = heading(line) {
            extractor.flush();
            if !headings.insert(title.to_string()) {
                return Err(format!("duplicate heading `{title}`"));
            }
            extractor.heading = Some(title.to_string());
        } else if trimmed.starts_with('|') {
            extractor.flush();
            let next_is_separator = lines.get(index + 1).is_some_and(|l| is_separator(l));
            if !next_is_separator && !is_separator(line) {
                extractor.push(trimmed, index);
                extractor.flush_whole();
            }
        } else {
            let body = trimmed.strip_prefix("> ").unwrap_or(trimmed);
            // As in CommonMark, a numbered line interrupts a paragraph only
            // from 1, so a wrapped "125. " continues it.
            let item = list_item(body).filter(|(_, number)| {
                number.is_none_or(|n| {
                    n.trim_start_matches('0') == "1" || extractor.block.is_empty() || left.is_some()
                })
            });
            // CommonMark reads a line that starts with a comment as raw HTML,
            // which hides nothing only when the comment is all of it. That
            // comment ends the paragraph before it.
            if let Some((comment, rest)) = leading_waiver(item.map_or(body, |(item, _)| item)) {
                if !rest.trim().is_empty() {
                    extractor
                        .findings
                        .push((index + 1, STARTS_LINE.to_string()));
                } else if item.is_none() {
                    // A sentence that the waiver cut in two would change.
                    if (extractor.block.last()).is_some_and(|line| !ends_sentence(line.trim_end()))
                    {
                        extractor.findings.push((index + 1, CUTS.to_string()));
                    }
                    extractor.flush();
                    let kind = extractor.kind(comment, index + 1);
                    extractor.pending = kind.map(|kind| Waiver {
                        at: 0,
                        line: index + 1,
                        kind,
                    });
                    continue;
                }
            }
            if let Some((item, number)) = item {
                // An empty block keeps the waiver on the line above.
                if !extractor.block.is_empty() {
                    extractor.flush();
                }
                extractor.marked_item = false;
                extractor.in_item = true;
                if let Some(number) = number {
                    extractor.numbered = Some(indent + number.len() + 2);
                }
                extractor.push(item, index);
            } else {
                if !extractor.block.is_empty() {
                    extractor.numbered = extractor.numbered.or(left);
                }
                extractor.push(body, index);
            }
        }
    }
    extractor.flush();
    let mut findings = extractor.findings;
    findings.sort();
    Ok(Extracted {
        units: extractor.units,
        findings,
    })
}

/// A waiver, and the sentence it waives: the one that starts at `at` in its
/// block's text.
struct Waiver {
    at: usize,
    line: usize,
    kind: &'static str,
}

#[derive(Default)]
struct Extractor<'a> {
    heading: Option<String>,
    block: Vec<&'a str>,
    /// The line, from 1, that the current block starts on.
    block_line: usize,
    /// Each unit's index in `units`.
    seen: HashMap<(String, String), usize>,
    units: Vec<Unit>,
    /// The current block began as a list item.
    in_item: bool,
    /// The column where the open numbered list item's text starts.
    numbered: Option<usize>,
    /// A marker earlier in this list item covers what follows it.
    marked_item: bool,
    keep_marked: bool,
    /// A waiver on a line of its own, for the first sentence of the next block.
    pending: Option<Waiver>,
    findings: Vec<(usize, String)>,
}

impl<'a> Extractor<'a> {
    fn push(&mut self, text: &'a str, index: usize) {
        if self.block.is_empty() {
            self.block_line = index + 1;
        }
        self.block.push(text);
    }

    /// The block's text, with the waivers taken out, and the waivers.
    fn take_text(&mut self) -> Option<(String, Vec<Waiver>)> {
        let lines = self.block.join("\n");
        self.block.clear();
        let (text, mut waivers) = self.strip(&lines);
        if let Some(pending) = self.pending.take() {
            waivers.insert(0, pending);
        }
        let marked = MARKERS.iter().any(|m| text.contains(m)) || self.marked_item;
        self.marked_item = marked && (self.in_item || self.marked_item);
        self.in_item = false;
        if text.is_empty() || (marked && !self.keep_marked) {
            for waiver in waivers {
                self.misplaced(waiver.line);
            }
            return None;
        }
        Some((text, waivers))
    }

    /// Takes each waiver out of a block's lines, before they are split, so
    /// that no unit's text changes. Collapses the whitespace, and places each
    /// waiver at the first word after it.
    fn strip(&mut self, lines: &str) -> (String, Vec<Waiver>) {
        let mut comments = Vec::new();
        let mut after = 0;
        for at in outside_code(lines) {
            if at < after || lines.as_bytes()[at] != b'<' {
                continue;
            }
            if let Some((comment, rest)) = leading_waiver(&lines[at..]) {
                after = lines.len() - rest.len();
                comments.push((at, after, comment));
            }
        }
        let mut comments = comments.into_iter().peekable();
        let mut text = String::new();
        let mut waivers = Vec::new();
        let mut waiting = Vec::new();
        let mut space = false;
        let mut after = 0;
        for (at, c) in lines.char_indices() {
            if at < after {
                continue;
            }
            if let Some((_, end, comment)) = comments.next_if(|(start, ..)| *start == at) {
                after = end;
                let line = self.block_line + lines[..at].matches('\n').count();
                waiting.extend(self.kind(comment, line).map(|kind| (line, kind)));
            } else if c.is_whitespace() {
                space = !text.is_empty();
            } else {
                if space {
                    text.push(' ');
                    space = false;
                }
                let at = text.len();
                waivers.extend(
                    waiting
                        .drain(..)
                        .map(|(line, kind)| Waiver { at, line, kind }),
                );
                text.push(c);
            }
        }
        for (line, _) in waiting {
            self.misplaced(line);
        }
        (text, waivers)
    }

    /// The kind that the waiver `comment`, on `line`, names. A kind not on
    /// the list is a finding.
    fn kind(&mut self, comment: &str, line: usize) -> Option<&'static str> {
        let named = comment.trim().strip_prefix("waived:").map(str::trim);
        let kind = KINDS.into_iter().find(|kind| Some(*kind) == named);
        if kind.is_none() {
            self.findings.push((
                line,
                format!(
                    "the waiver `<!--{comment}-->` names no kind on the list. Write `<!-- waived: <kind> -->`, where the kind is one of {}",
                    KINDS.join(", ")
                ),
            ));
        }
        kind
    }

    fn misplaced(&mut self, line: usize) {
        self.findings.push((line, MISPLACED.to_string()));
    }

    /// Ends a paragraph or list item, which holds any number of sentences.
    fn flush(&mut self) {
        let Some((text, waivers)) = self.take_text() else {
            return;
        };
        let mut waivers = waivers.into_iter().peekable();
        for (start, sentence) in sentences(&text) {
            let mut here: Option<Waiver> = None;
            while let Some(waiver) = waivers.next_if(|waiver| waiver.at <= start) {
                if waiver.at != start {
                    self.misplaced(waiver.line);
                } else if let Some(earlier) = here.replace(waiver) {
                    self.findings.push((earlier.line, SECOND.to_string()));
                }
            }
            let kind = here.as_ref().map(|waiver| waiver.kind);
            if !self.add(sentence.to_string(), kind)
                && let Some(waiver) = here
            {
                self.misplaced(waiver.line);
            }
        }
        for waiver in waivers {
            self.misplaced(waiver.line);
        }
    }

    /// Ends a table row, which is one unit however many full stops it has.
    /// The row starts with `|`, so no waiver is directly before it.
    fn flush_whole(&mut self) {
        if let Some((text, waivers)) = self.take_text() {
            for waiver in waivers {
                self.misplaced(waiver.line);
            }
            self.add(text, None);
        }
    }

    /// Adds a unit, or waives the one it repeats. Says whether `text` is a
    /// unit.
    fn add(&mut self, text: String, waived: Option<&'static str>) -> bool {
        let Some(heading) = &self.heading else {
            return false;
        };
        if text.ends_with(':') {
            return false;
        }
        match self.seen.entry((heading.clone(), text.clone())) {
            Entry::Occupied(seen) => {
                let unit = &mut self.units[*seen.get()];
                unit.waived = unit.waived.or(waived);
            }
            Entry::Vacant(slot) => {
                slot.insert(self.units.len());
                self.units.push(Unit {
                    heading: heading.clone(),
                    text,
                    waived,
                });
            }
        }
        true
    }
}

/// The heading whose sub-headings are the `ap` commands.
const COMMANDS: &str = "Commands";

/// When SPEC.md says a command arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrives {
    V010,
    Later,
    Proposal,
}

/// An entry under the Commands heading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// The entry's heading, such as `ap build`.
    pub name: String,
    pub arrives: Arrives,
    /// The headings that the entry says specify the command, as in
    /// "[Build](#build) specifies `ap build`."
    pub specified_by: Vec<String>,
}

/// Whether each line is a fence or inside one.
pub fn fenced(lines: &[&str]) -> Vec<bool> {
    let mut fence: Option<(u8, usize)> = None;
    let inside = |line: &&str| {
        let trimmed = line.trim_start();
        match fence {
            Some(open) if closes_fence(trimmed, open) => fence = None,
            Some(_) => {}
            None => fence = opens_fence(trimmed),
        }
        // A closing fence has just cleared `fence`, and is still fenced.
        fence.is_some() || opens_fence(trimmed).is_some()
    };
    lines.iter().map(inside).collect()
}

/// A heading's depth, its title, and its line.
pub type Heading<'a> = (usize, &'a str, usize);

/// Every heading, in document order.
pub fn headings_of<'a>(lines: &[&'a str], fenced: &[bool]) -> Vec<Heading<'a>> {
    let mut found = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if !fenced[index]
            && let Some(title) = heading(line)
        {
            let depth = line.bytes().take_while(|b| *b == b'#').count();
            found.push((depth, title, index));
        }
    }
    found
}

pub fn headings(spec: &str) -> HashSet<String> {
    let lines: Vec<&str> = spec.lines().collect();
    let titles = headings_of(&lines, &fenced(&lines)).into_iter();
    titles.map(|(_, title, _)| title.to_string()).collect()
}

/// Where the heading `title` and those nested in it are among `headings`. They
/// run to the next heading at its depth or above. `None` if there is no such
/// heading.
pub fn section(headings: &[Heading], title: &str) -> Option<Range<usize>> {
    let at = headings.iter().position(|(_, found, _)| *found == title)?;
    let (depth, after) = (headings[at].0, at + 1);
    let nested = headings[after..].iter().take_while(|next| next.0 > depth);
    Some(at..after + nested.count())
}

/// The heading `title`, if SPEC.md has it, and each heading nested in it.
pub fn nested_in(spec: &str, title: &str) -> HashSet<String> {
    let lines: Vec<&str> = spec.lines().collect();
    let headings = headings_of(&lines, &fenced(&lines));
    let found = &headings[section(&headings, title).unwrap_or_default()];
    found
        .iter()
        .map(|(_, title, _)| title.to_string())
        .collect()
}

/// The commands, in document order. A command is a heading one level below
/// Commands, and its entry runs to the next heading. Fenced lines are examples,
/// and aren't part of an entry.
pub fn commands(spec: &str) -> Vec<Command> {
    let lines: Vec<&str> = spec.lines().collect();
    let fenced = fenced(&lines);
    let headings = headings_of(&lines, &fenced);
    let Some(found) = section(&headings, COMMANDS) else {
        return Vec::new();
    };
    let parent = headings[found.start].0;
    let mut commands = Vec::new();
    for (depth, title, line) in &headings[found] {
        if *depth != parent + 1 {
            continue;
        }
        let next = headings.iter().find(|(_, _, next)| next > line);
        let end = next.map_or(lines.len(), |next| next.2);
        let words: Vec<&str> = (line + 1..end)
            .filter(|at| !fenced[*at])
            .flat_map(|at| lines[at].split_whitespace())
            .collect();
        let entry = words.join(" ");
        let arrives = if entry.starts_with("**Planned.**") {
            Arrives::Later
        } else if entry.starts_with("*Proposed") {
            Arrives::Proposal
        } else {
            Arrives::V010
        };
        commands.push(Command {
            name: title.to_string(),
            arrives,
            specified_by: specified_by(&entry),
        });
    }
    commands
}

/// The text of each link that is followed by "specifies".
fn specified_by(entry: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for (at, _) in entry.match_indices(") specifies ") {
        let link = &entry[..at];
        let Some(close) = link.rfind("](#") else {
            continue;
        };
        let anchor = &link[close + 3..];
        let Some(open) = link[..close].rfind('[') else {
            continue;
        };
        let title = &link[open + 1..close];
        let is_link = !anchor.contains(|c: char| c == ')' || c.is_whitespace());
        if is_link && !found.iter().any(|known| known == title) {
            found.push(title.to_string());
        }
    }
    found
}

/// The character and length of the fence that `line` opens, if it opens one. A
/// backtick fence's info string can't hold a backtick, so a line that starts
/// with inline triple-backtick code opens none.
fn opens_fence(line: &str) -> Option<(u8, usize)> {
    let byte = *line.as_bytes().first()?;
    if byte != b'`' && byte != b'~' {
        return None;
    }
    let length = line.bytes().take_while(|b| *b == byte).count();
    let opens = length >= 3 && (byte == b'~' || !line[length..].contains('`'));
    opens.then_some((byte, length))
}

fn closes_fence(line: &str, (byte, length): (u8, usize)) -> bool {
    let run = line.bytes().take_while(|b| *b == byte).count();
    run >= length && line[run..].trim().is_empty()
}

fn heading(line: &str) -> Option<&str> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    line[hashes..]
        .strip_prefix(' ')
        .map(str::trim)
        .filter(|title| !title.is_empty())
}

fn is_separator(line: &str) -> bool {
    let line = line.trim();
    line.starts_with('|')
        && line.contains('-')
        && line.bytes().all(|b| matches!(b, b'|' | b'-' | b':' | b' '))
}

/// Returns a list item's text, and its number if it is numbered.
pub fn list_item(line: &str) -> Option<(&str, Option<&str>)> {
    for marker in ["- ", "* ", "+ "] {
        if let Some(item) = line.strip_prefix(marker) {
            return Some((item, None));
        }
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let item = (digits > 0).then(|| line[digits..].strip_prefix(". "))??;
    Some((item, Some(&line[..digits])))
}

pub fn backticks(bytes: &[u8]) -> usize {
    bytes.iter().take_while(|b| **b == b'`').count()
}

/// Finds the end of the code span that a run of `length` backticks opens. A
/// run with no matching close opens no span, and is literal text.
pub fn closing_run(bytes: &[u8], from: usize, length: usize) -> Option<usize> {
    let mut at = from;
    while at < bytes.len() {
        if bytes[at] == b'`' {
            let run = backticks(&bytes[at..]);
            if run == length {
                return Some(at + run);
            }
            at += run;
        } else {
            at += 1;
        }
    }
    None
}

/// The offset of each byte of `text` outside code spans, past each backslash
/// escape.
fn outside_code(text: &str) -> impl Iterator<Item = usize> + '_ {
    let bytes = text.as_bytes();
    let mut at = 0;
    std::iter::from_fn(move || {
        while at < bytes.len() {
            match bytes[at] {
                b'\\' => at += 2,
                b'`' => {
                    let run = backticks(&bytes[at..]);
                    at = closing_run(bytes, at + run, run).unwrap_or(at + run);
                }
                _ => {
                    at += 1;
                    return Some(at - 1);
                }
            }
        }
        None
    })
}

/// Splits after `.`, `?`, or `!` followed by a space, outside code spans, and
/// gives each sentence with its offset.
fn sentences(text: &str) -> Vec<(usize, &str)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    for at in outside_code(text) {
        if matches!(bytes[at], b'.' | b'?' | b'!') && bytes.get(at + 1) == Some(&b' ') {
            let sentence = &text[start..=at];
            if ends_sentence(sentence) {
                out.push((start, sentence));
                start = at + 2;
            }
        }
    }
    if start < text.len() {
        out.push((start, &text[start..]));
    }
    out
}

/// Whether `text` ends with the end of a sentence: `.`, `?`, or `!`, but not
/// `e.g.` or `i.e.`.
fn ends_sentence(text: &str) -> bool {
    text.ends_with(['.', '?', '!']) && !text.ends_with("e.g.") && !text.ends_with("i.e.")
}

/// What a waiver that starts `text` says between `<!--` and `-->`, and the
/// text after it. A comment is a waiver when it starts with `waived`.
fn leading_waiver(text: &str) -> Option<(&str, &str)> {
    let (comment, rest) = text.strip_prefix("<!--")?.split_once("-->")?;
    comment
        .trim_start()
        .starts_with("waived")
        .then_some((comment, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMAND_SPEC: &str = "# R\n\n## Build\n\nOne.\n\n## Commands\n\nEvery command.\n\n### ap build\n\n[Build](#build) specifies `ap build`. [Run](#run) says more.\n\n### ap reset\n\n[PERSIST](#persist) specifies `ap reset <agent>`, and [Grants](#grants)\nspecifies `ap reset <digest>`.\n\n```\n### not a command\n```\n\n#### A note\n\n[Deep](#deep) specifies this too.\n\n### ap push\n\n**Planned.** `ap push` shares. [SEAL](#seal) specifies what it leaves out.\n\n### ap mcp\n\n*Proposed:* `ap mcp` drives a desktop.\n\n## Instructions\n\n### AGENT\n\nNot a command.\n";

    fn command(name: &str, arrives: Arrives, specified_by: &[&str]) -> Command {
        Command {
            name: name.to_string(),
            arrives,
            specified_by: specified_by.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn commands_are_the_headings_under_commands() {
        assert_eq!(
            commands(COMMAND_SPEC),
            [
                command("ap build", Arrives::V010, &["Build"]),
                command("ap reset", Arrives::V010, &["PERSIST", "Grants"]),
                command("ap push", Arrives::Later, &["SEAL"]),
                command("ap mcp", Arrives::Proposal, &[]),
            ]
        );
    }

    #[test]
    fn a_spec_without_a_commands_heading_has_no_commands() {
        assert_eq!(commands("# A\n\n### ap build\n\nOne.\n"), []);
    }

    #[test]
    fn a_closing_bracket_that_isnt_a_link_specifies_nothing() {
        let spec = "## Commands\n\n### ap x\n\nSee [Run](#run) (the long one) specifies nothing.\n";
        assert_eq!(commands(spec), [command("ap x", Arrives::V010, &[])]);
    }

    #[test]
    fn a_pointer_inside_a_fence_specifies_nothing() {
        let spec = "## Commands\n\n### ap x\n\nOne.\n\n```\n[Build](#build) specifies `ap x`.\n**Planned.**\n```\n\n[Run](#run) specifies it.\n";
        assert_eq!(commands(spec), [command("ap x", Arrives::V010, &["Run"])]);
    }

    #[test]
    fn a_marker_inside_a_leading_fence_marks_nothing() {
        let spec = "## Commands\n\n### ap x\n\n```\n**Planned.** Later.\n```\n\nOne.\n";
        assert_eq!(commands(spec), [command("ap x", Arrives::V010, &[])]);
    }

    /// A section runs to the next heading at its depth or above, so a deeper
    /// heading after a shallower one inside it is in it too.
    #[test]
    fn a_heading_and_those_nested_in_it_are_its_section() {
        let spec = "# A\n\n## Harnesses\n\n### B\n\n#### C\n\n### D\n\n```\n# Fenced\n```\n\n## E\n\n# F\n";
        let nested = ["Harnesses", "B", "C", "D"].map(String::from);
        assert_eq!(nested_in(spec, "Harnesses"), HashSet::from(nested));
        assert_eq!(nested_in(spec, "F"), HashSet::from(["F".to_string()]));
        assert_eq!(nested_in(spec, "Missing"), HashSet::new());
    }

    #[test]
    fn headings_leave_out_fenced_lines() {
        let found = headings("# A\n\n```\n# B\n```\n\n## C\n");
        assert_eq!(found, HashSet::from(["A".to_string(), "C".to_string()]));
    }

    /// A backtick fence's info string can't hold a backtick, so the line opens
    /// no fence, and the block after it still does.
    #[test]
    fn inline_triple_backtick_code_opens_no_fence() {
        let found = headings("# A\n\n```ap``` runs.\n\n## B\n\n```sh\n# C\n```\n\n## D\n");
        assert_eq!(found, HashSet::from(["A", "B", "D"].map(String::from)));
    }

    #[test]
    fn the_info_string_of_a_tilde_fence_can_hold_a_backtick() {
        let found = headings("# A\n\n~~~ `sh`\n# B\n~~~\n\n## C\n");
        assert_eq!(found, HashSet::from(["A", "C"].map(String::from)));
    }

    fn texts(spec: &str) -> Vec<String> {
        extract(spec)
            .unwrap()
            .units
            .into_iter()
            .map(|u| u.text)
            .collect()
    }

    fn waived(spec: &str) -> Vec<(String, Option<&'static str>)> {
        let extracted = extract(spec).unwrap();
        assert_eq!(extracted.findings, []);
        let units = extracted.units.into_iter();
        units.map(|unit| (unit.text, unit.waived)).collect()
    }

    /// The line of each finding.
    fn findings(spec: &str) -> Vec<usize> {
        let found = extract(spec).unwrap().findings.into_iter();
        found.map(|(line, _)| line).collect()
    }

    #[test]
    fn a_wrapped_paragraph_is_unwrapped_and_split() {
        let spec = "# A\n\nThe first sentence\nwraps here. The second one? Yes!\n";
        assert_eq!(
            texts(spec),
            ["The first sentence wraps here.", "The second one?", "Yes!"]
        );
    }

    #[test]
    fn a_unit_belongs_to_the_nearest_heading() {
        let spec = "# A\n\nOne.\n\n## B\n\nTwo.\n";
        let units = extract(spec).unwrap().units;
        assert_eq!(units[0].heading, "A");
        assert_eq!(units[1].heading, "B");
    }

    #[test]
    fn text_before_any_heading_is_not_a_unit() {
        assert_eq!(texts("Stray.\n\n# A\n\nOne.\n"), ["One."]);
    }

    #[test]
    fn duplicate_headings_are_an_error() {
        let error = extract("# A\n\n## B\n\n## B\n").unwrap_err();
        assert!(error.contains("B"), "{error}");
    }

    #[test]
    fn code_fences_are_ignored() {
        let spec = "# A\n\n```\nNot a unit.\n# Not a heading\n```\n\nOne.\n";
        assert_eq!(texts(spec), ["One."]);
    }

    #[test]
    fn a_longer_fence_can_hold_a_shorter_one() {
        let spec = "# A\n\n`````\n````\nNot a unit.\n````\n`````\n\nOne.\n";
        assert_eq!(texts(spec), ["One."]);
    }

    #[test]
    fn a_fence_only_closes_with_at_least_its_own_length() {
        let spec = "# A\n\n````\n```\nNot a unit.\n````\n\nOne.\n";
        assert_eq!(texts(spec), ["One."]);
    }

    #[test]
    fn a_full_stop_inside_a_code_span_does_not_split() {
        let spec = "# A\n\nUse `a. b` or ``c. `d` e.`` here. Next.\n";
        assert_eq!(texts(spec), ["Use `a. b` or ``c. `d` e.`` here.", "Next."]);
    }

    #[test]
    fn a_full_stop_needs_a_following_space() {
        assert_eq!(
            texts("# A\n\nSee ap.toml and v0.1.0 now.\n"),
            ["See ap.toml and v0.1.0 now."]
        );
    }

    #[test]
    fn abbreviations_do_not_end_a_sentence() {
        let spec = "# A\n\nUse a tool, e.g. this one, i.e. mine. Next.\n";
        assert_eq!(
            texts(spec),
            ["Use a tool, e.g. this one, i.e. mine.", "Next."]
        );
    }

    #[test]
    fn list_markers_are_removed_and_items_unwrapped() {
        let spec = "# A\n\n- First item\n  wraps.\n* Second.\n+ Third.\n1. Fourth.\n  - Nested.\n";
        assert_eq!(
            texts(spec),
            [
                "First item wraps.",
                "Second.",
                "Third.",
                "Fourth.",
                "Nested."
            ]
        );
    }

    #[test]
    fn a_wrapped_number_stays_in_its_list_item() {
        let spec = "# A\n\n- It exits with\n  125. The error names it.\n";
        assert_eq!(texts(spec), ["It exits with 125.", "The error names it."]);
    }

    #[test]
    fn a_wrapped_number_stays_in_its_paragraph() {
        let spec = "# A\n\nIt exits with\n125. The error names it.\n";
        assert_eq!(texts(spec), ["It exits with 125.", "The error names it."]);
    }

    #[test]
    fn numbered_items_follow_each_other() {
        let spec = "# A\n\n1. One\n2. Two\n3. Three\n";
        assert_eq!(texts(spec), ["One", "Two", "Three"]);
    }

    #[test]
    fn a_first_numbered_item_interrupts_a_paragraph() {
        let spec = "# A\n\nThese apply\n1. One\n2. Two\n";
        assert_eq!(texts(spec), ["These apply", "One", "Two"]);
    }

    #[test]
    fn a_wrapped_number_stays_in_its_numbered_item() {
        let spec = "# A\n\n1. It exits with\n   125. The error names it.\n";
        assert_eq!(texts(spec), ["It exits with 125.", "The error names it."]);
    }

    #[test]
    fn a_numbered_item_follows_its_nested_bullet_and_paragraph() {
        let spec = "# A\n\n1. One\n   - Sub\n2. Two\n\n   More\n3. Three\n";
        assert_eq!(texts(spec), ["One", "Sub", "Two", "More", "Three"]);
    }

    #[test]
    fn a_lazy_line_keeps_its_numbered_item_open() {
        let spec = "# A\n\n1. One\n  wraps.\n2. Two\n\n# B\n\n> 1. Three\n>    wraps.\n> 2. Four\n";
        assert_eq!(texts(spec), ["One wraps.", "Two", "Three wraps.", "Four"]);
    }

    #[test]
    fn emphasis_at_line_start_is_not_a_list_marker() {
        assert_eq!(
            texts("# A\n\n**Bold.** Rest here.\n"),
            ["**Bold.** Rest here."]
        );
    }

    #[test]
    fn a_table_row_is_one_unit_without_header_or_separator() {
        let spec = "# A\n\n| H1 | H2 |\n|---|:--:|\n| a. b. | c |\n| d  |  e |\n";
        assert_eq!(texts(spec), ["| a. b. | c |", "| d | e |"]);
    }

    #[test]
    fn a_fragment_ending_in_a_colon_is_not_a_unit() {
        let spec = "# A\n\nThese apply:\n\n- One.\n\nFirst. Then this:\n";
        assert_eq!(texts(spec), ["One.", "First."]);
    }

    #[test]
    fn whitespace_is_collapsed() {
        assert_eq!(texts("# A\n\nOne   two\t three.\n"), ["One two three."]);
    }

    #[test]
    fn identical_units_in_one_section_count_once() {
        assert_eq!(texts("# A\n\nSame. Same.\n\nSame.\n"), ["Same."]);
    }

    #[test]
    fn identical_units_in_two_sections_both_count() {
        assert_eq!(texts("# A\n\nSame.\n\n# B\n\nSame.\n").len(), 2);
    }

    #[test]
    fn a_proposed_marker_covers_its_whole_paragraph() {
        let spec = "# A\n\nKept.\n\nSome text. *Proposed:* the rest. More.\n\nKept too.\n";
        assert_eq!(texts(spec), ["Kept.", "Kept too."]);
    }

    #[test]
    fn a_bare_proposed_marker_counts() {
        assert_eq!(
            texts("# A\n\nItems marked *Proposed* differ. Yes.\n\nKept.\n"),
            ["Kept."]
        );
    }

    #[test]
    fn a_planned_marker_covers_its_paragraph() {
        let spec = "# A\n\n**Planned.** After v0.1.0, this. And that.\n\nKept.\n";
        assert_eq!(texts(spec), ["Kept."]);
    }

    #[test]
    fn a_marker_covers_its_list_item_and_table_row_only() {
        let spec =
            "# A\n\n- *Proposed:* no.\n- Yes.\n\n| H |\n|---|\n| *Proposed:* no |\n| yes |\n";
        assert_eq!(texts(spec), ["Yes.", "| yes |"]);
    }

    #[test]
    fn a_marker_covers_every_paragraph_of_its_list_item() {
        let spec = "# A\n\n- *Proposed:* no.\n\n  Still no.\n\n- Yes.\n\nAlso yes.\n";
        assert_eq!(texts(spec), ["Yes.", "Also yes."]);
    }

    fn unit(text: &str, waived: Option<&'static str>) -> (String, Option<&'static str>) {
        (text.to_string(), waived)
    }

    #[test]
    fn a_waiver_inside_a_line_waives_the_sentence_after_it() {
        let spec = "# A\n\nOne. <!-- waived: term -->Two. Three.\n";
        assert_eq!(
            waived(spec),
            [
                unit("One.", None),
                unit("Two.", Some("term")),
                unit("Three.", None)
            ]
        );
    }

    #[test]
    fn a_policy_waiver_waives_its_sentence() {
        let spec = "# A\n\n<!-- waived: policy -->\nCross-release rule. <!-- waived: policy -->Second rule. Next.\n";
        assert_eq!(
            waived(spec),
            [
                unit("Cross-release rule.", Some("policy")),
                unit("Second rule.", Some("policy")),
                unit("Next.", None),
            ]
        );
    }

    #[test]
    fn a_waiver_on_a_line_of_its_own_waives_the_first_sentence_after_it() {
        let spec = "# A\n\nOne.\n<!-- waived: intro -->\nTwo. Three.\n\n<!-- waived: advice -->\n- Four.\n- Five.\n";
        assert_eq!(
            waived(spec),
            [
                unit("One.", None),
                unit("Two.", Some("intro")),
                unit("Three.", None),
                unit("Four.", Some("advice")),
                unit("Five.", None),
            ]
        );
    }

    #[test]
    fn a_waived_sentence_keeps_its_text() {
        let plain = "# A\n\nOne. Two\nwraps. Three.\n\n- Four.\n\n> Five.\n";
        let spec = "# A\n\nOne. <!-- waived: why -->Two\nwraps. <!-- waived: term -->\nThree.\n\n<!-- waived: intro -->\n- Four.\n\n> <!-- waived: vendor -->\n> Five.\n";
        assert_eq!(texts(spec), texts(plain));
        let kinds: Vec<_> = waived(spec).into_iter().map(|(_, kind)| kind).collect();
        assert_eq!(
            kinds,
            [
                None,
                Some("why"),
                Some("term"),
                Some("intro"),
                Some("vendor")
            ]
        );
    }

    #[test]
    fn only_a_comment_that_starts_with_waived_is_a_waiver() {
        let spec = "# A\n\nOne <!-- note -->here. Then `<!-- waived: term -->` stays.\n";
        assert_eq!(
            waived(spec),
            [
                unit("One <!-- note -->here.", None),
                unit("Then `<!-- waived: term -->` stays.", None)
            ]
        );
    }

    #[test]
    fn a_waiver_of_a_repeated_sentence_waives_its_one_unit() {
        let spec = "# A\n\nSame.\n\n<!-- waived: term -->\nSame.\n";
        assert_eq!(waived(spec), [unit("Same.", Some("term"))]);
    }

    #[test]
    fn a_waiver_directly_before_no_sentence_is_a_finding() {
        let spec = "# A\n\n<!-- waived: term -->\n\nOne <!-- waived: term -->more.\nTwo. <!-- waived: term -->\n\n<!-- waived: term -->\n## B\n\n<!-- waived: term -->\nThese:\n\n<!-- waived: term -->\n**Planned.** Later.\n\n<!-- waived: term -->\n| H |\n|---|\n| <!-- waived: term -->a |\n";
        assert_eq!(findings(spec), [3, 5, 6, 8, 11, 14, 17, 20]);
        let found = extract(spec).unwrap().findings;
        assert!(found.iter().all(|(_, finding)| finding == MISPLACED));
        assert_eq!(texts(spec), ["One more.", "Two.", "| a |"]);
    }

    /// A waiver on a line of its own ends the paragraph before it, as in
    /// CommonMark, so a sentence that it cut in two would change.
    #[test]
    fn a_waiver_on_a_line_of_its_own_comes_after_the_end_of_a_sentence() {
        let spec = "# A\n\nThing one\n<!-- waived: term -->\nthing two. Three.\n\nSee e.g.\n<!-- waived: term -->\nFoo.\n\nOne.\n<!-- waived: term -->\nTwo.\n";
        assert_eq!(findings(spec), [4, 8]);
        let found = extract(spec).unwrap().findings;
        assert!(found.iter().all(|(_, finding)| finding == CUTS));
    }

    #[test]
    fn a_second_waiver_before_one_sentence_is_a_finding() {
        let spec = "# A\n\nOne. <!-- waived: term --><!-- waived: why -->Two.\n";
        let found = extract(spec).unwrap().findings;
        assert_eq!(found, [(3, SECOND.to_string())]);
    }

    #[test]
    fn a_waiver_at_the_start_of_a_line_with_text_after_it_is_a_finding() {
        let spec = "# A\n\nOne.\n<!-- waived: term -->Two.\n\n- <!-- waived: term -->Three.\n";
        let found = extract(spec).unwrap().findings;
        let lines: Vec<_> = found.iter().map(|(line, _)| *line).collect();
        assert_eq!(lines, [4, 6]);
        assert!(found.iter().all(|(_, finding)| finding == STARTS_LINE));
    }

    #[test]
    fn a_waiver_of_a_kind_not_on_the_list_is_a_finding() {
        let spec = "# A\n\nOne. <!-- waived: because -->Two.\n\n<!--waived-->\nThree.\n";
        let found = extract(spec).unwrap().findings;
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].0, 3);
        assert!(
            found[0]
                .1
                .starts_with("the waiver `<!-- waived: because -->`")
        );
        assert_eq!(found[1].0, 5);
        assert!(found[1].1.starts_with("the waiver `<!--waived-->`"));
        assert_eq!(texts(spec), ["One.", "Two.", "Three."]);
    }

    #[test]
    fn an_unmatched_backtick_opens_no_span() {
        let spec = "# A\n\nA literal ` character. Next sentence.\n";
        assert_eq!(texts(spec), ["A literal ` character.", "Next sentence."]);
    }

    #[test]
    fn an_escaped_backtick_opens_no_span() {
        let spec = "# A\n\nLiteral \\`a. b\\` is text. Next.\n";
        assert_eq!(texts(spec), ["Literal \\`a.", "b\\` is text.", "Next."]);
    }

    #[test]
    fn a_blockquote_is_a_paragraph() {
        assert_eq!(
            texts("# A\n\n> Quoted text\n> wraps.\n"),
            ["Quoted text wraps."]
        );
    }

    #[test]
    fn a_bare_quote_line_ends_a_paragraph_and_makes_no_unit() {
        assert_eq!(texts("# A\n\n> One.\n>\n> Two.\n"), ["One.", "Two."]);
        assert_eq!(texts("# A\n\n> One\n> \n> two.\n"), ["One", "two."]);
        assert!(texts("# A\n\n>\n").is_empty());
    }

    /// HARNESS.md says what each kind means, in a table.
    #[test]
    fn harness_md_lists_the_kinds() {
        let harness = include_str!("../../HARNESS.md");
        let (_, section) = harness
            .split_once("### Waivers and audited build scripts")
            .unwrap();
        let listed: Vec<&str> = section
            .lines()
            .skip_while(|line| !line.starts_with("| Kind |"))
            .skip(2)
            .take_while(|line| line.starts_with("| `"))
            .filter_map(|line| line.split('`').nth(1))
            .collect();
        assert_eq!(listed, KINDS);
    }

    #[test]
    fn the_real_spec_extracts() {
        let spec = include_str!("../../SPEC.md");
        let extracted = extract(spec).unwrap();
        assert_eq!(extracted.findings, []);
        let units = extracted.units;
        assert!(units.len() > 500, "only {} units", units.len());
        assert!(units.iter().all(|u| !u.text.contains('\n')));
        assert!(units.iter().all(|u| !u.text.contains("*Proposed")));
        assert!(!units.iter().any(|u| u.text.contains("````")));
    }
}
