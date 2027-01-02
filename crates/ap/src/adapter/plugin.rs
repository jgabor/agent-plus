//! Renders a plugin that was written for another harness as a plugin in the
//! harness's own format, from SPEC.md's `PLUGIN` section: Claude Code's
//! `.claude-plugin/plugin.json`, or Codex's root `plugin.json` in the Agent
//! Plugins 1.0 format, or Codex's `.codex-plugin/plugin.json` for a plugin
//! with a hook Codex fires, because Codex loads hooks only from that one, as
//! `load_plugin_hooks` and its caller in `codex-rs/core-plugins/src/loader.rs`
//! say at tag `rust-v0.171.0`, or Antigravity's
//! `.antigravity-plugin/plugin.json`. The plugin's files stay where they
//! are, so a script that a server or a hook runs is still there, and the
//! adapter takes out each place the harness would read a component from
//! that the neutral model didn't read, and puts the model's components
//! there instead. For Antigravity, a folder that it reads components from
//! keeps its other files.
//!
//! OpenCode has no format for a plugin, so each component goes where it reads
//! one of that kind, and the plugin's files stay in a directory that it reads
//! nothing from.
//!
//! A component the harness has no equivalent for is a warning that names
//! it.

use std::collections::HashMap;
use std::hash::Hash;

use agentfile::{Harness, Mode, opencode_model};
use extensions::json::{Layout, Value, string as json};
use extensions::mcp::{Server, Transport};
use extensions::plugin::{self, Agent, Body, Command, Format, LeftOut, Part, Plugin};

use super::{antigravity, claude, codex, opencode};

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

/// The places Codex reads a plugin's components from when its manifest is
/// `.codex-plugin/plugin.json`: its skills, including the commands Codex
/// migrated to skills, its servers, hooks, and apps, and a root
/// `plugin.json`, which Codex reads in its place when it has an Agent
/// Plugins `$schema`. That follows `plugin_skill_roots` and the defaults in
/// `codex-rs/core-plugins/src/loader.rs`, and `find_plugin_manifest_path` in
/// `codex-rs/utils/plugins/src/plugin_namespace.rs`, at tag
/// `rust-v0.171.0`.
const CODEX_PLUGIN_LOCATIONS: [&str; 7] = [
    "skills",
    ".codex-plugin/migrated-command-skills",
    ".mcp.json",
    ".codex-plugin/plugin.json",
    "hooks/hooks.json",
    ".app.json",
    "plugin.json",
];

/// The places Antigravity 1.5.30 reads a plugin's components from, besides
/// its manifest, as the `plugin` guide it carries lists them.
const ANTIGRAVITY_LOCATIONS: [&str; 5] =
    ["skills", "agents", "hooks.json", "mcp_config.json", "rules"];

/// Whether Antigravity reads a component from the file or symlink `name` in
/// `folder`, a folder in [`ANTIGRAVITY_LOCATIONS`] or one directly in it.
/// `text` gives the start of a file. Antigravity 1.5.30 was run with files in
/// each place to learn this. It follows each symlink, which can lead to a folder
/// too, and leaves out a rule with no `trigger` unless it has one of two names.
pub fn antigravity_loads<E>(
    folder: &str,
    name: &str,
    is_symlink: bool,
    text: impl FnOnce() -> Result<Vec<u8>, E>,
) -> Result<bool, E> {
    Ok(match folder {
        "skills" => is_symlink || plugin::is_skill_md(name),
        "agents" => is_symlink || name.ends_with(".md"),
        "rules" => {
            is_symlink
                || ["AGENTS.md", "GEMINI.md"].contains(&name)
                || (name.ends_with(".md") && plugin::has_trigger(&text()?))
        }
        _ if folder.starts_with("skills/") => plugin::is_skill_md(name),
        _ => {
            folder.starts_with("agents/")
                && (name.strip_suffix(".md")).is_some_and(|it| it.eq_ignore_ascii_case("agent"))
        }
    })
}

/// The events Antigravity 1.5.30 fires a hook on, as the hooks guide it
/// carries lists them, and the only type of handler it runs, the only one
/// `agy plugin import claude` converts. It says it doesn't support `prompt`
/// handlers yet, and loads no hooks from a file with an `http` or `agent`
/// one.
const ANTIGRAVITY_EVENTS: [&str; 6] = [
    "SessionStart",
    "PreInvocation",
    "PostInvocation",
    "Stop",
    "PreToolUse",
    "PostToolUse",
];
const ANTIGRAVITY_HANDLERS: [&str; 1] = ["command"];

/// What each of Claude Code's tools is in Antigravity 1.5.30, as the guide it
/// carries for moving a Claude Code subagent to Antigravity says. Antigravity
/// doesn't start a subagent whose `tools` names a tool it doesn't have.
const ANTIGRAVITY_TOOLS: [(&str, &[&str]); 9] = [
    ("Read", &["read_file"]),
    ("Glob", &["read_file"]),
    ("Grep", &["read_file"]),
    ("Edit", &["edit_file"]),
    ("MultiEdit", &["edit_file"]),
    ("Write", &["write_file"]),
    ("Bash", &["run_command", "manage_task"]),
    ("WebSearch", &["search_web"]),
    ("WebFetch", &["search_web"]),
];

/// The permission that OpenCode 2.5.1 asks for each tool that a subagent's
/// `tools` names, as `packages/core/src/tool/plugin` in its source has them:
/// Claude Code's tools, and then Antigravity's, whose `read_file` and
/// `search_web` are each what [`ANTIGRAVITY_TOOLS`] says. Its tools that edit
/// share one.
pub(super) const OPENCODE_TOOLS: [(&str, &[&str]); 36] = [
    ("Read", &["read"]),
    ("NotebookRead", &["read"]),
    ("LS", &["read"]),
    ("Glob", &["glob"]),
    ("Grep", &["grep"]),
    ("Edit", &["edit"]),
    ("MultiEdit", &["edit"]),
    ("Write", &["edit"]),
    ("NotebookEdit", &["edit"]),
    ("Bash", &["shell"]),
    ("WebFetch", &["webfetch"]),
    ("WebSearch", &["websearch"]),
    ("Task", &["subagent"]),
    ("Agent", &["subagent"]),
    ("Skill", &["skill"]),
    ("AskUserQuestion", &["question"]),
    ("TodoWrite", &["todowrite"]),
    ("ListMcpResourcesTool", &["opencode_list_mcp_resources"]),
    ("ReadMcpResourceTool", &["opencode_read_mcp_resource"]),
    ("read_file", &["read", "glob", "grep"]),
    ("view_file", &["read"]),
    ("list_dir", &["read"]),
    ("find_by_name", &["glob"]),
    ("grep_search", &["grep"]),
    ("edit_file", &["edit"]),
    ("write_file", &["edit"]),
    ("write_to_file", &["edit"]),
    ("replace_file_content", &["edit"]),
    ("multi_replace_file_content", &["edit"]),
    ("notebook_edit", &["edit"]),
    ("run_command", &["shell"]),
    ("manage_task", &["shell"]),
    ("search_web", &["websearch", "webfetch"]),
    ("read_url_content", &["webfetch"]),
    ("invoke_subagent", &["subagent"]),
    ("ask_question", &["question"]),
];

/// The fields in a skill's front matter that Claude Code 2.1.323 acts on, as its
/// own schema of them says, and OpenCode 2.5.1 ignores.
const OPENCODE_IGNORES: [&str; 15] = [
    "agent",
    "allowed-tools",
    "argument-hint",
    "arguments",
    "background",
    "context",
    "disallowed-tools",
    "disallowedTools",
    "effort",
    "hooks",
    "model",
    "paths",
    "shell",
    "user-invocable",
    "when_to_use",
];

/// What a hook's matcher names each of Claude Code's tools by in Antigravity
/// 1.5.30, as `agy plugin import claude` writes it, and Claude Code's newer
/// name for `Task`, which that import doesn't know.
const ANTIGRAVITY_MATCHES: [(&str, &[&str]); 13] = [
    ("Bash", &["run_command"]),
    ("Read", &["view_file", "read_file"]),
    ("Write", &["write_to_file", "write_file"]),
    ("Edit", &["replace_file_content", "edit_file"]),
    ("MultiEdit", &["multi_replace_file_content", "edit_file"]),
    ("NotebookEdit", &["notebook_edit"]),
    ("Glob", &["find_by_name"]),
    ("Grep", &["grep_search"]),
    ("LS", &["list_dir"]),
    ("WebFetch", &["read_url_content"]),
    ("WebSearch", &["search_web"]),
    ("Task", &["invoke_subagent"]),
    ("Agent", &["invoke_subagent"]),
];

/// The tool of Antigravity 1.5.30 that calls a tool of any MCP server.
const ANTIGRAVITY_MCP_TOOL: &str = "call_mcp_tool";

/// What matches every MCP server's tool in Antigravity 1.5.30. It offers the
/// model a tool as `mcp_<server>_<tool>`, and not through
/// [`ANTIGRAVITY_MCP_TOOL`], for example when the tool sets
/// `antigravity/alwaysLoad`, or when Antigravity can't write the files that
/// list the server's tools.
const ANTIGRAVITY_MCP_TOOLS: [&str; 2] = [ANTIGRAVITY_MCP_TOOL, "mcp_.*"];

/// The names of Antigravity 1.5.30's own tools, as
/// `agy plugin import claude` keeps them in a matcher, each with what a hook's
/// matcher names the tool by in Claude Code 2.1.323 and in Codex 0.171.0, if
/// `ap` knows a name there. Claude Code has neither `LS` nor `MultiEdit` any
/// more, so this isn't [`ANTIGRAVITY_MATCHES`] the other way around. Codex
/// reads and searches files with commands, and `function_hook_tool_name` in
/// `codex-rs/core/src/tools/registry.rs` at tag `rust-v0.171.0` names its
/// tools for a hook. Its tool `run` in the namespace `web` both searches the
/// web and opens a page.
pub(super) const ANTIGRAVITY_OWN_TOOLS: [(&str, Option<&str>, Option<&str>); 27] = [
    ("ask_question", None, None),
    ("browser_subagent", None, None),
    (ANTIGRAVITY_MCP_TOOL, Some(MCP_TOOLS), Some(MCP_TOOLS)),
    ("command_status", None, None),
    ("define_subagent", None, None),
    ("edit_file", Some("Edit"), Some("apply_patch")),
    ("find_by_name", Some("Glob"), None),
    ("grep_search", Some("Grep"), None),
    ("invoke_subagent", Some("Agent"), Some(CODEX_SPAWN)),
    ("list_dir", None, None),
    ("list_resources", None, None),
    ("manage_subagents", None, None),
    ("manage_task", None, None),
    (
        "multi_replace_file_content",
        Some("Edit"),
        Some("apply_patch"),
    ),
    ("notebook_edit", Some("NotebookEdit"), None),
    ("read_file", Some("Read"), None),
    ("read_resource", None, None),
    ("read_url_content", Some("WebFetch"), Some("webrun")),
    ("replace_file_content", Some("Edit"), Some("apply_patch")),
    ("run_command", Some("Bash"), Some("Bash")),
    ("run_workflow", None, None),
    ("schedule", None, None),
    ("search_web", Some("WebSearch"), Some("webrun")),
    ("send_message", None, None),
    ("view_file", Some("Read"), None),
    ("write_file", Some("Write"), Some("apply_patch")),
    ("write_to_file", Some("Write"), Some("apply_patch")),
];

/// What matches the name of every MCP server's tool in Claude Code and Codex.
const MCP_TOOLS: &str = "mcp__.*";

/// The two names of the tool that starts a subagent in Codex. For most models,
/// Codex 0.171.0 has it in the namespace `collaboration`, and puts that before
/// the name with nothing between them.
const CODEX_SPAWN: &str = "spawn_agent|collaborationspawn_agent";

/// The names that a hook's matcher can have for a tool of Codex 0.171.0 besides
/// its own, each with the tool's own, as `codex-rs/core/src/tools/hook_names.rs`
/// says at tag `rust-v0.171.0`.
const CODEX_ALIASES: [(&str, &str); 3] = [
    ("Agent", "spawn_agent"),
    ("Edit", "apply_patch"),
    ("Write", "apply_patch"),
];

/// The events that both Claude Code and Codex fire for a tool, whose matchers
/// name one.
const TOOL_EVENTS: [&str; 3] = ["PreToolUse", "PermissionRequest", "PostToolUse"];

