use super::mcp::{NOTES_PLUGINS_MCP, OPENCODE_MCP, json_server, mcp_source};
use super::plugins::{
    agent_plugin, claude_plugin, file_text, plugin_files, rename_components, rich_plugin,
};
use super::skills::{skill, skill_names};
use super::*;

const OPENCODE_PLUGINS: &str = "/usr/local/lib/ap/plugins";
const OPENCODE_FILES: &str = "/home/agent/.config/opencode";

// spec(PLUGIN under OpenCode): OpenCode has no format for a plugin of the components that [PLUGIN](#plugin) names, so for OpenCode, each component is written where OpenCode reads that kind of file.
// spec(PLUGIN under OpenCode): Under OpenCode, a plugin keeps its other files in a directory of its own, and its MCP servers get its directory in the guest in place of `${CLAUDE_PLUGIN_ROOT}` and `${PLUGIN_ROOT}`, and a data directory of its own, `~/.local/share/ap/plugins/<plugin>`, in place of `${CLAUDE_PLUGIN_DATA}` and `${PLUGIN_DATA}`.
// spec(PLUGIN under OpenCode): `ap build` makes that directory, empty, in the image, as it does for `MCP`.
// spec(PLUGIN under OpenCode): Under OpenCode, every hook is a component with no equivalent, because OpenCode runs no hooks of this kind.
// spec(PLUGIN under OpenCode): Under OpenCode, a field that OpenCode can't take, such as a `model` with no provider, or the tools that a command allows, gets a build warning that names the component's file and the field, and is left out.
// spec(PLUGIN under OpenCode): Under OpenCode, `ap` keeps a command's `description` and `model`, and a subagent's `description`, `model`, `tools`, and `disallowedTools`.
// spec(PLUGIN under OpenCode): A `model` of `inherit` gets no warning, because OpenCode gives a command or a subagent with no `model` the conversation's.
// spec(PLUGIN under OpenCode): Each field of a skill's `SKILL.md` that Claude Code acts on and OpenCode ignores, such as the tools that it allows, gets a build warning.
// spec(PLUGIN under OpenCode): In either field, `mcp__*` and a tool of another plugin's MCP server get one too, and are left out, because `ap` can't tell which tools OpenCode has for them.
// spec(PLUGIN under OpenCode): OpenCode runs each shell command in a plugin's command, `!` and then text in backticks, without asking in any mode, so with `read`, `ask`, and `edit`, such a command gets a build warning.
// spec(PLUGIN under OpenCode): A tool in `tools` that OpenCode doesn't have gets a build warning, and is left out.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn a_plugin_s_components_go_where_opencode_reads_them() {
    let scratch = Scratch::new("plugin-to-opencode");
    let dir = scratch.project(
        "notes",
        "AGENT opencode:2.5.1\nOS minimal\nPLUGIN ./tools\nPLUGIN ./more\nMODE ask\nNETWORK +\n",
    );
    rich_plugin(&dir.join("tools"));
    agent_plugin(&dir.join("more"), "more");
    fs::remove_dir_all(dir.join("more/skills")).unwrap();
    let servers = r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json", "mcpServers": {
  "below": {"type": "stdio", "command": "./server.sh"},
  "kept": {"type": "stdio", "command": "cat", "args": ["${PLUGIN_ROOT}/a"], "cwd": "${PLUGIN_DATA}/cache/../index/"}
}}"#;
    fs::write(dir.join("more/mcp.json"), servers).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    let mut warnings: Vec<&str> = (message.lines())
        .map(|line| {
            line.strip_prefix("Agentfile:3: warning: ")
                .expect("another line")
        })
        .collect();
    warnings.sort_unstable();
    assert_eq!(
        warnings,
        [
            "OpenCode has no `sse` transport, so the MCP server `old` isn't registered",
            "OpenCode ignores `allowed-tools` in the plugin `tools`'s `skills/lint/SKILL.md`",
            "OpenCode ignores `disallowed-tools` in the plugin `tools`'s `skills/lint/SKILL.md`",
            "OpenCode ignores `model` in the plugin `tools`'s `skills/lint/SKILL.md`",
            "OpenCode never fires `Stop`, so `ap` leaves out the plugin `tools`'s hooks on it",
            "OpenCode runs the shell commands in the plugin `tools`'s command `hello` without asking, whatever `MODE` says",
            "`ap` leaves out `KillShell` from `tools` in the plugin `tools`'s `agents/review.md`, because OpenCode has no such tool",
            "`ap` leaves out `allowed-tools` in the plugin `tools`'s `commands/hello.md`, because `ap` writes no such field for OpenCode",
            "`ap` leaves out `argumentHint` in the plugin `tools`'s `.claude-plugin/plugin.json`, because `ap` writes no such field for OpenCode",
            "`ap` leaves out `color` in the plugin `tools`'s `agents/review.md`, because `ap` writes no such field for OpenCode",
            "`ap` leaves out `mcp__*` from `tools` in the plugin `tools`'s `agents/review.md`, because `ap` can't tell which tools OpenCode has for it",
            "`ap` leaves out `mcp__plugin_other_notes__add` from `disallowedTools` in the plugin `tools`'s `agents/review.md`, because `ap` can't tell which tools OpenCode has for it",
            "`ap` leaves out `model` in the plugin `tools`'s `commands/hello.md`, because it names no provider, as OpenCode's `<provider>/<model>` does",
            "`ap` leaves out the plugin `tools`'s output styles in `output-styles`, because `ap` renders none for OpenCode",
        ],
        "{message}"
    );
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(1));
    assert_eq!(stderr(&strict), message.replace(": warning: ", ": "));

    let label = "PLUGIN ./tools";
    let found = plugin_files(&scratch, "notes", label, OPENCODE_FILES);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            "agents/tools/deep:look.md",
            "agents/tools/reviewer.md",
            "commands/tools/about.md",
            "commands/tools/hello.md",
            "skills/tools/lint/SKILL.md",
        ]
    );
    for (path, expected) in [
        (
            "agents/tools/deep:look.md",
            "---\ndescription: \"Looks.\"\nmode: subagent\nmodel: \"openai/gpt-6#high\"\n---\nLook.\n",
        ),
        (
            "agents/tools/reviewer.md",
            "---\ndescription: \"Reviews.\"\nmode: subagent\n---\nReview it.\n",
        ),
        (
            "commands/tools/about.md",
            "---\ndescription: \"Says what it is.\"\nmodel: \"anthropic/claude-haiku-5-5\"\n---\nSay what `tools` does.",
        ),
        (
            "commands/tools/hello.md",
            "---\ndescription: \"Says hello.\"\n---\nSay hello to $ARGUMENTS on !`date`.\n",
        ),
    ] {
        assert_eq!(file_text(&found, path), expected, "{path}");
    }
    let root = format!("{OPENCODE_PLUGINS}/tools");
    let kept = plugin_files(&scratch, "notes", label, &root);
    assert_eq!(
        kept["server.sh"],
        common::erofs::Entry::File(0o755, b"#!/bin/sh\nexec cat\n".to_vec())
    );

    let data = "/home/agent/.local/share/ap/plugins/tools";
    let file = configured(&scratch, "notes", OPENCODE_MCP).expect("no configuration");
    let server = |name: &str| {
        let server = json_server(&file, &["mcp", "servers"], name);
        extensions::json::text(&server, extensions::json::Layout::Compact)
    };
    assert_eq!(
        server("notes"),
        format!(
            r#"{{"type":"local","command":["{root}/server.sh","{data}/notes","${{WHERE:-here}}"],"environment":{{"ROOT":"{root}"}},"codemode":false}}"#
        )
    );
    let more =
        [OPENCODE_PLUGINS, "/home/agent/.local/share/ap/plugins"].map(|it| format!("{it}/more"));
    let [more, more_data] = &more;
    assert_eq!(
        server("below"),
        format!(
            r#"{{"type":"local","command":["{more}/server.sh"],"cwd":"{more}","codemode":false}}"#
        )
    );
    assert_eq!(
        server("kept"),
        format!(
            r#"{{"type":"local","command":["cat","{more}/a"],"cwd":"{more_data}/index","codemode":false}}"#
        )
    );
    assert!(server("docs").contains("https://mcp.example.com/mcp"));
    assert!(!file.contains("\"old\""), "{file}");
    let image = layer_image(&scratch, "notes", "harness configuration");
    let (found, owners) = common::erofs::read_image(&image);
    let made: Vec<&String> = (found.keys())
        .filter(|path| path.starts_with("/home/agent/.local/share/ap/plugins/"))
        .collect();
    assert_eq!(made, [more_data, &format!("{more_data}/index"), data]);
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    assert!(made.iter().all(|path| owners[*path] == agent), "{owners:?}");

    // With these, OpenCode asks before no shell command at all.
    for mode in ["auto", "full"] {
        let agentfile = format!("AGENT opencode:2.5.1\nOS minimal\nPLUGIN ./tools\nMODE {mode}\n");
        scratch.write_agentfile(&dir, &agentfile);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(!stderr(&output).contains("whatever `MODE` says"), "{mode}");
    }
}

