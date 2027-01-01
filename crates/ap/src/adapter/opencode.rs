//! The OpenCode adapter.
//!
//! OpenCode 2.5.1 shows its first screen with no credentials, and asks
//! nothing before it, so the adapter prepares no first-launch state.
//! `--standalone` gives a start a server of its own, which ends with it.
//! Without it, OpenCode uses a background server that every start shares.
//!
//! `opencode run` reads a standard input that isn't a terminal to its end
//! before it sends its prompt, and adds what it read to it, so a headless
//! run's is closed, as the guest closes every harness's.
//!
//! `opencode` takes a project's directory as its argument, and a prompt only
//! as the value of `--prompt`. It reads `--prompt -x` as two options, so
//! [`prompt`] writes one argument.
//!
//! Each start writes [`CONFIG`], which OpenCode reads after a project's
//! configuration, so each key there wins. The image's holds the MCP servers,
//! and the limits of each plugin's subagents, from [`extensions`], which each
//! start keeps beside what only a run knows. A headless run gets the model as
//! `--model` too. The other starts have no such option, so a prompt that an
//! interactive run gives as `--prompt` needs [`first_prompt`] to reach it.
//!
//! OpenCode's interface sends `--prompt` only once. It drops one that it opens a
//! menu for, and one that names a command goes to the model as it is when the
//! interface has no list of the commands yet. It ends at a word such as `exit`.
//! So [`session_prompt`] sends such a prompt through OpenCode's server.
//!
//! OpenCode appends the permission rules of each file to those of its agents,
//! and the last one that matches wins: first every file's top level, and then
//! every file's rules for one agent. So the rules for an agent hold only when
//! [`CONFIG`] names that agent, and those at the top level are for the agents
//! that a project adds, whose own rules come later. A policy can only deny, and
//! no project's policy wins over one in [`CONFIG`].
//!
//! OpenCode keeps every sign-in and every session in one SQLite database, the
//! first of [`super::OPENCODE_DATABASE`], with a write-ahead log, which can't
//! be shared between VMs. `ap` never opens it. [`resume`] has OpenCode say in
//! the guest which session is the latest. OpenCode goes on with a session in the
//! directory that the session names, wherever it starts, so [`resume`] moves one
//! that names an earlier path of the working directory.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use agentfile::{Auth, Effort, Mode, Settings};
use extensions::json::{self, Layout, Value};
use extensions::mcp::{Server, Transport};
use guest::protocol::PassThroughConfig;
use guest::session::SERVERS_WITHIN;

use super::{
    ContextPart, DownloadFormat, InstallFile, Loading, PreparedRun, RunContext, SessionLock,
    SessionResume, SystemLimit, Taking, version,
};
use crate::lock::Locked;

/// The name of the executable, in `opencode-linux-x64.tar.gz`, and in
/// `/usr/local/bin`, where the adapter starts it.
pub const BINARY: &str = "opencode";

/// Where OpenCode reads your instructions for every project.
pub const INSTRUCTIONS: &str = "/home/agent/.config/opencode/AGENTS.md";

/// The directory of [`CONFIG`], which the image holds, because a run only
/// writes a file in a directory that is there.
pub const CONFIG_DIR: &str = "/etc/opencode";

/// The file that the adapter writes at every start, which wins over a
/// project's `opencode.json`.
pub const CONFIG: &str = "/etc/opencode/opencode.json";

/// A second file that OpenCode reads beside [`CONFIG`], whose `policies` are
/// what [`REPLAY_POLICIES`] holds. OpenCode 2.5.1 writes each variable into the
/// text before it reads it as JSON, so a run, which has no such variable, has no
/// policies here. The variable is in [`SET`], so no `ENV` line can fill them.
pub const REPLAY_CONFIG: &str = "/etc/opencode/opencode.jsonc";

/// The variable with which a replay turns off every MCP server and plugin, as
/// [`REPLAY_DENIES`] says.
pub const REPLAY_POLICIES: &str = "AP_REPLAY_POLICIES";

/// The policies of a replay. Those in OpenCode's system configuration win over
/// the ones that you, a project, or your organization can set. OpenCode loads no
/// file of a plugin that a policy denies.
pub(super) const REPLAY_DENIES: &str = r#"{"action":"mcp.use","resource":"*","effect":"deny"},{"action":"plugin.use","resource":"*","effect":"deny"}"#;

/// What [`REPLAY_CONFIG`] holds.
fn replay_config() -> String {
    format!(r#"{{"policies":[{{env:{REPLAY_POLICIES}}}]}}"#)
}

/// The file of [`keep_alive`], [`held_prompt`], [`first_prompt`], or
/// [`session_prompt`]. A plugin in [`CONFIG`] is a directory, whose `index.js`
/// OpenCode loads.
pub const PLUGIN: &str = "/etc/opencode/index.js";

/// Disables the idle keep-alive timeout on OpenCode's private `node:http`
/// server. OpenCode 2.5.1's Bun `fetch` client pools keep-alive sockets past
/// `node:http`'s 5-second `keepAliveTimeout` (+ 1-second buffer) and doesn't
/// retry `POST` requests when the server destroys a pooled socket, which fails
/// session setup (`session.switchModel`) with `Transport: ECONNRESET` under
/// load.
///
/// Running at module evaluation catches the first response even while other
/// plugins' `setup` hooks are still pending, and attaching a no-op `timeout`
/// listener on the server keeps any timer armed before plugins loaded (such as
/// for `/api/fs/list`) from destroying its socket. The server is private
/// loopback inside a disposable VM, so keeping idle sockets open until the
/// client closes them or the server exits is safe (`headersTimeout` and
/// `requestTimeout` take a separate path and stay intact).
const KEEP_ALIVE: &str = r#"import http from "node:http"
if (!globalThis.apKeepAlive) {
  globalThis.apKeepAlive = true
  const seen = new WeakSet()
  const disable = (res) => {
    const server = res.socket?.server
    if (!server || seen.has(server)) return
    seen.add(server)
    server.keepAliveTimeout = 0
    server.on("timeout", () => {})
  }
  for (const method of ["writeHead", "end"]) {
    const original = http.ServerResponse.prototype[method]
    http.ServerResponse.prototype[method] = function (...args) {
      disable(this)
      return original.apply(this, args)
    }
  }
}
"#;

/// Has OpenCode start each shell command of an interactive run itself, where
/// [`HELPER`] has to stay for your terminals. OpenCode 2.5.1 starts a command
/// itself when it can't start the helper, or can't write the command for it as
/// JSON. So this refuses to start the helper until OpenCode's server is asked
/// for a terminal. For once the helper runs, it puts a value in each command's
/// environment that JSON refuses, and that the command still gets as text.
///
/// A command on another machine goes there as JSON too. OpenCode sends none of
/// its own environment with that, so it lacks [`DISABLE_AUTOUPDATE`]. OpenCode
/// loads its system configuration last, so each plugin of yours sees the
/// environment before this does.
///
/// It comes after [`KEEP_ALIVE`], which imports `http`.
const START_ITSELF: &str = r#"import { ChildProcess } from "node:child_process"
const refuse = () => {
  throw new Error("ap has OpenCode start shell commands itself")
}
if (!globalThis.apStartItself) {
  globalThis.apStartItself = true
  let terminal = false
  const { emit } = http.Server.prototype
  http.Server.prototype.emit = function (event, request, ...rest) {
    if (event === "request" && request.method === "POST") {
      terminal ||= /\/terminal(\?|$)/.test(request.url)
    }
    return emit.call(this, event, request, ...rest)
  }
  const { spawn } = ChildProcess.prototype
  ChildProcess.prototype.spawn = function (options) {
    const helper = options.file?.endsWith("/opencode-pty") && options.args?.[1] === "daemon"
    if (helper && !terminal) refuse()
    return spawn.call(this, options)
  }
}
const startItself = (shell) =>
  shell.hook("create.before", ({ env }) => {
    if (env.OPENCODE_DISABLE_AUTOUPDATE === undefined) return
    const value = new String(env.OPENCODE_TERMINAL ?? "1")
    env.OPENCODE_TERMINAL = Object.assign(value, { toJSON: refuse })
  })
"#;

/// What [`PLUGIN`] holds after [`KEEP_ALIVE`] and [`START_ITSELF`] when an
/// interactive run needs no prompt hook.
const KEEP_ALIVE_PLUGIN: &str = r#"export default {
  id: "ap.keep-alive",
  setup: async ({ shell }) => {
    await startItself(shell)
  },
}
"#;

