//! The harness adapters, from SPEC.md's AGENT section. An adapter says where
//! the harness's configuration goes, which first-run state it prepares, and
//! what its command line holds, and which driver runs a session of it in the
//! guest. `ap build` puts the files it renders in the agent's final layer,
//! and `ap run` starts the harness with its arguments.

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod opencode;
pub mod plugin;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use agentfile::{Auth, Effort, Harness, Mode, Os, Reserved};
use extensions::json::{self, Value};
use extensions::mcp::{Format, Server, Transport};
use extensions::plugin::{Kind, Plugin};
use guest::agent::BUNDLE_VARIABLES;
use guest::protocol::Driver;

use crate::lock::Locked;

/// The variables `ap` sets for every run, after `ENV`, from SPEC.md's ENV
/// section.
pub const RUN: [&str; 3] = ["HOME", "USER", "LOGNAME"];

/// The variables that SPEC.md's OS and Run sections set for every run, beside
/// [`RUN`] and [`BUNDLE_VARIABLES`].
const EVERY_RUN_ENV: [&str; 2] = ["PATH", "BROWSER"];

/// The variables that SPEC.md's OS section sets for runs in the `desktop`
/// tier, which the guest sets after `ENV`.
const DESKTOP_ENV: [&str; 3] = ["WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DISPLAY"];

/// The variables SPEC.md's `Guest environment` (including each harness's own
/// section) lists for an agent with `settings`, `auth`, `persist`, and its
/// known `version` (when locked or pinned numerically). `mcp` says whether the
/// adapter's own configuration, which [`mcp_file`] gives, has a server.
pub fn guest_env(
    settings: &agentfile::Settings,
    auth: Option<Auth>,
    persist: &[agentfile::Persist],
    version: Option<&str>,
    mcp: bool,
) -> Vec<String> {
    let mut vars: Vec<String> = RUN
        .iter()
        .chain(&EVERY_RUN_ENV)
        .chain(&BUNDLE_VARIABLES)
        .copied()
        .map(str::to_owned)
        .collect();
    if settings.os == Os::Desktop {
        vars.extend(DESKTOP_ENV.iter().map(|&name| name.to_owned()));
    }
    let harness = settings.agent.harness;
    let numeric_version = version
        .or(Some(settings.agent.version.as_str()))
        .filter(|v| !self::version(v).is_empty());
    let harness_env = match harness {
        Harness::Claude => {
            vars.push("DISABLE_AUTOUPDATER".to_owned());
            if !mcp {
                vars.push(claude::SERVERS_WAIT.to_owned());
            }
            claude::environment(
                numeric_version.unwrap_or(""),
                numeric_version.and(settings.effort),
            )
        }
        Harness::Codex => codex::environment(),
        Harness::Antigravity => antigravity::environment(),
        Harness::OpenCode => {
            vars.push(opencode::HELPER.to_owned());
            opencode::environment(settings.provider())
        }
    };
    vars.extend(harness_env.into_iter().map(|(name, _)| name));
    let kept = |state: agentfile::State| persist.iter().any(|p| p.state == state);
    let (_, persisted_env) = persisted(
        harness,
        auth == Some(Auth::Login),
        kept(agentfile::State::Sessions),
        kept(agentfile::State::Home),
    );
    vars.extend(persisted_env.into_iter().map(|(name, _)| name.to_owned()));
    if let Some(sign_in) = auth.and_then(|auth| sign_in(harness, settings.provider(), auth)) {
        vars.push(sign_in.variable.to_owned());
    }
    vars
}

/// The name of `harness`, as a message gives it.
pub fn name(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => "Claude Code",
        Harness::Codex => "Codex",
        Harness::Antigravity => "Antigravity",
        Harness::OpenCode => "OpenCode",
    }
}

/// Whether only its maker may hand over `harness`, as its license says.
pub fn proprietary(harness: Harness) -> bool {
    match harness {
        Harness::Claude | Harness::Antigravity => true,
        Harness::Codex | Harness::OpenCode => false,
    }
}

/// What the adapter for `harness` keeps for itself: the variables `ap` and
/// it set, which include the ones the guest points at the run's certificate
/// authority, the ones that name the display in the `desktop` tier, the ones
/// the harness reads for sign-in, the one `AUTH key` reads, and the harness's
/// own hosts. `provider` is the one that `MODEL` names, as
/// [`agentfile::Settings::provider`] gives it. It decides OpenCode's key and
/// hosts, so without one that the adapter knows, OpenCode has none.
pub fn reserved(harness: Harness, provider: Option<&str>) -> Reserved<'static> {
    let mut providers = Vec::new();
    let (set, sign_in, key, hosts): (_, &[&str], _, &[&str]) = match harness {
        Harness::Claude => (claude::SET, claude::SIGN_IN, claude::KEY, claude::HOSTS),
        Harness::Codex => (codex::SET, codex::SIGN_IN, codex::KEY, codex::HOSTS),
        Harness::Antigravity => (
            antigravity::SET,
            antigravity::SIGN_IN,
            antigravity::KEY,
            antigravity::HOSTS,
        ),
        Harness::OpenCode => {
            providers.extend(opencode::PROVIDERS.iter().map(|known| known.name));
            match provider.and_then(opencode::provider) {
                Some(known) => (
                    opencode::SET,
                    std::slice::from_ref(&known.key),
                    known.key,
                    known.hosts,
                ),
                None => (opencode::SET, &[], "", &[]),
            }
        }
    };
    Reserved {
        harness: name(harness),
        set: RUN
            .iter()
            .chain(&BUNDLE_VARIABLES)
            .chain(set)
            .copied()
            .collect(),
        desktop: &DESKTOP_ENV,
        sign_in,
        key,
        hosts,
        providers,
    }
}

/// How a harness takes its prompts, which decides its command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taking {
    /// One, as its last argument, with pipes, such as with `codex exec`.
    Headless,
    /// What you type in its terminal.
    Interactive,
    /// One after another, from a session's driver, in its own structured
    /// mode, as SPEC.md's `ap acp` says, such as with `codex app-server`.
    Session,
}

/// The variables a run of `settings`'s harness at `version` gets, after
/// `ENV`'s.
pub fn environment(settings: &agentfile::Settings, version: &str) -> Vec<(String, String)> {
    match settings.agent.harness {
        Harness::Claude => claude::environment(version, settings.effort),
        Harness::Codex => codex::environment(),
        Harness::Antigravity => antigravity::environment(),
        Harness::OpenCode => opencode::environment(settings.provider()),
    }
}

/// The driver that runs a session of `settings`'s harness at `version` with
/// `auth` in the guest: Claude Code's translates its `stream-json`, Codex's
/// its app server's messages, Antigravity's passes ACP through with the
/// adapter's sign-in method, mode, options, and read-mode refusal, and
/// OpenCode's passes ACP through with its signed-out error mapping.
pub fn driver(settings: &agentfile::Settings, version: &str, auth: Option<Auth>) -> Driver {
    match settings.agent.harness {
        Harness::Claude => Driver::Claude,
        Harness::Codex => Driver::Codex,
        Harness::Antigravity => Driver::PassThrough(antigravity::session_driver(
            version,
            settings.model.as_deref(),
            settings.effort,
            settings.mode,
            auth,
        )),
        Harness::OpenCode => Driver::PassThrough(opencode::session_driver(settings.provider())),
    }
}

/// The directory where `harness` reads skills, from SPEC.md's SKILL
/// section. Skills are in the Agent Skills format for every harness, so a
/// `SKILL` layer puts each one there as it is, but for what [`name_skill`]
/// does.
pub fn skills(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => claude::SKILLS,
        Harness::Codex => codex::SKILLS,
        Harness::Antigravity => antigravity::SKILLS,
        Harness::OpenCode => opencode::SKILLS,
    }
}

/// Whether `ap` puts a skill's folder in its text for `harness`, with
/// [`name_skill`]. Claude Code 2.1.323 does that itself, and Antigravity 1.5.30
/// and OpenCode 2.5.1 give the model the text as written.
pub fn names_skills(harness: Harness) -> bool {
    matches!(harness, Harness::Antigravity | Harness::OpenCode)
}

/// What Claude Code replaces with a skill's folder in its `SKILL.md`.
const SKILL_DIR: &[u8] = b"${CLAUDE_SKILL_DIR}";

/// The length of `text`, a skill's `SKILL.md`, once [`name_skill`] puts
/// `folder` in it, or `None` when that changes nothing.
pub fn named_len(folder: &str, text: &[u8]) -> Option<usize> {
    let named = text.windows(SKILL_DIR.len()).filter(|it| *it == SKILL_DIR);
    let named = named.count();
    (named > 0).then(|| text.len() - named * SKILL_DIR.len() + named * folder.len())
}

/// `text`, a skill's `SKILL.md`, with `folder`, the skill's folder in the
/// guest, in place of `${CLAUDE_SKILL_DIR}`, or `None` when it has none.
pub fn name_skill(folder: &str, text: &[u8]) -> Option<Vec<u8>> {
    let mut named = Vec::with_capacity(named_len(folder, text)?);
    let mut rest = text;
    while let Some(at) = (rest.windows(SKILL_DIR.len())).position(|it| it == SKILL_DIR) {
        named.extend_from_slice(&rest[..at]);
        named.extend_from_slice(folder.as_bytes());
        rest = &rest[at + SKILL_DIR.len()..];
    }
    named.extend_from_slice(rest);
    Some(named)
}

/// Whether `harness` lists a skill inside another as one of its own, as
/// [`extensions::skill::codex_find`] finds them, from SPEC.md's SKILL
/// section. Otherwise such a skill belongs to the one that holds it.
pub fn nested_skills(harness: Harness) -> bool {
    match harness {
        Harness::Claude | Harness::Antigravity | Harness::OpenCode => false,
        Harness::Codex => true,
    }
}

/// The warning for a skill named `name`, from `plugin` if it names one, when
/// `harness` won't load it: Claude Code skips one whose name it keeps, but none
/// from a plugin, and OpenCode one named `venv`, the only name a skill can have
/// that it reads no folder with.
pub fn unloaded(harness: Harness, plugin: Option<&str>, name: &str) -> Option<String> {
    match harness {
        Harness::Claude => (plugin.is_none() && extensions::skill::claude_keeps(name)).then(|| {
            format!(
                "Claude Code keeps the skill name `{name}` for skills it downloads from \
                 claude.ai, so it skips this one"
            )
        }),
        Harness::OpenCode => (!opencode::reads_folder(name)).then(|| {
            let what = match plugin {
                Some(plugin) => format!("the skill `{name}` of the plugin `{plugin}`"),
                None => "this skill".to_string(),
            };
            format!("OpenCode never looks in a folder named `{name}`, so it skips {what}")
        }),
        Harness::Codex | Harness::Antigravity => None,
    }
}

/// The name `harness` shows for the component `name` of the plugin `plugin`,
/// from SPEC.md's PLUGIN section. One that `harness` has no equivalent for
/// gets the name that Claude Code shows.
pub fn shown(harness: Harness, plugin: &str, kind: Kind, name: &str) -> String {
    match (kind, harness) {
        (Kind::Command | Kind::Agent, Harness::OpenCode) => format!("{plugin}/{name}"),
        (Kind::Skill | Kind::Server, Harness::OpenCode) => name.to_string(),
        (Kind::Server, Harness::Claude) => format!("plugin:{plugin}:{name}"),
        (Kind::Server, Harness::Antigravity) => guest::session::plugin_server(plugin, name),
        (Kind::Server, Harness::Codex) | (Kind::Agent, Harness::Antigravity) => name.to_string(),
        (Kind::Skill | Kind::Command, _) | (Kind::Agent, Harness::Claude | Harness::Codex) => {
            format!("{plugin}:{name}")
        }
    }
}

/// The name `harness` shows for the subagent `agent` of the plugin `plugin`.
pub fn shown_agent(harness: Harness, plugin: &str, agent: &extensions::plugin::Agent) -> String {
    let name = match harness {
        Harness::Antigravity => agent.own_name.as_str(),
        Harness::Claude | Harness::Codex | Harness::OpenCode => agent.name.as_str(),
    };
    shown(harness, plugin, Kind::Agent, name)
}

/// The marketplace manifest formats `harness` reads, native format first.
pub fn marketplace_formats(harness: Harness) -> [extensions::marketplace::Format; 2] {
    use extensions::marketplace::Format;
    match harness {
        Harness::Claude | Harness::Antigravity | Harness::OpenCode => {
            [Format::ClaudeCode, Format::Codex]
        }
        Harness::Codex => [Format::Codex, Format::ClaudeCode],
    }
}

