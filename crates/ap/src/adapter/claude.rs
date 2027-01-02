//! The Claude Code adapter.
//!
//! Its files are the global instructions from `SYSTEM`, the user settings
//! that turn self-updates off, and the state that tells Claude Code its
//! onboarding is done and which directories it trusts. Its command line sets
//! the model, the effort, and the permission mode every time it starts the
//! harness, so neither a project's settings nor an earlier session can pick
//! others. Its environment tells Claude Code it runs in a sandbox, so it
//! trusts every directory. A version older than
//! `--effort` gets the effort from `CLAUDE_CODE_EFFORT_LEVEL`, which it reads
//! before its settings.
//!
//! What each version accepts was read from the published releases, by giving
//! each an option it refuses, or from the code that reads the variable:
//!
//! | Versions | Effort through | Levels |
//! |---|---|---|
//! | before 2.0.46 | nothing | none |
//! | 2.0.46 to 2.1.22 | `CLAUDE_CODE_EFFORT_LEVEL` | `low`, `medium`, `high` |
//! | 2.1.23 to 2.1.37 | `CLAUDE_CODE_EFFORT_LEVEL` | and `max` |
//! | 2.1.38 to 2.1.110 | `--effort` | `low`, `medium`, `high`, `max` |
//! | 2.1.111 on | `--effort` | and `xhigh` |
//!
//! `--permission-mode` takes `auto` from 2.1.71, and a session asks for a
//! summary of the model's thinking with `--thinking-display` from 2.1.94.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use agentfile::{Auth, Effort, Mode, Settings};
use extensions::json::string as json_string;
use extensions::json::{self, Layout, Value};
use extensions::mcp::{Server, Transport};
use guest::session::{SERVERS_WITHIN, whole_pairs};

use super::{
    ContextPart, DownloadFormat, InstallFile, Loading, PreparedRun, RunContext, SessionLock,
    SessionResume, SystemLimit, Taking, json_member as member, version,
};
use crate::lock::Locked;

/// The command name in `/usr/local/bin` that the adapter starts.
pub const BINARY: &str = "claude";

/// Where `SYSTEM` goes.
pub const INSTRUCTIONS: &str = "/home/agent/.claude/CLAUDE.md";
/// The user settings.
pub const SETTINGS: &str = "/home/agent/.claude/settings.json";
/// Where Claude Code 2.1.323 reads your personal skills, each in a
/// directory named after it, as <https://code.claude.com/docs/en/skills>
/// says. It is in Claude Code's configuration directory, so a run that sets
/// `CLAUDE_CONFIG_DIR`, as `AUTH login` does, finds them there.
pub const SKILLS: &str = "/home/agent/.claude/skills";
/// The variable that names Claude Code's configuration directory. Claude
/// Code then keeps its sign-in there, and its first-launch state, which is
/// [`STATE`] when the variable is unset.
pub const CONFIG_DIR_VARIABLE: &str = "CLAUDE_CONFIG_DIR";
/// Where Claude Code reads its first-launch state when
/// [`CONFIG_DIR_VARIABLE`] names [`super::CLAUDE_CONFIG_DIR`], as a run with
/// `AUTH login` has it.
pub const LOGIN_STATE: &str = "/home/agent/.claude/.claude.json";
/// The directory Claude Code 2.1.323 makes as its lock while it saves
/// [`LOGIN_STATE`].
const LOGIN_STATE_LOCK: &str = "/home/agent/.claude/.claude.json.lock";

/// The most bytes of a `SKILL.md` that Claude Code 2.1.323 loads, from a
/// plugin or from its own skills directory, and of a plugin's command or
/// subagent. It skips one with a longer file, and says so only in its debug
/// log.
pub fn longest_component(in_plugin: bool) -> usize {
    if in_plugin { 1 << 20 } else { 1_000_000 }
}

/// Where Claude Code keeps each session's files, in a directory for the
/// working directory, appended in place, from SPEC.md's `PERSIST` table.
pub const SESSIONS: &str = "/home/agent/.claude/projects";
/// The directory below [`SESSIONS`] where Claude Code keeps the sessions
/// it starts in a directory, and the longest name that it keeps whole.
pub use guest::claude_trace::{SESSION_DIRECTORY, session_directory};

/// The guest directory and format for following Claude Code's session files in
/// `directory`.
pub(super) fn session_files(directory: &str) -> guest::protocol::SessionFiles {
    let name = session_directory(directory);
    guest::protocol::SessionFiles {
        directory: format!("{SESSIONS}/{name}").into_bytes(),
        format: guest::protocol::SessionFormat::Claude,
    }
}

