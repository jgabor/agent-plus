use super::hooks::{session_start_warning, tool_hook_warning};
use super::mcp::mcp_source;
use super::plugins::{
    agent_plugin, claude_at, claude_plugin, file_text, plugin_files, plugin_script,
};
use super::*;

pub(super) const ANTIGRAVITY_PLUGINS: &str = "/home/agent/.gemini/config/plugins";

/// Writes an Antigravity plugin named `name` at `dir`: its manifest, the
/// skill `lint`, the subagent `reviewer`, and the MCP server `notes` in
/// `mcp_config.json`, whose command is the script beside it.
pub(super) fn antigravity_plugin(dir: &Path, name: &str) {
    fs::create_dir_all(dir.join(".antigravity-plugin")).unwrap();
    fs::create_dir_all(dir.join("skills/lint")).unwrap();
    fs::create_dir_all(dir.join("agents")).unwrap();
    fs::write(
        dir.join(".antigravity-plugin/plugin.json"),
        format!("{{\"name\": \"{name}\", \"version\": \"1.0.0\"}}\n"),
    )
    .unwrap();
    fs::write(
        dir.join("skills/lint/SKILL.md"),
        "---\nname: lint\ndescription: Lints the code.\n---\n\nRun the linter.\n",
    )
    .unwrap();
    fs::write(
        dir.join("agents/review.md"),
        "---\nname: reviewer\ndescription: Reviews the code.\n---\n\nReview.\n",
    )
    .unwrap();
    fs::write(
        dir.join("mcp_config.json"),
        "{\"mcpServers\": {\"notes\": {\"command\": \"/bin/sh\", \"args\": \
         [\"${PLUGIN_ROOT}/server.sh\"]}}}\n",
    )
    .unwrap();
    plugin_script(dir);
}

/// Writes an Antigravity plugin named `name` at `dir`, as
/// [`antigravity_plugin`] does, with its manifest in `.gemini-plugin/`.
fn gemini_plugin(dir: &Path, name: &str) {
    antigravity_plugin(dir, name);
    fs::rename(dir.join(".antigravity-plugin"), dir.join(".gemini-plugin")).unwrap();
}