// spec(PLUGIN under OpenCode): Under `AGENT opencode`, a plugin's skill can't share its name with another skill, because OpenCode shows a skill by its name alone.
// spec(PLUGIN under OpenCode): A command shows as `/<plugin>/<name>`, and a subagent as `<plugin>/<name>`, so each may share its name with one from another plugin.
// spec(PLUGIN under OpenCode): Under `AGENT opencode`, a `SKILL` with the name of a plugin that has skills is an error, because its folder would hide that plugin's skills from OpenCode.
// spec(PLUGIN under OpenCode): Under `AGENT opencode`, a plugin's MCP server sharing its name with one from another plugin or from `MCP` is an error, because OpenCode shows it by its name alone.
#[test]
fn opencode_shows_a_plugin_s_skill_and_server_by_their_names_alone() {
    let scratch = Scratch::new("plugin-names-opencode");
    let dir = scratch.project(
        "notes",
        "AGENT opencode:2.5.1\nOS minimal\n\
         PLUGIN ./tools\n\
         PLUGIN ./tidy\n",
    );
    for name in ["tools", "tidy"] {
        claude_plugin(&dir.join(name), Some(name));
        fs::create_dir_all(dir.join(name).join("agents")).unwrap();
        fs::write(dir.join(name).join("agents/look.md"), "Look.\n").unwrap();
    }
    // The two still have a command and a subagent of one name.
    rename_components(&dir.join("tidy"));
    fs::rename(
        dir.join("tidy/commands/bye.md"),
        dir.join("tidy/commands/hello.md"),
    )
    .unwrap();
    scratch.build(&dir, &[]);

    scratch.write_agentfile(
        &dir,
        "AGENT opencode:2.5.1\nOS minimal\n\
         MCP ./servers\n\
         SKILL ./skills/tidy\n\
         SKILL ./lint\n\
         PLUGIN ./tools\n\
         PLUGIN ./more\n\
         PLUGIN ./tidy\n\
         PLUGIN ./empty\n\
         SKILL ./skills/empty\n",
    );
    mcp_source(&dir.join("servers"), "mcp.json", NOTES_PLUGINS_MCP);
    for source in ["lint", "skills/tidy", "skills/empty"] {
        skill(&dir.join(source));
    }
    claude_plugin(&dir.join("more"), Some("more"));
    fs::remove_dir_all(dir.join("more/skills")).unwrap();
    // It has no skills for the skill `empty` to hide.
    fs::create_dir_all(dir.join("empty/commands")).unwrap();
    fs::write(dir.join("empty/commands/hello.md"), "Hello.\n").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(
        message.lines().collect::<Vec<_>>(),
        [
            "Agentfile:4: the skill `tidy` has the name of the plugin on line 8, so OpenCode would find none of that plugin's skills",
            "Agentfile:6: a skill named `lint` comes from line 5 too",
            "Agentfile:6: an MCP server named `notes` comes from line 3 too",
            "Agentfile:7: an MCP server named `notes` comes from line 3 too",
        ]
    );
}

