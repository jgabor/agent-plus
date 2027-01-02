//! Reads a plugin's manifest and components into the neutral model that
//! SPEC.md's `PLUGIN` describes, from a Claude Code, Agent Plugins 1.0,
//! Codex, or Antigravity plugin. Each format follows its publisher, each
//! read on 2026-11-30, except Antigravity's:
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
//!   page says what an inline hooks object holds, or where apps are when no
//!   manifest names them, so those follow
//!   `codex-rs/core-plugins/src/manifest.rs`,
//!   `codex-rs/core-plugins/src/loader.rs`, and
//!   `codex-rs/config/src/hook_config.rs` in openai/codex, at commit
//!   ae78265f08244e7543e783f217a8b07102653208.
//! - Codex loads no hooks from a plugin whose manifest is a root
//!   `plugin.json`, though its docs show them there. That follows
//!   `codex-rs/core-plugins/src/loader.rs` in openai/codex, at commit
//!   9a8b299471fb645d2c2b6d6191d465bdfe4642e3.
//! - Antigravity's `.antigravity-plugin/plugin.json`, its
//!   `.gemini-plugin/plugin.json`, or its root `plugin.json`, and its
//!   `skills/`, `agents/`, `hooks.json`, `mcp_config.json`, and `rules/`, as
//!   the `plugin` and hooks guides that Antigravity 1.5.30 carries describe
//!   them, and as its `agy plugin validate` and `agy plugin list` read them.
//!
//! Every byte comes from a stranger. Each JSON file may have no more than
//! [`mcp::MAX_FILE`] bytes, which is also as much of a command's file as is
//! read, and the front matter of a subagent or a command no more than
//! [`skill::MAX_FRONT_MATTER`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::ops::Bound;

use agentfile::Harness;

use crate::json::{self, Value};
use crate::mcp::{self, Server};
use crate::skill::{self, Field, Skill, filled};

mod entry;
pub use entry::{Components, Merged};

/// Claude Code's manifest.
pub const CLAUDE_CODE: &str = ".claude-plugin/plugin.json";
/// The Agent Plugins manifest, at the plugin's root.
pub const ROOT: &str = "plugin.json";
/// Codex's compatibility manifest.
pub const CODEX: &str = ".codex-plugin/plugin.json";
/// Antigravity's manifest, which it reads before its other two.
pub const ANTIGRAVITY: &str = ".antigravity-plugin/plugin.json";
/// Antigravity's manifest too, which it reads before a root `plugin.json`.
pub const GEMINI: &str = ".gemini-plugin/plugin.json";

/// The value of an Agent Plugins 1.0.0 `plugin.json`'s `$schema`.
pub const SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
/// The value of an Antigravity root `plugin.json`'s `$schema`.
pub const ANTIGRAVITY_SCHEMA: &str = "https://antigravity.google/schemas/v1/plugin.json";

/// The most characters a plugin's name may have, in Agent Plugins and in
/// Codex.
const MAX_NAME: usize = 64;

/// The most characters a subagent's `name` may have. Claude Code names one
/// with a longer `name` after its file.
const MAX_AGENT_NAME: usize = 256;

/// The files Claude Code reads hooks and MCP servers from by default.
const HOOKS: &str = "hooks/hooks.json";
const CLAUDE_MCP: &str = ".mcp.json";

/// Claude Code's parts that the model has no place for, each with its
/// default file or folder, if it has one, and the manifest's keys that
/// declare it. A key replaces the default, except `lspServers`, which adds
/// to `.lsp.json`.
const CLAUDE_LEFT_OUT: [(Part, Option<&str>, &[&str]); 8] = [
    (Part::LspServers, Some(".lsp.json"), &["lspServers"]),
    (Part::OutputStyles, Some("output-styles"), &["outputStyles"]),
    (Part::Workflows, Some("workflows"), &["workflows"]),
    (
        Part::Themes,
        Some("themes"),
        &["experimental.themes", "themes"],
    ),
    (
        Part::Monitors,
        Some("monitors/monitors.json"),
        &["experimental.monitors", "monitors"],
    ),
    (Part::Executables, Some("bin"), &[]),
    (Part::UserConfig, None, &["userConfig"]),
    (Part::Channels, None, &["channels"]),
];

/// The file Codex reads apps from when no manifest names one.
const APPS: &str = ".app.json";
/// The file Antigravity reads a plugin's hooks from.
const ANTIGRAVITY_HOOKS: &str = "hooks.json";
/// The events whose handlers Antigravity takes in groups, each with a
/// `matcher`. It takes the handlers of each other event in a flat list.
pub const ANTIGRAVITY_GROUPED: [&str; 2] = ["PreToolUse", "PostToolUse"];

/// A plugin's name, and its version, if its manifest sets one.
type Named = (String, Option<String>);
/// Where a Codex manifest names its onboarding skill.
const ONBOARDING: &str = "extensions.com.openai.onboardingSkill";

/// The format a plugin was read in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// `.claude-plugin/plugin.json`, or no manifest at all.
    ClaudeCode,
    /// A root `plugin.json`, read as Codex reads it.
    AgentPlugins,
    /// `.codex-plugin/plugin.json`, with no root `plugin.json`.
    Codex,
    /// `.antigravity-plugin/plugin.json`, `.gemini-plugin/plugin.json`, or a
    /// root `plugin.json` with Antigravity's `$schema`.
    Antigravity,
}

impl Format {
    /// The format its MCP servers are written in.
    pub fn mcp(self) -> mcp::Format {
        match self {
            Format::AgentPlugins => mcp::Format::AgentPlugins,
            Format::ClaudeCode => mcp::Format::ClaudeCode,
            Format::Codex => mcp::Format::Codex,
            Format::Antigravity => mcp::Format::Antigravity,
        }
    }
}

/// One plugin, in the neutral model.
#[derive(Clone, Debug, PartialEq)]
pub struct Plugin {
    pub name: String,
    pub format: Format,
    /// The `version` its manifest sets, when it is text.
    pub version: Option<String>,
    pub skills: Vec<Skill>,
    pub commands: Vec<Command>,
    pub agents: Vec<Agent>,
    pub hooks: Vec<Hook>,
    pub servers: Vec<Server>,
    /// The parts the reader leaves out of the model, in the order read.
    pub left_out: Vec<LeftOut>,
    /// The folders that a Claude Code or Antigravity manifest's `skills` names,
    /// except each that is a skill itself or is inside one read before. The
    /// harness looks for a skill in each folder in them.
    pub skill_folders: Vec<String>,
    /// The folders of commands that a Claude Code manifest names, or else
    /// `commands`. Claude Code looks for commands at any depth in them, but
    /// not beside or below a file that [`is_skill_md`] picks.
    pub command_folders: BTreeSet<String>,
}

/// A part of a plugin that the reader leaves out of the neutral model,
/// because the model has no place for it or the format loads none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    // Claude Code's.
    LspServers,
    OutputStyles,
    Workflows,
    Themes,
    Monitors,
    /// The files in `bin/`, which Claude Code puts on the Bash tool's `PATH`.
    Executables,
    UserConfig,
    Channels,
    // Codex's.
    /// Hooks, which Codex loads none of from a root `plugin.json`.
    Hooks,
    Apps,
    OnboardingSkill,
    // Antigravity's.
    /// The rules in `rules/`, which Antigravity follows while the plugin is
    /// on.
    Rules,
}

/// A part the reader leaves out of the model, and where it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftOut {
    pub part: Part,
    /// The file or folder it is in, relative to the plugin's root, or the
    /// manifest that declares it.
    pub file: String,
    /// The manifest's key that declares it, when one does.
    pub key: Option<&'static str>,
}

/// A command, which the user runs by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// Its name after the plugin's, such as `db:migrate`.
    pub name: String,
    pub body: Body,
    /// What an entry in the manifest's `commands` object sets, or else, for
    /// OpenCode, what the front matter of its file does.
    pub description: Option<String>,
    pub model: Option<String>,
    /// What only an entry in the manifest's `commands` object sets.
    pub argument_hint: Option<String>,
    /// What an entry in the manifest's `commands` object sets, or else, for
    /// Claude Code and OpenCode, what the front matter of its file or inline
    /// content does (`None` when unrestricted or unset).
    pub allowed_tools: Option<Vec<String>>,
    /// Each field that the command has, read as `description` is: the file
    /// that sets it, and its name there.
    pub fields: Vec<(String, String)>,
    /// Only for OpenCode, whether its text runs a shell command, with `!` and
    /// then text in backticks, in the first [`mcp::MAX_FILE`] bytes of its file.
    pub runs_shell: bool,
}

impl Command {
    /// The command in `file`, with nothing that a manifest sets.
    fn plain(name: String, file: String) -> Command {
        Command {
            name,
            body: Body::File(file, 0),
            description: None,
            argument_hint: None,
            model: None,
            allowed_tools: None,
            fields: Vec::new(),
            runs_shell: false,
        }
    }

