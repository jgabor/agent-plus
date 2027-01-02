//! A session: a run whose harness takes one prompt after another, as
//! SPEC.md's `Sessions` says, in ACP's messages, which cross between the
//! host and the guest one to a frame, as [`ToGuest::Acp`] and
//! [`ToHost::Acp`].
//!
//! A driver passes them between the host and the harness, and does no I/O
//! itself. [`start`] makes the one that a [`Driver`] names. [`Claude`]
//! drives Claude Code, and [`Codex`] drives Codex, as their modules say.
//!
//! [`PassThrough`] drives a harness that speaks ACP itself, on its standard
//! input and output, one message to a line. It is that harness's ACP
//! client: it sends `initialize`, optional `authenticate`, `session/new`
//! (with the run's working directory as `cwd`), and any adapter-configured
//! `session/set_mode` and `session/set_config_option` requests that the
//! harness offers. It offers the harness no files and no terminals, which
//! an `initialize` without the client's capabilities says. Before the first
//! prompt, it reports the current value of the `model`-category
//! configuration option when present. What the host sends waits until the
//! harness's session is open; if setup fails with `AUTH_REQUIRED` (or
//! `session/new` fails with the adapter-configured
//! [`PassThroughConfig::signed_out_error`]), prompts receive `AUTH_REQUIRED`
//! before the session fails. A session's update waits for nothing: from when
//! the harness answers `session/new`, the host gets each one at once, so
//! it learns the harness's commands before the first prompt.
//!
//! A harness that starts MCP servers on its own can answer `session/new`
//! before they have started, and a prompt it takes then doesn't show the
//! model those servers. So when the adapter names the [`Servers`], the
//! session opens only once the guest says that each has started, with
//! [`Out::Await`] and [`Drive::servers_started`], which it says by
//! [`SERVERS_WITHIN`] at the latest. Antigravity 1.5.30 starts a project's
//! servers only once it takes a prompt, so until then the guest lists them
//! with the user's, as [`crate::agent::add_project_servers`] says.
//!
//! Then it passes the host's prompts and cancels to the harness, each for the
//! harness's session, and the host's answer to each of the harness's
//! permission requests (unless configured to answer permission requests with
//! `reject_once` inside the driver). When the host's input ends, so does the
//! harness's, once what the host sent has reached it. It passes to the host
//! only a session's update, a permission request, and the answer to one of the
//! host's prompts, each as the harness wrote it. It answers every other
//! request from the harness with an error, and drops everything else that
//! either side sends. A line from the harness that is longer than an ACP
//! message, or nests too deep to read, never reaches the host as it is: of a
//! tool call's update with a status, only the call's ID and status do, and of
//! an answer to one of the host's prompts, only an error that says so. A
//! permission request is answered as no, any other request with an error, an
//! answer to one of the driver's own requests fails the session, and the rest
//! is dropped.
//!
//! OpenCode can write half of a surrogate pair, which the JSON reader refuses.
//! So the driver reads each half as U+FFFD, as [`whole_pairs`] says, and passes
//! that on. A line whose names are then the same is handled as one that nests
//! too deep.
//!
//! [`ToGuest::Acp`]: crate::protocol::ToGuest::Acp
//! [`ToHost::Acp`]: crate::protocol::ToHost::Acp

use crate::claude::Claude;
use crate::codex::Codex;
use crate::protocol::{ConfigKey, Driver, PassThroughConfig, Servers};
use acp::{
    Answer, ConfigOption, ConfigOptionKind, ConfigOptionValue, Content, Envelope, Error, Id,
    Invalid, MAX_MESSAGE, Message, Method, NewSession, Notification, OptionKind, Outcome,
    PermissionOption, Refusal, Request, RequestPermission, Resource, SessionUpdate, StopReason,
    ToolCall, ToolCallUpdate, TranscriptMeta, TurnUsage, VERSION, Value,
};
use extensions::mcp::Format;
use extensions::plugin::SCHEMA;
use extensions::{json, mcp};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;
use std::mem;
use std::path::Path;
use std::time::Duration;

/// How long after a harness's session opens its first prompt waits for the
/// MCP servers that [`PassThroughConfig::servers`] names, as long as
/// Antigravity 1.5.30 waits before it answers a `session/new` that names a
/// server that never starts.
pub const SERVERS_WITHIN: Duration = Duration::from_secs(15);

/// The directory of each server in `config`, the contents of an
/// `mcp_config.json`, below [`Servers::started`]: every key of its
/// `mcpServers` object whose parts between `/` are each a file name, so not
/// empty, `.`, or `..`. None, if Antigravity reads no such object there.
///
/// A server of the plugin in the directory `plugin` has the name that
/// [`plugin_server`] gives.
pub fn server_names(config: &[u8], plugin: Option<&str>) -> Vec<String> {
    (named_servers(config, plugin).into_iter())
        .map(|(name, _)| name)
        .filter(|name| names_directory(name))
        .collect()
}

/// Whether each part of `name` between `/` is a file name, so that a server
/// of that name has a directory below [`Servers::started`].
pub fn names_directory(name: &str) -> bool {
    let mut parts = name.split('/');
    !name.contains('\0') && parts.all(|part| !matches!(part, "" | "." | ".."))
}

/// Each server in `config`, the contents of an `mcp_config.json`, by the
/// name that [`server_names`] says Antigravity gives it, or none, if
/// Antigravity reads no such object there.
pub fn named_servers(config: &[u8], plugin: Option<&str>) -> Vec<(String, Value)> {
    servers_in(config, plugin, Format::Antigravity)
}

/// [`named_servers`] of `config`, a file of `format`. Antigravity 1.5.30 reads
/// no server that isn't an object, but reads the others in its file.
fn servers_in(config: &[u8], plugin: Option<&str>, format: Format) -> Vec<(String, Value)> {
    let config = mcp_file(config, format);
    let listed = config.as_ref().and_then(|config| config.get("mcpServers"));
    let keys: &[&str] = match format {
        Format::AgentPlugins => &["type", "command", "args", "env", "cwd", "url", "headers"],
        _ => &[
            "command",
            "args",
            "env",
            "cwd",
            "url",
            "serverUrl",
            "headers",
            "disabled",
            "enabledTools",
            "disabledTools",
            "timeoutSeconds",
        ],
    };
    (listed.and_then(Value::as_object).into_iter().flatten())
        .filter_map(|(name, server)| {
            let name = match plugin {
                Some(plugin) => plugin_server(plugin, name),
                None => name.clone(),
            };
            let members = server.as_object()?.to_vec();
            Some((name, Value::Object(merged(members, keys, format)?)))
        })
        .collect()
}

/// `config`, an MCP file of `format`, as Antigravity 1.5.30 reads it, or
/// `None`, if it reads no server there. It ignores the `$schema` of an
/// `mcp.json` that isn't an Agent Plugins one.
fn mcp_file(config: &[u8], format: Format) -> Option<Value> {
    let Value::Object(members) = read(config, format)? else {
        return None;
    };
    if format != Format::AgentPlugins {
        return Some(Value::Object(merged(members, &["mcpServers"], format)?));
    }
    let config = Value::Object(merged(members, &["mcpServers", "$schema"], format)?);
    let schema = config.get("$schema").and_then(Value::as_str);
    let reads = |schema: &str| schema == mcp::SCHEMA || !schema.starts_with(AGENT_PLUGINS);
    schema.is_none_or(reads).then_some(config)
}

/// The JSON object in `file`, an MCP file of `format` or a plugin's manifest,
/// as Antigravity 1.5.30 reads it: with comments, trailing commas, and a byte
/// order mark, but with no byte order mark in an `mcp.json`.
fn read(file: &[u8], format: Format) -> Option<Value> {
    let mut text = str::from_utf8(file).ok()?;
    if format != Format::AgentPlugins {
        text = text.strip_prefix('\u{feff}').unwrap_or(text);
    }
    json::object(&strict(text.as_bytes()), usize::MAX).ok()
}

/// `text` with a space for each byte of a comment, and for each comma after
/// the last entry of an object or an array. What Antigravity 1.5.30 refuses
/// stays as it is, so that a JSON reader refuses it too, such as a `//`
/// comment that no newline ends.
fn strict(text: &[u8]) -> Vec<u8> {
    let mut strict = text.to_vec();
    // The last byte that is neither space nor in a comment, and a comma that
    // is that byte and comes after an entry.
    let (mut last, mut comma) = (b'{', None);
    let mut at = 0;
    while let Some(&byte) = text.get(at) {
        let end: Option<&[u8]> = match text[at..] {
            [b'/', b'/', ..] => Some(b"\n"),
            [b'/', b'*', ..] => Some(b"*/"),
            _ => None,
        };
        if let Some(end) = end {
            let inside = at + 2;
            let mut parts = text[inside..].windows(end.len());
            let Some(found) = parts.position(|part| part == end) else {
                break;
            };
            let after = inside + found + end.len();
            strict[at..after].fill(b' ');
            at = after;
            continue;
        }
        at += 1;
        match byte {
            b' ' | b'\t' | b'\n' | b'\r' => continue,
            b'"' => {
                while let Some(&inside) = text.get(at)
                    && inside != b'"'
                {
                    at += if inside == b'\\' { 2 } else { 1 };
                }
                at += 1;
            }
            b'}' | b']' => {
                if let Some(comma) = comma {
                    strict[comma] = b' ';
                }
            }
            _ => {}
        }
        comma = (byte == b',' && !matches!(last, b'{' | b'[')).then_some(at - 1);
        last = byte;
    }
    strict
}