/// The plugin for interactive runs that need neither [`first_prompt`] nor
/// [`session_prompt`]. Like those two, it has [`KEEP_ALIVE`] and
/// [`START_ITSELF`].
pub fn keep_alive() -> Vec<u8> {
    format!("{KEEP_ALIVE}{START_ITSELF}{KEEP_ALIVE_PLUGIN}").into_bytes()
}

/// What [`PLUGIN`] holds after `within`, which [`held_prompt`] writes before it.
const HOLD: &str = r#"export default {
  id: "ap.held-prompt",
  setup: ({ location, mcp, session }) => {
    const limits = (globalThis.apLimits ??= {})
    const limit = (limits[location.directory] ??= performance.now() + within)
    const starting = async () =>
      (await mcp.list()).data.some(({ status }) => status.status === "pending")
    return session.hook("prompt", async () => {
      while (performance.now() < limit && (await starting())) {
        await new Promise((resolve) => setTimeout(resolve, 20))
      }
    })
  },
}
"#;

/// The plugin that holds a headless run's prompt, and a session's first, while
/// an MCP server is starting, until [`SERVERS_WITHIN`] after OpenCode opened
/// the directory. OpenCode 2.5.1 itself holds a request to the model for at
/// most 2 seconds from when a server began to start, and has no setting for it.
///
/// OpenCode calls this hook once it has loaded every plugin and listed the
/// servers of every configuration, and before it takes the prompt. A server is
/// `pending` until it has listed its tools, or failed. OpenCode can load the
/// file again, so `globalThis` keeps each directory's limit, and that doesn't
/// extend it.
pub fn held_prompt() -> Vec<u8> {
    let within = SERVERS_WITHIN.as_millis();
    format!("const within = {within}\n{KEEP_ALIVE}{HOLD}").into_bytes()
}

/// Where [`resume`] and [`create`] write their session's ID for
/// [`session_prompt`], right before they start interactive OpenCode with a
/// prompt.
pub const PROMPT_SESSION: &str = "/tmp/.ap-opencode-session";

/// What [`PLUGIN`] holds after `given` and `file`, which [`session_prompt`]
/// writes before it.
const SESSION_PROMPT: &str = r#"import { readFileSync, unlinkSync } from "node:fs"
export default {
  id: "ap.session-prompt",
  setup: async ({ agent, model, session, shell }) => {
    await startItself(shell)
    try {
      const sessionID = readFileSync(file, "utf8").trim()
      unlinkSync(file)
      globalThis.apSession = { sessionID, active: false, sent: false }
    } catch {}
    const state = globalThis.apSession
    if (!state?.sessionID) return
    const { sessionID } = state
    await session.hook("prompt", async ({ sessionID: id }) => {
      if (!state.active || id !== sessionID) return
      state.active = false
      const its = await session.get({ sessionID })
      const own = !its.model && its.agent && (await agent.get({ agentID: its.agent })).data
      const named = its.model ?? own?.model
      const offered = (await model.list()).data.find(
        (one) => one.providerID === named?.providerID && one.id === named?.id,
      )
      if (
        offered &&
        named.variant &&
        named.variant !== "default" &&
        !offered.variants.some(({ id }) => id === named.variant)
      ) {
        await session.switchModel({
          sessionID,
          model: { providerID: named.providerID, id: named.id },
        })
      }
    })
    const send = async () => {
      while (!(await model.list()).data.length) {
        await new Promise((resolve) => setTimeout(resolve, 100))
      }
      if (state.sent) return
      state.sent = true
      state.active = true
      try {
        if (given.startsWith("/")) {
          const space = given.slice(1).search(/\s/)
          const name = space === -1 ? given.slice(1) : given.slice(1, space + 1)
          const text = space === -1 ? "" : given.slice(space + 2)
          if (name) {
            try {
              await session.command({ sessionID, name, text })
              return
            } catch (error) {
              if (!String(error?.message ?? error).includes("Command not found")) throw error
            }
          }
        }
        await session.prompt({ sessionID, text: given })
      } finally {
        state.active = false
      }
    }
    void send().catch((error) => console.error("ap.session-prompt:", error))
  },
}
"#;

/// The plugin that submits `prompt` to the session whose ID [`resume`] or
/// [`create`] wrote to [`PROMPT_SESSION`]. OpenCode 2.5.1's interface submits
/// `--prompt` once, as soon as any model list returns, and drops it with "Model
/// unavailable" if the session's model loads later. Submitting through
/// OpenCode's server waits for plugin activation, so every provider, model, and
/// command is loaded first. A turn fails while OpenCode has no model, as before
/// you sign in, so the plugin waits for one, as the interface does.
///
/// While `opencode api` runs, [`PROMPT_SESSION`] doesn't exist yet, so the
/// plugin does nothing there. When interactive OpenCode starts, it reads and
/// removes [`PROMPT_SESSION`]. OpenCode can load the plugin again, so
/// `globalThis` keeps the session, and whether its prompt went.
/// A server slash command runs as a command, and an unavailable variant is
/// cleared on the session before the turn, as OpenCode's interface does. A
/// session with no model of its own gets its agent's from OpenCode, so the
/// variant can be that one's. A session that a headless run made can lack an
/// agent too.
pub fn session_prompt(prompt: &[u8]) -> Vec<u8> {
    let given = json::string(&String::from_utf8_lossy(prompt));
    let file = json::string(PROMPT_SESSION);
    format!(
        "const given = {given}\nconst file = {file}\n{KEEP_ALIVE}{START_ITSELF}{SESSION_PROMPT}"
    )
    .into_bytes()
}

/// What [`PLUGIN`] holds after the prompt that it waits for, which is `given`.
const SWITCH: &str = r#"export default {
  id: "ap.first-prompt",
  setup: async ({ agent, model, session, shell }) => {
    await startItself(shell)
    await session.hook("prompt", async ({ sessionID, prompt }) => {
      if (globalThis.apPrompted || !prompt.text.includes(given)) return
      globalThis.apPrompted = true
      const its = await session.get({ sessionID })
      const named = (await agent.get({ agentID: its.agent })).data.model
      const is = (one) => one?.providerID === named?.providerID && one?.id === named?.id
      const offered = (await model.list()).data.find(is)
      if (!offered || (is(its.model) && !named.variant)) return
      const variant = offered.variants.find(({ id }) => id === named.variant)?.id
      await session.switchModel({ sessionID, model: { ...named, variant } })
    })
  },
}
"#;

