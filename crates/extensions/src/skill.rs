//! Finds the Agent Skills in a tree, and reads each one's `SKILL.md`, as
//! SPEC.md's `SKILL` and the Agent Skills specification say.
//!
//! The specification is <https://agentskills.io/specification>, as read on
//! 2026-11-28. It has no version number. Its reference validator, skills-ref,
//! was read at commit f130f348f502d9804278a617f86929846896d2e9.
//!
//! Every byte comes from a stranger, so the reader looks at no more than
//! [`MAX_FRONT_MATTER`] bytes of each `SKILL.md`, and never at its body.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;

use agentfile::Harness;
use yaml_rust2::parser::{Event, Parser};
use yaml_rust2::scanner::TScalarStyle;

/// The most bytes of a `SKILL.md` that its front matter may take, with both
/// of its `---` lines. A reader needs no more of the file than this.
pub const MAX_FRONT_MATTER: usize = 64 * 1024;

/// The file that makes a directory a skill.
const SKILL_MD: &str = "SKILL.md";

/// How many folders below a skills directory Codex looks for a `SKILL.md`.
/// Codex 0.171.0 walks each skills directory that deep, skips hidden
/// folders, and finds one in the deepest, as `MAX_SCAN_DEPTH` and
/// `discover_skills` in `codex-rs/ext/skills/src/loader/` say at
/// `rust-v0.171.0`.
pub(crate) const CODEX_DEPTH: usize = 6;

/// The most characters each value may have, by the specification.
const MAX_NAME: usize = 64;
const MAX_DESCRIPTION: usize = 1024;
const MAX_COMPATIBILITY: usize = 500;

/// The most characters a name may have for Claude Code 2.1.323 to load what
/// has it, with the plugin's name and the colon before a skill's own.
const MAX_CLAUDE_NAME: usize = 256;

/// One skill, with the front matter keys that the specification defines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    /// The directory that holds it, relative to the tree's root, with `/`
    /// between its parts. The root itself is empty.
    pub directory: String,
    pub name: String,
    pub description: String,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub metadata: BTreeMap<String, String>,
    /// The specification's experimental `allowed-tools`, as written.
    pub allowed_tools: Option<String>,
    /// The name of each field that its front matter gives a value, a harness's
    /// own included.
    pub fields: Vec<String>,
    /// How it breaks the specification, when it is for Claude Code, which
    /// loads it all the same. Then the rest is what Claude Code reads,
    /// with an empty `description` when it has none, and no `metadata`.
    pub fault: Option<Problem>,
}

impl Skill {
    /// The skill in `directory` of which only its `name` is known.
    fn named(directory: &str, name: String) -> Skill {
        Skill {
            directory: directory.to_string(),
            name,
            description: String::new(),
            license: None,
            compatibility: None,
            metadata: BTreeMap::new(),
            allowed_tools: None,
            fields: Vec::new(),
            fault: None,
        }
    }

    /// The tools that `allowed-tools` allows, split at commas or whitespace
    /// outside parentheses, or empty when absent or `*`.
    pub fn allowed_tools(&self) -> Vec<String> {
        let Some(raw) = &self.allowed_tools else {
            return Vec::new();
        };
        let tools = split_tools(raw);
        if tools.iter().any(|tool| tool == "*") {
            Vec::new()
        } else {
            tools
        }
    }
}

/// Splits a tool list such as `Bash(git:*), Read mcp__github__create_issue` at
/// commas or whitespace outside parentheses.
pub fn split_tools(text: &str) -> Vec<String> {
    let mut tools = Vec::new();
    let mut depth = 0usize;
    let mut start = None;
    for (at, c) in text.char_indices() {
        match c {
            '(' => {
                start.get_or_insert(at);
                depth += 1;
            }
            ')' => {
                start.get_or_insert(at);
                depth = depth.saturating_sub(1);
            }
            c if depth == 0 && (c == ',' || c.is_whitespace()) => {
                if let Some(from) = start.take() {
                    tools.push(text[from..at].to_string());
                }
            }
            _ => {
                start.get_or_insert(at);
            }
        }
    }
    if let Some(from) = start {
        tools.push(text[from..].to_string());
    }
    tools
}