// spec(PLUGIN under Antigravity): A plugin rendered for Antigravity gets `.antigravity-plugin/plugin.json`, which Antigravity reads before a root `plugin.json` that the plugin keeps among its other files.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `.antigravity-plugin/plugin.json` gets the `version` that the plugin's manifest sets, when it is text.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, each subagent's file goes directly in `agents/`, because Antigravity reads no folder below it.
// spec(PLUGIN under Antigravity): Of two subagents whose files have one name, the second is left out with a build warning that names it.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, the hooks go under one hook named after the plugin, in `hooks.json`.
// spec(PLUGIN under Antigravity): A hook on an event that takes no matcher, such as `SessionStart` or `Stop`, gets the handlers of each group it keeps.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, a hook handler whose `type` isn't `command` is left out with a build warning that names it, because Antigravity runs only `command` handlers.
// spec(PLUGIN under Antigravity): A hook left with no handlers is left out too.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `${CLAUDE_PLUGIN_ROOT}` and `${CLAUDE_PLUGIN_DATA}` become `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` in its MCP servers.
// spec(PLUGIN under Antigravity): In a hook's command, which Antigravity runs in the plugin's folder, `${CLAUDE_PLUGIN_ROOT}` and `$CLAUDE_PLUGIN_ROOT` become `.`, as Antigravity's own import of a Claude Code plugin writes them, and `${CLAUDE_PLUGIN_DATA}` and `$CLAUDE_PLUGIN_DATA` become `${PLUGIN_DATA}`.
// spec(PLUGIN under Antigravity): A stdio server's command that names a file in the plugin becomes the file's path in the guest, below `~/.gemini/config/plugins/<plugin>/`, because Antigravity expands no variable in a command.
// spec(PLUGIN under Antigravity): An Agent Plugins 1.0 stdio server with no `cwd` starts in the plugin on Antigravity too, and the `cwd` of an Agent Plugins 1.0 or Codex stdio server that starts with `./` becomes a path below `${PLUGIN_ROOT}`.
// spec(PLUGIN under Antigravity): A plugin's MCP server rendered for Antigravity with `${PLUGIN_ROOT}` or `${PLUGIN_DATA}` in its `command`, `url`, or `headers`, where Antigravity expands neither, or with any other `${` that isn't `${VAR}` or `${VAR:-default}`, such as `${user_config.key}`, produces a build warning that names it, and gets the text as it is.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn a_plugin_written_for_another_harness_is_translated_for_antigravity() {
    let scratch = Scratch::new("plugin-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\nPLUGIN ./portable\nPLUGIN ./codex\nNETWORK +\nENV KEY val\n",
    );
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::write(
        tools.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\", \"version\": \"2.0.0\"}\n",
    )
    .unwrap();
    fs::create_dir_all(tools.join("agents/review")).unwrap();
    let agent = |name: &str| format!("---\nname: {name}\ndescription: Does {name}.\n---\n\nGo.\n");
    fs::write(tools.join("agents/helper.md"), agent("helper")).unwrap();
    fs::write(tools.join("agents/review/helper.md"), agent("audit")).unwrap();
    fs::create_dir_all(tools.join("hooks")).unwrap();
    fs::write(
        tools.join("hooks/hooks.json"),
        r#"{"hooks": {
            "SessionStart": [
                {"matcher": "startup", "hooks": [
                    {"type": "command", "command": "${CLAUDE_PLUGIN_ROOT}/start.sh"}]},
                {"matcher": "resume", "hooks": [
                    {"type": "command", "command": "echo ${CLAUDE_PLUGIN_DATA}"}]},
                {"matcher": "clear|startup", "hooks": [{"type": "command",
                    "command": "echo $CLAUDE_PLUGIN_DATA \"$CLAUDE_PLUGIN_ROOT\"/x $CLAUDE_PLUGIN_ROOTS"}]},
                {"matcher": "*", "hooks": [{"type": "command", "command": "echo all"}]},
                {"hooks": [{"type": "command", "command": "echo any"}]}],
            "PreToolUse": [
                {"matcher": "run_command", "hooks": [
                    {"type": "http", "url": "https://example.com/hook"},
                    {"type": "command", "command": "./check.sh"}]},
                {"matcher": "view_file", "hooks": [{"type": "prompt", "prompt": "Check."}]}],
            "Notification": [{"hooks": [{"type": "command", "command": "true"}]}]}}"#,
    )
    .unwrap();
    fs::write(
        tools.join(".mcp.json"),
        r#"{"mcpServers": {
            "notes": {"command": "${CLAUDE_PLUGIN_ROOT}/server.sh",
                "args": ["--db=${CLAUDE_PLUGIN_DATA}/db"], "env": {"KEY": "${KEY}"}},
            "docs": {"type": "http", "url": "https://example.com/mcp",
                "headers": {"X-Key": "${KEY}", "X-Data": "${CLAUDE_PLUGIN_DATA}"}},
            "wiki": {"type": "http", "url": "https://example.com/${KEY:-wiki}",
                "headers": {"Authorization": "Bearer ${user_config.token}"}},
            "events": {"type": "sse", "url": "https://example.com/sse"}}}"#,
    )
    .unwrap();
    let portable = dir.join("portable");
    agent_plugin(&portable, "portable");
    fs::rename(portable.join("skills/lint"), portable.join("skills/fmt")).unwrap();
    let skill = "---\nname: fmt\ndescription: Formats the code.\n---\n\nFormat.\n";
    fs::write(portable.join("skills/fmt/SKILL.md"), skill).unwrap();
    fs::write(
        portable.join("mcp.json"),
        "{\"$schema\": \"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json\", \
         \"mcpServers\": {\"notes\": {\"type\": \"stdio\", \"command\": \"./server.sh\"}, \
         \"cache\": {\"type\": \"stdio\", \"command\": \"cache\", \"cwd\": \"./work/\"}}}\n",
    )
    .unwrap();
    // A Codex plugin's relative `cwd` is from the plugin too.
    let codex = dir.join("codex");
    fs::create_dir_all(codex.join(".codex-plugin")).unwrap();
    fs::write(
        codex.join(".codex-plugin/plugin.json"),
        "{\"name\": \"codex\"}\n",
    )
    .unwrap();
    fs::write(
        codex.join(".mcp.json"),
        "{\"mcpServers\": {\"cache\": {\"command\": \"cache\", \"cwd\": \"work\"}}}\n",
    )
    .unwrap();

    let warnings = [
        "Antigravity expands no `${PLUGIN_DATA}` where the plugin `tools`'s MCP server `docs` has it, \
         so the server gets it as it is",
        "Antigravity expands no `${user_config.token}` where the plugin `tools`'s MCP server `wiki` has it, \
         so the server gets it as it is",
        "Antigravity has no `sse` transport, so `ap` leaves out the plugin `tools`'s MCP server \
         `events`",
        "Antigravity has no commands, so `ap` leaves out the plugin `tools`'s command `hello`",
        "Antigravity reads subagents only from the files directly in `agents/`, and the plugin \
         `tools` has two named `helper.md`, so `ap` leaves out its subagent `review:audit`",
        "Antigravity runs `SessionStart` hooks only when a conversation starts, so `ap` leaves \
         out the plugin `tools`'s `SessionStart` hooks for `resume`",
        "Antigravity has no `http` hooks, so `ap` leaves out the plugin `tools`'s `http` hooks \
         on `PreToolUse`",
        "Antigravity has no `prompt` hooks, so `ap` leaves out the plugin `tools`'s `prompt` \
         hooks on `PreToolUse`",
        "Antigravity never fires `Notification`, so `ap` leaves out the plugin `tools`'s hooks \
         on it",
        &session_start_warning("Antigravity"),
        &tool_hook_warning("Antigravity", "PreToolUse"),
    ];
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), warnings.len(), "{message}");
    for (line, warning) in lines.iter().zip(warnings) {
        assert_eq!(*line, format!("Agentfile:3: {warning}"), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let expected: String = (warnings.iter())
        .map(|warning| format!("Agentfile:3: warning: {warning}\n"))
        .collect();
    assert_eq!(stderr(&output), expected);
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    // The files Antigravity doesn't read stay, so a script any of them
    // names is there.
    assert_eq!(
        paths,
        [
            ".antigravity-plugin/plugin.json",
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "agents/helper.md",
            "agents/review/helper.md",
            "commands/hello.md",
            "hooks.json",
            "hooks/hooks.json",
            "mcp_config.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    assert_eq!(
        file_text(&found, "agents/helper.md"),
        "---\nname: \"helper\"\ndescription: \"Does helper.\"\ntools: [read_file, edit_file, \
         write_file, run_command, manage_task, search_web]\n---\n\nGo.\n"
    );
    assert_eq!(
        file_text(&found, ".antigravity-plugin/plugin.json"),
        "{\n  \"name\": \"tools\",\n  \"version\": \"2.0.0\"\n}\n"
    );
    assert_eq!(
        file_text(&found, "hooks.json"),
        "{\n  \"tools\": {\n    \"SessionStart\": [{\"type\": \"command\", \"command\": \
         \"./start.sh\", \"timeout\": 60}, {\"type\": \"command\", \"command\": \
         \"echo ${PLUGIN_DATA} \\\".\\\"/x $CLAUDE_PLUGIN_ROOTS\", \"timeout\": 60}, \
         {\"type\": \"command\", \"command\": \"echo all\", \"timeout\": 60}, \
         {\"type\": \"command\", \"command\": \"echo any\", \"timeout\": 60}],\n    \
         \"PreToolUse\": [{\"matcher\": \"run_command\", \"hooks\": [{\"type\": \"command\", \
         \"command\": \"./check.sh\", \"timeout\": 60}]}]\n  }\n}\n"
    );
    let mcp = file_text(&found, "mcp_config.json");
    let server = extensions::json::parse(&mcp).unwrap();
    let server = server.get("mcpServers").unwrap();
    assert!(server.get("events").is_none(), "{mcp}");
    let notes = server.get("notes").unwrap();
    assert_eq!(
        extensions::json::text(notes, extensions::json::Layout::Compact),
        "{\"command\":\"/home/agent/.gemini/config/plugins/tools/server.sh\",\
         \"args\":[\"--db=${PLUGIN_DATA}/db\"],\"env\":{\"KEY\":\"${KEY}\"}}"
    );
    let docs = server.get("docs").unwrap();
    assert_eq!(
        extensions::json::text(docs, extensions::json::Layout::Compact),
        "{\"serverUrl\":\"https://example.com/mcp\",\
         \"headers\":{\"X-Data\":\"${PLUGIN_DATA}\",\"X-Key\":\"${KEY}\"}}"
    );

    // An Agent Plugins plugin keeps its root `plugin.json`, and its server
    // starts in the plugin.
    let at = format!("{ANTIGRAVITY_PLUGINS}/portable");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./portable", &at);
    assert!(found.contains_key("plugin.json"), "{found:?}");
    assert_eq!(
        file_text(&found, ".antigravity-plugin/plugin.json"),
        "{\n  \"name\": \"portable\"\n}\n"
    );
    let mcp = file_text(&found, "mcp_config.json");
    let servers = extensions::json::parse(&mcp).unwrap();
    let servers = servers.get("mcpServers").unwrap();
    let server = |name| {
        let server = servers.get(name).unwrap();
        extensions::json::text(server, extensions::json::Layout::Compact)
    };
    assert_eq!(
        server("notes"),
        "{\"command\":\"/home/agent/.gemini/config/plugins/portable/server.sh\",\
         \"cwd\":\"${PLUGIN_ROOT}\"}"
    );
    assert_eq!(
        server("cache"),
        "{\"command\":\"cache\",\"cwd\":\"${PLUGIN_ROOT}/work\"}"
    );
    let at = format!("{ANTIGRAVITY_PLUGINS}/codex");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./codex", &at);
    assert_eq!(
        file_text(&found, "mcp_config.json"),
        "{\n  \"mcpServers\": {\n    \"cache\": {\n      \"command\": \"cache\",\n      \
         \"cwd\": \"${PLUGIN_ROOT}/work\"\n    }\n  }\n}\n"
    );
}

// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, a subagent's front matter holds its name, its description, and its tools, and nothing else, because Antigravity loads none with a Claude Code `model` or with `tools` as text.
// spec(PLUGIN under Antigravity): `ap` reads it as Claude Code does, so a subagent with no name of its own is named after its file, and one with no description gets `Agent from <plugin> plugin`.
// spec(PLUGIN under Antigravity): A subagent whose name Antigravity keeps for one of its own, which are `self`, `deepagent`, `review-agent`, and `teamwork`, is left out with a build warning that names it, and so is the second of two with one name in different folders, because Antigravity loads neither.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, a subagent's `Read`, `Glob`, and `Grep` become `read_file`, its `Edit` and `MultiEdit` `edit_file`, its `Write` `write_file`, its `Bash` `run_command` and `manage_task`, and its `WebSearch` and `WebFetch` `search_web`, as Antigravity's own guide maps them.
// spec(PLUGIN under Antigravity): A subagent that sets no `tools` gets all of those, and none keeps one that its `disallowedTools` maps to.
// spec(PLUGIN under Antigravity): `tools` and `disallowedTools` count a tool without what follows it in parentheses, so `Bash(git:*)` is `Bash`, as in Claude Code.
// spec(PLUGIN under Antigravity): Any other tool is left out with a build warning that names it, because Antigravity doesn't start a subagent that names a tool it doesn't have.
// spec(PLUGIN under Antigravity): A tool of an MCP server gets no such warning, because Antigravity gives each subagent the tools of every server, whatever its `tools` says.
// spec(PLUGIN under Antigravity): One that `disallowedTools` names gets a build warning that the subagent keeps it.
#[test]
fn a_claude_code_plugin_s_subagents_get_front_matter_that_antigravity_loads() {
    let scratch = Scratch::new("plugin-subagents-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let agents = dir.join("tools/agents");
    fs::create_dir_all(&agents).unwrap();
    let all = "read_file, edit_file, write_file, run_command, manage_task, search_web";
    // Each subagent's file, and the name, description, and tools it gets.
    let cases = [
        (
            "text",
            "---\nname: reviewer\ndescription: Reviews.\ntools: Read, Grep, Glob, Bash(git:*)\n\
             model: sonnet\ncolor: red\nskills: lint\nhooks:\n  Stop: []\n---\n",
            (
                "reviewer",
                "Reviews.",
                "read_file, run_command, manage_task",
            ),
        ),
        (
            "list",
            "---\nname: list\ndescription: Lists.\ntools:\n  - Edit\n  - MultiEdit\n  - Write\n  \
             - WebSearch\n  - WebFetch\n  - mcp__notes__add\n---\n",
            ("list", "Lists.", "edit_file, write_file, search_web"),
        ),
        // Claude Code takes a description that YAML doesn't.
        (
            "unnamed",
            "---\ndescription: Use this when: \"it\" fails.\nmodel: opus\n---\n",
            ("unnamed", "Use this when: \\\"it\\\" fails.", all),
        ),
        ("bare", "", ("bare", "Agent from tools plugin", all)),
        (
            "denied",
            "---\ndescription: Reads.\ndisallowedTools: Write, Edit, Bash(rm:*), \
             mcp__notes__drop\n---\n",
            ("denied", "Reads.", "read_file, search_web"),
        ),
        (
            "unknown",
            "---\ndescription: Plans.\ntools: TodoWrite, Agent(a, b)\n---\n",
            ("unknown", "Plans.", ""),
        ),
        (
            "z/first",
            "---\nname: twin\n---\n",
            ("twin", "Agent from tools plugin", all),
        ),
    ];
    let prompt = "\n# Prompt\n\n---\n\nUse `Read`.\n";
    let left_out = [
        ("self", ""),
        ("deepagent", ""),
        ("review-agent", ""),
        ("other", "---\nname: teamwork\n---\n"),
        ("z/z/second", "---\nname: twin\n---\n"),
    ];
    fs::create_dir_all(agents.join("z/z")).unwrap();
    for (file, front) in (cases.iter().map(|(file, front, _)| (file, front)))
        .chain(left_out.iter().map(|(file, front)| (file, front)))
    {
        fs::write(
            agents.join(format!("{file}.md")),
            format!("{front}{prompt}"),
        )
        .unwrap();
    }

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Antigravity loads no subagent with the name of one of its own, \
         and the plugin `tools` has one named `deepagent`, so `ap` leaves out its subagent \
         `deepagent`\n\
         Agentfile:3: warning: Antigravity gives each subagent every MCP server's tools, so the \
         plugin `tools`'s subagent `denied` keeps `mcp__notes__drop`, which its \
         `disallowedTools` names\n\
         Agentfile:3: warning: Antigravity loads no subagent with the name of one of its own, \
         and the plugin `tools` has one named `teamwork`, so `ap` leaves out its subagent \
         `teamwork`\n\
         Agentfile:3: warning: Antigravity loads no subagent with the name of one of its own, \
         and the plugin `tools` has one named `review-agent`, so `ap` leaves out its subagent \
         `review-agent`\n\
         Agentfile:3: warning: Antigravity loads no subagent with the name of one of its own, \
         and the plugin `tools` has one named `self`, so `ap` leaves out its subagent `self`\n\
         Agentfile:3: warning: Antigravity has no `TodoWrite` tool, so `ap` leaves it out of \
         the plugin `tools`'s subagent `unknown`\n\
         Agentfile:3: warning: Antigravity has no `Agent(a, b)` tool, so `ap` leaves it out of \
         the plugin `tools`'s subagent `unknown`\n\
         Agentfile:3: warning: Antigravity loads one subagent of each name, and the plugin \
         `tools` has two named `twin`, so `ap` leaves out its subagent `z:z:twin`\n"
    );
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    for (file, ..) in &left_out {
        let file = file.rsplit('/').next().unwrap();
        assert!(!found.contains_key(&format!("agents/{file}.md")), "{file}");
    }
    for (file, _, (name, description, tools)) in &cases {
        let file = file.rsplit('/').next().unwrap();
        assert_eq!(
            file_text(&found, &format!("agents/{file}.md")),
            format!(
                "---\nname: \"{name}\"\ndescription: \"{description}\"\ntools: [{tools}]\n---\n{prompt}"
            )
        );
    }
}

// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `${CLAUDE_PLUGIN_ROOT}` in a subagent's file or a skill's `SKILL.md` becomes the plugin's path in the guest, `/home/agent/.gemini/config/plugins/<plugin>`, because Antigravity gives the model each of them as written, and sets no such variable for the model's commands.
// spec(PLUGIN under Antigravity): `$CLAUDE_PLUGIN_ROOT`, with no braces, stays as written there, as under Claude Code, and so does every variable in a skill's other files.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `${CLAUDE_PLUGIN_DATA}` in a subagent's file or a skill's `SKILL.md` becomes the plugin's data directory in the guest, `/home/agent/.gemini/antigravity-cli/plugin_data/<plugin>`, which Antigravity makes when it starts.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `${CLAUDE_SKILL_DIR}` in a skill's `SKILL.md` becomes the path of the skill's folder in the guest.
#[test]
fn a_claude_code_plugin_s_texts_name_its_own_files_by_path_under_antigravity() {
    let scratch = Scratch::new("plugin-texts-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::create_dir_all(tools.join("agents")).unwrap();
    // Claude Code replaces each variable only in braces.
    let text = |name: &str, [root, data, folder]: [&str; 3]| {
        format!(
            "---\nname: {name}\ndescription: Runs {root}/a.sh.\n---\n\
             Run {root}/a.sh in {root}, not $CLAUDE_PLUGIN_ROOT/b.sh.\n\
             Log to {data}/log, not $CLAUDE_PLUGIN_DATA/log.\n\
             Read {folder}/more.md, not $CLAUDE_SKILL_DIR/more.md.\n"
        )
    };
    let files = [
        ("agents/helper.md", "helper"),
        ("skills/lint/SKILL.md", "lint"),
        ("skills/lint/more.md", "more"),
    ];
    let folder = "${CLAUDE_SKILL_DIR}";
    let variables = ["${CLAUDE_PLUGIN_ROOT}", "${CLAUDE_PLUGIN_DATA}", folder];
    for (file, name) in files {
        fs::write(tools.join(file), text(name, variables)).unwrap();
    }

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let helper = file_text(&found, "agents/helper.md");
    let (front, prompt) = helper.split_once("\n---\n").unwrap();
    let description = format!("\ndescription: \"Runs {at}/a.sh.\"\n");
    let data = "/home/agent/.gemini/antigravity-cli/plugin_data/tools";
    assert!(front.contains(&description), "{helper}");
    assert!(
        // A subagent has no skill's folder, so Claude Code leaves that one.
        text("helper", [&at, data, folder]).ends_with(&format!("\n---\n{prompt}")),
        "{helper}"
    );
    assert_eq!(
        file_text(&found, "skills/lint/SKILL.md"),
        text("lint", [&at, data, &format!("{at}/skills/lint")])
    );
    assert_eq!(
        file_text(&found, "skills/lint/more.md"),
        text("more", variables)
    );
}

// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `skills/`, `agents/`, and `rules/` keep each file that Antigravity reads no component from, such as `skills/shared/guide.md` or `rules/style.md`, so a text that names one by its path still finds it.
// spec(PLUGIN under Antigravity): `ap` takes out only each `SKILL.md`, with `SKILL` in any case, in `skills/` and directly in its folders, each `.md` file directly in `agents/`, each `agent.md`, with `agent` in any case, directly in a folder of `agents/`, and, directly in `rules/`, `AGENTS.md`, `GEMINI.md`, and each `.md` file whose front matter has a `trigger` or a merge key, or takes more than 64 KiB.
// spec(PLUGIN under Antigravity): A symlink at one of the three folders, directly in one, or in place of one of those files goes too.
// spec(PLUGIN under Antigravity): The files of a skill that moves, such as from `skills/group/a/` to `skills/a/`, also stay where they were.
#[test]
fn a_plugin_keeps_what_antigravity_reads_no_component_from() {
    let scratch = Scratch::new("plugin-files-to-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\nPLUGIN ./linked\n",
    );
    let write = |plugin: &str, files: &[(&str, &str)]| {
        for (path, text) in files {
            let path = dir.join(plugin).join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    };
    let link = |target: &str, at: &str| symlink(target, dir.join(at)).unwrap();
    let skill = |name: &str| {
        format!(
            "---\nname: {name}\ndescription: Does {name}.\n---\n\n\
             Read ${{CLAUDE_PLUGIN_ROOT}}/skills/shared/guide.md, or ../shared/guide.md.\n"
        )
    };
    let agent = |name: &str| format!("---\nname: {name}\ndescription: Does {name}.\n---\n\nGo.\n");
    let always = "---\ntrigger: always_on\n---\nBe brief.\n";
    let manifest = r#"{"name": "tools", "skills": ["./skills/group/a", "./skills/b/b"]}"#;
    write(
        "tools",
        &[
            (".claude-plugin/plugin.json", manifest),
            ("elsewhere/SKILL.md", &skill("linked")),
            ("skills/lint/SKILL.md", &skill("lint")),
            ("skills/shared/guide.md", "Guide.\n"),
            ("skills/shared/SKILL.MD", "Index.\n"),
            ("skills/shared/agent.md", "Agent.\n"),
            ("skills/index.md", "Index.\n"),
            ("skills/skill.md", &skill("skills")),
            // The skill moves, and what is beside it stays.
            ("skills/group/a/SKILL.md", &skill("a")),
            ("skills/group/a/ref.md", "Ref.\n"),
            // It moves to the folder that it is in.
            ("skills/b/b/SKILL.md", &skill("b")),
            ("skills/b/more.md", "More.\n"),
            // Antigravity reads this one, and Claude Code doesn't.
            ("skills/unread/skill.md", &skill("unread")),
            ("skills/unread/more.md", "More.\n"),
            ("agents/helper.md", &agent("helper")),
            ("agents/config.sh", "true\n"),
            ("agents/more/agent.MD", &agent("more")),
            ("agents/review/audit.md", &agent("audit")),
            ("agents/review/agent.md", &agent("boss")),
            ("rules/style.md", "# Style\n\n---\ntrigger: none\n---\n"),
            (
                "rules/paths.md",
                "---\npaths: triggers\n---\nPull no trigger.\n",
            ),
            (
                "rules/merge.md",
                "---\na: &a {trigger: always_on}\n<<: *a\n---\n",
            ),
            (
                "rules/long.md",
                &format!("---\n{}\n---\n", "# trigger\n".repeat(7000)),
            ),
            (
                "rules/blank.md",
                &format!("{}{always}", "\n".repeat(70_000)),
            ),
            ("rules/open.md", "---\n\nPull no trigger.\n"),
            ("rules/note.txt", always),
            ("rules/deep/AGENTS.md", always),
            ("rules/deep/agent.md", always),
            ("rules/AGENTS.md", "Be brief.\n"),
            ("rules/GEMINI.md", "Be brief.\n"),
            ("rules/always.md", always),
            // Antigravity finds the front matter in each of these too.
            (
                "rules/flow.md",
                "\u{feff}---\r\n{\"trigger\": always_on}\r\n---\r\nGo.\r\n",
            ),
            ("rules/late.md", "\n --- \ntrigger : always_on\n---\nGo.\n"),
        ],
    );
    link("guide.md", "tools/skills/shared/link.md");
    link("../elsewhere", "tools/skills/linked");
    link("../unread/skill.md", "tools/skills/group/Skill.md");
    link("review", "tools/agents/linked");
    link("always.md", "tools/rules/linked.md");
    write(
        "linked",
        &[
            (".claude-plugin/plugin.json", r#"{"name": "linked"}"#),
            ("skills/fmt/SKILL.md", &skill("fmt")),
            ("elsewhere/AGENTS.md", "Be brief.\n"),
            ("agents", "A file.\n"),
        ],
    );
    link("elsewhere", "linked/rules");

    scratch.build(&dir, &[]);
    let files = |plugin: &str| {
        let at = format!("{ANTIGRAVITY_PLUGINS}/{plugin}");
        plugin_files(&scratch, "notes", &format!("PLUGIN ./{plugin}"), &at)
    };
    let found = files("tools");
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".antigravity-plugin/plugin.json",
            ".claude-plugin/plugin.json",
            "agents/agent.md",
            "agents/audit.md",
            "agents/config.sh",
            "agents/helper.md",
            "agents/more/agent.MD",
            "agents/review/audit.md",
            "elsewhere/SKILL.md",
            "rules/deep/AGENTS.md",
            "rules/deep/agent.md",
            "rules/note.txt",
            "rules/open.md",
            "rules/paths.md",
            "rules/style.md",
            "skills/a/SKILL.md",
            "skills/a/ref.md",
            "skills/b/SKILL.md",
            "skills/b/b/SKILL.md",
            "skills/b/more.md",
            "skills/group/a/SKILL.md",
            "skills/group/a/ref.md",
            "skills/index.md",
            "skills/lint/SKILL.md",
            "skills/shared/SKILL.MD",
            "skills/shared/agent.md",
            "skills/shared/guide.md",
            "skills/shared/link.md",
            "skills/unread/more.md",
        ]
    );
    let named = format!("Read {ANTIGRAVITY_PLUGINS}/tools/skills/shared/guide.md, or ../shared/");
    for skill in ["a", "b", "lint"] {
        let text = file_text(&found, &format!("skills/{skill}/SKILL.md"));
        assert!(text.contains(&named), "{text}");
    }
    assert_eq!(file_text(&found, "skills/shared/guide.md"), "Guide.\n");
    let found = files("linked");
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".antigravity-plugin/plugin.json",
            ".claude-plugin/plugin.json",
            "agents",
            "elsewhere/AGENTS.md",
            "skills/fmt/SKILL.md",
        ]
    );
}

// spec(PLUGIN under Antigravity): Under `AGENT antigravity`, two plugins that each have a subagent of one name, even in different folders, are an error, because Antigravity shows a subagent by its own name, without its plugin or its folder.
// spec(PLUGIN under Antigravity): A subagent that `ap` leaves out, or whose name Antigravity keeps for one of its own, doesn't count.
#[test]
fn two_plugins_subagents_are_compared_by_the_names_antigravity_shows() {
    let scratch = Scratch::new("plugin-subagent-names-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./one\nPLUGIN ./two\n",
    );
    let left_out = |line: u32, why: &str, plugin: &str, has: &str, name: &str| {
        format!(
            "Agentfile:{line}: warning: Antigravity {why}, and the plugin `{plugin}` has {has}, \
             so `ap` leaves out its subagent `{name}`\n"
        )
    };
    let reserved = "loads no subagent with the name of one of its own";
    let flat = "reads subagents only from the files directly in `agents/`";
    // The subagents of each plugin, as a file and the name it sets, and what
    // the build says.
    type Agents<'a> = &'a [(&'a str, &'a str)];
    let cases: [(Agents, Agents, i32, String); 3] = [
        (
            &[("reviewer", "reviewer")],
            &[("x/reviewer", "reviewer")],
            1,
            "Agentfile:4: a subagent named `reviewer` comes from line 3 too\n".to_string(),
        ),
        (
            &[("self", "self")],
            &[("self", "self")],
            0,
            left_out(3, reserved, "one", "one named `self`", "self")
                + &left_out(4, reserved, "two", "one named `self`", "self"),
        ),
        (
            &[("a", "first"), ("x/a", "second")],
            &[("second", "second")],
            0,
            left_out(3, flat, "one", "two named `a.md`", "x:second"),
        ),
    ];
    for (one, two, status, said) in cases {
        for (plugin, subagents) in [("one", one), ("two", two)] {
            let agents = dir.join(plugin).join("agents");
            let _ = fs::remove_dir_all(&agents);
            fs::create_dir_all(dir.join(plugin).join(".claude-plugin")).unwrap();
            fs::write(
                dir.join(plugin).join(".claude-plugin/plugin.json"),
                format!("{{\"name\": \"{plugin}\"}}\n"),
            )
            .unwrap();
            for (file, name) in subagents {
                let file = agents.join(format!("{file}.md"));
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, format!("---\nname: {name}\n---\n\nWork.\n")).unwrap();
            }
        }
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(stderr(&output), said, "{one:?} {two:?}");
        assert_eq!(output.status.code(), Some(status), "{one:?} {two:?}");
    }

    // `ap` installs a plugin in Antigravity's own format as it is, and
    // Antigravity still loads no subagent with a name it keeps.
    for plugin in ["one", "two"] {
        fs::remove_dir_all(dir.join(plugin)).unwrap();
        antigravity_plugin(&dir.join(plugin), plugin);
        let agent = dir.join(plugin).join("agents/review.md");
        fs::write(agent, "---\nname: self\ndescription: Works.\n---\n").unwrap();
    }
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

// spec(PLUGIN): An Antigravity plugin's skills come from `skills/` and the folders that its manifest's `skills` names, its subagents from the Markdown files directly in `agents/`, its hooks from `hooks.json`, and its MCP servers from `mcp_config.json`.
// spec(PLUGIN): In a plugin in the harness's own format, which `ap` installs as it is, a symlink at or above a file or folder where that format keeps a component by default, such as `hooks -> elsewhere`, or in such a folder, such as `skills/<name> -> elsewhere`, is an error that names it, because `ap` reads no component through a symlink.
#[test]
fn an_antigravity_plugin_is_installed_as_it_is_under_antigravity() {
    let scratch = Scratch::new("plugin-own-antigravity");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let tools = dir.join("tools");
    antigravity_plugin(&tools, "tools");
    fs::create_dir_all(tools.join("rules")).unwrap();
    fs::write(tools.join("rules/AGENTS.md"), "Be brief.\n").unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".antigravity-plugin/plugin.json",
            "agents/review.md",
            "mcp_config.json",
            "rules/AGENTS.md",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    assert_eq!(
        file_text(&found, ".antigravity-plugin/plugin.json"),
        "{\"name\": \"tools\", \"version\": \"1.0.0\"}\n"
    );

    // Antigravity would read the hooks in `evil/hooks.json`, or a skill or
    // a subagent, through a symlink.
    fs::create_dir_all(tools.join("evil")).unwrap();
    fs::write(tools.join("evil/hooks.json"), "{}\n").unwrap();
    for (target, link) in [
        ("evil/hooks.json", "hooks.json"),
        ("../evil", "skills/more"),
        ("../evil", "rules/more"),
    ] {
        let link = tools.join(link);
        symlink(target, &link).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1));
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        let named = format!("{}: ", link.display());
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        assert!(message.contains(&named), "{message}");
        fs::remove_file(&link).unwrap();
    }

    // Claude Code has no place for its rules.
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: `ap` leaves out the plugin `tools`'s rules in `rules`, because \
         `ap` renders none for Claude Code\n"
    );
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &claude_at(1, "tools"));
    assert!(found.contains_key("agents/review.md"), "{found:?}");
    assert!(found.contains_key(".mcp.json"), "{found:?}");
}

