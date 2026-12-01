//! The steps a prompt asks for: `put`, `delete`, `commit`, `mcp`,
//! `session`, and `lock`.

use extensions::json::{self, Value};
use git::{Id, Kind, Object, Repository, Target, TreeEntry};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

/// Who makes the commits.
const IDENTITY: &str = "Fake Harness <fake-harness@localhost>";

/// Takes each step in `prompt`, one per line, in order, and stops at the
/// first one that fails. A line that starts with no step's word is left
/// alone, so a prompt can say other things too. `arguments` are the
/// harness's own, which name its MCP configuration.
pub fn take(prompt: &str, arguments: &[String]) -> Result<(), String> {
    // What changed since the last commit, by path: a file's mode in git and
    // its new contents, or `None` for a deleted file.
    let mut changes: Changes = BTreeMap::new();
    for line in prompt.lines() {
        let line = line.trim_end_matches('\r');
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        match word {
            "put" => {
                let (path, text) = rest
                    .split_once(' ')
                    .filter(|(_, text)| !text.is_empty())
                    .ok_or_else(|| format!("`{line}` needs a path and some text"))?;
                let parts = parts(path)?;
                let contents = format!("{text}\n").into_bytes();
                if let Some(parent) = Path::new(path).parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("couldn't make {}: {e}", parent.display()))?;
                }
                let mode = fs::write(path, &contents)
                    .and_then(|()| fs::metadata(path))
                    .map_err(|e| format!("couldn't put {path}: {e}"))?
                    .permissions()
                    .mode();
                // `put` keeps the mode of a file it replaces, and git keeps
                // only whether it is executable.
                let mode = if mode & 0o111 == 0 {
                    0o100644
                } else {
                    0o100755
                };
                changes.insert(parts, Some((mode, contents)));
            }
            "delete" => {
                let parts = parts(rest)?;
                fs::remove_file(rest).map_err(|e| format!("couldn't delete {rest}: {e}"))?;
                changes.insert(parts, None);
            }
            "commit" => {
                if rest.is_empty() {
                    return Err(format!("`{line}` needs a message"));
                }
                commit(&changes, rest).map_err(|e| format!("couldn't commit: {e}"))?;
                changes.clear();
            }
            "mcp" => start_server(arguments, rest)?,
            "session" => {
                let (id, text) = rest
                    .split_once(' ')
                    .filter(|(id, text)| !id.is_empty() && !id.contains('/') && !text.is_empty())
                    .ok_or_else(|| format!("`{line}` needs a session ID and some text"))?;
                append_session(id, text)?;
            }
            "lock" => lock(rest)?,
            _ => {}
        }
    }
    Ok(())
}

/// Takes an exclusive `flock` on the file at `path` without waiting, making
/// the file and the directories above it if they are absent, and holds the
/// lock until the harness exits.
fn lock(path: &str) -> Result<(), String> {
    let failed = |e: &dyn std::fmt::Display| format!("couldn't lock {path}: {e}");
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent).map_err(|e| failed(&e))?;
    }
    let file =
        (fs::OpenOptions::new().create(true).append(true).open(path)).map_err(|e| failed(&e))?;
    file.try_lock().map_err(|e| failed(&e))?;
    // The lock ends when its file closes, so keep it open.
    std::mem::forget(file);
    Ok(())
}