/// The names in [`ANTIGRAVITY_OWN_TOOLS`] of tools that their harness has only
/// at times, each with that harness and when. Claude Code's release for Linux
/// has `Glob` and `Grep` only where `Bash` isn't. Codex has `webrun` only with a
/// model whose `use_responses_lite` is set, and any other one searches the web
/// on the vendor's servers, where no hook runs.
const SOMETIMES: [(Harness, &str, &str); 3] = [
    (
        Harness::Claude,
        "Glob",
        "in an agent or subagent without `Bash`",
    ),
    (
        Harness::Claude,
        "Grep",
        "in an agent or subagent without `Bash`",
    ),
    (Harness::Codex, "webrun", "with some models"),
];

/// The names Antigravity 1.5.30 keeps for subagents of its own, as
/// `agy plugin validate` says. It loads no other subagent with one.
const ANTIGRAVITY_SUBAGENTS: [&str; 4] = ["self", "deepagent", "review-agent", "teamwork"];

/// The events Codex fires a hook on, as `HookEventsToml` in
/// `codex-rs/protocol/src/hooks.rs` lists them at tags `rust-v0.171.0` and
/// `rust-v0.172.0`.
const CODEX_EVENTS: [&str; 14] = [
    "PreModelRequest",
    "PostModelRequest",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "PreCompact",
    "PostCompact",
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "SubagentStart",
    "SubagentStop",
    "Stop",
    "Interrupt",
];

/// The types of hook handler Codex runs, of the four that `HookHandlerConfig`
/// in `codex-rs/protocol/src/hooks.rs` lists at tags `rust-v0.171.0` and
/// `rust-v0.172.0`. Codex reads the other two, `prompt` and `agent`, and
/// `codex-rs/hooks/src/engine/discovery.rs` skips each with a warning that
/// they aren't supported yet. Codex reads a hooks file as one, so a handler of
/// any fifth type fails the file, and `append_plugin_hook_file` in
/// `codex-rs/core-plugins/src/loader.rs` then loads none of its hooks.
const CODEX_HANDLERS: [&str; 2] = ["command", "mcp_tool"];

/// The fields that Codex reads in a `command` handler, each with whether it
/// needs the field and which values it parses, as `HookHandlerConfig` says.
/// Another value fails the file, as another type does.
const CODEX_COMMAND_FIELDS: [CodexField; 7] = [
    ("command", true, is_text),
    ("commandWindows", false, is_text_or_null),
    ("command_windows", false, is_text_or_null),
    ("timeout", false, is_whole_or_null),
    ("async", false, |value| matches!(value, Value::Bool(_))),
    ("statusMessage", false, is_text_or_null),
    ("additionalContextLimit", false, is_whole_or_null),
];

/// The same in an `mcp_tool` handler.
const CODEX_MCP_TOOL_FIELDS: [CodexField; 5] = [
    ("server", true, is_text),
    ("tool", true, is_text),
    ("input", false, |value| {
        value.as_object().is_some() && is_toml(value)
    }),
    ("timeout", false, is_whole_or_null),
    ("statusMessage", false, is_text_or_null),
];

type CodexField = (&'static str, bool, fn(&Value) -> bool);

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
pub const CLAUDE_VARIABLES: [&str; 2] = ["${CLAUDE_PLUGIN_ROOT}", "${CLAUDE_PLUGIN_DATA}"];
pub const AGENT_PLUGINS_VARIABLES: [&str; 2] = ["${PLUGIN_ROOT}", "${PLUGIN_DATA}"];

/// Whether a plugin read in `format` is in `harness`'s own format, so it is
/// installed as it is.
pub fn own(harness: Harness, format: Format) -> bool {
    matches!(
        (harness, format),
        (Harness::Claude, Format::ClaudeCode)
            | (Harness::Codex, Format::AgentPlugins)
            | (Harness::Antigravity, Format::Antigravity)
    )
}

/// The files and folders where a plugin in `harness`'s own format keeps a
/// component by default, each with how many folders below it one can be:
/// below `skills`, only the folder of a skill, because what is inside it
/// is the skill's own.
pub fn own_places(harness: Harness) -> impl Iterator<Item = (&'static str, usize)> {
    let places: &[&str] = match harness {
        Harness::Claude => &CLAUDE_LOCATIONS,
        Harness::Codex => &CODEX_LOCATIONS,
        Harness::Antigravity => &ANTIGRAVITY_LOCATIONS,
        Harness::OpenCode => &[],
    };
    (places.iter()).map(|&place| (place, if place == "skills" { 1 } else { usize::MAX }))
}

/// The warnings for `plugin`, in `harness`'s own format: its hooks, which
/// Codex loads none of from a root `plugin.json`, and what [`translate`] would
/// leave out or warn about in its servers, subagents, and hooks, which stay.
pub fn own_warnings(harness: Harness, plugin: &Plugin) -> Vec<String> {
    let name = &plugin.name;
    let kept = |(why, what): (String, String)| {
        format!("{why}, and `ap` keeps the plugin `{name}`'s {what} as written")
    };
    let mut warnings: Vec<String> = (plugin.left_out.iter())
        .filter(|left_out| harness == Harness::Codex && left_out.part == Part::Hooks)
        .map(|left_out| left_out_warning(harness, name, left_out))
        .collect();
    for server in &plugin.servers {
        warnings.extend(match no_transport(harness, server) {
            Some(why) => Some(kept((why, format!("MCP server `{}`", server.name)))),
            None => unexpanded_warning(harness, name, server, false),
        });
    }
    // Claude Code reads the folders in `agents/` too, so it loads each one.
    if harness == Harness::Antigravity {
        warnings.extend(agents(harness, plugin).filter_map(|(agent, why)| {
            let why = format!("{} {}", super::name(harness), why?.0);
            Some(kept((why, format!("subagent `{}`", agent.name))))
        }));
    }
    for hook in &plugin.hooks {
        if let Some(unfired) = unfired(harness, &hook.event) {
            warnings.push(kept(unfired));
            continue;
        }
        let handlers = hook.group.get("hooks").and_then(Value::as_array);
        warnings.extend(
            (handlers.unwrap_or_default().iter())
                .filter_map(|handler| unrun(harness, &hook.event, handler))
                .map(kept),
        );
    }
    once_each(warnings)
}

/// Why `harness` runs no hook on `event`, if it fires none, and what that is
/// about in a plugin.
fn unfired(harness: Harness, event: &str) -> Option<(String, String)> {
    let fired: &[&str] = match harness {
        Harness::Claude => &CLAUDE_EVENTS,
        Harness::Codex => &CODEX_EVENTS,
        Harness::Antigravity => &ANTIGRAVITY_EVENTS,
        Harness::OpenCode => &[],
    };
    let why = || format!("{} never fires `{event}`", super::name(harness));
    (!fired.contains(&event)).then(|| (why(), "hooks on it".to_string()))
}

/// Why Codex or Antigravity doesn't run `handler`, of a hook on `event`, as
/// written, and what that is about in a plugin: it has a type that they don't
/// run, a field that Codex can't parse, or an `if`, which Codex 0.171.0 and
/// Antigravity 1.5.30 ignore.
fn unrun(harness: Harness, event: &str, handler: &Value) -> Option<(String, String)> {
    let known: &[&str] = match harness {
        Harness::Codex => &CODEX_HANDLERS,
        Harness::Antigravity => &ANTIGRAVITY_HANDLERS,
        Harness::Claude | Harness::OpenCode => return None,
    };
    let shown = super::name(harness);
    let text = |key| handler.get(key).and_then(Value::as_str);
    if let Some(kind) = text("type").filter(|kind| !known.contains(kind)) {
        return Some((
            format!("{shown} has no `{kind}` hooks"),
            format!("`{kind}` hooks on `{event}`"),
        ));
    }
    if harness == Harness::Codex
        && let Some(field) = unparsed(handler)
    {
        return Some(match handler.get(field) {
            Some(value) => {
                let value = extensions::json::text(value, Layout::Compact);
                (
                    format!("{shown} can't parse a hook's `{field}`"),
                    format!("`{event}` hooks with the `{field}` `{value}`"),
                )
            }
            None => (
                format!("{shown} can't parse a hook with no `{field}`"),
                format!("`{event}` hooks with no `{field}`"),
            ),
        });
    }
    // Claude Code runs a handler with an empty `if` on every call.
    let rule = text("if").filter(|rule| !rule.is_empty())?;
    Some((
        format!("{shown} ignores a hook's `if`"),
        format!("`{event}` hooks with the `if` `{rule}`"),
    ))
}

/// Why Claude Code doesn't run `handler`, of a hook on `event` in a plugin read
/// in `format`, and what that is about: it has `args` that [`take_args`] leaves
/// there, which Codex and Antigravity ignore.
fn unread_args(format: Format, event: &str, handler: &Value) -> Option<(String, String)> {
    let args = handler.get("args").filter(|_| {
        format == Format::ClaudeCode
            && handler.get("type").and_then(Value::as_str) == Some("command")
    })?;
    let args = extensions::json::text(args, Layout::Compact);
    Some((
        format!(
            "{} can't parse a hook's `args`",
            super::name(Harness::Claude)
        ),
        format!("`{event}` hooks with the `args` `{args}`"),
    ))
}

/// The first field that keeps Codex from parsing `handler`, whose value it
/// doesn't take, or which it needs and `handler` lacks. A `type` with text is
/// one of [`CODEX_HANDLERS`].
fn unparsed(handler: &Value) -> Option<&'static str> {
    // Codex reads both as one field, and fails on a second one.
    let both = ["commandWindows", "command_windows"].map(|field| handler.get(field).is_some());
    let fields: &[CodexField] = match handler.get("type") {
        Some(Value::String(kind)) if kind == "command" && both == [true; 2] => {
            return Some("command_windows");
        }
        Some(Value::String(kind)) if kind == "command" => &CODEX_COMMAND_FIELDS,
        Some(Value::String(kind)) if kind == "mcp_tool" => &CODEX_MCP_TOOL_FIELDS,
        _ => return Some("type"),
    };
    (fields.iter())
        .find(|(field, needed, parses)| handler.get(field).map_or(*needed, |value| !parses(value)))
        .map(|&(field, ..)| field)
}

fn is_text(value: &Value) -> bool {
    matches!(value, Value::String(_))
}

fn is_text_or_null(value: &Value) -> bool {
    is_text(value) || *value == Value::Null
}

/// Whether `value` is `null` or a number that Codex reads as a `u64`, which
/// `1.0` and `1e3` aren't.
fn is_whole_or_null(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.parse::<u64>().is_ok(),
        _ => *value == Value::Null,
    }
}

/// Whether TOML can hold `value`, as `deserialize_mcp_tool_input` in
/// `codex-rs/protocol/src/hooks.rs` asks at tag `rust-v0.171.0`.
fn is_toml(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Number(number) => number.parse::<u64>().is_err() || number.parse::<i64>().is_ok(),
        Value::Array(items) => items.iter().all(is_toml),
        Value::Object(members) => members.iter().all(|(_, value)| is_toml(value)),
        Value::Bool(_) | Value::String(_) => true,
    }
}

/// What turns the files of a plugin written for another harness into a
/// plugin in `harness`'s own format.
#[derive(Debug, Default, PartialEq)]
pub struct Rendering {
    /// The directories and files to copy, each from where it is in the
    /// plugin as written to where it goes. Both are relative to the plugin, but
    /// where one goes can be an absolute path in the guest instead. They are
    /// copied before anything is taken out.
    pub copied: Vec<(String, String)>,
    /// The front matter of each copied Markdown file that gets a new one,
    /// with where the file went, and where the rest of it starts.
    pub fronts: Vec<(String, String, usize)>,
    /// The plugin's directories in the guest, for a harness that leaves
    /// their variables as written in a component's text, so that
    /// [`Places::name_in`] puts them there.
    pub places: Option<Places>,
    /// The plugin's data directory in the guest, which `ap build` makes for a
    /// harness that doesn't.
    pub data: Option<String>,
    /// What to take out, relative to the plugin, each a file or a folder.
    pub removed: Vec<&'static str>,
    /// The folders to take out only what [`antigravity_loads`] from, because a
    /// component's text can name what else is in them.
    pub sifted: Vec<&'static str>,
    /// The files to write, each at a path as in `copied`, with their content,
    /// once the rest is done.
    pub written: Vec<(String, Vec<u8>)>,
    /// The plugin's servers, for a harness that reads them in the file that the
    /// adapter writes, beside those from `MCP`.
    pub registered: Option<Vec<Server>>,
    /// Each component the harness has no equivalent for, and each value the
    /// harness won't expand.
    pub warnings: Vec<String>,
    /// Whether the harness lists a `SKILL.md` inside a copied skill as a
    /// skill of its own, as [`extensions::skill::codex_find`] finds them:
    /// in a plugin rendered with `.codex-plugin/plugin.json`.
    pub nested: bool,
}