    /// The file that declares this command, relative to the plugin's root:
    /// its Markdown file, or [`CLAUDE_CODE`] for an inline command.
    pub fn file(&self) -> &str {
        match &self.body {
            Body::File(file, _) => file,
            Body::Inline(_) => CLAUDE_CODE,
        }
    }
}

/// Where a command's Markdown is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// A file, relative to the plugin's root, and where its text starts in
    /// it, after its front matter. That offset is read for OpenCode, and is 0
    /// for any other harness (Claude Code reads only the file's front matter).
    File(String, usize),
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
    /// Its name in its front matter, or its file's: `name`, without the
    /// folders it is in.
    pub own_name: String,
    pub description: Option<String>,
    /// The tools it may use, as Claude Code names them, such as `Bash` and
    /// `Bash(git:*)`, or `None` for every tool.
    pub tools: Option<Vec<String>>,
    /// The tools it may not use.
    pub disallowed_tools: Vec<String>,
    pub model: Option<String>,
    /// The name of each field that its front matter gives a value.
    pub fields: Vec<String>,
    /// Where its prompt starts in its file, after its front matter.
    pub body: usize,
}

impl Agent {
    /// The subagent in `file`, which starts with `bytes`, in `folders`, named
    /// `name`, or else as Claude Code 2.1.323 names it, which is also how the
    /// rest is read: `when_to_use` is another name for `description`.
    fn read(file: &str, folders: &str, name: Option<String>, bytes: &[u8]) -> Agent {
        let (fields, body) = skill::fields(bytes);
        let text = |key: &str| filled(&fields, key);
        let own_name = name.unwrap_or_else(|| {
            let name = text("name").filter(|name| name.chars().count() <= MAX_AGENT_NAME);
            name.unwrap_or(stem(file)).to_string()
        });
        Agent {
            name: match folders {
                "" => own_name.clone(),
                folders => format!("{folders}:{own_name}"),
            },
            file: file.to_string(),
            own_name,
            description: ["description", "when_to_use", "when-to-use"]
                .into_iter()
                .find_map(text)
                .map(|text| text.trim().to_string()),
            tools: fields.get("tools").and_then(tools),
            disallowed_tools: (fields.get("disallowedTools"))
                .and_then(tools)
                .unwrap_or_default(),
            model: text("model").map(|model| model.trim().to_string()),
            fields: skill::given(&fields),
            body,
        }
    }
}

/// Whether `text`, a command's, can have OpenCode 2.5.1 run a shell command in
/// it: `!` and then text in backticks, with nothing between them but arguments,
/// which can be empty.
fn runs_shell(text: &str) -> bool {
    (text.match_indices('`')).any(|(at, _)| {
        let (before, after) = (&text[..at], &text[at + 1..]);
        without_arguments(before).ends_with('!') && after.find('`').is_some_and(|end| end > 0)
    })
}

/// `text` without the arguments at its end: `$ARGUMENTS`, or a `$` and a number
/// from 1.
fn without_arguments(mut text: &str) -> &str {
    loop {
        let name = text.trim_end_matches(|c: char| c.is_ascii_digit());
        let is_number = !matches!(text[name.len()..].chars().next(), None | Some('0'));
        let number = name.strip_suffix('$').filter(|_| is_number);
        match number.or_else(|| text.strip_suffix("$ARGUMENTS")) {
            Some(rest) => text = rest,
            None => return text,
        }
    }
}

/// The tools that a subagent's `tools` or `disallowedTools`, or a command's
/// `allowed-tools`, lists, as text or as a list, or `None` when one is `*`.
/// Claude Code splits each text at a comma or whitespace outside parentheses.
fn tools(field: &Field) -> Option<Vec<String>> {
    let texts = match field {
        Field::Text(text) => std::slice::from_ref(text),
        Field::List(texts) => texts.as_slice(),
        Field::Other | Field::Empty => &[],
    };
    let mut tools = Vec::new();
    for text in texts {
        tools.extend(skill::split_tools(text));
    }
    (!tools.iter().any(|tool| tool == "*")).then_some(tools)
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
    /// The plugin is named after its directory, whose name isn't one a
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
    /// A key appears twice in one object, after the keys of the objects it
    /// is in, joined by `.`.
    Repeated(String),
    Missing(&'static str),
    /// A key's value isn't one of the kinds it may be, which the second
    /// says.
    Kind(&'static str, &'static str),
    /// A root `plugin.json`, in a plugin with no other manifest, whose
    /// `$schema` is neither Agent Plugins 1.0.0's nor Antigravity's, with the
    /// one it has.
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
    /// A hook in Antigravity's `hooks.json` isn't an object of events.
    Hook(String),
    /// A Codex hooks file has a key Codex doesn't define.
    Unknown(String),
    /// A command in the manifest's `commands` object that sets both
    /// `source` and `content`, or neither.
    Command(String),
    /// The plugin and its marketplace entry, which has this name, both set
    /// components, and the entry's `strict` is false.
    Strict(String),
    /// A marketplace entry adds subagents to a plugin that has some in
    /// folders of `agents/`, whose names a manifest can't give.
    Folders,
    /// A marketplace entry sets this key, and the files in the plugin's
    /// folders that the manifest then has to list have paths that take more
    /// than [`mcp::MAX_FILE`] in all.
    Listed(&'static str),
}

/// Reads the plugin in a directory named `directory`, whose files are
/// `paths`, relative to it, with `/` between their parts, for the harness
/// `target`.
///
/// A plugin with several manifests is read from the one native to `target`,
/// then from Agent Plugins', then from the others in the order Claude Code,
/// Agent Plugins, Codex, Antigravity. A root `plugin.json` is Agent Plugins'
/// only when its `$schema` is 1.0.0's, and Antigravity's only when its
/// `$schema` is Antigravity's. Antigravity reads [`ANTIGRAVITY`], then
/// [`GEMINI`], before a root `plugin.json`. A source with no manifest is read
/// from Claude Code's default locations, and is named after `directory`.
///
/// `open` opens a file. A manifest that it can't open, such as one behind a
/// symlink, fails the plugin when it comes first, and so does one that is too
/// long. A root `plugin.json` that is either could have either `$schema`. No
/// more than [`mcp::MAX_FILE`]` + 1` bytes of a JSON or a command's file are
/// read, and no more than [`skill::MAX_FRONT_MATTER`]` + 1` of a skill's or a
/// subagent's, so a file that is too long is never read whole.
pub fn read<'a, R: io::Read>(
    directory: &str,
    paths: impl IntoIterator<Item = &'a str>,
    target: Harness,
    open: impl FnMut(&str) -> io::Result<R>,
) -> Result<Plugin, Error> {
    read_limited(None, directory, paths, target, open, &|_| false)
}

/// As [`read`], or as [`Merged::read`] with `merged`, except that `unchecked`
/// says whether the `SKILL.md` at a path is too long for the caller to check.
/// A skill with such a file is read as [`skill::find_for`] says. Another
/// component can have the name of a skill, a command, or a subagent with one.
pub fn read_limited<'a, R: io::Read>(
    merged: Option<&Merged>,
    directory: &str,
    paths: impl IntoIterator<Item = &'a str>,
    target: Harness,
    open: impl FnMut(&str) -> io::Result<R>,
    unchecked: &dyn Fn(&str) -> bool,
) -> Result<Plugin, Error> {
    let mut files: BTreeSet<&str> = paths.into_iter().collect();
    if let Some(merged) = merged {
        for path in &merged.removed {
            files.remove(path.as_str());
        }
        files.insert(merged.file);
    }
    let mut source = Source::new(directory, target, files, open);
    source.merged = merged;
    source.unchecked = unchecked;
    read_from(source)
}

/// Reads the plugin in `source`, as [`read`] says.
fn read_from<R: io::Read, O: FnMut(&str) -> io::Result<R>>(
    mut source: Source<'_, O>,
) -> Result<Plugin, Error> {
    let Manifests {
        found,
        root,
        antigravity,
    } = source.manifests();
    use Format::{AgentPlugins, Antigravity, ClaudeCode, Codex};
    let name = match (found, root, antigravity) {
        (Some(AgentPlugins), Some(Ok(manifest)), _) => source.agent_plugins(&manifest)?,
        (Some(Antigravity), _, Some(file)) => {
            let manifest = source.json(file)?;
            source.antigravity(&manifest, file)?
        }
        (Some(ClaudeCode), ..) => {
            let manifest = source.json(CLAUDE_CODE)?;
            source.claude_code(Some(&manifest))?
        }
        (Some(Codex), ..) => {
            let manifest = source.json(CODEX)?;
            source.codex(&manifest)?
        }
        (_, Some(Err(error)), _) => return Err(error),
        (_, Some(Ok(manifest)), _) => {
            let schema = schema(&manifest).map(str::to_string);
            return Err(invalid(ROOT, Problem::Schema(schema)));
        }
        (..) => source.claude_code(None)?,
    };
    let (name, version) = name;
    (source.parts).finish(name, version, found.unwrap_or(ClaudeCode), source.unchecked)
}

