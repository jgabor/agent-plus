//! The Antigravity adapter.
//!
//! Its files are the global instructions from `SYSTEM`, skills in [`SKILLS`],
//! MCP servers (including `ap`'s own server with `timeoutSeconds` set to 24
//! hours when it offers a tool) in [`MCP_CONFIG`], and the user settings that
//! mark onboarding complete, trust the run's working directory, and pick the
//! Gemini API provider under `AUTH key`. Because Antigravity 1.5.30 reads
//! [`MCP_CONFIG`] in every run and expands no `${VAR}` there, the adapter
//! expands `${VAR}` and `${VAR:-default}` against the guest environment via
//! [`expand_mcp`] at every run's start and bind-mounts the file over any
//! persisted home. It does the same to each plugin's [`plugin_mcp_config`],
//! where Antigravity expands only the plugin's own two directories. At
//! every interactive or headless run's start, it also writes [`MODE_SETTINGS`]
//! and passes it with `--settings`, together with `--model`, `--effort`,
//! `--mode`, `--sandbox`, `--dangerously-skip-permissions`, and `--add-dir`,
//! so an earlier run or a project file can't keep another mode. Sessions start
//! `agy acp` with `--add-dir` and, for `full`, `--dangerously-skip-permissions`,
//! and pass `AUTH key`, mode, `MODEL`, `EFFORT`, and `MODE read` refusals
//! through [`session_driver`], because `agy acp` takes none of those CLI flags
//! and ignores `agentMode` in settings files. The session driver also holds
//! the first prompt until each server in [`MCP_CONFIG`], and each that a
//! plugin in [`PLUGINS`] brings, has its directory in [`MCP_STARTED`],
//! because `agy acp` answers `session/new` before it has started them, and
//! `PERSIST home` leaves [`MCP_STARTED`] out, so a directory from an earlier
//! run doesn't count. It holds it for the project's own servers too, from
//! `.agents/mcp_config.json` and the plugins in `.agents/plugins`, which
//! [`guest::agent::add_project_servers`] lists in [`MCP_CONFIG`] while
//! Antigravity starts, because `agy acp` on its own starts them only once it
//! takes a prompt. In a headless run, Antigravity itself holds the prompt, for
//! as long as 10 minutes, and [`guest::held`] ends that. Its environment
//! turns automatic updates off with `AGY_CLI_DISABLE_AUTO_UPDATE=true`, because
//! Antigravity 1.5.30 still spawns its background updater when the variable is
//! `"1"`.
//!
//! Antigravity 1.5.30 accepts all five `EFFORT` levels (`low` to `max`) on
//! `--effort`, honors `cwd` natively for stdio MCP servers, supports only
//! `stdio` and `http` MCP transports (so `sse` and `ws` warn and are skipped),
//! loads no nested skills and skips no skill named `synced`, adds no
//! permission allow rules for `ap`'s own MCP server (matching Claude Code and
//! Codex), and refuses `--mode auto` with a Gemini API key (`AUTH key`), so
//! the adapter falls back to `edit`'s settings with a build warning.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use agentfile::{Auth, Effort, Mode, Os, Settings};
use extensions::json::{self, Layout, Value};
use extensions::mcp::{Server, Transport};
use guest::protocol::{ConfigKey, ConfigSetting, PassThroughConfig, Servers};

use super::{
    ContextPart, DownloadFormat, InstallFile, Loading, PreparedRun, RunContext, SessionLock,
    SessionResume, SystemLimit, Taking,
};
use crate::lock::Locked;

/// The executable inside `agy_cli_linux_x64.tar.gz`.
pub const ARCHIVE_MEMBER: &str = "antigravity";
/// The command name in `/usr/local/bin` that the adapter starts.
pub const BINARY: &str = "agy";

/// Where `SYSTEM` goes.
pub const INSTRUCTIONS: &str = "/home/agent/.gemini/AGENTS.md";
/// The user settings, where Antigravity 1.5.30 reads `modelProvider`,
/// `onboardingComplete`, and `trustedWorkspaces`.
pub const SETTINGS: &str = "/home/agent/.gemini/antigravity-cli/settings.json";
/// The per-run mode and permission settings passed with `--settings`. It lives
/// in `/etc` (which exists in every OS tier and `ADD` can't touch) so a
/// persisted home or project file can't keep another mode.
pub const MODE_SETTINGS: &str = "/etc/antigravity-settings.json";
/// The directory of Antigravity's configuration. It holds [`SKILLS`],
/// [`MCP_CONFIG`], [`PLUGINS`], and the `config.json` where
/// `agy plugin disable` turns a plugin off.
pub const CONFIG_DIR: &str = "/home/agent/.gemini/config";
/// Where Antigravity reads user skills.
pub const SKILLS: &str = "/home/agent/.gemini/config/skills";
/// Where Antigravity reads user MCP servers.
pub const MCP_CONFIG: &str = "/home/agent/.gemini/config/mcp_config.json";
/// Where Antigravity 1.5.30 makes a directory for each MCP server it has
/// started, named for the server, or `<plugin>_<name>` for a plugin's, with
/// a file for each of its tools. It leaves directories from earlier runs
/// there.
pub const MCP_STARTED: &str = "/home/agent/.gemini/antigravity-cli/mcp";
/// Where Antigravity reads user plugins.
pub const PLUGINS: &str = "/home/agent/.gemini/config/plugins";
/// Where Antigravity stores conversations.
pub const SESSIONS: &str = "/home/agent/.gemini/antigravity-cli/conversations";
/// Where Antigravity 1.5.30 keeps the transcript of each conversation, in a
/// directory named for it, from which the guest prints what a headless run
/// left out, as [`guest::antigravity`] says.
pub const TRANSCRIPTS: &str = "/home/agent/.gemini/antigravity-cli/brain";

