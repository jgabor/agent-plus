//! Gives a plugin the components that its entry in a Claude Code marketplace
//! sets, as Claude Code 2.1.323 combines the two: as one
//! `.claude-plugin/plugin.json`, which the reader and a harness read as any
//! other, and the files that it takes the place of.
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
//! An entry is part of a plugin's Claude Code format, so it adds nothing to a
//! plugin that is read in another one.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use agentfile::Harness;

use super::{
    CLAUDE_CODE, Error, Format, HOOKS, Kind, Origin, Problem, Source, command_name, events,
    invalid, once, path, paths,
};
use crate::json::{self, Layout, Value};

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

type Members = Vec<(String, Value)>;

/// What an entry adds to its plugin.
#[derive(Clone, Debug, PartialEq)]
pub struct Components {
    /// The entry's `name` and `version`, and each key that adds something,
    /// with the themes under `experimental` as `themes`.
    entry: Value,
    /// Whether the entry can add to a plugin that has a manifest.
    strict: bool,
    /// Whether the plugin is the marketplace's root.
    root: bool,
}

/// What [`Components::merge`] makes of a plugin.
#[derive(Debug, PartialEq, Eq)]
pub struct Merged {
    /// Its [`CLAUDE_CODE`].
    pub manifest: Vec<u8>,
    /// The files that go, relative to its root.
    pub removed: Vec<String>,
}

impl Components {
    /// What `entry` adds to its plugin, which is the marketplace's `root` or
    /// isn't, or `None` if it adds nothing.
    pub(crate) fn read(entry: &Value, root: bool) -> Option<Components> {
        let keys = ["name", "version"].into_iter().chain(ADDED).chain(MANIFEST);
        let members: Members = keys
            .filter_map(|key| Some((key.to_string(), own(entry, key)?.clone())))
            .filter(|(_, value)| !matches!(value, Value::Null))
            .collect();
        let adds = |(key, _): &(String, Value)| key != "name" && key != "version";
        members.iter().any(adds).then(|| Components {
            entry: Value::Object(members),
            strict: !matches!(entry.get("strict"), Some(Value::Bool(false))),
            root,
        })
    }

    /// The plugin whose files are `paths`, relative to its root, and are
    /// opened as [`super::read`] opens them for `target`, with these
    /// components. `None` if they change nothing.
    pub fn merge<'a, R: io::Read>(
        &self,
        target: Harness,
        paths: impl IntoIterator<Item = &'a str>,
        open: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Option<Merged>, Error> {
        let at = |problem| invalid(CLAUDE_CODE, problem);
        let mut source = Source::new("", target, paths.into_iter().collect(), open);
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
            true if !self.strict => {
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
            let merged = match key {
                "commands" => source.with_commands(has, value)?,
                "hooks" => {
                    if source.files.contains(HOOKS) {
                        removed.push(HOOKS.to_string());
                    }
                    source.with_hooks(has_manifest, has, value)?
                }
                "skills" if self.root => {
                    removed.extend(source.unlisted(value).map_err(at)?);
                    value.clone()
                }
                _ => source
                    .with_paths(has_manifest, has, key, value)
                    .map_err(at)?,
            };
            set(&mut manifest, key, merged);
        }
        let mut manifest = json::text(&manifest, Layout::Indented);
        manifest.push('\n');
        Ok(Some(Merged {
            manifest: manifest.into_bytes(),
            removed,
        }))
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
                let agents = self.markdown_in("agents");
                if agents.iter().any(|(folders, _)| !folders.is_empty()) {
                    return Err(Problem::Folders);
                }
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
    /// either names each command.
    fn with_commands(&self, has: Option<&Value>, value: &Value) -> Result<Value, Error> {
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
            let mut all = Vec::new();
            for value in [has, &added] {
                let paths = paths(value, "commands", what).map_err(at)?;
                all.extend(paths.into_iter().map(|raw| Value::String(raw.to_string())));
            }
            return Ok(Value::Array(all));
        }
        // What an object says of each command, by its name.
        let mut said: Members = Vec::new();
        let mut names = BTreeMap::new();
        // Each command's file, with its name if a folder gives it.
        let mut files = Vec::new();
        let mut in_folders = Vec::new();
        let mut listed = BTreeSet::new();
        for value in [has, &added] {
            if let Value::Object(commands) = value {
                for (name, command) in commands {
                    if let Some(raw) = command.get("source").and_then(Value::as_str) {
                        files.push((path(raw, false).map_err(at)?, None));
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
                let path = path(raw, false).map_err(at)?;
                if !self.is_dir(&path) {
                    files.push((path, None));
                } else if listed.insert(path.clone()) {
                    for (folders, file) in self.markdown_in(&path) {
                        if listed.insert(file.clone()) {
                            let name = command_name(&folders, &file);
                            in_folders.push((file, Some(name)));
                        }
                    }
                }
            }
        }
        // Claude Code loads the default folder first, and a folder that the
        // manifest lists after each file that either names.
        let files = match is_default {
            true => [in_folders, files].concat(),
            false => [files, in_folders].concat(),
        };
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
        let mut seen = BTreeSet::new();
        let files = files.into_iter().filter_map(|(file, name)| {
            if !seen.insert(file.clone()) {
                return None;
            }
            let said = by_file.remove(&file).filter(|_| name.is_none());
            let plain = || {
                let source = vec![("source".to_string(), dotted(&file))];
                let name = name.unwrap_or_else(|| command_name("", &file));
                (name, Value::Object(source))
            };
            Some((file.clone(), said.unwrap_or_else(plain)))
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
        let mut all: Members = Vec::new();
        for hook in std::mem::take(&mut self.parts.hooks) {
            if value.get(&hook.event).is_some() {
                continue;
            }
            match all.iter_mut().find(|(event, _)| *event == hook.event) {
                Some((_, Value::Array(groups))) => groups.push(hook.group),
                _ => all.push((hook.event, Value::Array(vec![hook.group]))),
            }
        }
        all.extend(value.as_object().unwrap_or_default().iter().cloned());
        Ok(Value::Object(all))
    }

    /// The `SKILL.md` of each skill in `skills/` that `value`, an entry's
    /// `skills`, doesn't list.
    fn unlisted(&self, value: &Value) -> Result<Vec<String>, Problem> {
        let listed = paths(value, "skills", "a path or a list of paths")?;
        let listed: Vec<String> = (listed.into_iter())
            .map(|raw| path(raw, true))
            .collect::<Result<_, _>>()?;
        if listed
            .iter()
            .any(|path| matches!(path.as_str(), "" | "skills"))
        {
            return Ok(Vec::new());
        }
        let skills = self.under("skills").into_iter().filter_map(|path| {
            let folder = path.strip_suffix("/SKILL.md")?;
            let is_one = !folder.contains('/') && !listed.contains(&format!("skills/{folder}"));
            is_one.then(|| format!("skills/{path}"))
        });
        Ok(skills.collect())
    }
}
