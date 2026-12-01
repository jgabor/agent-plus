//! Reads a marketplace manifest, which lists plugins by name, from SPEC.md's
//! `PLUGIN`: Claude Code's and Codex's. Each format follows its publisher,
//! each read on 2026-12-01:
//!
//! - Claude Code's `.claude-plugin/marketplace.json`, in
//!   <https://code.claude.com/docs/en/plugins/marketplace-reference.md>.
//! - Codex's `.agents/plugins/marketplace.json`, in
//!   <https://developers.openai.com/plugins/build/plugins.md>. The page
//!   doesn't say which sources an entry may have, so those follow
//!   `codex-rs/core-plugins/src/marketplace.rs` in openai/codex, at tag
//!   `rust-v0.172.0`.
//!
//! A path in an entry is relative to the marketplace's root, the directory
//! that holds the manifest's folder. Every byte comes from a stranger, and
//! the manifest may have no more than [`mcp::MAX_FILE`] bytes.

use std::fmt;
use std::io;

use crate::json::{self, Value};
use crate::mcp;

/// The format of a marketplace manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    ClaudeCode,
    Codex,
}

impl Format {
    /// Where the manifest is, relative to the marketplace's root.
    pub fn file(self) -> &'static str {
        match self {
            Format::ClaudeCode => ".claude-plugin/marketplace.json",
            Format::Codex => ".agents/plugins/marketplace.json",
        }
    }
}

/// The keys of a Claude Code entry that add components to its plugin,
/// or make the entry the plugin's manifest. Claude Code reads none of them
/// for a plugin loaded from its directory.
const COMPONENTS: [&str; 12] = [
    "commands",
    "agents",
    "skills",
    "hooks",
    "outputStyles",
    "themes",
    "mcpServers",
    "lspServers",
    "userConfig",
    "channels",
    "monitors",
    "workflows",
];

/// One plugin a marketplace lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub source: Source,
}

/// Where an entry's plugin is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// A directory in the marketplace, relative to its root, with `/`
    /// between its parts. The root itself is empty.
    Path(String),
    /// Any other kind, as the entry names it, such as `github`.
    Other(String),
}

#[derive(Debug)]
pub enum Error {
    Read { path: String, error: io::Error },
    Invalid { path: String, problem: Problem },
}

/// What is wrong with a manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    TooLong,
    NotJson,
    NotObject,
    /// A key appears twice in one object.
    Repeated(String),
    /// `plugins` isn't a list of objects.
    Plugins,
    /// The entry at this place in `plugins`, from 1, has no `name` that is
    /// text.
    Unnamed(usize),
    /// The entry with this name has a problem of its own.
    Entry(String, EntryProblem),
}

/// What is wrong with one entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryProblem {
    /// Its `source` is missing, or neither text nor an object with a
    /// `source` that is text.
    Source,
    /// Its path doesn't start with `./`, has a `..` or `\` in it, or is a
    /// bare name with no `metadata.pluginRoot` to put it under.
    Path(String),
    /// It sets a key that adds to its plugin's components.
    Component(&'static str),
}

/// Reads the manifest of `format`, whose bytes `read` returns for its path.
/// `read` may stop after [`mcp::MAX_FILE`]` + 1` bytes, but no sooner.
pub fn read(
    format: Format,
    read: impl FnOnce(&str) -> io::Result<Vec<u8>>,
) -> Result<Vec<Entry>, Error> {
    let path = format.file();
    let invalid = |problem| Error::Invalid {
        path: path.to_string(),
        problem,
    };
    let bytes = read(path).map_err(|error| Error::Read {
        path: path.to_string(),
        error,
    })?;
    let manifest = json::object(&bytes, mcp::MAX_FILE).map_err(|refusal| {
        invalid(match refusal {
            json::Refusal::TooLong => Problem::TooLong,
            json::Refusal::NotJson => Problem::NotJson,
            json::Refusal::NotObject => Problem::NotObject,
        })
    })?;
    if let Some(key) = repeated(&manifest) {
        return Err(invalid(Problem::Repeated(key)));
    }
    let root = match manifest.get("metadata").and_then(|it| it.get("pluginRoot")) {
        Some(Value::String(root)) if format == Format::ClaudeCode => Some(root.as_str()),
        _ => None,
    };
    let entries = (manifest.get("plugins").and_then(Value::as_array))
        .ok_or_else(|| invalid(Problem::Plugins))?;
    let mut read = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        if entry.as_object().is_none() {
            return Err(invalid(Problem::Plugins));
        }
        let name = (entry.get("name").and_then(Value::as_str))
            .ok_or_else(|| invalid(Problem::Unnamed(index + 1)))?;
        let source = self::source(format, entry, root)
            .map_err(|problem| invalid(Problem::Entry(name.to_string(), problem)))?;
        read.push(Entry {
            name: name.to_string(),
            source,
        });
    }
    Ok(read)
}