#[derive(Debug)]
pub enum Error {
    /// No directory in the tree holds a `SKILL.md`.
    NoSkills,
    /// A name was asked for, and no skill has it.
    NoSkill(String),
    /// A `SKILL.md` couldn't be read.
    Read { path: String, error: io::Error },
    /// A `SKILL.md` breaks the specification.
    Invalid { path: String, problem: Problem },
}

/// What is wrong with a `SKILL.md`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// Its first line isn't `---`.
    NoFrontMatter,
    /// No `---` line ends its front matter.
    Unclosed,
    /// Its front matter is longer than [`MAX_FRONT_MATTER`].
    TooLong,
    NotUtf8,
    /// The YAML parser's message.
    Yaml(String),
    /// The front matter isn't one YAML mapping.
    NotMapping,
    Missing(&'static str),
    /// A key appears twice, at the top level or, after `metadata.`, in
    /// `metadata`.
    Repeated(String),
    /// A key that the specification defines has a value that isn't a
    /// scalar.
    NotText(&'static str),
    /// `metadata` isn't a mapping from scalars to scalars.
    Metadata,
    /// A top-level key that YAML readers resolve in different ways: an
    /// alias, the merge key `<<`, or a key with a tag, which can make any
    /// key a merge key. Each could give a key that the specification
    /// defines a value this reader never sees.
    Key(&'static str),
    /// `name` breaks the specification's rules for one.
    Name(String),
    /// `name` isn't the name of the skill's directory.
    Directory {
        name: String,
        directory: String,
    },
    /// A value is empty, or longer than `max` characters.
    Length {
        key: &'static str,
        max: usize,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoSkills => write!(f, "no directory holds a `{SKILL_MD}`"),
            Error::NoSkill(name) => write!(f, "no skill is named `{name}`"),
            Error::Read { path, error } => write!(f, "couldn't read {path}: {error}"),
            Error::Invalid { path, problem } => write!(f, "{path}: {problem}"),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::NoFrontMatter => write!(
                f,
                "has no front matter, which starts on its first line with `---`"
            ),
            Problem::Unclosed => write!(f, "its front matter has no closing `---` line"),
            Problem::TooLong => write!(
                f,
                "its front matter is longer than {MAX_FRONT_MATTER} bytes"
            ),
            Problem::NotUtf8 => write!(f, "its front matter isn't UTF-8"),
            Problem::Yaml(message) => write!(f, "its front matter isn't valid YAML: {message}"),
            Problem::NotMapping => write!(f, "its front matter isn't one YAML mapping"),
            Problem::Missing(key) => write!(f, "its front matter has no `{key}`"),
            Problem::Repeated(key) => write!(f, "`{key}` appears twice"),
            Problem::NotText(key) => write!(f, "`{key}` isn't text"),
            Problem::Metadata => write!(f, "`metadata` isn't a mapping from text to text"),
            Problem::Key(what) => write!(
                f,
                "its front matter has {what}, which YAML readers read in different ways"
            ),
            Problem::Name(name) => write!(
                f,
                "`name` is `{name}`, but a name is 1 to {MAX_NAME} of the letters a to z, \
                 digits, and single hyphens, with no hyphen at either end"
            ),
            Problem::Directory { name, directory } => write!(
                f,
                "`name` is `{name}`, but the skill's directory is `{directory}`"
            ),
            Problem::Length { key, max } => write!(f, "`{key}` must be 1 to {max} characters"),
        }
    }
}

/// The skills in a tree whose root is named `root`, and whose files are
/// `paths`, relative to the root, with `/` between their parts. When the
/// root holds a `SKILL.md`, that is the one skill. Otherwise each directory
/// with a `SKILL.md` is one, except a directory inside another skill, which
/// belongs to that skill. Skills come in the order of their directories.
///
/// With `names`, only the skills with those names are read, and a name that
/// no skill has is an error. Each skill's name is its directory's, so a
/// skill that isn't asked for is never read. `open` opens a file, and no
/// more than `MAX_FRONT_MATTER + 1` bytes of it are read, so a cut line is
/// never taken for the closing `---`.
pub fn find<'a, R: io::Read>(
    root: &str,
    paths: impl IntoIterator<Item = &'a str>,
    names: &[&str],
    open: impl FnMut(&str) -> io::Result<R>,
) -> Result<Vec<Skill>, Error> {
    find_with(root, paths, names, open, parse)
}