/// Starts the stdio MCP server `name` from the file that follows
/// `--mcp-config` in `arguments`, as a harness does: its `command`, with its
/// `args`, and its `env` added to the harness's own. Its output follows the
/// harness's, and it fails unless the server exits 0.
fn start_server(arguments: &[String], name: &str) -> Result<(), String> {
    let config = (arguments.windows(2))
        .find(|pair| pair[0] == "--mcp-config")
        .map(|pair| &pair[1])
        .ok_or("there is no --mcp-config to find an MCP server in")?;
    let text = fs::read_to_string(config).map_err(|e| format!("couldn't read {config}: {e}"))?;
    let servers = json::parse(&text)
        .and_then(|value| value.get("mcpServers").cloned())
        .ok_or_else(|| format!("{config} has no mcpServers"))?;
    let server = (servers.get(name)).ok_or_else(|| format!("no MCP server is named {name}"))?;
    let command = (server.get("command").and_then(Value::as_str))
        .ok_or_else(|| format!("the MCP server {name} has no command"))?;
    let strings = |values: &[Value]| -> Vec<String> {
        (values.iter().filter_map(Value::as_str))
            .map(str::to_string)
            .collect()
    };
    let args = strings(
        server
            .get("args")
            .and_then(Value::as_array)
            .unwrap_or_default(),
    );
    let env = (server
        .get("env")
        .and_then(Value::as_object)
        .unwrap_or_default()
        .iter())
    .filter_map(|(key, value)| Some((key, value.as_str()?)));
    // The report went out first, so the server's output follows it.
    io::stdout().flush().map_err(|e| e.to_string())?;
    let status = Command::new(command)
        .args(args)
        .envs(env)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("couldn't start the MCP server {name}: {e}"))?;
    match status.success() {
        true => Ok(()),
        false => Err(format!("the MCP server {name} ended with {status}")),
    }
}

/// Where the harness keeps its conversation history, as SPEC.md's
/// `PERSIST` says the real one does: in `~/.codex/sessions` when it runs as
/// Codex, which its program's name says, and in `~/.claude/projects` when
/// it runs as Claude Code.
pub fn history() -> PathBuf {
    let home = PathBuf::from(env::var_os("HOME").unwrap_or_default());
    match codex() {
        true => home.join(".codex/sessions"),
        false => home.join(".claude/projects"),
    }
}

/// Whether the harness runs as Codex.
fn codex() -> bool {
    let program = env::args_os().next().unwrap_or_default();
    Path::new(&program).file_name() == Some("codex".as_ref())
}

/// Appends `text` and a newline to the session `id`, in place, where the
/// real harness keeps it. Claude Code keeps a session in a directory for
/// the working directory, named for its path with each character that
/// isn't a letter or a digit as `-`. Codex keeps one file for a session,
/// in a directory for the day it started, and goes on writing that file.
fn append_session(id: &str, text: &str) -> Result<(), String> {
    let history = history();
    let file = match codex() {
        true => {
            let name = format!("rollout-{id}.jsonl");
            let mut kept = Vec::new();
            super::list_files(&history, "", &mut kept);
            match (kept.iter()).find(|path| Path::new(path).file_name() == Some(name.as_ref())) {
                Some(found) => history.join(found),
                None => history.join(today()).join(name),
            }
        }
        false => {
            let directory = env::current_dir().map_err(|e| e.to_string())?;
            let named: String = (directory.to_string_lossy().chars())
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            history.join(named).join(format!("{id}.jsonl"))
        }
    };
    let failed = |e: io::Error| format!("couldn't write the session {}: {e}", file.display());
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(failed)?;
    }
    let mut session = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .map_err(failed)?;
    session
        .write_all(format!("{text}\n").as_bytes())
        .map_err(failed)
}

/// Today's date in UTC, as Codex names a day's directory:
/// `<year>/<month>/<day>`.
fn today() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    // Howard Hinnant's `civil_from_days`, for days since 1970-01-01.
    let days = (seconds / 86_400) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}/{month:02}/{day:02}")
}

/// The components of a relative path, which stays below the working
/// directory.
fn parts(path: &str) -> Result<Vec<String>, String> {
    let parts: Vec<String> = path.split('/').map(str::to_string).collect();
    if path.is_empty() || parts.iter().any(|p| matches!(p.as_str(), "" | "." | "..")) {
        return Err(format!("{path:?} isn't a path below the working directory"));
    }
    Ok(parts)
}

/// The files changed since the last commit.
type Changes = BTreeMap<Vec<String>, Option<(u32, Vec<u8>)>>;