impl Rendering {
    /// Has the file at `path`, relative to the plugin, hold `content`.
    fn write(&mut self, path: &str, content: Vec<u8>) {
        self.written.push((path.to_string(), content));
    }
}

/// A plugin's directories in the guest.
#[derive(Clone, Debug, PartialEq)]
pub struct Places {
    /// The plugin's own.
    root: String,
    /// Its data directory.
    data: String,
}

impl Places {
    /// Puts each directory in place of its variable in `text`, a command's or a
    /// subagent's file, or a skill's `SKILL.md`. Claude Code 2.1.323 does that,
    /// only for the variables in braces. Antigravity 1.5.30 and OpenCode 2.5.1
    /// give the model each text as written, and set the variables for none of
    /// the model's commands.
    pub fn name_in(&self, text: &mut Vec<u8>) {
        let written = String::from_utf8_lossy(text);
        let named = replaced(&written, &CLAUDE_VARIABLES, &[&self.root, &self.data]);
        if named != written {
            *text = named.into_bytes();
        }
    }

    /// The path in the guest of what is at `path`, relative to the plugin.
    pub fn path(&self, path: &str) -> String {
        join(&self.root, path)
    }

    /// The path in the guest of what a symlink to `target`, in `folder` in the
    /// plugin, leads to, when the target leaves `skill`, a skill's folder that is
    /// copied out of the plugin, and stays in the plugin.
    pub fn outside(&self, skill: &str, folder: &str, target: &str) -> Option<String> {
        let leaves = place(&folder[skill.len()..], target).is_none();
        let place = place(folder, target).filter(|_| leaves && !target.starts_with('/'))?;
        Some(self.path(&place))
    }

    /// Puts its path in the guest in place of each path in `text`, the `SKILL.md`
    /// of a skill's folder `skill` that is copied out of the plugin, that starts
    /// with `../` and ends with the name of a file or a folder that the plugin
    /// `has`. One of only `..` parts can be about the project instead.
    pub fn name_outside(&self, text: &mut Vec<u8>, skill: &str, has: impl Fn(&str) -> bool) {
        let in_path = |c: char| c.is_alphanumeric() || "/._-+@%~".contains(c);
        let written = String::from_utf8_lossy(text);
        let mut named = String::new();
        let (mut done, mut next) = (0, 0);
        while let Some(at) = written[next..].find("../").map(|at| next + at) {
            let rest = &written[at..];
            let path = &rest[..rest.find(|c| !in_path(c)).unwrap_or(rest.len())];
            next = at + path.len();
            // It goes on from a name, or from a variable. An `_` is emphasis.
            let goes_on = |c: char| (in_path(c) && !"@_".contains(c)) || c == '}';
            if written[..at].ends_with(goes_on) {
                continue;
            }
            // A `.` or an `_` at the end can be the sentence's.
            let found = [path, path.trim_end_matches(['.', '_'])]
                .into_iter()
                .find_map(|path| {
                    let name = path.trim_end_matches('/').rsplit('/').next();
                    let named = !matches!(name, None | Some("" | "." | ".."));
                    let place = place(skill, path).filter(|place| named && has(place))?;
                    Some((path, place))
                });
            if let Some((path, place)) = found {
                named += &written[done..at];
                named += &self.path(&place);
                if path.ends_with('/') {
                    named.push('/');
                }
                done = at + path.len();
            }
        }
        if done > 0 {
            named += &written[done..];
            *text = named.into_bytes();
        }
    }
}

/// The place in the plugin that the relative `path` names from `folder`, by its
/// names alone, or `None` if it leaves the plugin.
fn place(folder: &str, path: &str) -> Option<String> {
    let whole = join(folder, path);
    extensions::mcp::inside(&whole)?;
    Some(super::parts(&whole).join("/"))
}

