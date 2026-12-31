//! Reads the MCP servers that a source declares in its `.mcp.json` or
//! `mcp.json`, as SPEC.md's `MCP` says, and as each format's publisher
//! writes them. Each was read on 2026-11-28:
//!
//! - Claude Code's `.mcp.json`, in <https://code.claude.com/docs/en/mcp.md>
//!   and <https://code.claude.com/docs/en/plugins/components.md>.
//! - Agent Plugins 1.0.0's `mcp.json`, in §7.2 and §9 of
//!   <https://github.com/agentplugins/agent-plugins-spec/blob/v1.0.0/spec/1.0.0.md>
//!   and its `schemas/1.0.0/mcp.schema.json`, at tag `v1.0.0`.
//! - Codex, which reads `mcp.json` as Agent Plugins does, in
//!   <https://developers.openai.com/plugins/build/plugins.md>, and allows an
//!   `extensions` object in each of its servers.
//! - Codex's `.mcp.json`, read on 2026-12-01 in
//!   `codex-rs/codex-mcp/src/plugin_config.rs` and
//!   `codex-rs/config/src/mcp_types.rs` in openai/codex, at commit
//!   ae78265f08244e7543e783f217a8b07102653208.
//! - An Antigravity plugin's `mcp_config.json`, as Antigravity 1.5.30's
//!   `agy plugin validate` reads it: `command` for a stdio server, and
//!   `serverUrl` or `url` for a Streamable HTTP one.
//!
//! A value is kept as written, so `${VAR}` is left for the harness to expand
//! in the guest. Every byte comes from a stranger, so the reader takes no
//! more than [`MAX_FILE`] bytes, and refuses what readers could read in
//! different ways, such as a name that appears twice in one object.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};

use crate::json::{self, Value};

/// The most bytes a file may have. JSON's reader holds about 30 times what
/// it reads at most, so this bounds what reading one allocates.
pub const MAX_FILE: usize = 256 * 1024;

/// The value of an Agent Plugins 1.0.0 `mcp.json`'s `$schema`.
pub const SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";

/// The environment variables that Agent Plugins sets itself.
const RESERVED: [&str; 2] = ["PLUGIN_ROOT", "PLUGIN_DATA"];

/// A format of MCP configuration, named by its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Claude Code's `.mcp.json`.
    ClaudeCode,
    /// Agent Plugins 1.0's `mcp.json`.
    AgentPlugins,
    /// Codex's `.mcp.json`, for a plugin read from
    /// `.codex-plugin/plugin.json`.
    Codex,
    /// An Antigravity plugin's `mcp_config.json`.
    Antigravity,
}

impl Format {
    /// The file at a source's root that holds this format.
    pub fn file(self) -> &'static str {
        match self {
            Format::ClaudeCode | Format::Codex => ".mcp.json",
            Format::AgentPlugins => "mcp.json",
            Format::Antigravity => "mcp_config.json",
        }
    }

    fn other(self) -> Format {
        match self {
            Format::ClaudeCode | Format::Codex | Format::Antigravity => Format::AgentPlugins,
            Format::AgentPlugins => Format::ClaudeCode,
        }
    }
}

/// One MCP server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub name: String,
    pub transport: Transport,
    pub by_name: ByName,
}

/// What a server gets by the name of a variable in the guest, which only
/// Codex's `.mcp.json` has keys for: `env_vars`, `env_http_headers`, and
/// `bearer_token_env_var`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ByName {
    /// The variables in the transport's `env`, or the names of its `headers`,
    /// that came from such a key. Each value there is `${VAR}`, or `Bearer
    /// ${VAR}` for a token, which reads the same variable.
    pub given: BTreeSet<String>,
    /// Each key with a variable that `${VAR}` can't name, or that Codex would
    /// read on another machine, and that variable, once each. The transport has
    /// none of them.
    pub missing: Vec<(&'static str, String)>,
}