/// `members`, those of an object in a file of `format`, with each of `keys`
/// that is there in any case once, as Antigravity 1.5.30 reads it: the last
/// value, or the members of all, if they are objects. Of two members of such an
/// object with the same name, it reads the last, and a `null` is no value.
/// `None`, if any value of `keys` has the wrong type, because it then reads
/// nothing from the object.
fn merged(
    members: Vec<(String, Value)>,
    keys: &[&str],
    format: Format,
) -> Option<Vec<(String, Value)>> {
    let mut values = vec![None; keys.len()];
    let mut others = Vec::new();
    for (key, value) in members {
        let known = |known: &&str| key.eq_ignore_ascii_case(known);
        let Some(at) = keys.iter().position(known) else {
            others.push((key, value));
            continue;
        };
        if !has_type_of(keys[at], &value) {
            return None;
        }
        match (&mut values[at], value) {
            (Some(Value::Object(earlier)), Value::Object(value)) => earlier.extend(value),
            (Some(Value::String(_)), Value::Null) if format == Format::AgentPlugins => {}
            (earlier, value) => *earlier = Some(value),
        }
    }
    let known = keys.iter().zip(values).filter_map(|(key, value)| {
        let mut value = value.filter(|value| *value != Value::Null)?;
        if let Value::Object(members) = &mut value {
            let mut seen = BTreeSet::new();
            members.reverse();
            members.retain(|(name, _)| seen.insert(name.clone()));
            members.reverse();
        }
        Some(((*key).to_owned(), value))
    });
    Some(known.chain(others).collect())
}

/// Whether `value` has the type that Antigravity 1.5.30 reads for `key` in an
/// MCP file. A `null` is no value, in an array or an object too.
fn has_type_of(key: &str, value: &Value) -> bool {
    let is_text = |value: &Value| matches!(value, Value::String(_) | Value::Null);
    match (key, value) {
        (_, Value::Null) | ("mcpServers", Value::Object(_)) | ("disabled", Value::Bool(_)) => true,
        ("args" | "enabledTools" | "disabledTools", Value::Array(values)) => {
            values.iter().all(is_text)
        }
        ("env" | "headers", Value::Object(members)) => {
            members.iter().all(|(_, value)| is_text(value))
        }
        ("timeoutSeconds", Value::Number(number)) => number.parse::<i64>().is_ok(),
        ("type" | "command" | "cwd" | "url" | "serverUrl" | "$schema", value) => is_text(value),
        _ => false,
    }
}

/// The name that Antigravity 1.5.30 gives the MCP server `name` of the
/// plugin in the directory `plugin`: `<plugin>_<name>`, with a `_` for each
/// character of `plugin` but an ASCII letter or digit, `_`, and `-`.
pub fn plugin_server(plugin: &str, name: &str) -> String {
    let kept = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    let plugin = plugin.chars().map(|c| if kept(c) { c } else { '_' });
    plugin.chain(['_']).chain(name.chars()).collect()
}

/// Each server in `config`, the file of the plugin `plugin` at `directory` in
/// a project's `.agents/plugins` that [`ProjectPlugin::servers`] names, as a
/// server in an `mcp_config.json` outside any plugin that starts as
/// Antigravity 1.5.30 starts the plugin's. Antigravity starts a command in the
/// plugin's directory, and sets `PLUGIN_ROOT` to it.
/// In `args`, `env`, and `cwd`, it expands `${PLUGIN_ROOT}`, and
/// `${PLUGIN_DATA}` to nothing, because only a plugin of the user's has a
/// data directory. It expands nothing else.
pub fn project_plugin_servers(
    config: &[u8],
    format: Format,
    plugin: &str,
    directory: &str,
) -> Vec<(String, Value)> {
    let expand = |value: Value| match value {
        Value::String(text) => {
            Value::String((text.replace("${PLUGIN_DATA}", "")).replace("${PLUGIN_ROOT}", directory))
        }
        other => other,
    };
    let mut servers = servers_in(config, Some(plugin), format);
    if format == Format::AgentPlugins {
        servers = (servers.into_iter())
            .filter_map(|(name, server)| Some((name, from_mcp_json(&server, directory)?)))
            .collect();
    }
    for (_, server) in &mut servers {
        let Value::Object(members) = server else {
            continue;
        };
        if !members.iter().any(|(key, _)| key == "command") {
            continue;
        }
        let mut cwd = Value::String(directory.to_owned());
        let mut env = Value::Object(Vec::new());
        for (key, value) in mem::take(members) {
            match (key.as_str(), value) {
                ("cwd", value) => {
                    cwd = match expand(value) {
                        Value::String(below) => {
                            let below = Path::new(directory).join(below);
                            Value::String(below.to_string_lossy().into_owned())
                        }
                        other => other,
                    };
                }
                ("env", value) => env = value,
                ("args", Value::Array(args)) => {
                    let args = args.into_iter().map(expand).collect();
                    members.push((key, Value::Array(args)));
                }
                (_, value) => members.push((key, value)),
            }
        }
        if let Value::Object(variables) = &mut env {
            variables.retain(|(name, _)| name != "PLUGIN_ROOT");
            for (_, value) in variables.iter_mut() {
                *value = expand(mem::replace(value, Value::Null));
            }
            let root = Value::String(directory.to_owned());
            variables.push(("PLUGIN_ROOT".to_owned(), root));
        }
        members.push(("cwd".to_owned(), cwd));
        members.push(("env".to_owned(), env));
    }
    servers
}

/// `server`, from the `mcp.json` of the plugin at `directory`, as an
/// `mcp_config.json` has it, or `None`, if Antigravity 1.5.30 doesn't start
/// it. Antigravity reads only the keys here, so a `disabled` counts for
/// nothing.
fn from_mcp_json(server: &Value, directory: &str) -> Option<Value> {
    let text = |key| (server.get(key).and_then(Value::as_str)).filter(|text| !text.is_empty());
    let (key, value, others): (_, _, &[&str]) = match text("type")? {
        "stdio" => {
            let command = text("command").filter(|command| mcp::bare_or_inside(command))?;
            let command = match command.strip_prefix("./") {
                Some(below) => format!("{directory}/{}", without_dots(below)),
                None => command.to_owned(),
            };
            ("command", command, &["args", "env", "cwd"])
        }
        "streamable-http" => ("serverUrl", text("url")?.to_owned(), &["headers"]),
        _ => return None,
    };
    let mut members = vec![(key.to_owned(), Value::String(value))];
    for &key in others {
        let value = server.get(key).cloned();
        members.extend(value.map(|value| (key.to_owned(), value)));
    }
    Some(Value::Object(members))
}

/// The relative `path` with no part that is empty, `.`, or `..`, by its parts
/// alone, as Antigravity gives a command's path to the command.
fn without_dots(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()),
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// What starts the `$schema` of a file of any Agent Plugins version.
const AGENT_PLUGINS: &str = "https://agent-plugins.org/schemas/";

/// A project's plugin, as Antigravity 1.5.30 loads it.
#[derive(Debug, PartialEq, Eq)]
pub struct ProjectPlugin {
    /// What its manifest gives, or else the name of its directory. Of a
    /// project's plugins with the same one, Antigravity loads only the first.
    pub name: String,
    /// The format of the file at its root that has its servers.
    pub servers: Format,
}

/// The plugin in the directory `folder`, from `manifest`, the contents of the
/// first of Antigravity's three manifests that it has, or `None`, if
/// Antigravity 1.5.30 doesn't load it. It loads none whose manifest says it is
/// disabled, or has the `$schema` of an Agent Plugins version other than
/// 1.0.0. Unlike `extensions::plugin::read`, it ignores any other `$schema`,
/// and which of the three the manifest is.
pub fn project_plugin(manifest: &[u8], folder: &str) -> Option<ProjectPlugin> {
    let manifest = read(manifest, Format::Antigravity)?;
    let schema = manifest.get("$schema").and_then(Value::as_str);
    let servers = match schema.is_some_and(|schema| schema.starts_with(AGENT_PLUGINS)) {
        true => Format::AgentPlugins,
        false => Format::Antigravity,
    };
    let disabled = manifest.get("disabled");
    let loads = matches!(disabled, None | Some(Value::Null | Value::Bool(false)))
        && (servers == Format::Antigravity || schema == Some(SCHEMA));
    let name = match manifest.get("name") {
        None | Some(Value::Null) => "",
        Some(name) => name.as_str()?,
    };
    let name = if name.is_empty() { folder } else { name };
    loads.then(|| ProjectPlugin {
        name: name.to_owned(),
        servers,
    })
}

/// What sorts `path` as Antigravity 1.5.30 sorts the directories of a
/// workspace, by their `file` URLs. Go writes each byte of a path there but
/// these as `%` and two hex digits, which sort as the byte does.
pub fn url_order(path: &[u8]) -> Vec<(u8, u8)> {
    let kept = |byte: u8| byte.is_ascii_alphanumeric() || b"$&+,-./:;=@_~".contains(&byte);
    (path.iter())
        .map(|&byte| if kept(byte) { (byte, 0) } else { (b'%', byte) })
        .collect()
}