/// Renders `plugin`, read in another harness's format, for `harness`, or
/// says why its name can't be the name of a plugin in `harness`'s format.
pub fn translate(harness: Harness, plugin: &Plugin) -> Result<Rendering, String> {
    let shown = super::name(harness);
    let name = &plugin.name;
    let mut rendering = Rendering {
        places: match harness {
            Harness::Claude | Harness::Codex => None,
            Harness::Antigravity => Some(Places {
                root: antigravity::plugin_root(name),
                data: format!("{}/{name}", antigravity::PLUGIN_DATA),
            }),
            Harness::OpenCode => Some(Places {
                root: opencode_root(name),
                data: opencode_data(name),
            }),
        },
        data: (harness == Harness::OpenCode).then(|| opencode_data(name)),
        ..Rendering::default()
    };
    for left_out in &plugin.left_out {
        (rendering.warnings).push(left_out_warning(harness, name, left_out));
    }
    let left_out = |(why, what): (String, String)| {
        format!("{why}, so `ap` leaves out the plugin `{name}`'s {what}")
    };
    // The hooks on each event the harness fires, and a warning for each
    // other event, and for each handler that the harness doesn't run as
    // written.
    let mut hook_warnings = Once(HashMap::new());
    let mut warn = |warning: String| hook_warnings.add(warning);
    // Whether the hooks go from another harness's form to Antigravity's, or
    // the other way around.
    let changes_form = harness == Harness::Antigravity || plugin.format == Format::Antigravity;
    // Whether the hooks' matchers already name the harness's own tools.
    let own_names = (harness, plugin.format) == (Harness::Codex, Format::Codex);
    let mut events: Vec<(&str, Vec<Value>)> = Vec::new();
    // The events whose hooks Claude Code and Codex give a call in different
    // forms.
    let mut other_calls = Vec::new();
    for hook in &plugin.hooks {
        let event = hook.event.as_str();
        if let Some(unfired) = unfired(harness, event) {
            warn(left_out(unfired));
            continue;
        }
        let mut group = hook.group.clone();
        if harness == Harness::Antigravity
            && event == "SessionStart"
            && let Some(matcher) = group.get("matcher").filter(|it| !runs_for(it, "startup"))
        {
            let matcher = match matcher {
                Value::String(matcher) => matcher.clone(),
                other => extensions::json::text(other, Layout::Compact),
            };
            warn(format!(
                "{shown} runs `SessionStart` hooks only when a conversation starts, so `ap` \
                 leaves out the plugin `{name}`'s `SessionStart` hooks for `{matcher}`"
            ));
            continue;
        }
        let on_tool = match changes_form {
            true => plugin::ANTIGRAVITY_GROUPED.contains(&event),
            false => !own_names && TOOL_EVENTS.contains(&event),
        };
        // A hook with no matcher runs for every tool.
        let mut other_call = on_tool && !changes_form;
        if on_tool && let Some(Value::String(matcher)) = member(&mut group, "matcher") {
            let tools = if changes_form {
                let (tools, unknown) = tool_matcher(matcher, harness);
                for (other, part) in unknown {
                    warn(format!(
                        "`ap` knows no {other} tool for `{part}`, so it leaves out the plugin \
                         `{name}`'s `{event}` hooks for it"
                    ));
                }
                tools
            } else {
                let (tools, unknown, differs) = widened_matcher(matcher, harness);
                other_call = differs;
                for part in unknown {
                    warn(format!(
                        "`ap` knows no {shown} tool for `{part}`, so the plugin `{name}`'s \
                         `{event}` hooks for it may never run"
                    ));
                }
                Some(tools)
            };
            let Some(tools) = tools else {
                continue;
            };
            for (has, tool, when) in SOMETIMES {
                let names = |part: &Match| !part.name.is_empty() && part.covers(tool);
                if has == harness && parts(&tools, harness).iter().any(names) {
                    warn(format!(
                        "{shown} has the tool `{tool}` only {when}, so the plugin `{name}`'s \
                         `{event}` hooks for it run only there"
                    ));
                }
            }
            *matcher = tools;
        }
        for handler in handlers(&mut group).into_iter().flatten() {
            let Value::Object(fields) = handler else {
                continue;
            };
            if plugin.format == Format::Antigravity && !fields.iter().any(|(key, _)| key == "type")
            {
                let kind = Value::String("command".to_string());
                fields.insert(0, ("type".to_string(), kind));
            }
            // What a handler without a `timeout` gets: 60 seconds, as
            // `agy plugin import claude` writes, where Antigravity 1.5.30
            // gives 30, or those 30, where Claude Code and Codex give 600.
            // Codex gets a fraction of a second rounded up too.
            let given = (fields.iter()).find_map(|(key, it)| (key == "timeout").then_some(it));
            let seconds = given.and_then(whole_seconds);
            let or = |missing| {
                seconds
                    .map_or(missing, |seconds| seconds as i32)
                    .to_string()
            };
            let timeout = match (harness, plugin.format) {
                (Harness::Antigravity, _) => Some(or(60)),
                (_, Format::Antigravity) => Some(or(30)),
                (Harness::Codex, _) if !given.is_some_and(is_whole_or_null) => seconds
                    .filter(|&seconds| seconds < u64::MAX as f64)
                    .map(|seconds| (seconds as u64).to_string()),
                _ => None,
            };
            if let Some(timeout) = timeout {
                fields.retain(|(key, _)| key != "timeout");
                fields.push(("timeout".to_string(), Value::Number(timeout)));
            }
            let args = match plugin.format {
                Format::ClaudeCode => take_args(fields),
                _ => None,
            };
            for (key, value) in fields {
                if let ("command", Value::String(command)) = (key.as_str(), value) {
                    *command = match &args {
                        Some(args) => program_command(command, args, harness),
                        None => hook_command(command, harness, plugin.format),
                    };
                }
            }
        }
        let taken = take_handlers(&mut group, |handler| {
            unrun(harness, event, handler)
                .or_else(|| unread_args(plugin.format, event, handler))
                .map(left_out)
        });
        let some_taken = !taken.is_empty();
        taken.into_iter().for_each(&mut warn);
        // A group that this leaves with no handlers goes too, so that it
        // isn't a hook on an event the harness fires.
        let handlers = group.get("hooks").and_then(Value::as_array);
        if some_taken && handlers.is_some_and(<[Value]>::is_empty) {
            continue;
        }
        if other_call {
            other_calls.push(event);
        }
        // Antigravity 1.5.30 runs a `PostToolUse` hook after a tool that failed
        // too. Claude Code 2.1.323 has `PostToolUseFailure` for that, with the
        // same matchers. Codex 0.171.0 has no such event, and counts a command
        // as a tool that worked, whatever its exit code, as
        // `ExecCommandToolOutput` in `codex-rs/core/src/tools/context.rs` says.
        let mut failed = None;
        if event == "PostToolUse" {
            let matcher = group.get("matcher");
            match (harness, plugin.format) {
                (Harness::Claude, Format::Antigravity) => failed = Some(group.clone()),
                (Harness::Claude, Format::Codex)
                    if matcher.is_none_or(|it| runs_for(it, "Bash")) =>
                {
                    failed = Some(for_commands(&group));
                }
                (Harness::Codex, Format::Antigravity)
                    if matcher.and_then(Value::as_str) != Some("Bash") =>
                {
                    warn(format!(
                        "{shown} runs `{event}` hooks after a command that fails, but not after \
                         any other tool that fails, so the plugin `{name}`'s don't run then"
                    ));
                }
                _ => {}
            }
        }
        let failed = failed.map(|group| ("PostToolUseFailure", group));
        for (event, group) in [(event, group)].into_iter().chain(failed) {
            match events.iter_mut().find(|(seen, _)| *seen == event) {
                Some((_, groups)) => groups.push(group),
                None => events.push((event, vec![group])),
            }
        }
    }
    // Claude Code and Codex write a tool's hook `tool_name` and `tool_input`,
    // and take a denial as `permissionDecision` or exit code 2. Antigravity
    // 1.5.30 writes it `toolCall`, and denies a call only for an answer in
    // its own form, `decision`, as the hooks guide it carries says. They also
    // give the model a `SessionStart` hook's plain output or
    // `additionalContext`, and Antigravity only the `injectSteps` of its own
    // form.
    if changes_form {
        for (event, _) in &events {
            let (own, cant) = match *event {
                "SessionStart" => ("answer", "give the model context"),
                event if plugin::ANTIGRAVITY_GROUPED.contains(&event) => {
                    ("tool call and answer", "read or deny the call")
                }
                _ => continue,
            };
            warn(format!(
                "{shown} has its own form for a hook's {own}, so the plugin `{name}`'s \
                 `{event}` hooks still run, but one written only for another harness can't {cant}"
            ));
        }
    }
    for event in other_calls {
        warn(format!(
            "{shown} has its own form for the call of a tool that edits files, starts a subagent, \
             or reads the web, so the plugin `{name}`'s `{event}` hooks still run, but one written \
             only for another harness can't read such a call"
        ));
    }
    // Codex loads hooks only from `.codex-plugin/plugin.json`, which lists
    // each `SKILL.md` below `skills/` as a skill, so a skill that Codex lists
    // inside another, copied one folder below `skills/`, comes with it. Only that
    // manifest's `.mcp.json` has keys that name a variable, too.
    let by_name =
        |server: &Server| !server.by_name.given.is_empty() && registers(harness, plugin, server);
    let codex_plugin =
        harness == Harness::Codex && (!events.is_empty() || plugin.servers.iter().any(by_name));
    rendering.copied = (plugin.skills.iter())
        .filter(|skill| {
            !codex_plugin
                || !(plugin.skills.iter()).any(|other| {
                    other.directory != skill.directory
                        && extensions::skill::codex_lists(&skill.directory, &other.directory, 1)
                })
        })
        .map(|skill| {
            let to = match harness {
                Harness::OpenCode => format!("{}/{name}/{}", opencode::SKILLS, skill.name),
                _ => format!("skills/{}", skill.name),
            };
            (skill.directory.clone(), to)
        })
        .collect();
    let places = codex_plugin.then(|| codex_places(name));
    let mut servers = Vec::new();
    for server in &plugin.servers {
        let left_out = |why| left_out((why, format!("MCP server `{}`", server.name)));
        match harness {
            Harness::Claude => servers.push(for_claude(server, plugin.format)),
            Harness::Codex => match for_codex(server, places.as_ref()) {
                Ok(server) => {
                    let warning = unexpanded_warning(harness, name, &server, codex_plugin);
                    rendering.warnings.extend(warning);
                    servers.push(server);
                }
                Err(why) => rendering.warnings.push(left_out(why)),
            },
            Harness::Antigravity => match for_antigravity(server, plugin.format, name) {
                Ok(server) => {
                    let warning = unexpanded_warning(harness, name, &server, false);
                    rendering.warnings.extend(warning);
                    servers.push(server);
                }
                Err(why) => rendering.warnings.push(left_out(why)),
            },
            Harness::OpenCode => servers.push(for_opencode(server, plugin.format, name)),
        }
        if registers(harness, plugin, server) {
            let missing = server.by_name.missing.iter().map(|(key, variable)| {
                format!(
                    "`ap` can't give the plugin `{name}`'s MCP server `{}` the variable \
                     `{variable}` that its `{key}` names, so the server runs without it",
                    server.name
                )
            });
            rendering.warnings.extend(missing);
        }
    }
    for command in &plugin.commands {
        match harness {
            Harness::Claude => {}
            Harness::Codex | Harness::Antigravity => rendering.warnings.push(format!(
                "{shown} has no commands, so `ap` leaves out the plugin `{name}`'s command `{}`",
                command.name
            )),
            Harness::OpenCode if !names_file(&command.name) => rendering.warnings.push(format!(
                "{shown} names a command after its file, and the plugin `{name}` has one named \
                 `{0}`, so `ap` leaves out its command `{0}`",
                command.name
            )),
            Harness::OpenCode => {
                let to = format!("{}/{name}/{}.md", opencode::COMMANDS, command.name);
                let (front, warnings) = opencode_command(command, name);
                match &command.body {
                    Body::File(file, text) => {
                        rendering.copied.push((file.clone(), to.clone()));
                        rendering.fronts.push((to, front, *text));
                    }
                    Body::Inline(text) => {
                        let mut text = (front + text).into_bytes();
                        if let Some(places) = &rendering.places {
                            places.name_in(&mut text);
                        }
                        rendering.written.push((to, text));
                    }
                }
                rendering.warnings.extend(warnings);
            }
        }
    }
    for (agent, why) in agents(harness, plugin).filter(|_| harness != Harness::Codex) {
        if let Some((why, has)) = why {
            rendering.warnings.push(format!(
                "{shown} {why}, and the plugin `{name}` has {has}, so `ap` leaves out its \
                 subagent `{}`",
                agent.name
            ));
            continue;
        }
        let to = match harness {
            Harness::OpenCode => format!("{}/{name}/{}.md", opencode::AGENTS, agent.name),
            _ => format!("agents/{}", agent_file(agent)),
        };
        let front = match harness {
            Harness::Antigravity => Some(antigravity_front(agent, name)),
            Harness::OpenCode => Some(opencode_agent(agent, plugin)),
            Harness::Claude => claude_front(agent, plugin),
            Harness::Codex => None,
        };
        if let Some((front, warnings)) = front {
            (rendering.fronts).push((to.clone(), front, agent.body));
            rendering.warnings.extend(warnings);
        }
        (rendering.copied).push((agent.file.clone(), to));
    }
    match harness {
        Harness::Claude => {
            if !plugin::claude_name(name) {
                return Err(format!(
                    "the plugin `{name}` has a name that `.claude-plugin/plugin.json` can't have, \
                     which Claude Code needs: one with no whitespace, `@`, `:`, `/`, `\\`, \
                     control character, or character that changes the direction of text"
                ));
            }
            rendering.removed = CLAUDE_LOCATIONS.to_vec();
            let (path, manifest) = claude::manifest(name);
            rendering.write(path, manifest);
            if !servers.is_empty() {
                rendering.write(".mcp.json", claude::mcp(&servers));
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
            for agent in &plugin.agents {
                rendering.warnings.push(format!(
                    "{shown} loads no subagents from a plugin, so `ap` leaves out the plugin \
                     `{name}`'s subagent `{}`",
                    agent.name
                ));
            }
            if codex_plugin {
                rendering.removed = CODEX_PLUGIN_LOCATIONS.to_vec();
                rendering.nested = true;
                rendering.data = places.map(|[_, data]| data);
                let manifest = format!("{{\n  \"name\": {}\n}}\n", json(name));
                rendering.write(plugin::CODEX, manifest.into_bytes());
                if !servers.is_empty() {
                    rendering.write(".mcp.json", codex_mcp(&servers, true));
                }
            } else {
                rendering.removed = CODEX_LOCATIONS.to_vec();
                let manifest = format!(
                    "{{\n  \"$schema\": {},\n  \"name\": {}\n}}\n",
                    json(plugin::SCHEMA),
                    json(name)
                );
                rendering.write("plugin.json", manifest.into_bytes());
                if !servers.is_empty() {
                    rendering.write("mcp.json", codex_mcp(&servers, false));
                }
            }
        }
        Harness::Antigravity => {
            if !plugin::antigravity_name(name) {
                return Err(format!(
                    "the plugin `{name}` has a name that can't be the name of a folder, which \
                     Antigravity keeps each plugin in"
                ));
            }
            (rendering.removed, rendering.sifted) =
                (ANTIGRAVITY_LOCATIONS.iter()).partition(|place| place.ends_with(".json"));
            let version = (plugin.version.as_deref())
                .map(|version| format!(",\n  \"version\": {}", json(version)))
                .unwrap_or_default();
            let manifest = format!("{{\n  \"name\": {}{version}\n}}\n", json(name));
            rendering.write(plugin::ANTIGRAVITY, manifest.into_bytes());
            if !servers.is_empty() {
                rendering.write("mcp_config.json", antigravity::mcp(&servers));
            }
            if !events.is_empty() {
                rendering.write("hooks.json", antigravity_hooks(name, &events));
            }
        }
        Harness::OpenCode => {
            if !plugin::antigravity_name(name) || !opencode::reads_folder(name) {
                return Err(format!(
                    "the plugin `{name}` has a name that can't be the name of a folder that \
                     OpenCode reads, which `ap` puts the plugin's components in"
                ));
            }
            // `unloaded` warns about one that OpenCode reads nothing of.
            let read = (plugin.skills.iter()).filter(|one| opencode::reads_folder(&one.name));
            for skill in read {
                let file = extensions::skill::skill_md(&skill.directory);
                let ignored =
                    (skill.fields.iter()).filter(|key| OPENCODE_IGNORES.contains(&key.as_str()));
                rendering.warnings.extend(ignored.map(|key| {
                    format!("{shown} ignores `{key}` in the plugin `{name}`'s `{file}`")
                }));
            }
            rendering.registered = Some(servers);
        }
    }
    if !events.is_empty() && harness != Harness::Antigravity {
        rendering.write("hooks/hooks.json", hooks(&events));
    }
    rendering.warnings.extend(hook_warnings.in_order());
    Ok(rendering)
}

/// Whether `harness` registers `server` from `plugin`: false when `harness`
/// lacks its transport or when Codex's plugin translation leaves it out (such
/// as a stdio server whose command is neither bare nor inside the plugin).
pub fn registers(harness: Harness, plugin: &Plugin, server: &Server) -> bool {
    if super::missing_transport(harness, &server.transport).is_some() {
        return false;
    }
    match harness {
        Harness::Codex if !own(harness, plugin.format) => for_codex(server, None).is_ok(),
        _ => true,
    }
}

/// The commands of `plugin` that `harness` takes.
pub fn taken_commands(harness: Harness, plugin: &Plugin) -> Vec<&Command> {
    match harness {
        Harness::Claude => plugin.commands.iter().collect(),
        Harness::Codex | Harness::Antigravity => Vec::new(),
        Harness::OpenCode => plugin
            .commands
            .iter()
            .filter(|command| names_file(&command.name))
            .collect(),
    }
}

/// The subagents of `plugin` that `harness` takes.
pub fn taken_agents(harness: Harness, plugin: &Plugin) -> Vec<&Agent> {
    match harness {
        Harness::Codex => Vec::new(),
        Harness::Claude if own(harness, plugin.format) => plugin.agents.iter().collect(),
        _ => agents(harness, plugin)
            .filter(|(_, why)| why.is_none())
            .map(|(agent, _)| agent)
            .collect(),
    }
}

/// The names that `harness` shows for the subagents of `plugin`, after the
/// plugin's own where it shows that. Antigravity and OpenCode show none for one
/// that they don't load.
pub fn agent_names(harness: Harness, plugin: &Plugin) -> Vec<&str> {
    match harness {
        Harness::Antigravity | Harness::OpenCode => (agents(harness, plugin))
            .filter(|(_, why)| why.is_none())
            .map(|(agent, _)| match harness {
                Harness::Antigravity => agent.own_name.as_str(),
                _ => agent.name.as_str(),
            })
            .collect(),
        Harness::Claude | Harness::Codex => (plugin.agents.iter())
            .map(|agent| agent.name.as_str())
            .collect(),
    }
}

/// Each subagent of `plugin`, and for one that `harness` wouldn't load, why
/// not, and what in the plugin is the cause. Each one's file goes directly in
/// `agents/`, which Claude Code reads, and which is the only folder
/// Antigravity reads subagents from. OpenCode's is named after the subagent.
/// Codex loads none from a plugin, which is for the caller to handle.
fn agents(
    harness: Harness,
    plugin: &Plugin,
) -> impl Iterator<Item = (&Agent, Option<(&'static str, String)>)> {
    let mut files = Vec::new();
    let mut names = Vec::new();
    plugin.agents.iter().map(move |agent| {
        let file = agent_file(agent);
        let own = agent.own_name.as_str();
        let why = if harness == Harness::OpenCode {
            (!names_file(&agent.name)).then(|| {
                let has = format!("one named `{}`", agent.name);
                ("names a subagent after its file", has)
            })
        } else if files.contains(&file) {
            Some((
                "reads subagents only from the files directly in `agents/`",
                format!("two named `{file}`"),
            ))
        } else if harness == Harness::Antigravity && names.contains(&own) {
            Some((
                "loads one subagent of each name",
                format!("two named `{own}`"),
            ))
        } else if harness == Harness::Antigravity && ANTIGRAVITY_SUBAGENTS.contains(&own) {
            Some((
                "loads no subagent with the name of one of its own",
                format!("one named `{own}`"),
            ))
        } else {
            files.push(file);
            names.push(own);
            None
        };
        (agent, why)
    })
}

/// How many bytes the file of `agent`, which has `size` in `plugin`, has once
/// it is in Claude Code's form, or `size` for any other harness, which has no
/// limit.
pub fn agent_size(harness: Harness, plugin: &Plugin, agent: &Agent, size: usize) -> usize {
    let front = (harness == Harness::Claude).then(|| claude_front(agent, plugin));
    front.flatten().map_or(size, |(front, _)| {
        front.len() + size.saturating_sub(agent.body)
    })
}

/// The name of `agent`'s file, without the folders it is in.
fn agent_file(agent: &Agent) -> &str {
    agent.file.rsplit('/').next().unwrap_or(&agent.file)
}

/// Whether a Markdown file can be named `name`, with its `.md`.
fn names_file(name: &str) -> bool {
    plugin::antigravity_name(&format!("{name}.md")) && plugin::antigravity_name(name)
}

/// Front matter that OpenCode 2.5.1 takes in the file of a command, or with a
/// `mode`, of an agent. An agent gets no `name`, because that would be its ID in
/// place of its file's path.
fn opencode_front(description: Option<&str>, mode: Option<&str>, model: Option<&str>) -> String {
    let mut front = "---\n".to_string();
    if let Some(description) = description {
        front += &format!("description: {}\n", json(description));
    }
    if let Some(mode) = mode {
        front += &format!("mode: {mode}\n");
    }
    if let Some(model) = model.filter(|model| opencode_model(model).is_ok()) {
        front += &format!("model: {}\n", json(model));
    }
    front + "---\n"
}

/// The warning for the field `key` in `file` of the plugin named `plugin`,
/// which [`opencode_front`] doesn't write, unless it is a `model` that OpenCode
/// takes. Without one, OpenCode uses the conversation's model, which is what
/// `inherit` asks for.
fn opencode_left_out(
    plugin: &str,
    (file, key): (&str, &str),
    model: Option<&str>,
) -> Option<String> {
    let why = match (key, model) {
        ("model", Some(model)) if model == "inherit" || opencode_model(model).is_ok() => {
            return None;
        }
        ("model", _) => "it names no provider, as OpenCode's `<provider>/<model>` does",
        _ => "`ap` writes no such field for OpenCode",
    };
    Some(format!(
        "`ap` leaves out `{key}` in the plugin `{plugin}`'s `{file}`, because {why}"
    ))
}

/// The front matter of `command`, from the plugin named `plugin`, for OpenCode,
/// and a warning for each field that OpenCode can't take.
fn opencode_command(command: &Command, plugin: &str) -> (String, Vec<String>) {
    let model = command.model.as_deref();
    let warnings = (command.fields.iter())
        .filter(|(_, key)| key != "description")
        .filter_map(|(file, key)| opencode_left_out(plugin, (file, key), model))
        .collect();
    let front = opencode_front(command.description.as_deref(), None, model);
    (front, warnings)
}

/// The front matter of `agent`, from `plugin`, for OpenCode, and a warning for
/// each field, and each of its `tools`, that OpenCode can't take. What its
/// `tools` and `disallowedTools` say is in [`opencode_limits`].
fn opencode_agent(agent: &Agent, plugin: &Plugin) -> (String, Vec<String>) {
    const TAKEN: [&str; 6] = [
        "name",
        "description",
        "when_to_use",
        "when-to-use",
        "tools",
        "disallowedTools",
    ];
    let model = agent.model.as_deref();
    let mut warnings: Vec<String> = (agent.fields.iter())
        .filter(|key| !TAKEN.contains(&key.as_str()))
        .filter_map(|key| opencode_left_out(&plugin.name, (&agent.file, key), model))
        .collect();
    warnings.extend(opencode_limits(agent, plugin).1.iter().map(|(key, tool)| {
        let why = match tool.starts_with("mcp__") {
            true => "`ap` can't tell which tools OpenCode has for it",
            false => "OpenCode has no such tool",
        };
        format!(
            "`ap` leaves out `{tool}` from `{key}` in the plugin `{}`'s `{}`, because {why}",
            plugin.name, agent.file
        )
    }));
    let front = opencode_front(agent.description.as_deref(), Some("subagent"), model);
    (front, warnings)
}

/// A warning for each command of `plugin` that runs a shell command, which
/// `harness` would run without asking, though `mode` says to ask. OpenCode 2.5.1
/// runs one before the model sees the command, and checks no permission.
pub fn unasked(harness: Harness, mode: Mode, plugin: &Plugin) -> Vec<String> {
    let asks = matches!(mode, Mode::Read | Mode::Ask | Mode::Edit);
    (plugin.commands.iter())
        .filter(|it| asks && harness == Harness::OpenCode && it.runs_shell && names_file(&it.name))
        .map(|command| {
            format!(
                "OpenCode runs the shell commands in the plugin `{}`'s command `{}` without \
                 asking, whatever `MODE` says",
                plugin.name, command.name
            )
        })
        .collect()
}

/// Each subagent of `plugin` that OpenCode loads, by its ID, with its limits.
pub fn opencode_subagents(plugin: &Plugin) -> Vec<(String, opencode::Limits)> {
    (agents(Harness::OpenCode, plugin))
        .filter(|(_, why)| why.is_none())
        .map(|(agent, _)| {
            let id = super::shown(
                Harness::OpenCode,
                &plugin.name,
                plugin::Kind::Agent,
                &agent.name,
            );
            (id, opencode_limits(agent, plugin).0)
        })
        .collect()
}

/// What the `tools` and `disallowedTools` of `agent`, from `plugin`, let it do
/// in OpenCode, and what has no equivalent there, after the field that names it:
/// each of its `tools` that OpenCode doesn't have, and each MCP server's tool that
/// [`opencode_actions`] finds none for.
/// One that may use only some tools still needs the permission for a file outside
/// OpenCode's workspace, as `explore` does. One written for Antigravity can't name
/// an MCP server's tool, and has each server's, so it keeps its plugin's.
fn opencode_limits<'a>(
    agent: &'a Agent,
    plugin: &Plugin,
) -> (opencode::Limits, Vec<(&'static str, &'a str)>) {
    let actions = |tool: &str| opencode_actions(tool, &plugin.name);
    let mut unknown = Vec::new();
    let allowed = agent.tools.as_ref().map(|tools| {
        let mut allowed: Vec<opencode::Action> = vec!["external_directory".into()];
        for tool in tools {
            let actions = actions(tool);
            if actions.is_empty() {
                unknown.push(("tools", tool.as_str()));
            }
            allowed.extend(actions);
        }
        if plugin.format == Format::Antigravity {
            let servers = plugin
                .servers
                .iter()
                .map(|server| opencode_server_action(&server.name, "*"));
            allowed.extend(servers);
        }
        once_each(allowed)
    });
    let mut denied = Vec::new();
    for tool in &agent.disallowed_tools {
        let actions = actions(tool);
        if actions.is_empty() && tool.starts_with("mcp__") {
            unknown.push(("disallowedTools", tool.as_str()));
        }
        denied.extend(actions);
    }
    let limits = opencode::Limits {
        allowed,
        denied: once_each(denied),
    };
    (limits, unknown)
}

/// `items`, with each one only where it is first.
fn once_each<T: Eq + Hash>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut once = Once(HashMap::new());
    items.into_iter().for_each(|item| once.add(item));
    once.in_order()
}