impl ByName {
    /// `text` with the variable `name`, which `key` names, or `None` when it
    /// is missing.
    fn value(&mut self, key: &'static str, name: &str, text: &str) -> Option<String> {
        if agentfile::is_variable_name(name) {
            return Some(format!("{text}${{{name}}}"));
        }
        self.miss(key, name);
        None
    }

    fn miss(&mut self, key: &'static str, name: &str) {
        let missing = (key, name.to_string());
        if !self.missing.contains(&missing) {
            self.missing.push(missing);
        }
    }
}

/// How the harness reaches a server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    /// A process the harness starts. Only Agent Plugins and Codex have
    /// `cwd`.
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    /// MCP's Streamable HTTP.
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
    /// MCP's older HTTP with server-sent events.
    Sse {
        url: String,
        headers: BTreeMap<String, String>,
    },
    /// Claude Code's WebSocket transport.
    WebSocket {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug)]
pub enum Error {
    /// The source has neither file.
    NoFile,
    /// The file couldn't be read.
    Read { path: String, error: io::Error },
    /// The file breaks its format, in the server it names, if any.
    Invalid {
        path: String,
        server: Option<String>,
        problem: Problem,
    },
}

/// What is wrong with a file, or with one of its servers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The file is longer than [`MAX_FILE`].
    TooLong,
    NotJson,
    /// The file, or a server, isn't a JSON object.
    NotObject,
    /// A key's value isn't the kind of value it must be.
    Kind(&'static str),
    /// The server is declared twice.
    Twice,
    /// A key appears twice in one object, after the keys of the objects it
    /// is in, joined by `.`, from the server when it is in one, and from
    /// the file's root otherwise.
    Repeated(String),
    Missing(&'static str),
    /// A Claude Code server has a `url` but no `type`.
    NoType,
    /// The server's `type` names no transport that its format defines, or,
    /// in Codex's, not the one Codex reads the server as.
    Transport(String, Format),
    /// A Codex server has a key that Codex refuses in a server of the
    /// transport it reads, with that transport.
    Foreign(&'static str, &'static str),
    /// An Agent Plugins file's `$schema` isn't 1.0.0's, with the one it has.
    Schema(Option<String>),
    /// A key that Agent Plugins doesn't define where it appears.
    Unknown(String),
    /// An Agent Plugins `command` that isn't a bare name or a path inside
    /// the plugin.
    Command(String),
    /// A `cwd` that isn't one of its format's forms: in Agent Plugins, the
    /// specification's, and in Codex, a relative path inside the plugin.
    Cwd(String, Format),
    /// An Agent Plugins `env` that sets a variable the harness sets.
    Reserved(String),
    /// An Agent Plugins `url` that breaks the specification's rules.
    Url(String),
    /// An Agent Plugins header that isn't a valid HTTP field, or whose name
    /// came before in another case.
    Header(String),
}

impl From<json::Refusal> for Problem {
    fn from(refusal: json::Refusal) -> Problem {
        match refusal {
            json::Refusal::TooLong => Problem::TooLong,
            json::Refusal::NotJson => Problem::NotJson,
            json::Refusal::NotObject => Problem::NotObject,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoFile => write!(
                f,
                "the source has no `{}` and no `{}`",
                Format::ClaudeCode.file(),
                Format::AgentPlugins.file()
            ),
            Error::Read { path, error } => write!(f, "couldn't read {path}: {error}"),
            Error::Invalid {
                path,
                server: Some(server),
                problem: Problem::Twice,
            } => write!(f, "{path}: the server `{server}` {}", Problem::Twice),
            Error::Invalid {
                path,
                server: Some(server),
                problem,
            } => write!(f, "{path}: the server `{server}`: {problem}"),
            Error::Invalid {
                path,
                server: None,
                problem,
            } => write!(f, "{path}: {problem}"),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::TooLong => write!(f, "it is longer than {MAX_FILE} bytes"),
            Problem::NotJson => write!(f, "it isn't JSON"),
            Problem::NotObject => write!(f, "it isn't an object"),
            Problem::Kind(key) => {
                let kind = match *key {
                    "args" => "a list of text",
                    "env" | "headers" | "http_headers" | "env_http_headers" => "an object of text",
                    "mcpServers" | "extensions" => "an object",
                    "env_vars" => {
                        "a list of names, or of objects with a `name` and a `source` that is \
                         `local` or `remote`"
                    }
                    "enabled" | "disabled" => "true or false",
                    _ => "text",
                };
                write!(f, "`{key}` must be {kind}")
            }
            Problem::Twice => write!(f, "is declared twice"),
            Problem::Repeated(key) => write!(f, "`{key}` appears twice"),
            Problem::Missing(key) => write!(f, "it has no `{key}`"),
            Problem::NoType => write!(
                f,
                "it has a `url` but no `type`, so Claude Code reads it as a stdio server"
            ),
            Problem::Transport(kind, format) => {
                let known = match format {
                    Format::ClaudeCode => {
                        "the transports are `stdio`, `http` or `streamable-http`, `sse`, and `ws`"
                    }
                    Format::AgentPlugins => {
                        "the transports are `stdio`, `streamable-http`, and `sse`"
                    }
                    Format::Codex => {
                        "Codex reads a server with a `command` as `stdio`, and one with a `url` as \
                         `http`"
                    }
                    Format::Antigravity => "Antigravity reads no `type`",
                };
                write!(f, "`type` is `{kind}`, but {known}")
            }
            Problem::Foreign(key, transport) => write!(
                f,
                "`{key}` isn't a key of a `{transport}` server, so Codex refuses it"
            ),
            Problem::Schema(None) => write!(f, "its `$schema` isn't `{SCHEMA}`"),
            Problem::Schema(Some(schema)) => {
                write!(f, "its `$schema` is `{schema}`, not `{SCHEMA}`")
            }
            Problem::Unknown(key) => write!(f, "`{key}` isn't a key the format defines"),
            Problem::Command(command) => write!(
                f,
                "`command` is `{command}`, but it must be a bare name or a path inside the \
                 plugin that starts with `./`"
            ),
            Problem::Cwd(cwd, Format::Codex) => write!(
                f,
                "`cwd` is `{cwd}`, but it must be a relative path inside the plugin, with no `$`"
            ),
            Problem::Cwd(cwd, _) => write!(
                f,
                "`cwd` is `{cwd}`, but it must start with `./`, `${{PLUGIN_ROOT}}`, or \
                 `${{PLUGIN_DATA}}`, and stay inside it"
            ),
            Problem::Reserved(name) => {
                write!(f, "`env` sets `{name}`, which the harness sets itself")
            }
            Problem::Url(url) => write!(
                f,
                "`url` is `{url}`, but it must be an absolute HTTPS URL, or HTTP on loopback, \
                 with no user and no fragment"
            ),
            Problem::Header(name) => write!(
                f,
                "the header `{name}` isn't a valid HTTP field, or is named twice"
            ),
        }
    }
}

/// The servers that a source declares, whose files are `paths`, relative to
/// its root, with the format of the file they came from. A source with both
/// files is read from the one in `prefer`, the format the caller prefers.
/// Servers come in the file's order.
///
/// `open` opens a file, and no more than `MAX_FILE + 1` bytes of it are
/// read, so a file that is too long is never read as JSON.
pub fn find<'a, R: io::Read>(
    paths: impl IntoIterator<Item = &'a str>,
    prefer: Format,
    open: impl FnOnce(&str) -> io::Result<R>,
) -> Result<(Format, Vec<Server>), Error> {
    let (mut claude, mut plugins) = (false, false);
    for path in paths {
        claude |= path == Format::ClaudeCode.file();
        plugins |= path == Format::AgentPlugins.file();
    }
    let has = |format: &Format| match format {
        Format::ClaudeCode | Format::Codex => claude,
        Format::AgentPlugins => plugins,
        Format::Antigravity => false,
    };
    let format = [prefer, prefer.other()]
        .into_iter()
        .find(has)
        .ok_or(Error::NoFile)?;
    let path = format.file();
    let bytes = match open(path).and_then(|file| crate::bounded(file, MAX_FILE)) {
        Ok(bytes) => bytes,
        Err(error) => {
            let path = path.to_string();
            return Err(Error::Read { path, error });
        }
    };
    Ok((format, read_file(format, path, &bytes)?))
}