/// The JSON array of tool definitions that `ap`'s own MCP server returns from
/// `tools/list` for `offered`, read through [`mcp::answer`] so `ap lint --cost`
/// shares the server's single source of truth.
pub fn offered_tools_json(offered: mcp::Offered) -> String {
    const REQUEST: &[u8] = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    const PREFIX: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":"#;
    const SUFFIX: &str = "}}";
    let host = |_: &mcp::Tool| -> Result<mcp::Carried, String> {
        Err("tools/list calls no tools".to_owned())
    };
    let answer = mcp::answer(REQUEST, offered, &host).expect("tools/list returns an answer");
    answer
        .json()
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_suffix(SUFFIX))
        .expect("tools/list answer wraps the tools array")
        .to_owned()
}

/// What a share of the agent's persisted state keeps, from SPEC.md's
/// `AUTH` and `PERSIST` sections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Keeps {
    /// The sign-in from `AUTH login`: only these names at the share's root,
    /// each with everything beneath it. What the guest writes at any other
    /// name there is the run's alone.
    SignIn(&'static [&'static str]),
    /// The conversation history from `PERSIST sessions`: all of it.
    Sessions,
    /// The home from `PERSIST home`, as the upper layer of an overlay over
    /// the image's: all of it, with the sign-in from `AUTH login`, but these
    /// paths beneath it, which the run leaves out: every harness's login
    /// files without `AUTH login`, and Antigravity's list of the MCP
    /// servers it has started.
    Home(Vec<String>),
}

/// A share of the agent's persisted state that a run mounts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    pub keeps: Keeps,
    /// Where the guest mounts it.
    pub path: &'static str,
    /// The paths beneath it that show the image's own files, which the
    /// adapter manages, so they come from the image on every run.
    pub from_image: Vec<&'static str>,
    /// Whether this share holds the agent's session history: true for
    /// [`Keeps::Sessions`], and for a [`Keeps::SignIn`] whose database holds
    /// the history too, as OpenCode's does.
    pub history: bool,
}

/// A directory in the guest, and the names in it that hold a sign-in.
type SignInFiles = (&'static str, &'static [&'static str]);

/// Claude Code's configuration directory, which holds [`claude::INSTRUCTIONS`],
/// [`claude::SETTINGS`], and [`claude::SKILLS`], and when
/// [`claude::CONFIG_DIR_VARIABLE`] names it, its sign-in and first-launch
/// state. It lives here because [`LOGIN_FILES`] leaves every harness's sign-in
/// out of every harness's `PERSIST home`.
const CLAUDE_CONFIG_DIR: &str = "/home/agent/.claude";
/// The names in [`CLAUDE_CONFIG_DIR`] that hold Claude Code's sign-in, from
/// SPEC.md's `PERSIST` table, which only `AUTH login` keeps.
const CLAUDE_CREDENTIALS: &[&str] = &[".credentials.json"];
/// The names in [`CLAUDE_CONFIG_DIR`] that `AUTH login` keeps for Claude Code,
/// from SPEC.md's `PERSIST` table: the sign-in and the first-launch state,
/// each of which Claude Code replaces by rename, and the locks it takes to
/// save that state and to refresh the sign-in, which it makes as directories.
///
/// `.oauth_refresh.lock.owner`, where Claude Code 2.1.323 names the process
/// that holds the second lock, isn't one of them. Claude Code tells machines
/// apart by the machine's id, the hostname, and the PID namespace, which are
/// the same in every guest without a desktop. With the file kept, a run could
/// look for another run's process in its own guest, find none, and break a
/// lock that is still held.
const CLAUDE_SIGNED_IN: &[&str] = &[
    CLAUDE_CREDENTIALS[0],
    ".claude.json",
    ".claude.json.lock",
    ".oauth_refresh.lock",
];

/// The directory every run of Codex names in `CODEX_HOME`: `~/.codex`, which
/// Codex uses when `CODEX_HOME` is unset. It holds [`codex::INSTRUCTIONS`]
/// and [`codex::CONFIGURATION`]. It lives here because [`LOGIN_FILES`] leaves
/// every harness's sign-in out of every harness's `PERSIST home`.
const CODEX_HOME_DIRECTORY: &str = "/home/agent/.codex";
/// The names in [`CODEX_HOME_DIRECTORY`] that `AUTH login` keeps for Codex,
/// from SPEC.md's `PERSIST` table: the sign-in, which Codex replaces by
/// rename, and the two locks Codex takes to change it.
const CODEX_SIGNED_IN: &[&str] = &["auth.json", "auth.lock", "auth.json.lock"];

/// Each directory where Antigravity's Google sign-in writes, and the names in
/// it that `AUTH login` keeps, from SPEC.md's `PERSIST` table: its CLI state
/// directory with the unified OAuth token files, and its XDG configuration
/// directory with `credential-user-scope`.
const ANTIGRAVITY_SIGN_IN_DIRECTORIES: &[SignInFiles] = &[
    (
        "/home/agent/.gemini/antigravity-cli",
        &[
            "antigravity-oauth-token-unified",
            "antigravity-oauth-token-unified-session",
        ],
    ),
    (
        "/home/agent/.config/antigravity",
        &["credential-user-scope"],
    ),
];

/// The directory of OpenCode's data, which holds [`OPENCODE_DATABASE`], and
/// its logs and worktrees, which end with a run.
const OPENCODE_DATA_DIR: &str = "/home/agent/.local/share/opencode";
/// OpenCode's database, which holds its sign-ins and its sessions, and the
/// write-ahead log and the index of it that SQLite keeps beside it. They are
/// names in [`OPENCODE_DATA_DIR`].
const OPENCODE_DATABASE: &[&str] = &["opencode.db", "opencode.db-wal", "opencode.db-shm"];

/// Each harness's configuration directory, and the names in it that hold
/// its sign-in, from SPEC.md's `PERSIST` table, which only `AUTH login`
/// keeps. Claude Code's first-launch state isn't one of them. OpenCode's is the
/// directory of its data.
const LOGIN_FILES: [SignInFiles; 5] = [
    (CLAUDE_CONFIG_DIR, CLAUDE_CREDENTIALS),
    (CODEX_HOME_DIRECTORY, CODEX_SIGNED_IN),
    ANTIGRAVITY_SIGN_IN_DIRECTORIES[0],
    ANTIGRAVITY_SIGN_IN_DIRECTORIES[1],
    (OPENCODE_DATA_DIR, OPENCODE_DATABASE),
];
// `LOGIN_FILES` names each of Antigravity's sign-in directories.
const _: () = assert!(ANTIGRAVITY_SIGN_IN_DIRECTORIES.len() == 2);

/// How a run of a harness locks its persisted session history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionLock {
    /// Runs in the same directory share the history; only `--resume` takes it
    /// alone while it reads the latest session.
    Shared,
    /// Only one run at a time can use a directory's session history, because
    /// the harness opens SQLite databases there with write-ahead logs. The
    /// string names the kind of agent in the error message.
    Directory(&'static str),
    /// The sign-in share holds the history too, so only one run of the agent
    /// can hold it at a time. The string names the Agentfile requirement in
    /// `only_one`.
    Agent(&'static str),
}

impl SessionLock {
    /// Whether every run holds the lock alone for its whole lifetime.
    pub fn is_exclusive(self) -> bool {
        !matches!(self, Self::Shared)
    }
}

/// How a run of `harness` locks its persisted session history.
pub fn session_lock(harness: Harness) -> SessionLock {
    match harness {
        Harness::Claude => claude::SESSION_LOCK,
        Harness::Codex => codex::SESSION_LOCK,
        Harness::Antigravity => antigravity::SESSION_LOCK,
        Harness::OpenCode => opencode::SESSION_LOCK,
    }
}

/// Where `ap run --resume` finds the session to resume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionResume {
    /// On the host, with [`latest_session`], passed on the harness's command
    /// line.
    Host,
    /// Inside the guest, by the harness itself.
    Guest,
}

/// Where `ap run --resume` finds the session to resume for `harness`.
pub fn session_resume(harness: Harness) -> SessionResume {
    match harness {
        Harness::Claude => claude::SESSION_RESUME,
        Harness::Codex => codex::SESSION_RESUME,
        Harness::Antigravity => antigravity::SESSION_RESUME,
        Harness::OpenCode => opencode::SESSION_RESUME,
    }
}

/// What a run of `harness` mounts of the agent's persisted state, in the
/// order the host lists it, and the variables the adapter sets for it,
/// from SPEC.md's `AUTH` and `PERSIST` sections. With `home`, the home is
/// kept, with the sign-in in it with `login`, or without `login`, all but
/// every harness's login files, and under Antigravity, all but
/// [`antigravity::MCP_STARTED`]. With `login` alone, each sign-in directory
/// keeps its sign-in files. With `login`, Claude Code is
/// pointed at that directory with `CLAUDE_CONFIG_DIR`, so its first-launch
/// state is kept there too. With `sessions` or `home`, the
/// directory where the harness keeps its history, which is inside that
/// one, keeps it. With `sessions` alone, Codex gets a `CODEX_SQLITE_HOME`
/// of the run's own, which ends with it. OpenCode's history is in its sign-in,
/// so `sessions` adds nothing to `login`, which it needs. The guest mounts the
/// home first, so every other share shows over it.
pub fn persisted(
    harness: Harness,
    login: bool,
    sessions: bool,
    home: bool,
) -> (Vec<Kept>, Vec<(&'static str, &'static str)>) {
    let (sign_ins, managed, history, sign_in_history): (
        &[SignInFiles],
        &[&str],
        Option<&str>,
        bool,
    ) = match harness {
        Harness::Claude => (
            &[(CLAUDE_CONFIG_DIR, CLAUDE_SIGNED_IN)],
            &[claude::INSTRUCTIONS, claude::SETTINGS, claude::SKILLS],
            Some(claude::SESSIONS),
            claude::SIGN_IN_HOLDS_HISTORY,
        ),
        Harness::Codex => (
            &[(CODEX_HOME_DIRECTORY, CODEX_SIGNED_IN)],
            &[
                codex::INSTRUCTIONS,
                codex::CONFIGURATION,
                codex::PLUGINS,
                codex::SKILLS,
            ],
            Some(codex::SESSIONS),
            codex::SIGN_IN_HOLDS_HISTORY,
        ),
        Harness::Antigravity => (
            ANTIGRAVITY_SIGN_IN_DIRECTORIES,
            &[
                antigravity::INSTRUCTIONS,
                antigravity::SKILLS,
                antigravity::MCP_CONFIG,
                antigravity::PLUGINS,
            ],
            Some(antigravity::SESSIONS),
            antigravity::SIGN_IN_HOLDS_HISTORY,
        ),
        Harness::OpenCode => (
            &[(OPENCODE_DATA_DIR, OPENCODE_DATABASE)],
            &[
                opencode::INSTRUCTIONS,
                opencode::SKILLS,
                opencode::COMMANDS,
                opencode::AGENTS,
            ],
            None,
            opencode::SIGN_IN_HOLDS_HISTORY,
        ),
    };
    let mut managed = managed.to_vec();
    // The sign-in's share covers the plugins' data directories that `ap build`
    // made. A kept home has them too, with what the agent wrote in them.
    if harness == Harness::Codex && !home {
        managed.push(codex::PLUGIN_DATA);
    }
    let beneath = |root: &str| -> Vec<&'static str> {
        (managed.iter())
            .filter_map(|path| path.strip_prefix(root)?.strip_prefix('/'))
            .collect()
    };
    let mut kept = Vec::new();
    let mut environment = Vec::new();
    if home {
        let relative = |path: &str| {
            (path.strip_prefix(HOME))
                .and_then(|path| path.strip_prefix('/'))
                .expect("each harness keeps its configuration in the home")
                .to_owned()
        };
        // Without `login`, every harness's, so a sign-in kept before a
        // change of `AGENT` leaves the home too.
        let mut left_out: Vec<String> = match login {
            true => Vec::new(),
            false => (LOGIN_FILES.iter())
                .flat_map(|(configuration, names)| {
                    let relative = relative(configuration);
                    names.iter().map(move |name| format!("{relative}/{name}"))
                })
                .collect(),
        };
        if harness == Harness::Antigravity {
            left_out.push(relative(antigravity::MCP_STARTED));
        }
        kept.push(Kept {
            keeps: Keeps::Home(left_out),
            path: HOME,
            from_image: beneath(HOME),
            history: false,
        });
    }
    if login && !home {
        for &(directory, signed_in) in sign_ins {
            kept.push(Kept {
                keeps: Keeps::SignIn(signed_in),
                path: directory,
                from_image: beneath(directory),
                history: sign_in_history,
            });
        }
    }
    if login && harness == Harness::Claude {
        environment.push((claude::CONFIG_DIR_VARIABLE, CLAUDE_CONFIG_DIR));
    }
    if let Some(path) = history.filter(|_| sessions || home) {
        kept.push(Kept {
            keeps: Keeps::Sessions,
            path,
            from_image: Vec::new(),
            history: true,
        });
        if harness == Harness::Codex && !home {
            environment.push((codex::SQLITE_HOME, codex::RUN_SQLITE_HOME));
        }
    }
    (kept, environment)
}

/// How much of a kept session's file the session reader reads: the start
/// of the file, where each harness says which session it is. Codex's first
/// line holds its instructions, which take tens of kilobytes.
pub const SESSION_HEAD: usize = 1 << 20;

/// The most files and directories the session reader lists in a history.
/// A history with more fails to resume.
const SESSION_ENTRIES: usize = 1_000_000;

/// How many of a history's latest files the session reader reads, newest
/// first, for a session to resume.
const SESSION_TRIES: usize = 64;

/// The bytes of a SQLite write-ahead log's header, which every frame
/// follows.
const WAL_HEADER: u64 = 32;

/// The ID of `harness`'s latest session in one of the guest directories
/// `directories`, and that directory, or `None` if it has none, from
/// SPEC.md's `PERSIST`. The first is the run's working directory, and the
/// others are paths that the same host directory had in earlier runs. None
/// has a symlink in it, because a harness records the path that the guest's
/// kernel resolves. `history` is the host directory that holds what the guest
/// sees at the path that [`persisted`] gives the sessions, and `keeps` says
/// whether the guest still sees a file there, by its path in `history`, as
/// [`crate::pending::keeps`] does. The latest is the one whose file changed
/// last, as the harness appends to a session in place.
///
/// The agent wrote those files, so the reader is strict and bounded. It
/// lists at most [`SESSION_ENTRIES`] entries, keeps the [`SESSION_TRIES`]
/// files that changed last, and reads at most [`SESSION_HEAD`] bytes of
/// each, newest first. A file that isn't a session in one of `directories`,
/// as [`session`] reads it, is passed over. It follows no symlink. The share
/// server keeps none in `history` either: it keeps a symlink the agent made
/// as an empty regular file, which is no session. It finds none of OpenCode's,
/// whose [`opencode::resume`] asks OpenCode itself.
pub fn latest_session(
    harness: Harness,
    history: &Path,
    keeps: &dyn Fn(&Path) -> bool,
    directories: &[String],
) -> io::Result<Option<(String, String)>> {
    latest_within(harness, history, keeps, directories, SESSION_ENTRIES)
}

/// [`latest_session`], listing at most `entries` entries.
fn latest_within(
    harness: Harness,
    history: &Path,
    keeps: &dyn Fn(&Path) -> bool,
    directories: &[String],
    entries: usize,
) -> io::Result<Option<(String, String)>> {
    let mut listing = Listing {
        keeps: &|path| path.strip_prefix(history).is_ok_and(keeps),
        left: entries,
        newest: BinaryHeap::new(),
    };
    match harness {
        Harness::Claude => {
            // Two directories can have one name here, such as `a_b` and `a-b`.
            let names: BTreeSet<String> = (directories.iter())
                .map(|directory| {
                    let mut name = claude::session_directory(directory);
                    name.truncate(claude::SESSION_DIRECTORY + 1);
                    name
                })
                .collect();
            for name in names {
                // Claude Code shortens a longer name, and ends it with a
                // hash, so each directory that starts as it does is read,
                // and the `cwd` in each session picks the right one.
                if name.len() > claude::SESSION_DIRECTORY {
                    let start = |found: &[u8]| found.starts_with(name.as_bytes());
                    listing.list(history, 1, &start, false)?;
                } else {
                    listing.list(&history.join(name), 0, &|_| false, false)?;
                }
            }
        }
        Harness::Codex => {
            let day = |name: &[u8]| name.iter().all(u8::is_ascii_digit);
            listing.list(history, codex::SESSION_DEPTH, &day, false)?;
        }
        Harness::Antigravity => {
            listing.list(history, 0, &|_| false, true)?;
        }
        Harness::OpenCode => {}
    }
    // The latest first, and of two that changed at once, the one named last.
    let mut head = Vec::new();
    for Reverse((_, name, path)) in listing.newest.into_sorted_vec() {
        head.clear();
        if !read_head(&path, &mut head)? {
            continue;
        }
        let found = directories.iter().find_map(|directory| {
            let id = session(harness, name.as_encoded_bytes(), &head, directory)?;
            Some((id, directory.clone()))
        });
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

/// The files of a history that the session reader has listed so far.
struct Listing<'a> {
    /// Whether the guest still sees the file at a path.
    keeps: &'a dyn Fn(&Path) -> bool,
    /// How many more entries it may list.
    left: usize,
    /// The [`SESSION_TRIES`] files that changed last, each with when it
    /// changed, its name, and its path, the oldest on top.
    newest: BinaryHeap<Reverse<(SystemTime, std::ffi::OsString, PathBuf)>>,
}

impl Listing<'_> {
    /// Lists the regular files kept in `dir`, or in its directories `depth`
    /// levels down whose names are `named`, such as Codex's days, or the
    /// directories Claude Code names for a long path. A missing `dir` has
    /// none.
    fn list(
        &mut self,
        dir: &Path,
        depth: usize,
        named: &dyn Fn(&[u8]) -> bool,
        with_wal: bool,
    ) -> io::Result<()> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            self.left = self.left.checked_sub(1).ok_or_else(|| {
                io::Error::other("the history has too many files and directories to read")
            })?;
            // The file type of an entry is its own, so no symlink is
            // followed.
            let kind = entry.file_type()?;
            let name = entry.file_name();
            if depth > 0 && kind.is_dir() && named(name.as_encoded_bytes()) {
                self.list(&entry.path(), depth - 1, named, with_wal)?;
            } else if depth == 0 && kind.is_file() {
                if with_wal && !name.as_encoded_bytes().ends_with(b".db") {
                    continue;
                }
                let path = entry.path();
                if !(self.keeps)(&path) {
                    continue;
                }
                let mut changed = entry.metadata()?.modified()?;
                if with_wal {
                    let mut wal = path.as_os_str().to_os_string();
                    wal.push("-wal");
                    let wal = PathBuf::from(wal);
                    // A log with only its header holds no change, and
                    // Antigravity opens each conversation's log when it starts.
                    if let Ok(meta) = fs::symlink_metadata(&wal)
                        && meta.is_file()
                        && meta.len() > WAL_HEADER
                        && (self.keeps)(&wal)
                        && let Ok(wal_changed) = meta.modified()
                    {
                        changed = changed.max(wal_changed);
                    }
                }
                self.newest.push(Reverse((changed, name, path)));
                if self.newest.len() > SESSION_TRIES {
                    self.newest.pop();
                }
            }
        }
        Ok(())
    }
}