/// The ID of the session in the file named `name` in
/// [`session_directory`], whose first bytes are `head`, if Claude Code can
/// resume it in `directory`. The file is `<id>.jsonl`, a JSON object on
/// each line. Its first message from you, a line whose `type` is `user`,
/// names the session in `sessionId` and the directory in `cwd`. A line
/// before it must be an object with a `type`, and a line that `head` cuts
/// off doesn't count. A prompt, a hook's context, and a title can each hold
/// half of a surrogate pair, which [`whole_pairs`] makes readable.
pub fn session(name: &[u8], head: &[u8], directory: &str) -> Option<String> {
    let id = name.strip_suffix(b".jsonl").filter(|id| super::uuid(id))?;
    let id = std::str::from_utf8(id).ok()?;
    let complete = &head[..=head.iter().rposition(|byte| *byte == b'\n')?];
    for line in complete.split_inclusive(|byte| *byte == b'\n') {
        let line = super::session_line(&whole_pairs(line), None)?;
        if line.get("type")?.as_str()? != "user" {
            continue;
        }
        let named = line.get("sessionId")?.as_str()? == id;
        return (named && line.get("cwd")?.as_str()? == directory).then(|| id.to_owned());
    }
    None
}

/// The state Claude Code keeps for itself, which says whether its onboarding
/// is done, and which directories it trusts.
pub const STATE: &str = "/home/agent/.claude.json";

/// The file the adapter writes the MCP servers in, which `--mcp-config`
/// points Claude Code at each time it starts. It is outside the agent's
/// home, so a rebuild's servers reach a persisted home.
pub const MCP_CONFIG: &str = "/etc/ap/mcp.json";

/// The directory that holds the plugins from `PLUGIN`, each in a directory
/// of its own, which `--plugin-dir` points Claude Code at each time it
/// starts. It is outside the agent's home, so a rebuild's plugins reach a
/// persisted home.
pub const PLUGINS: &str = "/etc/ap/plugins";

/// The variable that sets the effort of a version without `--effort`.
pub const EFFORT_VARIABLE: &str = "CLAUDE_CODE_EFFORT_LEVEL";

/// The variable that tells Claude Code it runs in a sandbox, so it trusts
/// every directory. Claude Code 2.1.323 reads it only in its checks for a
/// directory's trust, before any record in [`STATE`]. Those checks also
/// decide whether a repository's permission rules apply, and background
/// sessions it starts get the variable too. A working directory that a
/// symlink leads to has its records only once the guest has mounted the
/// shares the link may lead through, from [`added`].
///
/// Claude Code 2.1.94 is the first version that reads the variable. The
/// records in [`STATE`] still count with it set: Claude Code 2.1.323 skips
/// the MCP servers and hooks that an agent definition in a project's
/// `.claude/agents` declares, unless the folder that holds that `.claude`
/// has a record of its own. So the adapter keeps writing them.
pub const SANDBOXED: &str = "CLAUDE_CODE_SANDBOXED";

/// The variables the adapter sets, besides the certificate variables:
/// [`EFFORT_VARIABLE`], [`SANDBOXED`], the one its settings set, and the one
/// SPEC.md's AUTH section gives `AUTH login`.
pub const SET: &[&str] = &[
    EFFORT_VARIABLE,
    SANDBOXED,
    "DISABLE_AUTOUPDATER",
    CONFIG_DIR_VARIABLE,
];

/// How many milliseconds the first prompt waits for each MCP server to start.
/// Without it, a headless Claude Code 2.1.323 and a session wait 30 seconds
/// for every server when the file that `--mcp-config` names has one. When it
/// has none, a headless run waits 2 seconds, and so does a session, or not at
/// all with tool search. It isn't in [`SET`], so an `ENV` key can set it.
pub const SERVERS_WAIT: &str = "CLAUDE_CODE_MCP_STARTUP_WAIT_MS";

/// The variables Claude Code reads for sign-in. Claude Code 2.1.325 picks its
/// credential from these, in the code that names each source, and reads the
/// refresh token to sign in from it. It also sends the `Authorization` and
/// `X-Api-Key` headers in `ANTHROPIC_CUSTOM_HEADERS` to its model, which
/// signs it in as well.
pub const SIGN_IN: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
];

