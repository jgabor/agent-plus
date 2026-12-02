//! Renders a plugin that was written for another harness as a plugin in the
//! harness's own format, from SPEC.md's `PLUGIN` section: Claude Code's
//! `.claude-plugin/plugin.json`, or Codex's root `plugin.json` in the Agent
//! Plugins 1.0 format. The plugin's files stay where they are, so a script
//! that a server or a hook runs is still there, and the adapter takes out
//! each place the harness would read a component from that the neutral
//! model didn't read, and puts the model's components there instead.
//!
//! A component the harness has no equivalent for is a warning that names
//! it.

use agentfile::Harness;
use extensions::json::Value;
use extensions::mcp::{Server, Transport};
use extensions::plugin::{self, Format, LeftOut, Part, Plugin};

use super::{claude, reserved};

/// The places Claude Code reads a plugin's components from by default,
/// relative to the plugin, as
/// <https://code.claude.com/docs/en/plugins-reference.md> says, except
/// `bin`, which only adds to the Bash tool's `PATH` and may hold what a
/// server runs.
const CLAUDE_LOCATIONS: [&str; 11] = [
    "skills",
    "SKILL.md",
    "commands",
    "agents",
    "hooks/hooks.json",
    ".mcp.json",
    ".lsp.json",
    "output-styles",
    "workflows",
    "themes",
    "monitors/monitors.json",
];

/// The places Codex reads a plugin's components from when its manifest is
/// a root `plugin.json`, besides the manifest itself: its skills, its
/// servers, and `.codex-plugin/plugin.json`, which Codex reads apps and an
/// onboarding skill from when the manifest has no `extensions.com.openai`.
/// And `hooks/hooks.json`, where the format keeps hooks, though Codex
/// loads none from a plugin with a root `plugin.json`.
const CODEX_LOCATIONS: [&str; 4] = [
    "skills",
    "mcp.json",
    ".codex-plugin/plugin.json",
    "hooks/hooks.json",
];

/// The events Claude Code fires a hook on, as
/// <https://code.claude.com/docs/en/hooks.md> listed them on 2026-12-02.
const CLAUDE_EVENTS: [&str; 34] = [
    "SessionStart",
    "Setup",
    "UserPromptSubmit",
    "UserPromptExpansion",
    "PreSkillShellCommand",
    "PreToolUse",
    "PermissionRequest",
    "PermissionDenied",
    "PostToolUse",
    "PostToolUseFailure",
    "PostToolBatch",
    "Notification",
    "MessageDisplay",
    "SubagentStart",
    "SubagentStop",
    "TaskCreated",
    "TaskCompleted",
    "Stop",
    "StopFailure",
    "TeammateIdle",
    "InstructionsLoaded",
    "ConfigChange",
    "CwdChanged",
    "DirectoryAdded",
    "FileChanged",
    "WorktreeCreate",
    "WorktreeRemove",
    "PreCompact",
    "PostCompact",
    "PreModelSwitch",
    "PostModelSwitch",
    "Elicitation",
    "ElicitationResult",
    "SessionEnd",
];

/// The variables each harness sets for a plugin's servers and hooks: its
/// directory, and its data directory. Codex sets Agent Plugins' for a root
/// `plugin.json`'s servers.
const CLAUDE_VARIABLES: [&str; 2] = ["${CLAUDE_PLUGIN_ROOT}", "${CLAUDE_PLUGIN_DATA}"];
const AGENT_PLUGINS_VARIABLES: [&str; 2] = ["${PLUGIN_ROOT}", "${PLUGIN_DATA}"];

/// Whether a plugin read in `format` is in `harness`'s own format, so it is
/// installed as it is.
pub fn own(harness: Harness, format: Format) -> bool {
    matches!(
        (harness, format),
        (Harness::Claude, Format::ClaudeCode) | (Harness::Codex, Format::AgentPlugins)
    )
}

/// The warnings for `plugin`, in `harness`'s own format: its hooks, which
/// Codex loads none of from a root `plugin.json`.
pub fn own_warnings(harness: Harness, plugin: &Plugin) -> Vec<String> {
    (plugin.left_out.iter())
        .filter(|left_out| harness == Harness::Codex && left_out.part == Part::Hooks)
        .map(|left_out| left_out_warning(harness, &plugin.name, left_out))
        .collect()
}