/// Items, each with how many others came before it was first added.
struct Once<T>(HashMap<T, usize>);

impl<T: Eq + Hash> Once<T> {
    fn add(&mut self, item: T) {
        let before = self.0.len();
        self.0.entry(item).or_insert(before);
    }

    /// The items, in the order they were first added.
    fn in_order(self) -> Vec<T> {
        let mut items: Vec<(T, usize)> = self.0.into_iter().collect();
        items.sort_unstable_by_key(|&(_, before)| before);
        items.into_iter().map(|(item, _)| item).collect()
    }
}

/// The permissions that OpenCode asks for `tool`, as a subagent of the plugin
/// named `plugin` names it, or none when OpenCode doesn't have it. Claude Code
/// names a tool of an MCP server `mcp__<server>__<tool>`, and every one of a
/// server without its tool, and has `plugin_<plugin>_` before the name of a
/// plugin's server. A server's name can hold a `__` too, so there is one for each
/// place where it can end. There is none for `mcp__*`, every server's tools, or
/// for another plugin's server, because nothing says where the plugin's name
/// ends, or for a name longer than any tool's. Claude Code reads no more than the name of a tool with a rule in
/// parentheses, such as `Bash(git:*)`.
fn opencode_actions(tool: &str, plugin: &str) -> Vec<opencode::Action> {
    let name = super::strip_tool_rule(tool);
    let Some(of_server) = name.strip_prefix("mcp__") else {
        let found = OPENCODE_TOOLS.iter().find(|(one, _)| *one == name);
        return found.map_or(Vec::new(), |(_, actions)| {
            actions.iter().map(|&action| action.into()).collect()
        });
    };
    let candidates = opencode::plugin_mcp_candidates(of_server, plugin);
    let Some((whole, split)) = candidates.split_last() else {
        return Vec::new();
    };
    if split.is_empty() {
        vec![opencode_server_action(whole.0, "*")]
    } else {
        split
            .iter()
            .map(|(server, tool)| opencode_server_action(server, tool.unwrap_or("*")))
            .collect()
    }
}

/// The permission that OpenCode 2.5.1 asks for `tool` of the MCP server named
/// `server`, where a `*` stands for any text.
fn opencode_server_action(server: &str, tool: &str) -> opencode::Action {
    let tool: Vec<String> = tool.split('*').map(super::mcp_sanitize_utf16).collect();
    format!("{}_{}", super::mcp_sanitize_utf16(server), tool.join("*")).into()
}

/// The front matter of `agent`, from `plugin`, as Claude Code 2.1.323 reads it,
/// and a warning for each of its `tools` that `ap` knows none for there, or
/// `None` when the file can stay as written: `agent` sets no `tools`, or
/// `plugin` isn't written for Antigravity. A `tools` limits MCP servers' tools
/// too, and Antigravity gives every subagent each server's, so it gets those of
/// its plugin's.
fn claude_front(agent: &Agent, plugin: &Plugin) -> Option<(String, Vec<String>)> {
    let written = (agent.tools.as_ref()).filter(|_| plugin.format == Format::Antigravity)?;
    let mut tools: Vec<String> = Vec::new();
    let mut warnings = Vec::new();
    for tool in written {
        match claude_names(tool) {
            Some(names) => tools.extend(names.into_iter().map(str::to_string)),
            None => warnings.push(format!(
                "`ap` knows no Claude Code tool for `{tool}`, so it leaves it out of the plugin \
                 `{}`'s subagent `{}`",
                plugin.name, agent.name
            )),
        }
    }
    tools.extend((plugin.servers.iter()).map(|server| {
        let server = claude::mcp_server_name(Some(&plugin.name), &server.name);
        format!("mcp__{server}")
    }));
    let list = |tools: &[String]| {
        let tools: Vec<String> = tools.iter().map(|tool| json(tool)).collect();
        format!("[{}]", tools.join(", "))
    };
    let denied = Some(&agent.disallowed_tools).filter(|tools| !tools.is_empty());
    let fields = [
        ("name", Some(json(&agent.own_name))),
        ("description", agent.description.as_deref().map(json)),
        ("model", agent.model.as_deref().map(json)),
        ("tools", Some(list(&once_each(tools)))),
        ("disallowedTools", denied.map(|tools| list(tools))),
    ];
    let fields: String = (fields.into_iter())
        .filter_map(|(key, value)| Some(format!("{key}: {}\n", value?)))
        .collect();
    Some((format!("---\n{fields}---\n"), warnings))
}

/// What a subagent's `tools` names `tool` by in Claude Code 2.1.323, where
/// `tool` is as one written for Antigravity names it, or `None` when `ap` knows
/// no name there. A name in Claude Code's own form stays. Antigravity 1.5.30
/// gives every subagent `manage_task`, which can't start a command, and each MCP
/// server's tools, so those two add nothing.
fn claude_names(tool: &str) -> Option<Vec<&str>> {
    if matches!(tool, "manage_task" | ANTIGRAVITY_MCP_TOOL) {
        return Some(Vec::new());
    }
    if tool.starts_with("mcp__") || tool.starts_with(|c: char| c.is_ascii_uppercase()) {
        return Some(vec![tool]);
    }
    let (_, own, _) = (ANTIGRAVITY_OWN_TOOLS.into_iter()).find(|(name, ..)| *name == tool)?;
    let mut names: Vec<&str> = own.into_iter().collect();
    // Claude Code has no `MultiEdit` any more.
    let guide = (ANTIGRAVITY_TOOLS.iter())
        .filter(|(name, tools)| tools.contains(&tool) && *name != "MultiEdit");
    names.extend(guide.map(|(name, _)| *name));
    (!names.is_empty()).then_some(names)
}