/// The variable that `AUTH key` reads on your host and sets in the guest.
/// Claude Code 2.1.330 sends it in `X-Api-Key` to `api.anthropic.com`.
pub const KEY: &str = "ANTHROPIC_API_KEY";
/// The hosts the proxy swaps the key's value in on.
pub const KEY_HOSTS: &[&str] = &["api.anthropic.com"];
/// The variable that `AUTH token` reads on your host and sets in the guest.
pub const TOKEN: &str = "CLAUDE_CODE_OAUTH_TOKEN";

/// The request headers that the proxy may put a hidden secret's value in,
/// from SPEC.md's SECRET section. Claude Code sends its key in `X-Api-Key`,
/// and a token in `Authorization`, as most other clients do.
pub const HEADERS: &[&str] = &["Authorization", "X-Api-Key"];

/// The hosts Claude Code connects to for its model and sign-in. Claude Code
/// 2.1.325 calls the model and makes its API key on `api.anthropic.com`,
/// trades a sign-in code for a token on `platform.claude.com`, and has
/// `claude.ai` as its subscription's origin. Versions before it traded the
/// code on `console.anthropic.com`.
pub const HOSTS: &[&str] = &[
    "api.anthropic.com",
    "claude.ai",
    "console.anthropic.com",
    "platform.claude.com",
];

/// The first version that reads [`EFFORT_VARIABLE`].
const VARIABLE_FROM: [u64; 3] = [2, 0, 46];
/// The first version whose variable takes `max`.
const VARIABLE_MAX_FROM: [u64; 3] = [2, 1, 23];
/// The first version that has `--effort`.
const EFFORT_FROM: [u64; 3] = [2, 1, 38];
/// The first version whose `--effort` takes `xhigh`.
const XHIGH_FROM: [u64; 3] = [2, 1, 111];
/// The first version whose `--permission-mode` takes `auto`.
const AUTO_FROM: [u64; 3] = [2, 1, 71];
/// The first version that has `--thinking-display`. 2.1.92 has none, and
/// no 2.1.93 was published.
const THINKING_DISPLAY_FROM: [u64; 3] = [2, 1, 94];

/// The files the adapter puts in the configuration layer, by guest path, in
/// path order: `SYSTEM`'s values in [`INSTRUCTIONS`], if there are any, then
/// [`SETTINGS`] and [`STATE`].
///
/// The settings turn self-updates off through Claude Code's own variable, and
/// with `MODE full` they also skip the warning that full mode shows the first
/// time. The state marks the onboarding done, so a new VM skips the theme and
/// welcome screens. It also marks `/` as trusted, so an interactive run skips
/// the trust dialog. Claude Code 2.1.323 takes a directory as trusted when it
/// or a directory above it is, but in a git repository it looks no higher
/// than the repository's root, so a run writes the state again, from
/// [`state`], with its working directory.
pub fn files(system: &[Vec<u8>], mode: Mode) -> Vec<(&'static str, Vec<u8>)> {
    let mut files = Vec::new();
    if !system.is_empty() {
        files.push((INSTRUCTIONS, super::system(system)));
    }
    let mut settings = String::from("{\n  \"env\": {\n    \"DISABLE_AUTOUPDATER\": \"1\"\n  }");
    if mode == Mode::Full {
        settings.push_str(",\n  \"skipDangerousModePermissionPrompt\": true");
    }
    settings.push_str("\n}\n");
    files.push((SETTINGS, settings.into_bytes()));
    files.push((STATE, state("/", None)));
    files
}

/// How many of a key's last characters Claude Code keeps to approve it.
const APPROVED_CHARACTERS: usize = 20;

/// The member of [`STATE`] whose `approved` lists the keys Claude Code
/// approves.
const RESPONSES: &str = "customApiKeyResponses";

/// The member of a record in [`STATE`]'s `projects` that trusts its
/// directory.
const TRUSTED: &str = "hasTrustDialogAccepted";

/// What [`STATE`] holds. It marks `directory` and every directory above it
/// as trusted, from `/` down. Claude Code 2.1.323 skips the trust dialog
/// when its working directory, or a directory above it up to the root of the
/// git repository it is in, has a record, and records the root when you
/// accept the dialog. A run passes its working directory, so the root of any
/// repository the run starts in has one. `directory` is an absolute guest
/// path, made normal here. It is laid out as Claude Code 2.1.323 writes its
/// state, which is [`Layout::Indented`].
///
/// With `AUTH key`, it also approves the run's placeholder, so an
/// interactive run doesn't ask whether to use the key. Claude Code 2.1.330
/// uses a key from its environment without asking only when its state lists
/// the key's last 20 characters in `customApiKeyResponses.approved`.
pub fn state(directory: &str, placeholder: Option<&[u8]>) -> Vec<u8> {
    let mut state = Value::Object(vec![
        ("hasCompletedOnboarding".to_owned(), Value::Bool(true)),
        ("projects".to_owned(), Value::Object(Vec::new())),
    ]);
    let key = placeholder.map(|placeholder| {
        let kept = &placeholder[placeholder.len().saturating_sub(APPROVED_CHARACTERS)..];
        Value::String(String::from_utf8_lossy(kept).into_owned())
    });
    approving(&mut state, key.as_slice());
    trusting(&mut state, directory);
    format!("{}\n", json::text(&state, Layout::Indented)).into_bytes()
}