/// Commits `changes` on top of the commit `HEAD` names, in `.git` in the
/// working directory, and moves `HEAD`, or the branch it names, to it. The
/// index stays as it was, as nothing reads it here.
fn commit(changes: &Changes, message: &str) -> Result<(), String> {
    if changes.is_empty() {
        return Err("nothing changed since the last commit".to_string());
    }
    let git_dir = PathBuf::from(".git");
    let repository = Repository::at(&git_dir);
    let failed = |e: git::Error| e.to_string();
    let (name, parent) = match repository.find_ref("HEAD").map_err(failed)? {
        None => return Err("there is no repository in .git".to_string()),
        Some(Target::Symbolic(name)) => {
            let parent = repository.resolve(&name).map_err(failed)?;
            (name, parent)
        }
        Some(Target::Object(id)) => ("HEAD".to_string(), Some(id)),
    };
    let mut tree = match parent {
        None => None,
        Some(parent) => Some(
            read(&repository, &parent, Kind::Commit)?
                .commit()
                .map_err(failed)?
                .tree,
        ),
    };
    for (parts, contents) in changes {
        let blob = match contents {
            None => None,
            Some((mode, contents)) => {
                let blob = Object {
                    kind: Kind::Blob,
                    data: contents.clone(),
                };
                Some((*mode, write(&git_dir, &repository, &blob)?))
            }
        };
        tree = edit(&git_dir, &repository, tree, parts, blob)?;
    }
    let tree = match tree {
        Some(tree) => tree,
        None => write(&git_dir, &repository, &Object::tree(Vec::new()))?,
    };
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
    let parents: Vec<Id> = parent.into_iter().collect();
    let commit = Object::new_commit(tree, &parents, IDENTITY, time, &format!("{message}\n"));
    let id = write(&git_dir, &repository, &commit)?;
    replace(&git_dir.join(&name), format!("{id}\n").as_bytes())
        .map_err(|e| format!("couldn't move {name}: {e}"))
}

/// The tree `tree` with the file at `parts` set to `blob`, a mode and an
/// object, or removed for
/// `None`. An empty tree is `None`, because git keeps no empty directory.
fn edit(
    git_dir: &Path,
    repository: &Repository,
    tree: Option<Id>,
    parts: &[String],
    blob: Option<(u32, Id)>,
) -> Result<Option<Id>, String> {
    let mut entries = match tree {
        None => Vec::new(),
        Some(tree) => read(repository, &tree, Kind::Tree)?
            .entries()
            .map_err(|e| e.to_string())?,
    };
    let name = parts[0].as_bytes();
    let old = entries.iter().position(|entry| entry.name == name);
    let old = old.map(|at| entries.remove(at));
    let new = if parts.len() == 1 {
        blob
    } else {
        let below = old.filter(|old| old.mode == 0o40000).map(|old| old.id);
        edit(git_dir, repository, below, &parts[1..], blob)?.map(|id| (0o40000, id))
    };
    if let Some((mode, id)) = new {
        entries.push(TreeEntry {
            mode,
            name: name.to_vec(),
            id,
        });
    }
    if entries.is_empty() {
        return Ok(None);
    }
    write(git_dir, repository, &Object::tree(entries)).map(Some)
}

/// The object `id`, which must be a `kind`.
fn read(repository: &Repository, id: &Id, kind: Kind) -> Result<Object, String> {
    match repository.object(id).map_err(|e| e.to_string())? {
        Some(object) if object.kind == kind => Ok(object),
        Some(object) => Err(format!("{id} is a {}, not a {kind}", object.kind)),
        None => Err(format!("{id} is missing")),
    }
}

/// Writes `object` as a loose object, unless the repository has it. It
/// renames a temporary file into place, because a copy-on-write share
/// refuses the hard link that [`Repository::write`] makes.
fn write(git_dir: &Path, repository: &Repository, object: &Object) -> Result<Id, String> {
    let id = object.id();
    if repository.contains(&id).map_err(|e| e.to_string())? {
        return Ok(id);
    }
    let hex = id.to_string();
    let mut raw = format!("{} {}\0", object.kind, object.data.len()).into_bytes();
    raw.extend_from_slice(&object.data);
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
    let dir = git_dir.join("objects").join(&hex[..2]);
    fs::create_dir_all(&dir)
        .and_then(|()| replace(&dir.join(&hex[2..]), &compressed))
        .map_err(|e| format!("couldn't write {hex}: {e}"))?;
    Ok(id)
}

/// Writes `contents` beside `path`, then renames it into place.
fn replace(path: &Path, contents: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(".lock");
    fs::write(&temp, contents)?;
    fs::rename(&temp, path)
}