/// As [`find`], for skills that `harness` gets from a `SKILL`, or from the
/// plugin named `plugin`. For Claude Code, one that breaks the specification
/// is read as [`as_claude`] says. `unchecked` says whether the `SKILL.md` at a
/// path is too long for the caller to check. A skill with such a file has only
/// a name, which is its directory's when the harness gives it none, and nothing
/// that its front matter holds is an error.
pub fn find_for<'a, R: io::Read>(
    harness: Harness,
    plugin: Option<&str>,
    root: &str,
    paths: impl IntoIterator<Item = &'a str>,
    names: &[&str],
    open: impl FnMut(&str) -> io::Result<R>,
    unchecked: &dyn Fn(&str) -> bool,
) -> Result<Vec<Skill>, Error> {
    find_with(root, paths, names, open, |directory, name, bytes| {
        let skill = parse(directory, name, bytes).or_else(|fault| match harness {
            Harness::Claude => as_claude(plugin, directory, name, bytes, fault),
            Harness::Codex | Harness::Antigravity | Harness::OpenCode => Err(fault),
        });
        match unchecked(&skill_md(directory)) {
            true => {
                let name = skill.map_or_else(|_| name.to_string(), |skill| skill.name);
                Ok(Skill::named(directory, name))
            }
            false => skill,
        }
    })
}

/// As [`find`], with each skill read by `parse`, from its directory, the name
/// of that directory, and the first bytes of its `SKILL.md`.
fn find_with<'a, R: io::Read>(
    root: &str,
    paths: impl IntoIterator<Item = &'a str>,
    names: &[&str],
    mut open: impl FnMut(&str) -> io::Result<R>,
    parse: impl Fn(&str, &str, &[u8]) -> Result<Skill, Problem>,
) -> Result<Vec<Skill>, Error> {
    let directories: BTreeSet<&str> = paths.into_iter().filter_map(holder).collect();
    let skills: Vec<&str> = match directories.contains("") {
        true => vec![""],
        false => directories
            .iter()
            .copied()
            .filter(|directory| {
                !ancestors(directory).any(|ancestor| directories.contains(ancestor))
            })
            .collect(),
    };
    if skills.is_empty() {
        return Err(Error::NoSkills);
    }
    let named = |directory: &str| match directory.rsplit_once('/') {
        Some((_, last)) => last.to_string(),
        None if directory.is_empty() => root.to_string(),
        None => directory.to_string(),
    };
    if let Some(missing) = names
        .iter()
        .find(|name| !skills.iter().any(|directory| named(directory) == **name))
    {
        return Err(Error::NoSkill(missing.to_string()));
    }
    skills
        .into_iter()
        .filter(|directory| names.is_empty() || names.contains(&named(directory).as_str()))
        .map(|directory| {
            let path = skill_md(directory);
            let bytes = match open(&path).and_then(|file| crate::bounded(file, MAX_FRONT_MATTER)) {
                Ok(bytes) => bytes,
                Err(error) => return Err(Error::Read { path, error }),
            };
            match parse(directory, &named(directory), &bytes) {
                Ok(skill) => Ok(skill),
                Err(problem) => Err(Error::Invalid { path, problem }),
            }
        })
        .collect()
}

