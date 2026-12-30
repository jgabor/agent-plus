//! Parses an Agentfile, as SPEC.md defines it.
//!
//! So far this covers the line rules, instruction names, arguments, and the
//! text values of `SYSTEM` and `PROMPT`. `ENV` keeps its raw text in its one
//! argument. Each group of instructions checks its own arguments in its own
//! module, and a `read` function per group, such as [`Settings::read`] or
//! [`Network::read`], turns them into typed values. [`GuestPath::read`]
//! places `ADD`, `SHARE`, and `REPO` in the guest, and rejects destinations
//! that collide or are reserved. [`format`] rewrites an Agentfile by the rules
//! of `ap fmt`. [`Grants::read`] lists what an Agentfile asks of the host,
//! and [`Grants`] prints and reads that list as text. [`print_argument`] and
//! [`read_arguments`] are that text form's argument rules, for other records
//! kept in the same syntax.

#![forbid(unsafe_code)]

mod files;
pub use files::{Access, Files, Persist, Port, Rule, Share, ShareMode, State, Workdir};
mod format;
pub use format::format;
mod grants;
pub use grants::{
    Grants, Location, PathGrant, Widening, arguments as read_arguments, changes_direction,
    ignorable, printable, printable_prose, printed as print_argument,
};
mod network;
pub use network::{
    Destination, Network, NetworkRule, Policy, Scheme, Sign, address_rule, name_rule,
    normal as normal_host, refused, unescape, unescape_unreserved, url_rules, with_typed_network,
};
mod paths;
pub use paths::GuestPath;
mod secrets;
pub use secrets::{Auth, Env, Part, Reserved, Secret, Secrets, is_variable_name, reserved};
mod settings;
pub use settings::{Agent, Compression, Effort, Harness, Mode, Os, Settings, opencode_model};
mod sources;
pub use sources::{
    Add, Form, Mcp, Plugin, Remote, Repo, Skill, Source, Sources, percent_decoded, split_authority,
};
mod text;

use std::collections::HashMap;
use std::fmt;

/// When an instruction is resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Resolved by `ap build`, and captured into the image.
    Build,
    /// Stored as a declaration, and bound each time the agent starts.
    Run,
}

/// An instruction, as the Overview table in SPEC.md places it.
#[derive(Clone, Copy, Debug)]
pub struct Definition {
    pub name: &'static str,
    pub phase: Phase,
    pub repeatable: bool,
    check: fn(&Instruction) -> Result<(), Error>,
}

const fn define(
    name: &'static str,
    phase: Phase,
    repeatable: bool,
    check: fn(&Instruction) -> Result<(), Error>,
) -> Definition {
    Definition {
        name,
        phase,
        repeatable,
        check,
    }
}

/// Every instruction, in the order of SPEC.md's Instructions section.
pub const INSTRUCTIONS: [Definition; 24] = {
    use Phase::{Build, Run};
    [
        define("AGENT", Build, false, settings::check),
        define("OS", Build, false, settings::check),
        define("SYSTEM", Build, true, text::check),
        define("PROMPT", Build, false, text::check),
        define("MODEL", Build, false, settings::check),
        define("EFFORT", Build, false, settings::check),
        define("MODE", Build, false, settings::check),
        define("ADD", Build, true, sources::check),
        define("REPO", Build, true, sources::check),
        define("PLUGIN", Build, true, sources::check),
        define("SKILL", Build, true, sources::check),
        define("MCP", Build, true, sources::check),
        define("COMPRESSION", Build, false, settings::check),
        define("ENV", Run, true, secrets::check),
        define("SECRET", Run, true, secrets::check),
        define("SEAL", Build, true, secrets::check),
        define("AUTH", Run, false, secrets::check),
        define("SHARE", Run, true, files::check),
        define("WORKDIR", Run, false, files::check),
        define("PERSIST", Run, true, files::check),
        define("PERMISSIONS", Run, true, files::check),
        define("PORT", Run, true, files::check),
        define("NETWORK", Run, true, network::check),
        define("POLICY", Run, true, network::check),
    ]
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction {
    pub line: usize,
    /// In uppercase, whatever case the file used.
    pub name: String,
    pub arguments: Vec<String>,
    /// The value of `SYSTEM` or `PROMPT`, which take text instead of
    /// arguments.
    pub text: Option<Text>,
}

/// A text value, in one of the forms in SPEC.md's Text values section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Text {
    /// Single-line text, or the content of a fenced block.
    Literal(String),
    /// A host path, with its quotes removed. The build reads the file.
    Path(String),
}

