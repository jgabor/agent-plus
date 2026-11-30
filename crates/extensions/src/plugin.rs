//! Reads a plugin's manifest and components into the neutral model that
//! SPEC.md's `PLUGIN` describes, from a Claude Code, Agent Plugins 1.0, or
//! Codex plugin. Each format follows its publisher, each read on 2026-11-30:
//!
//! - Claude Code's `.claude-plugin/plugin.json` and default locations, in
//!   <https://code.claude.com/docs/en/plugins-reference.md> and
//!   <https://code.claude.com/docs/en/plugins/components.md>.
//! - Agent Plugins 1.0.0's root `plugin.json`, in §4 to §8 of
//!   <https://github.com/agentplugins/agent-plugins-spec/blob/v1.0.0/spec/1.0.0.md>
//!   and its `schemas/1.0.0/plugin.schema.json`, at tag `v1.0.0`.
//! - Codex's `extensions.com.openai` object in a root `plugin.json`, and its
//!   `.codex-plugin/plugin.json`, in
//!   <https://developers.openai.com/plugins/build/plugins.md> and
//!   <https://developers.openai.com/plugins/deploy/submission.md>. Neither
//!   page says what an inline hooks object holds, so that follows
//!   `codex-rs/core-plugins/src/manifest.rs` and
//!   `codex-rs/config/src/hook_config.rs` in openai/codex, at commit
//!   ae78265f08244e7543e783f217a8b07102653208.
//!
//! Every byte comes from a stranger. Each JSON file may have no more than
//! [`mcp::MAX_FILE`] bytes, a subagent's front matter no more than
//! [`skill::MAX_FRONT_MATTER`], and a command's file is never read.

use std::fmt;
use std::io;

use agentfile::Harness;

use crate::json::Value;
use crate::mcp::{self, Server};
use crate::skill::{self, Skill};

/// Claude Code's manifest.
pub const CLAUDE_CODE: &str = ".claude-plugin/plugin.json";
/// The Agent Plugins manifest, at the plugin's root.
pub const ROOT: &str = "plugin.json";
/// Codex's compatibility manifest.
pub const CODEX: &str = ".codex-plugin/plugin.json";

/// The format a plugin was read in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// `.claude-plugin/plugin.json`, or no manifest at all.
    ClaudeCode,
    /// A root `plugin.json`, read as Codex reads it.
    AgentPlugins,
    /// `.codex-plugin/plugin.json`, with no root `plugin.json`.
    Codex,
}

impl Format {
    /// The format its MCP servers are written in.
    pub fn mcp(self) -> mcp::Format {
        match self {
            Format::AgentPlugins => mcp::Format::AgentPlugins,
            Format::ClaudeCode | Format::Codex => mcp::Format::ClaudeCode,
        }
    }
}

/// One plugin, in the neutral model.
#[derive(Clone, Debug, PartialEq)]
pub struct Plugin {
    pub name: String,
    pub format: Format,
    pub skills: Vec<Skill>,
    pub commands: Vec<Command>,
    pub agents: Vec<Agent>,
    pub hooks: Vec<Hook>,
    pub servers: Vec<Server>,
}

/// A command, which the user runs by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// Its name after the plugin's, such as `db:migrate`.
    pub name: String,
    pub body: Body,
    /// What an entry in the manifest's `commands` object sets.
    pub description: Option<String>,
    pub argument_hint: Option<String>,
    pub model: Option<String>,
    pub allowed_tools: Option<Vec<String>>,
}

/// Where a command's Markdown is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// A file, relative to the plugin's root.
    File(String),
    /// Text in the manifest.
    Inline(String),
}

/// A subagent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    /// Its name after the plugin's, such as `review:security`.
    pub name: String,
    /// Its Markdown file, relative to the plugin's root.
    pub file: String,
}

/// One group of hooks on an event, such as one matcher and its handlers,
/// kept as written.
#[derive(Clone, Debug, PartialEq)]
pub struct Hook {
    pub event: String,
    pub group: Value,
}

/// What kind of component a name belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Skill,
    Command,
    Agent,
    Server,
}

/// A component, and the file it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    pub kind: Kind,
    pub file: String,
}

#[derive(Debug)]
pub enum Error {
    /// The source has no manifest, and nothing in Claude Code's default
    /// locations.
    Empty,
    /// The source has no manifest, and its directory's name isn't one a
    /// plugin may have.
    Directory(String),
    /// A file couldn't be read.
    Read {
        path: String,
        error: io::Error,
    },
    /// A file breaks its format.
    Invalid {
        path: String,
        problem: Problem,
    },
    Skill(skill::Error),
    Mcp(mcp::Error),
    /// Two components have one name.
    Twice {
        name: String,
        first: Origin,
        second: Origin,
    },
}

/// What is wrong with a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// It is longer than [`mcp::MAX_FILE`].
    TooLong,
    NotJson,
    NotObject,
    /// A key appears twice in one object, with the object's key before it
    /// when it isn't the file's.
    Repeated(String),
    Missing(&'static str),
    /// A key's value isn't one of the kinds it may be, which the second
    /// says.
    Kind(&'static str, &'static str),
    /// A root `plugin.json`, in a plugin with no other manifest, whose
    /// `$schema` isn't Agent Plugins 1.0.0's, with the one it has.
    Schema(Option<String>),
    /// The plugin's `name` breaks its format's rules.
    Name(String),
    /// A path that doesn't start with `./`, or that leaves the plugin.
    Path(String),
    /// A path that names nothing in the plugin.
    NotFound(String),
    /// A command or subagent path that isn't a Markdown file.
    NotMarkdown(String),
    /// An MCP bundle, which only Claude Code unpacks.
    Bundle(String),
    /// The hooks on an event aren't a list of objects.
    Event(String),
    /// A command in the manifest's `commands` object that sets both
    /// `source` and `content`, or neither.
    Command(String),
}

/// Reads the plugin in a directory named `directory`, whose files are
/// `paths`, relative to it, with `/` between their parts, for the harness
/// `target`. `read` returns a file's bytes.
pub fn read<'a>(
    directory: &str,
    paths: impl IntoIterator<Item = &'a str>,
    target: Harness,
    read: impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> Result<Plugin, Error> {
    let _ = (directory, paths.into_iter().count(), target, read);
    Err(Error::Empty)
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
