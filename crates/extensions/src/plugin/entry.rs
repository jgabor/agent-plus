//! Gives a plugin the components that its entry in a marketplace sets: as one
//! manifest, which the reader and a harness read as any other, and the files
//! that it takes the place of.
//!
//! An entry in a Claude Code marketplace makes a `.claude-plugin/plugin.json`,
//! as Claude Code 2.1.323 combines the two:
//!
//! - Without a manifest of the plugin's own, the entry is its manifest, but
//!   its paths add to the default locations, and its hooks replace the
//!   plugin's.
//! - With one, the paths add to the manifest's, or else to the default
//!   locations, and the hooks on an event replace the plugin's on that event.
//!   The entry's other keys count for nothing, and with `strict` false,
//!   neither may both set components.
//! - An entry for the marketplace's root that sets `skills` lists all the
//!   skills of its plugin, so that several can share the root's `skills/`.
//! - What the entry says of a command replaces what the manifest says of one
//!   with that name, and counts for a file that the manifest only lists, or
//!   that is in a folder it lists, but not for one in the default `commands/`.
//!   A command whose text is in the entry, under `content`, is left out.
//!
//! Such an entry is part of a plugin's Claude Code format, so it adds nothing
//! to a plugin that is read in another one.
//!
//! An entry in a Codex marketplace makes a `.codex-plugin/plugin.json` for a
//! plugin that has no manifest, and adds nothing to one that has. That follows
//! `marketplace_plugin_manifest_fallback` in
//! `codex-rs/core-plugins/src/marketplace.rs`, and `resolve_install_manifest`
//! in `codex-rs/core-plugins/src/store.rs`, in openai/codex at tag
//! `rust-v0.172.0`.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use agentfile::Harness;

use super::{
    CLAUDE_CODE, CODEX, Error, Format, HOOKS, Kind, Origin, Plugin, Problem, Source, below, events,
    invalid, once, path, paths, read_limited, stem,
};
use crate::json::{self, Layout, Value};
use crate::mcp;

/// The keys that add to the components a plugin has.
const ADDED: [&str; 6] = [
    "commands",
    "agents",
    "skills",
    "hooks",
    "outputStyles",
    "themes",
];
/// The keys that count only in the entry of a plugin with no manifest.
const MANIFEST: [&str; 4] = ["mcpServers", "lspServers", "userConfig", "channels"];
/// The keys that name components in a Codex marketplace's entry.
const CODEX_NAMED: [&str; 4] = ["skills", "mcpServers", "apps", "hooks"];

type Members = Vec<(String, Value)>;

/// What an entry adds to its plugin.
#[derive(Clone, Debug, PartialEq)]
pub struct Components {
    /// The entry's `name` and `version`, and each key that adds something,
    /// with the themes under `experimental` as `themes`.
    entry: Value,
    combined: Combined,
}

/// How an entry and its plugin go together.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Combined {
    ClaudeCode {
        /// Whether the entry can add to a plugin that has a manifest.
        strict: bool,
        /// Whether the plugin is the marketplace's root.
        root: bool,
    },
    Codex,
}

/// What [`Components::merge`] makes of a plugin.
#[derive(Debug, PartialEq, Eq)]
pub struct Merged {
    /// Where its manifest is: [`CLAUDE_CODE`] or [`CODEX`].
    pub file: &'static str,
    pub manifest: Vec<u8>,
    /// The files that go, relative to its root.
    pub removed: Vec<String>,
}

impl Merged {
    /// Reads the plugin that this makes of the one whose files are `paths`,
    /// as [`super::read`] reads any other. The manifest can be longer than
    /// [`mcp::MAX_FILE`], and `open` isn't asked for it.
    pub fn read<'a, R: io::Read>(
        &'a self,
        directory: &'a str,
        paths: impl IntoIterator<Item = &'a str>,
        target: Harness,
        open: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Plugin, Error> {
        read_limited(Some(self), directory, paths, target, open, &|_| false)
    }
}

impl Components {
    /// What `entry`, in a Claude Code marketplace, adds to its plugin, which
    /// is the marketplace's `root` or isn't, or `None` if it adds nothing.
    pub(crate) fn claude_code(entry: &Value, root: bool) -> Option<Components> {
        let strict = !matches!(entry.get("strict"), Some(Value::Bool(false)));
        let combined = Combined::ClaudeCode { strict, root };
        Components::read(entry, ADDED.into_iter().chain(MANIFEST), combined)
    }

    /// As [`Components::claude_code`], for an entry in a Codex marketplace.
    pub(crate) fn codex(entry: &Value) -> Option<Components> {
        Components::read(entry, CODEX_NAMED, Combined::Codex)
    }