/// The plugin that gives `prompt`, the one of [`prompt`], to the model of its
/// session's agent, which is `MODEL`. OpenCode 2.5.1 starts the session and
/// sends the prompt as soon as it lists any model. One that a key in the
/// environment adds comes before the plugins of a project and your home load,
/// and one that a configuration adds comes after. OpenCode calls this hook once
/// all of them have loaded, and before it takes the prompt.
///
/// You can send another prompt first, to a model that you picked, so this knows
/// its own by the text, which a plugin of yours can add to. OpenCode can load
/// the file again, so `globalThis` keeps that the prompt came. A turn with a
/// model that OpenCode doesn't offer, or a variant that the model lacks, would
/// fail, so this switches to neither. With no variant in `MODEL`, a session that
/// has the model keeps the variant that OpenCode remembers.
pub fn first_prompt(prompt: &[u8]) -> Vec<u8> {
    let given = json::string(&String::from_utf8_lossy(prompt));
    format!("const given = {given}\n{KEEP_ALIVE}{START_ITSELF}{SWITCH}").into_bytes()
}

/// Where OpenCode reads your user skills, each in a directory named after it.
pub const SKILLS: &str = "/home/agent/.config/opencode/skills";

/// Where OpenCode reads your commands, and your agents, each from a Markdown
/// file that it names the command or the agent after, with the folders it is
/// in.
pub const COMMANDS: &str = "/home/agent/.config/opencode/commands";
pub const AGENTS: &str = "/home/agent/.config/opencode/agents";

/// Where the adapter keeps the files of each plugin, in a directory named after
/// it. OpenCode reads nothing there, and the plugin's servers do.
pub const PLUGINS: &str = "/usr/local/lib/ap/plugins";

/// Where the data directory of each plugin is, named after it.
pub const PLUGIN_DATA: &str = "/home/agent/.local/share/ap/plugins";

/// The directories that OpenCode 2.5.1 finds no configuration in, as
/// `ignoredDirectories` in its `packages/util/src/fs-util.ts` lists them.
const IGNORED: [&str; 5] = ["node_modules", ".git", ".venv", "venv", "__pycache__"];

/// Whether OpenCode finds what is in a folder named `name`. It finds no skill
/// in one whose name starts with a dot.
pub fn reads_folder(name: &str) -> bool {
    !name.starts_with('.') && !IGNORED.contains(&name)
}

/// The variable that turns OpenCode's updater off.
pub const DISABLE_AUTOUPDATE: &str = "OPENCODE_DISABLE_AUTOUPDATE";

/// The variable that turns off the models that OpenCode offers for free.
pub const DISABLE_FREE_MODELS: &str = "OPENCODE_DISABLE_FREE_MODELS";

/// The providers whose free models [`DISABLE_FREE_MODELS`] turns off.
const FREE_PROVIDERS: [&str; 2] = ["opencode", "opencode-go"];

/// The variable that names the program of OpenCode's helper, `opencode-pty`,
/// which starts shell commands and holds terminals. OpenCode 2.5.1 fails a
/// command when the helper has its request and doesn't answer within 5 seconds.
/// It starts the command itself when the helper can't start.
pub const HELPER: &str = "OPENCODE_PTY_BIN";

/// A path for [`HELPER`] that can't start, because it is no program.
const NO_HELPER: &str = "/dev/null";

/// The variables the adapter sets, in a run or its replay, besides the
/// certificate variables.
pub const SET: &[&str] = &[
    DISABLE_AUTOUPDATE,
    DISABLE_FREE_MODELS,
    HELPER,
    REPLAY_POLICIES,
];

/// A provider whose key `AUTH key` knows, from SPEC.md's table of them.
pub struct Provider {
    /// The provider, as `MODEL` names it.
    pub name: &'static str,
    /// The variable that OpenCode reads the key from, which `ap` reads on your
    /// host.
    pub key: &'static str,
    /// The provider's own hosts: the one that its key is bound to, and then
    /// the others that OpenCode's sign-in to it needs.
    pub hosts: &'static [&'static str],
}

impl Provider {
    /// The host that the key is bound to.
    pub fn key_hosts(&self) -> &'static [&'static str] {
        &self.hosts[..1]
    }
}

/// Every [`Provider`]. OpenCode 2.5.1 names each one's variable in its catalog
/// of models, and `opencode auth list` shows a key that it reads there.
pub static PROVIDERS: [Provider; 5] = [
    Provider {
        name: "anthropic",
        key: "ANTHROPIC_API_KEY",
        hosts: &["api.anthropic.com"],
    },
    Provider {
        name: "openai",
        key: "OPENAI_API_KEY",
        hosts: &["api.openai.com", "auth.openai.com", "chatgpt.com"],
    },
    Provider {
        name: "openrouter",
        key: "OPENROUTER_API_KEY",
        hosts: &["openrouter.ai"],
    },
    Provider {
        name: "opencode",
        key: "OPENCODE_API_KEY",
        hosts: &["opencode.ai"],
    },
    Provider {
        name: "opencode-go",
        key: "OPENCODE_API_KEY",
        hosts: &["opencode.ai"],
    },
];

/// The one of [`PROVIDERS`] that `MODEL` names as `name`, if it is one.
pub fn provider(name: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|provider| provider.name == name)
}

/// The request headers that the proxy may put a hidden secret's value in,
/// from SPEC.md's SECRET section. OpenCode 2.5.1's `opencode` and
/// `opencode-go` providers send the key for a model in Google's format only in
/// `X-Goog-Api-Key`.
pub const HEADERS: &[&str] = &["Authorization", "X-Api-Key", "X-Goog-Api-Key"];

/// Whether a run of OpenCode with `provider` turns OpenCode's free models off.
fn disables_free_models(provider: Option<&str>) -> bool {
    provider.is_some_and(|provider| !FREE_PROVIDERS.contains(&provider))
}

/// The `data.errorName` that `opencode acp` sends on `session/new` when free
/// models are disabled and no provider has credentials.
const SIGNED_OUT_ERROR: &str = "CatalogNotReady";

/// What [`guest::session::PassThrough`] needs for a session of OpenCode:
/// `MODEL`, `EFFORT`, and `MODE` come from [`CONFIG`], and when free models
/// are off and no provider has credentials, `opencode acp` refuses
/// `session/new` with [`SIGNED_OUT_ERROR`], which the driver treats as not
/// signed in.
pub fn session_driver(provider: Option<&str>) -> PassThroughConfig {
    PassThroughConfig {
        signed_out_error: disables_free_models(provider).then(|| SIGNED_OUT_ERROR.to_owned()),
        ..PassThroughConfig::default()
    }
}

/// The variables a run of OpenCode gets when `MODEL` names `provider`:
/// [`DISABLE_AUTOUPDATE`], and [`DISABLE_FREE_MODELS`] when that is another
/// provider. OpenCode 2.5.1 lists its free models first, and an interactive run
/// uses one of them until `MODEL`'s is listed. [`first_prompt`] moves the run's
/// own prompt to `MODEL`, but not one that you type before then, or any prompt
/// when OpenCode doesn't offer `MODEL`.
pub fn environment(provider: Option<&str>) -> Vec<(String, String)> {
    let free = disables_free_models(provider).then_some(DISABLE_FREE_MODELS);
    (std::iter::once(DISABLE_AUTOUPDATE).chain(free))
        .map(|name| (name.to_owned(), "1".to_owned()))
        .collect()
}