/// Whether Antigravity 1.5.30 offers the model the tools of `server`, a value
/// that [`named_servers`] gives. It starts one whose `disabled` is true, as
/// `agy mcp disable` sets it, but offers none of its tools.
pub fn server_offered(server: &Value) -> bool {
    server.get("disabled") != Some(&Value::Bool(true))
}

/// `config`, the contents of an `mcp_config.json`, with `servers` after its
/// own. None, if Antigravity reads no object there, or its `mcpServers` isn't
/// one.
pub fn with_servers(config: &[u8], servers: Vec<(String, Value)>) -> Option<Vec<u8>> {
    let Some(Value::Object(mut members)) = mcp_file(config, Format::Antigravity) else {
        return None;
    };
    match members.iter_mut().find(|(key, _)| key == "mcpServers") {
        Some((_, Value::Object(own))) => own.extend(servers),
        _ => members.push(("mcpServers".to_owned(), Value::Object(servers))),
    }
    Some(json::text(&Value::Object(members), json::Layout::Indented).into_bytes())
}

/// The directory of each plugin that `config`, the contents of Antigravity's
/// `config.json`, turns off. Antigravity 1.5.30 starts no server of those, and
/// only a `false` turns one off. `agy plugin disable` writes it, and so does
/// Antigravity itself, before it starts any server, for a plugin whose
/// manifest says it is disabled.
pub fn plugins_off(config: &[u8]) -> Vec<String> {
    let config = json::object(config, usize::MAX).ok();
    let plugins = config.as_ref().and_then(|config| config.get("plugins"));
    (plugins.and_then(Value::as_object).into_iter().flatten())
        .filter(|(_, plugin)| plugin.get("enabled") == Some(&Value::Bool(false)))
        .map(|(name, _)| name.clone())
        .collect()
}

/// What each side of a session sends a driver, and what that sends.
pub trait Drive {
    /// What a message from the host sends.
    fn host_message(&mut self, message: &[u8]) -> Vec<Out>;
    /// What the end of the host's input sends.
    fn host_ended(&mut self) -> Vec<Out>;
    /// What the harness's output sends, in whatever parts it comes.
    fn harness_output(&mut self, output: &[u8]) -> Vec<Out>;
    /// What the end of the harness's process sends, once all of its output
    /// has been read.
    fn harness_ended(&mut self) -> Vec<Out> {
        Vec::new()
    }
    /// What the end of the wait that [`Out::Await`] asked for sends.
    fn servers_started(&mut self) -> Vec<Out> {
        Vec::new()
    }
}

/// The driver that `driver` names, for a session whose working directory
/// is `cwd`, and what it sends first.
pub fn start(driver: Driver, cwd: &str) -> (Box<dyn Drive>, Vec<Out>) {
    match driver {
        Driver::PassThrough(config) => {
            let (driver, sent) = PassThrough::new(cwd, config);
            (Box::new(driver), sent)
        }
        Driver::Claude => {
            let (driver, sent) = Claude::new();
            (Box::new(driver), sent)
        }
        Driver::Codex => {
            let (driver, sent) = Codex::new(cwd);
            (Box::new(driver), sent)
        }
    }
}

/// What a driver sends, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// A line for the harness's standard input, with its line feed.
    Harness(Vec<u8>),
    /// A message for the host, with no line feed.
    Host(Vec<u8>),
    /// The model that the harness reported as the session started.
    Model(String),
    /// Call [`Drive::servers_started`] once the harness has made a
    /// directory for each server that these name, or [`SERVERS_WITHIN`]
    /// from now, whichever comes first.
    Await(Servers),
    /// The session couldn't open, for this reason, and the harness's input
    /// ends.
    Failed(String),
    /// The harness's input ends.
    End,
}

/// The driver for a harness that speaks ACP itself.
pub struct PassThrough {
    stage: Stage,
    cwd: String,
    config: PassThroughConfig,
    /// The next ID assigned to a driver-initiated request during setup.
    next_id: i64,
    /// Whether the driver has already sent `authenticate`.
    authenticated: bool,
    /// Authentication methods advertised as `type: "terminal"` in `initialize`.
    terminal_auth: Vec<String>,
    /// What the host sent before the harness's session opened, in order.
    held: Vec<Vec<u8>>,
    /// The IDs of the host's prompts that the harness hasn't answered.
    prompts: Vec<Id>,
    /// The IDs of the harness's permission requests that the host hasn't
    /// answered.
    asked: Vec<Id>,
    lines: Lines,
    /// Whether the host's input has ended.
    ended: bool,
}

enum Stage {
    /// `initialize` waits for its answer.
    Initializing { id: i64 },
    /// `authenticate` waits for its answer.
    Authenticating { id: i64 },
    /// `session/new` waits for its answer.
    Opening { id: i64 },
    /// `session/set_mode` waits for its answer.
    SettingMode {
        id: i64,
        session_id: String,
        config_options: Vec<ConfigOption>,
    },
    /// `session/set_config_option` waits for its answer, with the next index
    /// in `config.config_options` to consider afterward.
    SettingOption {
        id: i64,
        session_id: String,
        next_option: usize,
    },
    /// The harness's session would be open, with this ID, and the model it
    /// reported, but waits for its servers to start.
    Starting {
        session_id: String,
        model: Option<String>,
    },
    /// The harness's session is open, with this ID.
    Open(String),
    /// Setup failed with ACP's `AUTH_REQUIRED` before any host prompt arrived;
    /// the first prompt gets that error and ends the session, as does the end
    /// of the host's input.
    SignedOut { message: String, why: String },
    /// The session couldn't open.
    Failed,
}

impl PassThrough {
    /// A driver for a session whose working directory is `cwd`, configured by
    /// `config`, and what it sends first.
    pub fn new(cwd: &str, config: PassThroughConfig) -> (PassThrough, Vec<Out>) {
        let mut driver = PassThrough {
            stage: Stage::Failed,
            cwd: cwd.to_owned(),
            config,
            next_id: 0,
            authenticated: false,
            terminal_auth: Vec::new(),
            held: Vec::new(),
            prompts: Vec::new(),
            asked: Vec::new(),
            lines: Lines::new(),
            ended: false,
        };
        let id = driver.next_request_id();
        driver.stage = Stage::Initializing { id };
        (
            driver,
            initialize_line(id).map(Out::Harness).into_iter().collect(),
        )
    }

    fn next_request_id(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
}

impl Drive for PassThrough {
    fn host_message(&mut self, message: &[u8]) -> Vec<Out> {
        let session = match &self.stage {
            Stage::Open(session) => session.clone(),
            Stage::Initializing { .. }
            | Stage::Authenticating { .. }
            | Stage::Opening { .. }
            | Stage::SettingMode { .. }
            | Stage::SettingOption { .. }
            | Stage::Starting { .. } => {
                self.held.push(message.to_vec());
                return Vec::new();
            }
            Stage::SignedOut { .. } => {
                if let Ok(Message::Request {
                    id,
                    request: Request::Prompt { .. },
                }) = acp::read(message)
                {
                    let Stage::SignedOut { message, why } =
                        std::mem::replace(&mut self.stage, Stage::Failed)
                    else {
                        unreachable!();
                    };
                    let mut sent: Vec<Out> = auth_refusal(id, &message).into_iter().collect();
                    sent.push(Out::Failed(why));
                    return sent;
                }
                return Vec::new();
            }
            Stage::Failed => return Vec::new(),
        };
        let sent = match acp::read(message) {
            Ok(Message::Request {
                id,
                request: Request::Prompt { prompt, .. },
            }) => {
                let prompt = Message::Request {
                    id: id.clone(),
                    request: Request::Prompt {
                        session_id: session,
                        prompt,
                    },
                };
                match to_harness(&prompt) {
                    Some(sent) => {
                        self.prompts.push(id);
                        Some(sent)
                    }
                    None => to_host(&refusal(
                        id,
                        Error::INVALID_REQUEST,
                        "the prompt is longer than ACP allows, once it names the harness's session",
                    )),
                }
            }
            Ok(Message::Notification(Notification::Cancel { .. })) => {
                let cancel = Notification::Cancel {
                    session_id: session,
                };
                to_harness(&Message::Notification(cancel))
            }
            Ok(Message::Response { id, result }) => {
                let asked = self.asked.iter().position(|asked| *asked == id);
                asked.and_then(|at| {
                    self.asked.remove(at);
                    to_harness(&Message::Response { id, result })
                })
            }
            _ => None,
        };
        sent.into_iter().collect()
    }

    /// The end of the harness's input, at once, or once its session opens
    /// and what the host sent reaches it. A session that can't open has
    /// ended the harness's input already, and a harness that never answers
    /// keeps its input until the host stops the run.
    fn host_ended(&mut self) -> Vec<Out> {
        self.ended = true;
        match &self.stage {
            Stage::Open(_) => vec![Out::End],
            Stage::SignedOut { .. } => {
                let Stage::SignedOut { why, .. } =
                    std::mem::replace(&mut self.stage, Stage::Failed)
                else {
                    unreachable!();
                };
                vec![Out::Failed(why)]
            }
            Stage::Initializing { .. }
            | Stage::Authenticating { .. }
            | Stage::Opening { .. }
            | Stage::SettingMode { .. }
            | Stage::SettingOption { .. }
            | Stage::Starting { .. }
            | Stage::Failed => Vec::new(),
        }
    }