/// `state`, Claude Code's first-launch state as [`STATE`] holds it, with
/// what a run adds to it, or `None` when it holds that already, or isn't a
/// JSON object whose `projects`, and each record there, are objects. The run
/// trusts `directory` and every directory above it, and approves each key
/// that `run`, the state it made from [`state`], approves. With a key to
/// approve, it is `None` too when `state`'s `customApiKeyResponses` isn't an
/// object, or the `approved` there isn't an array. A record or a key it
/// lacks comes after the ones it has. The rest of what it holds stays the
/// same, in the layout Claude Code writes, with what came after its closing
/// brace, though a string can be escaped as [`json_string`] escapes it.
/// Where a name appears twice, the last one counts, as in Claude Code.
///
/// The guest gives `directory` once its shares are mounted, as the run's
/// working directory and as the path that resolves to. Claude Code 2.1.323
/// loads the MCP servers and hooks that an agent definition in a project's
/// `.claude/agents` declares only when the folder that holds that `.claude`
/// has a record, and looks the record up by the path the kernel resolves.
/// A key's placeholder is new on each run, so a state the agent keeps
/// approves it only once a run adds it.
pub fn added(state: &[u8], run: &[u8], directory: &str) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(state).ok()?;
    let mut state = json::parse(text)?;
    let after = &text[text.trim_ascii_end().len()..];
    let keys = (std::str::from_utf8(run).ok())
        .and_then(json::parse)
        .and_then(|run| {
            run.get(RESPONSES)?
                .get("approved")?
                .as_array()
                .map(<[_]>::to_vec)
        })
        .unwrap_or_default();
    let trusted = trusting(&mut state, directory)?;
    let approved = approving(&mut state, &keys)?;
    (trusted || approved)
        .then(|| format!("{}{after}", json::text(&state, Layout::Indented)).into_bytes())
}

/// The lock for saving the file at the guest path `path`, if another run can
/// save it too. Only the runs of an agent with `AUTH login` share a state, in
/// [`LOGIN_STATE`]. `PERSIST home` keeps [`STATE`], for one run at a time.
pub fn save_lock(path: &[u8]) -> Option<&'static str> {
    (path == LOGIN_STATE.as_bytes()).then_some(LOGIN_STATE_LOCK)
}

/// Approves each of `keys` in `state`, after the keys it approves already,
/// and whether that changed it, or `None` when there is a key to approve
/// and `state` isn't an object whose `customApiKeyResponses`, and the
/// `approved` there, are an object and an array.
fn approving(state: &mut Value, keys: &[Value]) -> Option<bool> {
    if keys.is_empty() {
        return Some(false);
    }
    let Value::Object(state) = state else {
        return None;
    };
    let Value::Object(responses) = member(state, RESPONSES, Value::Object(Vec::new())) else {
        return None;
    };
    let Value::Array(approved) = member(responses, "approved", Value::Array(Vec::new())) else {
        return None;
    };
    let mut changed = false;
    for key in keys {
        if !approved.contains(key) {
            approved.push(key.clone());
            changed = true;
        }
    }
    Some(changed)
}

/// Marks `directory` and every directory above it as trusted in `state`, as
/// [`added`] says, and whether that changed it, or `None` when `state`
/// isn't an object whose `projects`, and each record there, are objects.
fn trusting(state: &mut Value, directory: &str) -> Option<bool> {
    let Value::Object(state) = state else {
        return None;
    };
    let Value::Object(projects) = member(state, "projects", Value::Object(Vec::new())) else {
        return None;
    };
    if !(projects.iter()).all(|(_, record)| matches!(record, Value::Object(_))) {
        return None;
    }
    let mut changed = false;
    for path in trusted(directory) {
        let Value::Object(record) = member(projects, &path, Value::Object(Vec::new())) else {
            return None;
        };
        let accepted = member(record, TRUSTED, Value::Null);
        changed |= *accepted != Value::Bool(true);
        *accepted = Value::Bool(true);
    }
    Some(changed)
}