/// The variable that turns Antigravity's background updater off. Antigravity
/// 1.5.30 disables updates when it is `"true"`, and spawns the updater for
/// `"1"`.
pub const DISABLE_AUTO_UPDATE: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";

/// The variables the adapter sets, besides the certificate variables.
pub const SET: &[&str] = &[DISABLE_AUTO_UPDATE];

/// The variables Antigravity reads for sign-in.
pub const SIGN_IN: &[&str] = &["GEMINI_API_KEY"];

/// The variable that `AUTH key` reads on your host and sets in the guest.
/// Antigravity 1.5.30 sends it in `x-goog-api-key` to
/// `generativelanguage.googleapis.com`.
pub const KEY: &str = "GEMINI_API_KEY";
/// The ACP authentication method ID for `AUTH key` in `agy acp`.
pub const AUTH_KEY_METHOD: &str = "gemini-api-key";
/// The hosts the proxy swaps the key's value in on.
pub const KEY_HOSTS: &[&str] = &["generativelanguage.googleapis.com"];

/// The request headers that the proxy may put a hidden secret's value in,
/// from SPEC.md's SECRET section. Antigravity sends its key in
/// `X-Goog-Api-Key`, in addition to `Authorization` and `X-Api-Key`.
pub const HEADERS: &[&str] = &["Authorization", "X-Api-Key", "X-Goog-Api-Key"];

/// The query parameters that can bring a credential to Google on
/// [`KEY_HOSTS`], as it answered on 2026-12-23. `$httpHeaders` holds more
/// request headers, which it reads only beside an `Origin`. `$req` holds a
/// body, and `$ct` its type, and it reads `key` from a form. It decodes
/// escapes in a name, drops a byte order mark before one, and reads none of
/// these names in another case. A key in the URL wins over one in
/// `X-Goog-Api-Key`.
pub const PARAMETERS: &[&str] = &[
    "access_token",
    "bearer_token",
    "oauth_token",
    "key",
    "$key",
    "$ct",
    "$httpHeaders",
    "$req",
];

/// The paths on [`KEY_HOSTS`] that take a batch, as Google answered on
/// 2026-12-27. Each part of a batch's body is a whole request, and one's own
/// `Authorization` or `access_token` wins over the key outside. The two upload
/// paths reach the same reader, which failed on each batch tried. Google
/// decodes escapes in a path, takes a backslash as a slash, and drops extra
/// slashes. It answers 404 to `/batch` in another case, and to a path below
/// it.
pub const PATHS: &[&str] = &["/batch", "/upload/batch", "/resumable/upload/batch"];

/// The headers that bring a credential to [`KEY_HOSTS`] in a resumable or a
/// multipart upload, as Google answered on 2026-12-29. Each wins over the key
/// in `X-Goog-Api-Key`. It ignores `X-Api-Key` after the same prefix, and a
/// prefix that comes twice.
pub const REFUSED_HEADERS: &[&str] = &[
    "X-Goog-Upload-Header-Authorization",
    "X-Goog-Upload-Header-X-Goog-Api-Key",
];

/// The types of a body that can hold a form, whose `key` or `$key` wins over
/// the key in `X-Goog-Api-Key` on [`KEY_HOSTS`], as Google answered on
/// 2026-12-29. It reads a body as a form when the form's type is anywhere in
/// the first `Content-Type`, in any case, or in the
/// `X-Goog-Upload-Header-Content-Type` or `X-Goog-Upload-Content-Type` of an
/// upload with no `Content-Type`. It reads the first part of a multipart
/// upload as a form when the part has that type, and the first `Content-Type`
/// starts with `multipart/`, in any case.
pub const VALUES: &[&str] = &["application/x-www-form-urlencoded", "multipart/"];

/// The hosts Antigravity connects to for its model API and Google sign-in.
/// `generativelanguage.googleapis.com` serves the Gemini API key path;
/// `oauth2.googleapis.com` and `www.googleapis.com` handle Google OAuth token
/// exchange and userinfo; `aicode.googleapis.com`,
/// `businessaicode.googleapis.com`, and `daily-cloudcode-pa.googleapis.com`
/// serve Google-account sign-in and model requests. Telemetry
/// (`play.googleapis.com`), plugin marketplace manifests (`www.gstatic.com`),
/// and profile avatars (`lh3.googleusercontent.com`) are left out so a closed
/// network denies them.
pub const HOSTS: &[&str] = &[
    "aicode.googleapis.com",
    "businessaicode.googleapis.com",
    "daily-cloudcode-pa.googleapis.com",
    "generativelanguage.googleapis.com",
    "oauth2.googleapis.com",
    "www.googleapis.com",
];