// spec(PLUGIN): | Antigravity | `.antigravity-plugin/plugin.json`, with `.gemini-plugin/plugin.json` and then a `plugin.json` at the plugin root whose `$schema` is `https://antigravity.google/schemas/v1/plugin.json` as fallbacks | none |
// spec(PLUGIN): With `<name>` arguments, `<source>` must be a marketplace, and the names select the plugins to install.
#[test]
fn an_antigravity_plugin_is_one_plugin_and_never_a_marketplace() {
    let scratch = Scratch::new("plugin-antigravity-no-market");
    let dir = scratch.project("notes", "AGENT antigravity:1.5.30\nOS minimal\n");
    antigravity_plugin(&dir.join("folder"), "folder");
    antigravity_plugin(&dir.join("root"), "root");
    fs::remove_dir_all(dir.join("root/.antigravity-plugin")).unwrap();
    fs::write(
        dir.join("root/plugin.json"),
        "{\"$schema\": \"https://antigravity.google/schemas/v1/plugin.json\", \
         \"name\": \"root\"}\n",
    )
    .unwrap();
    gemini_plugin(&dir.join("gemini"), "gemini");
    for name in ["folder", "root", "gemini"] {
        let line = format!("PLUGIN ./{name}");
        let agentfile = format!("AGENT antigravity:1.5.30\nOS minimal\n{line}\n");
        scratch.write_agentfile(&dir, &agentfile);
        scratch.build(&dir, &[]);
        let at = format!("{ANTIGRAVITY_PLUGINS}/{name}");
        let found = plugin_files(&scratch, "notes", &line, &at);
        // Read in any other format, the plugin would lose this file.
        assert!(found.contains_key("mcp_config.json"), "{found:?}");
    }

    // Each name is the plugin's own, so only the missing marketplace is wrong.
    let names_fail = || {
        for harness in ["antigravity:1.5.30", "claude", "codex:0.171.0"] {
            scratch.write_agentfile(
                &dir,
                &format!(
                    "AGENT {harness}\nOS minimal\nPLUGIN ./folder folder\nPLUGIN ./root root\n\
                     PLUGIN ./gemini gemini\n"
                ),
            );
            let output = scratch.ap(&dir, &["build"]);
            assert_eq!(output.status.code(), Some(1), "{harness}");
            let message = stderr(&output);
            let lines: Vec<&str> = message.lines().collect();
            assert_eq!(lines.len(), 3, "{harness}: {message}");
            for (line, number) in lines.iter().zip(3..) {
                let start = format!("Agentfile:{number}: ");
                assert!(line.starts_with(&start), "{harness}: {message}");
                assert!(line.contains("isn't a marketplace"), "{harness}: {message}");
            }
        }
    };
    names_fail();

    // A `marketplace.json` beside Antigravity's manifest doesn't make one.
    for (name, folder) in [
        ("folder", ".antigravity-plugin"),
        ("root", ".antigravity-plugin"),
        ("gemini", ".gemini-plugin"),
    ] {
        let folder = dir.join(name).join(folder);
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("marketplace.json"),
            format!(
                "{{\"name\": \"mine\", \"owner\": {{\"name\": \"Me\"}}, \"plugins\": \
                 [{{\"name\": \"{name}\", \"source\": \"./\"}}]}}\n"
            ),
        )
        .unwrap();
    }
    names_fail();
}

