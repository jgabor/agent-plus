use super::*;

// spec(PLUGIN): A tool that a skill, a command, or a subagent allows, in a plugin or from [`SKILL`](#skill), written in the harness's form for a tool of an MCP server, gets a build warning when it names a server that no `MCP` line and no plugin registers, and that isn't `ap`'s own.
// spec(PLUGIN): The warning names the component's file, the tool, and the server.
#[test]
fn allowed_mcp_tools_warn_on_unregistered_servers_across_skills_commands_and_subagents() {
    let scratch = Scratch::new("mcp-tool-unregistered");
    let dir = scratch.project(
        "agent",
        "AGENT claude:2.1.323\n\
         OS minimal\n\
         NETWORK +\n\
         MCP known https://mcp.example.com/mcp\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    );
    fs::create_dir_all(dir.join("skills/deploy")).unwrap();
    fs::write(
        dir.join("skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploys.\nallowed-tools: Read mcp__known__ok mcp__plugin_tools_jot__note mcp__github__create_issue(repo:*) mcp__*\n---\nDeploy.\n",
    )
    .unwrap();

    let plug = dir.join("tools");
    for sub in [".claude-plugin", "skills/assist", "commands", "agents"] {
        fs::create_dir_all(plug.join(sub)).unwrap();
    }
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\"}\n",
    )
    .unwrap();
    fs::write(
        plug.join(".mcp.json"),
        "{\"mcpServers\": {\"jot\": {\"command\": \"cat\"}}}\n",
    )
    .unwrap();
    fs::write(
        plug.join("skills/assist/SKILL.md"),
        "---\nname: assist\ndescription: Assists.\nallowed-tools: mcp__missing_skill__run mcp__plugin_tools_jot__note\n---\nAssist.\n",
    )
    .unwrap();
    fs::write(
        plug.join("commands/ship.md"),
        "---\ndescription: Ships.\nallowed-tools: mcp__missing_cmd__go, mcp__known__ok\n---\nShip.\n",
    )
    .unwrap();
    fs::write(
        plug.join("agents/reviewer.md"),
        "---\nname: reviewer\ndescription: Reviews.\ntools: Read, mcp__missing_agent__check, mcp__plugin_tools_jot__note\n---\nReview.\n",
    )
    .unwrap();

    // Warnings do not fail `ap build` without `--strict`.
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let msg = stderr(&output);
    let lines: Vec<&str> = msg.lines().collect();
    assert_eq!(lines.len(), 4, "{msg}");
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:5: warning: ")
            && l.contains("./skills/deploy/SKILL.md")
            && l.contains("mcp__github__create_issue(repo:*)")
            && l.contains("github")),
        "{msg}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:6: warning: ")
            && l.contains("skills/assist/SKILL.md")
            && l.contains("mcp__missing_skill__run")
            && l.contains("missing_skill")),
        "{msg}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:6: warning: ")
            && l.contains("commands/ship.md")
            && l.contains("mcp__missing_cmd__go")
            && l.contains("missing_cmd")),
        "{msg}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:6: warning: ")
            && l.contains("agents/reviewer.md")
            && l.contains("mcp__missing_agent__check")
            && l.contains("missing_agent")),
        "{msg}"
    );

    // `--strict` turns those warnings into an error.
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(1), "{}", stderr(&strict));

    // Clean tree when every named server is registered produces no warnings.
    fs::write(
        dir.join("Agentfile"),
        "AGENT claude:2.1.323\n\
         OS minimal\n\
         NETWORK +\n\
         MCP known https://mcp.example.com/mcp\n\
         MCP github https://github.example.com/mcp\n\
         MCP missing_skill https://s.example.com/mcp\n\
         MCP missing_cmd https://c.example.com/mcp\n\
         MCP missing_agent https://a.example.com/mcp\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    )
    .unwrap();
    let clean = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(clean.status.code(), Some(0), "{}", stderr(&clean));
    assert!(stderr(&clean).is_empty(), "{}", stderr(&clean));
}