/// The files the adapter puts in the image: [`INSTRUCTIONS`], with the
/// `SYSTEM` texts in `system`, if there are any.
pub fn files(system: &[Vec<u8>]) -> Vec<(&'static str, Vec<u8>)> {
    match system {
        [] => Vec::new(),
        _ => vec![(INSTRUCTIONS, super::system(system))],
    }
}

/// `model` with `effort` as its variant, as OpenCode names them.
fn reference(model: Option<&str>, effort: Option<Effort>) -> Option<String> {
    let model = model?;
    Some(match effort {
        Some(effort) => format!("{model}#{}", effort.name()),
        None => model.to_owned(),
    })
}

/// What a permission rule does with a tool call.
const ALLOW: &str = "allow";
const ASK: &str = "ask";
const DENY: &str = "deny";

/// Where `plan` writes the plans that you ask it for.
const PLANS: &str = "~/.opencode/plan/*";

/// The actions that `explore` may take. OpenCode denies it any other.
const EXPLORING: [&str; 7] = [
    "shell",
    "grep",
    "glob",
    "webfetch",
    "websearch",
    "read",
    "external_directory",
];

/// Where OpenCode reads its configuration, in a project and in your home. It
/// loads a change at once, and then starts the formatters, the MCP servers, and
/// the plugins there, so an edit of one is as good as a command. So is one of
/// git's, whose filters OpenCode's own `git diff` runs, and `.git` can be a
/// file that names another directory for them.
const CONFIGURATION: [&str; 6] = [
    "*opencode.json",
    "*opencode.jsonc",
    "*.opencode/*",
    "*.config/opencode/*",
    "*.git",
    "*.git/*",
];

/// One of OpenCode's permission rules, or a policy, which has the same
/// members: an action, the resources that it covers, and its effect. `*`
/// stands for any text, with any `/` in it.
#[derive(Clone)]
struct Rule(Action, String, &'static str);

/// What OpenCode calls a permission: a tool, or several that share one, such as
/// `edit`, or `<server>_<tool>` for a tool of an MCP server.
pub type Action = Cow<'static, str>;

/// The [`Rule`] for `action` on `resource`.
fn rule(action: impl Into<Action>, resource: &str, effect: &'static str) -> Rule {
    Rule(action.into(), resource.to_owned(), effect)
}

/// What an agent may do at most, whatever the mode allows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Limits {
    /// The only actions it may take, if not every one.
    pub allowed: Option<Vec<Action>>,
    /// The actions it may not take, even if it is allowed them.
    pub denied: Vec<Action>,
}

impl Limits {
    /// The rules of an agent with these limits, where `mode` has `rules`. An
    /// action that it may take stays as the mode has it, so one that asks still
    /// asks. Each that the mode denies stays denied, because an action here can
    /// have a `*` that stands for it.
    fn rules(&self, mode: Mode, rules: &[Rule]) -> Vec<Rule> {
        let mut limited = match &self.allowed {
            None => rules.to_vec(),
            Some(allowed) => {
                let mut limited = vec![rule("*", "*", DENY)];
                limited.extend((allowed.iter()).map(|one| rule(one.clone(), "*", otherwise(mode))));
                let kept = |rule: &&Rule| rule.2 == DENY || allowed.contains(&rule.0);
                limited.extend(rules.iter().filter(kept).cloned());
                limited
            }
        };
        limited.extend(self.denied.iter().map(|one| rule(one.clone(), "*", DENY)));
        limited
    }

    /// These limits as permission rules, which the image's [`CONFIG`] keeps them
    /// as.
    fn written(&self) -> Value {
        let allowed = self.allowed.iter().flat_map(|allowed| {
            let each = allowed.iter().map(|one| rule(one.clone(), "*", ALLOW));
            std::iter::once(rule("*", "*", DENY)).chain(each)
        });
        let denied = self.denied.iter().map(|one| rule(one.clone(), "*", DENY));
        written(&allowed.chain(denied).collect::<Vec<_>>())
    }

    /// The limits that [`Limits::written`] wrote as `rules`.
    fn read(rules: &Value) -> Limits {
        let mut limits = Limits::default();
        for rule in rules.as_array().unwrap_or_default() {
            let member = |name| rule.get(name).and_then(Value::as_str).unwrap_or_default();
            match (member("action"), member("effect")) {
                ("*", DENY) => limits.allowed = Some(Vec::new()),
                (action, DENY) => limits.denied.push(action.to_owned().into()),
                (action, _) => {
                    (limits.allowed.get_or_insert_default()).push(action.to_owned().into())
                }
            }
        }
        limits
    }
}

/// `rules` as OpenCode's configuration writes them.
fn written(rules: &[Rule]) -> Value {
    let member = |name: &str, value: &str| (name.to_owned(), Value::String(value.to_owned()));
    let rule = |Rule(action, resource, effect): &Rule| {
        Value::Object(vec![
            member("action", action),
            member("resource", resource),
            member("effect", effect),
        ])
    };
    Value::Array(rules.iter().map(rule).collect())
}

/// What `mode` does with an action that none of its other rules names.
fn otherwise(mode: Mode) -> &'static str {
    match mode {
        Mode::Read | Mode::Ask | Mode::Edit => ASK,
        Mode::Auto | Mode::Full => ALLOW,
    }
}

/// The rules of `mode`, from SPEC.md's table of modes, for a run whose
/// workspace has `directories` besides its working directory. OpenCode names
/// a file by its path from the working directory. One outside OpenCode's own
/// workspace has its whole path instead, and needs `external_directory` too.
/// No rule can hold a `*` or a `?` that stands for itself, so each `*` in a
/// directory is a `?`, which stands for any one character.
fn rules(mode: Mode, directories: &[&str]) -> Vec<Rule> {
    let shared: Vec<String> = (directories.iter())
        .map(|directory| format!("{}/*", directory.trim_end_matches('/').replace('*', "?")))
        .collect();
    let allowed = |action| (shared.iter()).map(move |files| rule(action, files, ALLOW));
    let mut rules = vec![rule("*", "*", otherwise(mode))];
    match mode {
        Mode::Read | Mode::Ask | Mode::Edit => {
            rules.extend(["read", "glob", "grep", "question"].map(|one| rule(one, "*", ALLOW)));
            rules.extend(allowed("external_directory"));
            // OpenCode's tools that go on without asking. The first writes to
            // the repository and outside it. The others change what the path in
            // a rule starts from, and a move loads the configuration there.
            rules.extend(
                ["opencode_worktree_create", "opencode_session_move", "cd"]
                    .map(|one| rule(one, "*", DENY)),
            );
        }
        // These are OpenCode's own.
        Mode::Auto => rules.extend([
            rule("read", "*.env", ASK),
            rule("read", "*.env.*", ASK),
            rule("read", "*.env.example", ALLOW),
        ]),
        Mode::Full => {}
    }
    if mode == Mode::Edit {
        rules.extend([rule("edit", "*", ALLOW), rule("edit", "/*", ASK)]);
        rules.extend(allowed("edit"));
        rules.extend(CONFIGURATION.map(|files| rule("edit", files, ASK)));
    }
    rules
}

/// Each of OpenCode's own agents that you or a model can pick, with its kind
/// and its rules: the `rules` of `mode`, and then the limits that OpenCode
/// gives the agent, which those would lift.
fn agents(mode: Mode, rules: &[Rule]) -> [(&'static str, &'static str, Vec<Rule>); 4] {
    let plan = [
        rule("edit", "*", DENY),
        rule("edit", PLANS, otherwise(mode)),
    ];
    let general = Limits {
        allowed: None,
        denied: ["question", "subagent"].map(Cow::from).into(),
    };
    let explore = Limits {
        allowed: Some(EXPLORING.map(Cow::from).into()),
        denied: Vec::new(),
    };
    [
        ("build", "primary", rules.to_vec()),
        ("plan", "primary", [rules, &plan].concat()),
        ("general", "subagent", general.rules(mode, rules)),
        ("explore", "subagent", explore.rules(mode, rules)),
    ]
}

