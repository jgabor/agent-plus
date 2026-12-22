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
//! Each kind of git source that either format has is read the same way in
//! both. Claude Code's page gives a `url` source no `path`, but entries in its
//! official marketplace set one, which Codex reads.
//!
//! A path in an entry is relative to the marketplace's root, the directory
//! that holds the manifest's folder. Every byte comes from a stranger, and
//! the manifest may have no more than [`mcp::MAX_FILE`] bytes.

use std::fmt;
use std::io;

use agentfile::{Form, Remote};

use crate::json::{self, Value};
use crate::mcp;
use crate::plugin::{self, Components};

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

/// One plugin a marketplace lists.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub source: Source,
    /// What a Claude Code entry adds to its plugin, if it adds anything.
    pub components: Option<Components>,
}

/// Where an entry's plugin is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// A directory in the marketplace, relative to its root, with `/`
    /// between its parts. The root itself is empty.
    Path(String),
    /// A directory in a git repository. The `sha` that an entry gives counts
    /// before its `ref`.
    Git(Remote),
    /// One in a git repository that the entry doesn't name properly, which
    /// matters only to who picks its plugin.
    Broken(EntryProblem),
    /// Any other kind, as the entry names it, such as `npm`.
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
    /// Its path in a git repository has a `..` or `\` in it.
    Subdirectory(String),
    /// Its `url` is neither a URL, `user@host:path`, nor `owner/repo`.
    Url(String),
    /// Its `repo` isn't `owner/repo`.
    Repo(String),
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
    if let Some(key) = manifest.repeated() {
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
        // Codex reads an entry's other keys only for a plugin with no manifest.
        let components = match format {
            Format::ClaudeCode => Components::read(entry, source == Source::Path(String::new())),
            Format::Codex => None,
        };
        read.push(Entry {
            name: name.to_string(),
            source,
            components,
        });
    }
    Ok(read)
}

/// Where `entry`'s plugin is. A Claude Code entry may name a path as text,
/// and a bare name goes under `root`, its manifest's `metadata.pluginRoot`.
/// A Codex entry may name it as text, or as an object whose `source` is
/// `local`.
fn source(format: Format, entry: &Value, root: Option<&str>) -> Result<Source, EntryProblem> {
    match entry.get("source") {
        Some(Value::String(raw)) => match (format, root) {
            (Format::ClaudeCode, Some(root))
                if !matches!(raw.as_str(), "" | "." | "..") && !raw.contains('/') =>
            {
                let bare =
                    path(&format!("./{raw}")).map_err(|_| EntryProblem::Path(raw.clone()))?;
                Ok(Source::Path(plugin::join(&path(root)?, &bare)))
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
            Some(Value::String(kind)) => match kind.as_str() {
                "github" => Ok(git(object, "repo", false)),
                "url" => Ok(git(object, "url", false)),
                "git-subdir" => Ok(git(object, "url", true)),
                _ => Ok(Source::Other(kind.clone())),
            },
            _ => Err(EntryProblem::Source),
        },
        _ => Err(EntryProblem::Source),
    }
}

/// The directory that `source` names in the git repository under `key`, at
/// its `sha`, or else its `ref`, or else the default branch. `below` says
/// that it must have a `path`. As in Codex, text that is blank counts as none,
/// and a path needs no `./`.
fn git(source: &Value, key: &str, below: bool) -> Source {
    remote(source, key, below).map_or_else(Source::Broken, Source::Git)
}

/// The repository, directory, and ref for [`git`].
fn remote(source: &Value, key: &str, below: bool) -> Result<Remote, EntryProblem> {
    let text = |key: &str| match source.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim()).filter(|text| !text.is_empty())),
        Some(_) => Err(EntryProblem::Source),
    };
    let raw = text(key)?.ok_or(EntryProblem::Source)?;
    let repository = match key {
        "url" => (url(raw).or_else(|| github(raw))).ok_or(EntryProblem::Url(raw.to_string())),
        _ => github(raw).ok_or(EntryProblem::Repo(raw.to_string())),
    }?;
    let subdirectory = match text("path")? {
        None if below => return Err(EntryProblem::Source),
        None => None,
        Some(raw) => Some(
            path(&format!("./{raw}")).map_err(|_| EntryProblem::Subdirectory(raw.to_string()))?,
        ),
    };
    Ok(Remote {
        form: Form::Git,
        repository,
        subdirectory: subdirectory.filter(|path| !path.is_empty()),
        reference: text("sha")?.or(text("ref")?).map(str::to_string),
    })
}

/// `raw` as a repository's URL, if it is one, or is `user@host:path`, which
/// `git` reads as one over ssh.
fn url(raw: &str) -> Option<String> {
    let ssh = (raw.split_once(':'))
        .is_some_and(|(host, path)| host.contains('@') && !host.contains('/') && !path.is_empty());
    let plain = |c: char| !c.is_whitespace() && !c.is_control();
    let is_url = (ssh || raw.contains("://")) && !raw.starts_with('-') && raw.chars().all(plain);
    is_url.then(|| raw.trim_end_matches('/').to_string())
}

/// The URL of `raw`, an `owner/repo` on GitHub.
fn github(raw: &str) -> Option<String> {
    let part = |part: &str| {
        !matches!(part, "" | "." | "..")
            && (part.chars()).all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let (owner, name) = raw.split_once('/')?;
    (part(owner) && part(name)).then(|| format!("https://github.com/{raw}"))
}

/// The directory `raw` names, relative to the marketplace's root. It starts
/// with `./`, or is `.` for the root, and has no `..` or `\` in it, as both
/// harnesses require.
fn path(raw: &str) -> Result<String, EntryProblem> {
    match plugin::path(raw, true) {
        Ok(path) if !raw.contains('\\') => Ok(path),
        _ => Err(EntryProblem::Path(raw.to_string())),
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
            EntryProblem::Subdirectory(path) => {
                write!(
                    f,
                    "has the path `{path}`, which must have no `..` or `\\` in it"
                )
            }
            EntryProblem::Url(url) => write!(
                f,
                "has the `url` `{url}`, which must be a URL, `user@host:path`, or `owner/repo` \
                 on GitHub"
            ),
            EntryProblem::Repo(repo) => write!(
                f,
                "has the `repo` `{repo}`, which must be `owner/repo` on GitHub"
            ),
        }
    }
}
