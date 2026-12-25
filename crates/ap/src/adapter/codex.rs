//! The Codex adapter.
//!
//! Its files are the global instructions from `SYSTEM`, and the user
//! configuration, which turns the update check off and records the one-time
//! screen reader probe as done, as Codex does after its first start. Its
//! command line sets the model, the effort, and the mode every time it starts
//! the harness, with flags and `-c` overrides, so neither a project's
//! configuration nor an earlier session can pick others. With `AUTH key`,
//! each run also gets a sign-in that holds the placeholder.
//!
//! What each version accepts was read from the published releases, by giving
//! each an option or a value it refuses:
//!
//! | Versions | Changes |
//! |---|---|
//! | before 0.137.0 | `codex exec` asks no reviewer, so a headless `auto` is denied what it would review |
//! | 0.137.0 | `model_reasoning_effort` takes `low` to `xhigh`, and `approvals_reviewer` takes `auto_review` |
//! | 0.138.0 | `model_reasoning_effort` takes `max` |
//! | 0.145.0 | `[agents]` takes `default_subagent_reasoning_effort` |
//! | 0.147.0 | `codex exec` has `--approve-for-me` |
//! | 0.151.0 | the configuration takes `mcp_optional_startup_grace_ms` |
//! | 0.152.0 | an MCP server's name can have `:`, `@`, `/`, and `.` |
//! | 0.156.0 | the interactive `codex` has `--no-daemon`, and `[auto_review]` takes `experimental_policy_template` |
//! | 0.157.0 | `[auto_review]` takes `extra_policy` |
//! | 0.160.0 | `[auto_review]` takes `experimental_conversation_history_prompt` |
//! | 0.169.0 | `[auto_review]` no longer takes `extra_policy` or `experimental_policy_template` |
//!
//! A trusted project's `.codex/config.toml` can't select a profile: Codex
//! 0.137.0, 0.147.0, 0.156.0, and 0.169.0 ignore its `profile` and
//! `profiles` keys. Each still applies its
//! `sandbox_workspace_write.writable_roots` despite the other overrides, so
//! the adapter empties that list too.
//!
//! A trusted project's `[auto_review]` text reaches the reviewer's prompt,
//! and can change its verdict. In `auto`, the adapter sets each of those
//! keys the version takes to an empty string, which Codex reads as unset.
//! A trusted project's `model_catalog_json` can still give the reviewer its
//! policy on 0.169.0, because an unset `policy` falls back to the catalog's.
//!
//! A project's `features.guardian_approval = false` also applies. Codex
//! 0.169.0 still sends sandbox escalations and MCP tool calls to the reviewer
//! then, but its source skips the reviewer on other paths, so in `auto` the
//! adapter turns the feature on, as it is by default.
//!
//! A trusted project's `[features.guardianv2]` turns on a classifier, and
//! sets its instructions and the score under which Codex approves an action
//! without asking the reviewer. With `review_threshold = 1.0`, Codex 0.169.0
//! and 0.172.0 applied a patch outside the workspace with no review. So in
//! `auto` the adapter turns the feature off, as it is by default, and the
//! table goes with it. Codex 0.146.0 and later know the feature, and none
//! from 0.137.0 to 0.172.0 warns about the override. A trusted project's
//! `model_catalog_json` can still turn the classifier on, with its own
//! threshold and instructions, because a catalog's `guardian` policy skips
//! the feature.
//!
//! A trusted project's `agents.default_subagent_reasoning_effort` sets the
//! effort a subagent starts with, in place of the parent's, so the adapter
//! sets it to the level of `EFFORT`. Codex 0.144.6 and older read the key as
//! an agent role, and refuse to start. Codex checks that level against the
//! model's metadata, as it does any level asked for a subagent, and refuses
//! the subagent when the level isn't listed, as for a model Codex doesn't
//! know. A role still sets its own effort, from the role's file in the
//! project's `.codex/agents` or `[agents]`, because a role in a higher layer
//! can't take away a lower layer's file. So can the model, when it starts
//! the subagent.
//!
//! Codex runs a hook, from a project or a plugin, only once you trust its
//! exact definition, and keeps that trust in `~/.codex`, which a run
//! discards. Without that trust, an interactive Codex 0.171.0 asks about the
//! hook before its prompt, and `codex exec` skips it. So the adapter passes
//! `--dangerously-bypass-hook-trust`, which Codex 0.137.0 to 0.171.0 take
//! for both. Codex then shows a warning that the flag is on. `codex
//! app-server` takes only `-c` overrides, and refuses `bypass_hook_trust`
//! as one, so a session's driver sets that key in the configuration of the
//! thread it starts, which Codex 0.171.0 takes.
//!
//! An interactive Codex 0.169.0 without `-c` overrides uses a background
//! server, which installs a package of its own and updates it. An
//! interactive run passes `--no-daemon` wherever the version has it.
//!
//! Older versions differ more: before 0.115.0 there is no reviewer, before
//! 0.59.0 no `xhigh`, before 0.39.0 the configuration is refused, and before
//! 0.15.0 `SYSTEM` would go to another file. So the adapter starts at
//! 0.137.0, where every mode means what SPEC.md says.