/// The front matter of `agent`, from the plugin named `plugin`, as
/// Antigravity 1.5.30 reads it, and a warning for each tool that it can't
/// give or keep from `agent`. Antigravity loads no subagent with a `model` of
/// Claude Code's, with `tools` as text, or without a `name` and a
/// `description`, so those three keys are all it gets. An MCP server's tool
/// isn't one of `tools`, because Antigravity gives every subagent each
/// server's tools, even with its `inheritMcp: false`.
fn antigravity_front(agent: &Agent, plugin: &str) -> (String, Vec<String>) {
    let known = |tool: &str| {
        let name = super::strip_tool_rule(tool);
        (ANTIGRAVITY_TOOLS.iter()).find_map(|(one, tools)| (*one == name).then_some(*tools))
    };
    let denied: Vec<&str> = (agent.disallowed_tools.iter())
        .filter_map(|tool| known(tool))
        .flatten()
        .copied()
        .collect();
    let allowed: Vec<&str> = match &agent.tools {
        Some(tools) => tools.iter().map(String::as_str).collect(),
        None => ANTIGRAVITY_TOOLS.iter().map(|(tool, _)| *tool).collect(),
    };
    let mut tools: Vec<&str> = Vec::new();
    let mut warnings = Vec::new();
    for tool in allowed {
        match known(tool) {
            Some(names) => {
                for name in names.iter().filter(|name| !denied.contains(name)) {
                    if !tools.contains(name) {
                        tools.push(name);
                    }
                }
            }
            None if tool.starts_with("mcp__") => {}
            None => warnings.push(format!(
                "Antigravity has no `{tool}` tool, so `ap` leaves it out of the plugin \
                 `{plugin}`'s subagent `{}`",
                agent.name
            )),
        }
    }
    let kept = (agent.disallowed_tools.iter()).filter(|tool| tool.starts_with("mcp__"));
    warnings.extend(kept.map(|tool| {
        format!(
            "Antigravity gives each subagent every MCP server's tools, so the plugin \
             `{plugin}`'s subagent `{}` keeps `{tool}`, which its `disallowedTools` names",
            agent.name
        )
    }));
    let description = match &agent.description {
        Some(description) => json(description),
        None => json(&format!("Agent from {plugin} plugin")),
    };
    let front = format!(
        "---\nname: {}\ndescription: {description}\ntools: [{}]\n---\n",
        json(&agent.own_name),
        tools.join(", ")
    );
    (front, warnings)
}

/// Whether a group with `matcher` runs for `name` in Claude Code: a tool's, or
/// for `SessionStart`, what started the session. `startup` is a conversation
/// that starts, the only time Antigravity 1.5.30 runs such a group.
fn runs_for(matcher: &Value, name: &str) -> bool {
    match matcher {
        Value::Null => true,
        Value::String(matcher) => {
            matches!(matcher.as_str(), "" | "*")
                || (parts(matcher, Harness::Claude).iter()).any(|part| part.covers(name))
        }
        _ => false,
    }
}

/// `group` with a matcher for `Bash` alone.
fn for_commands(group: &Value) -> Value {
    let bash = ("matcher".to_string(), Value::String("Bash".to_string()));
    let others = (group.as_object().into_iter().flatten()).filter(|(key, _)| key != "matcher");
    Value::Object([bash].into_iter().chain(others.cloned()).collect())
}

/// `command`, from a hook of a plugin read in `format`, as `harness` runs it.
/// Antigravity 1.5.30 runs a hook in the folder of its `hooks.json`, with
/// `PLUGIN_ROOT` and `PLUGIN_DATA` set. Claude Code and Codex don't run one
/// in the plugin's folder. Claude Code sets only its own two variables, and
/// Codex sets both pairs, as `codex-rs/hooks/src/engine/discovery.rs` says at
/// tag `rust-v0.171.0`. A `cd` that fails exits 1, because 2 would block what
/// the hook is for.
fn hook_command(command: &str, harness: Harness, format: Format) -> String {
    const EXPORT: &str =
        "export PLUGIN_ROOT=\"$CLAUDE_PLUGIN_ROOT\" PLUGIN_DATA=\"$CLAUDE_PLUGIN_DATA\"; ";
    match (harness, format) {
        (Harness::Antigravity, _) => antigravity_command(command),
        (Harness::Claude, Format::Antigravity) => {
            format!("cd \"$CLAUDE_PLUGIN_ROOT\" || exit 1; {EXPORT}{command}")
        }
        (Harness::Claude, Format::Codex) => format!("{EXPORT}{}", substituted(command)),
        (Harness::Codex, Format::Antigravity) => {
            format!("cd \"$PLUGIN_ROOT\" || exit 1; {command}")
        }
        _ => command.to_string(),
    }
}

/// `command`, from a hook of a Codex plugin, as one that puts the value of each
/// variable in braces that Codex sets in its text before a shell reads that, as
/// Codex does. Claude Code 2.1.323 does so only for a handler with `args`. `ap`
/// can't write the values, because the data directory is in `CLAUDE_CONFIG_DIR`.
fn substituted(command: &str) -> String {
    let [root, data] = AGENT_PLUGINS_VARIABLES;
    let [claude_root, claude_data] = CLAUDE_VARIABLES;
    let variables = [root, data, claude_root, claude_data];
    match variables.iter().any(|variable| command.contains(variable)) {
        true => {
            let named = quoted(command, variables.map(|variable| (variable, variable)));
            format!("eval {named}")
        }
        false => command.to_string(),
    }
}

/// `text` in single quotes, for a shell, with each of `variables` in it as what
/// comes with that one, in double quotes.
fn quoted<'a>(text: &str, variables: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let text = (variables.into_iter()).fold(text.replace('\'', r"'\''"), |text, (variable, to)| {
        text.replace(variable, &format!("'\"{to}\"'"))
    });
    format!("'{text}'")
}

/// The command that runs `program` with `args`, from a hook of a Claude Code
/// plugin, in the shell of Codex or Antigravity. Claude Code 2.1.323 starts such
/// a program with no shell, so `exec` keeps a shell from running its own, such
/// as `echo`. In each argument and in the program, Claude Code puts a path in
/// place of its two variables, only in braces. Codex does so for Agent Plugins'
/// too, in the text of the whole command, so those are written in two parts.
fn program_command(program: &str, args: &[String], harness: Harness) -> String {
    let [root, data] = CLAUDE_VARIABLES;
    let (to_root, to_data) = match harness {
        // As in [`antigravity_command`].
        Harness::Antigravity => (".", "${PLUGIN_DATA}"),
        _ => (root, data),
    };
    let variables = [
        ("${PLUGIN_ROOT}", "$\"\"{PLUGIN_ROOT}"),
        ("${PLUGIN_DATA}", "$\"\"{PLUGIN_DATA}"),
        (root, to_root),
        (data, to_data),
    ];
    let words = (std::iter::once(program).chain(args.iter().map(String::as_str)))
        .map(|word| quoted(word, variables));
    format!("exec {}", words.collect::<Vec<_>>().join(" "))
}

/// Takes the `args` out of `fields`, a handler from a hook of a Claude Code
/// plugin, if it is a `command` one and they are a list of strings, as Claude
/// Code 2.1.323 needs. It doesn't run such a handler with any other `args`.
fn take_args(fields: &mut Vec<(String, Value)>) -> Option<Vec<String>> {
    (fields.iter()).find(|(key, it)| key == "type" && it.as_str() == Some("command"))?;
    let at = fields.iter().position(|(key, _)| key == "args")?;
    let args = (fields[at].1.as_array()?.iter())
        .map(|arg| arg.as_str().map(str::to_string))
        .collect::<Option<_>>()?;
    fields.remove(at);
    Some(args)
}

/// `matcher`, from a hook on a tool of a plugin written for another harness,
/// with `harness`'s names for the tools that it matches, or `None` without any.
/// With it comes each tool or part of the matcher that this leaves out, after
/// the name of the harness that `ap` knows no such tool in. For Antigravity,
/// the matcher is read as Claude Code reads it. For any other harness, it is
/// from an Antigravity plugin, and Antigravity 1.5.30 always matches the whole
/// name.
fn tool_matcher(matcher: &str, harness: Harness) -> (Option<String>, Vec<(&'static str, &str)>) {
    if matches!(matcher, "" | "*" | ".*") {
        return (Some(matcher.to_string()), Vec::new());
    }
    let to_antigravity = harness == Harness::Antigravity;
    let written = if to_antigravity {
        parts(matcher, Harness::Claude)
    } else {
        let mut found = Vec::new();
        matches_in(matcher, [true, true], 0, &mut found);
        found
    };
    let antigravity = super::name(Harness::Antigravity);
    let mut tools: Vec<&str> = Vec::new();
    let mut unknown = Vec::new();
    for part in written {
        if part.name.is_empty() {
            if part.start && part.end {
                continue;
            }
            return (Some("*".to_string()), Vec::new());
        }
        // Each tool's name, or the one of Antigravity's that `harness` lacks.
        let found: Vec<Result<&str, &str>> = match to_antigravity {
            true => antigravity_tools(&part).into_iter().map(Ok).collect(),
            false => (ANTIGRAVITY_OWN_TOOLS.into_iter())
                .filter(|(tool, ..)| part.covers(tool))
                .map(|(tool, claude, codex)| {
                    let name = match harness {
                        Harness::Codex => codex,
                        _ => claude,
                    };
                    name.ok_or(tool)
                })
                .chain(
                    part.every_mcp_tool(Harness::Antigravity)
                        .then_some(Ok(MCP_TOOLS)),
                )
                .collect(),
        };
        if found.is_empty() {
            unknown.push((antigravity, part.written));
        }
        for tool in found {
            match tool {
                Ok(tool) if !tools.contains(&tool) => tools.push(tool),
                Ok(_) => {}
                Err(tool) => unknown.push((super::name(harness), tool)),
            }
        }
    }
    if tools.is_empty() && unknown.is_empty() {
        unknown.push((antigravity, matcher));
    }
    let names = tools.join("|");
    let names = match tools.contains(&MCP_TOOLS) {
        // Claude Code and Codex look for a regular expression anywhere in a
        // name, so `Edit` would match `NotebookEdit`.
        true => format!("^({names})$"),
        false => names,
    };
    ((!tools.is_empty()).then_some(names), unknown)
}

/// `matcher`, from a hook on a tool of a Claude Code plugin for Codex, or of a
/// Codex plugin for Claude Code, with `harness`'s names for the tools that it
/// matches added. With it comes each tool or part of the matcher that `ap`
/// knows no tool for in `harness`. Those stay too, because the two share the
/// names of MCP servers' tools, and a part that `ap` can't read may match one.
/// Last comes whether it matches a tool whose `tool_input` has another form in
/// the other harness. Those are the ones that the two name differently: in
/// Codex 0.171.0, `apply_patch` has the patch in `command`, and `spawn_agent`
/// and `webrun` have arguments of their own.
fn widened_matcher(matcher: &str, harness: Harness) -> (String, Vec<&str>, bool) {
    if matches!(matcher, "" | "*" | ".*") {
        return (matcher.to_string(), Vec::new(), true);
    }
    let to_codex = harness == Harness::Codex;
    let from = match to_codex {
        true => Harness::Claude,
        false => Harness::Codex,
    };
    let written = parts(matcher, from);
    if written.is_empty() {
        return (matcher.to_string(), Vec::new(), false);
    }
    if (written.iter()).any(|part| part.name.is_empty() && !(part.start && part.end)) {
        return ("*".to_string(), Vec::new(), true);
    }
    let covers = |part: &Match, harness: Harness, tool: &str| {
        let alias = |(alias, of): &(&str, &str)| *of == tool && part.covers(alias);
        part.covers(tool) || (harness == Harness::Codex && CODEX_ALIASES.iter().any(alias))
    };
    let mut names: Vec<&str> = Vec::new();
    let mut unknown = Vec::new();
    let mut differs = false;
    for part in &written {
        let mut known = part.name.contains("mcp__") || part.every_mcp_tool(from);
        for (tool, claude, codex) in claude_tools() {
            let renamed = claude.is_some() && codex.is_some() && claude != codex;
            let codex = codex.into_iter().flat_map(|names| names.split('|'));
            let in_claude = match to_codex {
                true => part.covers(tool),
                false => claude.is_some_and(|name| part.covers(name)),
            };
            let in_codex = (codex.clone()).any(|name| covers(part, Harness::Codex, name));
            known |= in_claude || in_codex;
            differs |= renamed && (in_claude || in_codex);
            if to_codex && in_claude {
                if codex.clone().next().is_none() {
                    unknown.push(tool);
                }
                names.extend(codex);
            } else if !to_codex && in_codex {
                names.extend(claude);
            }
        }
        if !known {
            unknown.push(part.written);
        }
    }
    let listed = whole_names(matcher, from);
    let mut widened = match (listed, whole_names(matcher, harness)) {
        (true, false) => {
            let parts: Vec<&str> = written.iter().map(|part| part.name).collect();
            parts.join("|")
        }
        (false, true) => format!("({matcher})"),
        _ => matcher.to_string(),
    };
    names.retain(|name| !written.iter().any(|part| covers(part, harness, name)));
    let names = once_each(names).join("|");
    if !names.is_empty() {
        widened += &match listed {
            true => format!("|{names}"),
            false => format!("|^({names})$"),
        };
    }
    if listed && !whole_names(&widened, harness) {
        widened = format!("^({widened})$");
    }
    (widened, unknown, differs)
}

/// Each name that a Claude Code plugin's matcher can have for a tool, with what
/// a matcher names the same tool by in Claude Code 2.1.323 and in Codex 0.171.0,
/// as [`ANTIGRAVITY_OWN_TOOLS`] has them.
fn claude_tools() -> impl Iterator<Item = (&'static str, Option<&'static str>, Option<&'static str>)>
{
    ANTIGRAVITY_MATCHES.into_iter().filter_map(|(name, tools)| {
        let own = (ANTIGRAVITY_OWN_TOOLS.into_iter()).find(|(tool, ..)| tools.contains(tool));
        own.map(|(_, claude, codex)| (name, claude, codex))
    })
}

/// Antigravity's names for the tools that `part` of a matcher matches in
/// Claude Code, and for a tool of its own that `part` names.
fn antigravity_tools(part: &Match) -> Vec<&'static str> {
    (ANTIGRAVITY_MATCHES.iter())
        .filter(|(tool, _)| part.covers(tool))
        .flat_map(|(_, tools)| tools.iter().copied())
        .chain(
            (ANTIGRAVITY_OWN_TOOLS.iter())
                .map(|(tool, ..)| *tool)
                .filter(|tool| part.name == *tool),
        )
        .chain((ANTIGRAVITY_MCP_TOOLS.into_iter()).filter(|_| part.every_mcp_tool(Harness::Claude)))
        .collect()
}

/// The alternatives of `matcher`, from a hook of a plugin written for another
/// harness, as `harness`, Claude Code 2.1.323 or Codex 0.171.0, reads it. It
/// compares whole names when the matcher holds only names, and otherwise looks
/// for a regular expression anywhere in the name, which is a tool's, or for
/// `SessionStart`, what started the session.
fn parts(matcher: &str, harness: Harness) -> Vec<Match<'_>> {
    let mut parts = Vec::new();
    if whole_names(matcher, harness) {
        let names = matcher.split(['|', ',']).map(str::trim);
        parts.extend(names.filter(|name| !name.is_empty()).map(|name| Match {
            written: name,
            name,
            start: true,
            end: true,
        }));
    } else {
        matches_in(matcher, [false, false], 0, &mut parts);
    }
    parts
}