/// What [`MCP_CONFIG`] holds for `servers`, in their order, in the format
/// of Claude Code's `.mcp.json`. Each value is written as it is, so Claude
/// Code expands a `${VAR}` in it in the guest, as Claude Code 2.1.331 does
/// in a file that `--mcp-config` names. Claude Code 2.1.331 ignores a stdio
/// server's `cwd` there, so a server with one starts through [`IN_CWD`].
/// A server with a [`super::tool_limit`] gets it in milliseconds as
/// `timeout`, which Claude Code 2.1.337 takes as the server's limit on a
/// tool call, in place of `MCP_TOOL_TIMEOUT` and its own.
pub fn mcp(servers: &[Server]) -> Vec<u8> {
    if servers.is_empty() {
        return b"{\n  \"mcpServers\": {}\n}\n".to_vec();
    }
    let entries: Vec<String> = (servers.iter())
        .map(|server| {
            let remote = |kind: &str, url: &str, headers: &BTreeMap<String, String>| {
                let mut fields = vec![
                    format!("\"type\": \"{kind}\""),
                    format!("\"url\": {}", json_string(url)),
                ];
                if !headers.is_empty() {
                    fields.push(format!("\"headers\": {}", json_object(headers)));
                }
                fields
            };
            let mut fields = match &server.transport {
                Transport::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                } => {
                    let (command, args): (&str, Vec<&str>) = match cwd {
                        None => (command, args.iter().map(String::as_str).collect()),
                        Some(cwd) => {
                            let start = IN_CWD.into_iter().chain(["sh", cwd, command]);
                            (
                                SHELL,
                                start.chain(args.iter().map(String::as_str)).collect(),
                            )
                        }
                    };
                    let mut fields = vec![
                        "\"type\": \"stdio\"".to_owned(),
                        format!("\"command\": {}", json_string(command)),
                    ];
                    if !args.is_empty() {
                        let args: Vec<String> = args.iter().map(|arg| json_string(arg)).collect();
                        fields.push(format!("\"args\": [{}]", args.join(", ")));
                    }
                    if !env.is_empty() {
                        fields.push(format!("\"env\": {}", json_object(env)));
                    }
                    fields
                }
                Transport::Http { url, headers } => remote("http", url, headers),
                Transport::Sse { url, headers } => remote("sse", url, headers),
                Transport::WebSocket { url, headers } => remote("ws", url, headers),
            };
            if let Some(limit) = super::tool_limit(server) {
                fields.push(format!("\"timeout\": {}", limit.as_millis()));
            }
            format!(
                "    {}: {{\n      {}\n    }}",
                json_string(&server.name),
                fields.join(",\n      ")
            )
        })
        .collect();
    format!(
        "{{\n  \"mcpServers\": {{\n{}\n  }}\n}}\n",
        entries.join(",\n")
    )
    .into_bytes()
}

/// The shell that starts a stdio server in its `cwd`, which every OS tier
/// has.
const SHELL: &str = "/bin/sh";

/// The arguments to [`SHELL`] that start a stdio server in its `cwd`,
/// before `sh`, the `cwd`, the server's command, and its arguments. Claude
/// Code expands only `${VAR}`, so it leaves `$1` and `$@` to the shell.
const IN_CWD: [&str; 2] = ["-c", "cd \"$1\" && shift && exec \"$@\""];

/// `table`, which isn't empty, as a JSON object inside a server.
fn json_object(table: &BTreeMap<String, String>) -> String {
    let members: Vec<String> = (table.iter())
        .map(|(key, value)| format!("        {}: {}", json_string(key), json_string(value)))
        .collect();
    format!("{{\n{}\n      }}", members.join(",\n"))
}

/// The arguments that start Claude Code `version_text` in its structured
/// mode, for a session, as SPEC.md's `ap acp` says. Claude Code then takes
/// one user message after another in `stream-json` on its input, and writes
/// `stream-json` on its output, with its questions about tool calls, and,
/// from [`THINKING_DISPLAY_FROM`], a summary of the model's thinking, which
/// the API leaves out otherwise for Opus 4.7 and later. They turn on no plan
/// tool.
pub fn session_arguments(version_text: &str) -> Vec<String> {
    let mut arguments = vec![
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--permission-prompt-tool",
        "stdio",
    ];
    if version(version_text).as_slice() >= THINKING_DISPLAY_FROM.as_slice() {
        arguments.extend(["--thinking-display", "summarized"]);
    }
    arguments.into_iter().map(str::to_owned).collect()
}