    fn harness_output(&mut self, output: &[u8]) -> Vec<Out> {
        let lines = self.lines.split_checked(output).into_iter();
        lines
            .flat_map(|line| match line {
                Ok(line) => self.message(&line),
                Err(outline) => self.unread(&outline, Unread::Long),
            })
            .collect()
    }

    fn harness_ended(&mut self) -> Vec<Out> {
        match &self.stage {
            Stage::SignedOut { .. } => {
                let Stage::SignedOut { why, .. } =
                    std::mem::replace(&mut self.stage, Stage::Failed)
                else {
                    unreachable!();
                };
                vec![Out::Failed(why)]
            }
            Stage::Initializing { .. }
            | Stage::Authenticating { .. }
            | Stage::Opening { .. }
            | Stage::SettingMode { .. }
            | Stage::SettingOption { .. }
            | Stage::Starting { .. }
            | Stage::Open(_)
            | Stage::Failed => Vec::new(),
        }
    }

    fn servers_started(&mut self) -> Vec<Out> {
        match std::mem::replace(&mut self.stage, Stage::Failed) {
            Stage::Starting { session_id, model } => self.finish_open(session_id, model),
            stage => {
                self.stage = stage;
                Vec::new()
            }
        }
    }
}

impl PassThrough {
    /// Whether the harness has named the session that an update is about, in
    /// its answer to `session/new`, and the session can still open or has.
    fn named(&self) -> bool {
        match self.stage {
            Stage::SettingMode { .. }
            | Stage::SettingOption { .. }
            | Stage::Starting { .. }
            | Stage::Open(_) => true,
            Stage::Initializing { .. }
            | Stage::Authenticating { .. }
            | Stage::Opening { .. }
            | Stage::SignedOut { .. }
            | Stage::Failed => false,
        }
    }