use std::collections::{BTreeMap, BTreeSet};

use agentfile::{Auth, Effort, Mode, Settings};
use extensions::json;
use extensions::mcp::{Server, Transport};
use guest::session::SERVERS_WITHIN;

use super::{
    ContextPart, DownloadFormat, InstallFile, Loading, PreparedRun, RunContext, SessionLock,
    SessionResume, SystemLimit, Taking, version,
};
use crate::lock::{Companion, Locked};

/// The command name in `/usr/local/bin` that the adapter starts.
pub const BINARY: &str = "codex";

/// Where `SYSTEM` goes.
pub const INSTRUCTIONS: &str = "/home/agent/.codex/AGENTS.md";
/// Where Codex keeps its sign-in. With `AUTH key`, a run writes it, with
/// what [`signed_in`] gives.
pub const SIGNED_IN: &str = "/home/agent/.codex/auth.json";
/// Where Codex reads your user skills, each in a directory named after it,
/// as <https://learn.chatgpt.com/docs/build-skills> says. Codex 0.137.0 and
/// 0.171.0 read it in `$HOME/.agents/skills`, and the deprecated
/// `$CODEX_HOME/skills` too.
pub const SKILLS: &str = "/home/agent/.agents/skills";
/// The user configuration.
pub const CONFIGURATION: &str = "/home/agent/.codex/config.toml";
/// The file the adapter writes the MCP servers and plugins in: Codex's
/// system configuration, which Codex reads each time it starts, below the user's,
/// as <https://learn.chatgpt.com/docs/config-file/config-basic> says. Codex
/// 0.172.0 reads it. It is outside the agent's home, so a rebuild's servers
/// reach a persisted home.
pub const MCP_CONFIG: &str = "/etc/codex/config.toml";
/// Where Codex keeps the plugins it installed and their data, in
/// [`super::CODEX_HOME_DIRECTORY`].
pub const PLUGIN_STATE: &str = "/home/agent/.codex/plugins";
/// The directory that holds the plugins from `PLUGIN`, each in a directory
/// of its own: where Codex 0.171.0 finds the plugins it installed from the
/// marketplace [`MARKETPLACE`], in `plugins/cache` of its home.
pub const PLUGINS: &str = "/home/agent/.codex/plugins/cache/ap";
/// The marketplace that Codex's configuration names the plugins in
/// [`PLUGINS`] by. `ap` adds no marketplace by that name, so Codex never
/// installs or refreshes them.
pub const MARKETPLACE: &str = "ap";
/// The version Codex 0.171.0 loads a plugin at, before any other, when the
/// plugin has it: `local`, as `DEFAULT_PLUGIN_VERSION` and
/// `active_plugin_version` in `codex-rs/core-plugin-common/src/installed.rs`
/// say at tag `rust-v0.172.0`.
const VERSION: &str = "local";
/// Where the harness layer puts Codex's code-mode host, which Codex runs
/// its tools through: beside Codex, where Codex 0.171.0 looks for it.
pub const CODE_MODE_HOST: &str = "/usr/local/bin/codex-code-mode-host";
/// Where the harness layer puts the bubblewrap that Codex's sandbox runs
/// commands in: where Codex 0.171.0 looks for the one bundled with it, when
/// no `bwrap` is on `PATH`.
pub const BWRAP: &str = "/usr/local/bin/codex-resources/bwrap";

/// Where Codex keeps a file for each session, in a directory for the day it
/// started, and appends to it in place, from SPEC.md's `PERSIST` table.
pub const SESSIONS: &str = "/home/agent/.codex/sessions";
/// How many directories below [`SESSIONS`] Codex keeps a session's file:
/// `<year>/<month>/<day>`.
pub use guest::codex_trace::DEPTH as SESSION_DEPTH;

/// The guest directory and format for following Codex's session files, which
/// it keeps in one place whatever directory it works in.
pub(super) fn session_files() -> guest::protocol::SessionFiles {
    guest::protocol::SessionFiles {
        directory: SESSIONS.into(),
        format: guest::protocol::SessionFormat::Codex,
    }
}

/// The ID of the session in the file named `name`, whose first bytes are
/// `head`, if Codex can resume it in `directory`. The file is
/// `rollout-<time>-<id>.jsonl`, a JSON object on each line. Its first line,
/// whose `type` is `session_meta`, names the session in its payload's `id`
/// and the directory in `cwd`, and what started it in `source`: a word for
/// you, such as `cli` or `exec`, and an object for a subagent, which isn't
/// resumed. Codex 0.172.0 writes that line whole before any other.
pub fn session(name: &[u8], head: &[u8], directory: &str) -> Option<String> {
    let stem = name.strip_prefix(b"rollout-")?.strip_suffix(b".jsonl")?;
    let (time, id) = stem.split_at(stem.len().checked_sub(36)?);
    if !time.ends_with(b"-") || !super::uuid(id) {
        return None;
    }
    let id = std::str::from_utf8(id).ok()?;
    let first = &head[..=head.iter().position(|byte| *byte == b'\n')?];
    let first = super::session_line(first, Some("payload"))?;
    let payload = first.get("payload")?;
    let resumed = first.get("type")?.as_str()? == "session_meta"
        && payload.get("id")?.as_str()? == id
        && payload.get("cwd")?.as_str()? == directory
        && payload.get("source")?.as_str().is_some();
    resumed.then(|| id.to_owned())
}