/// Reads at most [`SESSION_HEAD`] bytes of the file at `path` into `head`,
/// and returns whether it was a regular file to read. It follows no
/// symlink, and waits for no writer.
fn read_head(path: &Path, head: &mut Vec<u8>) -> io::Result<bool> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let file = match file {
        Ok(file) => file,
        // Gone since it was listed, or made a symlink.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Ok(false),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Ok(false);
    }
    file.take(SESSION_HEAD as u64).read_to_end(head)?;
    Ok(true)
}

/// The ID of the session in the file named `name`, whose first bytes are
/// `head`, if it is a session of `harness` in the guest directory
/// `directory` that the harness resumes, from [`claude::session`],
/// [`codex::session`], and [`antigravity::session`]. The ID is a UUID.
pub fn session(harness: Harness, name: &[u8], head: &[u8], directory: &str) -> Option<String> {
    match harness {
        Harness::Claude => claude::session(name, head, directory),
        Harness::Codex => codex::session(name, head, directory),
        Harness::Antigravity => antigravity::session(name, head),
        Harness::OpenCode => None,
    }
}

/// The arguments that resume the session `id`, from [`latest_session`],
/// after the harness's other options and before its prompt: Claude Code's
/// `--resume`, Codex's `resume` subcommand, and Antigravity's `--resume`.
/// OpenCode has [`opencode::resume`] in its place.
/// `codex exec resume` takes fewer options than `codex exec`, and refuses
/// `--add-dir`, so they all come before it. Codex 0.172.0 resumes a session
/// by its ID, whatever started it, where `--last` passes over a headless
/// one. Both go on in the working directory when the session names another
/// one, though an interactive Codex 0.171.0 first asks which to use, unless
/// `-C` names one.
pub fn resume(harness: Harness, id: &str) -> Vec<String> {
    match harness {
        Harness::Claude => claude::resume_arguments(id),
        Harness::Codex => codex::resume_arguments(id),
        Harness::Antigravity => antigravity::resume_arguments(id),
        Harness::OpenCode => opencode::resume_arguments(id),
    }
}

/// Whether `text` is a UUID, in hex digits and hyphens, as both harnesses
/// write a session's ID. Nothing else in a session's file reaches the
/// harness's command line.
fn uuid(text: &[u8]) -> bool {
    guest::claude_trace::is_uuid(text)
}

/// `line` as one JSON object of a session's file, which names no member
/// twice, at its top or in the object `inner` names, if it has one.
fn session_line(line: &[u8], inner: Option<&str>) -> Option<Value> {
    let value = json::object(line, SESSION_HEAD).ok()?;
    let once = |value: &Value| {
        (value.as_object()).is_some_and(|members| json::repeated(members).is_none())
    };
    let inner = inner.and_then(|inner| value.get(inner));
    (once(&value) && inner.is_none_or(once)).then_some(value)
}

/// The names in `path`, with `.` and `..` resolved by name alone, and no
/// empty ones. A `..` at the start names nothing.
pub fn parts(path: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts
}

/// The format of MCP configuration native to `harness`, which a source with
/// both a `.mcp.json` and an `mcp.json` is read from, as SPEC.md's MCP
/// section says.
pub fn mcp_format(harness: Harness) -> Format {
    match harness {
        Harness::Claude => Format::ClaudeCode,
        Harness::Codex | Harness::Antigravity | Harness::OpenCode => Format::AgentPlugins,
    }
}

/// The file the adapter for `harness` writes `servers` in, by guest path,
/// with its content, from SPEC.md's MCP section.
pub fn mcp_file(harness: Harness, servers: &[Server]) -> (&'static str, Vec<u8>) {
    match harness {
        Harness::Claude => (claude::MCP_CONFIG, claude::mcp(servers)),
        Harness::Codex => (codex::MCP_CONFIG, codex::mcp(servers)),
        Harness::Antigravity => (antigravity::MCP_CONFIG, antigravity::mcp(servers)),
        Harness::OpenCode => (opencode::CONFIG, opencode::extensions(servers, &[])),
    }
}

/// Where the adapter for `harness` puts the plugins from `PLUGIN`, each in
/// the directory below it that [`plugin_dir`] names. OpenCode gets the
/// components of each in directories of their own, as [`plugin::translate`]
/// says.
pub fn plugins(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => claude::PLUGINS,
        Harness::Codex => codex::PLUGINS,
        Harness::Antigravity => antigravity::PLUGINS,
        Harness::OpenCode => opencode::PLUGINS,
    }
}

/// The directory in [`plugins`] of the plugin named `name`, which is the
/// `number`th of its `PLUGIN` instruction, counted from 1. It depends on no
/// other instruction, so neither does the layer that holds it.
pub fn plugin_dir(harness: Harness, number: usize, name: &str) -> String {
    match harness {
        Harness::Claude => claude::plugin_dir(number, name),
        Harness::Codex => codex::plugin_dir(name),
        Harness::Antigravity => antigravity::plugin_dir(name),
        Harness::OpenCode => name.to_string(),
    }
}

/// The directories in [`plugins`] that a run's command line names, by guest
/// path, for an agent with `layers` in the store at `root`.
pub fn plugin_dirs(
    harness: Harness,
    root: &Path,
    layers: &[::store::Layer],
) -> io::Result<Vec<String>> {
    match harness {
        Harness::Claude => claude::plugin_dirs(root, layers),
        Harness::Codex | Harness::Antigravity | Harness::OpenCode => Ok(Vec::new()),
    }
}

/// Each layer from a `PLUGIN` in `layers`, in order, open from the store at
/// `root`, with the names in its directory `plugins`.
fn plugin_layers(
    root: &Path,
    layers: &[::store::Layer],
    plugins: &str,
) -> impl Iterator<Item = io::Result<(File, Vec<String>)>> {
    let store = ::store::Layers::new(root);
    (layers.iter())
        .filter(|layer| layer.instruction.starts_with("PLUGIN "))
        .map(move |layer| {
            let mut image = store.open(&layer.digest)?;
            let names = erofs::read_dir(&mut image, plugins.as_bytes())?.unwrap_or_default();
            let names = names.iter().map(|name| String::from_utf8_lossy(name));
            let names = names.map(|name| name.into_owned()).collect();
            Ok((image, names))
        })
}