/// The servers in the file at `path`, written in `format`, whose bytes are
/// `bytes`.
pub(crate) fn read_file(format: Format, path: &str, bytes: &[u8]) -> Result<Vec<Server>, Error> {
    parse(format, bytes).map_err(|failure| invalid(path, failure))
}

/// The servers in `servers`, an object that a file at `path` holds inline,
/// written in `format`. Codex reads it as it reads a `.mcp.json`, as
/// `codex-rs/core-plugins/src/loader.rs` does at the commit above, so it may
/// wrap the servers in its own `mcpServers`.
pub(crate) fn read_inline(
    format: Format,
    path: &str,
    servers: &[(String, Value)],
) -> Result<Vec<Server>, Error> {
    let servers = match format {
        Format::Codex => servers_in(servers).map_err(|problem| invalid(path, (None, problem)))?,
        Format::ClaudeCode | Format::AgentPlugins | Format::Antigravity => servers,
    };
    entries(format, servers).map_err(|failure| invalid(path, failure))
}

fn invalid(path: &str, (server, problem): Failure) -> Error {
    Error::Invalid {
        path: path.to_string(),
        server,
        problem,
    }
}

/// A problem, and the server it is in, if any.
type Failure = (Option<String>, Problem);

fn parse(format: Format, bytes: &[u8]) -> Result<Vec<Server>, Failure> {
    let file = |problem| (None, problem);
    let value = json::object(bytes, MAX_FILE).map_err(|refusal| file(refusal.into()))?;
    let top = value.as_object().unwrap_or_default();
    // `ap` reads a top key's first value, and a harness may read its last.
    if let Some(key) = json::repeated(top) {
        return Err(file(Problem::Repeated(key.to_string())));
    }
    let servers = match format {
        Format::ClaudeCode | Format::Codex => servers_in(top).map_err(file)?,
        Format::Antigravity => servers_of(top).map_err(file)?,
        Format::AgentPlugins => {
            // The `$schema` says which rules the rest is read by.
            match value.get("$schema") {
                Some(Value::String(schema)) if schema == SCHEMA => {}
                Some(Value::String(schema)) => {
                    return Err(file(Problem::Schema(Some(schema.clone()))));
                }
                Some(_) => return Err(file(Problem::Kind("$schema"))),
                None => return Err(file(Problem::Schema(None))),
            }
            if let Some((key, _)) = top
                .iter()
                .find(|(key, _)| key != "$schema" && key != "mcpServers")
            {
                return Err(file(Problem::Unknown(key.clone())));
            }
            servers_of(top).map_err(file)?
        }
    };
    let servers = entries(format, servers)?;
    // A key twice where `ap` reads nothing, which a harness may read.
    match value.repeated() {
        Some(key) => Err(file(Problem::Repeated(key))),
        None => Ok(servers),
    }
}