/// The variable that names the directory of Codex's SQLite database, which
/// holds its goals, memory state, and conversation index.
pub const SQLITE_HOME: &str = "CODEX_SQLITE_HOME";
/// The [`SQLITE_HOME`] of a run with `PERSIST sessions` and no `PERSIST
/// home`: the guest's `/tmp`, which is the run's own and ends with it,
/// because the database's write-ahead log can't be shared between VMs.
pub const RUN_SQLITE_HOME: &str = "/tmp";

/// The variable that names the directory Codex reads its files under.
const HOME: &str = "CODEX_HOME";

/// The variables the adapter keeps, besides the certificate variables.
/// Every run sets [`HOME`]. The adapter writes [`CONFIGURATION`] and
/// [`INSTRUCTIONS`] there, `AUTH key` writes [`SIGNED_IN`], where `AUTH login`
/// keeps its sign-in, and `PERSIST sessions` mounts [`SESSIONS`], so an
/// Agentfile that moved it would lose them all. A run with `PERSIST sessions` sets [`SQLITE_HOME`].
pub const SET: &[&str] = &[HOME, SQLITE_HOME];

/// The variables every run of Codex gets: [`HOME`].
pub fn environment() -> Vec<(String, String)> {
    vec![(HOME.to_owned(), super::CODEX_HOME_DIRECTORY.to_owned())]
}

/// The variables Codex reads for sign-in. Codex 0.169.0 looks for these
/// three before its stored sign-in.
pub const SIGN_IN: &[&str] = &["CODEX_ACCESS_TOKEN", "CODEX_API_KEY", "OPENAI_API_KEY"];

/// The variable that `AUTH key` reads on your host and sets in the guest.
/// `codex exec` 0.169.0 sends it in `Authorization` to `api.openai.com`.
/// An interactive Codex and `codex app-server` don't read it, in 0.137.0 and
/// 0.171.0, so [`SIGNED_IN`] holds it for them.
pub const KEY: &str = "CODEX_API_KEY";
/// The hosts the proxy swaps the key's value in on.
pub const KEY_HOSTS: &[&str] = &["api.openai.com"];

/// The request headers that the proxy may put a hidden secret's value in,
/// from SPEC.md's SECRET section. Codex sends its key in `Authorization`,
/// and other clients a key in `X-Api-Key`.
pub const HEADERS: &[&str] = &["Authorization", "X-Api-Key"];

/// The hosts Codex connects to for its model and sign-in. Codex 0.169.0
/// calls the model on `api.openai.com` with an API key, and on `chatgpt.com`
/// with a ChatGPT sign-in, which it gets from `auth.openai.com`.
pub const HOSTS: &[&str] = &["api.openai.com", "auth.openai.com", "chatgpt.com"];

/// The oldest version the adapter configures.
pub const OLDEST: &str = "0.137.0";

/// The first version whose `model_reasoning_effort` takes `max`.
const MAX_FROM: [u64; 3] = [0, 138, 0];
/// The first version whose `[agents]` takes `default_subagent_reasoning_effort`.
const SUBAGENT_EFFORT_FROM: [u64; 3] = [0, 145, 0];
/// The first version whose `codex exec` has `--approve-for-me`.
const APPROVE_FOR_ME_FROM: [u64; 3] = [0, 147, 0];
/// The first version whose configuration takes `mcp_optional_startup_grace_ms`.
const STARTUP_GRACE_FROM: [u64; 3] = [0, 151, 0];
/// The first version whose interactive `codex` has `--no-daemon`.
const NO_DAEMON_FROM: [u64; 3] = [0, 156, 0];
/// The first version that starts an MCP server whose name has `:`, `@`,
/// `/`, or `.`.
const NAME_PUNCTUATION_FROM: [u64; 3] = [0, 152, 0];

/// A Codex version, as its three numbers.
type Version = [u64; 3];

/// Keys and values, in order.
type Pairs<'a> = Vec<(&'a str, &'a str)>;

/// The `[auto_review]` keys that give the reviewer instructions, each with
/// the first version that takes it and the first that no longer does.
const REVIEWER_TEXT: [(&str, Version, Option<Version>); 4] = [
    ("policy", [0, 137, 0], None),
    (
        "experimental_policy_template",
        [0, 156, 0],
        Some([0, 169, 0]),
    ),
    ("extra_policy", [0, 157, 0], Some([0, 169, 0])),
    (
        "experimental_conversation_history_prompt",
        [0, 160, 0],
        None,
    ),
];

/// The user configuration: the update check off, so Codex never offers to
/// install another version, and the screen reader probe done, so a new VM
/// doesn't repeat it.
const CONFIGURATION_TEXT: &str = "\
check_for_update_on_startup = false

