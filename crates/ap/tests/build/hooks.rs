use super::antigravity_plugins::{ANTIGRAVITY_PLUGINS, antigravity_plugin};
use super::mcp::CODEX_MCP;
use super::plugins::{
    CODEX_PLUGINS, agent_plugin, claude_at, claude_plugin, file_text, plugin_files,
};
use super::skills::skill;
use super::*;

/// Writes `hooks/hooks.json` in the plugin at `dir`, with a hook that runs
/// `true` on each of `events`.
pub(super) fn plugin_hooks(dir: &Path, events: &[&str]) {
    let events: Vec<String> = (events.iter())
        .map(|event| {
            format!(
                "\"{event}\": [{{\"hooks\": [{{\"type\": \"command\", \"command\": \"true\"}}]}}]"
            )
        })
        .collect();
    fs::create_dir_all(dir.join("hooks")).unwrap();
    let hooks = format!("{{\"hooks\": {{{}}}}}\n", events.join(", "));
    fs::write(dir.join("hooks/hooks.json"), hooks).unwrap();
}

// spec(PLUGIN under Codex): A plugin with such a hook gets `.codex-plugin/plugin.json` for Codex instead, because Codex loads no hooks from a root `plugin.json`.
// spec(PLUGIN): `ap` takes out each file and folder that the harness would read a component from, and puts there the components that it renders.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
#[test]
fn a_plugin_with_a_hook_codex_fires_gets_codex_s_compatibility_manifest() {
    let scratch = Scratch::new("plugin-codex-hook");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    // `Notification` is Claude Code's, and Codex never fires it.
    plugin_hooks(&tools, &["Stop", "Notification"]);
    // Codex would read each of these in place of what `ap` writes. It reads
    // a root `plugin.json` with any Agent Plugins `$schema`.
    let schema = "{\"$schema\": \"https://agent-plugins.org/schemas/2.0.0/plugin.schema.json\", \
                  \"name\": \"tools\"}\n";
    fs::write(tools.join("plugin.json"), schema).unwrap();
    fs::write(tools.join(".app.json"), "{\"apps\": {}}\n").unwrap();
    skill(&tools.join(".codex-plugin/migrated-command-skills/hello"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex has no commands, so `ap` leaves out the plugin `tools`'s \
         command `hello`\n\
         Agentfile:3: warning: Codex never fires `Notification`, so `ap` leaves out the plugin \
         `tools`'s hooks on it\n"
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".codex-plugin/plugin.json",
            ".mcp.json",
            "commands/hello.md",
            "hooks/hooks.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    assert_eq!(
        file_text(&found, ".codex-plugin/plugin.json"),
        "{\n  \"name\": \"tools\"\n}\n"
    );
    // Codex's own form, which starts the server where its `cwd` says, from
    // the plugin.
    assert_eq!(
        file_text(&found, ".mcp.json"),
        "{\n  \"mcpServers\": {\n    \"notes\": {\n      \"command\": \"./server.sh\",\n      \
         \"cwd\": \".\"\n    }\n  }\n}\n"
    );
    assert_eq!(
        file_text(&found, "hooks/hooks.json"),
        "{\n  \"hooks\": {\n    \"Stop\": [{\"hooks\": [{\"type\": \"command\", \
         \"command\": \"true\"}]}]\n  }\n}\n"
    );
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no configuration");
    assert_eq!(file, "[plugins.\"tools@ap\"]\nenabled = true\n");
}

// spec(PLUGIN under Codex): A plugin rendered for Codex gets a root `plugin.json` in the Agent Plugins 1.0 format, unless the plugin has a hook on an event Codex fires, or an MCP server that names a variable by a key, as [PLUGIN across harnesses](#plugin-across-harnesses) says.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(Build): Anything it cannot translate is a build warning.
#[test]
fn a_plugin_with_only_hooks_codex_never_fires_keeps_a_root_plugin_json() {
    let scratch = Scratch::new("plugin-codex-unfired");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::remove_dir_all(tools.join("commands")).unwrap();
    plugin_hooks(&tools, &["Notification"]);
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex never fires `Notification`, so `ap` leaves out the plugin \
         `tools`'s hooks on it\n"
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "mcp.json",
            "plugin.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
}

/// A hook handler of Claude Code's that Codex doesn't have.
const HTTP_HANDLER: &str = "{\"type\": \"http\", \"url\": \"http://localhost:8080/hook\"}";

// spec(PLUGIN under Codex): In a plugin rendered for Codex, a hook handler whose `type` names a type Codex doesn't have, such as Claude Code's `http`, is left out with a build warning that names it, because Codex loads no hooks from a hooks file that has one.
// spec(PLUGIN under Codex): One whose `type` is `prompt` or `agent` is left out with a build warning that names it too, because Codex reads such a handler and never runs it.
// spec(PLUGIN under Codex): A hook left with no handlers is left out too, and doesn't count as a hook on an event Codex fires.
#[test]
fn a_hook_handler_codex_doesn_t_run_is_left_out_for_codex() {
    let scratch = Scratch::new("plugin-codex-handler");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::remove_dir_all(tools.join("commands")).unwrap();
    // Each group keeps the handlers of the two types Codex runs, and the
    // group with only an `http` handler goes.
    let http = HTTP_HANDLER;
    let hooks = format!(
        "{{\"hooks\": {{\"Stop\": [{{\"matcher\": \"\", \"hooks\": [{http}, {{\"type\": \
         \"command\", \"command\": \"true\"}}, {http}]}}], \"PreToolUse\": [{{\"matcher\": \
         \"Bash\", \"hooks\": [{http}]}}, {{\"hooks\": [{{\"type\": \"mcp_tool\", \"server\": \
         \"notes\", \"tool\": \"note\"}}, {{\"type\": \"prompt\", \"prompt\": \"Check.\"}}, \
         {{\"type\": \"agent\", \"prompt\": \"Check.\"}}]}}]}}}}\n"
    );
    fs::create_dir_all(tools.join("hooks")).unwrap();
    fs::write(tools.join("hooks/hooks.json"), hooks).unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains("Codex has no `http` hooks"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        format!(
            "Agentfile:3: warning: Codex has no `http` hooks, so `ap` leaves out the plugin \
             `tools`'s `http` hooks on `Stop`\n\
             Agentfile:3: warning: Codex has no `http` hooks, so `ap` leaves out the plugin \
             `tools`'s `http` hooks on `PreToolUse`\n\
             Agentfile:3: warning: Codex has no `prompt` hooks, so `ap` leaves out the plugin \
             `tools`'s `prompt` hooks on `PreToolUse`\n\
             Agentfile:3: warning: Codex has no `agent` hooks, so `ap` leaves out the plugin \
             `tools`'s `agent` hooks on `PreToolUse`\n\
             Agentfile:3: warning: {}\n",
            tool_call_warning("Codex", "tools", "PreToolUse")
        )
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert!(found.contains_key(".codex-plugin/plugin.json"), "{found:?}");
    assert_eq!(
        file_text(&found, "hooks/hooks.json"),
        "{\n  \"hooks\": {\n    \"Stop\": [{\"matcher\": \"\", \"hooks\": [{\"type\": \
         \"command\", \"command\": \"true\"}]}],\n    \"PreToolUse\": [{\"hooks\": [{\"type\": \
         \"mcp_tool\", \"server\": \"notes\", \"tool\": \"note\"}]}]\n  }\n}\n"
    );
}

/// Hook handlers with a field that Codex can't parse, each with that field,
/// and its value unless the handler lacks it.
const UNPARSED_HANDLERS: [(&str, &str, Option<&str>); 19] = [
    (r#"{"command": "true"}"#, "type", None),
    (r#"{"type": 5, "command": "true"}"#, "type", Some("5")),
    (r#"{"type": null}"#, "type", Some("null")),
    (r#""true""#, "type", None),
    (r#"{"type": "command"}"#, "command", None),
    (
        r#"{"type": "command", "command": ["true"]}"#,
        "command",
        Some(r#"["true"]"#),
    ),
    (
        r#"{"type": "command", "command": "true", "commandWindows": 1}"#,
        "commandWindows",
        Some("1"),
    ),
    (
        r#"{"type": "command", "command": "true", "command_windows": 1}"#,
        "command_windows",
        Some("1"),
    ),
    (
        r#"{"type": "command", "command": "true", "commandWindows": "a", "command_windows": "b"}"#,
        "command_windows",
        Some(r#""b""#),
    ),
    (
        r#"{"type": "command", "command": "true", "timeout": 18446744073709551616}"#,
        "timeout",
        Some("18446744073709551616"),
    ),
    (
        r#"{"type": "command", "command": "true", "timeout": "5"}"#,
        "timeout",
        Some(r#""5""#),
    ),
    (
        r#"{"type": "command", "command": "true", "timeout": -1.5}"#,
        "timeout",
        Some("-1.5"),
    ),
    (
        r#"{"type": "command", "command": "true", "async": null}"#,
        "async",
        Some("null"),
    ),
    (
        r#"{"type": "command", "command": "true", "statusMessage": 1}"#,
        "statusMessage",
        Some("1"),
    ),
    (
        r#"{"type": "command", "command": "true", "additionalContextLimit": 1.5}"#,
        "additionalContextLimit",
        Some("1.5"),
    ),
    (r#"{"type": "mcp_tool", "tool": "note"}"#, "server", None),
    (r#"{"type": "mcp_tool", "server": "notes"}"#, "tool", None),
    (
        r#"{"type": "mcp_tool", "server": "notes", "tool": "note", "input": {"a": [{"b": null}]}}"#,
        "input",
        Some(r#"{"a":[{"b":null}]}"#),
    ),
    // TOML has no whole number this large.
    (
        r#"{"type": "mcp_tool", "server": "notes", "tool": "note", "input": {"a": 9223372036854775808}}"#,
        "input",
        Some(r#"{"a":9223372036854775808}"#),
    ),
];

// spec(PLUGIN under Codex): A handler that lacks a field Codex needs, such as its `type`, or has one Codex can't parse, such as a `null` in the `input` of an `mcp_tool` handler, is left out with a build warning that names the field, because that fails the whole file too.
#[test]
fn a_hook_handler_codex_can_t_parse_is_left_out_for_codex() {
    // Codex reads every field of these, or ignores the ones it doesn't.
    const PARSED: [&str; 3] = [
        r#"{"type": "command", "command": "true", "timeout": 0, "async": false, "statusMessage": null, "additionalContextLimit": 5}"#,
        r#"{"type": "command", "command": "true", "timeout": null, "commandWindows": "true", "once": 1, "input": null}"#,
        r#"{"type": "mcp_tool", "server": "notes", "tool": "note", "input": {"a": [1, -1.5, 9223372036854775807, "b", true]}}"#,
    ];
    let scratch = Scratch::new("plugin-codex-unparsed");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::remove_dir_all(tools.join("commands")).unwrap();
    // The handlers that Codex parses are among those that it can't, and the
    // hook with none that it parses goes.
    let mut handlers: Vec<&str> = UNPARSED_HANDLERS.map(|(handler, _, _)| handler).to_vec();
    for (at, handler) in PARSED.into_iter().enumerate() {
        handlers.insert(2 * at + 1, handler);
    }
    let hooks = format!(
        "{{\"hooks\": {{\"Stop\": [{{\"hooks\": [{}]}}, {{\"hooks\": [{}]}}]}}}}\n",
        handlers.join(", "),
        UNPARSED_HANDLERS[0].0
    );
    fs::create_dir_all(tools.join("hooks")).unwrap();
    fs::write(tools.join("hooks/hooks.json"), hooks).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let mut warnings: Vec<String> = Vec::new();
    for (_, field, value) in UNPARSED_HANDLERS {
        let (hook, hooks) = match value {
            Some(value) => (
                format!("a hook's `{field}`"),
                format!("hooks with the `{field}` `{value}`"),
            ),
            None => (
                format!("a hook with no `{field}`"),
                format!("hooks with no `{field}`"),
            ),
        };
        let warning = format!(
            "Agentfile:3: warning: Codex can't parse {hook}, so `ap` leaves out the plugin \
             `tools`'s `Stop` {hooks}\n"
        );
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    assert_eq!(stderr(&output), warnings.concat());
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert_eq!(
        file_text(&found, "hooks/hooks.json"),
        format!(
            "{{\n  \"hooks\": {{\n    \"Stop\": [{{\"hooks\": [{}]}}]\n  }}\n}}\n",
            PARSED.join(", ")
        )
    );
}

// spec(PLUGIN under Codex): In a plugin rendered for Codex, a fraction of a second in a hook handler's `timeout` is rounded up, because Codex can parse only a whole number.
#[test]
fn a_fraction_of_a_second_in_a_hook_s_timeout_is_rounded_up_for_codex() {
    let scratch = Scratch::new("plugin-codex-timeout");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::remove_dir_all(tools.join("commands")).unwrap();
    fs::create_dir_all(tools.join("hooks")).unwrap();
    let hooks = |timeouts: &[&str]| {
        let handlers: Vec<String> = (timeouts.iter())
            .map(|timeout| {
                format!("{{\"type\": \"command\", \"command\": \"true\", \"timeout\": {timeout}}}")
            })
            .collect();
        handlers.join(", ")
    };
    // A whole number that Codex parses stays, even past 32 bits.
    let written = hooks(&[
        "1.5",
        "0.1",
        "2.0",
        "1e3",
        "7",
        "4294967296",
        "4294967296.5",
    ]);
    fs::write(
        tools.join("hooks/hooks.json"),
        format!("{{\"hooks\": {{\"Stop\": [{{\"hooks\": [{written}]}}]}}}}\n"),
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let rendered = hooks(&["2", "1", "2", "1000", "7", "4294967296", "4294967297"]);
    assert_eq!(
        file_text(&found, "hooks/hooks.json"),
        format!("{{\n  \"hooks\": {{\n    \"Stop\": [{{\"hooks\": [{rendered}]}}]\n  }}\n}}\n")
    );
}

// spec(PLUGIN under Codex): A hook left with no handlers is left out too, and doesn't count as a hook on an event Codex fires.
#[test]
fn a_plugin_whose_only_handlers_codex_doesn_t_have_gets_a_root_plugin_json() {
    let scratch = Scratch::new("plugin-codex-unread");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::remove_dir_all(tools.join("commands")).unwrap();
    let hooks = format!("{{\"hooks\": {{\"Stop\": [{{\"hooks\": [{HTTP_HANDLER}]}}]}}}}\n");
    fs::create_dir_all(tools.join("hooks")).unwrap();
    fs::write(tools.join("hooks/hooks.json"), hooks).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex has no `http` hooks, so `ap` leaves out the plugin \
         `tools`'s `http` hooks on `Stop`\n"
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "mcp.json",
            "plugin.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
}

// spec(PLUGIN): When the `hooks` key of its `extensions.com.openai` object or, when that object is absent, of `.codex-plugin/plugin.json` names any, a build warning names that key.
// spec(PLUGIN): Otherwise, a `hooks/hooks.json` gets the warning.
// spec(PLUGIN): A `hooks` key that is `null` or empty names none.
#[test]
fn an_agent_plugins_plugin_s_hooks_are_a_warning_for_codex() {
    let scratch = Scratch::new("plugin-codex-hooks");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    agent_plugin(&tools, "tools");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    fs::create_dir_all(tools.join("hooks")).unwrap();
    fs::write(tools.join("hooks/hooks.json"), "{\"hooks\": {}}\n").unwrap();
    let warned = |manifest: &str| {
        fs::write(tools.join("plugin.json"), manifest).unwrap();
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(1));
        stderr(&output)
    };
    let schema = "\"$schema\": \"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json\"";
    let message = warned(&format!("{{{schema}, \"name\": \"tools\"}}"));
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`hooks/hooks.json`"), "{message}");
    let message = warned(&format!(
        "{{{schema}, \"name\": \"tools\", \"extensions\": {{\"com.openai\": {{\"hooks\": \
         \"./hooks/hooks.json\"}}}}}}"
    ));
    assert!(
        message.contains("`extensions.com.openai.hooks` in `plugin.json`"),
        "{message}"
    );
    // A key that names none leaves `hooks/hooks.json` to the warning.
    let message = warned(&format!(
        "{{{schema}, \"name\": \"tools\", \"extensions\": {{\"com.openai\": {{\"hooks\": \
         []}}}}}}"
    ));
    assert!(message.contains("`hooks/hooks.json`"), "{message}");
}

// spec(PLUGIN across harnesses): A hook's command from an Antigravity plugin runs in the plugin's folder under Claude Code and Codex too, with `PLUGIN_ROOT` and `PLUGIN_DATA` set, as Antigravity runs it.
// spec(PLUGIN across harnesses): So `ap` writes a `cd` to that folder before the command, and for Claude Code, which sets neither variable, an `export` of both.
// spec(PLUGIN across harnesses): A hook handler from an Antigravity plugin with no `type` gets the type `command`, which is Antigravity's default, because Claude Code and Codex load no handler without one.
// spec(PLUGIN across harnesses): A plugin in Antigravity's format that keeps a `SessionStart` hook under Claude Code or Codex gets a build warning that names the event, because `ap` doesn't translate the hook's answer, and neither harness gives the model the `injectSteps` in it.
#[test]
fn an_antigravity_plugin_s_hook_runs_in_its_folder_under_claude_code_and_codex() {
    for (agent, harness, at, before) in hook_folders() {
        let scratch = Scratch::new(&format!("plugin-antigravity-hook-{}", &agent[..5]));
        let line = "PLUGIN ./tools";
        let dir = scratch.project("notes", &format!("AGENT {agent}\nOS minimal\n{line}\n"));
        let tools = dir.join("tools");
        antigravity_plugin(&tools, "tools");
        // Codex takes neither of these.
        fs::remove_dir_all(tools.join("agents")).unwrap();
        fs::remove_file(tools.join("mcp_config.json")).unwrap();
        fs::write(
            tools.join("hooks.json"),
            r#"{"lint": {
                "Stop": [{"command": "./scripts/lint.sh \"$PLUGIN_DATA\" || true", "timeout": 10}],
                "SessionStart": [{"command": "./start.sh"}, {"command": "./more.sh"}],
                "PreToolUse": [{"matcher": "", "hooks": [
                    {"type": "command", "command": "\"$PLUGIN_ROOT\"/check.sh"}]}]}}"#,
        )
        .unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        // One for each event, and none for its `Stop` hook.
        let expected = [
            session_start_warning(harness),
            tool_hook_warning(harness, "PreToolUse"),
        ]
        .map(|warning| format!("Agentfile:3: warning: {warning}\n"));
        assert_eq!(stderr(&output), expected.concat(), "{agent}");
        let found = plugin_files(&scratch, "notes", line, &at);
        let hooks = extensions::json::parse(&file_text(&found, "hooks/hooks.json")).unwrap();
        let before = before.replace('"', "\\\"");
        let expected = extensions::json::parse(&format!(
            r#"{{"hooks": {{
                "Stop": [{{"hooks": [{{"type": "command", "command":
                    "{before}./scripts/lint.sh \"$PLUGIN_DATA\" || true", "timeout": 10}}]}}],
                "SessionStart": [{{"hooks": [
                    {{"type": "command", "command": "{before}./start.sh", "timeout": 30}},
                    {{"type": "command", "command": "{before}./more.sh", "timeout": 30}}]}}],
                "PreToolUse": [{{"matcher": "", "hooks": [{{"type": "command", "command":
                    "{before}\"$PLUGIN_ROOT\"/check.sh", "timeout": 30}}]}}]}}}}"#
        ))
        .unwrap();
        assert_eq!(hooks, expected, "{agent}");
    }
}

// spec(PLUGIN across harnesses): In such a command, `${PLUGIN_ROOT}`, `${PLUGIN_DATA}`, `${CLAUDE_PLUGIN_ROOT}`, and `${CLAUDE_PLUGIN_DATA}` become the paths before a shell reads it, even inside single quotes, as under Codex.
// spec(PLUGIN across harnesses): So `ap` writes a command that has one of them as an `eval`, after the `export`.
#[test]
fn a_codex_plugin_s_hook_finds_its_plugin_in_single_quotes_under_claude_code() {
    // Each command, and what it prints with the plugin in `/a plugin` and its
    // data in `/its data`.
    let cases = [
        ("printf %s '${PLUGIN_ROOT}/check.py'", "/a plugin/check.py"),
        ("printf %s '${PLUGIN_DATA}'", "/its data"),
        ("printf %s '${CLAUDE_PLUGIN_ROOT}/a'", "/a plugin/a"),
        ("printf %s '${CLAUDE_PLUGIN_DATA}/a'", "/its data/a"),
        (
            "printf '%s,' \"${PLUGIN_ROOT}\" '${PLUGIN_ROOT}${PLUGIN_DATA}'",
            "/a plugin,/a plugin/its data,",
        ),
        (
            "sh -c 'printf \"it'\\''s %s\" \"${PLUGIN_ROOT}\"' || true",
            "it's /a plugin",
        ),
        (
            "cat <<'END'\nIt's ${PLUGIN_ROOT}\\n.\nEND",
            "It's /a plugin\\n.\n",
        ),
        // Codex leaves each of these to the shell.
        (
            "printf %s '$PLUGIN_ROOT ${PLUGIN_ROOT:-x} ${OTHER}'",
            "$PLUGIN_ROOT ${PLUGIN_ROOT:-x} ${OTHER}",
        ),
        ("printf %s \"$PLUGIN_DATA\"", "/its data"),
    ];
    let scratch = Scratch::new("plugin-codex-hook-quoted");
    let line = "PLUGIN ./hooked";
    let dir = scratch.project("notes", &format!("AGENT claude\nOS minimal\n{line}\n"));
    let hooked = dir.join("hooked");
    fs::create_dir_all(hooked.join(".codex-plugin")).unwrap();
    fs::create_dir_all(hooked.join("hooks")).unwrap();
    fs::write(
        hooked.join(".codex-plugin/plugin.json"),
        "{\"name\": \"hooked\"}\n",
    )
    .unwrap();
    let handlers: Vec<String> = (cases.iter())
        .map(|(command, _)| {
            let command = extensions::json::string(command);
            format!("{{\"type\": \"command\", \"command\": {command}}}")
        })
        .collect();
    let handlers = handlers.join(", ");
    fs::write(
        hooked.join("hooks/hooks.json"),
        format!("{{\"hooks\": {{\"Stop\": [{{\"hooks\": [{handlers}]}}]}}}}\n"),
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let found = plugin_files(&scratch, "notes", line, &claude_at(1, "hooked"));
    let hooks = extensions::json::parse(&file_text(&found, "hooks/hooks.json")).unwrap();
    let groups = hooks.get("hooks").and_then(|it| it.get("Stop")).unwrap();
    let handlers = groups.as_array().unwrap()[0].get("hooks").unwrap();
    let written: Vec<&str> = (handlers.as_array().unwrap().iter())
        .map(|handler| handler.get("command").unwrap().as_str().unwrap())
        .collect();
    assert_eq!(written.len(), cases.len());
    let export = r#"export PLUGIN_ROOT="$CLAUDE_PLUGIN_ROOT" PLUGIN_DATA="$CLAUDE_PLUGIN_DATA"; "#;
    let quoted = r#"eval 'printf %s '\'''"${PLUGIN_ROOT}"'/check.py'\'''"#;
    assert_eq!(written[0], format!("{export}{quoted}"));
    // One with none of the four in it stays as written.
    let last = cases.len() - 1;
    assert_eq!(written[last], format!("{export}{}", cases[last].0));
    for ((command, prints), written) in cases.iter().zip(written) {
        // As Claude Code runs one, which sets only its own two variables.
        let ran = Command::new("/bin/sh")
            .args(["-c", written])
            .env_remove("PLUGIN_ROOT")
            .env_remove("PLUGIN_DATA")
            .env("CLAUDE_PLUGIN_ROOT", "/a plugin")
            .env("CLAUDE_PLUGIN_DATA", "/its data")
            .output()
            .unwrap();
        assert!(ran.status.success(), "{command}: {}", stderr(&ran));
        assert_eq!(String::from_utf8_lossy(&ran.stdout), *prints, "{command}");
    }
}

// spec(PLUGIN across harnesses): A hook handler from a Claude Code plugin that has `args` runs its program with each argument under Codex and Antigravity too.
// spec(PLUGIN across harnesses): Both ignore `args`, so `ap` writes one command, which is `exec` with the program and its arguments, quoted for the shell.
// spec(PLUGIN across harnesses): In it, only `${CLAUDE_PLUGIN_ROOT}` and `${CLAUDE_PLUGIN_DATA}` become the plugin's directories, and any other text, such as `${CLAUDE_PROJECT_DIR}`, reaches the program as written.
#[test]
fn a_claude_code_plugin_s_hook_runs_with_its_args_under_codex_and_antigravity() {
    // Each program and its arguments, and what it prints with the plugin in
    // `/a plugin`, which is `.` under Antigravity, and its data in `/its data`.
    let cases: [(&str, &[&str], &str); 7] = [
        (
            "printf",
            &["<%s>", "a b", "it's", "\"$HOME\""],
            "<a b><it's><\"$HOME\">",
        ),
        (
            "printf",
            &["<%s>", "`id`$(id)", "a\\nb", "*", "~", "", "a\nb"],
            "<`id`$(id)><a\\nb><*><~><><a\nb>",
        ),
        (
            "printf",
            &["%s", "${CLAUDE_PLUGIN_ROOT}/hooks/check.js"],
            "{root}/hooks/check.js",
        ),
        (
            "printf",
            &[
                "<%s>",
                "--at=${CLAUDE_PLUGIN_ROOT}/it's",
                "${CLAUDE_PLUGIN_DATA}",
            ],
            "<--at={root}/it's></its data>",
        ),
        // Codex would put a path in place of the first two. Claude Code does
        // for the last, whose value neither harness has.
        (
            "printf",
            &[
                "<%s>",
                "${PLUGIN_ROOT}",
                "'${PLUGIN_DATA}'",
                "$CLAUDE_PLUGIN_ROOT",
                "${HOME}",
                "${CLAUDE_PROJECT_DIR}",
            ],
            "<${PLUGIN_ROOT}><'${PLUGIN_DATA}'><$CLAUDE_PLUGIN_ROOT><${HOME}>\
             <${CLAUDE_PROJECT_DIR}>",
        ),
        // The program, and not a shell's own `echo`, which can read `\n`.
        ("echo", &["a\\nb"], "a\\nb\n"),
        (
            "${CLAUDE_PLUGIN_ROOT}/a shell",
            &["-c", "echo ran"],
            "ran\n",
        ),
    ];
    let handlers: Vec<String> = (cases.iter())
        .map(|(program, args, _)| {
            let program = extensions::json::string(program);
            let args: Vec<String> = args
                .iter()
                .map(|arg| extensions::json::string(arg))
                .collect();
            let args = args.join(", ");
            format!("{{\"type\": \"command\", \"command\": {program}, \"args\": [{args}]}}")
        })
        .collect();
    let handlers = handlers.join(", ");
    for (agent, harness, at, file, name) in [
        (
            "codex:0.171.0",
            "Codex",
            format!("{CODEX_PLUGINS}/tools/local"),
            "hooks/hooks.json",
            "hooks",
        ),
        (
            "antigravity:1.5.30",
            "Antigravity",
            format!("{ANTIGRAVITY_PLUGINS}/tools"),
            "hooks.json",
            "tools",
        ),
    ] {
        let scratch = Scratch::new(&format!("plugin-hook-args-{}", &agent[..5]));
        let line = "PLUGIN ./tools";
        let dir = scratch.project("notes", &format!("AGENT {agent}\nOS minimal\n{line}\n"));
        let hooks = dir.join("tools/hooks");
        fs::create_dir_all(&hooks).unwrap();
        fs::write(
            hooks.join("hooks.json"),
            format!("{{\"hooks\": {{\"Stop\": [{{\"hooks\": [{handlers}]}}]}}}}\n"),
        )
        .unwrap();
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let found = plugin_files(&scratch, "notes", line, &at);
        let hooks = extensions::json::parse(&file_text(&found, file)).unwrap();
        let stop = (hooks.get(name).and_then(|it| it.get("Stop"))).unwrap();
        let stop = stop.as_array().unwrap();
        // Codex keeps the group, and Antigravity takes its handlers alone.
        let written = match harness {
            "Codex" => stop[0].get("hooks").unwrap().as_array().unwrap(),
            _ => stop,
        };
        assert_eq!(written.len(), cases.len(), "{agent}");
        let command = |at: usize| written[at].get("command").unwrap().as_str().unwrap();
        let root = match harness {
            "Codex" => "${CLAUDE_PLUGIN_ROOT}",
            _ => ".",
        };
        assert_eq!(
            command(2),
            format!("exec 'printf' '%s' ''\"{root}\"'/hooks/check.js'")
        );

        // The plugin's folder, in which Antigravity runs its hooks.
        let plugin = scratch.home.join("a plugin");
        fs::create_dir_all(&plugin).unwrap();
        symlink("/bin/sh", plugin.join("a shell")).unwrap();
        let plugin = plugin.to_str().unwrap();
        for (at, (program, args, prints)) in cases.iter().enumerate() {
            assert!(written[at].get("args").is_none(), "{agent}: {program}");
            let mut command = command(at).to_string();
            let mut shell = Command::new("/bin/sh");
            shell
                .env("PLUGIN_ROOT", plugin)
                .env("PLUGIN_DATA", "/its data");
            let root = if harness == "Codex" {
                // Codex puts each of the four in the text before a shell
                // reads it, and sets them too.
                for (variable, value) in [
                    ("PLUGIN_ROOT", plugin),
                    ("PLUGIN_DATA", "/its data"),
                    ("CLAUDE_PLUGIN_ROOT", plugin),
                    ("CLAUDE_PLUGIN_DATA", "/its data"),
                ] {
                    command = command.replace(&format!("${{{variable}}}"), value);
                    shell.env(variable, value);
                }
                plugin
            } else {
                shell.current_dir(plugin);
                "."
            };
            let ran = shell.args(["-c", &command]).output().unwrap();
            assert!(ran.status.success(), "{agent}: {command}: {}", stderr(&ran));
            assert_eq!(
                String::from_utf8_lossy(&ran.stdout),
                prints.replace("{root}", root),
                "{agent}: {program} {args:?}"
            );
        }
    }
}

// spec(PLUGIN across harnesses): A `command` handler whose `args` isn't a list of strings is left out with a build warning that names it, because Claude Code doesn't run it.
#[test]
fn a_claude_code_hook_whose_args_are_no_list_of_strings_is_left_out() {
    let handler =
        |args: &str| format!("{{\"type\": \"command\", \"command\": \"true\", \"args\": {args}}}");
    let handlers = ["[\"a\", 1]", "null", "[]", "\"x\""]
        .map(handler)
        .join(", ");
    // Codex runs this type too, which has no `args` in Claude Code.
    let tool = "{\"type\": \"mcp_tool\", \"server\": \"a\", \"tool\": \"b\", \"args\": \"x\"}";
    for (agent, more, at, file, kept) in [
        (
            "codex:0.171.0",
            format!(", {tool}"),
            format!("{CODEX_PLUGINS}/tools/local"),
            "hooks/hooks.json",
            format!(
                "{{\n  \"hooks\": {{\n    \"Stop\": [{{\"hooks\": [{{\"type\": \"command\", \
                 \"command\": \"exec 'true'\"}}, {tool}]}}]\n  }}\n}}\n"
            ),
        ),
        (
            "antigravity:1.5.30",
            String::new(),
            format!("{ANTIGRAVITY_PLUGINS}/tools"),
            "hooks.json",
            "{\n  \"tools\": {\n    \"Stop\": [{\"type\": \"command\", \"command\": \"exec 'true'\", \
             \"timeout\": 60}]\n  }\n}\n"
                .to_string(),
        ),
    ] {
        let scratch = Scratch::new(&format!("plugin-hook-no-args-{}", &agent[..5]));
        let line = "PLUGIN ./tools";
        let dir = scratch.project("notes", &format!("AGENT {agent}\nOS minimal\n{line}\n"));
        let hooks = dir.join("tools/hooks");
        fs::create_dir_all(&hooks).unwrap();
        fs::write(
            hooks.join("hooks.json"),
            format!("{{\"hooks\": {{\"Stop\": [{{\"hooks\": [{handlers}{more}]}}]}}}}\n"),
        )
        .unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let warnings = ["[\"a\",1]", "null", "\"x\""].map(|args| {
            format!(
                "Agentfile:3: warning: Claude Code can't parse a hook's `args`, so `ap` leaves \
                 out the plugin `tools`'s `Stop` hooks with the `args` `{args}`\n"
            )
        });
        assert_eq!(stderr(&output), warnings.concat(), "{agent}");
        let found = plugin_files(&scratch, "notes", line, &at);
        assert_eq!(file_text(&found, file), kept, "{agent}");
    }
}

// spec(PLUGIN across harnesses): A hook handler from an Antigravity plugin whose `timeout` is missing or isn't a number above 0 gets 30 seconds, which is what Antigravity gives one without, and not the 600 of Claude Code and Codex.
// spec(PLUGIN across harnesses): A fraction of a second is rounded up, and a `timeout` above 2147483647 becomes that, as in a plugin rendered for Antigravity.
// spec(PLUGIN across harnesses): The matcher of a `PreToolUse` or `PostToolUse` hook from an Antigravity plugin gets the harness's names for the tools that it matches in Antigravity, where it is a regular expression for a whole name.
// spec(PLUGIN across harnesses): For Claude Code, they are `Bash` for `run_command`, `Read` for `view_file` and `read_file`, `Write` for `write_to_file` and `write_file`, `Edit` for `replace_file_content`, `multi_replace_file_content`, and `edit_file`, `Glob` for `find_by_name`, `Grep` for `grep_search`, `NotebookEdit` for `notebook_edit`, `WebFetch` for `read_url_content`, `WebSearch` for `search_web`, `Agent` for `invoke_subagent`, and `mcp__.*` for `call_mcp_tool`.
// spec(PLUGIN across harnesses): For Codex, they are `Bash` for `run_command`, `apply_patch` for each tool that is `Write` or `Edit` in Claude Code, `spawn_agent|collaborationspawn_agent` for `invoke_subagent`, whose name in Codex depends on the model, `webrun` for `search_web` and `read_url_content`, and `mcp__.*` for `call_mcp_tool`.
// spec(PLUGIN across harnesses): A matcher with `mcp__.*` is written to match whole names, such as `^(Bash|mcp__.*)$`.
// spec(PLUGIN across harnesses): A matcher that is empty, `*`, or `.*` stays as written, and one with a part that is nothing but `.*`, such as `run_command|.*`, becomes `*`.
// spec(PLUGIN across harnesses): `ap` splits such a matcher into parts as it does a regular expression for Antigravity (see [PLUGIN under Antigravity](#plugin-under-antigravity)), but each part has to match a whole name.
// spec(PLUGIN across harnesses): A part that matches every `mcp_<server>_<tool>`, such as `mcp_.*`, becomes `mcp__.*`, because Antigravity offers the model some MCP servers' tools under names of that form.
// spec(PLUGIN across harnesses): Each tool that a part matches and `ap` knows no name for in the harness is left out with a build warning that names it, such as `list_dir`, because Claude Code and Codex list folders with commands, or `view_file` for Codex, which reads files with commands too.
// spec(PLUGIN across harnesses): Such a hook on `Glob` or `Grep`, which Claude Code has only in an agent or subagent without `Bash`, or on `webrun`, which Codex has only with some models, runs only there, and gets a build warning that says so.
// spec(PLUGIN across harnesses): A part that matches no tool that `ap` knows in Antigravity, such as `Bash`, is left out with a build warning that names it too, and so is a group whose matcher has nothing else.
// spec(PLUGIN across harnesses): A plugin in Antigravity's format that keeps a hook on `PreToolUse` or `PostToolUse` under Claude Code or Codex gets a build warning that names the event, because a script written only for Antigravity can't read the call, which it gets in `tool_name` and `tool_input` and not in `toolCall`, and can't deny it with a `decision` of `deny`.
// spec(PLUGIN across harnesses): As in a plugin rendered for Antigravity, `ap` doesn't translate the call or the answer, and keeps the hook.
#[test]
fn an_antigravity_plugin_s_tool_hooks_name_claude_code_s_and_codex_s_tools() {
    // Each matcher, and for Claude Code and for Codex, the one it becomes, and
    // the tools that get a warning, after the harness that has none, or has
    // one only at times.
    type Case<'a> = (&'a str, [(Option<&'a str>, &'a [(&'a str, &'a str)]); 2]);
    const OWN: &str = "Antigravity";
    let cases: [Case; 42] = [
        ("run_command", [(Some("Bash"), &[]), (Some("Bash"), &[])]),
        (
            "view_file",
            [(Some("Read"), &[]), (None, &[("Codex", "view_file")])],
        ),
        (
            "read_file",
            [(Some("Read"), &[]), (None, &[("Codex", "read_file")])],
        ),
        (
            "write_to_file",
            [(Some("Write"), &[]), (Some("apply_patch"), &[])],
        ),
        (
            "write_file",
            [(Some("Write"), &[]), (Some("apply_patch"), &[])],
        ),
        (
            "replace_file_content",
            [(Some("Edit"), &[]), (Some("apply_patch"), &[])],
        ),
        (
            "multi_replace_file_content",
            [(Some("Edit"), &[]), (Some("apply_patch"), &[])],
        ),
        (
            "edit_file",
            [(Some("Edit"), &[]), (Some("apply_patch"), &[])],
        ),
        (
            "notebook_edit",
            [
                (Some("NotebookEdit"), &[]),
                (None, &[("Codex", "notebook_edit")]),
            ],
        ),
        (
            "read_url_content",
            [
                (Some("WebFetch"), &[]),
                (Some("webrun"), &[("Codex", "webrun")]),
            ],
        ),
        (
            "search_web",
            [
                (Some("WebSearch"), &[]),
                (Some("webrun"), &[("Codex", "webrun")]),
            ],
        ),
        (
            "invoke_subagent",
            [
                (Some("Agent"), &[]),
                (Some("spawn_agent|collaborationspawn_agent"), &[]),
            ],
        ),
        (
            "call_mcp_tool",
            [(Some("^(mcp__.*)$"), &[]), (Some("^(mcp__.*)$"), &[])],
        ),
        // The other name that Antigravity gives an MCP server's tool.
        ("mcp_.*", [(Some("^(mcp__.*)$"), &[]); 2]),
        ("call_mcp_tool|mcp_.*", [(Some("^(mcp__.*)$"), &[]); 2]),
        ("run_command|mcp.*", [(Some("^(Bash|mcp__.*)$"), &[]); 2]),
        ("mcp_", [(None, &[(OWN, "mcp_")]); 2]),
        ("mcp__.*", [(None, &[(OWN, "mcp__.*")]); 2]),
        ("mcp_github_.*", [(None, &[(OWN, "mcp_github_.*")]); 2]),
        (
            "find_by_name",
            [
                (Some("Glob"), &[("Claude Code", "Glob")]),
                (None, &[("Codex", "find_by_name")]),
            ],
        ),
        (
            "grep_search",
            [
                (Some("Grep"), &[("Claude Code", "Grep")]),
                (None, &[("Codex", "grep_search")]),
            ],
        ),
        (
            "list_dir",
            [
                (None, &[("Claude Code", "list_dir")]),
                (None, &[("Codex", "list_dir")]),
            ],
        ),
        ("", [(Some(""), &[]), (Some(""), &[])]),
        ("*", [(Some("*"), &[]), (Some("*"), &[])]),
        (".*", [(Some(".*"), &[]), (Some(".*"), &[])]),
        // Each alternative, and each tool once.
        (
            "run_command|grep_search",
            [
                (Some("Bash|Grep"), &[("Claude Code", "Grep")]),
                (Some("Bash"), &[("Codex", "grep_search")]),
            ],
        ),
        (
            "write_to_file|edit_file|write_file",
            [(Some("Write|Edit"), &[]), (Some("apply_patch"), &[])],
        ),
        (
            "run_command|call_mcp_tool",
            [
                (Some("^(Bash|mcp__.*)$"), &[]),
                (Some("^(Bash|mcp__.*)$"), &[]),
            ],
        ),
        (
            "grep_search|search_web|call_mcp_tool",
            [
                (
                    Some("^(Grep|WebSearch|mcp__.*)$"),
                    &[("Claude Code", "Grep")],
                ),
                (
                    Some("^(webrun|mcp__.*)$"),
                    &[("Codex", "grep_search"), ("Codex", "webrun")],
                ),
            ],
        ),
        ("run_command|", [(Some("Bash"), &[]), (Some("Bash"), &[])]),
        ("run_command|.*", [(Some("*"), &[]), (Some("*"), &[])]),
        // Always the whole name.
        ("^run_command$", [(Some("Bash"), &[]), (Some("Bash"), &[])]),
        (
            "^(run_command|edit_file)$",
            [(Some("Bash|Edit"), &[]), (Some("Bash|apply_patch"), &[])],
        ),
        ("command", [(None, &[(OWN, "command")]); 2]),
        // Each tool that a part matches.
        (
            "run_.*",
            [
                (Some("Bash"), &[("Claude Code", "run_workflow")]),
                (Some("Bash"), &[("Codex", "run_workflow")]),
            ],
        ),
        (
            ".*_file",
            [
                (Some("Edit|Read|Write"), &[]),
                (
                    Some("apply_patch"),
                    &[("Codex", "read_file"), ("Codex", "view_file")],
                ),
            ],
        ),
        (
            "browser_.*",
            [
                (None, &[("Claude Code", "browser_subagent")]),
                (None, &[("Codex", "browser_subagent")]),
            ],
        ),
        // Parts that Antigravity has no tool for, or that `ap` can't read.
        ("Bash", [(None, &[(OWN, "Bash")]); 2]),
        (
            "run_command, view_file",
            [(None, &[(OWN, "run_command, view_file")]); 2],
        ),
        (
            "run_command|mcp__github__.*",
            [(Some("Bash"), &[(OWN, "mcp__github__.*")]); 2],
        ),
        (
            "run_(command|tests)",
            [(None, &[(OWN, "run_(command|tests)")]); 2],
        ),
        ("^$", [(None, &[(OWN, "^$")]); 2]),
    ];
    // Each timeout, and the one it becomes.
    let timeouts = [
        ("", "30"),
        (", \"timeout\": null", "30"),
        (", \"timeout\": 0", "30"),
        (", \"timeout\": -1", "30"),
        (", \"timeout\": \"5\"", "30"),
        (", \"timeout\": 5", "5"),
        (", \"timeout\": 600", "600"),
        (", \"timeout\": 1.5", "2"),
        (", \"timeout\": 1e99", "2147483647"),
    ];
    let group = |at: usize, matcher: &str, before: &str| {
        format!(
            "{{\"matcher\": \"{matcher}\", \"hooks\": [{{\"type\": \"command\", \"command\": \
             \"{before}echo {at}\", \"timeout\": 9}}]}}"
        )
    };
    let groups: Vec<String> = (cases.iter().enumerate())
        .map(|(at, (matcher, _))| group(at, matcher, ""))
        .collect();
    let handlers: Vec<String> = (timeouts.iter())
        .map(|(written, _)| format!("{{\"command\": \"true\"{written}}}"))
        .collect();
    let handlers = handlers.join(", ");
    let written = format!(
        "{{\"guard\": {{\"PreToolUse\": [{}], \"PostToolUse\": [{{\"hooks\": [{handlers}]}}], \
         \"Stop\": [{handlers}]}}}}",
        groups.join(", ")
    );
    for (index, (agent, harness, at, before)) in hook_folders().into_iter().enumerate() {
        let scratch = Scratch::new(&format!("plugin-antigravity-tools-{index}"));
        let line = "PLUGIN ./tools";
        let dir = scratch.project("notes", &format!("AGENT {agent}\nOS minimal\n{line}\n"));
        let manifest = dir.join("tools/.antigravity-plugin");
        fs::create_dir_all(&manifest).unwrap();
        fs::write(manifest.join("plugin.json"), "{\"name\": \"tools\"}\n").unwrap();
        fs::write(dir.join("tools/hooks.json"), &written).unwrap();

        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        // One warning for each tool, though two matchers have it.
        let mut unknown = Vec::new();
        for tool in cases.iter().flat_map(|(_, to)| to[index].1) {
            if !unknown.contains(&tool) {
                unknown.push(tool);
            }
        }
        let expected: String = (unknown.iter())
            .map(|(harness, tool)| {
                let when = match *tool {
                    "Glob" | "Grep" => "in an agent or subagent without `Bash`",
                    "webrun" => "with some models",
                    _ => {
                        return format!(
                            "Agentfile:3: warning: `ap` knows no {harness} tool for `{tool}`, so \
                             it leaves out the plugin `tools`'s `PreToolUse` hooks for it\n"
                        );
                    }
                };
                format!(
                    "Agentfile:3: warning: {harness} has the tool `{tool}` only {when}, so the \
                     plugin `tools`'s `PreToolUse` hooks for it run only there\n"
                )
            })
            .chain((agent != "claude").then(after_failure_warning))
            // One for each event with a tool call, so none for `Stop`.
            .chain(
                ["PreToolUse", "PostToolUse"]
                    .map(|event| tool_hook_warning(harness, event))
                    .map(|warning| format!("Agentfile:3: warning: {warning}\n")),
            )
            .collect();
        assert_eq!(stderr(&output), expected, "{agent}");
        let found = plugin_files(&scratch, "notes", line, &at);
        let hooks = extensions::json::parse(&file_text(&found, "hooks/hooks.json")).unwrap();
        let before = before.replace('"', "\\\"");
        let groups: Vec<String> = (cases.iter().enumerate())
            .filter_map(|(at, (_, to))| Some(group(at, to[index].0?, &before)))
            .collect();
        let handlers: Vec<String> = (timeouts.iter())
            .map(|(_, timeout)| {
                format!(
                    "{{\"type\": \"command\", \"command\": \"{before}true\", \
                     \"timeout\": {timeout}}}"
                )
            })
            .collect();
        let handlers = handlers.join(", ");
        let after = format!("[{{\"hooks\": [{handlers}]}}]");
        let failed = match agent {
            "claude" => format!("\"PostToolUseFailure\": {after}, "),
            _ => String::new(),
        };
        let expected = extensions::json::parse(&format!(
            "{{\"hooks\": {{\"PreToolUse\": [{}], \"PostToolUse\": {after}, {failed}\"Stop\": \
             {after}}}}}",
            groups.join(", ")
        ))
        .unwrap();
        assert_eq!(hooks, expected, "{agent}");
    }
}

/// The line that `ap build` prints when the plugin `tools` on line 3 has a
/// `PostToolUse` hook from Antigravity that Codex doesn't run after each tool
/// that fails.
fn after_failure_warning() -> String {
    "Agentfile:3: warning: Codex runs `PostToolUse` hooks after a command that fails, but not \
     after any other tool that fails, so the plugin `tools`'s don't run then\n"
        .to_string()
}

// spec(PLUGIN across harnesses): A `PostToolUse` hook from an Antigravity plugin goes on `PostToolUseFailure` too for Claude Code, so that it also runs after a tool that failed, as in Antigravity.
// spec(PLUGIN across harnesses): Codex runs such a hook after a command that fails, but not after any other tool that fails, such as a subagent that doesn't start, so one kept on any tool but `run_command` gets a build warning that says so.
#[test]
fn an_antigravity_plugin_s_hook_after_a_tool_runs_after_one_that_failed() {
    // Each matcher, the one it becomes for Claude Code, and whether Codex
    // skips it after a tool that failed.
    let cases = [
        ("run_command", "Bash", false),
        ("edit_file", "Edit", true),
        ("run_command|edit_file", "Bash|Edit", true),
        ("^(run_command)$", "Bash", false),
        ("*", "*", true),
        ("", "", true),
    ];
    for (at, (matcher, to, skips)) in cases.into_iter().enumerate() {
        for (agent, harness, folder, _) in hook_folders() {
            let scratch = Scratch::new(&format!("plugin-after-failure-{at}-{harness}"));
            let line = "PLUGIN ./tools";
            let dir = scratch.project("notes", &format!("AGENT {agent}\nOS minimal\n{line}\n"));
            let manifest = dir.join("tools/.antigravity-plugin");
            fs::create_dir_all(&manifest).unwrap();
            fs::write(manifest.join("plugin.json"), "{\"name\": \"tools\"}\n").unwrap();
            let hooks = format!(
                "{{\"after\": {{\"PostToolUse\": [{{\"matcher\": \"{matcher}\", \"hooks\": \
                 [{{\"command\": \"true\"}}]}}]}}}}"
            );
            fs::write(dir.join("tools/hooks.json"), hooks).unwrap();

            let output = scratch.ap(&dir, &["build"]);
            assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
            let codex = harness == "Codex";
            let warned = (codex && skips).then(after_failure_warning);
            let form = tool_hook_warning(harness, "PostToolUse");
            let expected = format!(
                "{}Agentfile:3: warning: {form}\n",
                warned.unwrap_or_default()
            );
            assert_eq!(stderr(&output), expected, "{matcher}");
            let found = plugin_files(&scratch, "notes", line, &folder);
            let hooks = extensions::json::parse(&file_text(&found, "hooks/hooks.json")).unwrap();
            let groups = |event| hooks.get("hooks").and_then(|events| events.get(event));
            let after = groups("PostToolUse").expect("no `PostToolUse`");
            let failed = groups("PostToolUseFailure");
            assert_eq!(failed, (!codex).then_some(after), "{matcher}");
            if !codex {
                let group = &after.as_array().unwrap()[0];
                let matcher = group
                    .get("matcher")
                    .and_then(extensions::json::Value::as_str);
                assert_eq!(matcher, Some(to));
            }
        }
    }
}

// spec(PLUGIN across harnesses): For Claude Code, a `PostToolUse` hook from a Codex plugin that runs for `Bash` goes on `PostToolUseFailure` too, for `Bash` alone, so that it also runs after a command that failed, and after no other tool that did, as in Codex.
// spec(PLUGIN across harnesses): On that event, Claude Code gives the hook the command's output in `error` and not in `tool_response`, and ignores an `additionalContext` whose `hookEventName` is `PostToolUse`, because `ap` doesn't translate the call or the answer.
#[test]
fn a_codex_plugin_s_hook_after_a_command_runs_after_one_that_failed() {
    // Each group's matcher, if it has one, and whether Codex runs its hook
    // after a command.
    let cases = [
        (None, true),
        (Some(""), true),
        (Some("*"), true),
        (Some(".*"), true),
        (Some("Bash"), true),
        (Some("^Bash$"), true),
        (Some("Ba.*"), true),
        (Some("Bash|apply_patch"), true),
        (Some("^(apply_patch|Bash)$"), true),
        (Some("apply_patch"), false),
        (Some("mcp__github__.*"), false),
        (Some("BashOutput"), false),
        // Codex reads these as regular expressions, and Claude Code as lists.
        (Some("Bash|mcp__my-server__get"), true),
        (Some("Bash, Read"), false),
    ];
    let [(agent, _, folder, before), _] = hook_folders();
    // Codex runs a hook where the harness is, so `ap` writes no `cd`.
    let before = before.split_once("; ").unwrap().1.replace('"', "\\\"");
    let scratch = Scratch::new("plugin-codex-after-failure");
    let line = "PLUGIN ./tools";
    let dir = scratch.project("notes", &format!("AGENT {agent}\nOS minimal\n{line}\n"));
    for folder in [".codex-plugin", "hooks"] {
        fs::create_dir_all(dir.join("tools").join(folder)).unwrap();
    }
    let manifest = dir.join("tools/.codex-plugin/plugin.json");
    fs::write(manifest, "{\"name\": \"tools\"}\n").unwrap();
    let group = |at: usize, matcher: Option<&str>, before: &str| {
        let matcher = matcher.map(|matcher| format!("\"matcher\": \"{matcher}\", "));
        format!(
            "{{{}\"hooks\": [{{\"type\": \"command\", \"command\": \"{before}echo {at}\"}}]}}",
            matcher.unwrap_or_default()
        )
    };
    let groups: Vec<String> = (cases.iter().enumerate())
        .map(|(at, (matcher, _))| group(at, *matcher, ""))
        .collect();
    let groups = groups.join(", ");
    let hooks =
        format!("{{\"hooks\": {{\"PreToolUse\": [{groups}], \"PostToolUse\": [{groups}]}}}}");
    fs::write(dir.join("tools/hooks/hooks.json"), hooks).unwrap();

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let found = plugin_files(&scratch, "notes", line, &folder);
    let hooks = extensions::json::parse(&file_text(&found, "hooks/hooks.json")).unwrap();
    let hooks = hooks.get("hooks").unwrap();
    let failed: Vec<String> = (cases.iter().enumerate())
        .filter(|(_, (_, runs))| *runs)
        .map(|(at, _)| group(at, Some("Bash"), &before))
        .collect();
    let failed = extensions::json::parse(&format!("[{}]", failed.join(", "))).unwrap();
    assert_eq!(hooks.get("PostToolUseFailure"), Some(&failed));
    // Each hook stays on `PostToolUse` too, and its command is the same on
    // both, with nothing in it that changes the call or the answer.
    let after = hooks.get("PostToolUse").unwrap().as_array().unwrap();
    assert_eq!(after.len(), cases.len());
    for (at, found) in after.iter().enumerate() {
        let written = extensions::json::parse(&group(at, None, &before)).unwrap();
        assert_eq!(found.get("hooks"), written.get("hooks"));
    }
}

// spec(PLUGIN across harnesses): The matcher of a `PreToolUse`, `PermissionRequest`, or `PostToolUse` hook from a Claude Code plugin keeps what it has for Codex, and gets Codex's names for the tools that it matches in Claude Code, unless it matches them already.
// spec(PLUGIN across harnesses): They are `apply_patch` for `Edit`, `Write`, and `MultiEdit`, `spawn_agent` and `collaborationspawn_agent` for `Agent` and `Task`, and `webrun` for `WebFetch` and `WebSearch`.
// spec(PLUGIN across harnesses): For Claude Code, the matcher of a Codex plugin's hook on one of those events gets `Edit` and `Write` for `apply_patch`, `Agent` for `spawn_agent` and `collaborationspawn_agent`, and `WebFetch` and `WebSearch` for `webrun` in the same way.
// spec(PLUGIN across harnesses): So `Edit` alone becomes `Edit|Write` there, because Codex takes either name for `apply_patch`.
// spec(PLUGIN across harnesses): What works in both, such as `Bash`, `Edit|Write`, or `mcp__github__.*`, stays as written.
// spec(PLUGIN across harnesses): Such a matcher that is empty, `*`, or `.*` stays as written too, and one with a part that is nothing but `.*`, such as `Read|.*`, becomes `*`.
// spec(PLUGIN across harnesses): `ap` splits any other that is a regular expression into parts as it does for Antigravity (see [PLUGIN under Antigravity](#plugin-under-antigravity)).
// spec(PLUGIN across harnesses): Each other tool or part that such a matcher names, and that `ap` knows no tool for in the harness, stays in it and gets a build warning that names it, such as `Read` for Codex, which reads files with commands, or `update_plan` for Claude Code, because a hook for it may never run.
// spec(PLUGIN across harnesses): Such a matcher for `Glob`, `Grep`, or `webrun` gets the same build warning as one from an Antigravity plugin.
// spec(PLUGIN across harnesses): Where one harness reads such a matcher as a list of whole names and the other as a regular expression, `ap` writes it so that it matches the same names, such as `Bash|Read` for `Bash, Read`, or `^(mcp__my-server__get)$` for `mcp__my-server__get`, which Codex reads as regular expressions.
#[test]
fn a_hook_on_a_tool_that_the_other_harness_names_differently_is_not_lost_in_silence() {
    // Each matcher, the one it becomes, and the tools that get a warning.
    type Case<'a> = (&'a str, &'a str, &'a [&'a str]);
    let to_codex: &[Case] = &[
        ("Read", "Read", &["Read"]),
        ("Glob|Grep", "Glob|Grep", &["Glob", "Grep"]),
        ("NotebookEdit", "NotebookEdit", &["NotebookEdit"]),
        ("Skill", "Skill", &["Skill"]),
        ("Bash|Read", "Bash|Read", &["Read"]),
        // What works in both stays as written.
        ("Bash", "Bash", &[]),
        ("^Bash$", "^Bash$", &[]),
        ("Edit|Write", "Edit|Write", &[]),
        ("^(Edit|Write)$", "^(Edit|Write)$", &[]),
        ("apply_patch", "apply_patch", &[]),
        ("", "", &[]),
        ("*", "*", &[]),
        (".*", ".*", &[]),
        ("Read|.*", "*", &[]),
        ("mcp__github__get", "mcp__github__get", &[]),
        ("^mcp__.*__(get|put)", "^mcp__.*__(get|put)", &[]),
        ("mcp.*", "mcp.*", &[]),
        // This matches `NotebookEdit` in Claude Code too.
        ("Edit|mcp__.*", "Edit|mcp__.*", &["NotebookEdit"]),
        // Codex's names for the same tools.
        ("MultiEdit", "MultiEdit|apply_patch", &[]),
        ("Edit|MultiEdit", "Edit|MultiEdit", &[]),
        ("Agent", "Agent|collaborationspawn_agent", &[]),
        ("Task", "Task|spawn_agent|collaborationspawn_agent", &[]),
        (
            "WebFetch|WebSearch",
            "WebFetch|WebSearch|webrun",
            &["webrun"],
        ),
        ("Web.*", "Web.*|^(webrun)$", &["webrun"]),
        // Codex reads a list with a comma as a regular expression.
        ("Bash, Read", "Bash|Read", &["Read"]),
        ("Bash,Agent", "Bash|Agent|collaborationspawn_agent", &[]),
        (",", ",", &[]),
        // It reads one with a `-` so too.
        ("mcp__my-server__get", "^(mcp__my-server__get)$", &[]),
        (
            "Task|mcp__my-server__get",
            "^(Task|mcp__my-server__get|spawn_agent|collaborationspawn_agent)$",
            &[],
        ),
        ("web.*", "web.*", &["webrun"]),
        ("a(webrun)", "a(webrun)", &["a(webrun)"]),
        // A part that `ap` can't read may still match a tool of Codex's.
        (
            "Web(Fetch|Search)",
            "Web(Fetch|Search)",
            &["Web(Fetch|Search)"],
        ),
    ];
    let to_claude: &[Case] = &[
        ("apply_patch", "apply_patch|Write|Edit", &[]),
        ("^apply_patch$", "^apply_patch$|^(Write|Edit)$", &[]),
        ("Bash|apply_patch", "Bash|apply_patch|Write|Edit", &[]),
        // Codex runs a hook on either name for every `apply_patch`.
        ("Edit", "Edit|Write", &[]),
        ("spawn_agent", "spawn_agent|Agent", &[]),
        (
            "collaborationspawn_agent",
            "collaborationspawn_agent|Agent",
            &[],
        ),
        ("webrun", "webrun|WebFetch|WebSearch", &[]),
        ("update_plan", "update_plan", &["update_plan"]),
        ("Bash", "Bash", &[]),
        ("Edit|Write", "Edit|Write", &[]),
        ("Bash|Read", "Bash|Read", &[]),
        ("Grep", "Grep", &["Grep"]),
        ("Agent", "Agent", &[]),
        ("", "", &[]),
        ("*", "*", &[]),
        ("mcp__github__.*", "mcp__github__.*", &[]),
        // Claude Code reads this as one whole name, and Codex doesn't.
        ("mcp__my-server", "(mcp__my-server)", &[]),
        ("mcp__my-server|", "*", &[]),
        ("(?:Glob)", "(?:Glob)", &["Glob"]),
        // Claude Code has neither any more.
        ("LS|MultiEdit", "LS|MultiEdit", &["LS", "MultiEdit"]),
    ];
    let [claude, codex] = hook_folders();
    let directions = [
        (".claude-plugin", codex, to_codex),
        (".codex-plugin", claude, to_claude),
    ];
    for (manifest, (agent, harness, at, _), cases) in directions {
        let scratch = Scratch::new(&format!("plugin-tool-names{manifest}"));
        let line = "PLUGIN ./tools";
        let dir = scratch.project("notes", &format!("AGENT {agent}\nOS minimal\n{line}\n"));
        let tools = dir.join("tools");
        for folder in [manifest, "hooks"] {
            fs::create_dir_all(tools.join(folder)).unwrap();
        }
        let manifest = tools.join(manifest).join("plugin.json");
        fs::write(manifest, "{\"name\": \"tools\"}\n").unwrap();
        let hooks = |matchers: &[&str]| {
            let groups: Vec<String> = (matchers.iter())
                .map(|matcher| {
                    format!(
                        "{{\"matcher\": \"{matcher}\", \"hooks\": [{{\"type\": \"command\", \
                         \"command\": \"true\"}}]}}"
                    )
                })
                .collect();
            let groups = groups.join(", ");
            let events = [
                "PreToolUse",
                "PermissionRequest",
                "PostToolUse",
                "SessionStart",
            ]
            .map(|event| format!("\"{event}\": [{groups}]"));
            format!("{{\"hooks\": {{{}}}}}", events.join(", "))
        };
        let written: Vec<&str> = cases.iter().map(|(matcher, ..)| *matcher).collect();
        fs::write(tools.join("hooks/hooks.json"), hooks(&written)).unwrap();

        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        // One warning for each tool and event, though two matchers have it.
        // None for `SessionStart`, whose matcher names no tool.
        let mut warned: Vec<&str> = Vec::new();
        for tool in cases.iter().flat_map(|(.., tools)| *tools) {
            if !warned.contains(tool) {
                warned.push(tool);
            }
        }
        let expected: String = ["PreToolUse", "PermissionRequest", "PostToolUse"]
            .iter()
            .flat_map(|event| warned.iter().map(move |tool| (event, *tool)))
            .map(|(event, tool)| {
                let when = match (harness, tool) {
                    ("Codex", "webrun") => "with some models",
                    ("Claude Code", "Glob" | "Grep") => "in an agent or subagent without `Bash`",
                    _ => {
                        return format!(
                            "Agentfile:3: warning: `ap` knows no {harness} tool for `{tool}`, so \
                             the plugin `tools`'s `{event}` hooks for it may never run\n"
                        );
                    }
                };
                format!(
                    "Agentfile:3: warning: {harness} has the tool `{tool}` only {when}, so the \
                     plugin `tools`'s `{event}` hooks for it run only there\n"
                )
            })
            .chain(
                ["PreToolUse", "PermissionRequest", "PostToolUse"]
                    .map(|event| tool_call_warning(harness, "tools", event))
                    .map(|warning| format!("Agentfile:3: warning: {warning}\n")),
            )
            .collect();
        assert_eq!(stderr(&output), expected, "{agent}");
        let found = plugin_files(&scratch, "notes", line, &at);
        let found = extensions::json::parse(&file_text(&found, "hooks/hooks.json")).unwrap();
        let matchers = |event: &str| -> Vec<&str> {
            let groups = found.get("hooks").and_then(|events| events.get(event));
            (groups.unwrap().as_array().unwrap().iter())
                .map(|group| group.get("matcher").unwrap().as_str().unwrap())
                .collect()
        };
        let becomes: Vec<&str> = cases.iter().map(|(_, to, _)| *to).collect();
        for event in ["PreToolUse", "PermissionRequest", "PostToolUse"] {
            assert_eq!(matchers(event), becomes, "{agent}, {event}");
        }
        assert_eq!(matchers("SessionStart"), written, "{agent}");
    }
}

// spec(PLUGIN across harnesses): Such a hook that runs for a tool that edits files, starts a subagent, or reads the web, as one on `*` does, gets a build warning that names the event, because Claude Code and Codex give its script that call's `tool_input` in different forms, such as the `file_path` of an `Edit` and the whole patch of an `apply_patch` in `command`.
// spec(PLUGIN across harnesses): `ap` doesn't translate the call, and keeps the hook.
// spec(PLUGIN across harnesses): One that runs only for `Bash` or MCP servers' tools gets no such warning, because their calls have the same form in both.
#[test]
fn a_hook_that_can_t_read_the_other_harness_s_call_gets_a_warning() {
    // Each group's matcher, if it has one, and whether the two harnesses give
    // its script a call in different forms.
    type Case<'a> = (Option<&'a str>, bool);
    let both: &[Case] = &[
        (None, true),
        (Some(""), true),
        (Some("*"), true),
        (Some(".*"), true),
        (Some("Read|.*"), true),
        (Some("Edit"), true),
        (Some("^(Edit|Write)$"), true),
        (Some("Bash|Write"), true),
        (Some("Bash"), false),
        (Some("^Bash$"), false),
        (Some("mcp__github__.*"), false),
        (Some("Bash|mcp__.*"), false),
    ];
    let to_codex: &[Case] = &[
        (Some("MultiEdit"), true),
        (Some("Task"), true),
        (Some("WebFetch"), true),
        (Some(","), false),
        (Some("apply_patch"), true),
        // Codex reads files with commands, so this has no call to read.
        (Some("Read"), false),
    ];
    let to_claude: &[Case] = &[
        (Some("apply_patch"), true),
        (Some("collaborationspawn_agent"), true),
        (Some("webrun"), true),
        (Some("WebFetch"), true),
        (Some("update_plan"), false),
    ];
    let events = ["PreToolUse", "PermissionRequest", "PostToolUse"];
    let [claude, codex] = hook_folders();
    let directions = [
        (".claude-plugin", codex, to_codex),
        (".codex-plugin", claude, to_claude),
    ];
    for (manifest, (agent, harness, ..), own) in directions {
        let scratch = Scratch::new(&format!("plugin-tool-calls{manifest}"));
        let cases: Vec<&Case> = both.iter().chain(own).collect();
        // Each case is a plugin of its own, from line 3 on.
        let lines: String = (0..cases.len())
            .map(|at| format!("PLUGIN ./p{at}\n"))
            .collect();
        let dir = scratch.project("notes", &format!("AGENT {agent}\nOS minimal\n{lines}"));
        for (at, (matcher, _)) in cases.iter().enumerate() {
            let plugin = dir.join(format!("p{at}"));
            for folder in [manifest, "hooks"] {
                fs::create_dir_all(plugin.join(folder)).unwrap();
            }
            let name = format!("{{\"name\": \"p{at}\"}}\n");
            fs::write(plugin.join(manifest).join("plugin.json"), name).unwrap();
            let matcher = matcher.map(|matcher| format!("\"matcher\": \"{matcher}\", "));
            let group = format!(
                "[{{{}\"hooks\": [{{\"type\": \"command\", \"command\": \"true\"}}]}}]",
                matcher.unwrap_or_default()
            );
            // `SessionStart` has no call.
            let hooks = (events.iter().chain(&["SessionStart"]))
                .map(|event| format!("\"{event}\": {group}"))
                .collect::<Vec<String>>();
            let hooks = format!("{{\"hooks\": {{{}}}}}", hooks.join(", "));
            fs::write(plugin.join("hooks/hooks.json"), hooks).unwrap();
        }

        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let warnings = stderr(&output);
        for (at, (matcher, differs)) in cases.into_iter().enumerate() {
            let line = format!("Agentfile:{}: warning: ", at + 3);
            let found: Vec<&str> = (warnings.lines())
                .filter_map(|warning| warning.strip_prefix(&line))
                .filter(|warning| warning.contains("its own form"))
                .collect();
            let expected: Vec<String> = match differs {
                true => (events.iter())
                    .map(|event| tool_call_warning(harness, &format!("p{at}"), event))
                    .collect(),
                false => Vec::new(),
            };
            assert_eq!(found, expected, "{agent}, {matcher:?}");

            // Each hook is kept, and its command still reads the call itself.
            let plugin = format!("p{at}");
            let (folder, command) = match agent {
                "claude" => (
                    claude_at(1, &plugin),
                    "export PLUGIN_ROOT=\"$CLAUDE_PLUGIN_ROOT\" \
                     PLUGIN_DATA=\"$CLAUDE_PLUGIN_DATA\"; true",
                ),
                _ => (format!("{CODEX_PLUGINS}/{plugin}/local"), "true"),
            };
            let files = plugin_files(&scratch, "notes", &format!("PLUGIN ./{plugin}"), &folder);
            let hooks = extensions::json::parse(&file_text(&files, "hooks/hooks.json")).unwrap();
            let kept = format!(
                "[{{\"type\": \"command\", \"command\": \"{}\"}}]",
                command.replace('"', "\\\"")
            );
            let kept = extensions::json::parse(&kept).unwrap();
            for event in events {
                let groups = hooks.get("hooks").and_then(|hooks| hooks.get(event));
                let [group] = groups.unwrap().as_array().unwrap() else {
                    panic!("{agent}, {matcher:?}: {groups:?}");
                };
                assert_eq!(group.get("hooks"), Some(&kept), "{agent}, {matcher:?}");
            }
        }
    }
}

/// The build warning for the hooks on `event` that `plugin`, from Claude Code
/// or Codex, keeps for `harness`, the other one, when it gives them a call in
/// its own form.
fn tool_call_warning(harness: &str, plugin: &str, event: &str) -> String {
    format!(
        "{harness} has its own form for the call of a tool that edits files, starts a subagent, \
         or reads the web, so the plugin `{plugin}`'s `{event}` hooks still run, but one \
         written only for another harness can't read such a call"
    )
}

/// Claude Code and Codex, each with its name in a warning, the folder of the
/// plugin `tools` from an Agentfile's first `PLUGIN`, and what `ap` writes
/// before the command of a hook from an Antigravity plugin.
fn hook_folders() -> [(&'static str, &'static str, String, &'static str); 2] {
    [
        (
            "claude",
            "Claude Code",
            claude_at(1, "tools"),
            "cd \"$CLAUDE_PLUGIN_ROOT\" || exit 1; export PLUGIN_ROOT=\"$CLAUDE_PLUGIN_ROOT\" \
             PLUGIN_DATA=\"$CLAUDE_PLUGIN_DATA\"; ",
        ),
        (
            "codex:0.171.0",
            "Codex",
            format!("{CODEX_PLUGINS}/tools/local"),
            "cd \"$PLUGIN_ROOT\" || exit 1; ",
        ),
    ]
}

// spec(PLUGIN under Antigravity): A hook on `PreToolUse` or `PostToolUse` gets Antigravity's names for the tools that its matcher names in Claude Code: `run_command` for `Bash`, `view_file|read_file` for `Read`, `write_to_file|write_file` for `Write`, `replace_file_content|edit_file` for `Edit`, `multi_replace_file_content|edit_file` for `MultiEdit`, `notebook_edit` for `NotebookEdit`, `find_by_name` for `Glob`, `grep_search` for `Grep`, `list_dir` for `LS`, `read_url_content` for `WebFetch`, `search_web` for `WebSearch`, and `invoke_subagent` for `Agent` and `Task`.
// spec(PLUGIN under Antigravity): A matcher that is empty, `*`, or `.*` stays as written, and so does each name of a tool of Antigravity's own.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `ap` reads a matcher as Claude Code does.
// spec(PLUGIN under Antigravity): One with nothing but letters, digits, `_`, `-`, spaces, `|`, and `,` is a list of whole names.
// spec(PLUGIN under Antigravity): Any other is a regular expression, which also matches a part of one of Claude Code's names, so `Edit|mcp__.*` covers `NotebookEdit` too.
// spec(PLUGIN under Antigravity): In one, each part between two `|` is a name or a group of such parts, with a `^`, `$`, or `.*` at its ends, and groups go up to 8 deep.
// spec(PLUGIN under Antigravity): A part that matches every MCP tool, such as `mcp__.*`, becomes `call_mcp_tool|mcp_.*`, because Antigravity offers the model an MCP server's tools through `call_mcp_tool`, or under names of their own, `mcp_<server>_<tool>`.
// spec(PLUGIN under Antigravity): One that matches only some of them, such as `.*Search.*`, covers none of them.
// spec(PLUGIN under Antigravity): A matcher with a part that is nothing but `.*`, such as `Bash|.*`, becomes `*`.
// spec(PLUGIN under Antigravity): Each other part that `ap` knows no tool for, such as `Skill`, `mcp__github__.*`, or `Web(Fetch|Search)`, is left out with a build warning that names it, and a group whose matcher has no other part is left out too.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, a hook handler whose `timeout` is missing or isn't a number above 0 gets 60 seconds, as Antigravity's own import of a Claude Code plugin writes, and not the 30 that Antigravity gives one without.
// spec(PLUGIN under Antigravity): A fraction of a second is rounded up, and a `timeout` above 2147483647 becomes that, because Antigravity loads no hooks from a file that has either.
// spec(PLUGIN under Antigravity): A plugin rendered for Antigravity that keeps a hook on `PreToolUse` or `PostToolUse` gets a build warning that names the event, because a script written only for Claude Code can't read the call, which Antigravity gives it in `toolCall` and not in `tool_name` and `tool_input`, and can't deny it with a `permissionDecision` or with exit code 2.
// spec(PLUGIN under Antigravity): `ap` doesn't translate the call or the answer, and keeps the hook, because one that needs neither, such as one that formats the whole project, still works.
#[test]
fn a_claude_code_plugin_s_hooks_name_antigravity_s_tools() {
    let scratch = Scratch::new("plugin-hooks-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let edits = "replace_file_content|edit_file|multi_replace_file_content|notebook_edit";
    let every_edit = format!("{edits}|call_mcp_tool|mcp_.*");
    let nested = |depth: usize| format!("^{}Bash{}$", "(".repeat(depth), ")".repeat(depth));
    let (deep, deeper) = (nested(8), nested(9));
    // Each matcher, the one it becomes, and the parts of it that are left out.
    let cases: [(&str, Option<&str>, &[&str]); 55] = [
        ("Bash", Some("run_command"), &[]),
        ("Read", Some("view_file|read_file"), &[]),
        ("Write", Some("write_to_file|write_file"), &[]),
        ("Edit", Some("replace_file_content|edit_file"), &[]),
        (
            "MultiEdit",
            Some("multi_replace_file_content|edit_file"),
            &[],
        ),
        ("NotebookEdit", Some("notebook_edit"), &[]),
        ("Glob", Some("find_by_name"), &[]),
        ("Grep", Some("grep_search"), &[]),
        ("LS", Some("list_dir"), &[]),
        ("WebFetch", Some("read_url_content"), &[]),
        ("WebSearch", Some("search_web"), &[]),
        ("Agent", Some("invoke_subagent"), &[]),
        ("Task|Agent", Some("invoke_subagent"), &[]),
        ("", Some(""), &[]),
        ("*", Some("*"), &[]),
        (".*", Some(".*"), &[]),
        ("ask_question", Some("ask_question"), &[]),
        // A list of whole names.
        (
            "Edit|MultiEdit",
            Some("replace_file_content|edit_file|multi_replace_file_content"),
            &[],
        ),
        ("Bash, Grep ,|Bash", Some("run_command|grep_search"), &[]),
        ("Bash|Skill", Some("run_command"), &["Skill"]),
        ("Skill|bash", None, &["Skill", "bash"]),
        ("mcp__", None, &["mcp__"]),
        ("mcp__github", None, &["mcp__github"]),
        ("|", None, &["|"]),
        // A regular expression.
        ("^Bash$", Some("run_command"), &[]),
        (
            "^(Bash|WebFetch)$",
            Some("run_command|read_url_content"),
            &[],
        ),
        ("(?:^Glob|Grep$)", Some("find_by_name|grep_search"), &[]),
        ("^(Edit)$", Some("replace_file_content|edit_file"), &[]),
        ("(Edit)", Some(edits), &[]),
        (".*Edit$", Some(edits), &[]),
        ("^Edit.*", Some("replace_file_content|edit_file"), &[]),
        ("Web.*", Some("read_url_content|search_web"), &[]),
        (
            "^(Web.*|LS)$",
            Some("read_url_content|search_web|list_dir"),
            &[],
        ),
        ("^(view_file|Bash)$", Some("view_file|run_command"), &[]),
        ("mcp__.*", Some("call_mcp_tool|mcp_.*"), &[]),
        ("^mcp__", Some("call_mcp_tool|mcp_.*"), &[]),
        ("mcp.*", Some("call_mcp_tool|mcp_.*"), &[]),
        ("Edit|mcp__.*", Some(&every_edit), &[]),
        ("^(Bash|)$", Some("run_command"), &[]),
        ("^$", None, &["^$"]),
        (&deep, Some("run_command"), &[]),
        (&deeper, None, &["(Bash)"]),
        ("Web(Fetch|Search)", None, &["Web(Fetch|Search)"]),
        // Antigravity has names with this in them, and Claude Code has none.
        (".*file.*", None, &[".*file.*"]),
        ("Bash|.*_.*", Some("run_command|call_mcp_tool|mcp_.*"), &[]),
        (".*Search.*", Some("search_web"), &[]),
        (
            "replace_file_content|mcp__.*",
            Some("replace_file_content|call_mcp_tool|mcp_.*"),
            &[],
        ),
        (
            "Bash|mcp__.*",
            Some("run_command|call_mcp_tool|mcp_.*"),
            &[],
        ),
        (
            "Bash|mcp__github__(get|put).*",
            Some("run_command"),
            &["mcp__github__(get|put).*"],
        ),
        ("^mcp__$", None, &["^mcp__$"]),
        ("Bash|.*", Some("*"), &[]),
        ("Bash|(LS|.*)", Some("*"), &[]),
        ("(?!Bash).*", None, &["(?!Bash).*"]),
        (
            r"LS|[|Bash|]|a\|Bash|(Bash",
            None,
            &[r"LS|[|Bash|]|a\|Bash|(Bash"],
        ),
        (
            r"LS|[|Bash|]|a\|Bash",
            Some("list_dir"),
            &["[|Bash|]", r"a\|Bash"],
        ),
    ];
    // Each timeout, and the one it becomes.
    let timeouts = [
        ("", "60"),
        (", \"timeout\": null", "60"),
        (", \"timeout\": 0", "60"),
        (", \"timeout\": -1", "60"),
        (", \"timeout\": \"5\"", "60"),
        (", \"timeout\": 5", "5"),
        (", \"timeout\": 600", "600"),
        (", \"timeout\": 1.5", "2"),
        (", \"timeout\": 1e2", "100"),
        (", \"timeout\": 1e99", "2147483647"),
    ];
    let quoted = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\"));
    let groups: Vec<String> = (cases.iter().enumerate())
        .map(|(at, (matcher, ..))| {
            let matcher = quoted(matcher);
            format!(
                "{{\"matcher\": {matcher}, \"hooks\": [{{\"type\": \"command\", \"command\": \
                 \"echo {at}\", \"timeout\": 9}}]}}"
            )
        })
        .collect();
    let handlers: Vec<String> = (timeouts.iter())
        .map(|(written, _)| format!("{{\"type\": \"command\", \"command\": \"true\"{written}}}"))
        .collect();
    let handlers = handlers.join(", ");
    let hooks = dir.join("tools/hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(
        hooks.join("hooks.json"),
        format!(
            "{{\"hooks\": {{\"PreToolUse\": [{}], \"PostToolUse\": [{{\"hooks\": [{handlers}]}}], \
             \"Stop\": [{{\"hooks\": [{handlers}]}}]}}}}",
            groups.join(", ")
        ),
    )
    .unwrap();

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // One warning for each part, though two matchers have it.
    let mut parts: Vec<&str> = Vec::new();
    for part in cases.iter().flat_map(|(_, _, parts)| *parts) {
        if !parts.contains(part) {
            parts.push(part);
        }
    }
    let expected: String = (parts.iter())
        .map(|part| {
            format!(
                "Agentfile:3: warning: `ap` knows no Antigravity tool for `{part}`, so it leaves \
                 out the plugin `tools`'s `PreToolUse` hooks for it\n"
            )
        })
        // Not for `Stop`, which has no tool call.
        .chain(
            ["PreToolUse", "PostToolUse"]
                .map(|event| tool_hook_warning("Antigravity", event))
                .map(|warning| format!("Agentfile:3: warning: {warning}\n")),
        )
        .collect();
    assert_eq!(stderr(&output), expected);
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let written = extensions::json::parse(&file_text(&found, "hooks.json")).unwrap();
    let text = |event: &str| {
        let event = written.get("tools").and_then(|hook| hook.get(event));
        extensions::json::text(event.unwrap(), extensions::json::Layout::Spaced)
    };
    let groups: Vec<String> = (cases.iter().enumerate())
        .filter_map(|(at, (_, matcher, _))| {
            let matcher = quoted((*matcher)?);
            Some(format!(
                "{{\"matcher\": {matcher}, \"hooks\": [{{\"type\": \"command\", \"command\": \
                 \"echo {at}\", \"timeout\": 9}}]}}"
            ))
        })
        .collect();
    assert_eq!(text("PreToolUse"), format!("[{}]", groups.join(", ")));
    let handlers: Vec<String> = (timeouts.iter())
        .map(|(_, timeout)| {
            format!("{{\"type\": \"command\", \"command\": \"true\", \"timeout\": {timeout}}}")
        })
        .collect();
    let handlers = handlers.join(", ");
    assert_eq!(
        text("PostToolUse"),
        format!("[{{\"hooks\": [{handlers}]}}]")
    );
    assert_eq!(text("Stop"), format!("[{handlers}]"));
}

/// The build warning for the hooks on `event` that the plugin `tools` keeps
/// for `harness`, whose form for them isn't its own.
pub(super) fn tool_hook_warning(harness: &str, event: &str) -> String {
    format!(
        "{harness} has its own form for a hook's tool call and answer, so the plugin `tools`'s \
         `{event}` hooks still run, but one written only for another harness can't read or deny \
         the call"
    )
}

/// The build warning for the `SessionStart` hooks that the plugin `tools`
/// keeps for `harness`, whose form for an answer isn't its own.
pub(super) fn session_start_warning(harness: &str) -> String {
    format!(
        "{harness} has its own form for a hook's answer, so the plugin `tools`'s `SessionStart` \
         hooks still run, but one written only for another harness can't give the model context"
    )
}

// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, a `SessionStart` group whose matcher, read the same way, doesn't match `startup` is left out with a build warning that names it, because Antigravity runs a `SessionStart` hook only when a conversation starts.
// spec(PLUGIN under Antigravity): A matcher that is empty, `*`, `startup,resume`, `^startup$`, or `start.*` matches it, and `start(up)?`, which has a group inside a part, doesn't.
// spec(PLUGIN under Antigravity): The other parts of a matcher that matches it, such as `resume` in `startup,resume`, get no warning.
// spec(PLUGIN under Antigravity): A plugin rendered for Antigravity that keeps a `SessionStart` hook gets a build warning that names the event, because only an answer in Antigravity's own form, `injectSteps`, reaches the model, and not the plain output or the `additionalContext` that Claude Code gives it.
// spec(PLUGIN under Antigravity): `ap` doesn't translate that output, and keeps the hook, because one that only prepares the machine still works.
#[test]
fn a_session_start_hook_runs_under_antigravity_when_its_matcher_matches_startup() {
    let scratch = Scratch::new("plugin-session-start-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let kept = [
        "",
        "*",
        "startup",
        "resume|startup",
        // A list of whole names.
        "startup,resume",
        "startup, clear",
        "resume | startup",
        // A regular expression.
        "^startup$",
        ".*",
        "start.*",
        "^start",
        "^(startup|resume)$",
        "^resume$|(?:clear|startup)",
    ];
    let left_out = [
        "resume",
        "resume, clear",
        "start",
        "Startup",
        ",",
        "^start$",
        "^(resume|clear)$",
        "start(up)?",
    ];
    let groups: Vec<String> = (left_out.iter().chain(&kept))
        .map(|matcher| {
            format!(
                "{{\"matcher\": \"{matcher}\", \"hooks\": [{{\"type\": \"command\", \
                 \"command\": \"echo '{matcher}'\", \"timeout\": 9}}]}}"
            )
        })
        .collect();
    let hooks = dir.join("tools/hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(
        hooks.join("hooks.json"),
        format!(
            "{{\"hooks\": {{\"SessionStart\": [{}]}}}}",
            groups.join(", ")
        ),
    )
    .unwrap();

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let expected: String = (left_out.iter())
        .map(|matcher| {
            format!(
                "Agentfile:3: warning: Antigravity runs `SessionStart` hooks only when a \
                 conversation starts, so `ap` leaves out the plugin `tools`'s `SessionStart` \
                 hooks for `{matcher}`\n"
            )
        })
        // One for the event, though it keeps many hooks.
        .chain([format!(
            "Agentfile:3: warning: {}\n",
            session_start_warning("Antigravity")
        )])
        .collect();
    assert_eq!(stderr(&output), expected);
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let handlers: Vec<String> = (kept.iter())
        .map(|matcher| {
            format!("{{\"type\": \"command\", \"command\": \"echo '{matcher}'\", \"timeout\": 9}}")
        })
        .collect();
    assert_eq!(
        file_text(&found, "hooks.json"),
        format!(
            "{{\n  \"tools\": {{\n    \"SessionStart\": [{}]\n  }}\n}}\n",
            handlers.join(", ")
        )
    );
}

/// A Claude Code plugin's hooks, some of whose handlers have an `if`. Claude
/// Code runs a handler with an empty `if` on every call, and one with any
/// other `if` on no event but a tool's.
const HOOKS_WITH_IF: &str = r#"{"hooks": {
    "PreToolUse": [
        {"matcher": "Bash", "hooks": [
            {"type": "command", "command": "./deny.sh", "if": "Bash(git push *)"},
            {"type": "command", "command": "./check.sh"},
            {"type": "command", "command": "./log.sh", "if": ""}]},
        {"matcher": "Edit", "hooks": [
            {"type": "command", "command": "./deny.sh", "if": "Edit(*.lock)"}]}],
    "PostToolUse": [{"hooks": [
        {"type": "command", "command": "./sync.sh", "if": "Bash(git *)"},
        {"type": "prompt", "prompt": "Check.", "if": "Bash(git *)"}]}],
    "Stop": [{"hooks": [
        {"type": "command", "command": "./stop.sh", "if": "Bash(git *)"}]}]}}"#;

/// The warning for the handlers on `event` with the `if` `rule` that `ap`
/// leaves out for `harness`.
fn if_warning(harness: &str, event: &str, rule: &str) -> String {
    format!(
        "Agentfile:3: warning: {harness} ignores a hook's `if`, so `ap` leaves out the \
         plugin `tools`'s `{event}` hooks with the `if` `{rule}`\n"
    )
}

// spec(PLUGIN under Codex): A handler with text in its `if`, such as `Bash(git push *)`, is left out with a build warning that names it too, because Codex ignores an `if` and would run the handler on every call.
#[test]
fn a_hook_handler_with_an_if_is_left_out_for_codex() {
    let scratch = Scratch::new("plugin-hook-if-to-codex");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let hooks = dir.join("tools/hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(hooks.join("hooks.json"), HOOKS_WITH_IF).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let left_out = |event, rule| if_warning("Codex", event, rule);
    assert_eq!(
        stderr(&output),
        [
            left_out("PreToolUse", "Bash(git push *)"),
            left_out("PreToolUse", "Edit(*.lock)"),
            left_out("PostToolUse", "Bash(git *)"),
            "Agentfile:3: warning: Codex has no `prompt` hooks, so `ap` leaves out the plugin \
             `tools`'s `prompt` hooks on `PostToolUse`\n"
                .to_string(),
            left_out("Stop", "Bash(git *)"),
        ]
        .concat()
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert_eq!(
        file_text(&found, "hooks/hooks.json"),
        "{\n  \"hooks\": {\n    \"PreToolUse\": [{\"matcher\": \"Bash\", \"hooks\": \
         [{\"type\": \"command\", \"command\": \"./check.sh\"}, {\"type\": \"command\", \
         \"command\": \"./log.sh\", \"if\": \"\"}]}]\n  }\n}\n"
    );
}

// spec(PLUGIN under Antigravity): One with text in its `if`, such as `Bash(git push *)`, is left out with a build warning that names it too, because Antigravity ignores an `if` and would run the handler on every call.
// spec(PLUGIN under Antigravity): A hook left with no handlers is left out too.
#[test]
fn a_hook_handler_with_an_if_is_left_out_for_antigravity() {
    let scratch = Scratch::new("plugin-hook-if-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let hooks = dir.join("tools/hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(hooks.join("hooks.json"), HOOKS_WITH_IF).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let left_out = |event, rule| if_warning("Antigravity", event, rule);
    assert_eq!(
        stderr(&output),
        [
            left_out("PreToolUse", "Bash(git push *)"),
            left_out("PreToolUse", "Edit(*.lock)"),
            left_out("PostToolUse", "Bash(git *)"),
            "Agentfile:3: warning: Antigravity has no `prompt` hooks, so `ap` leaves out the \
             plugin `tools`'s `prompt` hooks on `PostToolUse`\n"
                .to_string(),
            left_out("Stop", "Bash(git *)"),
            // `PostToolUse` keeps no hook.
            format!(
                "Agentfile:3: warning: {}\n",
                tool_hook_warning("Antigravity", "PreToolUse")
            ),
        ]
        .concat()
    );
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert_eq!(
        file_text(&found, "hooks.json"),
        "{\n  \"tools\": {\n    \"PreToolUse\": [{\"matcher\": \"run_command\", \"hooks\": \
         [{\"type\": \"command\", \"command\": \"./check.sh\", \"timeout\": 60}, {\"type\": \
         \"command\", \"command\": \"./log.sh\", \"if\": \"\", \"timeout\": 60}]}]\n  }\n}\n"
    );
}