/// The arguments that point Claude Code at [`MCP_CONFIG`]. Claude Code
/// 2.1.331 reads each file that `--mcp-config` names, and loads the servers
/// it finds on its own too.
pub fn mcp_arguments() -> Vec<String> {
    vec!["--mcp-config".to_owned(), MCP_CONFIG.to_owned()]
}

/// The arguments that point Claude Code at the plugins in `directories`, from
/// [`plugin_dirs`]: `--plugin-dir` before each. Claude Code 2.1.323 loads the
/// plugin in each directory that the flag names, for the session, without
/// installing it, as <https://code.claude.com/docs/en/plugins/create.md> says.
pub fn plugin_arguments(directories: &[String]) -> Vec<String> {
    (directories.iter())
        .flat_map(|directory| ["--plugin-dir".to_owned(), directory.clone()])
        .collect()
}

/// The directory in [`PLUGINS`] of the plugin named `name`, the `number`th
/// of its `PLUGIN`, counted from 1: that number, `-`, and the first 16 hex
/// digits of the name's SHA-256. The number is what [`plugin_dirs`] orders a
/// line's plugins by. Claude Code takes a name that no directory can have, or
/// that is `..`, and reads it in the plugin's manifest.
pub fn plugin_dir(number: usize, name: &str) -> String {
    format!("{number}-{}", &::store::sha256(name.as_bytes())[..16])
}

/// The directory of each plugin in the agent's `layers` in the store at
/// `root`, by guest path, in the order of the Agentfile. It is read from the
/// layers, because an `ap` before this one named them only by a number.
pub fn plugin_dirs(root: &Path, layers: &[::store::Layer]) -> io::Result<Vec<String>> {
    let mut directories = Vec::new();
    for layer in super::plugin_layers(root, layers, PLUGINS) {
        let (_, mut names) = layer?;
        names.sort_by_key(|name| {
            let number = name.split('-').next().unwrap_or_default();
            number.parse::<usize>().unwrap_or(usize::MAX)
        });
        directories.extend(names.iter().map(|name| format!("{PLUGINS}/{name}")));
    }
    Ok(directories)
}

/// The manifest of a plugin named `name` that has none of its own, where
/// Claude Code reads one: its `.claude-plugin/plugin.json`, relative to the
/// plugin's directory. Claude Code would name a plugin without one after
/// its directory, which isn't the directory `ap` read it from.
pub fn manifest(name: &str) -> (&'static str, Vec<u8>) {
    let manifest = format!("{{\n  \"name\": {}\n}}\n", json_string(name));
    (".claude-plugin/plugin.json", manifest.into_bytes())
}

/// `directory` and every directory above it, from `/` down, with `.` and
/// `..` resolved and no empty parts.
fn trusted(directory: &str) -> Vec<String> {
    let parts = super::parts(directory);
    let mut paths = vec!["/".to_owned()];
    paths.extend((1..=parts.len()).map(|end| format!("/{}", parts[..end].join("/"))));
    paths
}

/// The level this version of Claude Code gets for `effort`, and a warning
/// when that isn't the level asked for. A level the version doesn't accept
/// becomes the nearest lower one it does. A version with no effort setting
/// gets none.
pub fn effort(version_text: &str, effort: Effort) -> (Option<&'static str>, Option<String>) {
    let asked = effort.name();
    let version = version(version_text);
    let at_least = |from: &[u64]| version.as_slice() >= from;
    if !at_least(&VARIABLE_FROM) {
        let warning = format!(
            "Claude Code {version_text} has no effort setting, so `EFFORT {asked}` does nothing"
        );
        return (None, Some(warning));
    }
    let level = match effort {
        Effort::Max if !at_least(&VARIABLE_MAX_FROM) => Effort::High,
        Effort::Xhigh if !at_least(&XHIGH_FROM) => Effort::High,
        effort => effort,
    };
    let given = level.name();
    let warning = (level != effort).then(|| {
        format!("Claude Code {version_text} doesn't accept `EFFORT {asked}`, so it uses `{given}`")
    });
    (Some(given), warning)
}