/// The one of [`agents`] that OpenCode starts with in `mode`.
fn first_agent(mode: Mode) -> &'static str {
    match mode {
        Mode::Read => "plan",
        Mode::Ask | Mode::Edit | Mode::Auto | Mode::Full => "build",
    }
}

/// `root` as the text of [`CONFIG`]. Before OpenCode 2.5.1 reads that as JSON, it
/// replaces each `{env:` and `{file:` in it, with all that follows up to the next
/// `}`, in a key and past a quote too, and escapes what it puts there only when
/// the text isn't JSON without that. A name or a value can hold one, and OpenCode
/// takes nothing from a file that then isn't JSON, not even the mode. So each `{`
/// of those is written as its escape. JSON has them only in a string.
fn file(root: &Value, layout: Layout) -> Vec<u8> {
    let mut text = json::text(root, layout);
    for replaced in ["env:", "file:"] {
        text = text.replace(&format!("{{{replaced}"), &format!("\\u007b{replaced}"));
    }
    text.push('\n');
    text.into_bytes()
}

/// Expands the variables in each string in `value`, but in no key, against `env`.
fn expand(value: &mut Value, env: &super::Variables) {
    match value {
        Value::String(text) => {
            super::expand(text, env, &[]);
        }
        Value::Array(items) => items.iter_mut().for_each(|item| expand(item, env)),
        Value::Object(members) => members.iter_mut().for_each(|(_, value)| expand(value, env)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// What the image's [`CONFIG`] holds: `servers`, in their order, under its
/// `mcp.servers`, and the limits of each of `subagents`, the plugins', by its ID,
/// under its `agents`, which [`config`] makes the rules of a run's mode. A server
/// whose transport [`super::missing_transport`] names is left out. `oauth` would
/// have OpenCode sign in to a remote server that asks for it, and `codemode`
/// would offer a server's tools to the model only through OpenCode's `execute`,
/// so both are off. A server with a [`super::tool_limit`] gets it in milliseconds
/// as `timeout.execution`, replacing OpenCode's 12 hours. Each `${VAR}` stays as
/// it is, because only a run knows its value, which [`config`] writes in its place.
pub fn extensions(servers: &[Server], subagents: &[(String, Limits)]) -> Vec<u8> {
    let text = |text: &str| Value::String(text.to_owned());
    let table = |pairs: &BTreeMap<String, String>| {
        let pairs = pairs.iter().map(|(key, value)| (key.clone(), text(value)));
        Value::Object(pairs.collect())
    };
    let entries = servers.iter().filter_map(|server| {
        let mut members = match &server.transport {
            Transport::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let command = std::iter::once(command).chain(args);
                let command = command.map(|part| text(part)).collect();
                let mut members = vec![("type", text("local")), ("command", Value::Array(command))];
                members.extend(cwd.as_deref().map(|cwd| ("cwd", text(cwd))));
                members.extend((!env.is_empty()).then(|| ("environment", table(env))));
                members
            }
            Transport::Http { url, headers } => {
                let mut members = vec![("type", text("remote")), ("url", text(url))];
                members.extend((!headers.is_empty()).then(|| ("headers", table(headers))));
                members.push(("oauth", Value::Bool(false)));
                members
            }
            Transport::Sse { .. } | Transport::WebSocket { .. } => return None,
        };
        members.push(("codemode", Value::Bool(false)));
        if let Some(limit) = super::tool_limit(server) {
            let limit = Value::Number(limit.as_millis().to_string());
            members.push(("timeout", object([("execution", limit)])));
        }
        Some((server.name.clone(), object(members)))
    });
    let servers = Value::Object(entries.collect());
    let mut root = vec![("mcp", object([("servers", servers)]))];
    if !subagents.is_empty() {
        let limited = subagents
            .iter()
            .map(|(id, limits)| (id.clone(), limits.written()));
        root.push(("agents", Value::Object(limited.collect())));
    }
    file(&object(root), Layout::Indented)
}

/// A JSON object with `members`, in their order.
fn object(members: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    let members = (members.into_iter()).map(|(key, value)| (key.to_owned(), value));
    Value::Object(members.collect())
}

/// What [`CONFIG`] holds for a run whose workspace has `directories` besides
/// its working directory: no updates, `model` with `effort`, `mode`,
/// [`PLUGIN`] when `plugin` says that the run has it, and what the `image` has
/// there, from [`extensions`], if it has any, with the variables in its servers
/// expanded against the guest's environment beside it.
///
/// Each of [`agents`], and each subagent of a plugin, is here with all that
/// decides what it may do, because a project can give it rules, and can turn it
/// off, and then it comes back with only what is here. Its kind and `hidden` are
/// here because OpenCode starts with another agent, which can be a project's,
/// when `default_agent` names a hidden one or a subagent. The model is here for
/// `build`, and for the agent that OpenCode starts with, because an agent's model
/// wins over the top level's.
pub fn config(
    model: Option<&str>,
    effort: Option<Effort>,
    mode: Mode,
    directories: &[&str],
    plugin: bool,
    image: Option<(&[u8], &super::Variables)>,
) -> Vec<u8> {
    let text = |text: &str| Value::String(text.to_owned());
    let model = reference(model, effort);
    let named = model
        .as_deref()
        .map(|model| ("model".to_owned(), text(model)));
    let start = first_agent(mode);
    let rules = rules(mode, directories);
    let (mut subagents, mut servers) = (Vec::new(), Vec::new());
    if let Some((image, env)) = image {
        let parsed = std::str::from_utf8(image).ok().and_then(json::parse);
        let Some(Value::Object(members)) = parsed else {
            unreachable!("`extensions` writes an object")
        };
        for (key, value) in members {
            match (key.as_str(), value) {
                ("agents", Value::Object(limited)) => subagents = limited,
                (_, mut value) => {
                    expand(&mut value, env);
                    servers.push((key, value));
                }
            }
        }
    }
    let agent = |name: &str, kind: &str, rules: &[Rule]| {
        let model = named.clone().filter(|_| name == "build" || name == start);
        let mut members = Vec::from_iter(model);
        members.extend([
            ("mode".to_owned(), text(kind)),
            ("hidden".to_owned(), Value::Bool(false)),
            ("permissions".to_owned(), written(rules)),
        ]);
        (name.to_owned(), Value::Object(members))
    };
    let agents =
        (agents(mode, &rules).iter())
            .map(|(name, kind, rules)| agent(name, kind, rules))
            .chain((subagents.iter()).map(|(id, limits)| {
                agent(id, "subagent", &Limits::read(limits).rules(mode, &rules))
            }))
            .collect();
    let mut members = vec![("update".to_owned(), text("disable"))];
    members.extend(named);
    if mode == Mode::Read {
        let edits = written(&[rule("tool.use", "edit:*", DENY)]);
        members.push(("policies".to_owned(), edits));
    }
    if plugin {
        let plugins = Value::Array(vec![text(CONFIG_DIR)]);
        members.push(("plugins".to_owned(), plugins));
    }
    members.extend([
        ("default_agent".to_owned(), text(start)),
        ("permissions".to_owned(), written(&rules)),
        ("agents".to_owned(), Value::Object(agents)),
    ]);
    members.extend(servers);
    file(&Value::Object(members), Layout::Spaced)
}

/// The arguments that start OpenCode taking its prompts as `taking` says, with
/// `model`, `effort`, and `mode`, which only a headless start takes there. The
/// mode is in [`CONFIG`] for every start, but `--auto`, which approves each
/// request that no rule denies, is a headless one's alone.
pub fn arguments(
    taking: Taking,
    model: Option<&str>,
    effort: Option<Effort>,
    mode: Mode,
) -> Vec<String> {
    let arguments: &[&str] = match taking {
        Taking::Headless if mode == Mode::Full => &["run", "--standalone", "--auto"],
        Taking::Headless => &["run", "--standalone"],
        Taking::Interactive => &["--standalone"],
        Taking::Session => &["acp"],
    };
    let mut arguments: Vec<String> = arguments.iter().map(|&one| one.to_owned()).collect();
    if taking == Taking::Headless
        && let Some(model) = reference(model, effort)
    {
        arguments.extend(["--model".to_owned(), model]);
    }
    arguments
}

/// Whether `AUTH login` also holds OpenCode's session history.
pub(super) const SIGN_IN_HOLDS_HISTORY: bool = true;
/// How a run of OpenCode locks its persisted sign-in and session database.
pub(super) const SESSION_LOCK: SessionLock = SessionLock::Agent("`AUTH login` under OpenCode");
/// Where `ap run --resume` finds an OpenCode session to resume.
pub(super) const SESSION_RESUME: SessionResume = SessionResume::Guest;
/// OpenCode prints its own output, so the guest reads no transcripts.
pub(super) const TRANSCRIPTS: Option<&str> = None;
/// Empty directories the image holds for OpenCode's configuration.
pub(super) const CONFIG_DIRS: &[&str] = &[CONFIG_DIR];

/// OpenCode has no unsupported locked versions.
pub(super) fn unsupported(_version: &str) -> Option<String> {
    None
}

/// OpenCode reads no effort level from a model's name.
pub(super) fn other_level(_model: &str, _effort: Effort) -> Option<&'static str> {
    None
}

/// OpenCode takes every `EFFORT` level with no warning.
pub(super) fn effort_warning(_version_text: &str, _value: Effort) -> Option<String> {
    None
}

/// OpenCode supports every `MODE` with every `AUTH` method.
pub(super) fn mode_warning(
    _version_text: &str,
    _value: Mode,
    _auth: Option<Auth>,
) -> Option<String> {
    None
}

/// What `ap build` installs into the harness layer for OpenCode: its
/// executable from the `.tar.gz` release archive.
pub(super) fn install(locked: &Locked) -> Vec<InstallFile<'_>> {
    vec![super::main_install(
        locked,
        BINARY,
        DownloadFormat::TarGz(BINARY),
    )]
}