/// The skills that Codex lists when it reads the directory `dir`, which is
/// `level` folders below a skills directory, in a tree whose root is named
/// `root` and whose files are `paths`, relative to the root. Each
/// `SKILL.md` in a directory that [`codex_lists`] says is read as a skill
/// of its own, even one inside another, as [`find_for`] reads one, with
/// `unchecked`. Skills come in the order of `paths`.
pub fn codex_find<'a, R: io::Read>(
    root: &str,
    paths: impl IntoIterator<Item = &'a str>,
    dir: &str,
    level: usize,
    mut open: impl FnMut(&str) -> io::Result<R>,
    unchecked: &dyn Fn(&str) -> bool,
) -> Result<Vec<Skill>, Error> {
    codex_each(paths, dir, level, |path| {
        find_for(
            Harness::Codex,
            None,
            root,
            [path],
            &[],
            &mut open,
            unchecked,
        )
    })
}

/// What `find` gives for each path that [`codex_find`] reads.
pub(crate) fn codex_each<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    dir: &str,
    level: usize,
    mut find: impl FnMut(&'a str) -> Result<Vec<Skill>, Error>,
) -> Result<Vec<Skill>, Error> {
    let mut skills = Vec::new();
    for path in paths {
        if holder(path).is_some_and(|directory| codex_lists(directory, dir, level)) {
            skills.extend(find(path)?);
        }
    }
    Ok(skills)
}

/// Whether Codex lists the skill in the directory `inner` when it reads the
/// directory `dir`, which is `level` folders below a skills directory:
/// `inner` is `dir` or inside it, in no hidden folder below `dir`, and no
/// more than `CODEX_DEPTH`, 6, folders below the skills directory. Both are
/// relative to one tree, whose root is empty.
pub fn codex_lists(inner: &str, dir: &str, level: usize) -> bool {
    let below = match inner.strip_prefix(dir) {
        Some(rest) if dir.is_empty() || rest.is_empty() => Some(rest),
        rest => rest.and_then(|rest| rest.strip_prefix('/')),
    };
    below.is_some_and(|below| {
        let mut folders = below.split('/').filter(|folder| !folder.is_empty());
        level + folders.clone().count() <= CODEX_DEPTH
            && !folders.any(|folder| folder.starts_with('.'))
    })
}

/// The directory that holds the `SKILL.md` at `path`, if it is one.
pub fn holder(path: &str) -> Option<&str> {
    match path.strip_suffix(SKILL_MD)? {
        "" => Some(""),
        parent => parent.strip_suffix('/'),
    }
}

/// The path of the `SKILL.md` of the skill in `directory`, which is
/// relative to the tree's root, as [`Skill::directory`] is.
pub fn skill_md(directory: &str) -> String {
    match directory {
        "" => SKILL_MD.to_string(),
        directory => format!("{directory}/{SKILL_MD}"),
    }
}

/// The directories that hold `directory`, but not the root.
pub(crate) fn ancestors(directory: &str) -> impl Iterator<Item = &str> {
    directory
        .char_indices()
        .filter(|(_, c)| *c == '/')
        .map(|(at, _)| &directory[..at])
}

/// Reads the `SKILL.md` of the skill in `directory`, whose last part is
/// `name`, from its first bytes.
fn parse(directory: &str, name: &str, bytes: &[u8]) -> Result<Skill, Problem> {
    let (yaml, _) = front_matter(bytes)?;
    let yaml = std::str::from_utf8(yaml).map_err(|_| Problem::NotUtf8)?;
    let keys = Keys::read(yaml)?;
    let skill = Skill {
        directory: directory.to_string(),
        name: keys.name.ok_or(Problem::Missing("name"))?,
        description: keys.description.ok_or(Problem::Missing("description"))?,
        license: keys.license,
        compatibility: keys.compatibility,
        metadata: keys.metadata,
        allowed_tools: keys.allowed_tools,
        fields: given(&fields(bytes).0),
        fault: None,
    };
    if !valid_name(&skill.name) {
        return Err(Problem::Name(skill.name));
    }
    if skill.name != name {
        return Err(Problem::Directory {
            name: skill.name,
            directory: name.to_string(),
        });
    }
    within("description", Some(&skill.description), MAX_DESCRIPTION)?;
    within(
        "compatibility",
        skill.compatibility.as_deref(),
        MAX_COMPATIBILITY,
    )?;
    Ok(skill)
}