[tui]
screen_reader_detection_done = true
";

/// The files the adapter puts in the configuration layer, by guest path, in
/// path order: an empty [`MCP_CONFIG`], which the MCP servers and plugins
/// replace, and which [`prepare_run`] adds to, `SYSTEM`'s values in
/// [`INSTRUCTIONS`], if there are any, then [`CONFIGURATION`].
pub fn files(system: &[Vec<u8>]) -> Vec<(&'static str, Vec<u8>)> {
    let mut files = vec![(MCP_CONFIG, Vec::new())];
    if !system.is_empty() {
        files.push((INSTRUCTIONS, super::system(system)));
    }
    files.push((CONFIGURATION, CONFIGURATION_TEXT.as_bytes().to_vec()));
    files
}

/// What [`SIGNED_IN`] holds to sign Codex in with the API key `key`. Codex
/// 0.137.0 and 0.172.0 take a file with an `OPENAI_API_KEY` and no
/// `auth_mode` as an API key's sign-in, as `resolved_mode` in
/// `codex-rs/login/src/auth/manager.rs` says.
pub fn signed_in(key: &[u8]) -> Vec<u8> {
    let key = json::string(&String::from_utf8_lossy(key));
    format!("{{\"OPENAI_API_KEY\":{key}}}\n").into_bytes()
}

/// What [`MCP_CONFIG`] holds for the plugins named `names`, in their
/// order: a table for each, which turns it on by its key, its name, `@`,
/// and [`MARKETPLACE`], as <https://learn.chatgpt.com/docs/config-file/config-reference>
/// says of `plugins.<plugin>.enabled`. Codex 0.171.0 then loads each one
/// from its directory in [`PLUGINS`] each time it starts, with no
/// marketplace and no install step, as `load_plugin` in
/// `codex-rs/core-plugins/src/loader.rs` does at tag `rust-v0.172.0`.
pub fn plugins<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<u8> {
    let tables: Vec<String> = (names.into_iter())
        .map(|name| {
            let key = toml_string(&format!("{name}@{MARKETPLACE}"));
            format!("[plugins.{key}]\nenabled = true\n")
        })
        .collect();
    tables.join("\n").into_bytes()
}

/// The directory in [`PLUGINS`] of the plugin named `name`: Codex finds a
/// plugin's files in a directory named after its version, below one named
/// after the plugin, and takes [`VERSION`] before any other.
pub fn plugin_dir(name: &str) -> String {
    format!("{name}/{VERSION}")
}

/// What [`MCP_CONFIG`] holds for `servers`, in their order, as the
/// `mcp_servers` tables of <https://learn.chatgpt.com/docs/extend/mcp>.
/// Codex 0.172.0 expands no `${VAR}` there, but reads a variable it is
/// given by name: a stdio server's `env_vars` from Codex's own environment,
/// and an HTTP server's `env_http_headers` and `bearer_token_env_var`. Codex
/// 0.137.0 takes all three. So [`env`] and [`headers`] give Codex by name
/// each value that is only a variable, and each other value is written as
/// it is. Codex 0.137.0 starts a stdio server in its `cwd`. A server whose
/// transport Codex doesn't have, as [`super::missing_transport`] says, is left
/// out. A server with a [`super::tool_limit`] gets it in whole seconds as
/// `tool_timeout_sec`, which Codex 0.174.0 reads as seconds in place of its own
/// limit on a tool call.
pub fn mcp(servers: &[Server]) -> Vec<u8> {
    let tables: Vec<String> = (servers.iter())
        .filter_map(|server| {
            let mut table = format!("[mcp_servers.{}]\n", toml_string(&server.name));
            match &server.transport {
                Transport::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                } => {
                    table.push_str(&format!("command = {}\n", toml_string(command)));
                    if !args.is_empty() {
                        table.push_str(&format!("args = {}\n", toml_array(args)));
                    }
                    if let Some(cwd) = cwd {
                        table.push_str(&format!("cwd = {}\n", toml_string(cwd)));
                    }
                    let (named, env) = self::env(env);
                    if !env.is_empty() {
                        table.push_str(&format!("env = {}\n", toml_table(&env)));
                    }
                    if !named.is_empty() {
                        table.push_str(&format!("env_vars = {}\n", toml_array(&named)));
                    }
                }
                Transport::Http { url, headers } => {
                    table.push_str(&format!("url = {}\n", toml_string(url)));
                    let (bearer, named, headers) = self::headers(headers);
                    if !headers.is_empty() {
                        table.push_str(&format!("http_headers = {}\n", toml_table(&headers)));
                    }
                    if !named.is_empty() {
                        table.push_str(&format!("env_http_headers = {}\n", toml_table(&named)));
                    }
                    if let Some(bearer) = bearer {
                        table
                            .push_str(&format!("bearer_token_env_var = {}\n", toml_string(bearer)));
                    }
                }
                Transport::Sse { .. } | Transport::WebSocket { .. } => return None,
            }
            if let Some(limit) = super::tool_limit(server) {
                table.push_str(&format!("tool_timeout_sec = {}\n", limit.as_secs()));
            }
            Some(table)
        })
        .collect();
    tables.join("\n").into_bytes()
}