/// The servers in `servers`, without those that are turned off, which are
/// still an error when they break `format`.
fn entries(format: Format, servers: &[(String, Value)]) -> Result<Vec<Server>, Failure> {
    let mut seen = BTreeSet::new();
    let mut kept = Vec::new();
    for (name, entry) in servers {
        let failed = |problem| (Some(name.clone()), problem);
        if !seen.insert(name.as_str()) {
            return Err(failed(Problem::Twice));
        }
        if let Some(key) = entry.repeated() {
            return Err(failed(Problem::Repeated(key)));
        }
        let mut by_name = ByName::default();
        let transport = match format {
            Format::ClaudeCode => claude_code(entry),
            Format::AgentPlugins => agent_plugins(entry),
            Format::Codex => codex(entry, &mut by_name),
            Format::Antigravity => antigravity(entry),
        }
        .map_err(failed)?;
        if !turned_off(format, entry).map_err(failed)? {
            kept.push(Server {
                name: name.clone(),
                transport,
                by_name,
            });
        }
    }
    Ok(kept)
}

/// Whether `entry` turns its server off, which only Codex and Antigravity
/// have a key for. Both read a `null` as no value.
fn turned_off(format: Format, entry: &Value) -> Result<bool, Problem> {
    let (key, off) = match format {
        Format::Codex => ("enabled", false),
        Format::Antigravity => ("disabled", true),
        Format::ClaudeCode | Format::AgentPlugins => return Ok(false),
    };
    match entry.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value == off),
        Some(_) => Err(Problem::Kind(key)),
    }
}