/// The 16-byte header at the start of every SQLite 3 database file.
const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";

/// The ID of the Antigravity conversation in the file named `name` in
/// [`SESSIONS`], whose first bytes are `head`. Antigravity stores each
/// conversation as `<uuid>.db`, a WAL-mode SQLite 3 database.
pub fn session(name: &[u8], head: &[u8]) -> Option<String> {
    let id = name.strip_suffix(b".db").filter(|id| super::uuid(id))?;
    if !head.starts_with(SQLITE_HEADER) {
        return None;
    }
    std::str::from_utf8(id).ok().map(str::to_owned)
}

/// The variables every run of Antigravity gets: [`DISABLE_AUTO_UPDATE`].
pub fn environment() -> Vec<(String, String)> {
    vec![(DISABLE_AUTO_UPDATE.to_owned(), "true".to_owned())]
}

/// The files the adapter puts in the configuration layer, by guest path:
/// `SYSTEM`'s values in [`INSTRUCTIONS`], if there are any, then [`SETTINGS`]
/// with onboarding done and `/home/agent` trusted.
pub fn files(system: &[Vec<u8>]) -> Vec<(&'static str, Vec<u8>)> {
    let mut files = Vec::new();
    if !system.is_empty() {
        files.push((INSTRUCTIONS, super::system(system)));
    }
    files.push((SETTINGS, settings("/home/agent", false)));
    files
}

/// What [`SETTINGS`] holds for a run starting in `directory`: onboarding
/// marked complete, `directory` (normalized) listed in `trustedWorkspaces`,
/// and with `api_key` (`AUTH key`), `"modelProvider": "gemini"` so
/// Antigravity uses `GEMINI_API_KEY` instead of starting Google sign-in.
pub fn settings(directory: &str, api_key: bool) -> Vec<u8> {
    let mut members = Vec::new();
    if api_key {
        members.push((
            "modelProvider".to_owned(),
            Value::String("gemini".to_owned()),
        ));
    }
    members.push(("onboardingComplete".to_owned(), Value::Bool(true)));
    members.push((
        "trustedWorkspaces".to_owned(),
        Value::Array(vec![Value::String(normalized(directory))]),
    ));
    let state = Value::Object(members);
    format!("{}\n", json::text(&state, Layout::Indented)).into_bytes()
}

/// `state`, Antigravity's settings as [`SETTINGS`] holds it, with what a run
/// adds to it, or `None` when it holds that already, or isn't a JSON object
/// whose `trustedWorkspaces`, if present, is an array. The run ensures
/// `onboardingComplete` is `true`, trusts `directory` (normalized), sets
/// `modelProvider` when `run` sets it, and clears `"modelProvider": "gemini"`
/// when `run` omits it so switching a persisted home off `AUTH key` doesn't
/// keep it on the API-key provider.
pub fn added(state: &[u8], run: &[u8], directory: &str) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(state).ok()?;
    let mut state = json::parse(text)?;
    let after = &text[text.trim_ascii_end().len()..];
    let provider = (std::str::from_utf8(run).ok())
        .and_then(json::parse)
        .and_then(|run| run.get("modelProvider")?.as_str().map(str::to_owned));
    let Value::Object(members) = &mut state else {
        return None;
    };
    let mut changed = false;
    if let Some(provider) = provider {
        let current = super::json_member(members, "modelProvider", Value::Null);
        let wanted = Value::String(provider);
        changed |= *current != wanted;
        *current = wanted;
    } else if members
        .iter()
        .rposition(|(k, _)| k == "modelProvider")
        .is_some_and(|i| members[i].1.as_str() == Some("gemini"))
    {
        members.retain(|(k, _)| k != "modelProvider");
        changed = true;
    }
    let onboarding = super::json_member(members, "onboardingComplete", Value::Null);
    changed |= *onboarding != Value::Bool(true);
    *onboarding = Value::Bool(true);
    let Value::Array(trusted) =
        super::json_member(members, "trustedWorkspaces", Value::Array(Vec::new()))
    else {
        return None;
    };
    let path = Value::String(normalized(directory));
    if !trusted.contains(&path) {
        trusted.push(path);
        changed = true;
    }
    changed.then(|| format!("{}{after}", json::text(&state, Layout::Indented)).into_bytes())
}

/// The effective `MODE` for this version of Antigravity and `auth`, and a
/// build warning when `MODE auto` falls back to `edit`'s settings because
/// Antigravity refuses `auto` with `AUTH key`.
pub fn mode(version_text: &str, mode: Mode, auth: Option<Auth>) -> (Mode, Option<String>) {
    if mode == Mode::Auto && auth == Some(Auth::Key) {
        let warning = format!(
            "Antigravity {version_text} doesn't support `MODE auto` with `AUTH key`, so it uses \
             `edit`'s settings"
        );
        return (Mode::Edit, Some(warning));
    }
    (mode, None)
}