/// OpenCode finds its session in the guest via [`resume`], never on the host.
pub(super) fn resume_arguments(_id: &str) -> Vec<String> {
    unreachable!("`latest_session` finds none of OpenCode's")
}

/// Whether an interactive OpenCode gets `prompt` from [`session_prompt`], and
/// not as [`prompt`]: when it resumes, when the prompt can name a command, and
/// when it is a word that ends OpenCode 2.5.1's interface.
fn through_server(prompt: &[u8], resume: bool) -> bool {
    resume || prompt.starts_with(b"/") || matches!(prompt.trim_ascii(), b"exit" | b"quit" | b":q")
}

/// `prompt` as a new OpenCode's interface sends it. OpenCode 2.5.1 sends its
/// `--prompt` only while its input holds exactly that text, and the input makes
/// each line end a `\n`. It sends none while it shows a menu, and it opens one
/// of files for an `@` at the start of the last word, until a space ends that.
fn typed(prompt: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(prompt);
    let mut text = text.replace("\r\n", "\n").replace('\r', "\n");
    let last = text.rsplit(char::is_whitespace).next();
    if last.is_some_and(|last| last.starts_with('@')) {
        text.push(' ');
    }
    text.into_bytes()
}

/// Prepares OpenCode's per-run [`CONFIG`], [`REPLAY_CONFIG`], and [`PLUGIN`]
/// ([`session_prompt`] for an interactive run's prompt that goes [`through_server`],
/// [`first_prompt`] for another one with `MODEL`, [`keep_alive`] for any other
/// interactive run, or [`held_prompt`] otherwise), and takes over an
/// interactive run's prompt so the guest doesn't append it as a positional
/// argument. Any other run gets [`NO_HELPER`].
pub(super) fn prepare_run(
    context: &RunContext<'_>,
    mut prompt: Option<Vec<u8>>,
) -> Result<PreparedRun, String> {
    // OpenCode takes an interactive run's prompt as an option, or through a
    // plugin, and the guest would add it as the last argument.
    let mut option = None;
    if context.taking == Taking::Interactive {
        option = match prompt {
            Some(prompt) => Some(prompt),
            None => (context.configured)(context.prompt_path)?,
        };
        // A new OpenCode's interface sends no prompt that is only white space.
        option = match option.filter(|prompt| !prompt.is_empty()) {
            Some(prompt) if !context.resume && !prompt.starts_with(b"/") => {
                (!prompt.trim_ascii().is_empty()).then(|| typed(&prompt))
            }
            prompt => prompt,
        };
        prompt = Some(Vec::new());
    }
    let plugin = match option.as_deref() {
        Some(prompt) if through_server(prompt, context.resume) => session_prompt(prompt),
        Some(prompt) if context.settings.model.is_some() => first_prompt(prompt),
        _ if context.taking == Taking::Interactive => keep_alive(),
        _ => held_prompt(),
    };
    // Only an interactive OpenCode has terminals, which need the helper, and
    // `START_ITSELF` keeps its commands from it.
    let helper =
        (context.taking != Taking::Interactive).then(|| (HELPER.to_owned(), NO_HELPER.to_owned()));
    let image = (context.configured)(CONFIG)?;
    let guest_env = context.guest_env();
    let files = vec![
        (
            CONFIG.to_owned(),
            config(
                context.settings.model.as_deref(),
                context.settings.effort,
                context.settings.mode,
                context.workspace,
                true,
                image.as_deref().map(|image| (image, &guest_env[..])),
            ),
        ),
        (PLUGIN.to_owned(), plugin),
        (REPLAY_CONFIG.to_owned(), replay_config().into_bytes()),
    ];
    Ok(PreparedRun {
        files,
        env: helper.into_iter().collect(),
        prompt,
        adapter_prompt: option,
    })
}

/// The arguments after `opencode` for a run, up to the prompt.
pub(super) fn run_arguments(
    settings: &Settings,
    taking: Taking,
    resumed: Option<&str>,
) -> Vec<String> {
    let mut argv = arguments(
        taking,
        settings.model.as_deref(),
        settings.effort,
        settings.mode,
    );
    if let Some(id) = resumed {
        argv.extend(resume_arguments(id));
    }
    // `--` keeps a prompt that starts with `-` from reading as a flag. No
    // prompt follows an OpenCode that isn't headless.
    if taking == Taking::Headless {
        argv.push("--".to_owned());
    }
    argv
}