    fn read(
        entry: &Value,
        keys: impl IntoIterator<Item = &'static str>,
        combined: Combined,
    ) -> Option<Components> {
        let keys = ["name", "version"].into_iter().chain(keys);
        let members: Members = keys
            .filter_map(|key| Some((key.to_string(), own(entry, key)?.clone())))
            .filter(|(_, value)| !matches!(value, Value::Null))
            .collect();
        let adds = |(key, _): &(String, Value)| key != "name" && key != "version";
        members.iter().any(adds).then_some(Components {
            entry: Value::Object(members),
            combined,
        })
    }

    /// The plugin whose files are `paths`, relative to its root, and are
    /// opened as [`super::read`] opens them for `target`, with these
    /// components. `None` if they change nothing.
    ///
    /// The manifest is about as long as what publishers wrote, whose files
    /// each have a limit, and what [`listed`] bounds.
    pub fn merge<'a, R: io::Read>(
        &self,
        target: Harness,
        paths: impl IntoIterator<Item = &'a str>,
        open: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Option<Merged>, Error> {
        let mut source = Source::new("", target, paths.into_iter().collect(), open);
        let (strict, root) = match self.combined {
            Combined::ClaudeCode { strict, root } => (strict, root),
            Combined::Codex => {
                let has_none = source.manifests().found.is_none();
                return Ok(has_none.then(|| merged(CODEX, &self.entry, Vec::new())));
            }
        };
        let at = |problem| invalid(CLAUDE_CODE, problem);
        let has_manifest = !source.files.insert(CLAUDE_CODE);
        if source.manifests().found != Some(Format::ClaudeCode) {
            return Ok(None);
        }
        let added = || {
            let keys = ADDED.into_iter();
            keys.filter_map(|key| Some((key, self.entry.get(key)?)))
        };
        let mut manifest = match has_manifest {
            true if added().next().is_none() => return Ok(None),
            true if !strict => {
                let name = self.entry.get("name").and_then(Value::as_str);
                return Err(at(Problem::Strict(name.unwrap_or_default().to_string())));
            }
            true => {
                let manifest = source.json(CLAUDE_CODE)?;
                once(&manifest).map_err(at)?;
                manifest
            }
            false => {
                let mut members = self.entry.as_object().unwrap_or_default().to_vec();
                members.retain(|(key, _)| !ADDED.contains(&key.as_str()));
                Value::Object(members)
            }
        };
        let mut removed = Vec::new();
        for (key, value) in added() {
            let has = own(&manifest, key);
            let value = match key {
                "commands" => source.with_commands(has, value)?,
                "hooks" => {
                    if source.files.contains(HOOKS) {
                        removed.push(HOOKS.to_string());
                    }
                    source.with_hooks(has_manifest, has, value)?
                }
                "skills" if root => {
                    removed.extend(source.unlisted(value).map_err(at)?);
                    value.clone()
                }
                _ => source
                    .with_paths(has_manifest, has, key, value)
                    .map_err(at)?,
            };
            set(&mut manifest, key, value);
        }
        Ok(Some(merged(CLAUDE_CODE, &manifest, removed)))
    }
}

fn merged(file: &'static str, manifest: &Value, removed: Vec<String>) -> Merged {
    let mut manifest = json::text(manifest, Layout::Compact);
    manifest.push('\n');
    Merged {
        file,
        manifest: manifest.into_bytes(),
        removed,
    }
}

/// The value of `key` in the manifest or entry `value`, where `themes` can
/// be under `experimental` too.
fn own<'v>(value: &'v Value, key: &str) -> Option<&'v Value> {
    let experimental = value.get("experimental").filter(|_| key == "themes");
    (experimental.and_then(|value| value.get(key))).or_else(|| value.get(key))
}

/// Sets what [`own`] gives for `key` in `manifest` to `to`.
fn set(manifest: &mut Value, key: &str, to: Value) {
    let Value::Object(members) = manifest else {
        return;
    };
    let members = match members.iter().position(|(name, value)| {
        key == "themes" && name == "experimental" && value.get(key).is_some()
    }) {
        Some(at) => match &mut members[at].1 {
            Value::Object(experimental) => experimental,
            _ => return,
        },
        None => members,
    };
    match members.iter_mut().find(|(name, _)| name == key) {
        Some((_, value)) => *value = to,
        None => members.push((key.to_string(), to)),
    }
}