/// The level this version of Antigravity gets for `effort`, and a warning
/// when that isn't the level asked for. Antigravity 1.5.30 accepts all five
/// `EFFORT` levels (`low`, `medium`, `high`, `xhigh`, `max`).
pub fn effort(_version_text: &str, effort: Effort) -> (&'static str, Option<String>) {
    (effort.name(), None)
}

/// The level that the model's name `model` ends in, as
/// `gemini-3.8-flash-medium` does, when that isn't `effort`. Antigravity
/// 1.5.30 reads the name in any case, and gives such a pair a meaning for each
/// way to start it: a headless run fails, an interactive run uses the default
/// model, and a session uses `effort`.
pub fn other_level(model: &str, effort: Effort) -> Option<&'static str> {
    let (_, end) = model.rsplit_once('-')?;
    let named =
        (Effort::ALL.iter().copied()).find(|&level| level.name().eq_ignore_ascii_case(end))?;
    (named != effort).then(|| named.name())
}

/// What [`MODE_SETTINGS`] holds for an interactive or headless run starting in
/// `directory` with `workspace` directories from [`super::workspace`], from
/// SPEC.md's `MODE` table. Every key is set explicitly so neither a persisted
/// user `settings.json` nor a project `.agents/settings.json` can keep another
/// mode or permission rule.
///
/// For `auto` (when not falling back to `edit`), Antigravity applies its own
/// sandbox and reviewer per turn while `agentMode` is `"auto"`, and only
/// `toolPermission: "strict"` overrides Auto mode; setting
/// `enableTerminalSandbox: false` and `toolPermission: "request-review"` keeps
/// Antigravity's defaults so a runtime refusal of `auto` behaves like `ask`.
pub fn mode_settings(
    version_text: &str,
    mode: Mode,
    auth: Option<Auth>,
    directory: &str,
    workspace: &[&str],
) -> Vec<u8> {
    let (effective, _) = self::mode(version_text, mode, auth);
    let agent_mode = match effective {
        Mode::Read | Mode::Ask | Mode::Full => "",
        Mode::Edit => "accept-edits",
        Mode::Auto => "auto",
    };
    let sandbox = matches!(effective, Mode::Read | Mode::Edit);
    let tool_permission = match effective {
        Mode::Read | Mode::Edit => "proceed-in-sandbox",
        Mode::Ask | Mode::Auto | Mode::Full => "request-review",
    };
    let allow = match effective {
        Mode::Edit => {
            let mut dirs = Vec::new();
            for dir in std::iter::once(directory).chain(workspace.iter().copied()) {
                let norm = normalized(dir);
                if !dirs.contains(&norm) {
                    dirs.push(norm);
                }
            }
            dirs.into_iter()
                .map(|dir| Value::String(format!("write_file({dir})")))
                .collect()
        }
        _ => Vec::new(),
    };
    let deny = match effective {
        Mode::Read => vec![Value::String("write_file(*)".to_owned())],
        _ => Vec::new(),
    };
    let permissions = Value::Object(vec![
        ("allow".to_owned(), Value::Array(allow)),
        ("ask".to_owned(), Value::Array(Vec::new())),
        ("deny".to_owned(), Value::Array(deny)),
    ]);
    let state = Value::Object(vec![
        ("agentMode".to_owned(), Value::String(agent_mode.to_owned())),
        ("allowNonWorkspaceAccess".to_owned(), Value::Bool(false)),
        ("enableTerminalSandbox".to_owned(), Value::Bool(sandbox)),
        ("permissions".to_owned(), permissions),
        (
            "toolPermission".to_owned(),
            Value::String(tool_permission.to_owned()),
        ),
    ]);
    format!("{}\n", json::text(&state, Layout::Indented)).into_bytes()
}

/// [`MODE_SETTINGS`] when `directory` resolves through a symlink in the guest:
/// in `edit` mode (`agentMode == "accept-edits"`), adds
/// `write_file(<normalized>)` to `permissions.allow` if not already present,
/// or returns `None` when nothing changed.
pub fn mode_settings_added(contents: &[u8], directory: &str) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(contents).ok()?;
    let mut state = json::parse(text)?;
    let after = &text[text.trim_ascii_end().len()..];
    if state.get("agentMode").and_then(Value::as_str) != Some("accept-edits") {
        return None;
    }
    let Value::Object(members) = &mut state else {
        return None;
    };
    let Value::Object(permissions) =
        super::json_member(members, "permissions", Value::Object(Vec::new()))
    else {
        return None;
    };
    let Value::Array(allow) = super::json_member(permissions, "allow", Value::Array(Vec::new()))
    else {
        return None;
    };
    let rule = Value::String(format!("write_file({})", normalized(directory)));
    if allow.contains(&rule) {
        return None;
    }
    allow.push(rule);
    Some(format!("{}{after}", json::text(&state, Layout::Indented)).into_bytes())
}