/// Which of a plugin's manifests to read.
struct Manifests {
    /// The first format in the target's order that the plugin has a manifest
    /// of.
    found: Option<Format>,
    /// What reading its [`ROOT`] gave, if it has one.
    root: Option<Result<Value, Error>>,
    /// Where its manifest in Antigravity's format is, if it has one.
    antigravity: Option<&'static str>,
}

/// What a plugin's components are read from, and what has been read.
struct Source<'a, O> {
    directory: &'a str,
    /// The harness the plugin is being read for.
    target: Harness,
    files: BTreeSet<&'a str>,
    /// The manifest that `ap` made of the plugin's own and its marketplace
    /// entry, if it made one.
    merged: Option<&'a Merged>,
    /// Whether the `SKILL.md` at a path is too long for the caller to check.
    unchecked: &'a dyn Fn(&str) -> bool,
    open: O,
    /// The files, and the folders of skills, that manifests named. One named
    /// again adds nothing.
    named: BTreeSet<String>,
    /// The files read as components. Each is read as one at most, so no
    /// manifest can make the reader hold one file's components many times
    /// over.
    taken: BTreeSet<String>,
    parts: Parts,
}

/// Which `SKILL.md` files in a directory are skills.
#[derive(Clone, Copy)]
enum Scan {
    /// One in each child of the directory, as Claude Code's `skills/` has
    /// them.
    Children,
    /// One in each child that isn't hidden, as Codex reads Agent Plugins'
    /// `skills/`.
    Portable,
    /// The directory's own, or else one in each child, as a Claude Code
    /// manifest's `skills` has them.
    Itself,
    /// Each one that Codex lists in a skills directory, as
    /// [`skill::codex_find`] finds them for its compatibility manifest. Each
    /// is a skill, even one inside another.
    Deep,
}

/// The components read so far, each command and server with the file it
/// came from.
#[derive(Default)]
struct Parts {
    skills: Vec<Skill>,
    commands: Vec<(Command, String)>,
    agents: Vec<Agent>,
    hooks: Vec<Hook>,
    servers: Vec<(Server, String)>,
    left_out: Vec<LeftOut>,
    skill_folders: Vec<String>,
    command_folders: BTreeSet<String>,
}