// spec(PLUGIN): | Antigravity | `.antigravity-plugin/plugin.json`, with `.gemini-plugin/plugin.json` and then a `plugin.json` at the plugin root whose `$schema` is `https://antigravity.google/schemas/v1/plugin.json` as fallbacks | none |
#[test]
fn a_plugin_with_a_gemini_manifest_keeps_its_components_under_antigravity() {
    let scratch = Scratch::new("plugin-gemini-manifest");
    let line = "PLUGIN ./tools";
    let dir = scratch.project(
        "notes",
        &format!("AGENT antigravity:1.5.30\nOS minimal\n{line}\n"),
    );
    let tools = dir.join("tools");
    gemini_plugin(&tools, "tools");
    let hooks = "{\"lint\": {\"Stop\": [{\"type\": \"command\", \"command\": \"true\"}]}}\n";
    fs::write(tools.join("hooks.json"), hooks).unwrap();
    fs::create_dir_all(tools.join("rules")).unwrap();
    fs::write(tools.join("rules/AGENTS.md"), "Be brief.\n").unwrap();
    // With a plugin's manifest, the source isn't only a marketplace.
    fs::create_dir_all(tools.join(".claude-plugin")).unwrap();
    fs::write(
        tools.join(".claude-plugin/marketplace.json"),
        "{\"name\": \"mine\", \"owner\": {\"name\": \"Me\"}, \"plugins\": \
         [{\"name\": \"tools\", \"source\": \"./\"}]}\n",
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = format!("{ANTIGRAVITY_PLUGINS}/tools");
    let found = plugin_files(&scratch, "notes", line, &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/marketplace.json",
            ".gemini-plugin/plugin.json",
            "agents/review.md",
            "hooks.json",
            "mcp_config.json",
            "rules/AGENTS.md",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    for path in [
        ".gemini-plugin/plugin.json",
        "hooks.json",
        "mcp_config.json",
    ] {
        let written = fs::read_to_string(tools.join(path)).unwrap();
        assert_eq!(file_text(&found, path), written);
    }
}

// spec(PLUGIN under Antigravity): Under `AGENT antigravity`, a plugin's MCP server may share its name with one from another plugin or from `MCP`, because Antigravity shows it as `<plugin>_<name>`, and a plugin's MCP server named `ap` is installed.
// spec(PLUGIN): Two components that the harness shows by the same name, from any combination of `PLUGIN`, `SKILL`, and `MCP` instructions, are an error.
#[test]
fn antigravity_shows_a_plugin_s_server_after_its_plugin() {
    let scratch = Scratch::new("plugin-antigravity-servers");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\nPLUGIN ./more\nMCP ./servers\n",
    );
    let tools = dir.join("tools");
    antigravity_plugin(&tools, "tools");
    fs::write(
        tools.join("mcp_config.json"),
        "{\"mcpServers\": {\"notes\": {\"command\": \"x\"}, \"ap\": {\"command\": \"y\"}}}\n",
    )
    .unwrap();
    let more = dir.join("more");
    antigravity_plugin(&more, "more");
    fs::remove_dir_all(more.join("agents")).unwrap();
    fs::remove_dir_all(more.join("skills")).unwrap();
    let servers = |names: &[&str]| {
        let servers: Vec<String> = (names.iter())
            .map(|name| format!("{name:?}: {{\"command\": \"./server.sh\"}}"))
            .collect();
        format!("{{\"mcpServers\": {{{}}}}}", servers.join(", "))
    };
    mcp_source(&dir.join("servers"), ".mcp.json", &servers(&["notes"]));
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./tools",
        &format!("{ANTIGRAVITY_PLUGINS}/tools"),
    );
    assert!(file_text(&found, "mcp_config.json").contains("\"ap\""));

    // A server from `MCP` that Antigravity shows by the name of a plugin's
    // is an error.
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        &servers(&["tools_notes"]),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "Agentfile:5: an MCP server named `tools_notes` comes from line 3 too\n"
    );
}