/// Reads the `SKILL.md` of a skill that has `fault` as Claude Code 2.1.323
/// does, from the skill's `directory`, whose last part is `folder`, and the
/// file's first bytes. It loads one whatever its front matter holds, unless
/// it has no name for it. Without a `plugin`, its name is `folder`, and
/// [`claude_takes`] says whether it loads it.
fn as_claude(
    plugin: Option<&str>,
    directory: &str,
    folder: &str,
    bytes: &[u8],
    fault: Problem,
) -> Result<Skill, Problem> {
    let (fields, _) = fields(bytes);
    let text = |key| filled(&fields, key).map(str::to_string);
    let name = match plugin {
        Some(plugin) => claude_plugin_name(plugin, directory, folder, &fields),
        None => claude_takes(folder).then(|| folder.to_string()),
    };
    let Some(name) = name else {
        return Err(fault);
    };
    Ok(Skill {
        directory: directory.to_string(),
        name,
        description: text("description").unwrap_or_default(),
        license: text("license"),
        compatibility: text("compatibility"),
        metadata: BTreeMap::new(),
        allowed_tools: match fields.get("allowed-tools") {
            Some(Field::List(tools)) => Some(tools.join(",")),
            _ => text("allowed-tools"),
        },
        fields: given(&fields),
        fault: Some(fault),
    })
}

/// Whether Claude Code 2.1.323 keeps the skill name `name` for the skills it
/// downloads from claude.ai, so it skips a skill you author with it, as
/// <https://code.claude.com/docs/en/skills> says.
pub fn claude_keeps(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.trim_end_matches(['.', ' ']) == "synced"
        || lower.split(':').next() == Some("anthropic-skills")
}

/// Whether Claude Code 2.1.323 loads a skill from the folder `name` in its
/// skills directory. It takes no name that it [keeps](claude_keeps), and none
/// with a character that you can't see but a space, with a space at either
/// end, or with two in a row.
fn claude_takes(name: &str) -> bool {
    !claude_keeps(name)
        && name.split(' ').all(|part| !part.is_empty())
        && agentfile::printable(name) == name
}

/// The name that Claude Code 2.1.323 gives a skill of `plugin` with `fields`,
/// after the plugin's: after `folder`, or, when it looks for skills in the
/// skill's own folder, after its `name`, without the plugin's name before it.
/// It loads none whose shown name is longer than [`MAX_CLAUDE_NAME`].
fn claude_plugin_name(
    plugin: &str,
    directory: &str,
    folder: &str,
    fields: &BTreeMap<String, Field>,
) -> Option<String> {
    let prefix = format!("{plugin}:");
    let own = (filled(fields, "name").filter(|_| directory.is_empty()))
        .map(str::trim)
        .map(|name| name.strip_prefix(&prefix).unwrap_or(name))
        .filter(|name| !name.is_empty());
    // JavaScript counts and replaces UTF-16 code units.
    let name: String = (own.unwrap_or(folder).encode_utf16())
        .map(|unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-') => byte.into(),
            _ => '-',
        })
        .collect();
    (prefix.encode_utf16().count() + name.len() <= MAX_CLAUDE_NAME).then_some(name)
}

/// The `name` in the front matter at the start of `bytes`, if it has front
/// matter that this reader takes, and a `name` in it. An Antigravity
/// subagent's file starts with front matter of the same form.
pub(crate) fn front_matter_name(bytes: &[u8]) -> Option<String> {
    keys(bytes)?.name
}

/// The keys in the front matter at the start of `bytes`, if it has front
/// matter that this reader takes.
fn keys(bytes: &[u8]) -> Option<Keys> {
    let yaml = std::str::from_utf8(front_matter(bytes).ok()?.0).ok()?;
    Keys::read(yaml).ok()
}

/// The `description` in the front matter at the start of `bytes`, if it has
/// one that isn't blank. Front matter that breaks the specification is read as
/// [`fields`] says.
pub fn description(bytes: &[u8]) -> Option<String> {
    match keys(bytes) {
        Some(keys) => keys.description.filter(|text| !text.trim().is_empty()),
        None => filled(&fields(bytes).0, "description").map(str::to_string),
    }
}