impl<'a, R: io::Read, O: FnMut(&str) -> io::Result<R>> Source<'a, O> {
    fn new(
        directory: &'a str,
        target: Harness,
        files: BTreeSet<&'a str>,
        open: O,
    ) -> Source<'a, O> {
        Source {
            directory,
            target,
            files,
            merged: None,
            unchecked: &|_| false,
            open,
            named: BTreeSet::new(),
            taken: BTreeSet::new(),
            parts: Parts::default(),
        }
    }

    /// Finds the format to read the plugin in for `self.target`.
    fn manifests(&mut self) -> Manifests {
        let root = match self.files.contains(ROOT) {
            true => Some(self.json(ROOT)),
            false => None,
        };
        let root_schema = match &root {
            Some(Ok(manifest)) => schema(manifest),
            _ => None,
        };
        // One that can't be opened, or is too long to read, could have
        // Antigravity's `$schema` too, and fails the same way as either.
        let is_unread = matches!(
            root,
            Some(Err(Error::Read { .. }
                | Error::Invalid {
                    problem: Problem::TooLong,
                    ..
                }))
        );
        let agent_plugins = root_schema == Some(SCHEMA) || is_unread;
        let antigravity = ([ANTIGRAVITY, GEMINI].into_iter())
            .find(|file| self.files.contains(file))
            .or((root_schema == Some(ANTIGRAVITY_SCHEMA)).then_some(ROOT));
        use Format::{AgentPlugins, Antigravity, ClaudeCode, Codex};
        let order = match self.target {
            Harness::Claude => [ClaudeCode, AgentPlugins, Codex, Antigravity],
            Harness::Codex => [AgentPlugins, Codex, ClaudeCode, Antigravity],
            Harness::Antigravity => [Antigravity, AgentPlugins, ClaudeCode, Codex],
            // It has no format of its own.
            Harness::OpenCode => [AgentPlugins, ClaudeCode, Codex, Antigravity],
        };
        let found = order.into_iter().find(|format| match format {
            ClaudeCode => self.files.contains(CLAUDE_CODE),
            AgentPlugins => agent_plugins,
            Codex => self.files.contains(CODEX),
            Antigravity => antigravity.is_some(),
        });
        Manifests {
            found,
            root,
            antigravity,
        }
    }

    /// Reads a plugin with Claude Code's manifest, or with none, and returns
    /// its name and version. Its `skills` adds to `skills/`, `commands` and
    /// `agents` replace their folders, and `hooks` and `mcpServers` add to
    /// their files.
    fn claude_code(&mut self, manifest: Option<&Value>) -> Result<Named, Error> {
        let at = |problem| invalid(CLAUDE_CODE, problem);
        let name = match manifest {
            Some(manifest) => {
                once(manifest).map_err(at)?;
                let name = text(manifest, "name").map_err(at)?;
                let name = name.ok_or(at(Problem::Missing("name")))?;
                if !claude_name(name) {
                    return Err(at(Problem::Name(name.to_string())));
                }
                name.to_string()
            }
            None => self.directory.to_string(),
        };
        let key = |key| manifest.and_then(|manifest| manifest.get(key));

        self.skills(&name, "skills", Scan::Children)?;
        match key("skills") {
            Some(value) => {
                for raw in paths(value, "skills", "a path or a list of paths").map_err(at)? {
                    if let Some(dir) = self.dir(raw, true).map_err(at)? {
                        self.skills(&name, &dir, Scan::Itself)?;
                    }
                }
            }
            None if !self.is_dir("skills") && self.files.contains("SKILL.md") => {
                self.skills(&name, "", Scan::Itself)?;
            }
            None => {}
        }

        let mut folders = Vec::new();
        match key("commands") {
            None => folders.push("commands".to_string()),
            Some(Value::Object(entries)) => {
                for (name, entry) in entries {
                    let command = self.command(name, entry, &mut folders).map_err(at)?;
                    if let Some(command) = command {
                        self.push_command(command)?;
                    }
                }
            }
            Some(value) => {
                let what = "a path, a list of paths, or an object";
                for raw in paths(value, "commands", what).map_err(at)? {
                    if let Some(file) = self.command_file(raw, &mut folders).map_err(at)? {
                        self.push_command(Command::plain(stem(&file).to_string(), file))?;
                    }
                }
            }
        }
        for (name, file) in self.command_files(&folders) {
            let Some(name) = name else {
                continue;
            };
            if self.taken.insert(file.clone()) {
                self.push_command(Command::plain(name, file))?;
            }
        }
        self.parts.command_folders = folders.into_iter().collect();

        match key("agents") {
            None => {
                for (folders, file) in self.agent_files() {
                    self.agent(&file, &folders)?;
                }
            }
            Some(value) => {
                for raw in paths(value, "agents", "a path or a list of paths").map_err(at)? {
                    if let Some(file) = self.markdown(raw).map_err(at)? {
                        self.agent(&file, "")?;
                    }
                }
            }
        }

        self.claude_hooks(key("hooks"))?;

        self.default_servers(mcp::Format::ClaudeCode)?;
        if let Some(value) = key("mcpServers") {
            self.claude_servers(value, CLAUDE_CODE)?;
        }
        let version = manifest.and_then(version);

        for (part, default, keys) in CLAUDE_LEFT_OUT {
            let set: Vec<(&'static str, &Value)> = (keys.iter())
                .filter_map(|&key| {
                    let value = (key.split('.')).try_fold(manifest?, |value, step| value.get(step));
                    Some((key, value?))
                })
                .collect();
            if let Some(default) = default
                && (set.is_empty() || part == Part::LspServers)
                && match default.ends_with(".json") {
                    true => self.files.contains(default),
                    false => self.is_dir(default),
                }
            {
                self.leave_out(part, default, None);
            }
            for (key, value) in set {
                if declares(value) {
                    self.leave_out(part, CLAUDE_CODE, Some(key));
                }
            }
        }
        if manifest.is_some() {
            return Ok((name, version));
        }
        if self.parts.is_empty() {
            return Err(Error::Empty);
        }
        Ok((self.directory_name(claude_name)?, None))
    }

    /// The plugin's name when it comes from its directory, which must be a
    /// name its format takes.
    fn directory_name(&self, valid: fn(&str) -> bool) -> Result<String, Error> {
        match valid(self.directory) {
            true => Ok(self.directory.to_string()),
            false => Err(Error::Directory(self.directory.to_string())),
        }
    }

    /// Reads a plugin with an Agent Plugins `plugin.json` at its root, as
    /// Codex reads it, and returns its name and version.
    fn agent_plugins(&mut self, manifest: &Value) -> Result<Named, Error> {
        let at = |problem| invalid(ROOT, problem);
        once(manifest).map_err(at)?;
        // §5.2: a key the schema doesn't have is reported and ignored, and
        // any other break of the schema rejects the plugin.
        for (key, value) in manifest.as_object().unwrap_or_default() {
            let problem = match key.as_str() {
                "version" => Problem::Kind("version", "text"),
                "description" => Problem::Kind("description", "text"),
                "homepage" => Problem::Kind("homepage", "text"),
                "repository" => Problem::Kind("repository", "text"),
                "license" => Problem::Kind("license", "text"),
                "name" => Problem::Kind("name", "text"),
                "author" => Problem::Kind("author", "an object of `name`, `email`, and `url` text"),
                "keywords" => Problem::Kind("keywords", "a list of text"),
                "extensions" => Problem::Kind("extensions", "an object of objects"),
                _ => continue,
            };
            let fits = match (key.as_str(), value) {
                ("author", Value::Object(members)) => members.iter().all(|(key, value)| {
                    matches!(key.as_str(), "name" | "email" | "url") && value.as_str().is_some()
                }),
                ("keywords", Value::Array(values)) => values.iter().all(|v| v.as_str().is_some()),
                // §8.1: an `extensions` that isn't an object is ignored.
                ("extensions", Value::Object(members)) => {
                    members.iter().all(|(_, value)| value.as_object().is_some())
                }
                ("extensions", _) => true,
                ("author" | "keywords", _) => false,
                (_, value) => value.as_str().is_some(),
            };
            if !fits {
                return Err(at(problem));
            }
        }
        let name = text(manifest, "name").map_err(at)?;
        let name = name.ok_or(at(Problem::Missing("name")))?;
        if !agent_plugins_name(name) {
            return Err(at(Problem::Name(name.to_string())));
        }

        self.skills(name, "skills", Scan::Portable)?;
        let mcp = mcp::Format::AgentPlugins;
        if self.files.contains(mcp.file()) {
            self.servers_file(mcp.file(), mcp)?;
        }
        // Codex's hooks, apps, and onboarding skill are in its object in
        // `extensions`, or, when that is absent, in its compatibility
        // manifest. The two aren't merged.
        let openai = match manifest.get("extensions") {
            Some(extensions @ Value::Object(_)) => extensions.get("com.openai"),
            _ => None,
        };
        let overlay;
        let (extension, file, [hooks_key, apps_key], onboarding) = match openai {
            Some(openai) => {
                let keys = ["extensions.com.openai.hooks", "extensions.com.openai.apps"];
                (Some(openai), ROOT, keys, openai.get("onboardingSkill"))
            }
            None if self.files.contains(CODEX) => {
                overlay = self.json(CODEX)?;
                once(&overlay).map_err(|problem| invalid(CODEX, problem))?;
                (
                    Some(&overlay),
                    CODEX,
                    ["hooks", "apps"],
                    onboarding(&overlay),
                )
            }
            None => (None, ROOT, ["hooks", "apps"], None),
        };
        // Codex loads no hooks from it, so `ap` reads none. They are where
        // the key names any, or else in `hooks/hooks.json`.
        match extension.and_then(|value| value.get("hooks")) {
            Some(hooks) if declares(hooks) => self.leave_out(Part::Hooks, file, Some(hooks_key)),
            _ if self.files.contains(HOOKS) => self.leave_out(Part::Hooks, HOOKS, None),
            _ => {}
        }
        // Nor does it read `.app.json` for it.
        let apps = extension
            .and_then(|value| value.get("apps"))
            .map(|value| (value, apps_key));
        self.codex_left_out(file, apps, onboarding, false);
        Ok((name.to_string(), version(manifest)))
    }

    /// Reads a plugin whose only manifest Codex reads is
    /// `.codex-plugin/plugin.json`, and returns its name. Each component is
    /// where its key says, or else where Codex looks by default: skills in
    /// `skills/`, servers in `.mcp.json`, and hooks in `hooks/hooks.json`.
    /// Servers inline in the manifest replace `.mcp.json`. A blank or
    /// missing `name` is the directory's.
    fn codex(&mut self, manifest: &Value) -> Result<Named, Error> {
        let at = |problem| invalid(CODEX, problem);
        once(manifest).map_err(at)?;
        let name = match text(manifest, "name").map_err(at)? {
            Some(name) if !name.trim().is_empty() => match codex_name(name) {
                true => name.to_string(),
                false => return Err(at(Problem::Name(name.to_string()))),
            },
            _ => self.directory_name(codex_name)?,
        };
        // An empty list is no list.
        let skills = (manifest.get("skills"))
            .filter(|value| value.as_array().is_none_or(|values| !values.is_empty()));
        match skills {
            Some(value) => {
                for raw in paths(value, "skills", "a path or a list of paths").map_err(at)? {
                    if let Some(dir) = self.dir(raw, false).map_err(at)? {
                        self.skills(&name, &dir, Scan::Deep)?;
                    }
                }
            }
            None => self.skills(&name, "skills", Scan::Deep)?,
        }
        let mcp = Format::Codex.mcp();
        match manifest.get("mcpServers") {
            Some(Value::String(raw)) => self.server_file(raw, CODEX, mcp)?,
            Some(Value::Object(servers)) => self.inline_servers(servers, CODEX, mcp)?,
            Some(_) => return Err(at(Problem::Kind("mcpServers", "a path or an object"))),
            None => self.default_servers(mcp)?,
        }
        self.codex_hooks(manifest.get("hooks"))?;
        let apps = manifest.get("apps").map(|value| (value, "apps"));
        self.codex_left_out(CODEX, apps, onboarding(manifest), true);
        Ok((name, version(manifest)))
    }

    /// Reads a plugin with Antigravity's manifest in `file`, and returns its
    /// name and version. Its skills are in `skills/` and in the folders its
    /// `skills` names, its subagents in the Markdown files directly in
    /// `agents/`, its hooks in `hooks.json`, its servers in
    /// `mcp_config.json`, and its rules in `rules/`. A missing or empty
    /// `name` is the directory's, as Antigravity names it.
    fn antigravity(&mut self, manifest: &Value, file: &str) -> Result<Named, Error> {
        let at = |problem| invalid(file, problem);
        once(manifest).map_err(at)?;
        let name = text(manifest, "name").map_err(at)?;
        let name = match name.filter(|name| !name.is_empty()) {
            Some(name) if antigravity_name(name) => name.to_string(),
            Some(name) => return Err(at(Problem::Name(name.to_string()))),
            None => self.directory_name(antigravity_name)?,
        };
        self.skills(&name, "skills", Scan::Children)?;
        if let Some(value) = manifest.get("skills") {
            for raw in paths(value, "skills", "a path or a list of paths").map_err(at)? {
                if let Some(dir) = self.dir(raw, false).map_err(at)? {
                    self.skills(&name, &dir, Scan::Itself)?;
                }
            }
        }
        let agents: Vec<&str> = below(&self.files, "agents")
            .filter(|path| !path.contains('/') && path.ends_with(".md"))
            .collect();
        for agent in agents {
            let file = join("agents", agent);
            let bytes = self.bytes(&file, skill::MAX_FRONT_MATTER)?;
            let name = skill::front_matter_name(&bytes).filter(|name| !name.is_empty());
            let name = name.ok_or_else(|| invalid(&file, Problem::Missing("name")))?;
            (self.parts.agents).push(Agent::read(&file, "", Some(name), &bytes));
            self.taken.insert(file);
        }
        if self.files.contains(ANTIGRAVITY_HOOKS) {
            let value = self.json(ANTIGRAVITY_HOOKS)?;
            let hooks = antigravity_hooks(&value).map_err(|p| invalid(ANTIGRAVITY_HOOKS, p))?;
            self.parts.hooks.extend(hooks);
        }
        let mcp = mcp::Format::Antigravity;
        if self.files.contains(mcp.file()) {
            self.servers_file(mcp.file(), mcp)?;
        }
        if self.is_dir("rules") {
            self.leave_out(Part::Rules, "rules", None);
        }
        Ok((name, version(manifest)))
    }

    /// Codex's apps, which `apps` declares in `file` under its key, or else
    /// are in `.app.json` when `fallback` says Codex reads it, and its
    /// onboarding skill, which `onboarding` declares in `file`.
    fn codex_left_out(
        &mut self,
        file: &str,
        apps: Option<(&Value, &'static str)>,
        onboarding: Option<&Value>,
        fallback: bool,
    ) {
        match apps.filter(|(value, _)| !matches!(value, Value::Null)) {
            Some((value, key)) if declares(value) => self.leave_out(Part::Apps, file, Some(key)),
            Some(_) => {}
            None if fallback && self.files.contains(APPS) => self.leave_out(Part::Apps, APPS, None),
            None => {}
        }
        if onboarding.is_some_and(declares) {
            self.leave_out(Part::OnboardingSkill, file, Some(ONBOARDING));
        }
    }

    fn leave_out(&mut self, part: Part, file: &str, key: Option<&'static str>) {
        self.parts.left_out.push(LeftOut {
            part,
            file: file.to_string(),
            key,
        });
    }

    /// The servers in `.mcp.json`, written in `format`, if the plugin has
    /// one.
    fn default_servers(&mut self, format: mcp::Format) -> Result<(), Error> {
        match self.files.contains(CLAUDE_MCP) {
            true => self.servers_file(CLAUDE_MCP, format),
            false => Ok(()),
        }
    }

    /// The skills in `dir`, found as `scan` says. A `SKILL.md` read before
    /// adds nothing. Outside [`Scan::Deep`], a skill inside another belongs to
    /// it, so nor does one inside a skill read before. The plugin is named
    /// `plugin`.
    fn skills(&mut self, plugin: &str, dir: &str, scan: Scan) -> Result<(), Error> {
        let taken = |file: &str| self.taken.contains(file);
        let deep = matches!(scan, Scan::Deep);
        if !deep && (skill::ancestors(dir).chain(["", dir])).any(|dir| taken(&skill::skill_md(dir)))
        {
            return Ok(());
        }
        let own = skill::skill_md(dir);
        if matches!(scan, Scan::Itself) && !self.files.contains(own.as_str()) {
            self.parts.skill_folders.push(dir.to_string());
        }
        let folders = if deep { skill::CODEX_DEPTH } else { 1 };
        let inside: Vec<&str> = (self.skill_files(dir, folders).into_iter())
            .filter(|path| match scan {
                Scan::Children => path.contains('/'),
                Scan::Portable => path.contains('/') && !path.starts_with('.'),
                // `skill::codex_find` picks the ones Codex lists.
                Scan::Itself | Scan::Deep => true,
            })
            .filter(|path| !taken(&join(dir, path)))
            .collect();
        match inside.is_empty() {
            true => Ok(()),
            false => self.find(plugin, dir, inside, scan),
        }
    }

    /// The `SKILL.md` files in `dir` and up to `folders` folders below it,
    /// relative to `dir`. It passes over a deeper folder whole, so a manifest
    /// that names many nested folders doesn't have the files below them all
    /// listed for each.
    fn skill_files(&self, dir: &str, folders: usize) -> Vec<&'a str> {
        let prefix = prefix(dir);
        let mut files = from(&self.files, &prefix);
        let mut found = Vec::new();
        while let Some(path) = files.next() {
            let Some(inside) = path.strip_prefix(&prefix) else {
                break;
            };
            match inside.match_indices('/').nth(folders) {
                Some((end, _)) => {
                    // `0` is the character after `/`.
                    let past = format!("{}0", &path[..prefix.len() + end]);
                    files = from(&self.files, &past);
                }
                None if skill::holder(inside).is_some() => found.push(inside),
                None => {}
            }
        }
        found
    }

    /// The skills found as `scan` says in `inside`, the paths of `SKILL.md`
    /// files relative to `dir`: each as `skill::codex_find` reads one for
    /// [`Scan::Deep`], and by `skill::find_for`, as skills of `plugin`, for
    /// the others.
    fn find(
        &mut self,
        plugin: &str,
        dir: &str,
        inside: Vec<&str>,
        scan: Scan,
    ) -> Result<(), Error> {
        let name = match dir {
            "" => self.directory,
            dir => last(dir),
        };
        let open = &mut self.open;
        let mut open = |path: &str| open(&join(dir, path));
        let unchecked = |path: &str| (self.unchecked)(&join(dir, path));
        let (target, plugin) = (self.target, Some(plugin));
        let mut read = |paths: &[&str]| {
            let paths = paths.iter().copied();
            skill::find_for(target, plugin, name, paths, &[], &mut open, &unchecked)
        };
        let found = match scan {
            Scan::Deep => skill::codex_each(inside, "", 0, |path| read(&[path])),
            _ => read(&inside),
        };
        let within = |path: String| join(dir, &path);
        let skills = found.map_err(|error| {
            Error::Skill(match error {
                skill::Error::Read { path, error } => skill::Error::Read {
                    path: within(path),
                    error,
                },
                skill::Error::Invalid { path, problem } => skill::Error::Invalid {
                    path: within(path),
                    problem,
                },
                error => error,
            })
        })?;
        for mut skill in skills {
            skill.directory = within(skill.directory);
            self.taken.insert(join(&skill.directory, "SKILL.md"));
            self.parts.skills.push(skill);
        }
        Ok(())
    }

    /// A command from an entry in the manifest's `commands` object, unless
    /// its file was read before. A folder goes to `folders` instead.
    fn command(
        &mut self,
        name: &str,
        entry: &Value,
        folders: &mut Vec<String>,
    ) -> Result<Option<Command>, Problem> {
        let wrong = || Problem::Command(name.to_string());
        let Value::Object(_) = entry else {
            return Err(wrong());
        };
        let body = match (text(entry, "source")?, text(entry, "content")?) {
            (Some(raw), None) => match self.command_file(raw, folders)? {
                Some(file) => Body::File(file, 0),
                None => return Ok(None),
            },
            (None, Some(content)) => Body::Inline(content.to_string()),
            _ => return Err(wrong()),
        };
        let owned = |key| text(entry, key).map(|value| value.map(str::to_string));
        let tools_err = Problem::Kind("allowedTools", "a list of text");
        let allowed_tools = match entry.get("allowedTools") {
            None => None,
            Some(Value::Array(values)) => {
                let raw: Vec<String> = (values.iter())
                    .map(|tool| tool.as_str().map(str::to_string))
                    .collect::<Option<_>>()
                    .ok_or(tools_err)?;
                tools(&Field::List(raw))
            }
            Some(_) => return Err(tools_err),
        };
        let fields = (entry.as_object().unwrap_or_default().iter())
            .filter(|(key, _)| !matches!(key.as_str(), "source" | "content"))
            .map(|(key, _)| (CLAUDE_CODE.to_string(), key.clone()))
            .collect();
        Ok(Some(Command {
            name: name.to_string(),
            body,
            description: owned("description")?,
            argument_hint: owned("argumentHint")?,
            model: owned("model")?,
            allowed_tools,
            fields,
            runs_shell: false,
        }))
    }

    /// The Markdown file of the command that a manifest names as `raw`, unless
    /// it was read before. A folder goes to `folders` instead.
    fn command_file(
        &mut self,
        raw: &str,
        folders: &mut Vec<String>,
    ) -> Result<Option<String>, Problem> {
        let path = path(raw, false)?;
        if self.is_dir(&path) {
            folders.push(path);
            return Ok(None);
        }
        let file = self.markdown(raw)?;
        Ok(file.filter(|file| self.taken.insert(file.clone())))
    }

    /// The name and the file of each command in `folders`, as Claude Code
    /// 2.1.323 finds them. A command is named by its path from its folder, with
    /// `:` between the parts. A folder with a `SKILL.md`, in any case, is one
    /// command itself: a file beside it comes without a name, because Claude
    /// Code passes over it, and nothing further below is looked at.
    ///
    /// Each file is looked at once, however many nested folders a manifest
    /// names, and counts for the nearest of them. Claude Code scans them all at
    /// the same time, so that one reaches the file first.
    fn command_files(&self, folders: &[String]) -> Vec<(Option<String>, String)> {
        if folders.is_empty() {
            return Vec::new();
        }
        let mut listed = BTreeMap::new();
        for (at, folder) in folders.iter().enumerate() {
            listed.entry(folder.as_str()).or_insert(at);
        }
        let files = self.files.iter().copied();
        let markdown = files.filter(|path| path.ends_with(".md"));
        let mut skills = BTreeMap::new();
        for file in markdown.clone() {
            if is_skill_md(last(file)) {
                skills.entry(parent(file)).or_insert(file);
            }
        }
        let mut found = Vec::new();
        for file in markdown {
            let parent = parent(file);
            let mut nearest = None;
            for dir in skill::ancestors(parent).chain([parent]) {
                if dir != parent && skills.contains_key(dir) {
                    nearest = None;
                } else if let Some(&at) = listed.get(dir) {
                    nearest = Some(at);
                }
            }
            let Some(at) = nearest else {
                continue;
            };
            let named = match skills.get(parent) {
                Some(skill) if *skill != file => None,
                Some(_) => Some(parent),
                None => file.strip_suffix(".md"),
            };
            let prefix = prefix(&folders[at]);
            let name = named.map(|named| {
                let name = named.strip_prefix(&prefix).unwrap_or(last(named));
                name.replace('/', ":")
            });
            found.push((at, (name, file.to_string())));
        }
        found.sort_by_key(|(at, _)| *at);
        found.into_iter().map(|(_, command)| command).collect()
    }

    /// Adds `command`, with what its text sets.
    fn push_command(&mut self, mut command: Command) -> Result<(), Error> {
        self.front_matter(&mut command)?;
        let file = command.file().to_string();
        self.parts.commands.push((command, file));
        Ok(())
    }

    /// Gives `command` what the front matter of its file sets and the manifest
    /// doesn't, and for OpenCode what its text does, whenever `self.target`
    /// takes commands (Claude Code and OpenCode).
    fn front_matter(&mut self, command: &mut Command) -> Result<(), Error> {
        let max = match self.target {
            Harness::OpenCode => mcp::MAX_FILE,
            Harness::Claude => skill::MAX_FRONT_MATTER,
            Harness::Codex | Harness::Antigravity => return Ok(()),
        };
        let manifest_sets_tools = command.fields.iter().any(|(_, key)| key == "allowedTools");
        let (file, start) = match &mut command.body {
            Body::File(file, start) => (file, start),
            Body::Inline(text) => {
                if self.target == Harness::OpenCode {
                    command.runs_shell = runs_shell(text);
                }
                if !manifest_sets_tools && command.allowed_tools.is_none() {
                    let (fields, _) = skill::fields(text.as_bytes());
                    command.allowed_tools = fields
                        .get("allowed-tools")
                        .or_else(|| fields.get("allowedTools"))
                        .and_then(tools);
                }
                return Ok(());
            }
        };
        let bytes = self.bytes(file, max)?;
        let (fields, body) = skill::fields(&bytes[..bytes.len().min(skill::MAX_FRONT_MATTER + 1)]);
        if self.target == Harness::OpenCode {
            *start = body;
            command.runs_shell = runs_shell(&String::from_utf8_lossy(&bytes[body..]));
            let text = |key| filled(&fields, key).map(|text| text.trim().to_string());
            command.description = command.description.take().or_else(|| text("description"));
            command.model = command.model.take().or_else(|| text("model"));
            let set = |key: &str| {
                (command.fields.iter()).any(|(_, set)| match set.as_str() {
                    "argumentHint" => key == "argument-hint",
                    "allowedTools" => key == "allowed-tools",
                    set => key == set,
                })
            };
            let given = skill::given(&fields).into_iter();
            let given = given.filter(|key| !set(key));
            let given: Vec<_> = given.map(|key| (file.clone(), key)).collect();
            command.fields.extend(given);
        }
        if !manifest_sets_tools && command.allowed_tools.is_none() {
            command.allowed_tools = fields
                .get("allowed-tools")
                .or_else(|| fields.get("allowedTools"))
                .and_then(tools);
        }
        Ok(())
    }

    /// The subagent in `file`, named after the folders it is in, then the
    /// `name` in its front matter, or its file's name.
    fn agent(&mut self, file: &str, folders: &str) -> Result<(), Error> {
        if !self.taken.insert(file.to_string()) {
            return Ok(());
        }
        let bytes = self.bytes(file, skill::MAX_FRONT_MATTER)?;
        (self.parts.agents).push(Agent::read(file, folders, None, &bytes));
        Ok(())
    }

    /// Claude Code's hooks: those in `hooks/hooks.json`, and those in `value`,
    /// a manifest's `hooks`, which adds to them.
    fn claude_hooks(&mut self, value: Option<&Value>) -> Result<(), Error> {
        let at = |problem| invalid(CLAUDE_CODE, problem);
        if self.files.contains(HOOKS) {
            self.hooks_file(HOOKS, false)?;
        }
        if let Some(value) = value {
            let what = "a path, a hooks object, or a list of them";
            let values = match value {
                Value::Array(values) => values.as_slice(),
                value => std::slice::from_ref(value),
            };
            for value in values {
                match value {
                    Value::String(raw) => {
                        if let Some(file) = self.file(raw).map_err(at)? {
                            self.hooks_file(&file, false)?;
                        }
                    }
                    Value::Object(_) => {
                        let hooks = events(value).map_err(at)?;
                        self.parts.hooks.extend(hooks);
                    }
                    _ => return Err(at(Problem::Kind("hooks", what))),
                }
            }
        }
        Ok(())
    }

    /// Codex's hooks: `value` from its compatibility manifest, or, without
    /// one, `hooks/hooks.json`. Each is a path or an inline hooks file,
    /// alone or in a list of one kind.
    fn codex_hooks(&mut self, value: Option<&Value>) -> Result<(), Error> {
        let at = |problem| invalid(CODEX, problem);
        let what = "a path, a list of paths, a hooks object, or a list of hooks objects";
        let values = match value {
            Some(Value::Array(values)) => values.as_slice(),
            Some(value) => std::slice::from_ref(value),
            None => &[],
        };
        if values.is_empty() {
            if self.files.contains(HOOKS) {
                self.hooks_file(HOOKS, true)?;
            }
            return Ok(());
        }
        if values.iter().all(|value| value.as_str().is_some()) {
            for raw in values.iter().filter_map(Value::as_str) {
                if let Some(path) = self.file(raw).map_err(at)? {
                    self.hooks_file(&path, true)?;
                }
            }
        } else if values.iter().all(|value| value.as_object().is_some()) {
            for value in values {
                let hooks = wrapped(value, true).map_err(at)?;
                self.parts.hooks.extend(hooks);
            }
        } else {
            return Err(at(Problem::Kind("hooks", what)));
        }
        Ok(())
    }

    /// The hooks in a hooks file, read as Codex reads one when `codex` says
    /// so, unless the file was read before.
    fn hooks_file(&mut self, path: &str, codex: bool) -> Result<(), Error> {
        if !self.taken.insert(path.to_string()) {
            return Ok(());
        }
        let value = self.json(path)?;
        let hooks = wrapped(&value, codex).map_err(|problem| invalid(path, problem))?;
        self.parts.hooks.extend(hooks);
        Ok(())
    }

    /// Claude Code's `mcpServers` in `file`: a path to a file of servers,
    /// the servers inline, or a list of either.
    fn claude_servers(&mut self, value: &Value, file: &str) -> Result<(), Error> {
        let values = match value {
            Value::Array(values) => values.as_slice(),
            value => std::slice::from_ref(value),
        };
        let mcp = mcp::Format::ClaudeCode;
        for value in values {
            match value {
                Value::String(raw) => self.server_file(raw, file, mcp)?,
                Value::Object(servers) => self.inline_servers(servers, file, mcp)?,
                _ => {
                    let what = "a path, an object, or a list of them";
                    return Err(invalid(file, Problem::Kind("mcpServers", what)));
                }
            }
        }
        Ok(())
    }

    /// The servers in the file that `file` names as `raw`, written in
    /// `format`.
    fn server_file(&mut self, raw: &str, file: &str, format: mcp::Format) -> Result<(), Error> {
        let bundle = [".mcpb", ".dxt"].iter().any(|end| raw.ends_with(end));
        if bundle || raw.starts_with("https://") {
            return Err(invalid(file, Problem::Bundle(raw.to_string())));
        }
        match self.file(raw).map_err(|problem| invalid(file, problem))? {
            Some(path) => self.servers_file(&path, format),
            None => Ok(()),
        }
    }

    /// The servers in the file at `path`, unless it was read before.
    fn servers_file(&mut self, path: &str, format: mcp::Format) -> Result<(), Error> {
        if !self.taken.insert(path.to_string()) {
            return Ok(());
        }
        let bytes = self.bytes(path, mcp::MAX_FILE)?;
        let servers = mcp::read_file(format, path, &bytes).map_err(Error::Mcp)?;
        let from = |server| (server, path.to_string());
        self.parts.servers.extend(servers.into_iter().map(from));
        Ok(())
    }

    fn inline_servers(
        &mut self,
        servers: &[(String, Value)],
        file: &str,
        format: mcp::Format,
    ) -> Result<(), Error> {
        let servers = mcp::read_inline(format, file, servers).map_err(Error::Mcp)?;
        let from = |server| (server, file.to_string());
        self.parts.servers.extend(servers.into_iter().map(from));
        Ok(())
    }

    fn is_dir(&self, dir: &str) -> bool {
        below(&self.files, dir).next().is_some()
    }

    /// Each Markdown file in `agents/` and below it, after the folders between,
    /// joined by `:`.
    fn agent_files(&self) -> Vec<(String, String)> {
        below(&self.files, "agents")
            .filter(|path| path.ends_with(".md"))
            .map(|path| (parent(path).replace('/', ":"), join("agents", path)))
            .collect()
    }

    /// The file a manifest names as `raw`, which must be there, or `None`
    /// if a manifest named it before.
    fn file(&mut self, raw: &str) -> Result<Option<String>, Problem> {
        let path = path(raw, false)?;
        if !self.files.contains(path.as_str()) {
            return Err(Problem::NotFound(raw.to_string()));
        }
        Ok(self.named.insert(path.clone()).then_some(path))
    }

    /// The folder of skills a manifest names as `raw`, which must be there,
    /// or `None` if a manifest named it before. With `dot`, `.` is the
    /// plugin's root.
    fn dir(&mut self, raw: &str, dot: bool) -> Result<Option<String>, Problem> {
        let path = path(raw, dot)?;
        if self.named.contains(&path) {
            return Ok(None);
        }
        if !self.is_dir(&path) {
            return Err(Problem::NotFound(raw.to_string()));
        }
        Ok(self.named.insert(path.clone()).then_some(path))
    }

    /// The Markdown file a manifest names as `raw`, which must be there, or
    /// `None` if a manifest named it before.
    fn markdown(&mut self, raw: &str) -> Result<Option<String>, Problem> {
        let path = path(raw, false)?;
        if !self.files.contains(path.as_str()) || !path.ends_with(".md") {
            return match self.files.contains(path.as_str()) || self.is_dir(&path) {
                true => Err(Problem::NotMarkdown(raw.to_string())),
                false => Err(Problem::NotFound(raw.to_string())),
            };
        }
        Ok(self.named.insert(path.clone()).then_some(path))
    }

    /// The manifest that `ap` made, if it is the file at `path`.
    fn merged(&self, path: &str) -> Option<&'a Merged> {
        self.merged.filter(|merged| merged.file == path)
    }

    /// The first bytes of the file at `path`, as many as it has up to
    /// `max + 1`.
    fn bytes(&mut self, path: &str, max: usize) -> Result<Vec<u8>, Error> {
        let file = match self.merged(path) {
            Some(merged) => crate::bounded(&*merged.manifest, max),
            None => (self.open)(path).and_then(|file| crate::bounded(file, max)),
        };
        file.map_err(|error| Error::Read {
            path: path.to_string(),
            error,
        })
    }

    /// The JSON object in the file at `path`. A file that a publisher wrote
    /// has a limit, and [`Components::merge`] bounds the one that `ap` made.
    fn json(&mut self, path: &str) -> Result<Value, Error> {
        let made = self.merged(path).map(|merged| merged.manifest.len());
        let max = made.unwrap_or(mcp::MAX_FILE);
        let bytes = self.bytes(path, max)?;
        json::object(&bytes, max).map_err(|refusal| invalid(path, refusal.into()))
    }
}