/// The arguments after `agy` for an interactive or headless run: `--model`,
/// `--effort`, the mode's flags, and `--settings` pointing at
/// [`MODE_SETTINGS`]. `model` is passed unchanged. Without a model or an
/// effort, Antigravity uses its own default.
pub fn arguments(
    version_text: &str,
    model: Option<&str>,
    effort: Option<Effort>,
    mode: Mode,
    auth: Option<Auth>,
) -> Vec<String> {
    let mut arguments = Vec::new();
    if let Some(model) = model {
        arguments.extend(["--model".to_owned(), model.to_owned()]);
    }
    if let Some(effort) = effort {
        let (level, _) = self::effort(version_text, effort);
        arguments.extend(["--effort".to_owned(), level.to_owned()]);
    }
    let (effective, _) = self::mode(version_text, mode, auth);
    match effective {
        Mode::Read => arguments.push("--sandbox".to_owned()),
        Mode::Ask => {}
        Mode::Edit => {
            arguments.extend([
                "--mode".to_owned(),
                "accept-edits".to_owned(),
                "--sandbox".to_owned(),
            ]);
        }
        Mode::Auto => arguments.extend(["--mode".to_owned(), "auto".to_owned()]),
        Mode::Full => arguments.push("--dangerously-skip-permissions".to_owned()),
    }
    arguments.extend(["--settings".to_owned(), MODE_SETTINGS.to_owned()]);
    arguments
}

/// The arguments after `agy` for a session (`agy acp`), with
/// `--dangerously-skip-permissions` for `full` and `--add-dir` for each
/// directory in `directories`. `agy acp` takes no `--mode`, `--model`, or
/// `--effort` flags, and ignores `agentMode` in settings files, so every other
/// mode, `MODEL`, and `EFFORT` go through [`session_driver`].
pub fn session_arguments(
    version_text: &str,
    mode: Mode,
    auth: Option<Auth>,
    directories: &[&str],
) -> Vec<String> {
    let mut arguments = vec!["acp".to_owned()];
    let (effective, _) = self::mode(version_text, mode, auth);
    if effective == Mode::Full {
        arguments.push("--dangerously-skip-permissions".to_owned());
    }
    arguments.extend(workspace(directories));
    arguments
}

/// The arguments after `agy` for the ACP server that replays a run from
/// [`SESSIONS`]. `agy acp` 1.5.30 starts the MCP servers in the `config` of
/// its `--gemini-dir` once a client authenticates, so the replay gets one that
/// isn't there, and that nothing can make under `/proc`.
/// `--app-data-dir` takes only a path relative to it, and names the directory
/// that holds [`SESSIONS`] and [`SETTINGS`].
pub(super) const REPLAY_ARGUMENTS: &[&str] = &[
    "acp",
    "--gemini-dir=/proc/ap-replay",
    "--app-data-dir=../../home/agent/.gemini/antigravity-cli",
];

/// What [`guest::session::PassThrough`] needs for a session of Antigravity:
/// `authenticate` with [`AUTH_KEY_METHOD`] under `AUTH key`, `session/set_mode`
/// for every mode except `full` (`default` for `read` and `ask`, `accept-edits`
/// for `edit` and for `auto`'s fallback under `AUTH key`, and `auto` for `auto`
/// where the session offers it), `session/set_config_option` for `model` and
/// `thought_level` in that order, driver-side `reject_once` under
/// `MODE read`, and the servers that [`CONFIG_DIR`] names, the user's and
/// each plugin's, to wait for in [`MCP_STARTED`], because Antigravity 1.5.30
/// starts them on its own and answers `session/new` before they have started.
pub fn session_driver(
    version_text: &str,
    model: Option<&str>,
    effort: Option<Effort>,
    mode: Mode,
    auth: Option<Auth>,
) -> PassThroughConfig {
    let (effective, _) = self::mode(version_text, mode, auth);
    let session_mode = match effective {
        Mode::Read | Mode::Ask => Some("default".to_owned()),
        Mode::Edit => Some("accept-edits".to_owned()),
        Mode::Auto => Some("auto".to_owned()),
        Mode::Full => None,
    };
    let mut config_options = Vec::new();
    if let Some(model) = model {
        config_options.push(ConfigSetting {
            key: ConfigKey::Category("model".to_owned()),
            value: model.to_owned(),
        });
    }
    if let Some(effort) = effort {
        let (level, _) = self::effort(version_text, effort);
        config_options.push(ConfigSetting {
            key: ConfigKey::Category("thought_level".to_owned()),
            value: level.to_owned(),
        });
    }
    PassThroughConfig {
        auth_method: (auth == Some(Auth::Key)).then(|| AUTH_KEY_METHOD.to_owned()),
        mode: session_mode,
        config_options,
        reject_permissions: effective == Mode::Read,
        servers: Some(servers()),
        signed_out_error: None,
    }
}

/// Where Antigravity lists its MCP servers, and shows each that it started.
fn servers() -> Servers {
    Servers {
        config: CONFIG_DIR.to_owned(),
        started: MCP_STARTED.to_owned(),
    }
}

/// The MCP servers whose hold on the first prompt the guest ends in a headless
/// run, as [`guest::held`] says, or `None` for other runs. A session's driver
/// waits for them, and an interactive run doesn't.
pub(super) fn held_servers(taking: Taking) -> Option<Servers> {
    (taking == Taking::Headless).then(servers)
}

/// The directory in [`PLUGINS`] of the plugin named `name`, which
/// Antigravity names after the plugin.
pub fn plugin_dir(name: &str) -> String {
    name.to_owned()
}