/// What a key in the front matter of a Claude Code component's file holds.
pub(crate) enum Field {
    Text(String),
    /// The texts in a list.
    List(Vec<String>),
    /// No value.
    Empty,
    /// A mapping or an alias.
    Other,
}

/// The name of each of `fields` with a value.
pub(crate) fn given(fields: &BTreeMap<String, Field>) -> Vec<String> {
    (fields.iter())
        .filter(|(_, field)| !matches!(field, Field::Empty))
        .map(|(key, _)| key.clone())
        .collect()
}

/// The text that front matter gives `key`, if it isn't blank.
pub(crate) fn filled<'f>(fields: &'f BTreeMap<String, Field>, key: &str) -> Option<&'f str> {
    match fields.get(key) {
        Some(Field::Text(text)) if !text.trim().is_empty() => Some(text),
        _ => None,
    }
}

/// Each key in the front matter at the start of `bytes`, the file of a Claude
/// Code skill, subagent, or command, and where the file's body starts. It reads
/// what Claude Code 2.1.323 does: a byte order mark before the front matter is
/// skipped, the last of two values of one key counts, and front matter that
/// isn't YAML is read again as [`quoted`] writes it, and has no keys if that
/// isn't YAML either. YAML takes a tab between a key and its value, and the
/// parser here doesn't, so a space replaces it.
pub(crate) fn fields(bytes: &[u8]) -> (BTreeMap<String, Field>, usize) {
    let (yaml, body) = parts(bytes);
    let yaml = String::from_utf8_lossy(yaml).replace(":\t", ": ");
    let fields = read_fields(&yaml).or_else(|_| read_fields(&quoted(&yaml)));
    (fields.unwrap_or_default(), body)
}

/// The front matter at the start of `bytes`, after a byte order mark, or
/// nothing when it has none, and where the body starts.
fn parts(bytes: &[u8]) -> (&[u8], usize) {
    let mark = "\u{feff}".as_bytes();
    let start = match bytes.starts_with(mark) {
        true => mark.len(),
        false => 0,
    };
    match front_matter(&bytes[start..]) {
        Ok((yaml, body)) => (yaml, start + body),
        Err(_) => (&[], start),
    }
}

fn read_fields(yaml: &str) -> Result<BTreeMap<String, Field>, Problem> {
    let mut events = Events::mapping(yaml)?;
    let mut fields = BTreeMap::new();
    loop {
        let key = match events.next()? {
            Event::MappingEnd => break,
            Event::Scalar(key, ..) => key,
            other => {
                events.skip(other)?;
                events.value()?;
                continue;
            }
        };
        let field = match events.next()? {
            Event::Scalar(text, TScalarStyle::Plain, ..)
                if matches!(&*text, "" | "~" | "null" | "Null" | "NULL") =>
            {
                Field::Empty
            }
            Event::Scalar(text, ..) => Field::Text(text),
            Event::SequenceStart(..) => Field::List(events.texts()?),
            other => {
                events.skip(other)?;
                Field::Other
            }
        };
        fields.insert(key, field);
    }
    events.end()?;
    Ok(fields)
}

/// `yaml`, with quotes around each value on a key's own line that YAML may
/// read as something other than text, such as `Use this: now`, and two spaces
/// for each tab at the start of a line, as Claude Code writes them. A value in
/// quotes and a list stay as they are.
fn quoted(yaml: &str) -> String {
    let odd = |line: &str| {
        let (key, value) = line.split_once(':')?;
        let word = |byte| matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'-');
        if key.is_empty() || !key.bytes().all(word) || !value.starts_with(' ') {
            return None;
        }
        let value = value.trim();
        let within = |open, close| value.starts_with(open) && value.ends_with(close);
        let list = || {
            within('[', ']')
                && read_fields(line).is_ok_and(|read| matches!(read.get(key), Some(Field::List(_))))
        };
        let odd = value.contains(|c| "{}[]*&#!|>%@`".contains(c)) || value.contains(": ");
        (odd && !within('"', '"') && !within('\'', '\'') && !list())
            .then(|| format!("{key}: {}", crate::json::string(value)))
    };
    (yaml.lines())
        .map(|line| {
            let rest = line.trim_start_matches('\t');
            let indent = "  ".repeat(line.len() - rest.len());
            indent + &odd(line).unwrap_or_else(|| rest.to_string()) + "\n"
        })
        .collect()
}