impl Parts {
    /// The plugin, unless two of its components have one name. A skill and
    /// a command share names, because Claude Code runs both as
    /// `/<plugin>:<name>`. A subagent and an MCP server each have names of
    /// their own. One whose file is `unchecked` takes no name.
    fn finish(
        self,
        name: String,
        version: Option<String>,
        format: Format,
        unchecked: &dyn Fn(&str) -> bool,
    ) -> Result<Plugin, Error> {
        let skills = self.skills.iter().map(|skill| {
            let file = skill::skill_md(&skill.directory);
            (0, skill.name.as_str(), Kind::Skill, file)
        });
        let commands = (self.commands.iter())
            .map(|(command, file)| (0, command.name.as_str(), Kind::Command, file.clone()));
        let agents = (self.agents.iter())
            .map(|agent| (1, agent.name.as_str(), Kind::Agent, agent.file.clone()));
        let servers = (self.servers.iter())
            .map(|(server, file)| (2, server.name.as_str(), Kind::Server, file.clone()));
        let mut seen = BTreeMap::new();
        let parts = skills.chain(commands).chain(agents).chain(servers);
        for (space, name, kind, file) in parts.filter(|(.., file)| !unchecked(file)) {
            let origin = Origin { kind, file };
            if let Some(first) = seen.insert((space, name), origin.clone()) {
                return Err(Error::Twice {
                    name: name.to_string(),
                    first,
                    second: origin,
                });
            }
        }
        let plugin = Plugin {
            name,
            format,
            version,
            skills: self.skills,
            commands: self
                .commands
                .into_iter()
                .map(|(command, _)| command)
                .collect(),
            agents: self.agents,
            hooks: self.hooks,
            servers: self.servers.into_iter().map(|(server, _)| server).collect(),
            left_out: self.left_out,
            skill_folders: self.skill_folders,
            command_folders: self.command_folders,
        };
        Ok(plugin)
    }