/// The path in the guest of the plugin named `name`.
pub fn plugin_root(name: &str) -> String {
    format!("{PLUGINS}/{}", plugin_dir(name))
}

/// Where Antigravity reads the MCP servers of the plugin named `name`.
pub fn plugin_mcp_config(name: &str) -> String {
    format!("{}/mcp_config.json", plugin_root(name))
}

/// What [`MCP_CONFIG`] holds for `servers`, in their order, in Antigravity's
/// `mcp_config.json` shape: `command` (with optional `args`, `cwd`, and `env`)
/// for a stdio server, and `serverUrl` (with optional `headers`) for an HTTP
/// server. Antigravity 1.5.30 honors `cwd` natively and has neither `sse` nor
/// `ws`, so a server whose transport [`super::missing_transport`] names is left
/// out. A server with a [`super::tool_limit`] gets it in whole seconds as
/// `timeoutSeconds`, replacing Antigravity's 180-second limit.
///
/// Values keep `${VAR}` references as written here; the adapter expands them
/// against the guest environment via [`expand_mcp`] at every run's start.
pub fn mcp(servers: &[Server]) -> Vec<u8> {
    let entries: Vec<(String, Value)> = (servers.iter())
        .filter_map(|server| {
            let mut fields = match &server.transport {
                Transport::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                } => {
                    let mut fields = vec![("command".to_owned(), Value::String(command.clone()))];
                    if !args.is_empty() {
                        let args = args.iter().cloned().map(Value::String).collect();
                        fields.push(("args".to_owned(), Value::Array(args)));
                    }
                    if let Some(cwd) = cwd {
                        fields.push(("cwd".to_owned(), Value::String(cwd.clone())));
                    }
                    if !env.is_empty() {
                        let env = env
                            .iter()
                            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                            .collect();
                        fields.push(("env".to_owned(), Value::Object(env)));
                    }
                    fields
                }
                Transport::Http { url, headers } => {
                    let mut fields = vec![("serverUrl".to_owned(), Value::String(url.clone()))];
                    if !headers.is_empty() {
                        let headers = headers
                            .iter()
                            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                            .collect();
                        fields.push(("headers".to_owned(), Value::Object(headers)));
                    }
                    fields
                }
                Transport::Sse { .. } | Transport::WebSocket { .. } => return None,
            };
            if let Some(limit) = super::tool_limit(server) {
                fields.push((
                    "timeoutSeconds".to_owned(),
                    Value::Number(limit.as_secs().to_string()),
                ));
            }
            Some((server.name.clone(), Value::Object(fields)))
        })
        .collect();
    let root = Value::Object(vec![("mcpServers".to_owned(), Value::Object(entries))]);
    format!("{}\n", json::text(&root, Layout::Indented)).into_bytes()
}