/// The variables a run of this version of Claude Code gets: [`SANDBOXED`],
/// and for a version older than `--effort`, [`EFFORT_VARIABLE`] with the
/// level [`effort`] gives.
pub fn environment(version_text: &str, effort: Option<Effort>) -> Vec<(String, String)> {
    let mut environment = vec![(SANDBOXED.to_owned(), "1".to_owned())];
    if version(version_text).as_slice() < EFFORT_FROM.as_slice()
        && let Some((Some(level), _)) = effort.map(|effort| self::effort(version_text, effort))
    {
        environment.push((EFFORT_VARIABLE.to_owned(), level.to_owned()));
    }
    environment
}

/// The arguments that set the model, the effort, and the permission mode, in
/// that order, for this version of Claude Code. The effort is here only from
/// the version that has `--effort`, and in [`environment`] before it. `model` is passed unchanged.
/// Without a model or an effort, Claude Code uses its own default. Where
/// `auto` isn't available, Claude Code starts in its manual mode, `default`.
pub fn arguments(
    version_text: &str,
    model: Option<&str>,
    effort: Option<Effort>,
    mode: Mode,
) -> Vec<String> {
    let mut arguments = Vec::new();
    if let Some(model) = model {
        arguments.extend(["--model".to_owned(), model.to_owned()]);
    }
    if version(version_text).as_slice() >= EFFORT_FROM.as_slice()
        && let Some((Some(level), _)) = effort.map(|effort| self::effort(version_text, effort))
    {
        arguments.extend(["--effort".to_owned(), level.to_owned()]);
    }
    let mode = match mode {
        Mode::Read => "plan",
        Mode::Ask => "default",
        Mode::Edit => "acceptEdits",
        Mode::Auto if version(version_text).as_slice() < AUTO_FROM.as_slice() => "default",
        Mode::Auto => "auto",
        Mode::Full => "bypassPermissions",
    };
    arguments.extend(["--permission-mode".to_owned(), mode.to_owned()]);
    arguments
}

/// Whether `AUTH login` also holds Claude Code's session history.
pub(super) const SIGN_IN_HOLDS_HISTORY: bool = false;
/// How a run of Claude Code locks its session history.
pub(super) const SESSION_LOCK: SessionLock = SessionLock::Shared;
/// Where `ap run --resume` finds a Claude Code session to resume.
pub(super) const SESSION_RESUME: SessionResume = SessionResume::Host;
/// Claude Code prints its own output, so the guest reads no transcripts.
pub(super) const TRANSCRIPTS: Option<&str> = None;
/// Claude Code needs no extra empty configuration directories in the image.
pub(super) const CONFIG_DIRS: &[&str] = &[];

/// Claude Code has no unsupported locked versions.
pub(super) fn unsupported(_version: &str) -> Option<String> {
    None
}

/// Claude Code reads no effort level from a model's name.
pub(super) fn other_level(_model: &str, _effort: Effort) -> Option<&'static str> {
    None
}

/// The warning for an `EFFORT` that Claude Code at `version_text` doesn't take.
pub(super) fn effort_warning(version_text: &str, value: Effort) -> Option<String> {
    effort(version_text, value).1
}

/// Claude Code supports every `MODE` with every `AUTH` method.
pub(super) fn mode_warning(
    _version_text: &str,
    _value: Mode,
    _auth: Option<Auth>,
) -> Option<String> {
    None
}

/// What `ap build` installs into the harness layer for Claude Code: the binary
/// itself, streamed and verified against its digest.
pub(super) fn install(locked: &Locked) -> Vec<InstallFile<'_>> {
    vec![super::main_install(locked, BINARY, DownloadFormat::Binary)]
}

/// The arguments that resume the Claude Code session `id`.
pub(super) fn resume_arguments(id: &str) -> Vec<String> {
    vec!["--resume".to_owned(), id.to_owned()]
}

/// Has the first prompt of a headless run or a session wait
/// [`SERVERS_WITHIN`] for the MCP servers, with [`SERVERS_WAIT`], unless
/// Claude Code waits longer by itself, for a server in [`MCP_CONFIG`], or the
/// run has the variable already. Claude Code needs no extra per-run files
/// beyond [`super::run_files`], and leaves its prompt to the guest.
pub(super) fn prepare_run(
    context: &RunContext<'_>,
    prompt: Option<Vec<u8>>,
) -> Result<PreparedRun, String> {
    let mut prepared = PreparedRun::with_prompt(prompt);
    if context.taking != Taking::Interactive
        && !context.env.contains_key(SERVERS_WAIT.as_bytes())
        && (context.configured)(MCP_CONFIG)?.is_none_or(|servers| servers == mcp(&[]))
    {
        let wait = SERVERS_WITHIN.as_millis().to_string();
        prepared.env.push((SERVERS_WAIT.to_owned(), wait));
    }
    Ok(prepared)
}