/// Whether the adapter for `harness` writes the MCP servers of a plugin in
/// [`mcp_file`], beside those from `MCP`. Any other harness reads them in the
/// plugin.
pub fn registers_plugins(harness: Harness) -> bool {
    harness == Harness::OpenCode
}

/// Whether `harness` finds none of `plugin`'s skills when `SKILL` installs one
/// named `skill`. OpenCode has the plugin's in a folder named after it in
/// [`skills`], and looks for no skill inside another.
pub fn hides_skills(harness: Harness, skill: &str, plugin: &Plugin) -> bool {
    harness == Harness::OpenCode && plugin.name == skill && !plugin.skills.is_empty()
}

/// The manifest the adapter for `harness` writes in a plugin of its own
/// format named `name`, relative to the plugin's directory, with its
/// content, if the plugin needs one: a Claude Code plugin with none of its
/// own, from [`claude::manifest`].
pub fn plugin_manifest(
    harness: Harness,
    name: &str,
    has_one: bool,
) -> Option<(&'static str, Vec<u8>)> {
    match harness {
        Harness::Claude => (!has_one).then(|| claude::manifest(name)),
        Harness::Codex | Harness::Antigravity | Harness::OpenCode => None,
    }
}

/// `ap`'s own MCP server, from SPEC.md's `Agents calling agents`, which the
/// guest serves on its loopback over streamable HTTP.
fn own_server() -> Server {
    let url = format!("http://127.0.0.1:{}{}", guest::mcp::PORT, guest::mcp::PATH);
    Server {
        name: guest::mcp::NAME.to_owned(),
        by_name: Default::default(),
        transport: Transport::Http {
            url,
            headers: BTreeMap::new(),
        },
    }
}

/// Whether an agent of the tier `os`, whose `POLICY` allows it to call an
/// agent if `calls`, has [`own_server`]. The adapter then writes it in the
/// file that holds the agent's MCP servers, and points the harness at that
/// file. The guest serves the server when it offers a tool: in the
/// `desktop` tier, which has the computer-use tools, and to an agent that
/// may call an agent, in every tier.
pub fn has_own_server(os: Os, calls: bool) -> bool {
    os == Os::Desktop || calls
}

/// How long the harness may wait for a call to a tool of `server`, when the
/// adapter raises the harness's own limit, from SPEC.md's `Agents calling
/// agents`: a run's time limit for [`own_server`], and none for any other,
/// such as a plugin's server that has its name. No call outlasts its run,
/// so this covers the longest call the server takes, such as a `batch` of
/// 32 steps that each wait out their own time limits, past either harness's
/// own limit.
fn tool_limit(server: &Server) -> Option<Duration> {
    (*server == own_server()).then_some(crate::runs::TIMEOUT)
}

/// The files the adapter for `harness` writes for MCP servers and plugins,
/// each by guest path, with its content: the file that holds `servers`,
/// when there are some to write, from [`mcp_file`], for Codex, the tables in
/// that file that turn on each of `plugins`, and for OpenCode, the limits of
/// their subagents, also in that file. For an agent of the tier `os`, whose
/// `POLICY` allows it to call an agent if `calls`, that [`has_own_server`], the
/// file also holds [`own_server`] after `servers`, and holds it alone when there
/// are none. Claude Code gets its plugins on its command line.
pub fn extension_files(
    harness: Harness,
    (os, calls): (Os, bool),
    servers: Option<&[Server]>,
    plugins: &[Plugin],
) -> Vec<(&'static str, Vec<u8>)> {
    let with_own;
    let servers = if has_own_server(os, calls) {
        with_own = [servers.unwrap_or_default(), &[own_server()]].concat();
        Some(with_own.as_slice())
    } else {
        servers
    };
    let mcp = servers.map(|servers| mcp_file(harness, servers));
    match harness {
        Harness::Codex if !plugins.is_empty() => {
            let mut content = mcp.map(|(_, content)| content).unwrap_or_default();
            let tables = codex::plugins(plugins.iter().map(|plugin| plugin.name.as_str()));
            if !content.is_empty() {
                content.push(b'\n');
            }
            content.extend(tables);
            vec![(codex::MCP_CONFIG, content)]
        }
        Harness::OpenCode => {
            let subagents: Vec<_> = plugins
                .iter()
                .flat_map(plugin::opencode_subagents)
                .collect();
            match subagents.is_empty() {
                true => mcp.into_iter().collect(),
                false => {
                    let servers = servers.unwrap_or_default();
                    vec![(opencode::CONFIG, opencode::extensions(servers, &subagents))]
                }
            }
        }
        _ => mcp.into_iter().collect(),
    }
}

/// The transport of `transport`, if `harness` doesn't have it. Only Claude
/// Code has more than stdio and Streamable HTTP.
fn missing_transport(harness: Harness, transport: &Transport) -> Option<&'static str> {
    match transport {
        _ if harness == Harness::Claude => None,
        Transport::Sse { .. } => Some("sse"),
        Transport::WebSocket { .. } => Some("ws"),
        Transport::Stdio { .. } | Transport::Http { .. } => None,
    }
}

/// The variable that a `${...}` with `inner` between its braces names, and
/// its default, if it has one, as `${VAR}` and `${VAR:-default}` do.
fn reference(inner: &str) -> Option<(&str, Option<&str>)> {
    let (name, default) = match inner.split_once(":-") {
        Some((name, default)) => (name, Some(default)),
        None => (inner, None),
    };
    agentfile::is_variable_name(name).then_some((name, default))
}

/// Finds the next valid `${VAR}` or `${VAR:-default}` reference in `rest`,
/// returning its byte range `(start, end)`, variable name, and default.
fn next_reference(rest: &str) -> Option<(usize, usize, &str, Option<&str>)> {
    let mut offset = 0;
    while let Some(rel) = rest[offset..].find("${") {
        let start = offset + rel;
        let from = &rest[start..];
        let close = from.find('}')?;
        if let Some((name, default)) = reference(&from[2..close]) {
            return Some((start, start + close + 1, name, default));
        }
        offset = start + 2;
    }
    None
}

/// Each `${VAR}` and `${VAR:-default}` reference in `text`, in order, with its
/// name and optional default.
pub fn references(text: &str) -> Vec<(&str, Option<&str>)> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some((_, end, name, default)) = next_reference(rest) {
        found.push((name, default));
        rest = &rest[end..];
    }
    found
}

/// `text` with each [`reference`] in it, in a single pass, replaced by what
/// `replace` gives for the whole of it, its name, and its default. One that
/// `replace` gives nothing for stays.
fn with_references(
    text: &str,
    mut replace: impl FnMut(&str, &str, Option<&str>) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((start, end, name, default)) = next_reference(rest) {
        out.push_str(&rest[..start]);
        let whole = &rest[start..end];
        match replace(whole, name, default) {
            Some(replacement) => {
                out.push_str(&replacement);
                rest = &rest[end..];
            }
            None => {
                out.push_str("${");
                rest = &rest[start + 2..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Variables of the guest and their values, of which the last with a name wins.
pub type Variables = [(Vec<u8>, Vec<u8>)];

/// Replaces the `${VAR}` and `${VAR:-default}` references in `text`, except
/// those in `left`, in a single pass with their values in `env`, returning
/// whether `text` changed.
fn expand(text: &mut String, env: &Variables, left: &[&str]) -> bool {
    let expanded = with_references(text, |whole, name, default| {
        let value = (env.iter().rev())
            .find(|(key, _)| key == name.as_bytes())
            .and_then(|(_, value)| std::str::from_utf8(value).ok());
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

/// Why `harness` can't register `server`, if it can't, as
/// [`missing_transport`] says.
pub fn unregistered(harness: Harness, server: &Server) -> Option<String> {
    let missing = missing_transport(harness, &server.transport)?;
    let name = name(harness);
    Some(format!(
        "{name} has no `{missing}` transport, so the MCP server `{}` isn't registered",
        server.name
    ))
}

/// Why `harness` at `version` won't start `server`, if it won't: Codex
/// starts a server only by a name of the characters it takes.
pub fn unstarted(harness: Harness, version: &str, server: &Server) -> Option<String> {
    match harness {
        Harness::Claude | Harness::Antigravity | Harness::OpenCode => None,
        Harness::Codex => (!codex::starts(version, &server.name)).then(|| {
            format!(
                "Codex {version} won't start the MCP server `{}`, because a name it starts has \
                 only ASCII letters, digits, and `{}`",
                server.name,
                codex::name_punctuation(version)
            )
        }),
    }
}

/// The warning for `server` when `harness` won't expand a `${VAR}` in it, so
/// the server gets the text as it is: Codex expands none in its configuration.
pub fn unexpanded(harness: Harness, server: &Server) -> Option<String> {
    match harness {
        Harness::Claude | Harness::Antigravity | Harness::OpenCode => None,
        Harness::Codex => codex::unexpanded(&server.transport).then(|| {
            format!(
                "Codex expands no `${{VAR}}` in its configuration, so the MCP server `{}` gets \
                 it as it is",
                server.name
            )
        }),
    }
}

/// The request headers that the proxy may put a hidden secret's value in,
/// for a run of `harness`.
pub fn headers(harness: Harness) -> &'static [&'static str] {
    match harness {
        Harness::Claude => claude::HEADERS,
        Harness::Codex => codex::HEADERS,
        Harness::Antigravity => antigravity::HEADERS,
        Harness::OpenCode => opencode::HEADERS,
    }
}

/// The query parameters that a key's host reads a credential from, in a run
/// of `harness`, so the proxy refuses a request to it that has one.
pub fn parameters(harness: Harness) -> &'static [&'static str] {
    match harness {
        Harness::Antigravity => antigravity::PARAMETERS,
        Harness::Claude | Harness::Codex | Harness::OpenCode => &[],
    }
}

/// The paths where a key's host reads a credential from a request's body, in
/// a run of `harness`, so the proxy refuses a request to one.
pub fn paths(harness: Harness) -> &'static [&'static str] {
    match harness {
        Harness::Antigravity => antigravity::PATHS,
        Harness::Claude | Harness::Codex | Harness::OpenCode => &[],
    }
}

/// The headers that a key's host reads a credential from, and the proxy never
/// puts one in, in a run of `harness`, so it refuses a request that has one.
pub fn refused_headers(harness: Harness) -> &'static [&'static str] {
    match harness {
        Harness::Antigravity => antigravity::REFUSED_HEADERS,
        Harness::Claude | Harness::Codex | Harness::OpenCode => &[],
    }
}

/// What a header's value holds when a key's host reads a credential from the
/// request's body, in a run of `harness`, so the proxy refuses the request.
pub fn values(harness: Harness) -> &'static [&'static str] {
    match harness {
        Harness::Antigravity => antigravity::VALUES,
        Harness::Claude | Harness::Codex | Harness::OpenCode => &[],
    }
}

/// How `AUTH key` or `AUTH token` signs a harness in, from SPEC.md's AUTH
/// section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignIn {
    /// The variable that `ap` reads on your host, and sets in the guest.
    pub variable: &'static str,
    /// The hosts the proxy swaps a key's value in on. A token has none, and
    /// the guest gets its value.
    pub hosts: &'static [&'static str],
}

/// How `auth` signs `harness` in, with the `provider` that [`reserved`]
/// takes, or `None` for `AUTH login`, which signs in through the harness's
/// own flow, and for a method the harness doesn't have.
pub fn sign_in(harness: Harness, provider: Option<&str>, auth: Auth) -> Option<SignIn> {
    match (harness, auth) {
        (_, Auth::Login)
        | (Harness::Codex | Harness::Antigravity | Harness::OpenCode, Auth::Token) => None,
        (Harness::Claude, Auth::Key) => Some(SignIn {
            variable: claude::KEY,
            hosts: claude::KEY_HOSTS,
        }),
        (Harness::Claude, Auth::Token) => Some(SignIn {
            variable: claude::TOKEN,
            hosts: &[],
        }),
        (Harness::Codex, Auth::Key) => Some(SignIn {
            variable: codex::KEY,
            hosts: codex::KEY_HOSTS,
        }),
        (Harness::Antigravity, Auth::Key) => Some(SignIn {
            variable: antigravity::KEY,
            hosts: antigravity::KEY_HOSTS,
        }),
        (Harness::OpenCode, Auth::Key) => {
            let known = opencode::provider(provider?)?;
            Some(SignIn {
                variable: known.key,
                hosts: known.key_hosts(),
            })
        }
    }
}

/// The files a run writes in the guest, each by guest path, with what it
/// holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunFiles {
    /// Written in the run's root, in place of what the image has there.
    pub written: Vec<(&'static str, Vec<u8>)>,
    /// Written once the shares are mounted, and only where nothing is.
    pub absent: Vec<(&'static str, Vec<u8>)>,
}

/// The files a run writes in the guest for `harness` when it starts in
/// `directory`, and `AUTH key` gives it `placeholder`, if it does: Claude
/// Code's first-launch state, which trusts `directory` and approves the
/// placeholder. That is [`claude::STATE`], or with `login`,
/// [`claude::LOGIN_STATE`] in the agent's sign-in, written only when it is
/// absent, as SPEC.md's `PERSIST` says. Where the agent keeps one, the guest
/// adds to it what [`resolved_file`] gives. Codex gets [`codex::SIGNED_IN`],
/// only when there is a placeholder for it to hold.
pub fn run_files(
    harness: Harness,
    directory: &str,
    placeholder: Option<&[u8]>,
    login: bool,
) -> RunFiles {
    match (harness, login) {
        (Harness::Claude, false) => RunFiles {
            written: vec![(claude::STATE, claude::state(directory, placeholder))],
            absent: Vec::new(),
        },
        (Harness::Claude, true) => RunFiles {
            written: Vec::new(),
            absent: vec![(claude::LOGIN_STATE, claude::state(directory, placeholder))],
        },
        (Harness::Codex, _) => RunFiles {
            written: (placeholder.iter())
                .map(|key| (codex::SIGNED_IN, codex::signed_in(key)))
                .collect(),
            absent: Vec::new(),
        },
        (Harness::OpenCode, _) => RunFiles::default(),
        (Harness::Antigravity, false) => RunFiles {
            written: vec![(
                antigravity::SETTINGS,
                antigravity::settings(directory, placeholder.is_some()),
            )],
            absent: Vec::new(),
        },
        (Harness::Antigravity, true) => RunFiles {
            written: Vec::new(),
            absent: vec![(
                antigravity::SETTINGS,
                antigravity::settings(directory, placeholder.is_some()),
            )],
        },
    }
}

/// Reads a file at a guest path from the agent's configuration layer.
pub type Configured<'a> = &'a dyn Fn(&str) -> Result<Option<Vec<u8>>, String>;

/// What a harness's adapter needs to prepare per-run files and its initial
/// prompt once the run's environment and shares are assembled.
pub struct RunContext<'a> {
    pub settings: &'a agentfile::Settings,
    pub auth: Option<Auth>,
    pub version: &'a str,
    pub taking: Taking,
    pub resume: bool,
    pub keeps_home: bool,
    pub directory: &'a str,
    pub workspace: &'a [&'a str],
    pub env: &'a BTreeMap<Vec<u8>, Vec<u8>>,
    pub root: &'a Path,
    pub layers: &'a [::store::Layer],
    pub prompt_path: &'a str,
    pub configured: Configured<'a>,
}