/// Expands `${VAR}` and `${VAR:-default}` references in [`MCP_CONFIG`], or in
/// a plugin's [`plugin_mcp_config`], against `env`, returning the updated JSON
/// when any value changed, or `None` when nothing changed or `contents` isn't
/// a valid `mcp_config.json` object. Each reference in `left`, such as
/// `${PLUGIN_ROOT}`, stays as written.
///
/// Antigravity 1.5.30 expands no `${VAR}` in [`MCP_CONFIG`], and only
/// [`super::plugin::AGENT_PLUGINS_VARIABLES`] in a plugin's, so `ap run`
/// runs this once the guest environment (including `ENV` values and hidden
/// `SECRET` placeholders) is assembled, before starting the guest.
pub fn expand_mcp(contents: &[u8], env: &[(Vec<u8>, Vec<u8>)], left: &[&str]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(contents).ok()?;
    let mut root = json::parse(text)?;
    let after = &text[text.trim_ascii_end().len()..];
    let Value::Object(top) = &mut root else {
        return None;
    };
    let servers = top
        .iter_mut()
        .rfind(|(key, _)| key == "mcpServers")
        .and_then(|(_, value)| match value {
            Value::Object(servers) => Some(servers),
            _ => None,
        })?;
    let lookup = |name: &str| -> Option<&str> {
        env.iter()
            .rev()
            .find(|(k, _)| k.as_slice() == name.as_bytes())
            .and_then(|(_, v)| std::str::from_utf8(v).ok())
    };
    let mut changed = false;
    for (_, server) in servers.iter_mut() {
        let Value::Object(fields) = server else {
            continue;
        };
        for (key, value) in fields.iter_mut() {
            match (key.as_str(), value) {
                ("command" | "cwd" | "serverUrl" | "url", Value::String(text)) => {
                    changed |= expand_string(text, lookup, left);
                }
                ("args", Value::Array(items)) => {
                    for item in items.iter_mut() {
                        if let Value::String(text) = item {
                            changed |= expand_string(text, lookup, left);
                        }
                    }
                }
                ("env" | "headers", Value::Object(pairs)) => {
                    for (_, pair_value) in pairs.iter_mut() {
                        if let Value::String(text) = pair_value {
                            changed |= expand_string(text, lookup, left);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    changed.then(|| format!("{}{after}", json::text(&root, Layout::Indented)).into_bytes())
}

/// Replaces `${VAR}` and `${VAR:-default}` references in `text`, except those
/// in `left`, in a single pass using `lookup`, returning whether `text`
/// changed.
fn expand_string<'a>(
    text: &mut String,
    lookup: impl Fn(&str) -> Option<&'a str>,
    left: &[&str],
) -> bool {
    let expanded = super::with_references(text, |whole, name, default| {
        let value = lookup(name);
        (!left.contains(&whole))
            .then(|| match default {
                Some(default) => value.filter(|value| !value.is_empty()).unwrap_or(default),
                None => value.unwrap_or_default(),
            })
            .map(str::to_owned)
    });
    let changed = expanded != *text;
    *text = expanded;
    changed
}

/// Whether `AUTH login` also holds Antigravity's session history.
pub(super) const SIGN_IN_HOLDS_HISTORY: bool = false;
/// How a run of Antigravity locks its session history.
pub(super) const SESSION_LOCK: SessionLock = SessionLock::Directory("an Antigravity agent");
/// Where `ap run --resume` finds an Antigravity session to resume.
pub(super) const SESSION_RESUME: SessionResume = SessionResume::Host;
/// Empty directories the image holds for Antigravity's configuration, so a run
/// can always place `mcp_config.json` there (including an empty one under
/// `PERSIST home` after MCP lines are removed).
pub(super) const CONFIG_DIRS: &[&str] = &[CONFIG_DIR];

/// Antigravity has no unsupported locked versions.
pub(super) fn unsupported(_version: &str) -> Option<String> {
    None
}

/// The warning for an `EFFORT` that Antigravity at `version_text` doesn't take.
pub(super) fn effort_warning(version_text: &str, value: Effort) -> Option<String> {
    effort(version_text, value).1
}

/// The warning for a `MODE` that Antigravity at `version_text` doesn't support
/// with `auth`.
pub(super) fn mode_warning(version_text: &str, value: Mode, auth: Option<Auth>) -> Option<String> {
    mode(version_text, value, auth).1
}

/// What `ap build` installs into the harness layer for Antigravity: its
/// executable from the `.tar.gz` release archive.
pub(super) fn install(locked: &Locked) -> Vec<InstallFile<'_>> {
    vec![super::main_install(
        locked,
        BINARY,
        DownloadFormat::TarGz(ARCHIVE_MEMBER),
    )]
}

/// The transcript directory the guest reads after a headless run, or `None`
/// for other runs.
pub(super) fn transcripts(taking: Taking) -> Option<&'static str> {
    (taking == Taking::Headless).then_some(TRANSCRIPTS)
}

/// The arguments that resume the Antigravity session `id`.
pub(super) fn resume_arguments(id: &str) -> Vec<String> {
    vec!["--resume".to_owned(), id.to_owned()]
}

/// Prepares Antigravity's per-run files: [`MODE_SETTINGS`] outside sessions,
/// and expanded [`MCP_CONFIG`] and plugin MCP files against the guest
/// environment. Leaves `prompt` to the guest.
pub(super) fn prepare_run(
    context: &RunContext<'_>,
    prompt: Option<Vec<u8>>,
) -> Result<PreparedRun, String> {
    let mut files = Vec::new();
    if context.taking != Taking::Session {
        files.push((
            MODE_SETTINGS.to_owned(),
            mode_settings(
                context.version,
                context.settings.mode,
                context.auth,
                context.directory,
                context.workspace,
            ),
        ));
    }
    // Antigravity expands almost no `${VAR}` in its MCP files, so expand each
    // here against the guest's environment and place it at every run's start
    // (over any persisted home via `from_image`).
    let mut guest_env: Vec<(Vec<u8>, Vec<u8>)> = context
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    guest::agent::name_bundle(&mut guest_env);
    if context.settings.os == Os::Desktop {
        guest::agent::name_display(&mut guest_env);
    }
    if let Some(raw) = (context.configured)(MCP_CONFIG)? {
        let expanded = expand_mcp(&raw, &guest_env, &[]).unwrap_or(raw);
        files.push((MCP_CONFIG.to_owned(), expanded));
    } else if context.keeps_home {
        files.push((MCP_CONFIG.to_owned(), mcp(&[])));
    }
    let plugin_files = plugin_mcp(context.root, context.layers, &guest_env)
        .map_err(|error| format!("can't read a plugin's MCP servers: {error}"))?;
    files.extend(plugin_files);
    Ok(PreparedRun {
        files,
        env: Vec::new(),
        prompt,
        adapter_prompt: None,
    })
}

/// The MCP file of each plugin in the agent's `layers` in the store at `root`
/// that has a variable for `ap` to expand for Antigravity, by guest path, with
/// each one expanded against `env`.
fn plugin_mcp(
    root: &Path,
    layers: &[::store::Layer],
    env: &[(Vec<u8>, Vec<u8>)],
) -> io::Result<Vec<(String, Vec<u8>)>> {
    let store = ::store::Layers::new(root);
    let mut files = Vec::new();
    for layer in (layers.iter()).filter(|layer| layer.instruction.starts_with("PLUGIN ")) {
        let mut image = store.open(&layer.digest)?;
        let names = erofs::read_dir(&mut image, PLUGINS.as_bytes())?;
        for name in names.into_iter().flatten() {
            let path = plugin_mcp_config(&String::from_utf8_lossy(&name));
            let raw = erofs::read_file(&mut image, path.as_bytes())?;
            let left = &super::plugin::AGENT_PLUGINS_VARIABLES;
            let expanded = raw.and_then(|raw| expand_mcp(&raw, env, left));
            files.extend(expanded.map(|expanded| (path, expanded)));
        }
    }
    Ok(files)
}

/// The arguments after `agy` for a run at `version`, up to the prompt.
pub(super) fn run_arguments(
    settings: &Settings,
    auth: Option<Auth>,
    version_text: &str,
    taking: Taking,
    directories: &[&str],
    resumed: Option<&str>,
) -> Vec<String> {
    if taking == Taking::Session {
        return session_arguments(version_text, settings.mode, auth, directories);
    }
    let mut argv = arguments(
        version_text,
        settings.model.as_deref(),
        settings.effort,
        settings.mode,
        auth,
    );
    argv.extend(workspace(directories));
    if let Some(id) = resumed {
        argv.extend(resume_arguments(id));
    }
    // `--` keeps an interactive prompt starting with `-` from reading as a
    // flag. `-p` takes the prompt as its own flag value, so it comes last
    // before the prompt.
    match taking {
        Taking::Interactive => argv.push("--".to_owned()),
        Taking::Headless => argv.push("-p".to_owned()),
        Taking::Session => unreachable!(),
    }
    argv
}

/// Antigravity runs its command line directly, with no wrapper.
pub(super) fn finish_argv(argv: Vec<String>) -> Vec<Vec<u8>> {
    super::argv_bytes(argv)
}

/// The arguments that add `directories`, from [`super::workspace`], to the
/// workspace: `--add-dir` before each.
pub fn workspace(directories: &[&str]) -> Vec<String> {
    directories
        .iter()
        .flat_map(|directory| ["--add-dir".to_owned(), (*directory).to_owned()])
        .collect()
}

/// `directory` as an absolute normalized path, with `.` and `..` resolved and
/// no trailing slash unless it is `/`.
fn normalized(directory: &str) -> String {
    let parts = super::parts(directory);
    match parts.is_empty() {
        true => "/".to_owned(),
        false => format!("/{}", parts.join("/")),
    }
}

/// The most bytes of a rule file, including `~/.gemini/AGENTS.md`, that
/// Antigravity 1.5.30 reads before truncating on a line boundary: 24,000 bytes
/// (24 KB), as its embedded Workspace Rules guide states. The adapter's
/// `settings.json` and `/etc/antigravity-settings.json` don't change it.
pub const SYSTEM_MAX_BYTES: usize = 24_000;

/// Where Antigravity stops reading [`INSTRUCTIONS`]: [`SYSTEM_MAX_BYTES`].
pub fn system_limit(_version: Option<&str>) -> SystemLimit {
    SystemLimit::Bytes(SYSTEM_MAX_BYTES)
}

/// When Antigravity loads `part`: `SYSTEM` (always-on global rule) and
/// `PROMPT` in full at start; skills and subagents by name and description at
/// start and body on use; MCP servers at connect time. Antigravity takes no
/// commands.
pub fn loading(part: ContextPart) -> Option<Loading> {
    match part {
        ContextPart::System | ContextPart::Prompt => Some(Loading::Start),
        ContextPart::Skill | ContextPart::Subagent => Some(Loading::SummaryAtStart),
        ContextPart::Command => None,
        ContextPart::McpServer => Some(Loading::Runtime),
    }
}

/// The server name Antigravity uses in `mcp_<server>_<tool>`:
/// `<plugin>_<server>` for a plugin's server (as
/// [`guest::session::plugin_server`] names it, sanitizing only `<plugin>`)
/// and `<server>` as written for an `MCP` server.
pub fn mcp_server_name(plugin: Option<&str>, server: &str) -> String {
    match plugin {
        Some(plugin) => guest::session::plugin_server(plugin, server),
        None => server.to_owned(),
    }
}

/// The tool name Antigravity exposes when loading `tool` of `server` eagerly.
pub fn mcp_tool_name(plugin: Option<&str>, server: &str, tool: &str) -> String {
    format!("mcp_{}_{tool}", mcp_server_name(plugin, server))
}

/// Checks an allowed tool written in Antigravity's `mcp_<server>_<tool>` form
/// against `registered` and `offered`. Tools starting with `mcp__` are in
/// Claude Code / Codex form, not Antigravity's, and are ignored.
pub(super) fn check_mcp_tool(
    tool: &str,
    registered: &BTreeSet<String>,
    offered: mcp::Offered,
) -> Option<super::McpToolIssue> {
    let rest = super::strip_tool_rule(tool).strip_prefix("mcp_")?;
    let candidates: Vec<(&str, Option<&str>)> = super::single_underscore_candidates(rest)
        .into_iter()
        .map(|(server, tool)| (server, Some(tool)))
        .collect();
    super::evaluate_mcp_candidates(&candidates, registered, offered)
}