    /// What a message from the harness that can't be read, as `why` says,
    /// sends, whose [`Outline`] is `outline`: the status of the tool call that
    /// it updates, what [`refuse_unread`] answers a request, or what
    /// [`PassThrough::unread_answer`] makes of an answer.
    fn unread(&mut self, outline: &[u8], why: Unread) -> Vec<Out> {
        let outline = &whole_pairs(outline);
        let sent = match acp::read(outline) {
            Ok(
                ref message @ Message::Notification(Notification::Update {
                    update:
                        SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                            status: Some(_), ..
                        }),
                    ..
                }),
            ) if self.named() => to_host(message),
            _ => match unread_envelope(outline) {
                Some(Envelope::Request { id, method, .. }) => refuse_unread(id, &method, why),
                Some(Envelope::Response { id, .. }) => return self.unread_answer(id, why),
                Some(Envelope::Notification { .. }) | None => None,
            },
        };
        sent.into_iter().collect()
    }

    /// What the harness's answer to the request `id` sends when it can't be
    /// read, as `why` says: one to a request of the driver's own fails the
    /// session, and one to a prompt of the host's reaches the host as an error,
    /// as SPEC.md's `Messages` says.
    fn unread_answer(&mut self, id: Id, why: Unread) -> Vec<Out> {
        let (expected, method) = match &self.stage {
            Stage::Initializing { id } => (*id, Method::Initialize),
            Stage::Authenticating { id } => (*id, Method::Authenticate),
            Stage::Opening { id } => (*id, Method::NewSession),
            Stage::SettingMode { id, .. } => (*id, Method::SetMode),
            Stage::SettingOption { id, .. } => (*id, Method::SetConfigOption),
            Stage::Open(_) => {
                let asked = self.take_prompt(&id);
                let sent = asked.then(|| to_host(&answer_unread(id, why)));
                return sent.flatten().into_iter().collect();
            }
            Stage::Starting { .. } | Stage::SignedOut { .. } | Stage::Failed => return Vec::new(),
        };
        if id != Id::Number(expected) {
            return Vec::new();
        }
        self.bad_answer(method.name(), Err(Invalid(format!("it {why}"))))
    }

    /// Takes the host's prompt `id` off those that the harness hasn't
    /// answered, and says whether it was one.
    fn take_prompt(&mut self, id: &Id) -> bool {
        let at = self.prompts.iter().position(|prompt| prompt == id);
        at.map(|at| self.prompts.remove(at)).is_some()
    }

    /// What one message from the harness sends.
    fn message(&mut self, bytes: &[u8]) -> Vec<Out> {
        let open = matches!(self.stage, Stage::Open(_));
        let line = whole_pairs(bytes);
        let read = acp::read(&line);
        if read == Err(Refusal::NotJson)
            && let Some(outline) = self.lines.too_deep(&line)
        {
            return self.unread(&outline, Unread::Deep);
        }
        if matches!((&read, &line), (Err(Refusal::Repeated(_)), Cow::Owned(_))) {
            return self.unread(&self.lines.outline(&line).end(), Unread::Halves);
        }
        let sent = match read {
            Ok(Message::Response { id, result }) => return self.answered(&line, id, result),
            Ok(Message::Notification(Notification::Update { .. })) if self.named() => {
                Some(Out::Host(line.into_owned()))
            }
            Ok(Message::Request {
                id,
                request: Request::RequestPermission(asked),
            }) if open => {
                if self.config.reject_permissions {
                    let outcome = (asked
                        .options
                        .iter()
                        .find(|option| option.kind == OptionKind::RejectOnce))
                    .or_else(|| {
                        asked
                            .options
                            .iter()
                            .find(|option| option.kind == OptionKind::RejectAlways)
                    })
                    .map_or(Outcome::Cancelled, |option| {
                        Outcome::Selected(option.id.clone())
                    });
                    to_harness(&Message::Response {
                        id: id.clone(),
                        result: Ok(Answer::RequestPermission(outcome).value()),
                    })
                    .or_else(|| {
                        to_harness(&Message::Response {
                            id,
                            result: Ok(Answer::RequestPermission(Outcome::Cancelled).value()),
                        })
                    })
                } else {
                    self.asked.push(id);
                    Some(Out::Host(line.into_owned()))
                }
            }
            other => refuse_unexpected(other).and_then(|msg| to_harness(&msg)),
        };
        sent.into_iter().collect()
    }

    /// What the harness's answer to a request sends: an answer to one of
    /// the driver's own goes on with the session's start, and one to a
    /// prompt of the host's goes to the host as it is.
    fn answered(&mut self, bytes: &[u8], id: Id, result: Result<Value, Error>) -> Vec<Out> {
        match (&self.stage, id) {
            (Stage::Initializing { id: expected }, Id::Number(got)) if got == *expected => {
                match result.map(|result| Answer::read(Method::Initialize, &result)) {
                    Ok(Ok(Answer::Initialize {
                        protocol_version: VERSION,
                        auth_methods,
                        ..
                    })) => {
                        let (terminal_auth, authenticate) = check_initialize_auth(
                            &auth_methods,
                            self.config.auth_method.as_deref(),
                        );
                        self.terminal_auth = terminal_auth;
                        if let Some(method_id) = authenticate {
                            self.authenticate(method_id)
                        } else {
                            self.open()
                        }
                    }
                    Ok(Ok(Answer::Initialize {
                        protocol_version, ..
                    })) => self.fail(format!(
                        "the harness speaks ACP version {protocol_version}, not {VERSION}"
                    )),
                    Ok(answer) => self.bad_answer("initialize", answer),
                    Err(error) => self.setup_error(error, "the harness refused initialize"),
                }
            }
            (Stage::Authenticating { id: expected }, Id::Number(got)) if got == *expected => {
                match result.map(|result| Answer::read(Method::Authenticate, &result)) {
                    Ok(Ok(Answer::Authenticate)) => self.open(),
                    Ok(answer) => self.bad_answer("authenticate", answer),
                    Err(error) => self.setup_error(error, "the harness refused authenticate"),
                }
            }
            (Stage::Opening { id: expected }, Id::Number(got)) if got == *expected => {
                match result.map(|result| Answer::read(Method::NewSession, &result)) {
                    Ok(Ok(Answer::NewSession {
                        session_id,
                        modes,
                        config_options,
                    })) => {
                        if let Some(mode_id) = self.config.mode.clone()
                            && modes.as_ref().is_some_and(|modes| {
                                modes.available_modes.iter().any(|mode| mode.id == mode_id)
                            })
                        {
                            self.set_mode(session_id, mode_id, config_options)
                        } else {
                            self.set_next_option(session_id, 0, config_options)
                        }
                    }
                    Ok(answer) => self.bad_answer("session/new", answer),
                    Err(error)
                        if fallback_auth(
                            &error,
                            self.authenticated,
                            self.config.auth_method.as_deref(),
                            &self.terminal_auth,
                        )
                        .is_some() =>
                    {
                        let method_id = self
                            .config
                            .auth_method
                            .clone()
                            .expect("fallback_auth checked auth_method");
                        self.authenticate(method_id)
                    }
                    Err(error) => {
                        let signed_out = error.code == Error::AUTH_REQUIRED
                            || self.matches_signed_out_error(&error);
                        self.finish_setup_error(
                            error,
                            "the harness couldn't start a session",
                            signed_out,
                        )
                    }
                }
            }
            (Stage::SettingMode { id: expected, .. }, Id::Number(got)) if got == *expected => {
                let Stage::SettingMode {
                    session_id,
                    config_options,
                    ..
                } = std::mem::replace(&mut self.stage, Stage::Failed)
                else {
                    unreachable!();
                };
                match result.map(|result| Answer::read(Method::SetMode, &result)) {
                    Ok(Ok(Answer::SetMode)) => self.set_next_option(session_id, 0, config_options),
                    Ok(answer) => self.bad_answer("session/set_mode", answer),
                    Err(error) => self.setup_error(error, "the harness refused session/set_mode"),
                }
            }
            (Stage::SettingOption { id: expected, .. }, Id::Number(got)) if got == *expected => {
                let Stage::SettingOption {
                    session_id,
                    next_option,
                    ..
                } = std::mem::replace(&mut self.stage, Stage::Failed)
                else {
                    unreachable!();
                };
                match result.map(|result| Answer::read(Method::SetConfigOption, &result)) {
                    Ok(Ok(Answer::SetConfigOption { config_options })) => {
                        self.set_next_option(session_id, next_option, config_options)
                    }
                    Ok(answer) => self.bad_answer("session/set_config_option", answer),
                    Err(error) => {
                        self.setup_error(error, "the harness refused session/set_config_option")
                    }
                }
            }
            (Stage::Open(_), id) => match self.take_prompt(&id) {
                true => self.prompt_answer(bytes, id, result),
                false => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// Sends `authenticate` for `method_id`.
    fn authenticate(&mut self, method_id: String) -> Vec<Out> {
        self.authenticated = true;
        let id = self.next_request_id();
        match authenticate_line(id, method_id) {
            Some(line) => {
                self.stage = Stage::Authenticating { id };
                vec![Out::Harness(line)]
            }
            None => self.fail("the authentication method is longer than ACP allows".to_owned()),
        }
    }

    /// Asks the harness for a session in the working directory.
    fn open(&mut self) -> Vec<Out> {
        let id = self.next_request_id();
        let open = Message::Request {
            id: Id::Number(id),
            request: Request::NewSession(NewSession {
                cwd: self.cwd.clone(),
                mcp_servers: Vec::new(),
                additional_directories: Vec::new(),
                system_prompt: None,
                agent: None,
                network: Vec::new(),
                share: true,
            }),
        };
        match to_harness(&open) {
            Some(sent) => {
                self.stage = Stage::Opening { id };
                vec![sent]
            }
            None => self.fail("the working directory is longer than ACP allows".to_owned()),
        }
    }

    /// Sends `session/set_mode` for `mode_id`.
    fn set_mode(
        &mut self,
        session_id: String,
        mode_id: String,
        config_options: Vec<ConfigOption>,
    ) -> Vec<Out> {
        let id = self.next_request_id();
        let request = Message::Request {
            id: Id::Number(id),
            request: Request::SetMode {
                session_id: session_id.clone(),
                mode_id,
            },
        };
        match to_harness(&request) {
            Some(sent) => {
                self.stage = Stage::SettingMode {
                    id,
                    session_id,
                    config_options,
                };
                vec![sent]
            }
            None => self.fail("the session mode is longer than ACP allows".to_owned()),
        }
    }

    /// Sends `session/set_config_option` for the next adapter-requested option
    /// from `start` onward that matches an offered select option in
    /// `config_options`, or opens the session once none remain.
    fn set_next_option(
        &mut self,
        session_id: String,
        start: usize,
        config_options: Vec<ConfigOption>,
    ) -> Vec<Out> {
        let next = self
            .config
            .config_options
            .iter()
            .enumerate()
            .skip(start)
            .find_map(|(index, setting)| {
                let offered = config_options
                    .iter()
                    .find(|option| matches_setting(option, &setting.key))?;
                Some((index, offered.id.clone(), setting.value.clone()))
            });
        let Some((index, config_id, value)) = next else {
            let model = config_options.iter().find_map(ConfigOption::model);
            return self.start(session_id, model.map(str::to_owned));
        };
        let id = self.next_request_id();
        let request = Message::Request {
            id: Id::Number(id),
            request: Request::SetConfigOption {
                session_id: session_id.clone(),
                config_id,
                value: ConfigOptionValue::Select(value),
            },
        };
        match to_harness(&request) {
            Some(sent) => {
                self.stage = Stage::SettingOption {
                    id,
                    session_id,
                    next_option: index + 1,
                };
                vec![sent]
            }
            None => self.fail("the configuration option is longer than ACP allows".to_owned()),
        }
    }

    /// Opens the session, or waits for its servers first when the adapter
    /// names them.
    fn start(&mut self, session_id: String, model: Option<String>) -> Vec<Out> {
        match self.config.servers.clone() {
            Some(servers) => {
                self.stage = Stage::Starting { session_id, model };
                vec![Out::Await(servers)]
            }
            None => self.finish_open(session_id, model),
        }
    }

    /// Marks the session open, reports `model`, the final `model`
    /// configuration option, before any prompt, and flushes held host
    /// messages.
    fn finish_open(&mut self, session_id: String, model: Option<String>) -> Vec<Out> {
        self.stage = Stage::Open(session_id);
        let mut sent: Vec<Out> = model.map(Out::Model).into_iter().collect();
        let held = std::mem::take(&mut self.held);
        sent.extend(held.iter().flat_map(|message| self.host_message(message)));
        sent.extend(self.ended.then_some(Out::End));
        sent
    }

    /// Whether `error`'s `data.errorName` matches the adapter-configured
    /// [`PassThroughConfig::signed_out_error`].
    fn matches_signed_out_error(&self, error: &Error) -> bool {
        let Some(expected) = self.config.signed_out_error.as_deref() else {
            return false;
        };
        error
            .data
            .as_ref()
            .and_then(|data| data.get("errorName"))
            .and_then(Value::as_str)
            == Some(expected)
    }

    /// Handles a JSON-RPC error during setup: an `AUTH_REQUIRED` error reports
    /// the session as not signed in, and any other error fails the session.
    fn setup_error(&mut self, error: Error, prefix: &str) -> Vec<Out> {
        let signed_out = error.code == Error::AUTH_REQUIRED;
        self.finish_setup_error(error, prefix, signed_out)
    }

    /// Finishes a setup error as signed-out when `signed_out` is true, or as a
    /// general failure otherwise.
    fn finish_setup_error(&mut self, error: Error, prefix: &str, signed_out: bool) -> Vec<Out> {
        let why = format!("{prefix}: {}", error.message);
        if signed_out {
            self.signed_out(error.message, why)
        } else {
            self.fail(why)
        }
    }

    fn bad_answer(&mut self, method: &str, answer: Result<Answer, Invalid>) -> Vec<Out> {
        let why = answer.err().map(|why| why.0).unwrap_or_default();
        self.fail(format!(
            "the harness's answer to {method} isn't ACP's: {why}"
        ))
    }

    /// Reports an `AUTH_REQUIRED` setup refusal: any held prompts immediately
    /// receive `Error::AUTH_REQUIRED` and the session fails; if no prompt has
    /// arrived yet (and the host hasn't ended), waits in `Stage::SignedOut` so
    /// the first prompt receives `Error::AUTH_REQUIRED`.
    fn signed_out(&mut self, message: String, why: String) -> Vec<Out> {
        let held = std::mem::take(&mut self.held);
        let mut saw_prompt = false;
        let mut sent = Vec::new();
        for bytes in held {
            if let Ok(Message::Request {
                id,
                request: Request::Prompt { .. },
            }) = acp::read(&bytes)
            {
                saw_prompt = true;
                sent.extend(auth_refusal(id, &message));
            }
        }
        if saw_prompt || self.ended {
            self.stage = Stage::Failed;
            sent.push(Out::Failed(why));
            return sent;
        }
        self.stage = Stage::SignedOut { message, why };
        Vec::new()
    }

    fn fail(&mut self, why: String) -> Vec<Out> {
        self.stage = Stage::Failed;
        self.held.clear();
        vec![Out::Failed(why)]
    }

    /// Forwards a `session/prompt` response, mapping top-level ACP `usage`
    /// into `_meta["ap/usage"]` when `_meta["ap/usage"]` isn't already set.
    fn prompt_answer(&self, bytes: &[u8], id: Id, result: Result<Value, Error>) -> Vec<Out> {
        let Ok(value) = result else {
            return vec![Out::Host(bytes.to_vec())];
        };
        let Ok((Answer::Prompt { stop_reason }, meta)) =
            Answer::read_with_meta(Method::Prompt, &value)
        else {
            return vec![Out::Host(bytes.to_vec())];
        };
        if meta.usage.is_some() {
            return vec![Out::Host(bytes.to_vec())];
        }
        let Some(usage) = value.get("usage").and_then(acp_turn_usage) else {
            return vec![Out::Host(bytes.to_vec())];
        };
        answer_with_usage(id, Ok(stop_reason), Some(usage))
            .map_or_else(|| vec![Out::Host(bytes.to_vec())], |out| vec![out])
    }
}

/// Maps an ACP `PromptResponse.usage` object into [`TurnUsage`] per
/// `SPEC.md#ap-trace`. Handles inclusive counts (`totalTokens == inputTokens +
/// outputTokens`), exclusive counts (such as OpenCode, where `totalTokens`
/// adds cached and thought tokens on top of `inputTokens` and `outputTokens`),
/// and mixed conventions (such as inclusive `inputTokens` with exclusive
/// `outputTokens`). Zero breakdown counts are omitted.
fn acp_turn_usage(value: &Value) -> Option<TurnUsage> {
    let input = value.get("inputTokens").and_then(acp::uint);
    let cached_read = value.get("cachedReadTokens").and_then(acp::uint);
    let cached_write = value.get("cachedWriteTokens").and_then(acp::uint);
    let output = value.get("outputTokens").and_then(acp::uint);
    let thought = value.get("thoughtTokens").and_then(acp::uint);
    let total = value.get("totalTokens").and_then(acp::uint);
    if input.is_none()
        && cached_read.is_none()
        && cached_write.is_none()
        && output.is_none()
        && thought.is_none()
    {
        return None;
    }
    let cr = cached_read.unwrap_or(0);
    let cw = cached_write.unwrap_or(0);
    let th = thought.unwrap_or(0);
    let cache = cr.checked_add(cw);
    let input_with_cache = input.and_then(|i| i.checked_add(cache?));
    let output_with_thought = output.and_then(|o| o.checked_add(th));
    let fallback = || {
        let norm_input = input.and_then(|i| {
            if cache.is_none_or(|c| i < c) {
                i.checked_add(cache?)
            } else {
                Some(i)
            }
        });
        let norm_output = output.and_then(|o| if o < th { o.checked_add(th) } else { Some(o) });
        (norm_input, norm_output)
    };
    let (input_tokens, output_tokens) = match (input, output, total) {
        (Some(i), Some(o), Some(t))
            if i.checked_add(o) == Some(t) && cache.is_some_and(|c| i >= c) && o >= th =>
        {
            (Some(i), Some(o))
        }
        (Some(i), Some(o), Some(t)) => {
            if let (Some(ic), Some(ot)) = (input_with_cache, output_with_thought)
                && ic.checked_add(ot) == Some(t)
            {
                (Some(ic), Some(ot))
            } else if cache.is_some_and(|c| i >= c)
                && output_with_thought.and_then(|ot| i.checked_add(ot)) == Some(t)
            {
                (Some(i), output_with_thought)
            } else if o >= th && input_with_cache.and_then(|ic| ic.checked_add(o)) == Some(t) {
                (input_with_cache, Some(o))
            } else {
                fallback()
            }
        }
        _ => fallback(),
    };
    reported(TurnUsage {
        input_tokens,
        cached_read_tokens: cached_read,
        cached_write_tokens: cached_write,
        output_tokens,
        thought_tokens: thought,
    })
}

/// The counts that say something, if any do. Harnesses write 0 for a part of
/// `inputTokens` or `outputTokens` that the model left out, and for every
/// count when they asked it nothing.
pub(crate) fn reported(mut usage: TurnUsage) -> Option<TurnUsage> {
    if usage.cached_read_tokens == Some(0) {
        usage.cached_read_tokens = None;
    }
    if usage.cached_write_tokens == Some(0) {
        usage.cached_write_tokens = None;
    }
    if usage.thought_tokens == Some(0) {
        usage.thought_tokens = None;
    }
    // A part is never more than its whole, so these two say if any count is.
    let any = |count: Option<u64>| count.is_some_and(|count| count > 0);
    (any(usage.input_tokens) || any(usage.output_tokens)).then_some(usage)
}

/// Encodes an `AUTH_REQUIRED` refusal for the host, falling back to a short
/// message if `message` would push the response past [`MAX_MESSAGE`].
fn auth_refusal(id: Id, message: &str) -> Option<Out> {
    to_host(&refusal(id.clone(), Error::AUTH_REQUIRED, message)).or_else(|| {
        to_host(&refusal(
            id,
            Error::AUTH_REQUIRED,
            "authentication required",
        ))
    })
}

/// Whether `option` is a `select` option matching `key` by ID or category.
fn matches_setting(option: &ConfigOption, key: &ConfigKey) -> bool {
    if !matches!(option.kind, ConfigOptionKind::Select { .. }) {
        return false;
    }
    match key {
        ConfigKey::Id(id) => option.id == *id,
        ConfigKey::Category(category) => option.category.as_deref() == Some(category.as_str()),
    }
}

/// A harness's output, cut into lines. Of a line longer than an ACP message
/// it keeps only the [`Outline`], so what a driver holds of a line has a
/// limit.
pub(crate) struct Lines {
    /// What a long line's outline holds.
    outlined: Outlined,
    /// The output since its last line feed, unless `long` has it.
    line: Vec<u8>,
    /// What is kept of the line since that line feed, once it is too long.
    long: Option<Outline>,
}

impl Lines {
    /// The lines of a harness that speaks ACP itself. The outline of one says
    /// whether it is a request, and which one, or what it answers, and that
    /// of a tool call's update is one with only the call's ID and status.
    pub(crate) fn new() -> Lines {
        Lines::holding(Outlined::Levels(&[
            &["jsonrpc", "id", "method", "params"],
            &["sessionId", "update"],
            &["sessionUpdate", "toolCallId", "status"],
        ]))
    }

    /// Lines whose outlines hold the members that `names` has, down to
    /// [`MAX_OUTLINE_DEPTH`].
    pub(crate) fn outlining(names: &'static [&'static str]) -> Lines {
        Lines::holding(Outlined::Anywhere(names))
    }

    fn holding(outlined: Outlined) -> Lines {
        Lines {
            outlined,
            line: Vec::new(),
            long: None,
        }
    }

    /// Each line that `output` ends in stream order, without its line feed:
    /// `Ok(line)` for lines up to [`MAX_MESSAGE`] bytes, and at the exact
    /// position of each longer one, `Err` with its outline, as
    /// [`Outline::end`] gives it.
    pub(crate) fn split_checked(&mut self, mut output: &[u8]) -> Vec<Result<Vec<u8>, Vec<u8>>> {
        let mut lines = Vec::new();
        while !output.is_empty() {
            let end = output.iter().position(|byte| *byte == b'\n');
            let (part, rest) = output.split_at(end.unwrap_or(output.len()));
            if self.long.is_none() && self.line.len() + part.len() > MAX_MESSAGE {
                let mut long = Outline::new(self.outlined);
                long.read(&mem::take(&mut self.line));
                self.long = Some(long);
            }
            match &mut self.long {
                Some(long) => long.read(part),
                None => self.line.extend_from_slice(part),
            }
            output = rest;
            if let Some((_, rest)) = output.split_first() {
                output = rest;
                lines.push(match self.long.take() {
                    Some(long) => Err(long.end()),
                    None => Ok(mem::take(&mut self.line)),
                });
            }
        }
        lines
    }

    /// The message in `line`, which isn't too long for one, or `Err` with its
    /// outline if it nests too deep to read. Any other line is `None` if it
    /// isn't a JSON object, or names a member twice, as ACP's reader takes no
    /// such message.
    pub(crate) fn read(&self, line: &[u8]) -> Result<Option<Value>, Vec<u8>> {
        if let Ok(message) = json::object(line, MAX_MESSAGE) {
            return Ok(message.repeated().is_none().then_some(message));
        }
        self.too_deep(line).map_or(Ok(None), Err)
    }

    /// The outline of `line`, which isn't too long for a message, if it nests
    /// too deep to read.
    fn too_deep(&self, line: &[u8]) -> Option<Vec<u8>> {
        let outline = self.outline(line);
        (outline.deepest > json::MAX_DEPTH).then(|| outline.end())
    }

    /// The outline of `line`.
    pub(crate) fn outline(&self, line: &[u8]) -> Outline {
        let mut outline = Outline::new(self.outlined);
        outline.read(line);
        outline
    }
}

/// `json` with U+FFFD for each `\u` escape that is half of a surrogate pair
/// without the other, as JavaScript's `toWellFormed` gives it.
/// `JSON.stringify` writes such a half only as an escape.
pub(crate) fn whole_pairs(json: &[u8]) -> Cow<'_, [u8]> {
    let unit = |json: &[u8], at: usize| {
        let digits = json.get(at..at + 6)?.strip_prefix(b"\\u")?;
        u32::from_str_radix(str::from_utf8(digits).ok()?, 16).ok()
    };
    let mut json = Cow::Borrowed(json);
    let mut at = 0;
    while let Some(next) = (json.get(at..)).and_then(|rest| rest.iter().position(|b| *b == b'\\')) {
        at += next;
        at += match (unit(&json, at), unit(&json, at + 6)) {
            (Some(0xd800..0xdc00), Some(0xdc00..0xe000)) => 12,
            (Some(0xd800..0xe000), _) => {
                json.to_mut()[at..at + 6].copy_from_slice(br"\ufffd");
                6
            }
            _ => 2,
        };
    }
    json
}