impl RunContext<'_> {
    /// The harness's whole environment in the guest, which sets some
    /// variables itself, for an adapter that expands variables.
    fn guest_env(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut env = Vec::from_iter(self.env.clone());
        guest::agent::name_bundle(&mut env);
        if self.settings.os == Os::Desktop {
            guest::agent::name_display(&mut env);
        }
        env
    }
}

/// Per-run files, variables, and prompt state prepared by [`prepare_run`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedRun {
    /// Extra files to write in the guest root, by guest path.
    pub files: Vec<(String, Vec<u8>)>,
    /// Variables to add to the run's.
    pub env: Vec<(String, String)>,
    /// The prompt left for the guest to deliver, or `Some(Vec::new())` when
    /// the adapter took it over.
    pub prompt: Option<Vec<u8>>,
    /// The prompt the adapter took over to pass via [`finish_argv`], if any.
    pub adapter_prompt: Option<Vec<u8>>,
}

impl PreparedRun {
    /// A run whose harness needs no extra files or variables, and leaves
    /// `prompt` to the guest.
    pub(super) fn with_prompt(prompt: Option<Vec<u8>>) -> Self {
        Self {
            files: Vec::new(),
            env: Vec::new(),
            prompt,
            adapter_prompt: None,
        }
    }
}

/// Prepares per-run configuration files, variables, and initial prompt
/// delivery for `context`'s harness.
pub fn prepare_run(
    context: &RunContext<'_>,
    prompt: Option<Vec<u8>>,
) -> Result<PreparedRun, String> {
    match context.settings.agent.harness {
        Harness::Claude => claude::prepare_run(context, prompt),
        Harness::Codex => codex::prepare_run(context, prompt),
        Harness::Antigravity => antigravity::prepare_run(context, prompt),
        Harness::OpenCode => opencode::prepare_run(context, prompt),
    }
}

/// The harness's arguments after its executable, up to the prompt, for the
/// agent's `settings`, `auth`, and `calls` (whether `POLICY` allows calling an
/// agent), at `version`, taking prompts as `taking` says, with `mcp` and the
/// `plugins` from [`plugin_dirs`], `workspace` directories from [`workspace`],
/// and the host-found session `resumed`, if any.
pub fn run_arguments(
    (settings, auth, calls): (&agentfile::Settings, Option<Auth>, bool),
    version: &str,
    taking: Taking,
    (mcp, plugins): (bool, &[String]),
    workspace: &[&str],
    resumed: Option<&str>,
) -> Vec<String> {
    match settings.agent.harness {
        Harness::Claude => claude::run_arguments(
            settings,
            version,
            taking,
            (mcp, calls, plugins),
            workspace,
            resumed,
        ),
        Harness::Codex => codex::run_arguments(settings, version, taking, workspace, resumed),
        Harness::Antigravity => {
            antigravity::run_arguments(settings, auth, version, taking, workspace, resumed)
        }
        Harness::OpenCode => opencode::run_arguments(settings, taking, resumed),
    }
}

/// Finishes `argv` (executable and [`run_arguments`]) as guest bytes, applying
/// any in-guest resume wrapper and adapter-handled prompt from
/// [`prepare_run`]. A run that resumes a session gives `looks_in`, the guest
/// paths that its working directory, `directory`, has had, as [`latest_session`]
/// takes them.
pub fn finish_argv(
    argv: Vec<String>,
    settings: &agentfile::Settings,
    agent: &str,
    directory: &str,
    looks_in: Option<&[String]>,
    adapter_prompt: Option<&[u8]>,
) -> Vec<Vec<u8>> {
    match settings.agent.harness {
        Harness::Claude => claude::finish_argv(argv),
        Harness::Codex => codex::finish_argv(argv),
        Harness::Antigravity => antigravity::finish_argv(argv),
        Harness::OpenCode => {
            opencode::finish_argv(argv, settings, agent, directory, looks_in, adapter_prompt)
        }
    }
}

/// `argv` as raw byte strings for the guest.
pub(super) fn argv_bytes(argv: Vec<String>) -> Vec<Vec<u8>> {
    argv.into_iter().map(String::into_bytes).collect()
}

/// The guest directory whose transcripts the guest prints what a run left out
/// from, when `harness` needs that for `taking`.
pub fn transcripts(harness: Harness, taking: Taking) -> Option<&'static str> {
    match harness {
        Harness::Claude => claude::TRANSCRIPTS,
        Harness::Codex => codex::TRANSCRIPTS,
        Harness::Antigravity => antigravity::transcripts(taking),
        Harness::OpenCode => opencode::TRANSCRIPTS,
    }
}

/// The MCP servers whose hold on the first prompt the guest ends, when
/// `harness` holds it for too long by itself for `taking`.
pub fn held_servers(harness: Harness, taking: Taking) -> Option<guest::protocol::Servers> {
    match harness {
        Harness::Antigravity => antigravity::held_servers(taking),
        Harness::Claude | Harness::Codex | Harness::OpenCode => None,
    }
}

/// The guest directory and format that `harness` keeps the session file of a
/// run in the guest directory `directory` in, when the guest reads the run's
/// turns from it, as [`guest::transcript`] says. A run that resumes a session
/// gives the directory that [`latest_session`] found it in, because Claude
/// Code goes on writing the session's file where it is.
pub fn session_files(harness: Harness, directory: &str) -> Option<guest::protocol::SessionFiles> {
    match harness {
        Harness::Claude => Some(claude::session_files(directory)),
        Harness::Codex => Some(codex::session_files()),
        Harness::Antigravity | Harness::OpenCode => None,
    }
}

/// How the guest replays a finished headless or interactive run's transcript
/// through the harness's ACP server (`session/list` and `session/load`), as
/// [`guest::replay`] says. A run that resumes a session gives `looks_in`, as
/// [`finish_argv`] takes it. `has_env` reports whether a variable is already set
/// in the run's environment.
pub fn replay(
    harness: Harness,
    looks_in: Option<&[String]>,
    has_prior_sessions: bool,
    resumed_session: Option<String>,
    has_env: impl Fn(&str) -> bool,
) -> Option<guest::protocol::Replay> {
    let (arguments, env, auth_method, read_model, preserve_files) = match harness {
        Harness::Antigravity => {
            let key = (!has_env(antigravity::KEY)).then(|| {
                let placeholder = b"ap-replay-offline".to_vec();
                (antigravity::KEY.into(), Some(placeholder))
            });
            // `agy acp`'s `authenticate` writes this cache file; restore it
            // after each replay pass so `AUTH login` + `PERSIST home` keeps
            // its remembered sign-in state intact.
            let state = b"/home/agent/.gemini/antigravity-cli/cache/acp-auth-state.json".to_vec();
            let method = antigravity::AUTH_KEY_METHOD.to_owned();
            let env = key.into_iter().collect();
            let arguments = antigravity::REPLAY_ARGUMENTS;
            (arguments, env, Some(method), false, vec![state])
        }
        // `opencode acp` loads no session while its catalog has no model, and
        // the run can end with no provider left in it but the free models.
        Harness::OpenCode => {
            let denies = opencode::REPLAY_DENIES.into();
            let env = vec![
                (opencode::DISABLE_FREE_MODELS.into(), None),
                (opencode::REPLAY_POLICIES.into(), Some(denies)),
            ];
            (&["acp"][..], env, None, true, Vec::new())
        }
        Harness::Claude | Harness::Codex => return None,
    };
    let mut argv = vec![binary_path(harness)];
    argv.extend(arguments.iter().map(|&argument| argument.to_owned()));
    let find_resumed = match (harness, looks_in) {
        (Harness::OpenCode, Some(looks_in)) => opencode::find_latest(&argv[0], looks_in),
        _ => Vec::new(),
    };
    Some(guest::protocol::Replay {
        argv: argv_bytes(argv),
        env,
        auth_method,
        read_model,
        resume: looks_in.is_some(),
        has_prior_sessions,
        resumed_session,
        find_resumed: argv_bytes(find_resumed),
        preserve_files,
    })
}

/// The command name in `/usr/local/bin` that `harness`'s adapter starts.
pub fn binary(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => claude::BINARY,
        Harness::Codex => codex::BINARY,
        Harness::Antigravity => antigravity::BINARY,
        Harness::OpenCode => opencode::BINARY,
    }
}

/// The guest path in `/usr/local/bin` for an executable named `name`.
fn bin_path(name: &str) -> String {
    format!("/usr/local/bin/{name}")
}

/// Where the harness layer puts `harness`'s executable, which its adapter
/// starts.
pub fn binary_path(harness: Harness) -> String {
    bin_path(binary(harness))
}

/// The error for a locked `harness` at `version` that `ap` doesn't support,
/// if any.
pub fn unsupported(harness: Harness, version: &str) -> Option<String> {
    match harness {
        Harness::Claude => claude::unsupported(version),
        Harness::Codex => codex::unsupported(version),
        Harness::Antigravity => antigravity::unsupported(version),
        Harness::OpenCode => opencode::unsupported(version),
    }
}

/// The effort level that `model` ends in when `harness` reads a level there
/// and it conflicts with `effort`, if any.
pub fn other_level(harness: Harness, model: &str, effort: Effort) -> Option<&'static str> {
    match harness {
        Harness::Claude => claude::other_level(model, effort),
        Harness::Codex => codex::other_level(model, effort),
        Harness::Antigravity => antigravity::other_level(model, effort),
        Harness::OpenCode => opencode::other_level(model, effort),
    }
}

/// The warning for an `EFFORT` that `harness` at `version` doesn't take, if
/// any.
pub fn effort_warning(harness: Harness, version: &str, effort: Effort) -> Option<String> {
    match harness {
        Harness::Claude => claude::effort_warning(version, effort),
        Harness::Codex => codex::effort_warning(version, effort),
        Harness::Antigravity => antigravity::effort_warning(version, effort),
        Harness::OpenCode => opencode::effort_warning(version, effort),
    }
}