/// Where the body of the `SKILL.md` whose first bytes are `bytes` starts:
/// the byte after the `---` line that ends its front matter, or after a byte
/// order mark when it has no front matter, as [`fields`] reads it.
pub fn body(bytes: &[u8]) -> usize {
    parts(bytes).1
}

/// The YAML between a first line of `---` and the next line of `---`, and
/// the byte after that line. A fence line may end in spaces or tabs, and a
/// line may end in `\r\n`.
fn front_matter(bytes: &[u8]) -> Result<(&[u8], usize), Problem> {
    let scanned = &bytes[..bytes.len().min(MAX_FRONT_MATTER)];
    let mut lines = scanned.split_inclusive(|byte| *byte == b'\n');
    let first = lines.next().ok_or(Problem::NoFrontMatter)?;
    if !is_fence(first) {
        return Err(Problem::NoFrontMatter);
    }
    let start = first.len();
    let mut end = start;
    for line in lines {
        // A last line cut off by the bound may not be the whole line.
        let whole = line.ends_with(b"\n") || scanned.len() == bytes.len();
        if whole && is_fence(line) {
            return Ok((&scanned[start..end], end + line.len()));
        }
        end += line.len();
    }
    match scanned.len() < bytes.len() {
        true => Err(Problem::TooLong),
        false => Err(Problem::Unclosed),
    }
}

fn is_fence(line: &[u8]) -> bool {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    line.strip_prefix(b"---")
        .is_some_and(|rest| rest.iter().all(|byte| matches!(byte, b' ' | b'\t')))
}