/// How long a name or a value in an outline may be, apart from an ID: as long
/// as the longest path that Linux takes, in its quotes.
const MAX_OUTLINED: usize = (4 << 10) + 2;

/// How deep the objects and arrays in an outline may nest, which is deeper than
/// any member that a driver names, and never too deep to read.
const MAX_OUTLINE_DEPTH: usize = 16;

/// How long an outline may be: an ID as long as a message, and as much again.
const MAX_OUTLINE: usize = 2 * MAX_MESSAGE;

/// Which members an [`Outline`] holds, in the line's own object and in what
/// those members hold.
#[derive(Clone, Copy)]
enum Outlined {
    /// Those with these names, down to [`MAX_OUTLINE_DEPTH`].
    Anywhere(&'static [&'static str]),
    /// Those with these names in the line's own object, then in the objects
    /// that those hold, and so on. It holds no array and nothing deeper, so
    /// whatever else a line has, its outline stays short, and its own members
    /// can be read.
    Levels(&'static [&'static [&'static str]]),
}

/// A line longer than [`MAX_MESSAGE`], read as it comes, or one that nests too
/// deep to read: its JSON with only the members that a driver names. It
/// doesn't check that the rest of the line is JSON.
pub(crate) struct Outline {
    outlined: Outlined,
    kept: Vec<u8>,
    /// Whether each object or array that the next byte is in is an object,
    /// from the line's own, up to the first that the outline leaves out.
    open: Vec<bool>,
    /// How many objects and arrays the next byte is in from there on.
    left_out: usize,
    /// The most objects and arrays that any byte so far was in.
    deepest: usize,
    /// Whether the next byte is in a string, and whether a `\` escapes it.
    quoted: bool,
    escaped: bool,
    /// Which member that `outlined` names the next byte is in, once its name
    /// has ended.
    member: Option<&'static str>,
    /// What has come of the name or the value that the next byte is in, unless
    /// that is an object or an array, or `None` once it is too long to keep.
    token: Option<Vec<u8>>,
    /// Whether the outline would be longer than [`MAX_OUTLINE`], which leaves
    /// nothing of the line.
    over: bool,
}

impl Outline {
    fn new(outlined: Outlined) -> Outline {
        Outline {
            outlined,
            kept: Vec::new(),
            open: Vec::new(),
            left_out: 0,
            deepest: 0,
            quoted: false,
            escaped: false,
            member: None,
            token: Some(Vec::new()),
            over: false,
        }
    }

    fn read(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            match byte {
                _ if self.over => return,
                _ if self.quoted => {
                    self.quoted = self.escaped || byte != b'"';
                    self.escaped = !self.escaped && byte == b'\\';
                    self.hold(byte);
                }
                b'"' => {
                    self.quoted = true;
                    self.hold(byte);
                }
                b'{' | b'[' => {
                    if self.left_out == 0 && self.wanted() && self.enters(byte) {
                        self.keep(&[byte]);
                        self.open.push(byte == b'{');
                        self.member = None;
                    } else {
                        self.left_out += 1;
                    }
                    self.deepest = self.deepest.max(self.open.len() + self.left_out);
                }
                b'}' | b']' if self.left_out > 0 => self.left_out -= 1,
                b'}' | b']' => {
                    self.end_value();
                    // One that ends nothing is left out: `keep` counts only
                    // what is open.
                    if self.open.pop().is_some() && !self.over {
                        self.kept.push(byte);
                    }
                }
                _ if self.left_out > 0 => {}
                b',' => self.end_value(),
                b':' => {
                    let name = self.token.replace(Vec::new());
                    let name = name.and_then(|name| json::parse(str::from_utf8(&name).ok()?));
                    let name = name.as_ref().and_then(Value::as_str);
                    let names = match self.outlined {
                        Outlined::Anywhere(names) => names,
                        Outlined::Levels(levels) => {
                            let level = self.open.len().checked_sub(1);
                            level
                                .and_then(|at| levels.get(at))
                                .copied()
                                .unwrap_or_default()
                        }
                    };
                    self.member = (names.iter().copied()).find(|member| name == Some(*member));
                }
                b' ' | b'\t' | b'\r' => {}
                _ => self.hold(byte),
            }
        }
    }

    /// Whether the outline holds the value that comes next: the line's own, an
    /// array's, or a named member's.
    fn wanted(&self) -> bool {
        self.member.is_some() || self.open.last() != Some(&true)
    }

    /// Whether the outline holds what is in the object or array that `byte`
    /// starts.
    fn enters(&self, byte: u8) -> bool {
        match self.outlined {
            Outlined::Anywhere(_) => self.open.len() < MAX_OUTLINE_DEPTH,
            Outlined::Levels(levels) => byte == b'{' && self.open.len() < levels.len(),
        }
    }

    /// Adds `byte` to the token, unless the outline leaves out what it is in.
    fn hold(&mut self, byte: u8) {
        let max = match self.member {
            Some("id" | "request_id") => MAX_MESSAGE,
            _ => MAX_OUTLINED,
        };
        if self.left_out == 0
            && let Some(token) = &mut self.token
        {
            match token.len() < max {
                true => token.push(byte),
                false => self.token = None,
            }
        }
    }

    /// Adds `value`, or the start of one, to the outline, after its name.
    fn keep(&mut self, value: &[u8]) {
        if !matches!(self.kept.last(), None | Some(b'{' | b'[')) {
            self.kept.push(b',');
        }
        if let Some(member) = self.member {
            self.kept.extend(format!("\"{member}\":").bytes());
        }
        self.kept.extend(value);
        // What is open still has to end, and `value` may open one more.
        if self.kept.len() + self.open.len() >= MAX_OUTLINE {
            self.over = true;
            self.kept = Vec::new();
        }
    }

    /// Ends the value that the last byte was in, if it was in one that isn't
    /// an object or an array. One too long to keep becomes an empty array,
    /// which nothing takes for what it was. A method that long is one that
    /// nobody knows, so it becomes an empty string, which is as good.
    fn end_value(&mut self) {
        let value = self.token.replace(Vec::new());
        if self.wanted() {
            match (value, self.member) {
                (Some(value), _) if value.is_empty() => {}
                (Some(value), _) => self.keep(&value),
                (None, Some("method")) => self.keep(b"\"\""),
                (None, _) => self.keep(b"[]"),
            }
        }
        self.member = None;
    }

    /// The outline, once the line has ended. It is empty if it would be too
    /// long.
    pub(crate) fn end(self) -> Vec<u8> {
        self.kept
    }
}