/// The warning for a `MODE` that `harness` at `version` doesn't support with
/// `auth`, if any.
pub fn mode_warning(
    harness: Harness,
    version: &str,
    mode: Mode,
    auth: Option<Auth>,
) -> Option<String> {
    match harness {
        Harness::Claude => claude::mode_warning(version, mode, auth),
        Harness::Codex => codex::mode_warning(version, mode, auth),
        Harness::Antigravity => antigravity::mode_warning(version, mode, auth),
        Harness::OpenCode => opencode::mode_warning(version, mode, auth),
    }
}

/// The configuration files `harness`'s adapter renders for the image, given
/// `system` prompt blocks and `mode`.
pub fn files(harness: Harness, system: &[Vec<u8>], mode: Mode) -> Vec<(&'static str, Vec<u8>)> {
    match harness {
        Harness::Claude => claude::files(system, mode),
        Harness::Codex => codex::files(system),
        Harness::Antigravity => antigravity::files(system),
        Harness::OpenCode => opencode::files(system),
    }
}

/// Empty directories the harness configuration layer creates for `harness`.
pub fn config_dirs(harness: Harness) -> &'static [&'static str] {
    match harness {
        Harness::Claude => claude::CONFIG_DIRS,
        Harness::Codex => codex::CONFIG_DIRS,
        Harness::Antigravity => antigravity::CONFIG_DIRS,
        Harness::OpenCode => opencode::CONFIG_DIRS,
    }
}

/// How a cached download file is unpacked and verified when `ap build`
/// installs it into the harness layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadFormat {
    /// The file is the executable binary itself, hashed while streamed into
    /// the layer and checked once the layer finishes writing.
    Binary,
    /// The file is a single zstd frame holding the executable binary, checked
    /// before unpacking.
    Zstd,
    /// The file is a gzip-compressed tar archive holding the executable binary
    /// at this member path, checked before unpacking.
    TarGz(&'static str),
}

/// One executable file `ap build` installs from the download cache into the
/// harness layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallFile<'a> {
    /// How the file is named in error messages (such as ``"`claude 2.1.323`"``
    /// or ``"bubblewrap of `codex 0.171.0`"``).
    pub what: String,
    /// The SHA-256 digest of the cached download, which is also its file name
    /// in the download cache.
    pub sha256: &'a str,
    /// Where the harness layer puts the executable in the guest.
    pub path: String,
    /// How the cached download is unpacked and verified.
    pub format: DownloadFormat,
}

/// The main executable entry for `locked`, installed at
/// `/usr/local/bin/{binary}` with `format`.
pub(super) fn main_install<'a>(
    locked: &'a Locked,
    binary: &str,
    format: DownloadFormat,
) -> InstallFile<'a> {
    InstallFile {
        what: format!("`{}`", locked.label()),
        sha256: (locked.own().program.digest())
            .expect("a harness is installed once it has a digest for this host"),
        path: bin_path(binary),
        format,
    }
}

/// The files `ap build` installs into the harness layer from `locked`'s cached
/// downloads.
pub fn install(locked: &Locked) -> Vec<InstallFile<'_>> {
    match locked.harness {
        Harness::Claude => claude::install(locked),
        Harness::Codex => codex::install(locked),
        Harness::Antigravity => antigravity::install(locked),
        Harness::OpenCode => opencode::install(locked),
    }
}

/// What a file from [`run_files`], at the guest path `path`, that the run
/// gave as `given`, holds when it holds `contents` and the run's working
/// directory is at `directory` in the guest, or `None` when it holds the
/// same: Claude Code's first-launch state trusts `directory` too, and
/// approves the keys `given` approves, from [`claude::added`]; Antigravity's
/// settings trusts `directory` too, from [`antigravity::added`]. The guest
/// gives the path the working directory resolves to, and for a file the
/// agent keeps, the working directory too.
pub fn resolved_file(
    path: &[u8],
    given: &[u8],
    contents: &[u8],
    directory: &[u8],
) -> Option<Vec<u8>> {
    let directory = std::str::from_utf8(directory).ok()?;
    if path == antigravity::SETTINGS.as_bytes() {
        return antigravity::added(contents, given, directory);
    }
    if path == antigravity::MODE_SETTINGS.as_bytes() {
        return antigravity::mode_settings_added(contents, directory);
    }
    [claude::STATE, claude::LOGIN_STATE]
        .iter()
        .any(|state| path == state.as_bytes())
        .then(|| claude::added(contents, given, directory))
        .flatten()
}

/// The value of the last member of `members` named `name`, which is the one
/// that JavaScript's and Go's JSON decoders keep, or `made` as a new last
/// member.
pub(super) fn json_member<'a>(
    members: &'a mut Vec<(String, Value)>,
    name: &str,
    made: Value,
) -> &'a mut Value {
    let at = match members.iter().rposition(|(key, _)| key == name) {
        Some(at) => at,
        None => {
            members.push((name.to_owned(), made));
            members.len() - 1
        }
    };
    &mut members[at].1
}

/// The secrets that git can use for HTTPS to `github.com`, from SPEC.md's
/// SECRET section, the one it uses first.
pub const GIT_TOKENS: [&str; 2] = ["GH_TOKEN", "GITHUB_TOKEN"];

/// Git's system configuration in the guest. `ADD` can't write in `/etc`,
/// and the OS layer has none, so the run's is the only one.
pub const GIT_CONFIG: &str = "/etc/gitconfig";

/// The [`GIT_CONFIG`] that has git sign in to `https://github.com` with the
/// secret `token`. A hidden one's `placeholder` is written as it is, since it
/// isn't secret and a harness can leave a variable named like a secret out
/// of the commands it runs. A visible one's value is read from its variable
/// when git asks, so no value is written, and an empty one gives nothing.
/// Any username works with a token, and git reads only the answer to `get`.
/// The placeholder is hex, so it needs no escape.
pub fn git_config(token: &str, placeholder: Option<&[u8]>) -> Vec<u8> {
    let (check, password) = match placeholder {
        Some(placeholder) => (
            String::new(),
            String::from_utf8_lossy(placeholder).into_owned(),
        ),
        None => (
            format!("test -n \\\"${token}\\\" || return; "),
            format!("\\\"${token}\\\""),
        ),
    };
    format!(
        "[credential \"https://github.com\"]\n\
         \thelper = \"!f() {{ {check}echo username=x-access-token; printf 'password=%s\\\\n' {password}; }}; f\"\n"
    )
    .into_bytes()
}

/// `SYSTEM`'s values as one text: in file order, separated by a blank line,
/// and ending in a newline. A value's own blank lines are kept.
pub fn system(values: &[Vec<u8>]) -> Vec<u8> {
    let mut text: Vec<u8> = Vec::new();
    for value in values {
        if !text.is_empty() {
            if !text.ends_with(b"\n") {
                text.push(b'\n');
            }
            text.push(b'\n');
        }
        text.extend_from_slice(value);
    }
    if !text.ends_with(b"\n") {
        text.push(b'\n');
    }
    text
}

/// Where a harness stops reading the `SYSTEM` text, as the adapter writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemLimit {
    /// The harness reads the whole `SYSTEM` text, with no fixed size limit.
    None,
    /// The harness stops reading or skips the `SYSTEM` text past this many
    /// bytes.
    Bytes(usize),
    /// The limit depends on the harness's version, which wasn't known.
    NeedsVersion,
}

/// Where `harness` at `version` stops reading the `SYSTEM` text, as the
/// adapter writes it. `version` is `None` when neither `Agentfile.lock` nor
/// `AGENT` gives an exact version.
pub fn system_limit(harness: Harness, version: Option<&str>) -> SystemLimit {
    match harness {
        Harness::Claude => claude::system_limit(version),
        Harness::Codex => codex::system_limit(version),
        Harness::Antigravity => antigravity::system_limit(version),
        Harness::OpenCode => opencode::system_limit(version),
    }
}

/// A part of an agent's context that `ap lint` accounts for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextPart {
    System,
    Prompt,
    Skill,
    Command,
    Subagent,
    McpServer,
}

impl ContextPart {
    /// Every kind of context part, in the order SPEC.md's `ap lint --cost`
    /// lists them.
    pub const ALL: [ContextPart; 6] = [
        ContextPart::System,
        ContextPart::Prompt,
        ContextPart::Skill,
        ContextPart::Command,
        ContextPart::Subagent,
        ContextPart::McpServer,
    ];
}

/// When a harness loads a part of an agent's context, if it takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loading {
    /// Loaded in full when a session begins.
    Start,
    /// Its name and description are listed at session start, and its body
    /// loads when used.
    SummaryAtStart,
    /// Loaded only when invoked.
    OnUse,
    /// Its tools load when the server connects, so `ap lint` counts neither
    /// start nor on-use text offline.
    Runtime,
}

/// When `harness` loads `part`, or `None` when `harness` doesn't take that
/// kind of component.
pub fn loading(harness: Harness, part: ContextPart) -> Option<Loading> {
    match harness {
        Harness::Claude => claude::loading(part),
        Harness::Codex => codex::loading(part),
        Harness::Antigravity => antigravity::loading(part),
        Harness::OpenCode => opencode::loading(part),
    }
}

/// Whether `harness` takes components of kind `part`.
pub fn takes_part(harness: Harness, part: ContextPart) -> bool {
    loading(harness, part).is_some()
}

/// An exact version, as numbers to compare. A part that isn't a number, such
/// as a pre-release suffix, ends it.
fn version(text: &str) -> Vec<u64> {
    text.split('.')
        .map_while(|part| part.parse().ok())
        .collect()
}

/// The agent's home directory in the guest, which a file share never adds
/// to the workspace, and `PERSIST home` keeps.
const HOME: &str = "/home/agent";

/// The directories that shares add to the harness's workspace, from SPEC.md's
/// MODE section, in share order and without repeats: each directory share,
/// and the directory that holds each file share, unless that is the home
/// directory. Each share is its guest path, and whether it is a directory.
pub fn workspace<'a>(shares: impl IntoIterator<Item = (&'a str, bool)>) -> Vec<&'a str> {
    let mut directories: Vec<&str> = Vec::new();
    for (path, directory) in shares {
        let added = match (directory, path.rsplit_once('/')) {
            (true, _) => path,
            (false, Some((HOME, _)) | None) => continue,
            (false, Some(("", _))) => "/",
            (false, Some((parent, _))) => parent,
        };
        if !directories.contains(&added) {
            directories.push(added);
        }
    }
    directories
}

/// What a tool name allowed by a skill, command, or subagent names on a
/// harness's MCP servers when it can't resolve to a registered or offered
/// tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpToolIssue {
    /// Names a server that no `MCP` line and no plugin registers, and that
    /// isn't `ap`'s own.
    UnregisteredServer { server: String },
    /// Names a tool of `ap`'s own server that the server doesn't offer to
    /// this agent.
    UnofferedApTool { reason: UnofferedReason },
}

/// Why `ap`'s own MCP server doesn't offer an allowed tool to this agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnofferedReason {
    /// A tool for calling agents when `POLICY` allows no agent.
    NoAgentPolicy,
    /// A computer-use tool outside the `desktop` tier.
    NotDesktop,
    /// A tool that `ap`'s own MCP server doesn't have.
    UnknownTool,
    /// All tools of `ap`'s own server (e.g. `mcp__ap` or `mcp__ap__*`) when
    /// the server offers no tool at all to this agent.
    NoToolsOffered,
}

/// The most bytes of a tool reference that MCP tool parsing inspects, keeping
/// candidate splitting linear and bounded on untrusted input.
const MAX_MCP_TOOL_LEN: usize = 256;

/// `name` sanitized as JavaScript-based harnesses (Claude Code, OpenCode) and
/// Codex sanitize MCP server and tool name segments: each UTF-16 code unit
/// outside ASCII letters, digits, `_`, and `-` becomes `_`.
pub(crate) fn mcp_sanitize_utf16(name: &str) -> String {
    let kept = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    name.encode_utf16()
        .map(|unit| {
            char::from_u32(unit.into())
                .filter(|&c| kept(c))
                .unwrap_or('_')
        })
        .collect()
}

/// The tool name without any trailing `(...)` argument rule, such as
/// `Bash(git:*)` or `mcp__github__create_issue(repo:*)`.
pub(crate) fn strip_tool_rule(tool: &str) -> &str {
    tool.split('(').next().unwrap_or_default()
}