/// Lowercase ASCII letters and digits, in runs joined by single hyphens.
/// The specification lists `a-z` and `0-9`, so no other letter counts.
fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME
        && name.split('-').all(|run| {
            !run.is_empty()
                && run
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn within(key: &'static str, value: Option<&str>, max: usize) -> Result<(), Problem> {
    match value {
        Some(value) if value.trim().is_empty() || value.chars().count() > max => {
            Err(Problem::Length { key, max })
        }
        _ => Ok(()),
    }
}

/// The keys of the front matter that the specification defines. Any other
/// key is a harness's own, and its value is skipped, whatever it is.
#[derive(Default)]
struct Keys {
    name: Option<String>,
    description: Option<String>,
    license: Option<String>,
    compatibility: Option<String>,
    metadata: BTreeMap<String, String>,
    allowed_tools: Option<String>,
}

impl Keys {
    /// Every value is its scalar's text, as skills-ref's strictyaml reads
    /// it, so `version: 1.0` is the text `1.0`. The parser hands over events,
    /// so an alias is never expanded.
    fn read(yaml: &str) -> Result<Keys, Problem> {
        let mut events = Events::mapping(yaml)?;
        let mut keys = Keys::default();
        // YAML allows a key once in a mapping. A key that is a collection
        // is skipped with its value, and so are the mappings inside a value
        // that is skipped.
        let mut seen = BTreeSet::new();
        loop {
            let key = match events.next()? {
                Event::MappingEnd => break,
                Event::Alias(_) => return Err(Problem::Key("an alias as a key")),
                Event::Scalar(_, _, _, Some(_))
                | Event::SequenceStart(_, Some(_))
                | Event::MappingStart(_, Some(_)) => return Err(Problem::Key("a key with a tag")),
                Event::Scalar(key, TScalarStyle::Plain, ..) if key == "<<" => {
                    return Err(Problem::Key("`<<` as a key"));
                }
                Event::Scalar(key, ..) if seen.contains(&key) => {
                    return Err(Problem::Repeated(key));
                }
                Event::Scalar(key, ..) => {
                    seen.insert(key.clone());
                    key
                }
                other => {
                    // A key that is a collection, which no reader takes
                    // for one the specification defines.
                    events.skip(other)?;
                    events.value()?;
                    continue;
                }
            };
            let (known, slot) = match key.as_str() {
                "name" => ("name", &mut keys.name),
                "description" => ("description", &mut keys.description),
                "license" => ("license", &mut keys.license),
                "compatibility" => ("compatibility", &mut keys.compatibility),
                "allowed-tools" => ("allowed-tools", &mut keys.allowed_tools),
                "metadata" => {
                    keys.metadata = events.metadata()?;
                    continue;
                }
                _ => {
                    events.value()?;
                    continue;
                }
            };
            match events.next()? {
                Event::Scalar(value, ..) => *slot = Some(value),
                other => {
                    events.skip(other)?;
                    return Err(Problem::NotText(known));
                }
            }
        }
        events.end()?;
        Ok(keys)
    }
}

struct Events<'a>(Parser<std::str::Chars<'a>>);

impl<'a> Events<'a> {
    /// The events in `yaml` after the start of the mapping that it is.
    fn mapping(yaml: &'a str) -> Result<Events<'a>, Problem> {
        let mut events = Events(Parser::new_from_str(yaml));
        events.expect(|event| matches!(event, Event::StreamStart))?;
        events.expect(|event| matches!(event, Event::DocumentStart))?;
        events.expect(|event| matches!(event, Event::MappingStart(..)))?;
        Ok(events)
    }

    /// Checks that nothing follows the mapping.
    fn end(&mut self) -> Result<(), Problem> {
        self.expect(|event| matches!(event, Event::DocumentEnd))?;
        self.expect(|event| matches!(event, Event::StreamEnd))
    }

    fn next(&mut self) -> Result<Event, Problem> {
        match self.0.next_token() {
            Ok((event, _)) => Ok(event),
            Err(error) => Err(Problem::Yaml(error.to_string())),
        }
    }

    fn expect(&mut self, wanted: impl Fn(&Event) -> bool) -> Result<(), Problem> {
        match wanted(&self.next()?) {
            true => Ok(()),
            false => Err(Problem::NotMapping),
        }
    }

    /// Skips the next node.
    fn value(&mut self) -> Result<(), Problem> {
        let first = self.next()?;
        self.skip(first)
    }

    /// Skips the rest of the node that `first` starts. It counts how deep
    /// it is, so nesting costs no stack. Only a node can start here, so
    /// anything else is the end of the mapping, or of the document.
    fn skip(&mut self, first: Event) -> Result<(), Problem> {
        let mut depth = 0usize;
        let mut event = first;
        loop {
            match event {
                Event::SequenceStart(..) | Event::MappingStart(..) => depth += 1,
                Event::SequenceEnd | Event::MappingEnd if depth > 0 => depth -= 1,
                Event::Scalar(..) | Event::Alias(_) => {}
                _ => return Err(Problem::NotMapping),
            }
            if depth == 0 {
                return Ok(());
            }
            event = self.next()?;
        }
    }

    /// The texts in a list whose start was read. Any other item is skipped.
    fn texts(&mut self) -> Result<Vec<String>, Problem> {
        let mut texts = Vec::new();
        loop {
            match self.next()? {
                Event::SequenceEnd => return Ok(texts),
                Event::Scalar(text, ..) => texts.push(text),
                other => self.skip(other)?,
            }
        }
    }

    /// The value of `metadata`: a mapping from scalars to scalars.
    fn metadata(&mut self) -> Result<BTreeMap<String, String>, Problem> {
        if !matches!(self.next()?, Event::MappingStart(..)) {
            return Err(Problem::Metadata);
        }
        let mut metadata = BTreeMap::new();
        loop {
            let key = match self.next()? {
                Event::MappingEnd => return Ok(metadata),
                Event::Scalar(key, ..) => key,
                _ => return Err(Problem::Metadata),
            };
            let Event::Scalar(value, ..) = self.next()? else {
                return Err(Problem::Metadata);
            };
            if metadata.contains_key(&key) {
                return Err(Problem::Repeated(format!("metadata.{key}")));
            }
            metadata.insert(key, value);
        }
    }
}