/// The servers in `top`, an object that Claude Code or Codex reads as the
/// servers themselves when it has no `mcpServers`.
fn servers_in(top: &[(String, Value)]) -> Result<&[(String, Value)], Problem> {
    match top.iter().any(|(key, _)| key == "mcpServers") {
        true => servers_of(top),
        false => Ok(top),
    }
}

fn servers_of(top: &[(String, Value)]) -> Result<&[(String, Value)], Problem> {
    let (_, servers) = (top.iter())
        .find(|(key, _)| key == "mcpServers")
        .ok_or(Problem::Missing("mcpServers"))?;
    servers.as_object().ok_or(Problem::Kind("mcpServers"))
}

/// A Claude Code server. A key the model has no place for, such as
/// `timeout` or `headersHelper`, is skipped.
fn claude_code(entry: &Value) -> Result<Transport, Problem> {
    entry.as_object().ok_or(Problem::NotObject)?;
    match text(entry, "type")?.as_deref() {
        None if entry.get("url").is_some() => Err(Problem::NoType),
        None | Some("stdio") => stdio(entry, None),
        Some("http" | "streamable-http") => {
            remote(entry, "headers").map(|(url, headers)| Transport::Http { url, headers })
        }
        Some("sse") => {
            remote(entry, "headers").map(|(url, headers)| Transport::Sse { url, headers })
        }
        Some("ws") => {
            remote(entry, "headers").map(|(url, headers)| Transport::WebSocket { url, headers })
        }
        Some(other) => Err(Problem::Transport(other.to_string(), Format::ClaudeCode)),
    }
}

/// An Agent Plugins server, which is one of the specification's closed
/// variants. Codex adds an `extensions` object to each, which is skipped.
fn agent_plugins(entry: &Value) -> Result<Transport, Problem> {
    let members = entry.as_object().ok_or(Problem::NotObject)?;
    let kind = text(entry, "type")?.ok_or(Problem::Missing("type"))?;
    let keys: &[&str] = match kind.as_str() {
        "stdio" => &["type", "command", "args", "env", "cwd", "extensions"],
        "streamable-http" | "sse" => &["type", "url", "headers", "extensions"],
        _ => return Err(Problem::Transport(kind, Format::AgentPlugins)),
    };
    if let Some((key, _)) = members
        .iter()
        .find(|(key, _)| !keys.contains(&key.as_str()))
    {
        return Err(Problem::Unknown(key.clone()));
    }
    if entry
        .get("extensions")
        .is_some_and(|value| value.as_object().is_none())
    {
        return Err(Problem::Kind("extensions"));
    }
    if kind == "stdio" {
        let cwd = text(entry, "cwd")?;
        let transport = stdio(entry, cwd)?;
        if let Transport::Stdio {
            command, env, cwd, ..
        } = &transport
        {
            if !bare_or_inside(command) {
                return Err(Problem::Command(command.clone()));
            }
            if let Some(cwd) = cwd.as_ref().filter(|cwd| !valid_cwd(cwd)) {
                return Err(Problem::Cwd(cwd.clone(), Format::AgentPlugins));
            }
            if let Some(name) = RESERVED.iter().find(|name| env.contains_key(**name)) {
                return Err(Problem::Reserved(name.to_string()));
            }
        }
        return Ok(transport);
    }
    let (url, headers) = remote(entry, "headers")?;
    if !valid_url(&url) {
        return Err(Problem::Url(url));
    }
    let mut seen = BTreeSet::new();
    if let Some(name) = headers.iter().find_map(|(name, value)| {
        let fresh = seen.insert(name.to_ascii_lowercase());
        (!fresh || !valid_header(name, value)).then_some(name)
    }) {
        return Err(Problem::Header(name.clone()));
    }
    Ok(match kind.as_str() {
        "sse" => Transport::Sse { url, headers },
        _ => Transport::Http { url, headers },
    })
}