/// Wraps `argv` in [`resume`] when resuming, and in [`create`] for a new
/// session whose prompt goes [`through_server`], or appends [`prompt`] for any
/// other interactive run's prompt.
pub(super) fn finish_argv(
    argv: Vec<String>,
    settings: &Settings,
    agent: &str,
    directory: &str,
    looks_in: Option<&[String]>,
    adapter_prompt: Option<&[u8]>,
) -> Vec<Vec<u8>> {
    let (argv, passed_prompt) = match (looks_in, adapter_prompt) {
        (Some(looks_in), _) => (
            resume(
                argv,
                agent,
                (directory, looks_in),
                settings.model.as_deref(),
                settings.effort,
                settings.mode,
                adapter_prompt.map(|_| PROMPT_SESSION),
            ),
            None,
        ),
        (None, Some(prompt)) if through_server(prompt, false) => {
            (create(argv, settings.mode), None)
        }
        _ => (argv, adapter_prompt),
    };
    (argv.into_iter().map(String::into_bytes))
        .chain(passed_prompt.map(prompt))
        .collect()
}

/// The argument that gives an interactive OpenCode `prompt` as its first.
pub fn prompt(prompt: &[u8]) -> Vec<u8> {
    [b"--prompt=", prompt].concat()
}

/// What [`in_session`] runs first in the working directory. Its arguments are
/// the agent's name, the directory as `ap` names it, the members that the
/// session gets for its agent and its model, as OpenCode lists them, the path
/// where it writes the session ID for [`session_prompt`] (or empty), and then
/// OpenCode with its own. A member that is empty leaves the session as it was.
///
/// The variables have a prefix, because a shell hands on a change to one that
/// `ENV` set. Status 125 is the one that `ap run` fails with.
const TAKE: &str = r#"ap_agent=$1 ap_directory=$2 ap_its_agent=$3 ap_its_model=$4 ap_session_file=$5 ap_opencode=$6
shift 6
"#;

/// How [`resume`] finds its session, before [`ID`]. It takes the arguments that
/// [`looking_in`] gives.
///
/// OpenCode 2.5.1 starts a new session for a `--continue` that finds none, and
/// for a `--session` that isn't there. `opencode session list` lists a whole
/// project's. So this asks for what `--continue` takes: the last session that
/// OpenCode updated in this directory, and no archived one, because OpenCode
/// archives sessions of its own in the home. OpenCode lists one directory at a
/// time, so this asks for each, and takes the session updated last.
const LATEST: &str = r#"ap_moves_to=$1 ap_listed= ap_latest=-1
shift
set -- "$(pwd -P)" "$@"
while [ "$1" != -- ]; do
  ap_answer=$("$ap_opencode" api --standalone session.list \
    --param directory="$1" --param parentID=null \
    --param archived=false --param order=desc --param limit=1) || exit
  case $ap_answer in
    '{"data":[{"id":"ses_'*)
      ap_updated=${ap_answer#*'"time":{'}
      ap_updated=${ap_updated#*'"updated":'}
      ap_updated=${ap_updated%%[!0-9]*}
      if [ "${ap_updated:-0}" -gt "$ap_latest" ]; then
        ap_latest=${ap_updated:-0} ap_listed=$ap_answer ap_ran_in=$1
      fi ;;
    '{"data":[]'*) ;;
    *)
      echo "ap: can't read OpenCode's list of sessions" >&2
      exit 125 ;;
  esac
  shift
done
shift
if [ -z "$ap_listed" ]; then
  echo "ap: agent $ap_agent has no session in $ap_directory to resume" >&2
  exit 125
fi
"#;

/// How [`create`] gets its session, between [`TAKE`] and [`ID`]. OpenCode
/// loads no plugin for it, so it takes a fraction of a second.
const CREATED: &str = r#"ap_listed=$("$ap_opencode" api --standalone session.create --data "{$ap_its_agent}") || exit
case $ap_listed in
  '{"data":{"id":"ses_'*) ;;
  *)
    echo "ap: can't read OpenCode's new session" >&2
    exit 125 ;;
esac
"#;

/// What takes the ID of the first session of `$ap_listed`. OpenCode's answer is
/// JSON on one line, where text such as a title has a `\` before each quote, so
/// what looks like a member is one.
const ID: &str = r#"ap_id=${ap_listed#*'"id":"'}
ap_id=${ap_id%%'"'*}
"#;

/// What moves the session of [`LATEST`] and [`ID`] to the working directory from
/// an earlier path of it. OpenCode goes on with a session in the directory that
/// the session names, and can't open or replay one whose directory is gone.
const MOVE: &str = r#"[ "$ap_ran_in" = "$(pwd -P)" ] ||
  "$ap_opencode" api --standalone session.move --param sessionID="$ap_id" --data "$ap_moves_to" || exit
"#;

/// What starts OpenCode in the session of [`ID`]. A session keeps its agent and
/// its model, whatever [`CONFIG`] says, and OpenCode gives a session no metadata
/// that names an agent or a model.
const OPEN: &str = r#"switch() {
  case $ap_listed in *"$2"*) return ;; esac
  "$ap_opencode" api --standalone "$1" --param sessionID="$ap_id" --data "{$2}" || exit
}
switch session.switchAgent "$ap_its_agent"
switch session.switchModel "$ap_its_model"
case $1 in
  run) shift; set -- run --session "$ap_id" "$@" ;;
  *) set -- --session "$ap_id" "$@" ;;
esac
[ -z "$ap_session_file" ] || printf '%s\n' "$ap_id" > "$ap_session_file" || exit
exec "$ap_opencode" "$@"
"#;

/// `argv`, which starts OpenCode, as a start in the session that `find` gets,
/// with `given`, the arguments of [`TAKE`] before OpenCode.
fn in_session(argv: Vec<String>, find: &str, given: [&str; 5]) -> Vec<String> {
    let script = [TAKE, find, OPEN].concat();
    (["/bin/sh", "-c", &script, "sh"].into_iter().chain(given))
        .map(str::to_owned)
        .chain(argv)
        .collect()
}