    fn is_empty(&self) -> bool {
        self.skills.is_empty()
            && self.commands.is_empty()
            && self.agents.is_empty()
            && self.hooks.is_empty()
            && self.servers.is_empty()
            && self.left_out.is_empty()
    }
}

/// Whether a key's value declares something: it isn't null, empty text, an
/// empty list, or an empty object.
fn declares(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(members) => !members.is_empty(),
        _ => true,
    }
}

/// The onboarding skill a Codex compatibility manifest names.
fn onboarding(manifest: &Value) -> Option<&Value> {
    let openai = manifest.get("extensions")?.get("com.openai")?;
    openai.get("onboardingSkill")
}

/// A manifest's `$schema`, if it is text.
fn schema(manifest: &Value) -> Option<&str> {
    manifest.get("$schema").and_then(Value::as_str)
}

/// A manifest's `version`, if it is text.
fn version(manifest: &Value) -> Option<String> {
    manifest
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn invalid(path: &str, problem: Problem) -> Error {
    Error::Invalid {
        path: path.to_string(),
        problem,
    }
}

/// Refuses a value with a key twice in any one object, however deep.
fn once(value: &Value) -> Result<(), Problem> {
    match value.repeated() {
        Some(key) => Err(Problem::Repeated(key)),
        None => Ok(()),
    }
}

/// The value of `key`, which must be text if it is there.
fn text<'v>(value: &'v Value, key: &'static str) -> Result<Option<&'v str>, Problem> {
    match value.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(Problem::Kind(key, "text")),
    }
}