// spec(PLUGIN under OpenCode): Under `AGENT opencode`, a plugin's MCP server named `ap` fails the build in every tier, and the error names the server, its plugin, and its line, because `ap`'s own server has that name.
#[test]
fn a_plugin_s_mcp_server_named_ap_fails_under_opencode() {
    for (tier, os) in TIERS {
        let scratch = Scratch::new(&format!("plugin-server-ap-opencode-{tier}"));
        let agentfile = format!("AGENT opencode:2.5.1\n{os}\nPLUGIN ./tools\n");
        let dir = scratch.project("notes", &agentfile);
        agent_plugin(&dir.join("tools"), "tools");
        let file = dir.join("tools/mcp.json");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("\"notes\"", "\"ap\"")).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{os}");
        let message = stderr(&output);
        let error = "Agentfile:3: the MCP server `ap` in the plugin `tools` has the name of \
                     `ap`'s own MCP server";
        assert!(message.starts_with(error), "{os}: {message}");
        assert_eq!(message.lines().count(), 1, "{os}: {message}");
    }
}

// spec(Build): Anything it cannot translate is a build warning.
// spec(PLUGIN under OpenCode): Under `AGENT opencode`, a plugin's skill named `venv` produces a build warning that names it and its plugin, because OpenCode never looks in a folder with that name, and is still installed.
// spec(PLUGIN under OpenCode): Its fields get no warning, because OpenCode reads none of them.
#[test]
fn a_plugin_s_opencode_skill_named_venv_is_a_warning() {
    let scratch = Scratch::new("plugin-skill-venv");
    let lines = "OS minimal\nPLUGIN ./tools\n";
    let dir = scratch.project("notes", &format!("AGENT opencode:2.5.1\n{lines}"));
    claude_plugin(&dir.join("tools"), Some("tools"));
    skill(&dir.join("tools/skills/venv"));
    let warned = "OpenCode never looks in a folder named `venv`, so it skips the skill `venv` \
                  of the plugin `tools`\n";
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), format!("Agentfile:3: {warned}"));

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), format!("Agentfile:3: warning: {warned}"));
    let image = layer_image(&scratch, "notes", "PLUGIN ./tools");
    assert_eq!(
        skill_names(&image, &format!("{OPENCODE_FILES}/skills/tools")),
        ["lint", "venv"]
    );

    // OpenCode reads none of its fields, so nothing checks them.
    fs::write(
        dir.join("tools/skills/venv/SKILL.md"),
        "---\nname: venv\ndescription: Does venv.\nallowed-tools: mcp__ghost__act\n---\nGo.\n",
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), format!("Agentfile:3: warning: {warned}"));

    // Claude Code looks in it, and keeps no name from a plugin's skills.
    skill(&dir.join("tools/skills/venv"));
    skill(&dir.join("tools/skills/synced"));
    scratch.write_agentfile(&dir, &format!("AGENT claude\n{lines}"));
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
}