/// Fails when `files`, which the manifest has to list for its `key`, have
/// paths that take more than [`mcp::MAX_FILE`] in all. A folder holds them, so
/// a short entry can make the list very long.
fn listed<'a>(key: &'static str, files: impl Iterator<Item = &'a String>) -> Result<(), Problem> {
    match files.map(String::len).sum::<usize>() > mcp::MAX_FILE {
        true => Err(Problem::Listed(key)),
        false => Ok(()),
    }
}

/// `path`, relative to the plugin's root, as a manifest names it.
fn dotted(path: &str) -> Value {
    Value::String(format!("./{path}"))
}

impl<'a, R: io::Read, O: FnMut(&str) -> io::Result<R>> Source<'a, O> {
    /// The paths in `value`, an entry's `key`, after the plugin's own, which
    /// `has` lists, or else after the default ones, which the manifest's key
    /// would replace.
    fn with_paths(
        &self,
        has_manifest: bool,
        has: Option<&Value>,
        key: &'static str,
        value: &Value,
    ) -> Result<Value, Problem> {
        let list = |value| -> Result<Vec<Value>, Problem> {
            let paths = paths(value, key, "a path or a list of paths")?;
            Ok(paths
                .into_iter()
                .map(|raw| Value::String(raw.to_string()))
                .collect())
        };
        let folder = |folder: &str| match self.is_dir(folder) {
            true => vec![dotted(folder)],
            false => Vec::new(),
        };
        let mut all = match (has, key) {
            (Some(has), _) => list(has)?,
            (None, "agents") => {
                let agents = self.agent_files();
                if agents.iter().any(|(folders, _)| !folders.is_empty()) {
                    return Err(Problem::Folders);
                }
                listed("agents", agents.iter().map(|(_, file)| file))?;
                agents.iter().map(|(_, file)| dotted(file)).collect()
            }
            (None, "outputStyles") => folder("output-styles"),
            (None, "themes") => folder("themes"),
            // `skills/` stays a place for skills, whatever the key says.
            (None, _) => Vec::new(),
        };
        all.extend(list(value)?);
        // The plugin's root is a skill only when nothing else could be one.
        // It comes last, because the skills inside one read before belong to
        // it.
        let root = has_manifest && !self.is_dir("skills") && self.files.contains("SKILL.md");
        if key == "skills" && has.is_none() && root {
            all.push(dotted(""));
        }
        Ok(Value::Array(all))
    }

    /// The commands in `value`, an entry's, after the plugin's own, which
    /// `has` names, or else after those in `commands/`. They stay paths unless
    /// either names each command, or `value` names one in `commands/`, which
    /// Claude Code loads as a folder first.
    fn with_commands(&mut self, has: Option<&Value>, value: &Value) -> Result<Value, Error> {
        let at = |problem| invalid(CLAUDE_CODE, problem);
        let mut added = value.clone();
        if let Value::Object(commands) = &mut added {
            commands.retain(|(_, command)| command.get("source").is_some());
        }
        let what = "a path, a list of paths, or an object";
        let default = dotted("commands");
        let is_default = has.is_none();
        let Some(has) = has.or_else(|| self.is_dir("commands").then_some(&default)) else {
            return Ok(added);
        };
        if has.as_object().is_none() && added.as_object().is_none() {
            let own = paths(has, "commands", what).map_err(at)?;
            let added = paths(&added, "commands", what).map_err(at)?;
            let in_default =
                |raw: &&str| path(raw, false).is_ok_and(|path| path.starts_with("commands/"));
            if !is_default || !added.iter().any(in_default) {
                let all = own.into_iter().chain(added);
                let all = all.map(|raw| Value::String(raw.to_string()));
                return Ok(Value::Array(all.collect()));
            }
        }
        // What an object says of each command, by its name.
        let mut said: Members = Vec::new();
        let mut names = BTreeMap::new();
        // Each command's file, with its name if a folder gives it. Claude Code
        // loads the default folder first, and a folder that either lists after
        // each file that either names. What it passes over in the default
        // folder, it doesn't load from a path either.
        let mut files = Vec::new();
        if is_default {
            files.extend(self.take_commands(&["commands".to_string()]));
        }
        let mut folders = Vec::new();
        let mut add = |raw| -> Result<(), Error> {
            let path = path(raw, false).map_err(at)?;
            if self.is_dir(&path) {
                folders.push(path);
            } else if self.taken.insert(path.clone()) {
                files.push((None, path));
            }
            Ok(())
        };
        let own = (!is_default).then_some(has);
        for value in own.into_iter().chain([&added]) {
            if let Value::Object(commands) = value {
                for (name, command) in commands {
                    if let Some(raw) = command.get("source").and_then(Value::as_str) {
                        // The reader takes no command with both, and one whose
                        // source has another name would be lost here.
                        if command.get("content").is_some() {
                            return Err(at(Problem::Command(name.clone())));
                        }
                        add(raw)?;
                    }
                    let place = *names.entry(name).or_insert(said.len());
                    match said.get_mut(place) {
                        Some((_, earlier)) => *earlier = command.clone(),
                        None => said.push((name.clone(), command.clone())),
                    }
                }
                continue;
            }
            for raw in paths(value, "commands", what).map_err(at)? {
                add(raw)?;
            }
        }
        files.extend(self.take_commands(&folders));
        let in_folders = files.iter().filter(|(name, _)| name.is_some());
        listed("commands", in_folders.map(|(_, file)| file)).map_err(at)?;
        let mut by_file = BTreeMap::new();
        let mut inline = Vec::new();
        for (name, command) in said {
            match command.get("source").and_then(Value::as_str) {
                Some(raw) => {
                    let file = path(raw, false).map_err(at)?;
                    by_file.entry(file).or_insert((name, command));
                }
                None => inline.push((CLAUDE_CODE.to_string(), (name, command))),
            }
        }
        let files = files.into_iter().map(|(name, file)| {
            let said = by_file.remove(&file).filter(|_| name.is_none());
            let plain = || {
                let source = vec![("source".to_string(), dotted(&file))];
                let name = name.unwrap_or_else(|| stem(&file).to_string());
                (name, Value::Object(source))
            };
            (file.clone(), said.unwrap_or_else(plain))
        });
        let mut all: Members = Vec::new();
        let mut named = BTreeMap::new();
        for (file, (name, command)) in files.chain(inline) {
            let origin = |file: String| Origin {
                kind: Kind::Command,
                file,
            };
            if let Some(first) = named.insert(name.clone(), file.clone()) {
                return Err(Error::Twice {
                    name,
                    first: origin(first),
                    second: origin(file),
                });
            }
            all.push((name, command));
        }
        Ok(Value::Object(all))
    }