/// Where `entry`'s plugin is. A Claude Code entry may name a path as text,
/// and a bare name goes under `root`, its manifest's `metadata.pluginRoot`.
/// A Codex entry may name it as text, or as an object whose `source` is
/// `local`.
fn source(format: Format, entry: &Value, root: Option<&str>) -> Result<Source, EntryProblem> {
    if format == Format::ClaudeCode
        && let Some(key) = COMPONENTS.into_iter().find(|key| entry.get(key).is_some())
    {
        return Err(EntryProblem::Component(key));
    }
    match entry.get("source") {
        Some(Value::String(raw)) => match (format, root) {
            (Format::ClaudeCode, Some(root)) if raw != "." && !raw.contains('/') => {
                let root = path(root)?;
                Ok(Source::Path(join(&root, &path(&format!("./{raw}"))?)))
            }
            _ => path(raw).map(Source::Path),
        },
        Some(object @ Value::Object(_)) => match object.get("source") {
            Some(Value::String(kind)) if format == Format::Codex && kind == "local" => {
                match object.get("path") {
                    Some(Value::String(raw)) => path(raw).map(Source::Path),
                    _ => Err(EntryProblem::Source),
                }
            }
            Some(Value::String(kind)) => Ok(Source::Other(kind.clone())),
            _ => Err(EntryProblem::Source),
        },
        _ => Err(EntryProblem::Source),
    }
}

/// The directory `raw` names, relative to the marketplace's root. It starts
/// with `./`, or is `.` for the root, and has no `..` or `\` in it, as both
/// harnesses require.
fn path(raw: &str) -> Result<String, EntryProblem> {
    let wrong = || EntryProblem::Path(raw.to_string());
    let rest = match raw.strip_prefix("./") {
        Some(rest) => rest,
        None if raw == "." => "",
        None => return Err(wrong()),
    };
    if rest.contains('\\') {
        return Err(wrong());
    }
    let mut parts = Vec::new();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(wrong()),
            part => parts.push(part),
        }
    }
    Ok(parts.join("/"))
}

fn join(dir: &str, path: &str) -> String {
    match (dir, path) {
        ("", path) => path.to_string(),
        (dir, "") => dir.to_string(),
        (dir, path) => format!("{dir}/{path}"),
    }
}

/// A key that appears twice in one object in `value`, after the keys of
/// the objects it is in.
fn repeated(value: &Value) -> Option<String> {
    match value {
        Value::Object(members) => match json::repeated(members) {
            Some(key) => Some(key.to_string()),
            None => (members.iter())
                .find_map(|(key, value)| Some(format!("{key}.{}", repeated(value)?))),
        },
        Value::Array(values) => values.iter().find_map(repeated),
        _ => None,
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Read { path, error } => write!(f, "couldn't read {path}: {error}"),
            Error::Invalid { path, problem } => write!(f, "{path}: {problem}"),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::TooLong => write!(f, "it is longer than {} bytes", mcp::MAX_FILE),
            Problem::NotJson => write!(f, "it isn't JSON"),
            Problem::NotObject => write!(f, "it isn't an object"),
            Problem::Repeated(key) => write!(f, "`{key}` appears twice"),
            Problem::Plugins => write!(f, "`plugins` must be a list of objects"),
            Problem::Unnamed(place) => {
                write!(
                    f,
                    "the entry at {place} in `plugins` has no `name` that is text"
                )
            }
            Problem::Entry(name, problem) => write!(f, "the entry `{name}` {problem}"),
        }
    }
}

impl fmt::Display for EntryProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EntryProblem::Source => write!(f, "has no `source` that names a place"),
            EntryProblem::Path(path) => write!(
                f,
                "has the path `{path}`, which must start with `./`, and have no `..` or `\\` in it"
            ),
            EntryProblem::Component(key) => write!(
                f,
                "sets `{key}`, and `ap` doesn't build a plugin from an entry's components yet"
            ),
        }
    }
}