/// A Codex server. Codex drops `type`, and reads a server with a `command`
/// as stdio, and one with a `url` as Streamable HTTP, whose headers are
/// `http_headers`. A `type` that names another transport, or a key that
/// Codex refuses in a server of that transport, is refused. Codex reads a
/// `null` as no value. What a key gives by a variable's name goes in the
/// server's `env` or headers, and in `by_name`. Any other key but `enabled`,
/// which [`turned_off`] reads, is skipped, and its value isn't checked, as
/// Claude Code's reader skips keys such as `timeout`.
fn codex(entry: &Value, by_name: &mut ByName) -> Result<Transport, Problem> {
    let members = entry.as_object().ok_or(Problem::NotObject)?;
    let present = members.iter().filter(|(_, value)| *value != Value::Null);
    let entry = &Value::Object(present.cloned().collect());
    let set = |key: &str| match entry.get(key) {
        None => false,
        // Codex keeps an `oauth` only when it is an object with a key.
        Some(Value::Object(members)) if key == "oauth" => !members.is_empty(),
        Some(_) => key != "oauth",
    };
    let is_stdio = set("command");
    let (transport, kinds, refused): (_, &[&str], &[&'static str]) = match is_stdio {
        true => ("stdio", &["stdio"], &CODEX_NOT_STDIO),
        false => (
            "http",
            &["http", "streamable_http", "streamable-http"],
            &CODEX_NOT_HTTP,
        ),
    };
    if let Some(kind) = text(entry, "type")?.filter(|kind| !kinds.contains(&kind.as_str())) {
        return Err(Problem::Transport(kind, Format::Codex));
    }
    if let Some(key) = refused.iter().find(|key| set(key)) {
        return Err(Problem::Foreign(key, transport));
    }
    if !is_stdio {
        let (url, mut headers) = remote(entry, "http_headers")?;
        codex_headers(entry, &mut headers, by_name)?;
        return Ok(Transport::Http { url, headers });
    }
    // Codex reads a relative `cwd` from the plugin's root, which is what
    // Agent Plugins' `./` means.
    let cwd = match text(entry, "cwd")? {
        Some(cwd) if cwd.starts_with('/') || cwd.contains('$') || inside(&cwd).is_none() => {
            return Err(Problem::Cwd(cwd, Format::Codex));
        }
        Some(cwd) => Some(format!("./{}", cwd.strip_prefix("./").unwrap_or(&cwd))),
        None => None,
    };
    let mut transport = stdio(entry, cwd)?;
    if let Transport::Stdio { env, .. } = &mut transport {
        codex_variables(entry, env, by_name)?;
    }
    Ok(transport)
}

/// Puts the variables that `entry`'s `env_vars` names in `env`, unless `env`
/// sets them itself, which wins in Codex. An entry is a name, or an object with
/// a `name` and, if Codex is to read the variable on another machine, the
/// `source` `remote`, which Codex starts no local server with.
fn codex_variables(
    entry: &Value,
    env: &mut BTreeMap<String, String>,
    by_name: &mut ByName,
) -> Result<(), Problem> {
    const KEY: &str = "env_vars";
    let wrong = || Problem::Kind(KEY);
    let Some(variables) = entry.get(KEY) else {
        return Ok(());
    };
    for variable in variables.as_array().ok_or_else(wrong)? {
        let (name, source) = match variable {
            Value::String(name) => (name.as_str(), &Value::Null),
            Value::Object(members)
                if (members.iter()).all(|(key, _)| key == "name" || key == "source") =>
            {
                let name = variable.get("name").and_then(Value::as_str);
                let source = variable.get("source").unwrap_or(&Value::Null);
                (name.ok_or_else(wrong)?, source)
            }
            _ => return Err(wrong()),
        };
        let remote = match source {
            Value::Null => false,
            Value::String(source) if source == "local" => false,
            Value::String(source) if source == "remote" => true,
            _ => return Err(wrong()),
        };
        if env.contains_key(name) {
            continue;
        }
        if remote {
            by_name.miss(KEY, name);
        } else if let Some(value) = by_name.value(KEY, name, "") {
            by_name.missing.retain(|(_, missing)| missing != name);
            env.insert(name.to_string(), value);
            by_name.given.insert(name.to_string());
        }
    }
    Ok(())
}

/// Puts the headers that `entry`'s `env_http_headers` and
/// `bearer_token_env_var` give in `headers`, each in place of one with its name
/// in any case, as Codex does.
fn codex_headers(
    entry: &Value,
    headers: &mut BTreeMap<String, String>,
    by_name: &mut ByName,
) -> Result<(), Problem> {
    const HEADERS: &str = "env_http_headers";
    const TOKEN: &str = "bearer_token_env_var";
    let named = table(entry, HEADERS)?;
    let token = text(entry, TOKEN)?;
    let named = (named.iter()).map(|(header, name)| (HEADERS, header.as_str(), name, ""));
    let token = (token.iter()).map(|name| (TOKEN, "Authorization", name, "Bearer "));
    for (key, header, name, text) in named.chain(token) {
        if let Some(value) = by_name.value(key, name, text) {
            headers.retain(|other, _| !other.eq_ignore_ascii_case(header));
            (by_name.given).retain(|other| !other.eq_ignore_ascii_case(header));
            headers.insert(header.to_string(), value);
            by_name.given.insert(header.to_string());
        }
    }
    Ok(())
}

/// An Antigravity server, which has no `type`: one with a `command` is
/// stdio, and one with a `serverUrl` or `url` is Streamable HTTP. A key the
/// model has no place for, such as `timeoutSeconds`, is skipped.
fn antigravity(entry: &Value) -> Result<Transport, Problem> {
    entry.as_object().ok_or(Problem::NotObject)?;
    if entry.get("command").is_some() {
        let cwd = text(entry, "cwd")?;
        return stdio(entry, cwd);
    }
    let url = match (text(entry, "serverUrl")?, text(entry, "url")?) {
        (Some(url), _) | (None, Some(url)) => url,
        (None, None) => return Err(Problem::Missing("command")),
    };
    let headers = table(entry, "headers")?;
    Ok(Transport::Http { url, headers })
}

/// The keys that Codex refuses in a stdio server.
const CODEX_NOT_STDIO: [&str; 9] = [
    "url",
    "bearer_token_env_var",
    "bearer_token",
    "http_headers_helper",
    "http_headers",
    "env_http_headers",
    "oauth",
    "oauth_resource",
    "auth",
];

/// The keys that Codex refuses in a Streamable HTTP server.
const CODEX_NOT_HTTP: [&str; 5] = ["args", "env", "env_vars", "cwd", "bearer_token"];

fn stdio(entry: &Value, cwd: Option<String>) -> Result<Transport, Problem> {
    let args = match entry.get("args") {
        None => Vec::new(),
        Some(Value::Array(args)) => args
            .iter()
            .map(|arg| arg.as_str().map(str::to_string))
            .collect::<Option<_>>()
            .ok_or(Problem::Kind("args"))?,
        Some(_) => return Err(Problem::Kind("args")),
    };
    Ok(Transport::Stdio {
        command: text(entry, "command")?.ok_or(Problem::Missing("command"))?,
        args,
        env: table(entry, "env")?,
        cwd,
    })
}

/// A remote server's `url`, and its headers, from the key `headers`.
fn remote(
    entry: &Value,
    headers: &'static str,
) -> Result<(String, BTreeMap<String, String>), Problem> {
    let url = text(entry, "url")?.ok_or(Problem::Missing("url"))?;
    Ok((url, table(entry, headers)?))
}

/// The value of `key`, which must be text if it is there.
fn text(entry: &Value, key: &'static str) -> Result<Option<String>, Problem> {
    match entry.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(Problem::Kind(key)),
    }
}