/// The characters besides ASCII letters and digits that this version of
/// Codex starts an MCP server with in its name. Codex lists a server with
/// any other name, but starts none, and says nothing. The rule is
/// `validate_mcp_server_name` in `codex-rs/codex-mcp/src/rmcp_client.rs`:
/// `^[a-zA-Z0-9_-]+$` in 0.137.0 and 0.151.0, and `^[a-zA-Z0-9_:@/.-]+$`
/// in 0.152.0 and 0.172.0.
pub fn name_punctuation(version_text: &str) -> &'static str {
    match version(version_text).as_slice() >= NAME_PUNCTUATION_FROM.as_slice() {
        true => "_-:@/.",
        false => "_-",
    }
}

/// Whether this version of Codex starts an MCP server named `name`, as
/// [`name_punctuation`] says.
pub fn starts(version_text: &str, name: &str) -> bool {
    let punctuation = name_punctuation(version_text);
    !name.is_empty() && (name.chars()).all(|c| c.is_ascii_alphanumeric() || punctuation.contains(c))
}

/// Whether a value of `transport` that [`mcp`] writes as it is names a
/// variable as `${VAR}`, which Codex 0.172.0 passes to the server as it is.
pub fn unexpanded(transport: &Transport) -> bool {
    let named = |text: &str| text.contains("${");
    match transport {
        Transport::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            named(command)
                || args.iter().any(|arg| named(arg))
                || self::env(env).1.iter().any(|(_, value)| named(value))
                || cwd.as_deref().is_some_and(named)
        }
        Transport::Http { url, headers }
        | Transport::Sse { url, headers }
        | Transport::WebSocket { url, headers } => {
            named(url)
                || self::headers(headers)
                    .2
                    .iter()
                    .any(|(_, value)| named(value))
        }
    }
}

/// A stdio server's `env`, as Codex takes it: the name of each entry whose
/// value is that same variable, for `env_vars`, and the other entries.
fn env(env: &BTreeMap<String, String>) -> (Vec<&str>, Pairs<'_>) {
    let mut named = Vec::new();
    let mut rest = Vec::new();
    for (key, value) in env {
        match variable(value) {
            Some(name) if name == key => named.push(name),
            _ => rest.push((key.as_str(), value.as_str())),
        }
    }
    (named, rest)
}

/// An HTTP server's headers, as Codex takes them: the variable of the
/// `Authorization` header that is `Bearer ${VAR}`, for
/// `bearer_token_env_var`, when no other header has that name in any case,
/// each other header that is only a variable, with its name, for
/// `env_http_headers`, and the other headers.
fn headers(headers: &BTreeMap<String, String>) -> (Option<&str>, Pairs<'_>, Pairs<'_>) {
    let authorization = |key: &str| key.eq_ignore_ascii_case("Authorization");
    let alone = headers.keys().filter(|key| authorization(key)).count() == 1;
    let mut bearer = None;
    let mut named = Vec::new();
    let mut rest = Vec::new();
    for (key, value) in headers {
        let token = (value.strip_prefix("Bearer ")).and_then(variable);
        match (token, variable(value)) {
            (Some(token), _) if alone && authorization(key) => bearer = Some(token),
            (_, Some(name)) => named.push((key.as_str(), name)),
            _ => rest.push((key.as_str(), value.as_str())),
        }
    }
    (bearer, named, rest)
}

/// The name in `text`, if `text` is only `${NAME}`, and `NAME` is an
/// [`agentfile::is_variable_name`].
fn variable(text: &str) -> Option<&str> {
    let name = text.strip_prefix("${")?.strip_suffix('}')?;
    agentfile::is_variable_name(name).then_some(name)
}

/// `items` as a TOML array.
fn toml_array(items: &[impl AsRef<str>]) -> String {
    let items: Vec<String> = items
        .iter()
        .map(|item| toml_string(item.as_ref()))
        .collect();
    format!("[{}]", items.join(", "))
}

/// `pairs` as an inline TOML table.
fn toml_table(pairs: &[(&str, &str)]) -> String {
    let pairs: Vec<String> = (pairs.iter())
        .map(|(key, value)| format!("{} = {}", toml_string(key), toml_string(value)))
        .collect();
    format!("{{ {} }}", pairs.join(", "))
}

/// Why `ap` can't configure this version of Codex, if it can't.
pub fn unsupported(version_text: &str) -> Option<String> {
    (version(version_text) < version(OLDEST)).then(|| {
        format!("Codex {version_text} is older than {OLDEST}, the oldest version `ap` configures")
    })
}

/// The level this version of Codex gets for `effort`, and a warning when
/// that isn't the level asked for. A level the version doesn't accept
/// becomes the nearest lower one it does. The version is one the adapter
/// configures.
pub fn effort(version_text: &str, effort: Effort) -> (&'static str, Option<String>) {
    let at_least = |from: &[u64]| version(version_text).as_slice() >= from;
    let level = match effort {
        Effort::Max if !at_least(&MAX_FROM) => Effort::Xhigh,
        effort => effort,
    };
    let (asked, given) = (effort.name(), level.name());
    let warning = (level != effort).then(|| {
        format!("Codex {version_text} doesn't accept `EFFORT {asked}`, so it uses `{given}`")
    });
    (given, warning)
}