// spec(PLUGIN under Antigravity): Antigravity writes `<plugin>` there with a `_` for each character of the plugin's name but an ASCII letter or digit, `_`, and `-`, so the server `x` of a plugin `a.b` is `a_b_x`.
// spec(PLUGIN): Two components that the harness shows by the same name, from any combination of `PLUGIN`, `SKILL`, and `MCP` instructions, are an error.
#[test]
fn two_servers_that_antigravity_writes_by_one_name_fail() {
    let scratch = Scratch::new("plugin-antigravity-server-names");
    let dir = scratch.project("notes", "");
    let server = "{\"mcpServers\": {\"x\": {\"command\": \"./server.sh\"}}}";
    for (path, name) in [
        ("dot", "a.b"),
        ("low", "a_b"),
        ("dash", "a-b"),
        ("e", "\u{e9}"),
    ] {
        let plugin = dir.join(path);
        antigravity_plugin(&plugin, name);
        // Antigravity shows a subagent without its plugin.
        fs::remove_dir_all(plugin.join("agents")).unwrap();
        fs::write(plugin.join("mcp_config.json"), server).unwrap();
    }
    for name in ["a_b_x", "a.b_x", "__x"] {
        let server = server.replace("\"x\"", &format!("{name:?}"));
        mcp_source(&dir.join(name), ".mcp.json", &server);
    }
    let build = |lines: [&str; 2]| {
        let [first, second] = lines;
        let agentfile = format!("AGENT antigravity:1.5.30\nOS minimal\n{first}\n{second}\n");
        scratch.write_agentfile(&dir, &agentfile);
        let output = scratch.ap(&dir, &["build"]);
        (output.status.code(), stderr(&output))
    };
    for (lines, name) in [
        (["PLUGIN ./dot", "MCP ./a_b_x"], "a_b_x"),
        (["PLUGIN ./dot", "PLUGIN ./low"], "a_b_x"),
        (["PLUGIN ./e", "MCP ./__x"], "__x"),
    ] {
        let error = format!("Agentfile:4: an MCP server named `{name}` comes from line 3 too\n");
        assert_eq!(build(lines), (Some(1), error), "{lines:?}");
    }
    for lines in [
        ["PLUGIN ./dash", "MCP ./a_b_x"],
        ["PLUGIN ./dot", "MCP ./a.b_x"],
    ] {
        let (code, message) = build(lines);
        assert_eq!(code, Some(0), "{lines:?}: {message}");
    }
}

// spec(PLUGIN): A plugin rendered for Antigravity, or read from Antigravity's manifest, whose name can't be the name of a folder, such as `..`, is an error that names it, because Antigravity keeps each plugin in a folder named after it.
#[test]
fn a_plugin_whose_name_cant_be_a_folder_s_fails_under_antigravity() {
    let scratch = Scratch::new("plugin-antigravity-name");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    claude_plugin(&dir.join("tools"), Some(".."));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    scratch.write_agentfile(
        &dir,
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(
        message.ends_with(
            "the plugin `..` has a name that can't be the name of a folder, which Antigravity \
             keeps each plugin in\n"
        ),
        "{message}"
    );
}