/// Splits `rest` (the text after `mcp__`, and optionally after a plugin
/// prefix) into candidate `(server, tool)` pairs at every `__` where `server`
/// is non-empty, followed by `(rest, None)` for a whole-server rule. Returns
/// empty when `rest` is empty, starts with `*` or `__`, or exceeds
/// [`MAX_MCP_TOOL_LEN`].
pub(crate) fn double_underscore_candidates(rest: &str) -> Vec<(&str, Option<&str>)> {
    if rest.is_empty()
        || rest.starts_with('*')
        || rest.starts_with("__")
        || rest.len() > MAX_MCP_TOOL_LEN
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut search = rest.chars().next().map_or(0, char::len_utf8);
    while let Some(rel) = rest[search..].find("__") {
        let at = search + rel;
        let server = &rest[..at];
        let tool = &rest[at + 2..];
        out.push((server, (!tool.is_empty()).then_some(tool)));
        search = at + 1;
    }
    out.push((rest, None));
    out
}

/// Splits `rest` at every `_` where both `server` and `tool` are non-empty.
/// Returns empty when `rest` is empty, starts with `_` or `*`, or exceeds
/// [`MAX_MCP_TOOL_LEN`].
pub(crate) fn single_underscore_candidates(rest: &str) -> Vec<(&str, &str)> {
    if rest.is_empty() || rest.starts_with(['_', '*']) || rest.len() > MAX_MCP_TOOL_LEN {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut search = rest.chars().next().map_or(0, char::len_utf8);
    while let Some(rel) = rest[search..].find('_') {
        let at = search + rel;
        let server = &rest[..at];
        let tool = &rest[at + 1..];
        if !tool.is_empty() {
            out.push((server, tool));
        }
        search = at + 1;
    }
    out
}

/// Whether `pattern`, where `*` matches any sequence of bytes, matches `text`.
pub(crate) fn wildcard_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut retry) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            retry = ti;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            retry += 1;
            ti = retry;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Checks candidate `(server, tool)` pairs against `registered` (sanitized
/// server names registered for this harness) and `offered` (`ap`'s own MCP
/// server tools).
pub(crate) fn evaluate_mcp_candidates(
    candidates: &[(&str, Option<&str>)],
    registered: &BTreeSet<String>,
    offered: mcp::Offered,
) -> Option<McpToolIssue> {
    if candidates.is_empty() {
        return None;
    }
    for &(server, tool) in candidates {
        if server.contains('*') {
            if registered.iter().any(|reg| wildcard_match(server, reg)) {
                return None;
            }
            if wildcard_match(server, mcp::NAME) && check_ap_tool(tool, offered).is_none() {
                return None;
            }
        } else if registered.contains(server) {
            return None;
        }
    }
    for &(server, tool) in candidates {
        if server == mcp::NAME {
            return check_ap_tool(tool, offered);
        }
    }
    Some(McpToolIssue::UnregisteredServer {
        server: candidates[0].0.to_owned(),
    })
}

fn check_ap_tool(tool: Option<&str>, offered: mcp::Offered) -> Option<McpToolIssue> {
    match tool {
        None | Some("*") => (!offered.any()).then_some(McpToolIssue::UnofferedApTool {
            reason: UnofferedReason::NoToolsOffered,
        }),
        Some(pattern) if pattern.contains('*') => {
            if offered
                .tool_names()
                .any(|name| wildcard_match(pattern, name))
            {
                return None;
            }
            let matches_agent = mcp::AGENT_TOOL_NAMES
                .iter()
                .any(|name| wildcard_match(pattern, name));
            let matches_computer = mcp::COMPUTER_TOOL_NAMES
                .iter()
                .any(|name| wildcard_match(pattern, name));
            let reason = match (matches_agent, matches_computer) {
                (true, false) => UnofferedReason::NoAgentPolicy,
                (false, true) => UnofferedReason::NotDesktop,
                (true, true) => UnofferedReason::NoToolsOffered,
                (false, false) => UnofferedReason::UnknownTool,
            };
            Some(McpToolIssue::UnofferedApTool { reason })
        }
        Some(name) => {
            if offered.offers(name) {
                return None;
            }
            let reason = match mcp::tool_kind(name) {
                Some(mcp::ToolKind::Agent) => UnofferedReason::NoAgentPolicy,
                Some(mcp::ToolKind::Computer) => UnofferedReason::NotDesktop,
                None => UnofferedReason::UnknownTool,
            };
            Some(McpToolIssue::UnofferedApTool { reason })
        }
    }
}

/// The sanitized server segment that `harness` uses in MCP tool names for a
/// server named `server`, from the plugin `plugin` when `Some`, or from an
/// `MCP` line when `None`.
pub fn mcp_server_name(harness: Harness, plugin: Option<&str>, server: &str) -> String {
    match harness {
        Harness::Claude => claude::mcp_server_name(plugin, server),
        Harness::Codex => codex::mcp_server_name(server),
        Harness::Antigravity => antigravity::mcp_server_name(plugin, server),
        Harness::OpenCode => opencode::mcp_server_name(server),
    }
}

/// The full tool name that `harness` exposes to the model for tool `tool` of
/// server `server` (from `plugin` when `Some`, or from an `MCP` line when
/// `None`).
pub fn mcp_tool_name(harness: Harness, plugin: Option<&str>, server: &str, tool: &str) -> String {
    match harness {
        Harness::Claude => claude::mcp_tool_name(plugin, server, tool),
        Harness::Codex => codex::mcp_tool_name(server, tool),
        Harness::Antigravity => antigravity::mcp_tool_name(plugin, server, tool),
        Harness::OpenCode => opencode::mcp_tool_name(server, tool),
    }
}

/// Checks an allowed tool string `tool` under `harness` against `registered`
/// (the [`mcp_server_name`] of every server registered by `MCP` lines and
/// plugins) and `offered` (which tools `ap`'s own MCP server offers).
/// `plugin_subagent` is `Some(plugin_name)` when checking a translated plugin
/// subagent's `tools` field.
pub fn check_mcp_tool(
    harness: Harness,
    tool: &str,
    plugin_subagent: Option<&str>,
    registered: &BTreeSet<String>,
    offered: mcp::Offered,
) -> Option<McpToolIssue> {
    match harness {
        Harness::Claude => claude::check_mcp_tool(tool, registered, offered),
        Harness::Codex => codex::check_mcp_tool(tool, registered, offered),
        Harness::Antigravity => antigravity::check_mcp_tool(tool, registered, offered),
        Harness::OpenCode => opencode::check_mcp_tool(tool, plugin_subagent, registered, offered),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ap-sessions-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn claude_line(id: &str, directory: &str) -> String {
        format!("{{\"type\":\"user\",\"sessionId\":\"{id}\",\"cwd\":\"{directory}\"}}\n")
    }

    #[test]
    fn the_guest_reads_a_runs_turns_where_its_harness_keeps_them() {
        use guest::protocol::SessionFormat;
        let claude = "/home/agent/.claude/projects/-home-agent-project";
        let codex = "/home/agent/.codex/sessions";
        for (harness, directory, format) in [
            (Harness::Claude, claude, SessionFormat::Claude),
            (Harness::Codex, codex, SessionFormat::Codex),
        ] {
            let files = session_files(harness, "/home/agent/project").unwrap();
            assert_eq!(String::from_utf8(files.directory).unwrap(), directory);
            assert_eq!(files.format, format);
        }
        for harness in [Harness::Antigravity, Harness::OpenCode] {
            assert!(session_files(harness, "/home/agent/project").is_none());
        }
    }

    /// The ID of [`latest_within`]'s session in the one directory `directory`.
    fn latest_in(
        harness: Harness,
        history: &Path,
        keeps: &dyn Fn(&Path) -> bool,
        directory: &str,
        entries: usize,
    ) -> io::Result<Option<String>> {
        let directories = [directory.to_owned()];
        let latest = latest_within(harness, history, keeps, &directories, entries)?;
        Ok(latest.map(|(id, _)| id))
    }

    // spec(PERSIST): `ap run --resume <agent>` resumes the harness's latest session for that directory, by session ID, so a headless session counts too.
    #[test]
    fn the_session_reader_follows_no_symlink_and_lists_a_bounded_history() {
        let root = temp_dir("bounded");
        let directory = "/home/agent/project";
        let dir = root.join(claude::session_directory(directory));
        fs::create_dir_all(&dir).unwrap();
        let id = "0b5c3a52-8f4e-4c41-9d1e-6f0a2b7c9e13";
        let line = claude_line(id, directory);
        // A link to a session elsewhere is no session here.
        let elsewhere = root.join("elsewhere.jsonl");
        fs::write(&elsewhere, &line).unwrap();
        let file = dir.join(format!("{id}.jsonl"));
        std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
        let claude = Harness::Claude;
        assert_eq!(
            latest_in(claude, &root, &|_| true, directory, 10).unwrap(),
            None
        );
        fs::remove_file(&file).unwrap();
        fs::write(&file, &line).unwrap();
        assert_eq!(
            latest_in(claude, &root, &|_| true, directory, 10)
                .unwrap()
                .unwrap(),
            id
        );
        // Of up to SESSION_TRIES files, even the oldest is read; of more,
        // only the SESSION_TRIES files that changed last are read.
        let changed = |path: &Path, seconds: u64| {
            let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(at)
                .unwrap();
        };
        let add_other = |at: usize| {
            let other = dir.join(at.to_string());
            File::create(&other).unwrap();
            changed(&other, 2_000_000_000);
        };
        for at in 0..(SESSION_TRIES - 1) {
            add_other(at);
        }
        changed(&file, 1_000_000_000);
        let latest = latest_in(claude, &root, &|_| true, directory, SESSION_TRIES).unwrap();
        assert_eq!(latest.as_deref(), Some(id));
        add_other(SESSION_TRIES - 1);
        let entries = SESSION_TRIES + 1;
        changed(&file, 2_000_000_001);
        let latest = latest_in(claude, &root, &|_| true, directory, entries).unwrap();
        assert_eq!(latest.as_deref(), Some(id));
        changed(&file, 1_000_000_000);
        assert_eq!(
            latest_in(claude, &root, &|_| true, directory, entries).unwrap(),
            None
        );
        // Past its bound, a history fails, and nothing in it is read.
        let error = latest_in(claude, &root, &|_| true, directory, SESSION_TRIES).unwrap_err();
        assert!(error.to_string().contains("too many"), "{error}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn latest_within_keeps_exact_claude_limit_depth_bounds_and_dir_errors() {
        let root = temp_dir("bounds");
        let id = "0b5c3a52-8f4e-4c41-9d1e-6f0a2b7c9e13";
        // Claude Code keeps a directory name of length SESSION_DIRECTORY whole.
        let exact = format!("/{}", "a".repeat(claude::SESSION_DIRECTORY - 1));
        let named = claude::session_directory(&exact);
        assert_eq!(named.len(), claude::SESSION_DIRECTORY);
        let dir = root.join(&named);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{id}.jsonl")), claude_line(id, &exact)).unwrap();
        assert_eq!(
            latest_in(Harness::Claude, &root, &|_| true, &exact, 10)
                .unwrap()
                .as_deref(),
            Some(id)
        );
        // Two paths of one directory can have the same name there, which is
        // listed once.
        let had = ["/home/agent/a-b", "/home/agent/a_b"].map(str::to_owned);
        let dir = root.join("-home-agent-a-b");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(format!("{id}.jsonl")), claude_line(id, &had[1])).unwrap();
        assert_eq!(
            latest_within(Harness::Claude, &root, &|_| true, &had, 1).unwrap(),
            Some((id.to_owned(), had[1].clone()))
        );
        // A directory read error other than NotFound is reported.
        let not_a_dir = root.join("file");
        File::create(&not_a_dir).unwrap();
        let error =
            latest_in(Harness::Codex, &not_a_dir, &|_| true, "/home/agent", 10).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotADirectory);
        // Codex reads session files only at SESSION_DEPTH, ignoring files
        // higher up and digit-named subdirectories deeper down.
        let codex = root.join("codex");
        let file_name = format!("rollout-2026-01-02T00-00-00-{id}.jsonl");
        let codex_line = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"/home/agent\",\"source\":\"cli\"}}}}\n"
        );
        assert_eq!(
            session(
                Harness::Codex,
                file_name.as_bytes(),
                codex_line.as_bytes(),
                "/home/agent",
            )
            .as_deref(),
            Some(id)
        );
        let too_deep = codex.join("2026/01/02/03");
        fs::create_dir_all(&too_deep).unwrap();
        fs::write(codex.join(&file_name), &codex_line).unwrap();
        fs::write(too_deep.join(&file_name), &codex_line).unwrap();
        assert_eq!(
            latest_in(Harness::Codex, &codex, &|_| true, "/home/agent", 10).unwrap(),
            None
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn read_head_skips_missing_and_non_regular_files_and_reports_other_errors() {
        let root = temp_dir("read-head");
        let file = root.join("session.jsonl");
        fs::write(&file, b"hello").unwrap();
        let mut head = Vec::new();
        assert!(read_head(&file, &mut head).unwrap());
        assert_eq!(head, b"hello");

        // A symlink isn't followed.
        let link = root.join("link.jsonl");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        head.clear();
        assert!(!read_head(&link, &mut head).unwrap());
        assert!(head.is_empty());

        // A missing path is skipped, as when a file disappears after listing.
        head.clear();
        assert!(!read_head(&root.join("missing.jsonl"), &mut head).unwrap());
        assert!(head.is_empty());

        // A non-regular file is skipped without waiting for a writer.
        head.clear();
        assert!(!read_head(&root, &mut head).unwrap());
        assert!(head.is_empty());
        let pipe = root.join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo {pipe:?}: {status}");
        head.clear();
        assert!(!read_head(&pipe, &mut head).unwrap());
        assert!(head.is_empty());

        // Any other open error is reported rather than skipped.
        head.clear();
        let error = read_head(&file.join("child"), &mut head).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotADirectory);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_harness_adapter_file_affects_no_other_harness() {
        const HARNESSES: [(&str, &str); 4] = [
            ("claude", "Harness::Claude"),
            ("codex", "Harness::Codex"),
            ("antigravity", "Harness::Antigravity"),
            ("opencode", "Harness::OpenCode"),
        ];
        let code = |source: &str| -> Vec<String> {
            let body = source.split("\n#[cfg(test)]").next().unwrap_or(source);
            body.lines()
                .map(|line| {
                    let trimmed = line.trim_start();
                    if trimmed.starts_with("//") {
                        String::new()
                    } else {
                        line.to_owned()
                    }
                })
                .collect()
        };

        let mut violations = Vec::new();

        // No harness's own adapter file reaches into another harness's module.
        let own_files = [
            ("claude", include_str!("claude.rs")),
            ("codex", include_str!("codex.rs")),
            ("antigravity", include_str!("antigravity.rs")),
            ("opencode", include_str!("opencode.rs")),
        ];
        for (own, source) in own_files {
            let lines = code(source);
            for (other, _) in HARNESSES.into_iter().filter(|(name, _)| *name != own) {
                let qualified = format!("{other}::");
                let imported = format!("super::{other}");
                for (index, line) in lines.iter().enumerate() {
                    if line.contains(&qualified) || line.contains(&imported) {
                        violations.push(format!(
                            "{own}.rs:{} references `{other}`: {}",
                            index + 1,
                            line.trim()
                        ));
                    }
                }
            }
        }

        // Top-level constants in mod.rs (such as LOGIN_FILES) are shared
        // across harnesses, so they must not depend on any harness's own file.
        let mod_lines = code(include_str!("mod.rs"));
        let mut in_const = false;
        for (index, line) in mod_lines.iter().enumerate() {
            if line.starts_with("const ")
                || line.starts_with("pub const ")
                || line.starts_with("pub(super) const ")
                || line.starts_with("static ")
                || line.starts_with("pub static ")
            {
                in_const = true;
            }
            if in_const {
                for (harness, _) in HARNESSES {
                    let qualified = format!("{harness}::");
                    if line.contains(&qualified) {
                        violations.push(format!(
                            "mod.rs:{} shared constant references `{harness}::`: {}",
                            index + 1,
                            line.trim()
                        ));
                    }
                }
                if line.trim_end().ends_with(';') {
                    in_const = false;
                }
            }
        }

        // In plugin.rs, a reference to a harness's own module may appear only
        // in a function named for that harness or inside that harness's match
        // arm, never in shared helpers such as JSON escaping.
        let plugin_lines = code(include_str!("plugin.rs"));
        let mut current_fn = String::new();
        let mut active_arm: Option<(&str, usize)> = None;
        for (index, line) in plugin_lines.iter().enumerate() {
            if let Some(rest) = line
                .strip_prefix("pub fn ")
                .or_else(|| line.strip_prefix("fn "))
            {
                current_fn = rest
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                active_arm = None;
            } else if line.starts_with('}') {
                current_fn.clear();
                active_arm = None;
            }
            let trimmed = line.trim_start();
            let indent = line.len() - trimmed.len();
            if !trimmed.is_empty()
                && let Some((_, arm_indent)) = active_arm
                && indent <= arm_indent
            {
                active_arm = None;
            }
            if trimmed.starts_with("Harness::") && trimmed.contains("=>") {
                active_arm = HARNESSES
                    .iter()
                    .find(|(_, variant)| {
                        trimmed.starts_with(&format!("{variant} =>"))
                            || trimmed.starts_with(&format!("{variant} if "))
                    })
                    .map(|(name, _)| (*name, indent));
            }
            for (harness, _) in HARNESSES {
                let qualified = format!("{harness}::");
                if line.contains(&qualified)
                    && !current_fn.contains(harness)
                    && !active_arm.is_some_and(|(arm, _)| arm == harness)
                {
                    violations.push(format!(
                        "plugin.rs:{} in `{current_fn}` references `{harness}::` outside a \
                         `{harness}`-only path: {}",
                        index + 1,
                        trimmed
                    ));
                }
            }
        }

        assert!(
            violations.is_empty(),
            "shared adapter code reaches into a harness's own file:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn the_desktop_tier_keeps_the_variables_the_guest_names_the_display_with() {
        let mut env = Vec::new();
        guest::agent::name_display(&mut env);
        let names: Vec<&str> = (env.iter())
            .map(|(name, _)| std::str::from_utf8(name).unwrap())
            .collect();
        assert_eq!(reserved(Harness::Claude, None).desktop, names);
    }

    #[test]
    fn guest_env_matches_spec_tiers_and_references_parses_defaults() {
        let base = [
            "HOME",
            "USER",
            "LOGNAME",
            "PATH",
            "BROWSER",
            "NODE_EXTRA_CA_CERTS",
            "SSL_CERT_FILE",
            "REQUESTS_CA_BUNDLE",
            "CURL_CA_BUNDLE",
            "GIT_SSL_CAINFO",
        ];
        let desktop_only = ["WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DISPLAY"];
        let settings = |harness: Harness, version: &str, os: Os| agentfile::Settings {
            agent: agentfile::Agent {
                harness,
                version: version.to_owned(),
            },
            os,
            model: None,
            effort: None,
            mode: Mode::Auto,
            compression: agentfile::Compression::default(),
        };
        let has = |vars: &[String], name: &str| vars.iter().any(|v| v == name);

        for os in [Os::Minimal, Os::Standard] {
            let vars = guest_env(
                &settings(Harness::Claude, "stable", os),
                None,
                &[],
                None,
                false,
            );
            for name in base {
                assert!(has(&vars, name), "{os:?} missing {name}");
            }
            for name in desktop_only {
                assert!(!has(&vars, name), "{os:?} unexpectedly has {name}");
            }
            assert!(has(&vars, "CLAUDE_CODE_SANDBOXED"));
            assert!(has(&vars, "DISABLE_AUTOUPDATER"));
            let wait = "CLAUDE_CODE_MCP_STARTUP_WAIT_MS";
            assert!(has(&vars, wait));
            let served = guest_env(
                &settings(Harness::Claude, "stable", os),
                None,
                &[],
                None,
                true,
            );
            assert!(!has(&served, wait));
            assert!(!has(&vars, "ANTHROPIC_API_KEY"));
            assert!(!has(&vars, "CLAUDE_CONFIG_DIR"));
        }

        let desktop = guest_env(
            &settings(Harness::Claude, "2.1.30", Os::Desktop),
            Some(Auth::Login),
            &[],
            None,
            false,
        );
        for name in base.into_iter().chain(desktop_only) {
            assert!(has(&desktop, name), "desktop missing {name}");
        }
        assert!(has(&desktop, "CLAUDE_CONFIG_DIR"));
        assert!(!has(&desktop, "CLAUDE_CODE_EFFORT_LEVEL"));

        let mut old_claude = settings(Harness::Claude, "2.1.30", Os::Minimal);
        old_claude.effort = Some(Effort::High);
        assert!(has(
            &guest_env(&old_claude, Some(Auth::Key), &[], None, false),
            "CLAUDE_CODE_EFFORT_LEVEL"
        ));
        assert!(has(
            &guest_env(&old_claude, Some(Auth::Key), &[], None, false),
            "ANTHROPIC_API_KEY"
        ));
        assert!(has(
            &guest_env(&old_claude, Some(Auth::Token), &[], None, false),
            "CLAUDE_CODE_OAUTH_TOKEN"
        ));
        let mut new_claude = settings(Harness::Claude, "2.1.323", Os::Minimal);
        new_claude.effort = Some(Effort::High);
        assert!(!has(
            &guest_env(&new_claude, None, &[], None, false),
            "CLAUDE_CODE_EFFORT_LEVEL"
        ));

        let sessions = [agentfile::Persist {
            line: 2,
            state: agentfile::State::Sessions,
        }];
        let home = [
            agentfile::Persist {
                line: 2,
                state: agentfile::State::Sessions,
            },
            agentfile::Persist {
                line: 3,
                state: agentfile::State::Home,
            },
        ];
        let codex = settings(Harness::Codex, "0.171.0", Os::Minimal);
        let codex_vars = guest_env(&codex, Some(Auth::Key), &sessions, None, false);
        assert!(has(&codex_vars, "CODEX_HOME"));
        assert!(has(&codex_vars, "CODEX_SQLITE_HOME"));
        assert!(has(&codex_vars, "CODEX_API_KEY"));
        assert!(!has(
            &guest_env(&codex, None, &home, None, false),
            "CODEX_SQLITE_HOME"
        ));

        let mut opencode = settings(Harness::OpenCode, "2.5.1", Os::Minimal);
        opencode.model = Some("anthropic/claude-haiku-5-5".to_owned());
        let oc_vars = guest_env(&opencode, Some(Auth::Key), &[], None, false);
        assert!(has(&oc_vars, "OPENCODE_DISABLE_AUTOUPDATE"));
        assert!(has(&oc_vars, "OPENCODE_DISABLE_FREE_MODELS"));
        assert!(has(&oc_vars, "OPENCODE_PTY_BIN"));
        assert!(has(&oc_vars, "ANTHROPIC_API_KEY"));

        let agy = settings(Harness::Antigravity, "1.5.30", Os::Minimal);
        let agy_vars = guest_env(&agy, Some(Auth::Key), &[], None, false);
        assert!(has(&agy_vars, "AGY_CLI_DISABLE_AUTO_UPDATE"));
        assert!(has(&agy_vars, "GEMINI_API_KEY"));

        assert_eq!(
            references("${A}-${B:-def}-${C:-}-${bad ${D}}-${1BAD}-${UNCLOSED"),
            vec![
                ("A", None),
                ("B", Some("def")),
                ("C", Some("")),
                ("D", None),
            ]
        );
    }

    #[test]
    fn a_replay_needs_no_sign_in_and_no_provider_of_the_run() {
        let replay = |harness, key| super::replay(harness, None, false, None, |_| key);
        let name = opencode::DISABLE_FREE_MODELS.as_bytes().to_vec();
        let opencode = replay(Harness::OpenCode, false).unwrap();
        assert!(opencode.env.contains(&(name, None)), "{opencode:?}");
        assert_eq!(opencode.auth_method, None);
        assert!(opencode.read_model);

        // A key that the run already has stays.
        for (key, set) in [(false, 1), (true, 0)] {
            let antigravity = replay(Harness::Antigravity, key).unwrap();
            assert_eq!(antigravity.env.len(), set);
            assert!(antigravity.env.iter().all(|(_, value)| value.is_some()));
            assert!(antigravity.auth_method.is_some());
            assert!(!antigravity.read_model);
        }
    }

    // spec(MCP under Antigravity): When `ap` replays an Antigravity run into its [transcript](#ap-trace), it starts none of the agent's MCP servers.
    #[test]
    fn a_replay_of_antigravity_reads_its_sessions_and_not_its_configuration() {
        let replay = super::replay(Harness::Antigravity, None, false, None, |_| false).unwrap();
        let option = |name: &str| {
            let value = (replay.argv.iter())
                .find_map(|argument| std::str::from_utf8(argument).unwrap().strip_prefix(name));
            value.unwrap_or_else(|| panic!("no {name} in {replay:?}"))
        };
        // Antigravity starts the servers that it finds in `config` there, and
        // nothing can make a directory in `/proc`.
        let gemini = option("--gemini-dir=");
        assert_eq!(parts(gemini)[0], "proc");
        // It takes the other directory from that one, and finds in it the
        // sessions and the settings of the run.
        let data = format!("{gemini}/{}", option("--app-data-dir="));
        for (path, name) in [
            (antigravity::SESSIONS, "conversations"),
            (antigravity::SETTINGS, "settings.json"),
        ] {
            assert_eq!(parts(&format!("{data}/{name}")), parts(path));
        }
    }
}