/// The value of `key`, which must be an object of text if it is there.
fn table(entry: &Value, key: &'static str) -> Result<BTreeMap<String, String>, Problem> {
    let Some(value) = entry.get(key) else {
        return Ok(BTreeMap::new());
    };
    (value.as_object().ok_or(Problem::Kind(key))?.iter())
        .map(|(name, value)| match value {
            Value::String(value) => Ok((name.clone(), value.clone())),
            _ => Err(Problem::Kind(key)),
        })
        .collect()
}

/// A name with no `/`, or a path that starts with `./` and names a file
/// inside the plugin, as the specification's `command` must be.
pub fn bare_or_inside(command: &str) -> bool {
    match command.strip_prefix("./") {
        Some(path) => inside(path).is_some_and(|depth| depth > 0),
        None => !matches!(command, "" | "." | "..") && !command.contains('/'),
    }
}

/// One of the specification's three forms of `cwd`, staying inside the
/// directory it starts from.
fn valid_cwd(cwd: &str) -> bool {
    let path = match cwd.strip_prefix("./") {
        Some(path) => path,
        None => {
            let rest = ["${PLUGIN_ROOT}", "${PLUGIN_DATA}"]
                .iter()
                .find_map(|root| cwd.strip_prefix(root));
            match rest {
                Some("") => "",
                Some(rest) => match rest.strip_prefix('/') {
                    Some(path) => path,
                    None => return false,
                },
                None => return false,
            }
        }
    };
    inside(path).is_some()
}