/// Whether `harness`, Claude Code 2.1.323 or Codex 0.171.0, reads `matcher` as a
/// list of whole names, and not as a regular expression. Codex's rule is in
/// `codex-rs/hooks/src/engine/matcher.rs` at tag `rust-v0.171.0`.
fn whole_names(matcher: &str, harness: Harness) -> bool {
    let others = match harness {
        Harness::Codex => "_|",
        _ => "_-|, ",
    };
    (matcher.chars()).all(|c| c.is_ascii_alphanumeric() || others.contains(c))
}

/// One alternative of a matcher: the text it looks for in a name, and
/// whether the name has to start and end with it. A text that is more of a
/// regular expression than that is in no name.
struct Match<'a> {
    written: &'a str,
    name: &'a str,
    start: bool,
    end: bool,
}

impl Match<'_> {
    /// Whether it matches every name that starts as `harness` starts those of
    /// MCP servers' tools.
    fn every_mcp_tool(&self, harness: Harness) -> bool {
        let prefix = match harness {
            Harness::Antigravity => "mcp_",
            _ => "mcp__",
        };
        !self.end
            && match self.start {
                true => prefix.starts_with(self.name),
                false => prefix.contains(self.name),
            }
    }

    fn covers(&self, name: &str) -> bool {
        match (self.start, self.end) {
            (true, true) => name == self.name,
            (true, false) => name.starts_with(self.name),
            (false, true) => name.ends_with(self.name),
            (false, false) => name.contains(self.name),
        }
    }
}

/// Adds each alternative of the regular expression `text` to `found`, where
/// `ends` says whether what is around `text` ties it to the start and the end
/// of a name. It reads groups up to 8 deep.
fn matches_in<'a>(text: &'a str, ends: [bool; 2], depth: usize, found: &mut Vec<Match<'a>>) {
    let each = alternatives(text).unwrap_or_else(|| vec![text]);
    if each.len() > 1 {
        for one in each {
            matches_in(one, ends, depth, found);
        }
        return;
    }
    let [mut start, mut end] = ends;
    let mut name = text;
    if let Some(rest) = name.strip_prefix('^') {
        (name, start) = (rest, true);
    }
    if let Some(rest) = name.strip_suffix('$') {
        (name, end) = (rest, true);
    }
    if let Some(rest) = name.strip_prefix(".*") {
        (name, start) = (rest, false);
    }
    if let Some(rest) = name.strip_suffix(".*") {
        (name, end) = (rest, false);
    }
    let group = (name.strip_prefix("(?:"))
        .or_else(|| name.strip_prefix('(').filter(|it| !it.starts_with('?')))
        .and_then(|rest| rest.strip_suffix(')'));
    match group {
        Some(group) if depth < 8 && alternatives(group).is_some() => {
            matches_in(group, [start, end], depth + 1, found);
        }
        _ => found.push(Match {
            written: text,
            name,
            start,
            end,
        }),
    }
}

/// The alternatives of the regular expression `text`, which a `|` outside a
/// group and a class separates, or `None` if a group, a class, or an escape in
/// it has no end.
fn alternatives(text: &str) -> Option<Vec<&str>> {
    let mut found = Vec::new();
    let (mut from, mut groups, mut class) = (0, 0_usize, false);
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next()?;
            }
            ']' => class = false,
            _ if class => {}
            '[' => class = true,
            '(' => groups += 1,
            ')' => groups = groups.checked_sub(1)?,
            '|' if groups == 0 => {
                found.push(&text[from..at]);
                from = at + 1;
            }
            _ => {}
        }
    }
    found.push(&text[from..]);
    (groups == 0 && !class).then_some(found)
}

/// The whole seconds of a hook handler's `timeout`, rounded up, if it is a
/// number above 0. Antigravity 1.5.30 skips a hooks file with a timeout that
/// isn't a whole number of 32 bits, and Codex one whose timeout is negative or
/// a fraction, because its `HookHandlerConfig` reads a `u64`.
fn whole_seconds(timeout: &Value) -> Option<f64> {
    let Value::Number(number) = timeout else {
        return None;
    };
    let seconds: f64 = number.parse().ok()?;
    (seconds > 0.0).then(|| seconds.ceil())
}

/// `command`, from a hook of a plugin written for another harness, as
/// Antigravity runs it, in a shell in the plugin's folder: Claude Code's
/// variable for the plugin's directory, braced or not, as `.`, as
/// `agy plugin import claude` writes it, and the one for its data directory
/// as `PLUGIN_DATA`, which Antigravity sets. Antigravity 1.5.30 sets
/// `PLUGIN_ROOT` too, but its validator warns that older versions don't.
fn antigravity_command(command: &str) -> String {
    const NAMES: [(&str, &str); 2] = [
        ("CLAUDE_PLUGIN_ROOT", "."),
        ("CLAUDE_PLUGIN_DATA", "${PLUGIN_DATA}"),
    ];
    let mut out = String::new();
    let mut rest = command;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let found = NAMES.iter().find_map(|&(name, to)| {
            let braced = (rest.strip_prefix('{'))
                .and_then(|it| it.strip_prefix(name))
                .and_then(|it| it.strip_prefix('}'));
            let bare = (rest.strip_prefix(name))
                .filter(|it| !it.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'));
            braced.or(bare).map(|after| (to, after))
        });
        match found {
            Some((to, after)) => {
                out.push_str(to);
                rest = after;
            }
            None => out.push('$'),
        }
    }
    out + rest
}

/// Takes out of `group` each handler that `why` gives a warning for, and
/// gives those warnings, in order. The rest of the group stays as written.
fn take_handlers(group: &mut Value, why: impl Fn(&Value) -> Option<String>) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(handlers) = handlers(group) {
        handlers.retain(|handler| {
            let warning = why(handler);
            let kept = warning.is_none();
            warnings.extend(warning);
            kept
        });
    }
    warnings
}

/// The handlers in a group of hooks, under its `hooks`, if they are a list.
fn handlers(group: &mut Value) -> Option<&mut Vec<Value>> {
    match member(group, "hooks") {
        Some(Value::Array(handlers)) => Some(handlers),
        _ => None,
    }
}

/// The value of `name` in a group of hooks, to change it.
fn member<'a>(group: &'a mut Value, name: &str) -> Option<&'a mut Value> {
    let Value::Object(members) = group else {
        return None;
    };
    (members.iter_mut()).find_map(|(key, value)| (key == name).then_some(value))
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
        Part::Rules => "rules",
    };
    let at = match left_out.key {
        Some(key) => format!("`{key}` in `{}`", left_out.file),
        None => format!("`{}`", left_out.file),
    };
    let why = match left_out.part {
        Part::Hooks => "Codex loads no hooks from a root `plugin.json`".to_string(),
        _ => format!("`ap` renders none for {}", super::name(harness)),
    };
    format!("`ap` leaves out the plugin `{name}`'s {what} in {at}, because {why}")
}

/// `server`, read from a plugin in `format`, as a Claude Code plugin's
/// `.mcp.json` takes it. A path in the plugin is in
/// `${CLAUDE_PLUGIN_ROOT}`. An Agent Plugins server with no `cwd` starts in
/// the plugin, as Codex starts it.
fn for_claude(server: &Server, format: Format) -> Server {
    let mut transport = renamed(server, &AGENT_PLUGINS_VARIABLES, &CLAUDE_VARIABLES);
    if let Transport::Stdio { command, cwd, .. } = &mut transport {
        if let Some(path) = in_plugin(command) {
            *command = join(CLAUDE_VARIABLES[0], &path);
        }
        *cwd = plugin_cwd(cwd.take(), format, CLAUDE_VARIABLES[0]);
    }
    Server {
        name: server.name.clone(),
        transport,
        by_name: server.by_name.clone(),
    }
}

/// Why `harness` can't start `server`, if it doesn't have its transport.
fn no_transport(harness: Harness, server: &Server) -> Option<String> {
    let missing = super::missing_transport(harness, &server.transport)?;
    let shown = super::name(harness);
    Some(format!("{shown} has no `{missing}` transport"))
}