/// The arguments after `codex` for this version: `exec` for a headless run,
/// which skips the git repository check, then the bypass of hook trust, the
/// mode, the model, and the effort. `model` is passed unchanged.
/// Without a model or an effort, Codex uses its own default. The effort is
/// set for plan mode too, and for the subagents it starts where the version
/// takes that.
///
/// The mode is the sandbox, the approval policy, and the reviewer, and for
/// the `workspace-write` sandbox its network access and an empty list of
/// extra writable roots, each set every time. A
/// headless run in `auto` uses `--approve-for-me`, which sets the same
/// sandbox, approval policy, and reviewer, where the version has it. In
/// `auto`, the reviewer's feature is on, guardian v2 is off, and each
/// [`REVIEWER_TEXT`] key the version takes is set empty.
pub fn arguments(
    version_text: &str,
    model: Option<&str>,
    effort: Option<Effort>,
    mode: Mode,
    interactive: bool,
) -> Vec<String> {
    let taking = match interactive {
        true => Taking::Interactive,
        false => Taking::Headless,
    };
    configured(version_text, model, effort, mode, taking, &[])
}

/// The arguments after `codex` for a session of this version: `app-server`,
/// then the mode, the model, and the effort as [`arguments`] gives them, and
/// the workspace's `directories`, from [`super::workspace`], as
/// [`workspace`] gives them. The app server takes only `-c` overrides, so
/// each is one: `full` is the sandbox and the approval policy that
/// `--dangerously-bypass-approvals-and-sandbox` sets, and the sandbox's
/// writable roots are the directories that `--add-dir` would add. The
/// session's driver bypasses hook trust as its thread starts, because the
/// app server takes no flag for it either.
pub fn session_arguments(
    version_text: &str,
    model: Option<&str>,
    effort: Option<Effort>,
    mode: Mode,
    directories: &[&str],
) -> Vec<String> {
    let mut arguments = configured(
        version_text,
        model,
        effort,
        mode,
        Taking::Session,
        directories,
    );
    arguments.extend(trusted(directories));
    arguments
}

/// [`arguments`] or [`session_arguments`], as Codex is `taking` its
/// prompts, with `writable` as the sandbox's writable roots.
fn configured(
    version_text: &str,
    model: Option<&str>,
    effort: Option<Effort>,
    mode: Mode,
    taking: Taking,
    writable: &[&str],
) -> Vec<String> {
    let at_least = |from: &[u64]| version(version_text).as_slice() >= from;
    let mut arguments: Vec<String> = Vec::new();
    let set = |arguments: &mut Vec<String>, key: &str, value: &str| {
        arguments.extend(["-c".to_owned(), format!("{key}={value}")]);
    };
    match taking {
        // `codex exec` refuses a directory that isn't a git repository, such
        // as `/home/agent`, and trusting the directory doesn't change that.
        Taking::Headless => {
            arguments.extend(["exec".to_owned(), "--skip-git-repo-check".to_owned()]);
        }
        Taking::Interactive if at_least(&NO_DAEMON_FROM) => {
            arguments.push("--no-daemon".to_owned());
        }
        Taking::Interactive => {}
        Taking::Session => arguments.push("app-server".to_owned()),
    }
    // A trusted share's hooks run as its rules do, as the module says.
    if taking != Taking::Session {
        arguments.push("--dangerously-bypass-hook-trust".to_owned());
    }
    match mode {
        Mode::Full if taking == Taking::Session => {
            set(&mut arguments, "sandbox_mode", "\"danger-full-access\"");
            set(&mut arguments, "approval_policy", "\"never\"");
        }
        Mode::Full => arguments.push("--dangerously-bypass-approvals-and-sandbox".to_owned()),
        Mode::Auto if taking == Taking::Headless && at_least(&APPROVE_FOR_ME_FROM) => {
            arguments.push("--approve-for-me".to_owned());
        }
        mode => {
            let (sandbox, approval, reviewer) = match mode {
                Mode::Read => ("read-only", "never", "user"),
                Mode::Ask => ("read-only", "on-request", "user"),
                Mode::Edit => ("workspace-write", "on-request", "user"),
                _ => ("workspace-write", "on-request", "auto_review"),
            };
            for (key, value) in [
                ("sandbox_mode", sandbox),
                ("approval_policy", approval),
                ("approvals_reviewer", reviewer),
            ] {
                set(&mut arguments, key, &format!("\"{value}\""));
            }
        }
    }
    // `NETWORK` already decides what the agent can reach.
    let network = match mode {
        Mode::Edit => Some(false),
        Mode::Auto => Some(true),
        _ => None,
    };
    if let Some(network) = network {
        let key = "sandbox_workspace_write.network_access";
        set(&mut arguments, key, &network.to_string());
        // A trusted project's `writable_roots` would otherwise survive the
        // overrides, and widen the sandbox. Outside a session, `--add-dir`
        // still adds the workspace.
        let key = "sandbox_workspace_write.writable_roots";
        set(&mut arguments, key, &toml_array(writable));
    }
    if mode == Mode::Auto {
        arguments.extend([
            "-c".to_owned(),
            "features.guardian_approval=true".to_owned(),
            "-c".to_owned(),
            "features.guardianv2=false".to_owned(),
        ]);
        for (key, from, until) in REVIEWER_TEXT {
            if at_least(&from) && until.is_none_or(|until| !at_least(&until)) {
                arguments.extend(["-c".to_owned(), format!("auto_review.{key}=\"\"")]);
            }
        }
    }
    match model {
        Some(model) if taking == Taking::Session => {
            set(&mut arguments, "model", &toml_string(model))
        }
        Some(model) => arguments.extend(["--model".to_owned(), model.to_owned()]),
        None => {}
    }
    if let Some(effort) = effort {
        let (level, _) = self::effort(version_text, effort);
        // Plan mode takes its own effort, from a trusted project or else
        // its preset's `medium`.
        let mut keys = vec!["model_reasoning_effort", "plan_mode_reasoning_effort"];
        if at_least(&SUBAGENT_EFFORT_FROM) {
            keys.push("agents.default_subagent_reasoning_effort");
        }
        for key in keys {
            arguments.extend(["-c".to_owned(), format!("{key}=\"{level}\"")]);
        }
    }
    arguments
}