/// How deep a relative path ends inside the directory it starts from, by
/// its parts alone, or `None` if it leaves it.
pub fn inside(path: &str) -> Option<usize> {
    let mut depth = 0usize;
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => depth = depth.checked_sub(1)?,
            _ => depth += 1,
        }
    }
    Some(depth)
}

/// An absolute HTTP or HTTPS URL, with no user and no fragment, that uses
/// HTTPS unless its host is `localhost` or a loopback address, as the
/// specification says. A space or a control character makes it no URL.
fn valid_url(url: &str) -> bool {
    if url.bytes().any(|b| b <= b' ' || b == 0x7f) || url.contains('#') {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let secure = scheme.eq_ignore_ascii_case("https");
    if !secure && !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    let authority = &rest[..rest.find(['/', '?']).unwrap_or(rest.len())];
    let (None, host, port) = agentfile::split_authority(authority) else {
        return false;
    };
    let port = match port {
        "" => true,
        port => port.strip_prefix(':').is_some_and(|digits| {
            digits.bytes().all(|b| b.is_ascii_digit()) && digits.parse::<u16>().is_ok()
        }),
    };
    let loopback = match host.strip_prefix('[') {
        Some(literal) => {
            let address = literal.strip_suffix(']').map(str::parse::<Ipv6Addr>);
            let Some(Ok(address)) = address else {
                return false;
            };
            address.is_loopback()
        }
        None => {
            let allowed = |b: u8| b.is_ascii_alphanumeric() || b"-._~%!$&'()*+,;=".contains(&b);
            if host.is_empty() || !host.bytes().all(allowed) {
                return false;
            }
            host.eq_ignore_ascii_case("localhost")
                || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
        }
    };
    port && (secure || loopback)
}

/// An HTTP field: a name that is a token, and a value of visible
/// characters, spaces, and tabs, with no space or tab at either end.
fn valid_header(name: &str, value: &str) -> bool {
    let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
    let visible = |b: u8| b == b'\t' || (b' '..0x7f).contains(&b) || b >= 0x80;
    let blank = |b: &u8| matches!(b, b' ' | b'\t');
    !name.is_empty()
        && name.bytes().all(token)
        && value.bytes().all(visible)
        && !value.as_bytes().first().is_some_and(blank)
        && !value.as_bytes().last().is_some_and(blank)
}