/// What turns the files of a plugin written for another harness into a
/// plugin in `harness`'s own format.
#[derive(Debug, Default, PartialEq)]
pub struct Rendering {
    /// The directories to copy, each from where it is in the plugin as
    /// written to where it goes, both relative to the plugin. They are
    /// copied before anything is taken out.
    pub copied: Vec<(String, String)>,
    /// What to take out, relative to the plugin, each a file or a folder.
    pub removed: Vec<&'static str>,
    /// The files to write, relative to the plugin, with their content, once
    /// the rest is done.
    pub written: Vec<(&'static str, Vec<u8>)>,
    /// Each component the harness has no equivalent for, and each value the
    /// harness won't expand.
    pub warnings: Vec<String>,
}

/// Renders `plugin`, read in another harness's format, for `harness`, or
/// says why its name can't be the name of a plugin in `harness`'s format.
pub fn translate(harness: Harness, plugin: &Plugin) -> Result<Rendering, String> {
    let shown = reserved(harness).harness;
    let name = &plugin.name;
    let mut rendering = Rendering::default();
    for left_out in &plugin.left_out {
        (rendering.warnings).push(left_out_warning(harness, name, left_out));
    }
    rendering.copied = (plugin.skills.iter())
        .map(|skill| (skill.directory.clone(), format!("skills/{}", skill.name)))
        .collect();
    let mut servers = Vec::new();
    for server in &plugin.servers {
        let left_out = |why: String| {
            format!(
                "{why}, so `ap` leaves out the plugin `{name}`'s MCP server `{}`",
                server.name
            )
        };
        match harness {
            Harness::Claude => servers.push(for_claude(server, plugin.format)),
            Harness::Codex => match for_codex(server) {
                Ok(server) => {
                    if let Some(variable) = unexpanded(&server.transport) {
                        rendering.warnings.push(format!(
                            "Codex expands no `{variable}` in a plugin's MCP server, so the \
                             plugin `{name}`'s MCP server `{}` gets it as it is",
                            server.name
                        ));
                    }
                    servers.push(server);
                }
                Err(why) => rendering.warnings.push(left_out(why)),
            },
        }
    }
    match harness {
        Harness::Claude => {
            rendering.removed = CLAUDE_LOCATIONS.to_vec();
            rendering.written.push(claude::manifest(name));
            if !servers.is_empty() {
                rendering.written.push((".mcp.json", claude::mcp(&servers)));
            }
            let mut events: Vec<(&str, Vec<&Value>)> = Vec::new();
            for hook in &plugin.hooks {
                if !CLAUDE_EVENTS.contains(&hook.event.as_str()) {
                    let warning = format!(
                        "{shown} never fires `{}`, so `ap` leaves out the plugin `{name}`'s \
                         hooks on it",
                        hook.event
                    );
                    if !rendering.warnings.contains(&warning) {
                        rendering.warnings.push(warning);
                    }
                    continue;
                }
                match events.iter_mut().find(|(event, _)| *event == hook.event) {
                    Some((_, groups)) => groups.push(&hook.group),
                    None => events.push((&hook.event, vec![&hook.group])),
                }
            }
            if !events.is_empty() {
                rendering.written.push(("hooks/hooks.json", hooks(&events)));
            }
        }
        Harness::Codex => {
            if !plugin::agent_plugins_name(name) {
                return Err(format!(
                    "the plugin `{name}` has a name that a root `plugin.json` can't have, which \
                     Codex needs: 1 to 64 of `a-z`, `0-9`, `-`, and `.`, starting and ending with \
                     a letter or digit, with no `--` or `..`"
                ));
            }
            for command in &plugin.commands {
                rendering.warnings.push(format!(
                    "{shown} has no commands, so `ap` leaves out the plugin `{name}`'s command \
                     `{}`",
                    command.name
                ));
            }
            for agent in &plugin.agents {
                rendering.warnings.push(format!(
                    "{shown} loads no subagents from a plugin, so `ap` leaves out the plugin \
                     `{name}`'s subagent `{}`",
                    agent.name
                ));
            }
            let mut events: Vec<(&str, Vec<&Value>)> = Vec::new();
            for hook in &plugin.hooks {
                match events.iter_mut().find(|(event, _)| *event == hook.event) {
                    Some((_, groups)) => groups.push(&hook.group),
                    None => {
                        rendering.warnings.push(format!(
                            "{shown} loads no hooks from a root `plugin.json`, so the plugin \
                             `{name}`'s hooks on `{}` won't run",
                            hook.event
                        ));
                        events.push((&hook.event, vec![&hook.group]));
                    }
                }
            }
            rendering.removed = CODEX_LOCATIONS.to_vec();
            let manifest = format!(
                "{{\n  \"$schema\": {},\n  \"name\": {}\n}}\n",
                json(plugin::SCHEMA),
                json(name)
            );
            rendering
                .written
                .push(("plugin.json", manifest.into_bytes()));
            if !servers.is_empty() {
                rendering
                    .written
                    .push(("mcp.json", agent_plugins_mcp(&servers)));
            }
            if !events.is_empty() {
                rendering.written.push(("hooks/hooks.json", hooks(&events)));
            }
        }
    }
    Ok(rendering)
}

/// The warning for a part of plugin `name` that the neutral model left out.
fn left_out_warning(harness: Harness, name: &str, left_out: &LeftOut) -> String {
    let what = match left_out.part {
        Part::LspServers => "LSP servers",
        Part::OutputStyles => "output styles",
        Part::Workflows => "workflows",
        Part::Themes => "themes",
        Part::Monitors => "monitors",
        Part::Executables => "executables",
        Part::UserConfig => "user configuration",
        Part::Channels => "channels",
        Part::Hooks => "hooks",
        Part::Apps => "apps",
        Part::OnboardingSkill => "onboarding skill",
    };
    let at = match left_out.key {
        Some(key) => format!("`{key}` in `{}`", left_out.file),
        None => format!("`{}`", left_out.file),
    };
    let why = match left_out.part {
        Part::Hooks => "Codex loads no hooks from a root `plugin.json`".to_string(),
        _ => format!("`ap` renders none for {}", reserved(harness).harness),
    };
    format!("`ap` leaves out the plugin `{name}`'s {what} in {at}, because {why}")
}

/// `server`, read from a plugin in `format`, as a Claude Code plugin's
/// `.mcp.json` takes it. A path in the plugin is in
/// `${CLAUDE_PLUGIN_ROOT}`. An Agent Plugins server with no `cwd` starts in
/// the plugin, as Codex starts it.
fn for_claude(server: &Server, format: Format) -> Server {
    let mut transport = renamed(
        &server.transport,
        &AGENT_PLUGINS_VARIABLES,
        &CLAUDE_VARIABLES,
    );
    if let Transport::Stdio { command, cwd, .. } = &mut transport {
        if let Some(path) = in_plugin(command) {
            *command = join(CLAUDE_VARIABLES[0], &path);
        }
        *cwd = match (cwd.take(), format) {
            (None, Format::AgentPlugins) => Some(CLAUDE_VARIABLES[0].to_string()),
            (None, _) => None,
            (Some(cwd), _) => Some(match cwd.strip_prefix("./") {
                Some(path) => join(CLAUDE_VARIABLES[0], path.trim_end_matches('/')),
                None => cwd,
            }),
        };
    }
    Server {
        name: server.name.clone(),
        transport,
    }
}

/// `server`, read from a Claude Code or Codex plugin, as an Agent Plugins
/// `mcp.json` has it for Codex, or why Codex can't start it. Codex starts a
/// stdio server's command only by a bare name or a `./` path in the plugin.
fn for_codex(server: &Server) -> Result<Server, String> {
    if let Some(missing) = super::codex::missing_transport(&server.transport) {
        return Err(format!("Codex has no `{missing}` transport"));
    }
    let mut transport = renamed(
        &server.transport,
        &CLAUDE_VARIABLES,
        &AGENT_PLUGINS_VARIABLES,
    );
    if let Transport::Stdio { command, .. } = &mut transport {
        let root = format!("{}/", AGENT_PLUGINS_VARIABLES[0]);
        let path = match command.strip_prefix(&root) {
            Some(path) => Some(path.to_string()),
            None => in_plugin(command),
        };
        let started = match path {
            Some(path) => format!("./{path}"),
            None => command.clone(),
        };
        if !extensions::mcp::bare_or_inside(&started) {
            return Err(format!(
                "Codex starts a plugin's MCP server only by a bare command or a path in the \
                 plugin, and not by `{command}`"
            ));
        }
        *command = started;
    }
    Ok(Server {
        name: server.name.clone(),
        transport,
    })
}

/// The path in the plugin that a stdio server's `command` names, without
/// its `./`: a command with a `/` that starts with neither `/` nor `$`, as
/// SPEC.md's `MCP` says, and that stays in the plugin.
fn in_plugin(command: &str) -> Option<String> {
    let relative = command.contains('/') && !command.starts_with(['/', '$']);
    let path = command.strip_prefix("./").unwrap_or(command);
    let inside = extensions::mcp::inside(path).is_some_and(|depth| depth > 0);
    (relative && inside).then(|| path.to_string())
}

fn join(root: &str, path: &str) -> String {
    match path {
        "" => root.to_string(),
        path => format!("{root}/{path}"),
    }
}

/// `transport`, with each variable in `from` as the one at its place in `to`,
/// in every value it has.
fn renamed(transport: &Transport, from: &[&str; 2], to: &[&str; 2]) -> Transport {
    let rename = |text: &String| {
        (from.iter().zip(to)).fold(text.clone(), |text, (from, to)| text.replace(from, to))
    };
    let table = |table: &std::collections::BTreeMap<String, String>| {
        (table.iter())
            .map(|(key, value)| (key.clone(), rename(value)))
            .collect()
    };
    match transport {
        Transport::Stdio {
            command,
            args,
            env,
            cwd,
        } => Transport::Stdio {
            command: rename(command),
            args: args.iter().map(rename).collect(),
            env: table(env),
            cwd: cwd.as_ref().map(rename),
        },
        Transport::Http { url, headers } => Transport::Http {
            url: rename(url),
            headers: table(headers),
        },
        Transport::Sse { url, headers } => Transport::Sse {
            url: rename(url),
            headers: table(headers),
        },
        Transport::WebSocket { url, headers } => Transport::WebSocket {
            url: rename(url),
            headers: table(headers),
        },
    }
}

/// The first `${...}` in a server's values that Codex leaves as it is: any
/// but the two it sets.
fn unexpanded(transport: &Transport) -> Option<String> {
    let values: Vec<&str> = match transport {
        Transport::Stdio {
            command, args, env, ..
        } => (std::iter::once(command.as_str()))
            .chain(args.iter().map(String::as_str))
            .chain(env.values().map(String::as_str))
            .collect(),
        Transport::Http { url, headers }
        | Transport::Sse { url, headers }
        | Transport::WebSocket { url, headers } => (std::iter::once(url.as_str()))
            .chain(headers.values().map(String::as_str))
            .collect(),
    };
    values.into_iter().find_map(|value| {
        let mut rest = value;
        while let Some(start) = rest.find("${") {
            let end = rest[start..]
                .find('}')
                .map_or(rest.len(), |end| start + end + 1);
            let variable = &rest[start..end];
            if !AGENT_PLUGINS_VARIABLES.contains(&variable) {
                return Some(variable.to_string());
            }
            rest = &rest[end..];
        }
        None
    })
}

/// `servers` as an Agent Plugins 1.0 `mcp.json`, which Codex reads for a
/// plugin with a root `plugin.json`.
fn agent_plugins_mcp(servers: &[Server]) -> Vec<u8> {
    let entries: Vec<String> = (servers.iter())
        .filter_map(|server| {
            let mut fields = Vec::new();
            let table = |pairs: &std::collections::BTreeMap<String, String>| {
                let pairs: Vec<String> = (pairs.iter())
                    .map(|(key, value)| format!("{}: {}", json(key), json(value)))
                    .collect();
                format!("{{{}}}", pairs.join(", "))
            };
            match &server.transport {
                Transport::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                } => {
                    fields.push("\"type\": \"stdio\"".to_string());
                    fields.push(format!("\"command\": {}", json(command)));
                    if !args.is_empty() {
                        let args: Vec<String> = args.iter().map(|arg| json(arg)).collect();
                        fields.push(format!("\"args\": [{}]", args.join(", ")));
                    }
                    if !env.is_empty() {
                        fields.push(format!("\"env\": {}", table(env)));
                    }
                    if let Some(cwd) = cwd {
                        fields.push(format!("\"cwd\": {}", json(cwd)));
                    }
                }
                Transport::Http { url, headers } => {
                    fields.push("\"type\": \"streamable-http\"".to_string());
                    fields.push(format!("\"url\": {}", json(url)));
                    if !headers.is_empty() {
                        fields.push(format!("\"headers\": {}", table(headers)));
                    }
                }
                // [`for_codex`] leaves these out.
                Transport::Sse { .. } | Transport::WebSocket { .. } => return None,
            }
            Some(format!(
                "    {}: {{\n      {}\n    }}",
                json(&server.name),
                fields.join(",\n      ")
            ))
        })
        .collect();
    format!(
        "{{\n  \"$schema\": {},\n  \"mcpServers\": {{\n{}\n  }}\n}}\n",
        json(extensions::mcp::SCHEMA),
        entries.join(",\n")
    )
    .into_bytes()
}

/// A hooks file with `events`, each with its groups as written, in order.
fn hooks(events: &[(&str, Vec<&Value>)]) -> Vec<u8> {
    let events: Vec<String> = (events.iter())
        .map(|(event, groups)| {
            let groups: Vec<String> = groups.iter().map(|group| value(group)).collect();
            format!("    {}: [{}]", json(event), groups.join(", "))
        })
        .collect();
    format!("{{\n  \"hooks\": {{\n{}\n  }}\n}}\n", events.join(",\n")).into_bytes()
}

/// `value` as JSON, on one line.
fn value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(number) => number.clone(),
        Value::String(text) => json(text),
        Value::Array(values) => {
            let values: Vec<String> = values.iter().map(self::value).collect();
            format!("[{}]", values.join(", "))
        }
        Value::Object(members) => {
            let members: Vec<String> = (members.iter())
                .map(|(key, member)| format!("{}: {}", json(key), self::value(member)))
                .collect();
            format!("{{{}}}", members.join(", "))
        }
    }
}

fn json(text: &str) -> String {
    claude::json_string(text)
}