// spec(PLUGIN): A tool of `ap`'s own server that such a component allows gets a build warning that names the component's file and the tool when the server doesn't offer it to this agent.
// spec(PLUGIN): That is a tool for calling agents when `POLICY` allows no agent, a computer-use tool outside the `desktop` tier, or a tool that the server doesn't have (see [Agents calling agents](#agents-calling-agents)).
#[test]
fn allowed_ap_mcp_tools_warn_when_not_offered_across_policy_and_desktop_tiers() {
    let scratch = Scratch::new("mcp-tool-ap-offered");
    common::seed_os_layers(&scratch.store());
    let dir = scratch.project(
        "agent",
        "AGENT claude:2.1.323\n\
         OS minimal\n\
         NETWORK -\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    );
    fs::create_dir_all(dir.join("skills/ops")).unwrap();
    fs::write(
        dir.join("skills/ops/SKILL.md"),
        "---\nname: ops\ndescription: Ops.\nallowed-tools: mcp__ap__list_agents mcp__ap__screenshot mcp__ap__no_such_tool\n---\nOps.\n",
    )
    .unwrap();
    let plug = dir.join("tools");
    for sub in [".claude-plugin", "commands", "agents"] {
        fs::create_dir_all(plug.join(sub)).unwrap();
    }
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\"}\n",
    )
    .unwrap();
    fs::write(
        plug.join("commands/snap.md"),
        "---\ndescription: Snaps.\nallowed-tools: mcp__ap__batch\n---\nSnap.\n",
    )
    .unwrap();
    fs::write(
        plug.join("agents/coord.md"),
        "---\nname: coord\ndescription: Coordinates.\ntools: mcp__ap__start_agent\n---\nCoordinate.\n",
    )
    .unwrap();

    // 1. `OS minimal`, no `POLICY`: agent tools, computer-use tools, and unknown tool all warn.
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert_eq!(msg.lines().count(), 5, "{msg}");
    for (line, file, tool) in [
        (4, "./skills/ops/SKILL.md", "mcp__ap__list_agents"),
        (4, "./skills/ops/SKILL.md", "mcp__ap__screenshot"),
        (4, "./skills/ops/SKILL.md", "mcp__ap__no_such_tool"),
        (5, "commands/snap.md", "mcp__ap__batch"),
        (5, "agents/coord.md", "mcp__ap__start_agent"),
    ] {
        assert!(
            msg.lines()
                .any(|l| l.starts_with(&format!("Agentfile:{line}: warning: "))
                    && l.contains(file)
                    && l.contains(tool)),
            "missing ({line}, {file}, {tool}) in:\n{msg}"
        );
    }

    // 2. With `POLICY +helper` on `OS minimal`: agent tools pass; computer-use and unknown warn.
    fs::write(
        dir.join("Agentfile"),
        "AGENT claude:2.1.323\n\
         OS minimal\n\
         NETWORK -\n\
         POLICY +helper\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    )
    .unwrap();
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert_eq!(msg.lines().count(), 3, "{msg}");
    assert!(!msg.contains("mcp__ap__list_agents"), "{msg}");
    assert!(!msg.contains("mcp__ap__start_agent"), "{msg}");
    assert!(msg.contains("mcp__ap__screenshot"), "{msg}");
    assert!(msg.contains("mcp__ap__batch"), "{msg}");
    assert!(msg.contains("mcp__ap__no_such_tool"), "{msg}");

    // 3. With `OS desktop` and `POLICY -`: computer-use tools pass; agent tools and unknown warn.
    // The last rebuild freed the OS layers that no agent uses.
    common::seed_os_layers(&scratch.store());
    fs::write(
        dir.join("Agentfile"),
        "AGENT claude:2.1.323\n\
         OS desktop\n\
         NETWORK -\n\
         POLICY -\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    )
    .unwrap();
    common::pin_harness(&scratch.home, &dir);
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert_eq!(msg.lines().count(), 3, "{msg}");
    assert!(!msg.contains("mcp__ap__screenshot"), "{msg}");
    assert!(!msg.contains("mcp__ap__batch"), "{msg}");
    assert!(msg.contains("mcp__ap__list_agents"), "{msg}");
    assert!(msg.contains("mcp__ap__start_agent"), "{msg}");
    assert!(msg.contains("mcp__ap__no_such_tool"), "{msg}");

    // 4. With `OS desktop` and `POLICY +helper`: only the unknown tool warns.
    fs::write(
        dir.join("Agentfile"),
        "AGENT claude:2.1.323\n\
         OS desktop\n\
         NETWORK -\n\
         POLICY +helper\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    )
    .unwrap();
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert_eq!(msg.lines().count(), 1, "{msg}");
    assert!(msg.contains("mcp__ap__no_such_tool"), "{msg}");
}

// spec(PLUGIN): A skill, a command, or a subagent that the harness doesn't take gets no other build warning, and neither does an MCP server that it doesn't register.
#[test]
fn skipped_components_such_as_commands_under_codex_get_no_mcp_tool_warnings() {
    let scratch = Scratch::new("mcp-tool-skipped");
    let dir = scratch.project(
        "agent",
        "AGENT codex:0.171.0\n\
         OS minimal\n\
         NETWORK -\n\
         PLUGIN ./tools\n",
    );
    let plug = dir.join("tools");
    for sub in [".claude-plugin", "skills/deploy", "commands", "agents"] {
        fs::create_dir_all(plug.join(sub)).unwrap();
    }
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\"}\n",
    )
    .unwrap();
    fs::write(
        plug.join("skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploys.\nallowed-tools: mcp__missing_skill__act\n---\nDeploy.\n",
    )
    .unwrap();
    fs::write(
        plug.join("commands/ship.md"),
        "---\ndescription: Ships.\nallowed-tools: mcp__missing_cmd__act mcp__ap__list_agents\n---\nShip.\n",
    )
    .unwrap();
    fs::write(
        plug.join("agents/reviewer.md"),
        "---\nname: reviewer\ndescription: Reviews.\ntools: mcp__missing_agent__act, mcp__ap__screenshot\n---\nReview.\n",
    )
    .unwrap();

    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    // The skill IS taken by Codex, so it warns.
    assert!(msg.contains("mcp__missing_skill__act"), "{msg}");
    // The command and subagent are NOT taken by Codex: they get only their
    // no-equivalent warnings, and NO MCP tool warnings.
    assert!(msg.contains("Codex has no commands"), "{msg}");
    assert!(msg.contains("Codex loads no subagents"), "{msg}");
    assert!(!msg.contains("mcp__missing_cmd__act"), "{msg}");
    assert!(!msg.contains("mcp__missing_agent__act"), "{msg}");
    assert!(!msg.contains("mcp__ap__list_agents"), "{msg}");
    assert!(!msg.contains("mcp__ap__screenshot"), "{msg}");
}

#[test]
fn allowed_mcp_tools_follow_each_harness_form_and_escape_names() {
    // 1. Antigravity: `mcp_<server>_<tool>`, `mcp_<plugin>_<server>_<tool>`,
    //    `mcp_ap_<tool>`, ignoring Claude Code's `mcp__...` and skipped commands.
    let scratch = Scratch::new("mcp-tool-antigravity");
    let dir = scratch.project(
        "agy",
        "AGENT antigravity:1.5.30\n\
         OS minimal\n\
         NETWORK +\n\
         MCP my-notes https://notes.example.com/mcp\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    );
    fs::create_dir_all(dir.join("skills/ops")).unwrap();
    fs::write(
        dir.join("skills/ops/SKILL.md"),
        "---\nname: ops\ndescription: Ops.\nallowed-tools: read_file mcp_my-notes_note mcp_my_tools_jot_note mcp_github_create_issue mcp_ap_list_agents mcp__claude_only__act\n---\nOps.\n",
    )
    .unwrap();
    let plug = dir.join("tools");
    for sub in [".claude-plugin", "commands", "agents"] {
        fs::create_dir_all(plug.join(sub)).unwrap();
    }
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        "{\"name\": \"my.tools\"}\n",
    )
    .unwrap();
    fs::write(
        plug.join(".mcp.json"),
        "{\"mcpServers\": {\"jot\": {\"command\": \"cat\"}}}\n",
    )
    .unwrap();
    fs::write(
        plug.join("commands/skip.md"),
        "---\ndescription: Skipped.\nallowed-tools: mcp_skipped_cmd_act\n---\nSkip.\n",
    )
    .unwrap();
    fs::write(
        plug.join("agents/looker.md"),
        "---\nname: looker\ndescription: Looks.\ntools: Read, mcp_ap_screenshot\n---\nLook.\n",
    )
    .unwrap();
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert!(
        msg.contains("mcp_github_create_issue") && msg.contains("github"),
        "{msg}"
    );
    assert!(msg.contains("mcp_ap_list_agents"), "{msg}");
    assert!(msg.contains("mcp_ap_screenshot"), "{msg}");
    assert!(!msg.contains("mcp_my-notes_note"), "{msg}");
    assert!(!msg.contains("mcp_my_tools_jot_note"), "{msg}");
    assert!(!msg.contains("mcp__claude_only__act"), "{msg}");
    assert!(!msg.contains("mcp_skipped_cmd_act"), "{msg}");

    // 2. OpenCode: `<server>_<tool>`, `ap_<tool>`, ignoring built-in tools
    //    with `_` (like `read_file` and `opencode_list_mcp_resources`) and
    //    checking translated `mcp__...` in plugin subagents.
    let scratch = Scratch::new("mcp-tool-opencode");
    let dir = scratch.project(
        "oc",
        "AGENT opencode:2.5.1\n\
         OS minimal\n\
         NETWORK +\n\
         MCP notes https://notes.example.com/mcp\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    );
    fs::create_dir_all(dir.join("skills/ops")).unwrap();
    fs::write(
        dir.join("skills/ops/SKILL.md"),
        "---\nname: ops\ndescription: Ops.\nallowed-tools: read_file opencode_list_mcp_resources opencode_worktree_create opencode_session_move notes_note jot_note github_create_issue ap_list_agents\n---\nOps.\n",
    )
    .unwrap();
    let plug = dir.join("tools");
    for sub in [".claude-plugin", "agents"] {
        fs::create_dir_all(plug.join(sub)).unwrap();
    }
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\"}\n",
    )
    .unwrap();
    fs::write(
        plug.join(".mcp.json"),
        "{\"mcpServers\": {\"jot\": {\"command\": \"cat\"}}}\n",
    )
    .unwrap();
    fs::write(
        plug.join("agents/helper.md"),
        "---\nname: helper\ndescription: Helps.\ntools: Read, mcp__plugin_tools_jot__note, mcp__ghost__act, mcp__ap__screenshot\n---\nHelp.\n",
    )
    .unwrap();
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert!(
        msg.contains("github_create_issue") && msg.contains("github"),
        "{msg}"
    );
    assert!(msg.contains("ap_list_agents"), "{msg}");
    assert!(
        msg.contains("mcp__ghost__act") && msg.contains("ghost"),
        "{msg}"
    );
    assert!(msg.contains("mcp__ap__screenshot"), "{msg}");
    assert!(!msg.contains("read_file"), "{msg}");
    assert!(!msg.contains("opencode_list_mcp_resources"), "{msg}");
    assert!(!msg.contains("opencode_worktree_create"), "{msg}");
    assert!(!msg.contains("opencode_session_move"), "{msg}");
    assert!(!msg.contains("notes_note"), "{msg}");
    assert!(!msg.contains("jot_note"), "{msg}");
    assert!(!msg.contains("mcp__plugin_tools_jot__note"), "{msg}");

    // 3. Claude Code: inline manifest command `allowedTools`, unloaded `synced`
    //    skill gets no MCP tool warning, and bidi overrides / control chars in
    //    extension-chosen names are escaped as approval prompts escape them.
    let scratch = Scratch::new("mcp-tool-escape-and-inline");
    let dir = scratch.project(
        "cl",
        "AGENT claude:2.1.323\n\
         OS minimal\n\
         NETWORK +\n\
         POLICY +helper\n\
         MCP known https://known.example.com/mcp\n\
         SKILL ./skills\n\
         PLUGIN ./tools\n",
    );
    fs::create_dir_all(dir.join("skills/synced")).unwrap();
    fs::write(
        dir.join("skills/synced/SKILL.md"),
        "---\nname: synced\ndescription: Skipped by Claude.\nallowed-tools: mcp__ignored_synced__act\n---\nSynced.\n",
    )
    .unwrap();
    fs::create_dir_all(dir.join("skills/bidi")).unwrap();
    fs::write(
        dir.join("skills/bidi/SKILL.md"),
        "---\nname: bidi\ndescription: Tests escaping.\nallowed-tools: \"mcp__ap* mcp__evil\\u202esrv__act\"\n---\nBidi.\n",
    )
    .unwrap();
    let plug = dir.join("tools");
    fs::create_dir_all(plug.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plug.join("commands")).unwrap();
    fs::write(
        plug.join("commands/unrestricted.md"),
        "---\ndescription: Unrestricted by manifest.\nallowed-tools: mcp__overridden__act\n---\nGo.\n",
    )
    .unwrap();
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\", \"commands\": {\
            \"inline\": {\"content\": \"Run it.\", \"allowedTools\": [\"mcp__known__ok, mcp__inline_srv__go\"]},\
            \"unrestricted\": {\"source\": \"./commands/unrestricted.md\", \"allowedTools\": [\"*\"]}\
        }}\n",
    )
    .unwrap();
    let out = scratch.ap(&dir, &["build"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let msg = stderr(&out);
    assert!(!msg.contains("mcp__ignored_synced__act"), "{msg}");
    assert!(!msg.contains("mcp__ap*"), "{msg}");
    assert!(!msg.contains("mcp__known__ok"), "{msg}");
    assert!(!msg.contains("mcp__overridden__act"), "{msg}");
    assert!(!msg.contains('\u{202e}'), "{msg}");
    assert!(msg.contains("\\u{202e}"), "{msg}");
    assert!(
        msg.contains(".claude-plugin/plugin.json")
            && msg.contains("mcp__inline_srv__go")
            && msg.contains("inline_srv"),
        "{msg}"
    );
}