/// Whether `AUTH login` also holds Codex's session history.
pub(super) const SIGN_IN_HOLDS_HISTORY: bool = false;
/// How a run of Codex locks its session history.
pub(super) const SESSION_LOCK: SessionLock = SessionLock::Shared;
/// Where `ap run --resume` finds a Codex session to resume.
pub(super) const SESSION_RESUME: SessionResume = SessionResume::Host;
/// Codex prints its own output, so the guest reads no transcripts.
pub(super) const TRANSCRIPTS: Option<&str> = None;
/// Codex needs no extra empty configuration directories in the image.
pub(super) const CONFIG_DIRS: &[&str] = &[];

/// Codex reads no effort level from a model's name.
pub(super) fn other_level(_model: &str, _effort: Effort) -> Option<&'static str> {
    None
}

/// The warning for an `EFFORT` that Codex at `version_text` doesn't take.
pub(super) fn effort_warning(version_text: &str, value: Effort) -> Option<String> {
    effort(version_text, value).1
}

/// Codex supports every `MODE` with every `AUTH` method.
pub(super) fn mode_warning(
    _version_text: &str,
    _value: Mode,
    _auth: Option<Auth>,
) -> Option<String> {
    None
}

/// What `ap build` installs into the harness layer for Codex: its zstd-packed
/// binary, plus its code-mode host and bubblewrap companions when locked.
pub(super) fn install(locked: &Locked) -> Vec<InstallFile<'_>> {
    let main = super::main_install(locked, BINARY, DownloadFormat::Zstd);
    let label = main.what.clone();
    let mut files = vec![main];
    let companions = [
        ("the code-mode host", &locked.code_mode_host, CODE_MODE_HOST),
        ("bubblewrap", &locked.bwrap, BWRAP),
    ];
    for (what, companion, path) in companions {
        if let Companion::Digest(digest) = companion {
            files.push(InstallFile {
                what: format!("{what} of {label}"),
                sha256: digest,
                path: path.to_owned(),
                format: DownloadFormat::Zstd,
            });
        }
    }
    files
}

/// The arguments that resume the Codex session `id`.
pub(super) fn resume_arguments(id: &str) -> Vec<String> {
    vec!["resume".to_owned(), id.to_owned()]
}

/// Has the first prompt of a headless run or a session wait
/// [`SERVERS_WITHIN`] for the MCP servers, where Codex 0.171.0 waits 1 second
/// by itself. The setting goes in [`MCP_CONFIG`], before the tables that the
/// image has there, because Codex reads that file below the user's and a
/// project's, and a `-c` override would shorten a wait that they set. An agent
/// that an earlier `ap` built can lack the file, and its directory, so it keeps
/// Codex's own wait. Leaves the prompt to the guest.
pub(super) fn prepare_run(
    context: &RunContext<'_>,
    prompt: Option<Vec<u8>>,
) -> Result<PreparedRun, String> {
    let mut prepared = PreparedRun::with_prompt(prompt);
    if context.taking != Taking::Interactive
        && version(context.version).as_slice() >= STARTUP_GRACE_FROM.as_slice()
        && let Some(tables) = (context.configured)(MCP_CONFIG)?
    {
        let grace = SERVERS_WITHIN.as_millis();
        let mut config = format!("mcp_optional_startup_grace_ms = {grace}\n\n").into_bytes();
        config.extend(tables);
        prepared.files.push((MCP_CONFIG.to_owned(), config));
    }
    Ok(prepared)
}