/// The member that a session has for the agent of `mode`.
fn its_agent(mode: Mode) -> String {
    format!(r#""agent":"{}""#, first_agent(mode))
}

/// The arguments of [`LATEST`] for the guest paths `looks_in`: what
/// `session.move` takes for the first, which is the working directory, and then
/// each other one, up to a `--`.
fn looking_in(looks_in: &[String]) -> impl Iterator<Item = String> {
    let directory = looks_in.first().map_or("", String::as_str);
    let moves_to = format!(r#"{{"directory":{}}}"#, json::string(directory));
    ([moves_to].into_iter())
        .chain(looks_in.iter().skip(1).cloned())
        .chain(["--".to_owned()])
}

/// `argv`, which starts OpenCode, as a start that resumes its latest session in
/// the working directory, `directory`, by its ID, with `model`, `effort`, and
/// the agent of `mode`. `looks_in` holds the path that the guest resolves
/// `directory` to, and then each that it had in an earlier run. A session at
/// one of those moves to the first. When `session_file` is `Some`, it writes
/// the session ID there right before it starts OpenCode, for
/// [`session_prompt`]. It fails when there is no session, as `ap run` does for
/// another harness's `agent`.
pub fn resume(
    mut argv: Vec<String>,
    agent: &str,
    (directory, looks_in): (&str, &[String]),
    model: Option<&str>,
    effort: Option<Effort>,
    mode: Mode,
    session_file: Option<&str>,
) -> Vec<String> {
    let reference = reference(model, effort);
    let its_model = (reference.as_deref())
        .and_then(|reference| reference.split_once('/'))
        .map(|(provider, name)| {
            // OpenCode lists a model with no variant with this one.
            let (name, variant) = name.split_once('#').unwrap_or((name, "default"));
            let [name, provider, variant] = [name, provider, variant].map(json::string);
            format!(r#""model":{{"id":{name},"providerID":{provider},"variant":{variant}}}"#)
        })
        .unwrap_or_default();
    let session_file = session_file.unwrap_or_default();
    let given = [agent, directory, &its_agent(mode), &its_model, session_file];
    argv.splice(1..1, looking_in(looks_in));
    in_session(argv, &[LATEST, ID, MOVE].concat(), given)
}

/// The command that prints the ID of the session that [`resume`] opens for
/// `looks_in`, as the guest finds it before the run. It moves that session too,
/// so that the guest can replay it. `opencode acp`'s `session/list` can't tell,
/// because it lists an archived session as any other.
pub fn find_latest(program: &str, looks_in: &[String]) -> Vec<String> {
    let script = [
        "ap_opencode=$1\nshift\n",
        LATEST,
        ID,
        MOVE,
        "printf '%s\\n' \"$ap_id\"\n",
    ]
    .concat();
    (["/bin/sh", "-c", &script, "sh", program].into_iter())
        .map(str::to_owned)
        .chain(looking_in(looks_in))
        .collect()
}

/// `argv`, which starts interactive OpenCode, as a start in a new session with
/// the agent of `mode`, whose ID is in [`PROMPT_SESSION`] for
/// [`session_prompt`]. The session gets no model, so OpenCode gives it the
/// agent's, which is `MODEL`, or another when it doesn't offer that one.
pub fn create(argv: Vec<String>, mode: Mode) -> Vec<String> {
    let given = ["", "", &its_agent(mode), "", PROMPT_SESSION];
    in_session(argv, &[CREATED, ID].concat(), given)
}

/// The most bytes of `~/.config/opencode/AGENTS.md` that OpenCode reads from
/// [`SYSTEM_LIMIT_FROM`] onward before skipping the file completely: 512 KiB
/// (524,288 bytes), `MAX_BYTES` in `packages/core/src/session/instructions.ts`
/// at tag `v2.5.1`. The adapter's `/etc/opencode/opencode.json` doesn't change
/// this limit.
pub const SYSTEM_MAX_BYTES: usize = 512 * 1024;

/// The first OpenCode version whose `ConfigInstructionPlugin` enforces
/// [`SYSTEM_MAX_BYTES`] on `~/.config/opencode/AGENTS.md`. Versions through
/// `2.4.3` read it with `fs.readFileString` and no byte cap.
const SYSTEM_LIMIT_FROM: [u64; 3] = [2, 4, 4];

/// Where OpenCode at `version_text` stops reading [`INSTRUCTIONS`]:
/// [`SYSTEM_MAX_BYTES`] from `2.4.4` onward, none before `2.4.4`, and
/// [`SystemLimit::NeedsVersion`] when the version isn't known.
pub fn system_limit(version_text: Option<&str>) -> SystemLimit {
    match version_text {
        None => SystemLimit::NeedsVersion,
        Some(text) if version(text).as_slice() >= SYSTEM_LIMIT_FROM.as_slice() => {
            SystemLimit::Bytes(SYSTEM_MAX_BYTES)
        }
        Some(_) => SystemLimit::None,
    }
}

/// When OpenCode loads `part`: `SYSTEM` and `PROMPT` in full at start; skills
/// (`<available_skills>` in `packages/core/src/skill/instructions.ts`) and
/// subagents (`Available subagents:` in
/// `packages/core/src/tool/plugin/subagent.ts`) by name and description at
/// start and body on use; commands on invocation only
/// (`packages/core/src/config/plugin/command.ts`); MCP servers at connect
/// time.
pub fn loading(part: ContextPart) -> Option<Loading> {
    Some(match part {
        ContextPart::System | ContextPart::Prompt => Loading::Start,
        ContextPart::Skill | ContextPart::Subagent => Loading::SummaryAtStart,
        ContextPart::Command => Loading::OnUse,
        ContextPart::McpServer => Loading::Runtime,
    })
}

/// Built-in tool names with `_` across OpenCode and other harnesses that must
/// not be misread as `<server>_<tool>` MCP tool references under OpenCode.
const BUILTIN_UNDERSCORE_TOOLS: [&str; 19] = [
    "opencode_list_mcp_resources",
    "opencode_read_mcp_resource",
    "opencode_list_mcp_events",
    "opencode_watch_mcp_event",
    "opencode_api",
    "opencode_worktree_create",
    "opencode_session_move",
    "apply_patch",
    "external_directory",
    "shell_command",
    "update_plan",
    "view_image",
    "spawn_agent",
    "send_input",
    "wait_agent",
    "close_agent",
    "resume_agent",
    "write_stdin",
    "exec_command",
];

fn is_builtin_tool(name: &str) -> bool {
    BUILTIN_UNDERSCORE_TOOLS.contains(&name)
        || super::plugin::OPENCODE_TOOLS
            .iter()
            .any(|(tool, _)| *tool == name)
        || super::plugin::ANTIGRAVITY_OWN_TOOLS
            .iter()
            .any(|(tool, ..)| *tool == name)
}

/// The sanitized server name OpenCode uses in `<server>_<tool>` for both
/// `MCP` and plugin MCP servers.
pub fn mcp_server_name(server: &str) -> String {
    super::mcp_sanitize_utf16(server)
}

/// The tool name OpenCode exposes for `tool` of `server`.
pub fn mcp_tool_name(server: &str, tool: &str) -> String {
    format!(
        "{}_{}",
        mcp_server_name(server),
        super::mcp_sanitize_utf16(tool)
    )
}

/// Candidate `(server, tool)` pairs for `rest` (the text after `mcp__`) of a
/// Claude Code tool reference inside a plugin subagent of `plugin`, translated
/// for OpenCode. Returns empty for another plugin's `plugin_<other>_...`
/// server or an unparseable reference.
pub(super) fn plugin_mcp_candidates<'a>(
    rest: &'a str,
    plugin: &str,
) -> Vec<(&'a str, Option<&'a str>)> {
    let own = format!("plugin_{}_", super::mcp_sanitize_utf16(plugin));
    let of_server = match rest.strip_prefix(&own) {
        Some(own) => own,
        None if rest.starts_with("plugin_") => return Vec::new(),
        None => rest,
    };
    super::double_underscore_candidates(of_server)
}

/// Checks an allowed tool under OpenCode against `registered` and `offered`.
/// In OpenCode's native `<server>_<tool>` form, built-in underscore tools and
/// `mcp__...` strings (Claude Code / Codex form) are ignored. Inside a
/// translated plugin subagent (`plugin_subagent == Some(plugin)`), `mcp__...`
/// references that OpenCode's plugin adapter translates into `<server>_<tool>`
/// permissions are also checked.
pub(super) fn check_mcp_tool(
    tool: &str,
    plugin_subagent: Option<&str>,
    registered: &BTreeSet<String>,
    offered: mcp::Offered,
) -> Option<super::McpToolIssue> {
    let name = super::strip_tool_rule(tool);
    if let Some(plugin) = plugin_subagent
        && let Some(rest) = name.strip_prefix("mcp__")
    {
        let candidates = plugin_mcp_candidates(rest, plugin);
        return super::evaluate_mcp_candidates(&candidates, registered, offered);
    }
    if name.starts_with("mcp__") || is_builtin_tool(name) {
        return None;
    }
    let candidates: Vec<(&str, Option<&str>)> = super::single_underscore_candidates(name)
        .into_iter()
        .map(|(server, tool)| (server, Some(tool)))
        .collect();
    super::evaluate_mcp_candidates(&candidates, registered, offered)
}