/// A path, or a list of them.
fn paths<'v>(
    value: &'v Value,
    key: &'static str,
    what: &'static str,
) -> Result<Vec<&'v str>, Problem> {
    let wrong = Problem::Kind(key, what);
    match value {
        Value::String(path) => Ok(vec![path]),
        Value::Array(values) => (values.iter())
            .map(Value::as_str)
            .collect::<Option<_>>()
            .ok_or(wrong),
        _ => Err(wrong),
    }
}

/// The path that a manifest names as `raw`, relative to the plugin's root.
/// Each format's paths start with `./`, and `.` is the root itself where
/// `dot` allows it, and nowhere else. A path with `..` in it is refused, as Claude Code's
/// validator refuses one, so no path leaves the plugin.
pub(crate) fn path(raw: &str, dot: bool) -> Result<String, Problem> {
    let wrong = || Problem::Path(raw.to_string());
    let rest = match raw.strip_prefix("./") {
        Some(rest) => rest,
        None if dot && raw == "." => "",
        None => return Err(wrong()),
    };
    let mut parts = Vec::new();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(wrong()),
            part => parts.push(part),
        }
    }
    if parts.is_empty() && !dot {
        return Err(wrong());
    }
    Ok(parts.join("/"))
}

/// The paths in `files` that are in `dir` and below it, relative to `dir`. The
/// root's is empty.
fn below<'f, 'a>(
    files: &'f BTreeSet<&'a str>,
    dir: &str,
) -> impl Iterator<Item = &'a str> + use<'f, 'a> {
    let prefix = prefix(dir);
    from(files, &prefix).map_while(move |path| path.strip_prefix(&prefix))
}

/// What each path in `dir` and below it starts with.
fn prefix(dir: &str) -> String {
    match dir {
        "" => String::new(),
        dir => format!("{dir}/"),
    }
}

/// The paths in `files` from `first` on.
fn from<'f, 'a>(
    files: &'f BTreeSet<&'a str>,
    first: &str,
) -> impl Iterator<Item = &'a str> + use<'f, 'a> {
    let range = (Bound::Included(first), Bound::Unbounded);
    files.range::<str, _>(range).copied()
}

pub(crate) fn join(dir: &str, path: &str) -> String {
    match (dir, path) {
        ("", path) => path.to_string(),
        (dir, "") => dir.to_string(),
        (dir, path) => format!("{dir}/{path}"),
    }
}

/// A file's name, without `.md`.
fn stem(file: &str) -> &str {
    let name = last(file);
    name.strip_suffix(".md").unwrap_or(name)
}