/// The message whose [`Outline`] is `outline`, unless it names a member twice,
/// as ACP's reader takes no such message.
pub(crate) fn outlined(outline: &[u8]) -> Option<Value> {
    let message = json::object(outline, usize::MAX).ok()?;
    message.repeated().is_none().then_some(message)
}

/// `message` encoded as a newline-terminated JSON-RPC line for an ACP server,
/// or `None` if it is too long to write.
pub(crate) fn encode_line(message: &Message) -> Option<Vec<u8>> {
    let mut line = message.write().ok()?.into_bytes();
    line.push(b'\n');
    Some(line)
}

/// `message` as a line for the harness, or nothing if it is too long to
/// write.
fn to_harness(message: &Message) -> Option<Out> {
    encode_line(message).map(Out::Harness)
}

/// `message` for the host, or nothing if it is too long to write.
pub(crate) fn to_host(message: &Message) -> Option<Out> {
    Some(Out::Host(message.write().ok()?.into_bytes()))
}

/// The error that answers the request `id`.
pub(crate) fn refusal(id: Id, code: i32, why: &str) -> Message {
    let error = Error {
        code,
        message: why.to_owned(),
        data: None,
    };
    Message::Response {
        id,
        result: Err(error),
    }
}

/// Why a message can't be read, or written, as a whole.
#[derive(Clone, Copy)]
enum Unread {
    /// It is longer than [`MAX_MESSAGE`].
    Long,
    /// It nests deeper than [`json::MAX_DEPTH`].
    Deep,
    /// [`whole_pairs`] leaves it with a name twice.
    Halves,
}

impl fmt::Display for Unread {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Unread::Long => write!(f, "is longer than {MAX_MESSAGE} bytes"),
            Unread::Deep => {
                let most = json::MAX_DEPTH;
                write!(f, "nests more than {most} arrays and objects deep")
            }
            Unread::Halves => {
                let halves = "half of a surrogate pair";
                write!(f, "has two names that differ only in {halves}")
            }
        }
    }
}

/// What answers the host's request `id` in place of an answer that can't be
/// passed on, as `why` says.
fn answer_unread(id: Id, why: Unread) -> Message {
    refusal(id, Error::INTERNAL, &format!("the answer {why}"))
}

/// The message from the harness that can't be read, and whose [`Outline`] is
/// `outline`, as far as JSON-RPC says. The outline has none of an answer's
/// result or error, so one with an ID and no method is taken for an answer,
/// whose result here is `null`.
fn unread_envelope(outline: &[u8]) -> Option<Envelope> {
    let Ok(Value::Object(mut members)) = json::object(outline, usize::MAX) else {
        return None;
    };
    members.push(("result".to_owned(), Value::Null));
    Envelope::read(Value::Object(members)).ok()
}

/// What answers the harness's request `id` for `method` when it can't be read,
/// as `why` says: a no to a permission request, as SPEC.md's `Messages` says,
/// and an error to any other. Nothing, if its ID leaves an answer no room.
fn refuse_unread(id: Id, method: &str, why: Unread) -> Option<Out> {
    to_harness(&match method == Method::RequestPermission.name() {
        true => Message::Response {
            id,
            result: Ok(Answer::RequestPermission(Outcome::Cancelled).value()),
        },
        false => refusal(id, Error::INVALID_REQUEST, &format!("the message {why}")),
    })
}