// spec(PLUGIN under OpenCode): A plugin whose folder OpenCode wouldn't read, such as one named `.tools` or `node_modules`, is an error that names it.
// spec(PLUGIN under OpenCode): A command or a subagent whose name can't be a file's, such as one with a `/`, gets a build warning that names it, and is left out.
#[test]
fn a_name_that_opencode_can_t_have_in_a_path_is_never_one() {
    let scratch = Scratch::new("plugin-paths-opencode");
    let dir = scratch.project(
        "notes",
        "AGENT opencode:2.5.1\nOS minimal\nPLUGIN ./tools\n",
    );
    let tools = dir.join("tools");
    for name in [".tools", "node_modules", "venv"] {
        claude_plugin(&tools, Some(name));
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{name}");
        let message = stderr(&output);
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        assert!(
            message.contains(&format!("the plugin `{name}`")),
            "{message}"
        );
    }

    let manifest = r#"{"name": "tools", "commands": {"../../up": {"content": "Up."}, "on": {"content": "On."}}}"#;
    fs::write(tools.join(".claude-plugin/plugin.json"), manifest).unwrap();
    fs::create_dir_all(tools.join("agents")).unwrap();
    fs::write(tools.join("agents/a.md"), "---\nname: a/../b\n---\nGo.\n").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    assert_eq!(
        message.lines().collect::<Vec<_>>(),
        [
            "Agentfile:3: warning: OpenCode names a command after its file, and the plugin `tools` has one named `../../up`, so `ap` leaves out its command `../../up`",
            "Agentfile:3: warning: OpenCode names a subagent after its file, and the plugin `tools` has one named `a/../b`, so `ap` leaves out its subagent `a/../b`",
        ]
    );
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", OPENCODE_FILES);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        ["commands/tools/on.md", "skills/tools/lint/SKILL.md"]
    );
}