/// The arguments after `codex` for a run at `version`, up to the prompt.
pub(super) fn run_arguments(
    settings: &Settings,
    version_text: &str,
    taking: Taking,
    directories: &[&str],
    resumed: Option<&str>,
) -> Vec<String> {
    let model = settings.model.as_deref();
    let mut argv = match taking {
        Taking::Session => session_arguments(
            version_text,
            model,
            settings.effort,
            settings.mode,
            directories,
        ),
        Taking::Headless | Taking::Interactive => {
            let mut argv = arguments(
                version_text,
                model,
                settings.effort,
                settings.mode,
                taking == Taking::Interactive,
            );
            argv.extend(workspace(directories, settings.mode));
            argv
        }
    };
    if let Some(id) = resumed {
        argv.extend(resume_arguments(id));
    }
    argv.push("--".to_owned());
    argv
}

/// Codex runs its command line directly, with no wrapper.
pub(super) fn finish_argv(argv: Vec<String>) -> Vec<Vec<u8>> {
    super::argv_bytes(argv)
}

/// The arguments that add `directories`, from [`super::workspace`], to the
/// workspace, and mark each as trusted, so Codex loads its configuration,
/// hooks, and rules: `--add-dir` before each, and one `-c` override of the
/// `projects` table. The table is written whole, because Codex splits a
/// dotted key at every `.`, including one inside a quoted path.
/// Codex 0.137.0 and 0.169.0 take both, and load a trusted directory's
/// `.codex/config.toml`. In `read` and `ask`, the `read-only` sandbox reads
/// every file, and an interactive Codex 0.171.0 refuses to start with
/// `--add-dir`, so only the override is given.
pub fn workspace(directories: &[&str], mode: Mode) -> Vec<String> {
    let mut arguments = Vec::new();
    if !matches!(mode, Mode::Read | Mode::Ask) {
        for directory in directories {
            arguments.extend(["--add-dir".to_owned(), (*directory).to_owned()]);
        }
    }
    arguments.extend(trusted(directories));
    arguments
}

/// The `-c` override that marks each of `directories` as trusted, if there
/// are any.
fn trusted(directories: &[&str]) -> Vec<String> {
    if directories.is_empty() {
        return Vec::new();
    }
    let projects: Vec<String> = (directories.iter())
        .map(|directory| format!("{}={{trust_level=\"trusted\"}}", toml_string(directory)))
        .collect();
    vec![
        "-c".to_owned(),
        format!("projects={{{}}}", projects.join(",")),
    ]
}

/// `text` as a TOML basic string.
fn toml_string(text: &str) -> String {
    let mut quoted = String::from('"');
    for character in text.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            character if character.is_control() => {
                quoted.push_str(&format!("\\u{:04X}", u32::from(character)));
            }
            character => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

/// Where Codex stops reading [`INSTRUCTIONS`]: it has no fixed read limit on
/// `$CODEX_HOME/AGENTS.md`. In `openai/codex` (`rust-v0.137.0` through
/// `rust-v0.171.0`), `CodexHomeUserInstructionsProvider::load_from_codex_home`
/// in `codex-rs/codex-home/src/instructions/mod.rs` reads `$CODEX_HOME/AGENTS.md`
/// whole without truncation; the 32 KiB `project_doc_max_bytes` cap in
/// `codex-rs/core/src/agents_md.rs` and
/// <https://developers.openai.com/codex/guides/agents-md> applies only to
/// project `AGENTS.md` files. The adapter's `config.toml` sets no limit.
pub fn system_limit(_version: Option<&str>) -> SystemLimit {
    SystemLimit::None
}

/// When Codex loads `part`: `SYSTEM` and `PROMPT` in full at start; skills by
/// name, description, and path at start and `SKILL.md` body on use
/// (`codex-rs/ext/skills/src/catalog_prompt.rs` at `rust-v0.171.0`); MCP
/// servers at connect time. Codex takes no commands and no plugin subagents.
pub fn loading(part: ContextPart) -> Option<Loading> {
    match part {
        ContextPart::System | ContextPart::Prompt => Some(Loading::Start),
        ContextPart::Skill => Some(Loading::SummaryAtStart),
        ContextPart::Command | ContextPart::Subagent => None,
        ContextPart::McpServer => Some(Loading::Runtime),
    }
}

/// The sanitized server name Codex uses in `mcp__<server>__<tool>` for both
/// `MCP` and plugin MCP servers.
pub fn mcp_server_name(server: &str) -> String {
    super::mcp_sanitize_utf16(server)
}

/// The tool name Codex exposes for `tool` of `server`.
pub fn mcp_tool_name(server: &str, tool: &str) -> String {
    format!(
        "mcp__{}__{}",
        mcp_server_name(server),
        super::mcp_sanitize_utf16(tool)
    )
}

/// Checks an allowed tool written in Codex's `mcp__<server>[__<tool>]` form
/// against `registered` and `offered`.
pub(super) fn check_mcp_tool(
    tool: &str,
    registered: &BTreeSet<String>,
    offered: mcp::Offered,
) -> Option<super::McpToolIssue> {
    let rest = super::strip_tool_rule(tool).strip_prefix("mcp__")?;
    let candidates = super::double_underscore_candidates(rest);
    super::evaluate_mcp_candidates(&candidates, registered, offered)
}