/// `server`, read from a Claude Code or Codex plugin, as an Agent Plugins
/// `mcp.json` has it for Codex, or, with `places` from [`codex_places`], as
/// the `.mcp.json` of a plugin with `.codex-plugin/plugin.json` has it, or
/// why Codex can't start it. Codex starts a stdio server's command only by a
/// bare name or a `./` path in the plugin. In the plugin's `.mcp.json`, it
/// expands no variable, so a stdio server's `args` and `env`, where Codex
/// expands `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` in `mcp.json`, get `places`
/// in place of them. And it starts a server there where its `cwd`
/// says, from the plugin, or else where Codex runs, so one with none gets
/// `.`, which starts it in the plugin, as Codex starts one in `mcp.json`.
fn for_codex(server: &Server, places: Option<&[String; 2]>) -> Result<Server, String> {
    if let Some(why) = no_transport(Harness::Codex, server) {
        return Err(why);
    }
    let mut transport = renamed(server, &CLAUDE_VARIABLES, &AGENT_PLUGINS_VARIABLES);
    if let Transport::Stdio { command, .. } = &mut transport {
        let started = match plugin_path(command) {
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
    if let Transport::Stdio { args, env, cwd, .. } = &mut transport
        && let Some(places) = places
    {
        let places = places.each_ref().map(String::as_str);
        let written = |(key, value)| (!server.by_name.given.contains(key)).then_some(value);
        for value in (args.iter_mut()).chain(env.iter_mut().filter_map(written)) {
            *value = replaced(value, &AGENT_PLUGINS_VARIABLES, &places);
        }
        cwd.get_or_insert_with(|| ".".to_string());
    }
    Ok(Server {
        name: server.name.clone(),
        transport,
        by_name: server.by_name.clone(),
    })
}

/// `server`, read from a plugin in `format`, as the `mcp_config.json` of an
/// Antigravity plugin named `name` has it, or why Antigravity can't start
/// it. Antigravity 1.5.30 expands `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` only
/// in a stdio server's `args`, `env`, and `cwd`, so a command that names a
/// file in the plugin gets its path in the guest. An Agent Plugins server
/// with no `cwd` starts in the plugin, as Codex starts it, and an Agent
/// Plugins or Codex server's `./` `cwd` is in the plugin, as Codex reads it.
fn for_antigravity(server: &Server, format: Format, name: &str) -> Result<Server, String> {
    if let Some(why) = no_transport(Harness::Antigravity, server) {
        return Err(why);
    }
    let mut transport = renamed(server, &CLAUDE_VARIABLES, &AGENT_PLUGINS_VARIABLES);
    if let Transport::Stdio { command, cwd, .. } = &mut transport {
        if let Some(path) = plugin_path(command) {
            *command = join(&antigravity::plugin_root(name), &path);
        }
        *cwd = match format {
            Format::ClaudeCode => cwd.take(),
            _ => plugin_cwd(cwd.take(), format, AGENT_PLUGINS_VARIABLES[0]),
        };
    }
    Ok(Server {
        name: server.name.clone(),
        transport,
        by_name: server.by_name.clone(),
    })
}

/// `server`, read from a plugin in `format` named `name`, as OpenCode gets it,
/// with the plugin's directories in the guest in place of the variables that name
/// them. Where it starts is as [`for_claude`] says.
fn for_opencode(server: &Server, format: Format, name: &str) -> Server {
    let places = [opencode_root(name), opencode_data(name)];
    let places = places.each_ref().map(String::as_str);
    let mut server = server.clone();
    for variables in [&CLAUDE_VARIABLES, &AGENT_PLUGINS_VARIABLES] {
        server.transport = renamed(&server, variables, &places);
    }
    let mut transport = server.transport;
    if let Transport::Stdio { command, cwd, .. } = &mut transport {
        if let Some(path) = in_plugin(command) {
            *command = join(places[0], &path);
        }
        *cwd = plugin_cwd(cwd.take(), format, places[0]).map(|cwd| match cwd.starts_with('/') {
            true => format!("/{}", super::parts(&cwd).join("/")),
            false => cwd,
        });
    }
    Server {
        name: server.name.clone(),
        transport,
        by_name: server.by_name.clone(),
    }
}

/// The directory in the guest of the plugin named `name`, under OpenCode.
fn opencode_root(name: &str) -> String {
    format!("{}/{name}", opencode::PLUGINS)
}

/// The data directory in the guest of the plugin named `name`, under OpenCode.
fn opencode_data(name: &str) -> String {
    format!("{}/{name}", opencode::PLUGIN_DATA)
}

/// The path in the plugin that a stdio server's `command` names after
/// `${PLUGIN_ROOT}/`, or as [`in_plugin`] finds it.
fn plugin_path(command: &str) -> Option<String> {
    let root = format!("{}/", AGENT_PLUGINS_VARIABLES[0]);
    match command.strip_prefix(&root) {
        Some(path) => {
            (extensions::mcp::inside(path).is_some_and(|depth| depth > 0)).then(|| path.to_string())
        }
        None => in_plugin(command),
    }
}

/// A stdio server's `cwd`, read from a plugin in `format`, below `root`,
/// which names the plugin: a `./` path from the plugin, and the plugin
/// itself for an Agent Plugins server with none.
fn plugin_cwd(cwd: Option<String>, format: Format, root: &str) -> Option<String> {
    match (cwd, format) {
        (None, Format::AgentPlugins) => Some(root.to_string()),
        (None, _) => None,
        (Some(cwd), _) => Some(match cwd.strip_prefix("./") {
            Some(path) => join(root, path.trim_end_matches('/')),
            None => cwd,
        }),
    }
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

/// The directory in the guest of the plugin named `name`, and the data
/// directory that Codex 0.171.0 gives the hooks of a plugin with
/// `.codex-plugin/plugin.json`, as `PLUGIN_ROOT` and `PLUGIN_DATA`:
/// `plugins/data/<plugin>-<marketplace>` in its home, as `plugin_data_root`
/// in `codex-rs/core-plugins/src/store.rs` and the hook environment in
/// `codex-rs/hooks/src/engine/discovery.rs` say at tag `rust-v0.171.0`. Codex
/// makes a data directory only for a plugin with a root `plugin.json`, as
/// `load_mcp_servers_from_file` in `codex-rs/core-plugins/src/loader.rs` does.
fn codex_places(name: &str) -> [String; 2] {
    [
        format!("{}/{}", codex::PLUGINS, codex::plugin_dir(name)),
        format!("{}/{name}-{}", codex::PLUGIN_DATA, codex::MARKETPLACE),
    ]
}

/// `text`, with each variable in `from` as the one at its place in `to`.
pub fn replaced(text: &str, from: &[&str; 2], to: &[&str; 2]) -> String {
    (from.iter().zip(to)).fold(text.to_string(), |text, (from, to)| text.replace(from, to))
}

/// The transport of `server`, with each variable in `from` as the one at its
/// place in `to`, in every value it has but one that it gets by name.
fn renamed(server: &Server, from: &[&str; 2], to: &[&str; 2]) -> Transport {
    let rename = |text: &String| replaced(text, from, to);
    let table = |table: &Table| {
        (table.iter())
            .map(|(key, value)| match server.by_name.given.contains(key) {
                true => (key.clone(), value.clone()),
                false => (key.clone(), rename(value)),
            })
            .collect()
    };
    match &server.transport {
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

/// The warning for `server` of the plugin named `name`, as `harness` reads it,
/// when it gets a `${...}` as it is, as [`unexpanded`] says.
fn unexpanded_warning(
    harness: Harness,
    name: &str,
    server: &Server,
    codex_plugin: bool,
) -> Option<String> {
    let variable = || unexpanded(server, harness, codex_plugin);
    match harness {
        Harness::Claude | Harness::OpenCode => None,
        Harness::Codex => Some(format!(
            "Codex expands no `{}` in a plugin's MCP server, so the plugin `{name}`'s MCP server \
             `{}` gets it as it is",
            variable()?,
            server.name
        )),
        Harness::Antigravity => Some(format!(
            "Antigravity expands no `{}` where the plugin `{name}`'s MCP server `{}` has it, so \
             the server gets it as it is",
            variable()?,
            server.name
        )),
    }
}

/// The first `${...}` in a server's values that the server gets as it is, which
/// under Codex none that it gets by name is.
/// Codex leaves any but the two it sets in `mcp.json`, and any at all in the
/// `.mcp.json` of a plugin with `.codex-plugin/plugin.json`, as
/// `parse_plugin_mcp_config` in `codex-rs/codex-mcp/src/plugin_config.rs`
/// reads it at tag `rust-v0.171.0`. Antigravity expands those two only in a
/// stdio server's `args`, `env`, and `cwd`, and `ap run` expands any other
/// that [`super::reference`] reads.
fn unexpanded(server: &Server, harness: Harness, codex_plugin: bool) -> Option<String> {
    let antigravity = harness == Harness::Antigravity;
    // Each value, with whether the harness sets the plugin's variables in
    // it.
    let written = |(key, value)| {
        let named = harness == Harness::Codex && server.by_name.given.contains(key);
        (!named).then_some(value)
    };
    let values: Vec<(&str, bool)> = match &server.transport {
        Transport::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            let rest = (args.iter().chain(env.iter().filter_map(written)))
                .chain(cwd)
                .map(|value| (value.as_str(), !codex_plugin));
            (std::iter::once((command.as_str(), !codex_plugin && !antigravity)))
                .chain(rest)
                .collect()
        }
        Transport::Http { url, headers }
        | Transport::Sse { url, headers }
        | Transport::WebSocket { url, headers } => (std::iter::once(url))
            .chain(headers.iter().filter_map(written))
            .map(|value| (value.as_str(), !codex_plugin && !antigravity))
            .collect(),
    };
    values.into_iter().find_map(|(value, set)| {
        let mut rest = value;
        while let Some(start) = rest.find("${") {
            let end = rest[start..]
                .find('}')
                .map_or(rest.len(), |end| start + end + 1);
            let variable = &rest[start..end];
            let expanded = match AGENT_PLUGINS_VARIABLES.contains(&variable) {
                true => set,
                false => {
                    antigravity
                        && (variable.strip_prefix("${"))
                            .and_then(|it| it.strip_suffix('}'))
                            .and_then(super::reference)
                            .is_some()
                }
            };
            if !expanded {
                return Some(variable.to_string());
            }
            rest = &rest[end..];
        }
        None
    })
}

type Table = std::collections::BTreeMap<String, String>;

/// `servers` as an Agent Plugins 1.0 `mcp.json`, which Codex reads for a
/// plugin with a root `plugin.json`, or, with `codex_plugin`, as the
/// `.mcp.json` Codex reads for one with `.codex-plugin/plugin.json`, whose
/// servers have no `type` and whose headers are `http_headers`. Only the latter
/// has keys for what a server gets by a variable's name.
fn codex_mcp(servers: &[Server], codex_plugin: bool) -> Vec<u8> {
    let entries: Vec<String> = (servers.iter())
        .filter_map(|server| {
            let mut fields = Vec::new();
            let table = |pairs: &Table| {
                let pairs: Vec<String> = (pairs.iter())
                    .map(|(key, value)| format!("{}: {}", json(key), json(value)))
                    .collect();
                format!("{{{}}}", pairs.join(", "))
            };
            let list = |items: &[&str]| {
                let items: Vec<String> = items.iter().map(|item| json(item)).collect();
                format!("[{}]", items.join(", "))
            };
            // What the server gets as it is, and by name.
            let split = |pairs: &Table| -> (Table, Table) {
                (pairs.clone().into_iter())
                    .partition(|(key, _)| !server.by_name.given.contains(key))
            };
            match &server.transport {
                Transport::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                } => {
                    if !codex_plugin {
                        fields.push("\"type\": \"stdio\"".to_string());
                    }
                    fields.push(format!("\"command\": {}", json(command)));
                    if !args.is_empty() {
                        let args: Vec<&str> = args.iter().map(String::as_str).collect();
                        fields.push(format!("\"args\": {}", list(&args)));
                    }
                    let (env, by_name) = split(env);
                    let (named, _) = codex::env(&by_name);
                    if !env.is_empty() {
                        fields.push(format!("\"env\": {}", table(&env)));
                    }
                    if !named.is_empty() {
                        fields.push(format!("\"env_vars\": {}", list(&named)));
                    }
                    if let Some(cwd) = cwd {
                        fields.push(format!("\"cwd\": {}", json(cwd)));
                    }
                }
                Transport::Http { url, headers } => {
                    if !codex_plugin {
                        fields.push("\"type\": \"streamable-http\"".to_string());
                    }
                    fields.push(format!("\"url\": {}", json(url)));
                    let (headers, by_name) = split(headers);
                    if !headers.is_empty() {
                        let key = match codex_plugin {
                            true => "http_headers",
                            false => "headers",
                        };
                        fields.push(format!("\"{key}\": {}", table(&headers)));
                    }
                    let (bearer, named, _) = codex::headers(&by_name);
                    if !named.is_empty() {
                        let named = (named.into_iter())
                            .map(|(header, name)| (header.to_string(), name.to_string()))
                            .collect();
                        fields.push(format!("\"env_http_headers\": {}", table(&named)));
                    }
                    if let Some(bearer) = bearer {
                        fields.push(format!("\"bearer_token_env_var\": {}", json(bearer)));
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
    let schema = match codex_plugin {
        true => String::new(),
        false => format!("\n  \"$schema\": {},", json(extensions::mcp::SCHEMA)),
    };
    format!(
        "{{{schema}\n  \"mcpServers\": {{\n{}\n  }}\n}}\n",
        entries.join(",\n")
    )
    .into_bytes()
}

/// A hooks file with `events`, each with its groups, in order.
fn hooks(events: &[(&str, Vec<Value>)]) -> Vec<u8> {
    let events: Vec<String> = (events.iter())
        .map(|(event, groups)| {
            let groups: Vec<String> = groups
                .iter()
                .map(|group| extensions::json::text(group, Layout::Spaced))
                .collect();
            format!("    {}: [{}]", json(event), groups.join(", "))
        })
        .collect();
    format!("{{\n  \"hooks\": {{\n{}\n  }}\n}}\n", events.join(",\n")).into_bytes()
}

/// Antigravity's `hooks.json` for the plugin `name`, with `events`, each
/// with its groups, in order: one hook named after the plugin. An event
/// that takes no matcher gets the handlers of its groups in a flat list.
fn antigravity_hooks(name: &str, events: &[(&str, Vec<Value>)]) -> Vec<u8> {
    let text = |value: &Value| extensions::json::text(value, Layout::Spaced);
    let events: Vec<String> = (events.iter())
        .map(|(event, groups)| {
            let items: Vec<String> = match plugin::ANTIGRAVITY_GROUPED.contains(event) {
                true => groups.iter().map(text).collect(),
                false => (groups.iter())
                    .filter_map(|group| group.get("hooks").and_then(Value::as_array))
                    .flatten()
                    .map(text)
                    .collect(),
            };
            format!("    {}: [{}]", json(event), items.join(", "))
        })
        .collect();
    format!(
        "{{\n  {}: {{\n{}\n  }}\n}}\n",
        json(name),
        events.join(",\n")
    )
    .into_bytes()
}