/// What kind of problem an [`Error`] reports.
///
/// Compatibility kinds mark syntax that a later release may define, so a
/// caller such as `ap` can append its own version and upgrade hint without
/// coupling this crate to a release version.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ErrorKind {
    /// Any other syntax or validation error.
    #[default]
    Other,
    /// An instruction name this parser doesn't know.
    UnknownInstruction,
    /// An unquoted argument starting with `--`, reserved for flags in later
    /// versions.
    ReservedFlag,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub line: usize,
    pub kind: ErrorKind,
    pub message: String,
}

impl Error {
    /// An error of kind [`ErrorKind::Other`].
    pub fn new(line: usize, message: String) -> Error {
        Error {
            line,
            kind: ErrorKind::Other,
            message,
        }
    }

    /// An error with an explicit [`ErrorKind`].
    pub fn with_kind(line: usize, kind: ErrorKind, message: String) -> Error {
        Error {
            line,
            kind,
            message,
        }
    }

    /// Whether a later release of the language may accept what this error
    /// refused.
    pub fn may_need_newer(&self) -> bool {
        matches!(
            self.kind,
            ErrorKind::UnknownInstruction | ErrorKind::ReservedFlag
        )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for Error {}

/// The text of an Agentfile, without a byte order mark at its start, and with
/// each line ending as LF.
fn normalized(source: &str) -> String {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    source.replace("\r\n", "\n").replace('\r', "\n")
}

/// Reads a whole Agentfile. It returns every instruction, or every error it
/// found, in line order.
pub fn parse(source: &str) -> Result<Vec<Instruction>, Vec<Error>> {
    parse_for(source, |_, _| Reserved::default())
}

/// Reads a whole Agentfile as [`parse`] does, and also checks it against
/// what `adapter` keeps for its harness, as [`reserved`] does. `adapter`
/// takes the harness and the provider that [`Settings::provider`] gives.
/// When `AGENT` names no harness that can be read, it checks the names that
/// every harness keeps.
pub fn parse_for<'a>(
    source: &str,
    adapter: impl Fn(Harness, Option<&str>) -> Reserved<'a>,
) -> Result<Vec<Instruction>, Vec<Error>> {
    let (instructions, errors) = parse_lines(source, adapter);
    match errors.is_empty() {
        true => Ok(instructions),
        false => Err(errors),
    }
}

/// Reads a whole Agentfile as [`parse_for`] does, and returns every
/// instruction beside the errors, so that a caller can go on to check the
/// lines that have none. A line whose arguments or text can't be read, or
/// whose instruction is unknown, keeps its name and has no arguments, so
/// that a check that looks for it knows it is there.
pub fn parse_lines<'a>(
    source: &str,
    adapter: impl Fn(Harness, Option<&str>) -> Reserved<'a>,
) -> (Vec<Instruction>, Vec<Error>) {
    let source = normalized(source);
    let mut instructions = Vec::new();
    let mut errors = Vec::new();
    // The line where each non-repeatable instruction first appears.
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut first_line = None;
    let lines: Vec<&str> = source.split('\n').collect();
    // The index of the next line to read. A fenced block moves it on.
    let mut next = 0;
    while let Some(text) = lines.get(next) {
        let index = next;
        next += 1;
        let text = text.trim();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        let line = index + 1;
        first_line.get_or_insert(line);
        let mut fail = |message: String| errors.push(Error::new(line, message));
        let (word, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let name = word.to_ascii_uppercase();
        let unread = |name: String| Instruction {
            line,
            name,
            arguments: Vec::new(),
            text: None,
        };
        let Some(definition) = INSTRUCTIONS.iter().find(|d| d.name == name) else {
            errors.push(Error::with_kind(
                line,
                ErrorKind::UnknownInstruction,
                format!("unknown instruction `{word}`"),
            ));
            instructions.push(unread(name));
            continue;
        };
        if name == "AGENT" && first_line != Some(line) && !seen.contains_key("AGENT") {
            fail("`AGENT` must be the first instruction".to_string());
        }
        if !definition.repeatable {
            if let Some(first) = seen.get(definition.name) {
                fail(format!(
                    "`{}` can appear only once, and line {first} already has it",
                    definition.name
                ));
            } else {
                seen.insert(definition.name, line);
            }
        }
        let rest = rest.trim_start();
        let mut value = None;
        let arguments = if name == "SYSTEM" || name == "PROMPT" {
            match text::read(line, rest, &lines, &mut next) {
                Ok(text) => {
                    value = Some(text);
                    Vec::new()
                }
                Err(found) => {
                    errors.extend(found);
                    instructions.push(unread(name));
                    continue;
                }
            }
        } else if name == "ENV" {
            vec![rest.to_string()]
        } else {
            match split_arguments(rest) {
                Ok(arguments) => arguments,
                Err(found) => {
                    for (kind, message) in found {
                        errors.push(Error::with_kind(line, kind, message));
                    }
                    instructions.push(unread(name));
                    continue;
                }
            }
        };
        let instruction = Instruction {
            line,
            name,
            arguments,
            text: value,
        };
        if let Err(error) = (definition.check)(&instruction) {
            errors.push(error);
        }
        instructions.push(instruction);
    }
    errors.extend(secrets::check_together(&instructions));
    errors.extend(network::check_together(&instructions));
    let kept = match settings::named(&instructions) {
        Some((harness, provider)) => adapter(harness, provider),
        None => Reserved::by_every(adapter),
    };
    errors.extend(reserved(&instructions, &kept));
    if !seen.contains_key("AGENT") {
        errors.push(Error::new(
            first_line.unwrap_or(1),
            "an Agentfile must start with `AGENT`".to_string(),
        ));
    }
    errors.sort_by_key(|error| error.line);
    (instructions, errors)
}

/// Splits a line's arguments, or returns every error in them. An unclosed
/// quote is the last error, since nothing after it can be split.
fn split_arguments(text: &str) -> Result<Vec<String>, Vec<(ErrorKind, String)>> {
    let mut arguments = Vec::new();
    let mut errors = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let (value, after) = match read_argument(rest) {
            Ok(read) => read,
            Err(message) => {
                errors.push((ErrorKind::Other, message));
                break;
            }
        };
        if rest.starts_with("--") {
            errors.push((
                ErrorKind::ReservedFlag,
                format!(
                    "an Agentfile has no flags, but found `{value}`. Quote it to use it as a value"
                ),
            ));
        }
        arguments.push(value);
        rest = after.trim_start();
    }
    if errors.is_empty() {
        Ok(arguments)
    } else {
        Err(errors)
    }
}

/// Reads one argument from the start of `text`, and returns what follows it.
fn read_argument(text: &str) -> Result<(String, &str), String> {
    let mut value = String::new();
    let mut quoted = false;
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' if quoted => match chars.clone().next() {
                Some((_, escaped @ ('"' | '\\'))) => {
                    value.push(escaped);
                    chars.next();
                }
                _ => value.push(c),
            },
            c if c.is_whitespace() && !quoted => return Ok((value, &text[at..])),
            c => value.push(c),
        }
    }
    if quoted {
        return Err("a quote is never closed".to_string());
    }
    Ok((value, ""))
}