/// The arguments after `claude` for a run at `version`, up to the prompt.
pub(super) fn run_arguments(
    settings: &Settings,
    version_text: &str,
    taking: Taking,
    (mcp, calls, plugins): (bool, bool, &[String]),
    directories: &[&str],
    resumed: Option<&str>,
) -> Vec<String> {
    let mut argv = match taking {
        Taking::Headless => vec!["-p".to_owned()],
        Taking::Interactive => Vec::new(),
        Taking::Session => session_arguments(version_text),
    };
    argv.extend(arguments(
        version_text,
        settings.model.as_deref(),
        settings.effort,
        settings.mode,
    ));
    if mcp || super::has_own_server(settings.os, calls) {
        argv.extend(mcp_arguments());
    }
    argv.extend(plugin_arguments(plugins));
    argv.extend(workspace(directories));
    if let Some(id) = resumed {
        argv.extend(resume_arguments(id));
    }
    argv.push("--".to_owned());
    argv
}

/// Claude Code runs its command line directly, with no wrapper.
pub(super) fn finish_argv(argv: Vec<String>) -> Vec<Vec<u8>> {
    super::argv_bytes(argv)
}

/// The arguments that add `directories`, from [`super::workspace`], to the
/// workspace: `--add-dir` before each, which Claude Code has had since 1.0.18.
pub fn workspace(directories: &[&str]) -> Vec<String> {
    directories
        .iter()
        .flat_map(|directory| ["--add-dir".to_owned(), (*directory).to_owned()])
        .collect()
}

/// The most bytes of `~/.claude/CLAUDE.md` that Claude Code 2.1.323 reads
/// before skipping the file: 4 MiB (4,194,304 bytes). The 40,000-character
/// warning and cut threshold applies to nested and project files, not to
/// `~/.claude/CLAUDE.md`, and the 200-line / 25 KB cap on
/// <https://code.claude.com/docs/en/memory> applies to `MEMORY.md`. The
/// adapter's `settings.json` doesn't change this limit.
pub const SYSTEM_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Where Claude Code stops reading [`INSTRUCTIONS`]: past
/// [`SYSTEM_MAX_BYTES`], it skips the file.
pub fn system_limit(_version: Option<&str>) -> SystemLimit {
    SystemLimit::Bytes(SYSTEM_MAX_BYTES)
}

/// When Claude Code loads `part`: `SYSTEM` and `PROMPT` in full at start;
/// skills, commands, and subagents by name and description at start and body
/// on use (<https://code.claude.com/docs/en/skills>,
/// <https://code.claude.com/docs/en/sub-agents>); MCP servers at connect time.
pub fn loading(part: ContextPart) -> Option<Loading> {
    Some(match part {
        ContextPart::System | ContextPart::Prompt => Loading::Start,
        ContextPart::Skill | ContextPart::Command | ContextPart::Subagent => {
            Loading::SummaryAtStart
        }
        ContextPart::McpServer => Loading::Runtime,
    })
}

/// The sanitized server name Claude Code uses in `mcp__<server>__<tool>`:
/// `plugin_<plugin>_<server>` for a plugin's server (`plugin:<plugin>:<server>`),
/// and `<server>` for an `MCP` server, each with non-`[A-Za-z0-9_-]` UTF-16
/// units replaced by `_`.
pub fn mcp_server_name(plugin: Option<&str>, server: &str) -> String {
    match plugin {
        Some(plugin) => super::mcp_sanitize_utf16(&format!("plugin:{plugin}:{server}")),
        None => super::mcp_sanitize_utf16(server),
    }
}

/// The tool name Claude Code exposes for `tool` of `server`.
pub fn mcp_tool_name(plugin: Option<&str>, server: &str, tool: &str) -> String {
    format!(
        "mcp__{}__{}",
        mcp_server_name(plugin, server),
        super::mcp_sanitize_utf16(tool)
    )
}

/// Checks an allowed tool written in Claude Code's `mcp__<server>[__<tool>]`
/// form against `registered` and `offered`.
pub(super) fn check_mcp_tool(
    tool: &str,
    registered: &BTreeSet<String>,
    offered: mcp::Offered,
) -> Option<super::McpToolIssue> {
    let rest = super::strip_tool_rule(tool).strip_prefix("mcp__")?;
    let candidates = super::double_underscore_candidates(rest);
    super::evaluate_mcp_candidates(&candidates, registered, offered)
}