/// Whether a file named `name` makes its folder, in a folder of commands, one
/// command itself.
pub fn is_skill_md(name: &str) -> bool {
    (name.strip_suffix(".md")).is_some_and(|stem| stem.eq_ignore_ascii_case("SKILL"))
}

/// Whether Antigravity 1.5.30 follows the rule whose file starts with `bytes`:
/// its front matter, which whitespace can come before, sets `trigger`. So does a
/// merge key, which can bring one, and front matter longer than a reader looks
/// at, which can have one.
pub fn has_trigger(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    let (fields, body) = skill::fields(text.as_bytes());
    let unread = body == 0 && (text.is_empty() || text.starts_with("---"));
    (unread && bytes.len() > skill::MAX_FRONT_MATTER)
        || ["trigger", "<<"]
            .iter()
            .any(|key| fields.contains_key(*key))
}

/// The last part of `path`.
fn last(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, last)| last)
}

/// The folder that `path` is in, which is empty at the root.
fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// The hooks in a hooks file, whose events are under its `hooks` key.
/// Claude Code requires that key, and reads no other. Codex reads one
/// without it as having no hooks, and refuses any key but it and
/// `description`.
fn wrapped(value: &Value, codex: bool) -> Result<Vec<Hook>, Problem> {
    once(value)?;
    if codex {
        let members = value.as_object().unwrap_or_default();
        if let Some((key, _)) =
            (members.iter()).find(|(key, _)| key != "hooks" && key != "description")
        {
            return Err(Problem::Unknown(key.clone()));
        }
        text(value, "description")?;
    }
    match value.get("hooks") {
        Some(events_) => events(events_),
        None if codex => Ok(Vec::new()),
        None => Err(Problem::Missing("hooks")),
    }
}

/// The hooks in Antigravity's `hooks.json`: an object of named hooks, each
/// an object of events, and `enabled`, which turns the hook off when it is
/// false. A flat list of handlers is one group, with no matcher.
fn antigravity_hooks(value: &Value) -> Result<Vec<Hook>, Problem> {
    once(value)?;
    let mut hooks = Vec::new();
    for (name, events) in value.as_object().unwrap_or_default() {
        let events = (events.as_object()).ok_or_else(|| Problem::Hook(name.clone()))?;
        match events.iter().find(|(key, _)| key == "enabled") {
            Some((_, Value::Bool(false))) => continue,
            Some((_, Value::Bool(true))) | None => {}
            Some(_) => return Err(Problem::Kind("enabled", "true or false")),
        }
        for (event, list) in events.iter().filter(|(key, _)| key != "enabled") {
            let list = (list.as_array())
                .filter(|list| list.iter().all(|item| item.as_object().is_some()))
                .ok_or_else(|| Problem::Event(event.clone()))?;
            let groups = match ANTIGRAVITY_GROUPED.contains(&event.as_str()) {
                true => list.to_vec(),
                false => {
                    let handlers = Value::Array(list.to_vec());
                    vec![Value::Object(vec![("hooks".to_string(), handlers)])]
                }
            };
            hooks.extend(groups.into_iter().map(|group| Hook {
                event: event.clone(),
                group,
            }));
        }
    }
    Ok(hooks)
}

/// The hooks in an object of events, each with a list of groups.
fn events(value: &Value) -> Result<Vec<Hook>, Problem> {
    let events = value
        .as_object()
        .ok_or(Problem::Kind("hooks", "an object of events"))?;
    let mut hooks = Vec::new();
    for (event, groups) in events {
        let groups = (groups.as_array())
            .filter(|groups| groups.iter().all(|group| group.as_object().is_some()))
            .ok_or_else(|| Problem::Event(event.clone()))?;
        hooks.extend(groups.iter().map(|group| Hook {
            event: event.clone(),
            group: group.clone(),
        }));
    }
    Ok(hooks)
}

/// A name Claude Code takes: not empty, with no whitespace, `@`, `:`, path
/// separator, control character, or character that changes the direction
/// of text.
pub fn claude_name(name: &str) -> bool {
    !name.is_empty()
        && !name.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '@' | ':' | '/' | '\\')
                || agentfile::changes_direction(c)
        })
}

/// A name Antigravity takes, which can be the name of the folder it keeps
/// the plugin in: not empty, `.`, or `..`, of no more than 255 bytes, with no
/// path separator, control character, or character that changes the
/// direction of text.
pub fn antigravity_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name.len() <= 255
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\') || agentfile::changes_direction(c))
}

/// A name Codex takes in `.codex-plugin/plugin.json`: one Claude Code takes,
/// of no more than 64 characters.
fn codex_name(name: &str) -> bool {
    claude_name(name) && name.chars().count() <= MAX_NAME
}

/// A name Agent Plugins takes: 1 to 64 of `a-z`, `0-9`, `-`, and `.`,
/// starting and ending with a letter or digit, with no `--` or `..`.
pub fn agent_plugins_name(name: &str) -> bool {
    let edge =
        |byte: Option<&u8>| byte.is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let bytes = name.as_bytes();
    (1..=MAX_NAME).contains(&bytes.len())
        && (bytes.iter()).all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.".contains(b))
        && edge(bytes.first())
        && edge(bytes.last())
        && !name.contains("--")
        && !name.contains("..")
}

impl From<json::Refusal> for Problem {
    fn from(refusal: json::Refusal) -> Problem {
        match refusal {
            json::Refusal::TooLong => Problem::TooLong,
            json::Refusal::NotJson => Problem::NotJson,
            json::Refusal::NotObject => Problem::NotObject,
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::Skill => "skill",
            Kind::Command => "command",
            Kind::Agent => "subagent",
            Kind::Server => "MCP server",
        })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Empty => write!(
                f,
                "the source has no plugin manifest, and nothing in Claude Code's default \
                 locations"
            ),
            Error::Directory(name) => write!(
                f,
                "the plugin is named after its directory, but {name:?} isn't a name a plugin \
                 may have"
            ),
            Error::Read { path, error } => write!(f, "couldn't read {path}: {error}"),
            Error::Invalid { path, problem } => write!(f, "{path}: {problem}"),
            Error::Skill(error) => write!(f, "{error}"),
            Error::Mcp(error) => write!(f, "{error}"),
            Error::Twice {
                name,
                first,
                second,
            } => write!(
                f,
                "two components are named `{name}`: the {} in {}, and the {} in {}",
                first.kind, first.file, second.kind, second.file
            ),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let max = mcp::MAX_FILE;
        match self {
            Problem::TooLong => write!(f, "it is longer than {max} bytes"),
            Problem::NotJson => write!(f, "it isn't JSON"),
            Problem::NotObject => write!(f, "it isn't an object"),
            Problem::Repeated(key) => write!(f, "`{key}` appears twice"),
            Problem::Missing(key) => write!(f, "it has no `{key}`"),
            Problem::Kind(key, what) => write!(f, "`{key}` must be {what}"),
            Problem::Schema(None) => write!(
                f,
                "it has no `$schema`, so it is neither `{SCHEMA}` nor `{ANTIGRAVITY_SCHEMA}`, \
                 and the plugin has no other manifest"
            ),
            Problem::Schema(Some(schema)) => write!(
                f,
                "its `$schema` is `{schema}`, which is neither `{SCHEMA}` nor \
                 `{ANTIGRAVITY_SCHEMA}`, and the plugin has no other manifest"
            ),
            Problem::Name(name) => {
                write!(
                    f,
                    "`name` is {name:?}, which isn't a name its format allows"
                )
            }
            Problem::Path(path) => {
                write!(f, "`{path}` must start with `./`, and have no `..` in it")
            }
            Problem::NotFound(path) => write!(f, "`{path}` names nothing in the plugin"),
            Problem::NotMarkdown(path) => write!(f, "`{path}` isn't a Markdown file"),
            Problem::Bundle(path) => {
                write!(
                    f,
                    "`{path}` is an MCP bundle, which only Claude Code unpacks"
                )
            }
            Problem::Unknown(key) => write!(f, "`{key}` isn't a key the format defines"),
            Problem::Event(event) => {
                write!(f, "the hooks on `{event}` must be a list of objects")
            }
            Problem::Hook(name) => write!(f, "the hook `{name}` must be an object of events"),
            Problem::Command(name) => write!(
                f,
                "the command `{name}` must be an object that sets one of `source` and `content`"
            ),
            Problem::Strict(name) => write!(
                f,
                "both set components of `{name}`, which the entry's `strict` doesn't allow"
            ),
            Problem::Folders => write!(
                f,
                "the plugin keeps subagents in folders of `agents/`, so the entry can't add any"
            ),
            Problem::Listed(key) => write!(
                f,
                "the paths of the `{key}` files in the plugin's folders are longer than {max} \
                 bytes in all, so the entry can't add any"
            ),
        }
    }
}