    /// The commands in `folders` that no path or folder gave before, each with
    /// its name. The files that Claude Code passes over count as given too.
    fn take_commands(&mut self, folders: &[String]) -> Vec<(Option<String>, String)> {
        let mut found = self.command_files(folders);
        found.retain(|(name, file)| self.taken.insert(file.clone()) && name.is_some());
        found
    }

    /// The hooks in `value`, an entry's, and, with a manifest, the plugin's
    /// own on every other event, from `hooks/hooks.json` and `has`.
    fn with_hooks(
        &mut self,
        has_manifest: bool,
        has: Option<&Value>,
        value: &Value,
    ) -> Result<Value, Error> {
        events(value).map_err(|problem| invalid(CLAUDE_CODE, problem))?;
        if has_manifest {
            self.claude_hooks(has)?;
        }
        let entry = value.as_object().unwrap_or_default();
        let replaced: BTreeSet<&str> = entry.iter().map(|(event, _)| event.as_str()).collect();
        let mut all: Members = Vec::new();
        // Where each event is in `all`.
        let mut places: BTreeMap<String, usize> = BTreeMap::new();
        for hook in std::mem::take(&mut self.parts.hooks) {
            if replaced.contains(hook.event.as_str()) {
                continue;
            }
            let place = *places.entry(hook.event).or_insert_with_key(|event| {
                all.push((event.clone(), Value::Array(Vec::new())));
                all.len() - 1
            });
            if let Value::Array(groups) = &mut all[place].1 {
                groups.push(hook.group);
            }
        }
        all.extend(entry.iter().cloned());
        Ok(Value::Object(all))
    }

    /// The `SKILL.md` of each skill in `skills/` that `value`, an entry's
    /// `skills`, doesn't list.
    fn unlisted(&self, value: &Value) -> Result<Vec<String>, Problem> {
        let listed = paths(value, "skills", "a path or a list of paths")?;
        let listed: BTreeSet<String> = (listed.into_iter())
            .map(|raw| path(raw, true))
            .collect::<Result<_, _>>()?;
        if listed
            .iter()
            .any(|path| matches!(path.as_str(), "" | "skills"))
        {
            return Ok(Vec::new());
        }
        let skills = below(&self.files, "skills").filter_map(|path| {
            let folder = path.strip_suffix("/SKILL.md")?;
            let is_one = !folder.contains('/') && !listed.contains(&format!("skills/{folder}"));
            is_one.then(|| format!("skills/{path}"))
        });
        Ok(skills.collect())
    }
}