/// Builds a JSON-RPC error response for an unexpected incoming request or
/// invalid message carrying a request ID.
pub(crate) fn refuse_unexpected(parsed: Result<Message, Refusal>) -> Option<Message> {
    match parsed {
        Ok(Message::Request { id, request }) => {
            let why = format!("ap doesn't answer {}", request.method().name());
            Some(refusal(id, Error::METHOD_NOT_FOUND, &why))
        }
        Err(Refusal::UnknownMethod {
            id: Some(id),
            method,
        }) => {
            let why = format!("ap doesn't answer {method}");
            Some(refusal(id, Error::METHOD_NOT_FOUND, &why))
        }
        Err(Refusal::Invalid {
            id: Some(id), why, ..
        }) => Some(refusal(id, Error::INVALID_PARAMS, &why.0)),
        _ => None,
    }
}

/// Encodes an ACP `initialize` request with ID `id`.
pub(crate) fn initialize_line(id: i64) -> Option<Vec<u8>> {
    encode_line(&Message::Request {
        id: Id::Number(id),
        request: Request::Initialize {
            protocol_version: VERSION,
        },
    })
}

/// Encodes an ACP `authenticate` request with ID `id` and `method_id`.
pub(crate) fn authenticate_line(id: i64, method_id: String) -> Option<Vec<u8>> {
    encode_line(&Message::Request {
        id: Id::Number(id),
        request: Request::Authenticate { method_id },
    })
}

/// Extracts terminal auth method IDs and the non-terminal `configured` method
/// advertised by `initialize`, if present.
pub(crate) fn check_initialize_auth(
    auth_methods: &[acp::AuthMethod],
    configured: Option<&str>,
) -> (Vec<String>, Option<String>) {
    let terminal_auth = auth_methods
        .iter()
        .filter(|method| method.terminal)
        .map(|method| method.id.clone())
        .collect();
    let authenticate = configured
        .filter(|id| {
            auth_methods
                .iter()
                .any(|method| !method.terminal && method.id == *id)
        })
        .map(str::to_owned);
    (terminal_auth, authenticate)
}

/// Returns the configured non-terminal authentication method when a request
/// fails with `AUTH_REQUIRED` before authentication has run.
pub(crate) fn fallback_auth<'a>(
    error: &Error,
    authenticated: bool,
    configured: Option<&'a str>,
    terminal_auth: &[String],
) -> Option<&'a str> {
    if error.code == Error::AUTH_REQUIRED && !authenticated {
        configured.filter(|id| !terminal_auth.iter().any(|t| t == id))
    } else {
        None
    }
}

/// What a translating driver sends, with nothing more for the harness once
/// it has sent [`Out::End`].
#[derive(Default)]
pub(crate) struct Closing {
    closed: bool,
}

impl Closing {
    /// `sent`, without what would reach the harness once its input has
    /// ended.
    pub(crate) fn pass(&mut self, sent: Vec<Out>) -> Vec<Out> {
        let open = |out: &Out| {
            let kept = !self.closed || matches!(out, Out::Host(_) | Out::Model(_));
            self.closed |= matches!(out, Out::End);
            kept
        };
        sent.into_iter().filter(open).collect()
    }
}

/// What one block of a prompt reaches a translating driver's harness as:
/// text, a link's address, or a file's text, inside a tag that names it.
pub(crate) fn prompt_text(content: &Content) -> String {
    match content {
        Content::Text(said) => said.clone(),
        Content::Link { uri, .. } | Content::Resource(Resource::Blob { uri, .. }) => uri.clone(),
        Content::Resource(Resource::Text { uri, text, .. }) => {
            format!("<context ref=\"{uri}\">\n{text}\n</context>")
        }
    }
}

/// The answer to the prompt `id`.
pub(crate) fn answer(id: Id, stopped: Result<StopReason, Error>) -> Option<Out> {
    answer_with_usage(id, stopped, None)
}

/// The answer to the prompt `id`, carrying `usage` under `_meta["ap/usage"]`
/// when `stopped` is `Ok` and `usage` has at least one token count. An error
/// that is too long to write is one that says so instead.
pub(crate) fn answer_with_usage(
    id: Id,
    stopped: Result<StopReason, Error>,
    usage: Option<TurnUsage>,
) -> Option<Out> {
    let usage = usage.filter(|usage| !usage.is_empty());
    let result = match stopped {
        Ok(stop_reason) => {
            let answer = Answer::Prompt { stop_reason };
            let meta = TranscriptMeta {
                usage,
                ..TranscriptMeta::default()
            };
            Ok(answer
                .value_with_meta(&meta)
                .unwrap_or_else(|_| answer.value()))
        }
        Err(error) => Err(error),
    };
    let short = result
        .is_err()
        .then(|| answer_unread(id.clone(), Unread::Long));
    to_host(&Message::Response { id, result }).or_else(|| to_host(&short?))
}

/// A session's update, for the host.
pub(crate) fn update(update: SessionUpdate) -> Option<Out> {
    to_host(&Message::Notification(Notification::Update {
        session_id: String::new(),
        update,
    }))
}

/// A tool call's update, or, if that is too long for a message, the same
/// with no content and no input.
pub(crate) fn call_update(call: SessionUpdate) -> Option<Out> {
    let bare = match &call {
        SessionUpdate::ToolCall(call) => SessionUpdate::ToolCall(ToolCall {
            content: Vec::new(),
            raw_input: None,
            ..call.clone()
        }),
        SessionUpdate::ToolCallUpdate(call) => SessionUpdate::ToolCallUpdate(ToolCallUpdate {
            content: call.content.as_ref().map(|_| Vec::new()),
            raw_input: None,
            ..call.clone()
        }),
        other => other.clone(),
    };
    update(call).or_else(|| update(bare))
}

/// The options of a harness's question about a tool call: allow it once,
/// always too if `always`, or reject it.
pub(crate) fn options(always: bool) -> Vec<PermissionOption> {
    let option = |kind: OptionKind, name: &str| PermissionOption {
        id: kind.name().to_owned(),
        name: name.to_owned(),
        kind,
    };
    let mut options = vec![option(OptionKind::AllowOnce, "Allow")];
    if always {
        options.push(option(OptionKind::AllowAlways, "Always allow"));
    }
    options.push(option(OptionKind::RejectOnce, "Reject"));
    options
}

/// The request `id` that asks the host about the tool call `call`, or
/// nothing if it is too long for a message, or nests too deep for one. The
/// harness then gets a no, because the client can't see what it would allow.
pub(crate) fn ask(id: i64, call: ToolCallUpdate, options: Vec<PermissionOption>) -> Option<Out> {
    to_host(&Message::Request {
        id: Id::Number(id),
        request: Request::RequestPermission(RequestPermission {
            session_id: String::new(),
            tool_call: call,
            options,
        }),
    })
}

/// The kind of the option that the host's answer `result` to a question
/// chose, if it chose one.
pub(crate) fn chosen(result: Result<Value, Error>) -> Option<OptionKind> {
    let chosen = result.map(|result| Answer::read(Method::RequestPermission, &result));
    match chosen {
        Ok(Ok(Answer::RequestPermission(Outcome::Selected(option)))) => {
            OptionKind::from_name(&option)
        }
        _ => None,
    }
}

/// `value` as a line for a translating driver's harness, or nothing if it
/// nests too deep to write.
pub(crate) fn json_line(value: &Value) -> Option<Out> {
    let line = json::line(value)?;
    Some(Out::Harness(format!("{line}\n").into_bytes()))
}

/// A JSON object with `members`, in order.
pub(crate) fn object(members: Vec<(&str, Value)>) -> Value {
    let members = members.into_iter();
    Value::Object(
        members
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

pub(crate) fn text(text: &str) -> Value {
    Value::String(text.to_owned())
}

/// The string that `value` holds as `key`, if it is one.
pub(crate) fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outline_has_a_limit_whatever_a_harness_writes() {
        let nested = "[".repeat(MAX_OUTLINE - 1);
        for (start, repeated) in [
            ("", "}"),
            ("", "["),
            (&nested, "]"),
            ("[", "[],"),
            ("{\"id\":[", "1,"),
        ] {
            let mut outline = Outline::new(Outlined::Anywhere(&["id"]));
            outline.read(start.as_bytes());
            let part = repeated.repeat(4096 / repeated.len());
            for _ in 0..=2 * MAX_OUTLINE / part.len() {
                outline.read(part.as_bytes());
            }
            let kept = outline.end().len();
            assert!(kept <= MAX_OUTLINE, "{kept} of {repeated}");
        }
    }

    #[test]
    fn closing_keeps_host_and_model_outputs_after_end_and_drops_harness_writes() {
        let mut closing = Closing::default();
        let kept = closing.pass(vec![
            Out::Harness(b"first\n".to_vec()),
            Out::End,
            Out::Harness(b"dropped\n".to_vec()),
            Out::Model("claude-opus-5-5".to_owned()),
            Out::Host(b"msg".to_vec()),
            Out::End,
        ]);
        assert_eq!(
            kept,
            vec![
                Out::Harness(b"first\n".to_vec()),
                Out::End,
                Out::Model("claude-opus-5-5".to_owned()),
                Out::Host(b"msg".to_vec()),
            ]
        );
    }
}
