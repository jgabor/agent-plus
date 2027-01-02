use super::antigravity_plugins::{ANTIGRAVITY_PLUGINS, antigravity_plugin};
use super::hooks::plugin_hooks;
use super::mcp::{
    CLAUDE_MCP, CODEX_MCP, NOTES_MCP, NOTES_PLUGINS_MCP, OPENCODE_MCP, json_server, mcp_source,
};
use super::remote_plugins::listing;
use super::skills::skill;
use super::*;

const CLAUDE_PLUGINS: &str = "/etc/ap/plugins";

/// Where Claude Code's adapter puts the plugin named `name`, the `number`th
/// that its `PLUGIN` line installs, counted from 1.
pub(super) fn claude_at(number: usize, name: &str) -> String {
    let id = &store::sha256(name.as_bytes())[..16];
    format!("{CLAUDE_PLUGINS}/{number}-{id}")
}
pub(super) const CODEX_PLUGINS: &str = "/home/agent/.codex/plugins/cache/ap";

/// Writes a Claude Code plugin at `dir`: its manifest, named `name`, unless
/// `name` is `None`, the skill `lint`, the command `hello`, and the MCP
/// server `notes` in `.mcp.json`, whose command is the script beside it.
pub(super) fn claude_plugin(dir: &Path, name: Option<&str>) {
    fs::create_dir_all(dir.join("skills/lint")).unwrap();
    fs::create_dir_all(dir.join("commands")).unwrap();
    if let Some(name) = name {
        fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
        fs::write(
            dir.join(".claude-plugin/plugin.json"),
            format!("{{\"name\": \"{name}\"}}\n"),
        )
        .unwrap();
    }
    fs::write(
        dir.join("skills/lint/SKILL.md"),
        "---\nname: lint\ndescription: Lints the code.\n---\n\nRun the linter.\n",
    )
    .unwrap();
    fs::write(
        dir.join("commands/hello.md"),
        "---\ndescription: Says hello.\n---\n\nSay hello.\n",
    )
    .unwrap();
    fs::write(
        dir.join(".mcp.json"),
        "{\"mcpServers\": {\"notes\": {\"command\": \"${CLAUDE_PLUGIN_ROOT}/server.sh\"}}}\n",
    )
    .unwrap();
    plugin_script(dir);
}

/// Writes an Agent Plugins 1.0 plugin named `name` at `dir`: its root
/// `plugin.json`, the skill `lint`, and the MCP server `notes` in
/// `mcp.json`, whose command is the script beside it.
pub(super) fn agent_plugin(dir: &Path, name: &str) {
    fs::create_dir_all(dir.join("skills/lint")).unwrap();
    fs::write(
        dir.join("plugin.json"),
        format!(
            "{{\"$schema\": \"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json\", \
             \"name\": \"{name}\"}}\n"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("skills/lint/SKILL.md"),
        "---\nname: lint\ndescription: Lints the code.\n---\n\nRun the linter.\n",
    )
    .unwrap();
    fs::write(
        dir.join("mcp.json"),
        "{\"$schema\": \"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json\", \
         \"mcpServers\": {\"notes\": {\"type\": \"stdio\", \"command\": \"./server.sh\"}}}\n",
    )
    .unwrap();
    plugin_script(dir);
}

/// Writes the script a plugin's server runs, executable, and gives the
/// plugin's files modes that don't depend on the umask.
pub(super) fn plugin_script(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(dir.join("server.sh"), "#!/bin/sh\nexec cat\n").unwrap();
    fs::set_permissions(dir.join("server.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let files = [
        "skills/lint/SKILL.md",
        ".claude-plugin/plugin.json",
        "plugin.json",
        "commands/hello.md",
        ".mcp.json",
        "mcp.json",
    ];
    for file in files
        .map(|file| dir.join(file))
        .iter()
        .filter(|path| path.exists())
    {
        fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
    }
}

/// The files a `PLUGIN` layer puts in the plugin directory `dir`, each with
/// what it holds.
pub(super) fn plugin_files(
    scratch: &Scratch,
    name: &str,
    label: &str,
    dir: &str,
) -> BTreeMap<String, common::erofs::Entry> {
    let image = layer_image(scratch, name, label);
    (under(&image, &format!("{dir}/")).into_iter())
        .filter(|(_, entry)| !matches!(entry, common::erofs::Entry::Dir(_)))
        .collect()
}

// spec(Build): Layers are independent, so a change rebuilds only the layers made from what changed, such as the configuration layer for a new `SYSTEM`, or that layer and the plugin's own for a new `PLUGIN` under Codex.
#[test]
fn a_plugin_layer_stays_a_hit_when_the_lines_around_it_change() {
    let scratch = Scratch::new("plugin-around");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nPLUGIN ./one\nPLUGIN ./two\n",
    );
    claude_plugin(&dir.join("one"), Some("one"));
    claude_plugin(&dir.join("two"), Some("two"));
    rename_components(&dir.join("two"));
    scratch.build(&dir, &[]);

    // The first line goes, and then comes back below the second. A run points
    // Claude Code at the plugins in the order of the lines.
    for names in [&["two"][..], &["two", "one"]] {
        let lines: String = names
            .iter()
            .map(|name| format!("PLUGIN ./{name}\n"))
            .collect();
        scratch.write_agentfile(&dir, &format!("AGENT claude\nOS minimal\n{lines}"));
        let built = layer_lines(&scratch.build(&dir, &[]));
        let two = ("hit".to_string(), "PLUGIN ./two".to_string());
        assert!(built.contains(&two), "{lines}: {built:?}");
        let layers = scratch.agent("notes").layers;
        let claude = agentfile::Harness::Claude;
        let found = ap::adapter::plugin_dirs(claude, &scratch.store(), &layers).unwrap();
        let expected: Vec<String> = names.iter().map(|name| claude_at(1, name)).collect();
        assert_eq!(found, expected, "{lines}");
    }
}

/// What the file at `path` in `found` holds, as text.
pub(super) fn file_text(found: &BTreeMap<String, common::erofs::Entry>, path: &str) -> String {
    match &found[path] {
        common::erofs::Entry::File(_, bytes) => String::from_utf8(bytes.clone()).unwrap(),
        entry => panic!("{path} is {entry:?}"),
    }
}

// spec(PLUGIN): `PLUGIN` installs a harness plugin.
// spec(PLUGIN): Without names, `<source>` must be a plugin.
// spec(PLUGIN): `ap` renders a plugin's skills, commands, subagents, hooks, and MCP servers for the harness version in the lockfile, as a plugin in the harness's own format.
// spec(PLUGIN under Claude Code): A plugin rendered for Claude Code gets `.claude-plugin/plugin.json`.
// spec(PLUGIN under Codex): A plugin rendered for Codex gets a root `plugin.json` in the Agent Plugins 1.0 format, unless the plugin has a hook on an event Codex fires, or an MCP server that names a variable by a key, as [PLUGIN across harnesses](#plugin-across-harnesses) says.
#[test]
fn a_local_plugin_in_the_harness_s_own_format_is_installed_as_it_is() {
    let scratch = Scratch::new("plugin-own");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    claude_plugin(&dir.join("tools"), Some("tools"));
    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), "PLUGIN ./tools".to_string())),
        "{out}"
    );
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &claude_at(1, "tools"));
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "commands/hello.md",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    assert_eq!(
        found[".claude-plugin/plugin.json"],
        common::erofs::Entry::File(0o644, b"{\"name\": \"tools\"}\n".to_vec())
    );
    assert_eq!(
        found["server.sh"],
        common::erofs::Entry::File(0o755, b"#!/bin/sh\nexec cat\n".to_vec())
    );
    // Claude Code is pointed at it on its command line, so its
    // configuration names no plugin.
    assert_eq!(configured(&scratch, "notes", CLAUDE_MCP), None);

    let scratch = Scratch::new("plugin-own-codex");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    agent_plugin(&dir.join("tools"), "tools");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            "mcp.json",
            "plugin.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no configuration");
    assert_eq!(file, "[plugins.\"tools@ap\"]\nenabled = true\n");
}

// spec(PLUGIN): Without names, a source with no plugin manifest and no marketplace manifest is read as a Claude Code plugin, from Claude Code's default locations, and is named after its directory.
// spec(PLUGIN under Claude Code): A plugin rendered for Claude Code gets `.claude-plugin/plugin.json`.
#[test]
fn a_claude_code_plugin_without_a_manifest_gets_one_named_after_its_directory() {
    let scratch = Scratch::new("plugin-no-manifest");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tidy\n");
    claude_plugin(&dir.join("tidy"), None);
    scratch.build(&dir, &[]);
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tidy", &claude_at(1, "tidy"));
    assert_eq!(
        found[".claude-plugin/plugin.json"],
        common::erofs::Entry::File(0o644, b"{\n  \"name\": \"tidy\"\n}\n".to_vec())
    );
}

/// Writes a marketplace at `dir` in `format`, `claude` or `codex`, that
/// lists `tools` and `tidy`, each a plugin in that harness's own format in
/// `plugins/`, `remote`, from npm, and `both`, whose entry adds commands to
/// a plugin with a manifest, which `strict` doesn't let it.
pub(super) fn marketplace(dir: &Path, format: &str) {
    let file = match format {
        "claude" => ".claude-plugin/marketplace.json",
        _ => ".agents/plugins/marketplace.json",
    };
    let path = |name: &str| match format {
        "claude" => format!("\"./plugins/{name}\""),
        _ => format!("{{\"source\": \"local\", \"path\": \"./plugins/{name}\"}}"),
    };
    let entries: Vec<String> = ["tools", "tidy"]
        .iter()
        .map(|name| format!("{{\"name\": \"{name}\", \"source\": {}}}", path(name)))
        .chain([
            "{\"name\": \"remote\", \"source\": {\"source\": \"npm\", \"package\": \"remote\"}}"
                .to_string(),
            format!(
                "{{\"name\": \"both\", \"source\": {}, \"strict\": false, \
                 \"commands\": \"./commands\"}}",
                path("tools")
            ),
        ])
        .collect();
    let manifest = format!(
        "{{\"name\": \"mine\", \"owner\": {{\"name\": \"Me\"}}, \"plugins\": [{}]}}\n",
        entries.join(", ")
    );
    fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
    fs::write(dir.join(file), manifest).unwrap();
    for name in ["tools", "tidy"] {
        match format {
            "claude" => claude_plugin(&dir.join("plugins").join(name), Some(name)),
            _ => agent_plugin(&dir.join("plugins").join(name), name),
        }
    }
    rename_components(&dir.join("plugins/tidy"));
}

/// Gives the components of the plugin at `dir`, which [`claude_plugin`] or
/// [`agent_plugin`] wrote, names of their own: the skill `sweep`, the
/// command `bye`, if it has one, and the MCP server `brush`.
pub(super) fn rename_components(dir: &Path) {
    fs::rename(dir.join("skills/lint"), dir.join("skills/sweep")).unwrap();
    fs::write(
        dir.join("skills/sweep/SKILL.md"),
        "---\nname: sweep\ndescription: Sweeps the code.\n---\n",
    )
    .unwrap();
    if dir.join("commands/hello.md").exists() {
        fs::rename(dir.join("commands/hello.md"), dir.join("commands/bye.md")).unwrap();
    }
    for file in [".mcp.json", "mcp.json"] {
        if let Ok(text) = fs::read_to_string(dir.join(file)) {
            fs::write(dir.join(file), text.replace("\"notes\"", "\"brush\"")).unwrap();
        }
    }
}

// spec(PLUGIN): With `<name>` arguments, `<source>` must be a marketplace, and the names select the plugins to install.
#[test]
fn names_select_plugins_from_a_marketplace_in_the_harness_s_own_format() {
    let scratch = Scratch::new("plugin-marketplace");
    let lines = "PLUGIN ./market tidy tools\n";
    let dir = scratch.project("notes", &format!("AGENT claude\nOS minimal\n{lines}"));
    marketplace(&dir.join("market"), "claude");
    scratch.build(&dir, &[]);
    let label = "PLUGIN ./market tidy tools";
    for (index, name) in [(1, "tidy"), (2, "tools")] {
        let found = plugin_files(&scratch, "notes", label, &claude_at(index, name));
        let manifest = format!("{{\"name\": \"{name}\"}}\n");
        assert_eq!(
            found[".claude-plugin/plugin.json"],
            common::erofs::Entry::File(0o644, manifest.into_bytes())
        );
    }
    let image = layer_image(&scratch, "notes", label);
    assert!(under(&image, &format!("{CLAUDE_PLUGINS}/3-")).is_empty());

    let scratch = Scratch::new("plugin-marketplace-codex");
    let dir = scratch.project(
        "notes",
        &format!("AGENT codex:0.171.0\nOS minimal\n{lines}"),
    );
    marketplace(&dir.join("market"), "codex");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    for name in ["tidy", "tools"] {
        let at = format!("{CODEX_PLUGINS}/{name}/local");
        let found = plugin_files(&scratch, "notes", label, &at);
        assert!(found.contains_key("plugin.json"), "{found:?}");
    }
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no configuration");
    assert_eq!(
        file,
        "[plugins.\"tidy@ap\"]\nenabled = true\n\n[plugins.\"tools@ap\"]\nenabled = true\n"
    );

    // Codex reads its own marketplace's manifest, when there are both.
    let claude = dir.join("market/.claude-plugin/marketplace.json");
    fs::create_dir_all(claude.parent().unwrap()).unwrap();
    fs::write(
        &claude,
        "{\"name\": \"m\", \"plugins\": [{\"name\": \"other\", \"source\": \"./x\"}]}",
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    scratch.write_agentfile(&dir, "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./market\n");
    let message = stderr(&scratch.ap(&dir, &["build"]));
    assert!(
        message.contains("it lists `tools`, `tidy`, `remote`, `both`"),
        "{message}"
    );
}

/// The entry of `tidy` is its manifest, `tools` has one of its own, and the
/// entry of `plain` names no component.
// spec(PLUGIN): A Codex marketplace's entry that sets `skills`, `mcpServers`, `apps`, or `hooks` is the `.codex-plugin/plugin.json` of a plugin that has no manifest.
// spec(PLUGIN): Otherwise, a Codex marketplace's entry adds nothing to its plugin.
#[test]
fn a_codex_marketplace_s_entry_is_the_manifest_of_a_plugin_that_has_none() {
    let entry = |name: &str, keys: &str| {
        format!("{{\"name\": \"{name}\", \"source\": \"./plugins/{name}\", {keys}}}")
    };
    let keys = "\"skills\": \"./extra\", \"mcpServers\": {\"entry\": {\"command\": \"entry\"}}, \
                \"apps\": \"./apps.json\", \"hooks\": {\"hooks\": {\"Stop\": [{\"hooks\": \
                [{\"type\": \"command\", \"command\": \"entry\"}]}]}}";
    let entries = [
        entry("tidy", keys),
        entry("tools", keys),
        entry("plain", "\"category\": \"code\""),
    ];
    let label = "PLUGIN ./market tidy tools plain";
    for (agent, scratch, at) in [
        (
            "codex:0.171.0",
            "plugin-codex-entry",
            ["tidy", "tools", "plain"].map(|name| format!("{CODEX_PLUGINS}/{name}/local")),
        ),
        (
            "claude",
            "plugin-codex-entry-claude",
            [(1, "tidy"), (2, "tools"), (3, "plain")].map(|(n, name)| claude_at(n, name)),
        ),
    ] {
        let scratch = Scratch::new(scratch);
        let dir = scratch.project("notes", &format!("AGENT {agent}\nOS minimal\n{label}\n"));
        let market = dir.join("market");
        listing(&market, "codex", &entries);
        for (name, manifest) in [("tidy", None), ("tools", Some("tools")), ("plain", None)] {
            let plugin = market.join("plugins").join(name);
            claude_plugin(&plugin, manifest);
            let servers = plugin.join(".mcp.json");
            let named = fs::read_to_string(&servers).unwrap().replace("notes", name);
            fs::write(&servers, named).unwrap();
            skill(&plugin.join("extra/polish"));
        }
        let output = scratch.ap(&dir, &["build"]);
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{message}");
        let found = at.map(|at| plugin_files(&scratch, "notes", label, &at));
        let skills = found.each_ref().map(|found| {
            let paths = found.keys();
            let names =
                paths.filter_map(|path| (path.strip_prefix("skills/")?).strip_suffix("/SKILL.md"));
            names.collect::<Vec<_>>()
        });
        assert_eq!(skills, [["polish"], ["lint"], ["lint"]]);
        let [tidy, tools, plain] = &found;
        let servers = file_text(tidy, ".mcp.json");
        assert!(servers.contains("\"entry\""), "{servers}");
        assert!(!servers.contains("\"tidy\""), "{servers}");
        // Under Claude Code, the command first sets Codex's variables.
        let hooks = file_text(tidy, "hooks/hooks.json");
        assert!(hooks.contains("\"Stop\""), "{hooks}");
        assert!(hooks.contains("entry\""), "{hooks}");
        assert!(!tools.contains_key("hooks/hooks.json"), "{tools:?}");
        assert!(message.contains("the plugin `tidy`'s apps"), "{message}");
        assert!(!message.contains("the plugin `tools`'s apps"), "{message}");
        // Codex's format has no commands, and Claude Code's, which `plain` is
        // read in, does.
        assert!(
            !message.contains("the plugin `tidy`'s command"),
            "{message}"
        );
        match agent {
            "claude" => {
                assert!(!tidy.contains_key("commands/hello.md"), "{tidy:?}");
                assert!(plain.contains_key("commands/hello.md"), "{plain:?}");
            }
            _ => assert!(
                message.contains("the plugin `plain`'s command `hello`"),
                "{message}"
            ),
        }
    }

    let scratch = Scratch::new("plugin-codex-entry-bad");
    let lines = "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./market tidy\n";
    let dir = scratch.project("notes", lines);
    let market = dir.join("market");
    listing(&market, "codex", &[entry("tidy", "\"skills\": \"./none\"")]);
    claude_plugin(&market.join("plugins/tidy"), None);
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    let problem = "plugins/tidy/.codex-plugin/plugin.json, with its marketplace entry: `./none` \
                   names nothing in the plugin";
    assert!(message.contains(problem), "{message}");
}

// spec(PLUGIN): With `<name>` arguments, `<source>` must be a marketplace, and the names select the plugins to install.
// spec(PLUGIN): A source that is only a marketplace is an error that lists its plugins.
// spec(PLUGIN): An entry with any other kind of source, such as an npm package, is an error that names the plugin and the kind.
// spec(PLUGIN): An entry that sets `strict` to false, and any of those first six keys, is an error when its plugin has that manifest.
#[test]
fn a_marketplace_without_names_or_names_without_one_fail() {
    let scratch = Scratch::new("plugin-marketplace-bad");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\n\
         PLUGIN ./market\n\
         PLUGIN ./tools lint\n\
         PLUGIN ./market nope\n\
         PLUGIN ./market remote\n\
         PLUGIN ./market both\n",
    );
    marketplace(&dir.join("market"), "claude");
    claude_plugin(&dir.join("tools"), Some("tools"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 5, "{message}");
    for (line, number) in lines.iter().zip(3..) {
        assert!(
            line.starts_with(&format!("Agentfile:{number}: ")),
            "{message}"
        );
    }
    assert!(lines[0].contains("marketplace"), "{message}");
    assert!(
        lines[0].contains("it lists `tools`, `tidy`, `remote`, `both`"),
        "{message}"
    );
    assert!(lines[1].contains("isn't a marketplace"), "{message}");
    assert!(lines[2].contains("`nope`"), "{message}");
    assert!(
        lines[2].contains("it lists `tools`, `tidy`, `remote`, `both`"),
        "{message}"
    );
    assert!(lines[3].contains("`remote`"), "{message}");
    assert!(lines[3].contains("`npm`"), "{message}");
    // An entry that can't add components fails only when it is picked.
    assert!(
        lines[4].ends_with(
            "plugins/tools/.claude-plugin/plugin.json, with its marketplace entry: both set \
             components of `both`, which the entry's `strict` doesn't allow"
        ),
        "{message}"
    );
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(Build): Layers are independent, so a change rebuilds only the layers made from what changed, such as the configuration layer for a new `SYSTEM`, or that layer and the plugin's own for a new `PLUGIN` under Codex.
#[test]
fn a_plugin_layer_is_a_hit_until_a_file_in_it_changes() {
    let scratch = Scratch::new("plugin-hit");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nPLUGIN ./tools\nPLUGIN ./tidy\n",
    );
    claude_plugin(&dir.join("tools"), Some("tools"));
    claude_plugin(&dir.join("tidy"), Some("tidy"));
    rename_components(&dir.join("tidy"));
    scratch.build(&dir, &[]);
    let before = snapshot(&scratch.store());

    let second = layer_lines(&scratch.build(&dir, &[]));
    assert!(
        second.iter().all(|(status, _)| status == "hit"),
        "{second:?}"
    );
    assert_eq!(snapshot(&scratch.store()), before);

    fs::write(dir.join("tidy/server.sh"), "#!/bin/sh\nexec tee\n").unwrap();
    let third = layer_lines(&scratch.build(&dir, &[]));
    let statuses: Vec<(&str, &str)> = (third.iter())
        .map(|(status, label)| (status.as_str(), label.as_str()))
        .collect();
    assert_eq!(
        statuses[2..],
        [
            ("hit", "PLUGIN ./tools"),
            ("built", "PLUGIN ./tidy"),
            ("hit", "harness configuration")
        ],
        "{third:?}"
    );
}

// spec(PLUGIN): A broken component of a plugin, such as a skill that breaks the Agent Skills specification, a hooks file that isn't one, or an MCP server that breaks its file's format, is an error that names the component's file, and the server if it is one.
#[test]
fn a_plugin_the_reader_rejects_fails_and_names_its_line_and_file() {
    let scratch = Scratch::new("plugin-rejected");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\nPLUGIN ./broken\n",
    );
    claude_plugin(&dir.join("tools"), Some("tools"));
    claude_plugin(&dir.join("broken"), Some("broken"));
    let skill = dir.join("broken/skills/lint/SKILL.md");
    fs::write(&skill, "---\nname: Lint\ndescription: x\n---\n").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains(&skill.display().to_string()), "{message}");

    let manifest = dir.join("broken/.claude-plugin/plugin.json");
    fs::write(&manifest, "{\"name\": 3}\n").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(
        message.contains(&manifest.display().to_string()),
        "{message}"
    );
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(PLUGIN): Under `AGENT claude`, a skill that breaks that specification gets a build warning instead, which names the plugin, the skill, and what is wrong, and `ap` installs the skill, because Claude Code loads it.
// spec(PLUGIN): `ap` names such a skill as Claude Code does, with a `-` for each character but a letter from A to Z in either case, a digit, `_`, and `-`: after its folder when that is in a folder of skills, and otherwise after its `name` without a leading `<plugin>:`, or after its folder when that leaves nothing.
#[test]
fn a_skill_that_claude_code_loads_gets_a_warning_and_is_installed() {
    let scratch = Scratch::new("plugin-loose-skill");
    let agentfile = "AGENT claude\nOS minimal\nPLUGIN ./tools\nPLUGIN ./other\n";
    let dir = scratch.project("notes", agentfile);
    let (tools, other) = (dir.join("tools"), dir.join("other"));
    claude_plugin(&tools, Some("tools"));
    agent_plugin(&other, "other");
    let write = |file: &Path, text: &str| {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    };
    let tool = "allowed-tools:\n  - Read\n  - mcp__gone__find\n";
    let list = format!("---\nname: list\ndescription: d\n{tool}---\n");
    write(&tools.join("skills/list/SKILL.md"), &list);
    let moved = "---\nname: Moved Here\ndescription: d\n---\n";
    write(&other.join("skills/a.b/SKILL.md"), moved);
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{message}");
    let list_file = tools.join("skills/list/SKILL.md");
    let moved_file = other.join("skills/a.b/SKILL.md");
    let warnings = [
        format!(
            "Agentfile:3: warning: {}: `allowed-tools` isn't text. `ap` installs the skill \
             `list` of the plugin `tools`, because Claude Code loads it",
            list_file.display()
        ),
        format!(
            "Agentfile:4: warning: {}: `name` is `Moved Here`, but a name is 1 to 64 of the \
             letters a to z, digits, and single hyphens, with no hyphen at either end. `ap` \
             installs the skill `a-b` of the plugin `other`, because Claude Code loads it",
            moved_file.display()
        ),
    ];
    for warning in &warnings {
        assert!(message.lines().any(|line| line == warning), "{message}");
    }
    // The tools that such a skill allows are read too.
    assert!(message.contains("`mcp__gone__find`"), "{message}");
    let own = plugin_files(&scratch, "notes", "PLUGIN ./tools", &claude_at(1, "tools"));
    assert_eq!(file_text(&own, "skills/list/SKILL.md"), list);
    let rendered = plugin_files(&scratch, "notes", "PLUGIN ./other", &claude_at(1, "other"));
    assert_eq!(file_text(&rendered, "skills/a-b/SKILL.md"), moved);
    assert!(!rendered.contains_key("skills/a.b/SKILL.md"));
}

/// The most bytes of a plugin's command or subagent that Claude Code 2.1.323
/// loads.
const MOST: usize = 1 << 20;

/// Writes a command or a subagent of `length` bytes at `file`, with `front` in
/// its front matter.
fn write_part(file: &Path, front: &str, length: usize) {
    let mut text = format!("---\ndescription: d\n{front}\n---\n");
    text.extend(std::iter::repeat_n('\n', length - text.len()));
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

/// The build warnings in `message` for line 3: those about a tool that `fits`
/// allows, which only a component that Claude Code loads gets, and the others.
fn part_warnings(message: &str) -> (Vec<&str>, Vec<&str>) {
    (message.lines())
        .filter_map(|line| line.strip_prefix("Agentfile:3: warning: "))
        .partition(|warning| warning.contains("`mcp__gone__fits`"))
}

// spec(PLUGIN under Claude Code): Under `AGENT claude`, a command or subagent whose file is over 1 MiB, in a plugin in Claude Code's own format, gets a build warning that names it, because Claude Code never loads it.
// spec(PLUGIN): A plugin in the harness's own format gets the same warning for a component that the harness wouldn't load or run as written, and keeps the component, because `ap` installs such a plugin as it is.
// spec(PLUGIN): A skill, a command, or a subagent that the harness doesn't take gets no other build warning, and neither does an MCP server that it doesn't register.
// spec(ap check): A file past the size that `ap lint` reads gets what `ap lint` gives it, and no contract finding, except `ap build`'s warning of a skill that the harness never loads because its `SKILL.md` is too long.
#[test]
fn a_command_or_subagent_too_long_for_claude_code_gets_a_warning_and_is_installed() {
    let scratch = Scratch::new("plugin-long-parts");
    let write = |tools: &Path| {
        claude_plugin(tools, Some("tools"));
        for (name, length) in [("fits", MOST), ("long", MOST + 1)] {
            let allowed = format!("allowed-tools: mcp__gone__{name}");
            for file in ["NAME.md", "deep/NAME.md", "NAME-skill/SKILL.md"] {
                let file = tools.join("commands").join(file.replace("NAME", name));
                write_part(&file, &allowed, length);
            }
            let front = format!("name: {name}\ntools: mcp__gone__{name}");
            write_part(&tools.join(format!("agents/{name}.md")), &front, length);
        }
    };
    let remote = Remote::serve_at(&scratch, "skillful/tools", Access::Public, |work| {
        write(work);
        common::repo::run(work, &["add", "."]);
    });
    let dir = scratch.project("notes", "");
    let tools = dir.join("tools");
    write(&tools);
    let build = |line: &str| {
        scratch.write_agentfile(&dir, &format!("AGENT claude\nOS minimal\n{line}\n"));
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stderr(&output)
    };
    let long = [
        ("commands/deep/long.md", "command `deep:long`"),
        ("commands/long-skill/SKILL.md", "command `long-skill`"),
        ("commands/long.md", "command `long`"),
        ("agents/long.md", "subagent `long`"),
    ];
    let line = format!("PLUGIN {}", remote.url);
    for (line, at) in [
        ("PLUGIN ./tools", format!("{}/", tools.display())),
        (&line, String::new()),
    ] {
        let message = build(line);
        let expected = long.map(|(file, what)| {
            format!(
                "{at}{file}: it is over {MOST} bytes, so Claude Code never loads the {what} of \
                 the plugin `tools`"
            )
        });
        let (tool, never) = part_warnings(&message);
        assert_eq!(tool.len(), 4, "{message}");
        assert_eq!(never, expected, "{message}");
        let found = plugin_files(&scratch, "notes", line, &claude_at(1, "tools"));
        for (file, _) in long {
            assert_eq!(file_text(&found, file).len(), MOST + 1, "{file}");
        }
    }

    // `ap check` reads a plugin with a command's `SKILL.md` past the size.
    for (file, _) in [long[0], long[2], long[3]] {
        fs::remove_file(tools.join(file)).unwrap();
    }
    let message = build("PLUGIN ./tools");
    assert!(message.contains("never loads"), "{message}");
    let output = scratch.ap(&dir, &["check"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{message}");
    assert_eq!(part_warnings(&message).0.len(), 4, "{message}");
    assert!(!message.contains("never loads"), "{message}");
    assert!(!message.contains("mcp__gone__long"), "{message}");
}

/// `ap` writes new front matter for a subagent that sets `tools`, so its file
/// can go past the limit, or come back from it.
// spec(PLUGIN under Claude Code): `ap` leaves a subagent out of a plugin that it renders for Claude Code, with a build warning that names it, when the rendered file would be over 1 MiB.
// spec(PLUGIN): A skill, a command, or a subagent that the harness doesn't take gets no other build warning, and neither does an MCP server that it doesn't register.
// spec(ap check): **Contract.** Each error and warning that `ap build` gives for the Agentfile, its lockfile, and the files its lines name, in the same words, found without building, for what `ap check` can read.
#[test]
fn a_subagent_that_would_be_too_long_once_rendered_for_claude_code_is_left_out() {
    let scratch = Scratch::new("plugin-long-rendered");
    let dir = scratch.project("notes", "");
    let tools = dir.join("tools");
    antigravity_plugin(&tools, "tools");
    let agent = |name: &str| tools.join(format!("agents/{name}.md"));
    // Writes one whose file has `length` bytes once it is rendered.
    let write_rendered = |name: &str, unused: &str, length: usize| {
        let tool = format!("mcp__gone__{name}");
        let front = format!("name: {name}\n{unused}tools: {tool}, list_dir");
        let written = format!("---\ndescription: d\n{front}\n---\n");
        let rendered = format!(
            "---\nname: \"{name}\"\ndescription: \"d\"\ntools: [\"{tool}\", \
             \"mcp__plugin_tools_notes\"]\n---\n"
        );
        let size = length - rendered.len() + written.len();
        write_part(&agent(name), &front, size);
        size
    };
    assert!(write_rendered("fits", "", MOST) < MOST);
    assert!(write_rendered("grows", "", MOST + 1) < MOST);
    let unused = format!("# {}\n", "-".repeat(200));
    assert!(write_rendered("shrinks", &unused, MOST) > MOST);
    // One with no `tools` keeps its front matter.
    write_part(&agent("long"), "name: long", MOST + 1);

    let run = |harness: &str, command: &str| {
        let agentfile = format!("AGENT {harness}\nOS minimal\nPLUGIN ./tools\n");
        scratch.write_agentfile(&dir, &agentfile);
        let output = scratch.ap(&dir, &[command]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stderr(&output)
    };
    let check = |message: &str, left_out: &[&str], loaded: &[&str]| {
        let mut expected: Vec<String> = (left_out.iter())
            .map(|name| {
                format!(
                    "{}: `ap` leaves out the subagent `{name}` of the plugin `tools`, because its \
                     file for Claude Code would be over {MOST} bytes, and is never loaded",
                    agent(name).display()
                )
            })
            .collect();
        for name in loaded {
            expected.push(format!(
                "`ap` knows no Claude Code tool for `list_dir`, so it leaves it out of the plugin \
                 `tools`'s subagent `{name}`"
            ));
            expected.push(format!(
                "the plugin `tools`'s `agents/{name}.md` allows `mcp__gone__{name}`, and no \
                 server `gone` is registered"
            ));
        }
        expected.sort();
        let mut warnings: Vec<&str> = (message.lines())
            .filter_map(|line| line.strip_prefix("Agentfile:3: warning: "))
            .collect();
        warnings.sort();
        assert_eq!(warnings, expected, "{message}");
    };
    check(
        &run("claude", "build"),
        &["grows", "long"],
        &["fits", "shrinks"],
    );
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &claude_at(1, "tools"));
    for name in ["fits", "shrinks"] {
        let text = file_text(&found, &format!("agents/{name}.md"));
        assert_eq!(text.len(), MOST, "{name}");
    }
    for name in ["grows", "long"] {
        assert!(!found.contains_key(&format!("agents/{name}.md")), "{name}");
    }
    // The limit is only Claude Code's.
    let message = run("antigravity:1.5.30", "build");
    assert!(!message.contains("never loaded"), "{message}");

    // `ap check` reads a file of up to 1 MiB, which is what `grows` is.
    for name in ["shrinks", "long"] {
        fs::remove_file(agent(name)).unwrap();
    }
    check(&run("claude", "build"), &["grows"], &["fits"]);
    check(&run("claude", "check"), &["grows"], &["fits"]);
}

// spec(PLUGIN): In a plugin in the harness's own format, which `ap` installs as it is, a symlink at or above a file or folder where that format keeps a component by default, such as `hooks -> elsewhere`, or in such a folder, such as `skills/<name> -> elsewhere`, is an error that names it, because `ap` reads no component through a symlink.
// spec(PLUGIN): A symlink inside a skill's folder is a file of the skill, and stays.
#[test]
fn a_symlink_to_a_component_of_a_plugin_in_the_harness_s_own_format_fails() {
    let scratch = Scratch::new("plugin-own-symlink");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    symlink("../../server.sh", tools.join("skills/lint/run")).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = claude_at(1, "tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert_eq!(
        found["skills/lint/run"],
        common::erofs::Entry::Symlink(b"../../server.sh".to_vec())
    );

    // Claude Code would read the hooks in `evil/hooks.json` through the
    // symlink, and so would a skill or a command through one in its folder.
    fs::create_dir_all(tools.join("evil")).unwrap();
    fs::write(tools.join("evil/hooks.json"), "{\"hooks\": {}}\n").unwrap();
    let links = [
        ("evil", "hooks"),
        ("../evil", "skills/more"),
        ("../../evil", "commands/sub/more"),
    ];
    for (target, link) in links {
        let link = tools.join(link);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(target, &link).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1));
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        let named = format!("{}: ", link.display());
        assert!(message.contains(&named), "{message}");
        fs::remove_file(&link).unwrap();
    }

    let scratch = Scratch::new("plugin-own-symlink-codex");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    agent_plugin(&tools, "tools");
    fs::rename(tools.join("skills"), tools.join("evil")).unwrap();
    symlink("evil", tools.join("skills")).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    let named = format!("{}: ", tools.join("skills").display());
    assert!(message.contains(&named), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(PLUGIN): So is one directly in a folder that the manifest's `skills` names, such as `extra/<name> -> elsewhere`, or anywhere in one that its `commands` names, outside a folder with a `SKILL.md`.
// spec(PLUGIN): A symlink inside a skill's folder is a file of the skill, and stays.
#[test]
fn a_symlink_in_a_folder_that_a_plugin_s_manifest_names_fails() {
    let scratch = Scratch::new("plugin-named-symlink");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    let manifest = |keys: &str| {
        let text = format!("{{\"name\": \"tools\", {keys}}}\n");
        fs::write(tools.join(".claude-plugin/plugin.json"), text).unwrap();
    };
    let link = |target: &str, link: &str| {
        let link = tools.join(link);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(target, &link).unwrap();
        link
    };
    let fails = |agent: &str, keys: &str, link: &Path| {
        scratch.write_agentfile(
            &dir,
            &format!("AGENT {agent}\nOS minimal\nPLUGIN ./tools\n"),
        );
        let output = scratch.ap(&dir, &["build"]);
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{keys}: {message}");
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        let named = format!("{}: ", link.display());
        assert!(message.contains(&named), "{keys}: {message}");
    };
    skill(&tools.join("elsewhere"));

    // Each folder holds nothing else, or only a component further below.
    let links = [
        (r#""skills": ["./extra"]"#, "../elsewhere", "extra/a"),
        (r#""commands": "./cmds""#, "../elsewhere", "cmds/sub"),
        (
            r#""commands": {"all": {"source": "./cmds"}}"#,
            "../../../elsewhere",
            "cmds/x/y/more",
        ),
        // The plugin's root is a folder of skills when it isn't one itself.
        (r#""skills": "./""#, "elsewhere", "root"),
    ];
    for (keys, target, path) in links {
        manifest(keys);
        let link = link(target, path);
        fails("claude", keys, &link);
        fs::remove_file(&link).unwrap();
    }

    // The folder of a skill, or of a command with a `SKILL.md`, keeps its own.
    for path in ["extra/own", "alone", "cmds/run"] {
        skill(&tools.join(path));
    }
    for path in ["extra/own/more", "alone/more", "cmds/run/more"] {
        link("../elsewhere", path);
    }
    // A name that isn't UTF-8 hides no symlink. A Mac's disk takes none.
    #[cfg(target_os = "linux")]
    for name in [&b"more-\xff"[..], b"sub-\xff/more", b"sub-\xff/SKILL.md"] {
        use std::os::unix::ffi::OsStrExt;
        let keys = r#""commands": "./cmds""#;
        manifest(keys);
        let cmds = tools.join("cmds");
        let link = cmds.join(std::ffi::OsStr::from_bytes(name));
        let folder = link.parent().unwrap();
        fs::create_dir_all(folder).unwrap();
        symlink("../elsewhere", &link).unwrap();
        fails("claude", keys, &link);
        fs::remove_file(&link).unwrap();
        if folder != cmds {
            fs::remove_dir(folder).unwrap();
        }
    }
    manifest(r#""skills": ["./extra", "./alone"], "commands": ["./cmds", "./extra"]"#);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = claude_at(1, "tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    for path in ["extra/own/more", "alone/more", "cmds/run/more"] {
        assert_eq!(
            found[path],
            common::erofs::Entry::Symlink(b"../elsewhere".to_vec()),
            "{path}"
        );
    }

    // Antigravity's manifest names folders of skills too.
    fs::remove_dir_all(tools.join(".claude-plugin")).unwrap();
    fs::create_dir_all(tools.join(".antigravity-plugin")).unwrap();
    let keys = r#"{"name": "tools", "skills": "./extra"}"#;
    fs::write(tools.join(".antigravity-plugin/plugin.json"), keys).unwrap();
    fails("antigravity:1.5.30", keys, &link("../elsewhere", "extra/a"));
}

// spec(PLUGIN): The first manifest in that order, and a `.codex-plugin/plugin.json` beside an Agent Plugins 1.0 `plugin.json` with no `extensions.com.openai` object, which `ap` reads together, is an error that names it when it is a symlink, or is in a folder that is one, such as `.antigravity-plugin -> x`, whether or not the folder has one, because `ap` reads no manifest through a symlink.
// spec(PLUGIN): A root `plugin.json` that is a symlink counts as one with either `$schema`, because `ap` can't see which it has.
#[test]
fn a_plugin_whose_manifest_is_behind_a_symlink_is_not_read_from_another() {
    let scratch = Scratch::new("plugin-linked-manifest");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    let tools = dir.join("tools");
    let build = |agent: &str| {
        let agentfile = format!("AGENT {agent}\nOS minimal\nPLUGIN ./tools\n");
        scratch.write_agentfile(&dir, &agentfile);
        scratch.ap(&dir, &["build"])
    };
    let builds = |agent: &str| {
        let output = build(agent);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    };
    let fails = |agent: &str, manifest: &str, why: &str| {
        let output = build(agent);
        let at = tools.join(manifest);
        let expected = format!("Agentfile:3: couldn't read {}: {why}\n", at.display());
        assert_eq!(stderr(&output), expected, "{agent}");
        assert_eq!(output.status.code(), Some(1));
    };
    let in_link = "it is in a folder that is a symlink";
    // Claude Code 2.1.323 and Antigravity 1.5.30 read each of their own
    // manifests through either symlink. Codex 0.171.0 loads nothing from a
    // plugin with one, even with another manifest after it.
    for (agent, manifest) in [
        ("claude", ".claude-plugin/plugin.json"),
        ("codex:0.171.0", "plugin.json"),
        ("codex:0.171.0", ".codex-plugin/plugin.json"),
        ("antigravity:1.5.30", ".antigravity-plugin/plugin.json"),
        ("antigravity:1.5.30", ".gemini-plugin/plugin.json"),
        ("antigravity:1.5.30", "plugin.json"),
    ] {
        // Without the symlink, `ap` reads a manifest that comes later.
        match agent {
            "claude" => agent_plugin(&tools, "later"),
            _ => claude_plugin(&tools, Some("later")),
        }
        builds(agent);
        fs::create_dir(tools.join("x")).unwrap();
        let target = match manifest.split_once('/') {
            Some((folder, _)) => {
                let folder = tools.join(folder);
                symlink("x", &folder).unwrap();
                fails(agent, manifest, in_link);
                fs::remove_file(&folder).unwrap();
                fs::create_dir(&folder).unwrap();
                "../x/plugin.json"
            }
            None => "x/plugin.json",
        };
        fs::write(tools.join("x/plugin.json"), "{\"name\": \"linked\"}\n").unwrap();
        symlink(target, tools.join(manifest)).unwrap();
        fails(agent, manifest, "it is a symlink");
        fs::remove_dir_all(&tools).unwrap();
    }

    // With a marketplace's manifest too, the source is still a plugin.
    marketplace(&tools, "codex");
    symlink("x", tools.join(".claude-plugin")).unwrap();
    fails("claude", ".claude-plugin/plugin.json", in_link);
    fs::remove_dir_all(&tools).unwrap();

    // `ap` reads `.codex-plugin/plugin.json` with this root `plugin.json`.
    agent_plugin(&tools, "tools");
    symlink("x", tools.join(".codex-plugin")).unwrap();
    fails("claude", ".codex-plugin/plugin.json", in_link);
    fs::remove_dir_all(&tools).unwrap();

    // A symlink to a manifest that `ap` doesn't read changes nothing.
    claude_plugin(&tools, Some("tools"));
    symlink(".claude-plugin", tools.join(".codex-plugin")).unwrap();
    symlink(".claude-plugin/plugin.json", tools.join("plugin.json")).unwrap();
    builds("claude");
}

// spec(PLUGIN): So does one longer than 256 KiB, the most of a manifest that `ap` reads, and it is an error that names it when it is the first.
#[test]
fn a_plugin_whose_root_manifest_is_too_long_is_not_read_from_another() {
    const MOST: usize = 256 * 1024;
    let scratch = Scratch::new("plugin-long-manifest");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    let tools = dir.join("tools");
    let root = tools.join("plugin.json");
    let pad = |len: usize| {
        let mut text = fs::read_to_string(&root).unwrap();
        text.extend(std::iter::repeat_n(' ', len - text.len()));
        fs::write(&root, text).unwrap();
    };
    let build = |agent: &str| {
        let agentfile = format!("AGENT {agent}\nOS minimal\nPLUGIN ./tools\n");
        scratch.write_agentfile(&dir, &agentfile);
        scratch.ap(&dir, &["build"])
    };
    let builds = |agent: &str| {
        let output = build(agent);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{agent}: {}",
            stderr(&output)
        );
    };
    for (agent, later) in [
        ("claude", ".codex-plugin"),
        ("codex:0.171.0", ".codex-plugin"),
        ("codex:0.171.0", ".claude-plugin"),
        ("antigravity:1.5.30", ".claude-plugin"),
        ("opencode:2.5.1", ".claude-plugin"),
    ] {
        agent_plugin(&tools, "tools");
        fs::create_dir(tools.join(later)).unwrap();
        let manifest = tools.join(later).join("plugin.json");
        fs::write(manifest, "{\"name\": \"later\"}\n").unwrap();
        pad(MOST);
        builds(agent);
        pad(MOST + 1);
        let output = build(agent);
        let expected = format!(
            "Agentfile:3: {}: it is longer than {MOST} bytes\n",
            root.display()
        );
        assert_eq!(stderr(&output), expected, "{agent} with {later}");
        assert_eq!(output.status.code(), Some(1));
        fs::remove_dir_all(&tools).unwrap();
    }

    // One that comes after the harness's own manifest changes nothing.
    agent_plugin(&tools, "tools");
    claude_plugin(&tools, Some("tools"));
    pad(MOST + 1);
    builds("claude");
}

// spec(PLUGIN): `ap` translates it for the harness set by `AGENT`, whatever format the plugin was written in.
// spec(Build): **Translation.** The harness adapter renders `SYSTEM`, `PLUGIN`, `SKILL`, and `MCP` into the harness's own files.
// spec(Build): Anything it cannot translate is a build warning.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(Build): `ap build --strict` turns warnings into errors.
// spec(PLUGIN): A plugin rendered from another format keeps its other files, so a script that a server or a hook runs is still there.
// spec(PLUGIN): `ap` takes out each file and folder that the harness would read a component from, and puts there the components that it renders.
#[test]
fn a_plugin_written_for_claude_code_is_translated_for_codex() {
    let scratch = Scratch::new("plugin-to-codex");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\nPLUGIN ./market tidy\n",
    );
    claude_plugin(&dir.join("tools"), Some("tools"));
    // Claude Code reads no `mcp.json`, and Codex would.
    let stale = "{\"mcpServers\": {\"stale\": {\"type\": \"stdio\", \"command\": \"x\"}}}\n";
    fs::write(dir.join("tools/mcp.json"), stale).unwrap();
    marketplace(&dir.join("market"), "claude");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    assert!(lines[0].starts_with("Agentfile:3: "), "{message}");
    assert!(lines[0].contains("command `hello`"), "{message}");
    assert!(lines[1].starts_with("Agentfile:4: "), "{message}");
    assert!(lines[1].contains("command `bye`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex has no commands, so `ap` leaves out the plugin `tools`'s \
         command `hello`\n\
         Agentfile:4: warning: Codex has no commands, so `ap` leaves out the plugin `tidy`'s \
         command `bye`\n"
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    // The files Codex doesn't read stay, so a script any of them names is
    // there.
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "commands/hello.md",
            "mcp.json",
            "plugin.json",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    assert_eq!(
        file_text(&found, "plugin.json"),
        "{\n  \"$schema\": \"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json\",\n  \
         \"name\": \"tools\"\n}\n"
    );
    assert_eq!(
        file_text(&found, "mcp.json"),
        "{\n  \"$schema\": \"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json\",\n  \
         \"mcpServers\": {\n    \"notes\": {\n      \"type\": \"stdio\",\n      \
         \"command\": \"./server.sh\"\n    }\n  }\n}\n"
    );
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./market tidy",
        &format!("{CODEX_PLUGINS}/tidy/local"),
    );
    assert!(found.contains_key("skills/sweep/SKILL.md"), "{found:?}");
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no configuration");
    assert_eq!(
        file,
        "[plugins.\"tools@ap\"]\nenabled = true\n\n[plugins.\"tidy@ap\"]\nenabled = true\n"
    );
}

// spec(PLUGIN under Codex): In a plugin rendered with `.codex-plugin/plugin.json`, each `SKILL.md` inside a skill, no more than 6 folders below `skills/` and in no hidden folder, is checked as a skill of its own, because Codex lists it as one: an invalid one fails the build, and its name joins the check for two components with one name.
#[test]
fn a_skill_inside_a_skill_of_a_codex_plugin_is_checked_as_one() {
    let scratch = Scratch::new("plugin-codex-nested");
    let codex = |lines: &str| format!("AGENT codex:0.171.0\nOS minimal\n{lines}");
    let dir = scratch.project("notes", &codex("PLUGIN ./tools\nSKILL ./inner\n"));
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::remove_dir_all(tools.join("commands")).unwrap();
    skill(&tools.join("skills/lint/x/inner"));
    skill(&dir.join("inner"));
    // Without a hook, the plugin has a root `plugin.json`, and Codex reads
    // no skill inside another.
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    // With one, Codex lists it as `tools:inner`, so it may share its name
    // with the `SKILL` line's.
    plugin_hooks(&tools, &["Stop"]);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // It may not share it with another skill of its plugin.
    skill(&tools.join("skills/inner"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: a skill named `tools:inner` comes from line 3 too\n"
    );
    fs::remove_dir_all(tools.join("skills/inner")).unwrap();

    // An invalid one fails, and the error names its file, down to the sixth
    // folder below `skills/`. Below that, in a hidden folder, or behind a
    // symlink, Codex doesn't look.
    scratch.write_agentfile(&dir, &codex("PLUGIN ./tools\n"));
    let broken = |at: &str| {
        let dir = tools.join(at);
        fs::create_dir_all(&dir).unwrap();
        let text = "---\nname: Broken\ndescription: x\n---\n";
        fs::write(dir.join("SKILL.md"), text).unwrap();
    };
    broken("skills/lint/a/b/c/d/e/f");
    broken("skills/lint/.hidden/broken");
    broken("skills/lint/a/.b/broken");
    fs::create_dir_all(tools.join("skills/lint/linked")).unwrap();
    symlink(
        "../a/b/c/d/e/f/SKILL.md",
        tools.join("skills/lint/linked/SKILL.md"),
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert!(
        found.contains_key("skills/lint/x/inner/SKILL.md"),
        "{found:?}"
    );

    // A skill inside another where Codex doesn't look is still one of its
    // own.
    skill(&tools.join("extra/a/.private/sub"));
    skill(&tools.join("extra/a"));
    fs::write(
        tools.join(".claude-plugin/plugin.json"),
        "{\"name\": \"tools\", \"skills\": [\"./extra/a/.private/sub\", \"./extra/a\"]}\n",
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert!(found.contains_key("skills/a/SKILL.md"), "{found:?}");
    assert!(found.contains_key("skills/sub/SKILL.md"), "{found:?}");
    broken("skills/lint/a/b/c/d/e");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    let file = tools.join("skills/lint/a/b/c/d/e/SKILL.md");
    assert!(message.contains(&file.display().to_string()), "{message}");
    assert!(message.contains("`Broken`"), "{message}");
}

// spec(PLUGIN): `ap` translates it for the harness set by `AGENT`, whatever format the plugin was written in.
// spec(Build): **Translation.** The harness adapter renders `SYSTEM`, `PLUGIN`, `SKILL`, and `MCP` into the harness's own files.
// spec(Build): Anything it cannot translate is a build warning.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(Build): `ap build --strict` turns warnings into errors.
// spec(PLUGIN): A plugin rendered from another format keeps its other files, so a script that a server or a hook runs is still there.
// spec(PLUGIN): `ap` takes out each file and folder that the harness would read a component from, and puts there the components that it renders.
// spec(PLUGIN across harnesses): An Agent Plugins 1.0 stdio server with no `cwd` starts in the plugin on Claude Code too, as it does on Codex.
// spec(PLUGIN across harnesses): A hook's command from a plugin read from `.codex-plugin/plugin.json` runs under Claude Code with `PLUGIN_ROOT` and `PLUGIN_DATA` set too, as Codex runs it.
// spec(PLUGIN across harnesses): `ap` writes only the `export` before it, and no `cd`, because Codex doesn't run a hook in the plugin's folder.
#[test]
fn a_plugin_written_for_codex_is_translated_for_claude_code() {
    let scratch = Scratch::new("plugin-to-claude");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nPLUGIN ./tools\nPLUGIN ./hooked\n",
    );
    agent_plugin(&dir.join("tools"), "tools");
    // A plugin Codex reads from its compatibility manifest, with a hook on
    // an event Claude Code fires, and one on an event it never fires.
    let hooked = dir.join("hooked");
    fs::create_dir_all(hooked.join(".codex-plugin")).unwrap();
    fs::create_dir_all(hooked.join("hooks")).unwrap();
    fs::write(
        hooked.join(".codex-plugin/plugin.json"),
        "{\"name\": \"hooked\"}\n",
    )
    .unwrap();
    fs::write(
        hooked.join("hooks/hooks.json"),
        "{\"hooks\": {\"PreToolUse\": [{\"matcher\": \"Bash\", \"hooks\": [{\"type\": \
         \"command\", \"command\": \"$PLUGIN_ROOT/check.sh\", \"timeout\": 30}]}], \"Interrupt\": \
         [{\"hooks\": [{\"type\": \"command\", \"command\": \"./stop.sh\"}]}]}}\n",
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains("`Interrupt`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:4: warning: Claude Code never fires `Interrupt`, so `ap` leaves out the \
         plugin `hooked`'s hooks on it\n"
    );
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &claude_at(1, "tools"));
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
    assert_eq!(
        file_text(&found, ".claude-plugin/plugin.json"),
        "{\n  \"name\": \"tools\"\n}\n"
    );
    // Codex starts an Agent Plugins server in the plugin, and Claude Code
    // ignores a `cwd`, so the server starts through a shell that changes to
    // the plugin first.
    assert_eq!(
        file_text(&found, ".mcp.json"),
        "{\n  \"mcpServers\": {\n    \"notes\": {\n      \"type\": \"stdio\",\n      \
         \"command\": \"/bin/sh\",\n      \"args\": [\"-c\", \"cd \\\"$1\\\" && shift && exec \
         \\\"$@\\\"\", \"sh\", \"${CLAUDE_PLUGIN_ROOT}\", \"${CLAUDE_PLUGIN_ROOT}/server.sh\"]\n    \
         }\n  }\n}\n"
    );
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./hooked",
        &claude_at(1, "hooked"),
    );
    assert_eq!(
        file_text(&found, "hooks/hooks.json"),
        "{\n  \"hooks\": {\n    \"PreToolUse\": [{\"matcher\": \"Bash\", \"hooks\": \
         [{\"type\": \"command\", \"command\": \"export \
         PLUGIN_ROOT=\\\"$CLAUDE_PLUGIN_ROOT\\\" PLUGIN_DATA=\\\"$CLAUDE_PLUGIN_DATA\\\"; \
         $PLUGIN_ROOT/check.sh\", \"timeout\": 30}]}]\n  }\n}\n"
    );

    // An Agent Plugins plugin's hooks are left out, because Codex loads
    // none, and Claude Code doesn't get them either.
    fs::create_dir_all(dir.join("tools/hooks")).unwrap();
    fs::write(dir.join("tools/hooks/hooks.json"), "{\"hooks\": {}}\n").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(
        message.starts_with(
            "Agentfile:3: warning: `ap` leaves out the plugin `tools`'s hooks in \
             `hooks/hooks.json`"
        ),
        "{message}"
    );
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &claude_at(1, "tools"));
    assert!(!found.contains_key("hooks/hooks.json"), "{found:?}");

    // Nor through a symlink, which the reader doesn't follow.
    fs::remove_dir_all(dir.join("tools/hooks")).unwrap();
    fs::create_dir_all(dir.join("tools/evil")).unwrap();
    fs::write(dir.join("tools/evil/hooks.json"), "{\"hooks\": {}}\n").unwrap();
    std::os::unix::fs::symlink("evil", dir.join("tools/hooks")).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(!message.contains("`tools`"), "{message}");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &claude_at(1, "tools"));
    assert!(found.contains_key("evil/hooks.json"), "{found:?}");
    assert!(!found.contains_key("hooks"), "{found:?}");
}

// spec(PLUGIN across harnesses): For Claude Code, the `tools` of a subagent from an Antigravity plugin get the names that the matcher of an Antigravity plugin's hook gets, except for `call_mcp_tool`, and `read_file` is `Glob` and `Grep` too, and `search_web` is `WebFetch` too, as Antigravity's own guide maps them.
// spec(PLUGIN across harnesses): A tool whose name starts with a capital letter or `mcp__`, as Claude Code's own do, stays as written.
// spec(PLUGIN across harnesses): `manage_task` and `call_mcp_tool` are left out with no build warning, because Antigravity gives both to every subagent, whatever its `tools` says.
// spec(PLUGIN across harnesses): Any other tool, such as `list_dir`, is left out with a build warning that names it and the subagent, because Claude Code doesn't start a subagent when it has none of the tools that its `tools` names.
// spec(PLUGIN across harnesses): A subagent from an Antigravity plugin that sets `tools` keeps the tools of its plugin's MCP servers under Claude Code, because Antigravity gives every subagent each server's.
// spec(PLUGIN across harnesses): Its front matter there holds its name, its description, its `model`, its `tools`, and its `disallowedTools`, and nothing else.
#[test]
fn an_antigravity_plugin_s_subagents_get_claude_code_s_tools() {
    let scratch = Scratch::new("plugin-subagents-to-claude");
    let line = "PLUGIN ./tools";
    let dir = scratch.project("notes", &format!("AGENT claude\nOS minimal\n{line}\n"));
    antigravity_plugin(&dir.join("tools"), "tools");
    let agents = dir.join("tools/agents");
    // What each subagent's `tools` holds, what Claude Code gets before the
    // plugin's MCP server, and each tool that it has none for.
    let cases: [(&str, &[&str], &[&str]); 7] = [
        ("[run_command, view_file]", &["Bash", "Read"], &[]),
        (
            "[read_file, edit_file, write_file, run_command, manage_task, search_web]",
            &[
                "Read",
                "Glob",
                "Grep",
                "Edit",
                "Write",
                "Bash",
                "WebSearch",
                "WebFetch",
            ],
            &[],
        ),
        (
            "\n  - find_by_name\n  - grep_search\n  - write_to_file\n  - replace_file_content\n  \
             - multi_replace_file_content\n  - notebook_edit\n  - read_url_content\n  \
             - invoke_subagent\n  - call_mcp_tool",
            &[
                "Glob",
                "Grep",
                "Write",
                "Edit",
                "NotebookEdit",
                "WebFetch",
                "Agent",
            ],
            &[],
        ),
        // It can start no command, so it doesn't get `Bash`.
        ("[view_file, manage_task]", &["Read"], &[]),
        (
            "[view_file, list_dir, generate_image]",
            &["Read"],
            &["list_dir", "generate_image"],
        ),
        ("[list_dir]", &[], &["list_dir"]),
        (
            "Read, Bash(git:*), Agent(a, b), mcp__plugin_tools_notes__get",
            &[
                "Read",
                "Bash(git:*)",
                "Agent(a, b)",
                "mcp__plugin_tools_notes__get",
            ],
            &[],
        ),
    ];
    let prompt = "\nReview.\n";
    for (at, (tools, ..)) in cases.iter().enumerate() {
        let front = format!(
            "---\nname: case-{at}\ndescription: \"Reviews: all.\"\nmodel: inherit\nsubagent: \
             true\ntools: {tools}\ndisallowedTools: Skill\n---\n{prompt}"
        );
        fs::write(agents.join(format!("{at}.md")), front).unwrap();
    }
    // One with no `description` and no `model`.
    let bare = format!("---\nname: bare\ntools: [view_file]\n---\n{prompt}");
    fs::write(agents.join("bare.md"), bare).unwrap();

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let expected: String = (cases.iter().enumerate())
        .flat_map(|(at, (.., unknown))| unknown.iter().map(move |tool| (at, tool)))
        .map(|(at, tool)| {
            format!(
                "Agentfile:3: warning: `ap` knows no Claude Code tool for `{tool}`, so it leaves \
                 it out of the plugin `tools`'s subagent `case-{at}`\n"
            )
        })
        .collect();
    assert_eq!(stderr(&output), expected);

    let found = plugin_files(&scratch, "notes", line, &claude_at(1, "tools"));
    let list = |tools: &[&str]| {
        let tools = tools.iter().chain(&["mcp__plugin_tools_notes"]);
        let tools: Vec<String> = tools.map(|tool| format!("\"{tool}\"")).collect();
        tools.join(", ")
    };
    for (at, (_, tools, _)) in cases.iter().enumerate() {
        assert_eq!(
            file_text(&found, &format!("agents/{at}.md")),
            format!(
                "---\nname: \"case-{at}\"\ndescription: \"Reviews: all.\"\nmodel: \
                 \"inherit\"\ntools: [{}]\ndisallowedTools: [\"Skill\"]\n---\n{prompt}",
                list(tools)
            )
        );
    }
    assert_eq!(
        file_text(&found, "agents/bare.md"),
        format!(
            "---\nname: \"bare\"\ntools: [{}]\n---\n{prompt}",
            list(&["Read"])
        )
    );
    // One with no `tools` has every tool, and its file stays as written.
    assert_eq!(
        file_text(&found, "agents/review.md"),
        "---\nname: reviewer\ndescription: Reviews the code.\n---\n\nReview.\n"
    );
}

// spec(PLUGIN across harnesses): In a plugin's MCP servers, `${CLAUDE_PLUGIN_ROOT}` and `${CLAUDE_PLUGIN_DATA}` become `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` for Codex, and the other way around for Claude Code.
// spec(PLUGIN across harnesses): A stdio server's command that names a file in the plugin starts with `${CLAUDE_PLUGIN_ROOT}/` for Claude Code, and with `./` for Codex.
// spec(PLUGIN under Codex): Codex starts a plugin's stdio server only by a bare command or a path in the plugin.
// spec(PLUGIN under Codex): A server rendered for Codex with another command produces a build warning that names it, and isn't installed.
// spec(PLUGIN under Codex): One with a `${VAR}` that Codex doesn't set, any but `${PLUGIN_ROOT}` and `${PLUGIN_DATA}`, produces a build warning that names it, and gets the text as it is.
#[test]
fn a_plugin_s_servers_get_the_variables_and_commands_of_the_harness() {
    let scratch = Scratch::new("plugin-servers");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\nENV KEY val\n",
    );
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::write(
        tools.join(".mcp.json"),
        r#"{"mcpServers": {
            "notes": {"command": "bin/serve", "args": ["${CLAUDE_PLUGIN_ROOT}/a", "${CLAUDE_PLUGIN_DATA}"], "env": {"KEY": "${KEY}"}},
            "bare": {"command": "node"},
            "fixed": {"command": "/usr/bin/serve"}
        }}"#,
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 3, "{message}");
    assert!(
        lines
            .iter()
            .all(|line| line.starts_with("Agentfile:3: warning: "))
    );
    let warned = |what: &[&str]| {
        lines
            .iter()
            .any(|line| what.iter().all(|w| line.contains(w)))
    };
    assert!(warned(&["command `hello`"]), "{message}");
    assert!(warned(&["server `fixed`", "`/usr/bin/serve`"]), "{message}");
    assert!(warned(&["server `notes`", "`${KEY}`"]), "{message}");
    let found = plugin_files(
        &scratch,
        "notes",
        "PLUGIN ./tools",
        &format!("{CODEX_PLUGINS}/tools/local"),
    );
    let common::erofs::Entry::File(_, mcp) = &found["mcp.json"] else {
        panic!("{found:?}");
    };
    // In the file's order.
    let expected = "{\n  \"$schema\": \"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json\",\n  \
         \"mcpServers\": {\n    \"notes\": {\n      \"type\": \"stdio\",\n      \
         \"command\": \"./bin/serve\",\n      \"args\": [\"${PLUGIN_ROOT}/a\", \
         \"${PLUGIN_DATA}\"],\n      \"env\": {\"KEY\": \"${KEY}\"}\n    },\n    \"bare\": {\n      \
         \"type\": \"stdio\",\n      \"command\": \"node\"\n    }\n  }\n}\n";
    assert_eq!(String::from_utf8_lossy(mcp), expected);

    // And the other way around, for Claude Code.
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nPLUGIN ./other\n");
    let other = dir.join("other");
    agent_plugin(&other, "other");
    fs::write(
        other.join("mcp.json"),
        r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json", "mcpServers": {
            "notes": {"type": "stdio", "command": "./bin/serve", "args": ["${PLUGIN_ROOT}/a", "${PLUGIN_DATA}"], "cwd": "./work"}
        }}"#,
    )
    .unwrap();
    fs::create_dir_all(other.join("work")).unwrap();
    fs::write(other.join("work/keep"), "").unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let found = plugin_files(&scratch, "notes", "PLUGIN ./other", &claude_at(1, "other"));
    let common::erofs::Entry::File(_, mcp) = &found[".mcp.json"] else {
        panic!("{found:?}");
    };
    let mcp = String::from_utf8_lossy(mcp);
    assert!(
        mcp.contains(
            "\"sh\", \"${CLAUDE_PLUGIN_ROOT}/work\", \"${CLAUDE_PLUGIN_ROOT}/bin/serve\", \
             \"${CLAUDE_PLUGIN_ROOT}/a\", \"${CLAUDE_PLUGIN_DATA}\"]"
        ),
        "{mcp}"
    );
}

// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(Build): `ap build --strict` turns warnings into errors.
// spec(PLUGIN): A plugin in the harness's own format gets the same warning for a component that the harness wouldn't load or run as written, and keeps the component, because `ap` installs such a plugin as it is.
// spec(PLUGIN under Codex): One with a `${VAR}` that Codex doesn't set, any but `${PLUGIN_ROOT}` and `${PLUGIN_DATA}`, produces a build warning that names it, and gets the text as it is.
#[test]
fn a_plugin_in_the_harness_s_own_format_gets_the_warnings_of_a_rendered_one() {
    let line = "PLUGIN ./tools";
    let hook = r#"{"type": "command", "command": "./stop.sh"}"#;
    let codex_servers = r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json", "mcpServers": {
        "notes": {"type": "stdio", "command": "node", "args": ["${PLUGIN_ROOT}/a"], "env": {"KEY": "${KEY}"}},
        "below": {"type": "stdio", "command": "node", "cwd": "${PLUGIN_ROOT}/${KEY}"},
        "root": {"type": "stdio", "command": "node", "cwd": "${PLUGIN_ROOT}"},
        "events": {"type": "sse", "url": "https://events.example.com/sse"}}}"#;
    let claude_hooks = format!(
        r#"{{"hooks": {{"Stop": [{{"hooks": [{hook}]}}],
            "Interrupt": [{{"hooks": [{hook}]}}, {{"hooks": [{hook}]}}]}}}}"#
    );
    let antigravity_servers = r#"{"mcpServers": {"notes": {"command": "${PLUGIN_ROOT}/serve", "env": {"KEY": "${KEY}"}}}}"#;
    let antigravity_hooks = format!(
        r#"{{"tidy": {{"Notification": [{hook}], "Stop": [{hook}, {{"type": "http", "url": "https://example.com"}}],
            "PreToolUse": [{{"matcher": "run_command", "hooks": [
                {{"command": "./check.sh", "if": "Bash(git push *)"}}]}}]}}}}"#
    );
    let subagent = "---\nname: self\ndescription: Works.\n---\n\nWork.\n";
    type Write = fn(&Path, &str);
    type Files<'a> = &'a [(&'a str, &'a str)];
    // The harness, its own format, where it goes, the files that the harness
    // doesn't take as written, and why.
    let cases: [(&str, Write, String, Files, &[&str]); 3] = [
        (
            "codex:0.171.0",
            agent_plugin,
            format!("{CODEX_PLUGINS}/tools/local"),
            &[("mcp.json", codex_servers)],
            &[
                "Codex expands no `${KEY}` in a plugin's MCP server, so the plugin `tools`'s MCP \
                 server `notes` gets it as it is",
                "Codex expands no `${KEY}` in a plugin's MCP server, so the plugin `tools`'s MCP \
                 server `below` gets it as it is",
                "Codex has no `sse` transport, and `ap` keeps the plugin `tools`'s MCP server \
                 `events` as written",
            ],
        ),
        (
            "claude",
            |dir, name| claude_plugin(dir, Some(name)),
            claude_at(1, "tools"),
            &[("hooks/hooks.json", &claude_hooks)],
            &[
                "Claude Code never fires `Interrupt`, and `ap` keeps the plugin `tools`'s hooks on \
                 it as written",
            ],
        ),
        (
            "antigravity:1.5.30",
            antigravity_plugin,
            format!("{ANTIGRAVITY_PLUGINS}/tools"),
            &[
                ("mcp_config.json", antigravity_servers),
                ("hooks.json", &antigravity_hooks),
                ("agents/self.md", subagent),
            ],
            &[
                "Antigravity expands no `${PLUGIN_ROOT}` where the plugin `tools`'s MCP server \
                 `notes` has it, so the server gets it as it is",
                "Antigravity loads no subagent with the name of one of its own, and `ap` keeps the \
                 plugin `tools`'s subagent `self` as written",
                "Antigravity never fires `Notification`, and `ap` keeps the plugin `tools`'s hooks \
                 on it as written",
                "Antigravity has no `http` hooks, and `ap` keeps the plugin `tools`'s `http` hooks \
                 on `Stop` as written",
                "Antigravity ignores a hook's `if`, and `ap` keeps the plugin `tools`'s \
                 `PreToolUse` hooks with the `if` `Bash(git push *)` as written",
            ],
        ),
    ];
    for (agent, write, at, files, warnings) in cases {
        let scratch = Scratch::new(&format!("plugin-own-warnings-{}", &agent[..5]));
        let agentfile = format!("AGENT {agent}\nOS minimal\n{line}\nENV KEY val\n");
        let dir = scratch.project("notes", &agentfile);
        let tools = dir.join("tools");
        write(&tools, "tools");
        // With nothing that the harness doesn't take, it has no warning.
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "", "{agent}");

        for (file, text) in files {
            fs::create_dir_all(tools.join(file).parent().unwrap()).unwrap();
            fs::write(tools.join(file), text).unwrap();
        }
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(1), "{agent}");
        let said: String = (warnings.iter())
            .map(|warning| format!("Agentfile:3: {warning}\n"))
            .collect();
        assert_eq!(stderr(&output), said);

        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(
            stderr(&output),
            said.replace("Agentfile:3: ", "Agentfile:3: warning: ")
        );
        // Each file is as its author wrote it.
        let found = plugin_files(&scratch, "notes", line, &at);
        for (file, text) in files {
            assert_eq!(file_text(&found, file), *text, "{agent}: {file}");
        }
    }
}

// spec(PLUGIN under Codex): Codex expands no `${VAR}` in the `.mcp.json` of a plugin with `.codex-plugin/plugin.json`, so there `ap` writes, in a stdio server's `args` and `env`, the plugin's directory in the guest in place of `${PLUGIN_ROOT}`, and in place of `${PLUGIN_DATA}` the data directory that Codex gives the plugin's hooks, `~/.codex/plugins/data/<plugin>-ap`.
#[test]
fn a_codex_plugin_with_a_hook_gets_its_directories_in_its_servers() {
    let scratch = Scratch::new("plugin-codex-variables");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\nENV KEY val\n",
    );
    let tools = dir.join("tools");
    claude_plugin(&tools, Some("tools"));
    fs::remove_dir_all(tools.join("commands")).unwrap();
    plugin_hooks(&tools, &["Stop"]);
    fs::write(
        tools.join(".mcp.json"),
        r#"{"mcpServers": {"notes": {"command": "node",
            "args": ["${CLAUDE_PLUGIN_ROOT}/server.js", "--db=${CLAUDE_PLUGIN_DATA}/db"],
            "env": {"ROOT": "${CLAUDE_PLUGIN_ROOT}", "DATA": "${CLAUDE_PLUGIN_DATA}",
                "KEY": "${KEY}"}}}}"#,
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // Only the variable that Codex doesn't set is left as it is.
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex expands no `${KEY}` in a plugin's MCP server, so the \
         plugin `tools`'s MCP server `notes` gets it as it is\n"
    );
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert!(found.contains_key(".codex-plugin/plugin.json"), "{found:?}");
    let data = "/home/agent/.codex/plugins/data/tools-ap";
    assert_eq!(
        file_text(&found, ".mcp.json"),
        format!(
            "{{\n  \"mcpServers\": {{\n    \"notes\": {{\n      \"command\": \"node\",\n      \
             \"args\": [\"{at}/server.js\", \"--db={data}/db\"],\n      \"env\": {{\"DATA\": \
             \"{data}\", \"KEY\": \"${{KEY}}\", \"ROOT\": \"{at}\"}},\n      \"cwd\": \".\"\n    \
             }}\n  }}\n}}\n"
        )
    );
}

// spec(PLUGIN under Codex): `ap build` makes the data directory of a plugin with `.codex-plugin/plugin.json`, empty, in the image, and the agent owns it, because Codex makes one only for a plugin with a root `plugin.json`.
#[test]
fn a_codex_plugin_with_codex_s_manifest_gets_a_data_directory() {
    let scratch = Scratch::new("plugin-codex-data");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./hooked\nPLUGIN ./named\nPLUGIN ./plain\n",
    );
    // One has a hook, and the next a server that names a variable by a key.
    // The last has neither, so it gets a root `plugin.json`.
    let plugins = ["hooked", "named", "plain"];
    for name in plugins {
        let plugin = dir.join(name);
        fs::create_dir_all(plugin.join(".codex-plugin")).unwrap();
        let manifest = format!("{{\"name\": \"{name}\"}}\n");
        fs::write(plugin.join(".codex-plugin/plugin.json"), manifest).unwrap();
        let by_name = match name {
            "named" => r#", "env_vars": ["HOME"]"#,
            _ => "",
        };
        let servers = format!(r#"{{"mcpServers": {{"{name}": {{"command": "cat"{by_name}}}}}}}"#);
        fs::write(plugin.join(".mcp.json"), servers).unwrap();
    }
    plugin_hooks(&dir.join("hooked"), &["Stop"]);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let manifests = plugins.map(|name| {
        let at = format!("{CODEX_PLUGINS}/{name}/local");
        let files = plugin_files(&scratch, "notes", &format!("PLUGIN ./{name}"), &at);
        files.contains_key(".codex-plugin/plugin.json")
    });
    assert_eq!(manifests, [true, true, false]);

    let image = layer_image(&scratch, "notes", "harness configuration");
    let (found, owners) = common::erofs::read_image(&image);
    let data = "/home/agent/.codex/plugins/data";
    let made: Vec<&String> = (found.keys())
        .filter(|path| path.starts_with(&format!("{data}/")))
        .collect();
    assert_eq!(
        made,
        [&format!("{data}/hooked-ap"), &format!("{data}/named-ap")]
    );
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    for path in made {
        assert_eq!(found[path], common::erofs::Entry::Dir(0o755), "{path}");
        assert_eq!(owners[path], agent, "{path}");
    }
}

// spec(PLUGIN across harnesses): In a plugin read from `.codex-plugin/plugin.json`, an MCP server's `bearer_token_env_var`, `env_http_headers`, and `env_vars` name variables, and under every harness, the server gets their values from the guest environment.
// spec(PLUGIN across harnesses): A variable that `ap` can't give a server, because its name isn't a letter or `_` and then letters, digits, and `_`, or because its `source` is `remote`, produces a build warning that names the server, the key, and the variable, and the server runs without it.
// spec(PLUGIN across harnesses): As in Codex, `env` wins over `env_vars`, `env_http_headers` wins over `http_headers`, and `bearer_token_env_var` wins over both.
// spec(PLUGIN under Codex): One with such a server gets it too, because the `mcp.json` beside a root `plugin.json` has no such keys.
#[test]
fn a_codex_plugin_s_servers_keep_what_they_name_by_variable() {
    let scratch = Scratch::new("plugin-by-name");
    let dir = scratch.project("notes", "AGENT claude\n");
    let tools = dir.join("tools");
    fs::create_dir_all(tools.join(".codex-plugin")).unwrap();
    fs::write(
        tools.join(".codex-plugin/plugin.json"),
        "{\"name\": \"tools\"}\n",
    )
    .unwrap();
    let servers = |local: &str| {
        let servers = format!(
            r#"{{"mcpServers": {{
                "docs": {{"url": "https://example.com/mcp", "bearer_token_env_var": "DOCS_TOKEN",
                    "http_headers": {{"X-Tenant": "t", "x-key": "old", "authorization": "old"}},
                    "env_http_headers": {{"X-Key": "KEY", "AUTHORIZATION": "KEY"}}}},
                "local": {{"command": "node", "env": {{"MODE": "fast"}}, "env_vars": {local}}}
            }}}}"#
        );
        fs::write(tools.join(".mcp.json"), servers).unwrap();
    };
    let build = |agent: &str, flags: &[&str]| {
        let lines = "OS minimal\nNETWORK +example.com\nENV KEY k\nENV DOCS_TOKEN t\n";
        let agentfile = format!("AGENT {agent}\n{lines}PLUGIN ./tools\n");
        scratch.write_agentfile(&dir, &agentfile);
        let output = scratch.ap(&dir, &[&["build"], flags].concat());
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stderr(&output)
    };
    // What the harness's file has for a server's key.
    let has = |agent: &str, server: &str, key: &str, expected: &str| {
        let text = match agent {
            "opencode:2.5.1" => configured(&scratch, "notes", OPENCODE_MCP).unwrap(),
            _ => {
                let (at, file) = match agent {
                    "claude" => (claude_at(1, "tools"), ".mcp.json"),
                    "codex:0.171.0" => (format!("{CODEX_PLUGINS}/tools/local"), ".mcp.json"),
                    _ => (format!("{ANTIGRAVITY_PLUGINS}/tools"), "mcp_config.json"),
                };
                file_text(
                    &plugin_files(&scratch, "notes", "PLUGIN ./tools", &at),
                    file,
                )
            }
        };
        let file = extensions::json::parse(&text).unwrap();
        let servers = match file.get("mcp") {
            Some(mcp) => mcp.get("servers"),
            None => file.get("mcpServers"),
        };
        let found = servers.unwrap().get(server).unwrap().get(key);
        let expected = extensions::json::parse(expected).unwrap();
        assert_eq!(found, Some(&expected), "{agent}: {server}: {key}");
    };
    // The name of a stdio server's environment in each harness's file.
    let harnesses = [
        ("claude", "env"),
        ("antigravity:1.5.30", "env"),
        ("opencode:2.5.1", "environment"),
        ("codex:0.171.0", "env"),
    ];

    // Claude Code, and the adapters of Antigravity and OpenCode, read a `${VAR}`
    // from the guest environment, except that Claude Code and Antigravity each
    // put the plugin's directory in place of their own name for it. No name is
    // written as another harness's.
    servers(r#"["KEY", "MODE", "PLUGIN_ROOT", "CLAUDE_PLUGIN_ROOT"]"#);
    for (agent, env) in &harnesses[..3] {
        build(agent, &["--strict"]);
        has(
            agent,
            "docs",
            "headers",
            r#"{"Authorization": "Bearer ${DOCS_TOKEN}", "X-Key": "${KEY}", "X-Tenant": "t"}"#,
        );
        has(
            agent,
            "local",
            env,
            r#"{"CLAUDE_PLUGIN_ROOT": "${CLAUDE_PLUGIN_ROOT}", "KEY": "${KEY}", "MODE": "fast",
                "PLUGIN_ROOT": "${PLUGIN_ROOT}"}"#,
        );
    }

    // Codex expands no `${VAR}`, and has these keys only in this file.
    let codex = "codex:0.171.0";
    build(codex, &["--strict"]);
    let at = format!("{CODEX_PLUGINS}/tools/local");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert!(!found.contains_key("plugin.json"), "{found:?}");
    assert!(found.contains_key(".codex-plugin/plugin.json"), "{found:?}");
    has(codex, "docs", "bearer_token_env_var", r#""DOCS_TOKEN""#);
    has(codex, "docs", "env_http_headers", r#"{"X-Key": "KEY"}"#);
    has(codex, "docs", "http_headers", r#"{"X-Tenant": "t"}"#);
    let named = r#"["CLAUDE_PLUGIN_ROOT", "KEY", "PLUGIN_ROOT"]"#;
    has(codex, "local", "env_vars", named);
    has(codex, "local", "env", r#"{"MODE": "fast"}"#);

    // A text that Codex wouldn't expand stays one, with its warning.
    servers(r#"["KEY"], "args": ["${KEY}"]"#);
    assert_eq!(
        build(codex, &[]),
        "Agentfile:6: warning: Codex expands no `${KEY}` in a plugin's MCP server, so the plugin \
         `tools`'s MCP server `local` gets it as it is\n"
    );

    servers(r#"["MY-KEY", {"name": "KEY", "source": "remote"}, "MY-KEY"]"#);
    for (agent, env) in harnesses {
        let warnings: String = (["MY-KEY", "KEY"].iter())
            .map(|variable| {
                format!(
                    "Agentfile:6: warning: `ap` can't give the plugin `tools`'s MCP server `local` \
                     the variable `{variable}` that its `env_vars` names, so the server runs \
                     without it\n"
                )
            })
            .collect();
        assert_eq!(build(agent, &[]), warnings, "{agent}");
        has(agent, "local", env, r#"{"MODE": "fast"}"#);
    }
    // Codex was the last.
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    assert!(!file_text(&found, ".mcp.json").contains("env_vars"));
}

// spec(PLUGIN): When `ap` renders a plugin, it leaves out an MCP server that the plugin turns off, which a plugin read from `.codex-plugin/plugin.json` does with `enabled` set to false, and an Antigravity plugin with `disabled` set to true.
#[test]
fn a_server_that_a_plugin_turns_off_is_left_out() {
    let scratch = Scratch::new("plugin-server-off");
    let dir = scratch.project("notes", "AGENT claude\n");
    let codex = dir.join("codex");
    fs::create_dir_all(codex.join(".codex-plugin")).unwrap();
    fs::write(
        codex.join(".codex-plugin/plugin.json"),
        "{\"name\": \"codex\"}\n",
    )
    .unwrap();
    let servers = r#"{"mcpServers": {
        "codex-on": {"command": "cat", "enabled": true},
        "codex-off": {"command": "cat", "enabled": false}
    }}"#;
    fs::write(codex.join(".mcp.json"), servers).unwrap();
    let gemini = dir.join("gemini");
    antigravity_plugin(&gemini, "gemini");
    fs::remove_dir_all(gemini.join("agents")).unwrap();
    let servers = r#"{"mcpServers": {
        "gemini-on": {"command": "cat", "disabled": false},
        "gemini-off": {"command": "cat", "disabled": true}
    }}"#;
    fs::write(gemini.join("mcp_config.json"), servers).unwrap();

    let build = |agent: &str| {
        let lines = "OS minimal\nPLUGIN ./codex\nPLUGIN ./gemini\n";
        scratch.write_agentfile(&dir, &format!("AGENT {agent}\n{lines}"));
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    };
    let installed = |plugin: &str, at: &str, file: &str| {
        let found = plugin_files(&scratch, "notes", &format!("PLUGIN ./{plugin}"), at);
        file_text(&found, file)
    };
    let only_on = |plugin: &str, text: &str| {
        assert!(text.contains(&format!("\"{plugin}-on\"")), "{text}");
        assert!(!text.contains(&format!("{plugin}-off")), "{text}");
    };

    build("claude");
    for plugin in ["codex", "gemini"] {
        let at = claude_at(1, plugin);
        only_on(plugin, &installed(plugin, &at, ".mcp.json"));
    }
    build("codex:0.171.0");
    for plugin in ["codex", "gemini"] {
        let at = format!("{CODEX_PLUGINS}/{plugin}/local");
        only_on(plugin, &installed(plugin, &at, "mcp.json"));
    }
    build("opencode:2.5.1");
    let text = configured(&scratch, "notes", OPENCODE_MCP).unwrap();
    only_on("codex", &text);
    only_on("gemini", &text);
    build("antigravity:1.5.30");
    let at = format!("{ANTIGRAVITY_PLUGINS}/codex");
    only_on("codex", &installed("codex", &at, "mcp_config.json"));
    // Antigravity gets its own plugin as it is, and reads `disabled` itself.
    let at = format!("{ANTIGRAVITY_PLUGINS}/gemini");
    assert_eq!(installed("gemini", &at, "mcp_config.json"), servers);
}

// spec(PLUGIN under Codex): A plugin rendered for Codex whose name a root `plugin.json` can't have is an error that names it.
#[test]
fn a_plugin_whose_name_codex_can_t_take_fails_for_codex() {
    let scratch = Scratch::new("plugin-codex-name");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n");
    claude_plugin(&dir.join("tools"), Some("My_Tools"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`My_Tools`"), "{message}");
    assert!(message.contains("root `plugin.json`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    // Claude Code takes the name.
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

// spec(PLUGIN): | Agent Plugins 1.0 | `plugin.json` at the plugin root, with `$schema` set to `https://agent-plugins.org/schemas/1.0.0/plugin.schema.json` | none |
#[test]
fn an_agent_plugins_plugin_is_one_plugin_and_never_a_marketplace() {
    let scratch = Scratch::new("plugin-portable-no-market");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    agent_plugin(&dir.join("tools"), "tools");
    // A `marketplace.json` beside its manifest doesn't make it one.
    fs::write(
        dir.join("tools/marketplace.json"),
        "{\"name\": \"mine\", \"owner\": {\"name\": \"Me\"}, \"plugins\": \
         [{\"name\": \"tools\", \"source\": \"./\"}]}\n",
    )
    .unwrap();
    for (harness, at) in [
        ("claude", claude_at(1, "tools")),
        ("codex:0.171.0", format!("{CODEX_PLUGINS}/tools/local")),
    ] {
        let agentfile = format!("AGENT {harness}\nOS minimal\nPLUGIN ./tools\n");
        scratch.write_agentfile(&dir, &agentfile);
        scratch.build(&dir, &[]);
        let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
        assert!(found.contains_key("skills/lint/SKILL.md"), "{found:?}");

        let named = agentfile.replace("./tools", "./tools tools");
        scratch.write_agentfile(&dir, &named);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{harness}");
        let message = stderr(&output);
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        assert!(message.contains("isn't a marketplace"), "{message}");
    }
    // Another `$schema` makes it no plugin of this format.
    let manifest = dir.join("tools/plugin.json");
    let other = fs::read_to_string(&manifest)
        .unwrap()
        .replace("1.0.0", "2.0.0");
    fs::write(&manifest, other).unwrap();
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("2.0.0"), "{}", stderr(&output));
}

// spec(PLUGIN under Claude Code): A plugin rendered for Claude Code whose name `.claude-plugin/plugin.json` can't have, such as one with a space, is an error that names it.
#[test]
fn a_plugin_whose_name_claude_code_cant_take_fails_under_claude() {
    let scratch = Scratch::new("plugin-claude-name");
    let dir = scratch.project(
        "notes",
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN ./tools\n",
    );
    antigravity_plugin(&dir.join("tools"), "my tools");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(
        message.ends_with(
            "the plugin `my tools` has a name that `.claude-plugin/plugin.json` can't have, \
             which Claude Code needs: one with no whitespace, `@`, `:`, `/`, `\\`, control \
             character, or character that changes the direction of text\n"
        ),
        "{message}"
    );
}

// spec(PLUGIN): A plugin that ships several manifests is read from the one native to the target harness, then from Agent Plugins 1.0, then from the others in table order.
#[test]
fn a_plugin_with_several_manifests_is_read_from_the_harness_s_own_first() {
    let scratch = Scratch::new("plugin-manifests");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    let tools = dir.join("tools");
    agent_plugin(&tools, "agent");
    fs::create_dir_all(tools.join(".claude-plugin")).unwrap();
    fs::write(
        tools.join(".claude-plugin/plugin.json"),
        "{\"name\": \"claude\"}\n",
    )
    .unwrap();
    fs::create_dir_all(tools.join(".codex-plugin")).unwrap();
    fs::write(
        tools.join(".codex-plugin/plugin.json"),
        "{\"name\": \"codex\"}\n",
    )
    .unwrap();
    let manifest = |agentfile: &str, at: &str, path: &str| {
        scratch.write_agentfile(&dir, agentfile);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", at);
        file_text(&found, path)
    };
    let claude = "AGENT claude\nOS minimal\nPLUGIN ./tools\n";
    let claude_manifest = ".claude-plugin/plugin.json";
    // Claude Code's own.
    assert_eq!(
        manifest(claude, &claude_at(1, "claude"), claude_manifest),
        "{\"name\": \"claude\"}\n"
    );
    // Codex's own, which is Agent Plugins 1.0.
    let codex = "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n";
    let codex_at = format!("{CODEX_PLUGINS}/agent/local");
    assert!(manifest(codex, &codex_at, "plugin.json").contains("\"agent\""));
    // Without Claude Code's, Claude Code gets Agent Plugins 1.0's.
    fs::remove_dir_all(tools.join(".claude-plugin")).unwrap();
    assert_eq!(
        manifest(claude, &claude_at(1, "agent"), claude_manifest),
        "{\n  \"name\": \"agent\"\n}\n"
    );
    // Without that either, Codex's compatibility manifest is next.
    fs::remove_file(tools.join("plugin.json")).unwrap();
    assert_eq!(
        manifest(claude, &claude_at(1, "codex"), claude_manifest),
        "{\n  \"name\": \"codex\"\n}\n"
    );
}

// spec(PLUGIN): A plugin's skill may share its name with one from another plugin or from `SKILL`, because the harness shows it as `<plugin>:<name>`.
#[test]
fn a_plugin_s_skill_may_share_its_name_with_another_line_s() {
    for harness in ["claude", "codex:0.171.0", "antigravity:1.5.30"] {
        let scratch = Scratch::new(&format!("plugin-skill-shared-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nSKILL ./lint\nPLUGIN ./tools\nPLUGIN ./more\n"),
        );
        skill(&dir.join("lint"));
        for name in ["tools", "more"] {
            let plugin = dir.join(name);
            claude_plugin(&plugin, Some(name));
            fs::remove_file(plugin.join(".mcp.json")).unwrap();
        }
        // The command `hello` of each, which only Claude Code has, shares its
        // name too.
        let output = scratch.ap(&dir, &["build"]);
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{harness}: {message}");
    }
}

// spec(PLUGIN under Claude Code): Under `AGENT claude`, a plugin's command or subagent may share its name with one from another plugin or from `SKILL`, because Claude Code shows each as `<plugin>:<name>`.
// spec(PLUGIN under Claude Code): Under `AGENT claude`, a plugin's MCP server may share its name with one from another plugin or from `MCP`, because Claude Code shows it as `plugin:<plugin>:<name>`.
#[test]
fn claude_code_shows_a_plugin_s_components_after_its_plugin() {
    let scratch = Scratch::new("plugin-claude-shared");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\n\
         SKILL ./hello\n\
         SKILL ./helper\n\
         PLUGIN ./tools\n\
         PLUGIN ./more\n\
         MCP ./servers\n\
         ENV NOTES_ROOT /notes\n\
         ENV NOTES_TOKEN tok\n",
    );
    skill(&dir.join("hello"));
    skill(&dir.join("helper"));
    for name in ["tools", "more"] {
        let plugin = dir.join(name);
        claude_plugin(&plugin, Some(name));
        fs::create_dir_all(plugin.join("agents")).unwrap();
        fs::write(
            plugin.join("agents/helper.md"),
            "---\nname: helper\ndescription: Helps.\n---\n\nHelp.\n",
        )
        .unwrap();
    }
    mcp_source(&dir.join("servers"), ".mcp.json", NOTES_MCP);
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    // A server from `MCP` that Claude Code shows by the name of a plugin's
    // is an error.
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        &NOTES_MCP.replace("\"notes\"", "\"plugin:tools:notes\""),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "Agentfile:7: an MCP server named `plugin:tools:notes` comes from line 5 too\n"
    );
}

// spec(PLUGIN): Two plugins with the same name, from one `PLUGIN` instruction or several, are an error.
// spec(PLUGIN under Codex): Under `AGENT codex`, a plugin's MCP server sharing its name with one from another plugin or from `MCP` is an error, because Codex shows it by its name alone.
#[test]
fn two_components_shown_by_one_name_fail_and_so_do_two_plugins() {
    let scratch = Scratch::new("plugin-twice");
    // The skill `lint` comes from three lines, each by a name of its own.
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\n\
         SKILL ./lint\n\
         PLUGIN ./tools\n\
         PLUGIN ./more\n\
         MCP ./servers\n",
    );
    skill(&dir.join("lint"));
    agent_plugin(&dir.join("tools"), "tools");
    agent_plugin(&dir.join("more"), "more");
    mcp_source(&dir.join("servers"), "mcp.json", NOTES_PLUGINS_MCP);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "Agentfile:5: an MCP server named `notes` comes from line 4 too\n\
         Agentfile:6: an MCP server named `notes` comes from line 4 too\n"
    );
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // Two plugins with one name, whatever their components, fail too.
    scratch.write_agentfile(
        &dir,
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./one\nPLUGIN ./two\n",
    );
    agent_plugin(&dir.join("one"), "tools");
    agent_plugin(&dir.join("two"), "tools");
    rename_components(&dir.join("two"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(
        message.starts_with("Agentfile:4: a plugin named `tools`"),
        "{message}"
    );
    assert!(message.contains("line 3"), "{message}");

    // So do two from one line.
    scratch.write_agentfile(
        &dir,
        "AGENT claude\nOS minimal\nPLUGIN ./market tools tools\n",
    );
    marketplace(&dir.join("market"), "claude");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let twice = "Agentfile:3: a plugin named `tools` comes from line 3 too";
    assert!(message.contains(twice), "{message}");
}

// spec(PLUGIN under Codex): Under `AGENT codex`, a plugin's MCP server named `ap` fails the build in every tier, and the error names the server, its plugin, and its line, because `ap`'s own server has that name.
// spec(PLUGIN under Claude Code): Under `AGENT claude`, a plugin's MCP server named `ap` is installed, because Claude Code shows it as `plugin:<plugin>:ap`.
#[test]
fn a_plugin_s_mcp_server_named_ap_fails_only_under_codex() {
    let error = "Agentfile:3: the MCP server `ap` in the plugin `tools` has the name of \
                 `ap`'s own MCP server";
    for (tier, os) in TIERS {
        let scratch = Scratch::new(&format!("plugin-server-ap-{tier}"));
        let agentfile = format!("AGENT codex:0.171.0\n{os}\nPLUGIN ./tools\n");
        let dir = scratch.project("notes", &agentfile);
        agent_plugin(&dir.join("tools"), "tools");
        let file = dir.join("tools/mcp.json");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("\"notes\"", "\"ap\"")).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{os}");
        let message = stderr(&output);
        assert!(message.starts_with(error), "{os}: {message}");
        assert_eq!(message.lines().count(), 1, "{os}: {message}");
    }

    let scratch = Scratch::new("plugin-server-ap-claude");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nPLUGIN ./tools\n");
    claude_plugin(&dir.join("tools"), Some("tools"));
    let file = dir.join("tools/.mcp.json");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, text.replace("\"notes\"", "\"ap\"")).unwrap();
    scratch.build(&dir, &[]);
    let at = claude_at(1, "tools");
    let found = plugin_files(&scratch, "notes", "PLUGIN ./tools", &at);
    let servers = file_text(&found, ".mcp.json");
    assert!(servers.contains("\"ap\""), "{servers}");
}

/// Writes the Claude Code plugin `tools` at `dir`, as [`claude_plugin`] does,
/// with fields that OpenCode can't take: what a command allows and takes, a
/// `model` with no provider, and a subagent's color. It has a hook, an output
/// style, and a command in the manifest too.
pub(super) fn rich_plugin(dir: &Path) {
    claude_plugin(dir, Some("tools"));
    let files = [
        (
            ".claude-plugin/plugin.json",
            r#"{"name": "tools", "commands": {
  "hello": {"source": "./commands/hello.md", "argumentHint": "[who]"},
  "about": {"content": "Say what `tools` does.", "description": "Says what it is.", "model": "anthropic/claude-haiku-5-5"}
}}"#,
        ),
        (
            "commands/hello.md",
            "---\ndescription: Says hello.\nargument-hint: <name>\nallowed-tools: Read, Bash(git:*)\nmodel: sonnet\ncontext:\n---\nSay hello to $ARGUMENTS on !`date`.\n",
        ),
        (
            "skills/lint/SKILL.md",
            "---\nname: lint\ndescription: Lints the code.\nallowed-tools: Read\nmodel: opus\ndisallowed-tools: Bash\nlicense: MIT\nauthor: us\n---\n\nRun the linter.\n",
        ),
        (
            "agents/review.md",
            "---\nname: reviewer\ndescription: Reviews.\nmodel: inherit\ncolor: blue\ntools: Read, Bash(git:*), KillShell, mcp__plugin_tools_notes__add, mcp__*\ndisallowedTools: Write, KillShell, mcp__plugin_other_notes__add\n---\nReview it.\n",
        ),
        (
            "agents/deep/look.md",
            "---\ndescription: Looks.\nmodel: openai/gpt-6#high\n---\nLook.\n",
        ),
        (
            "hooks/hooks.json",
            r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "true"}]}]}}"#,
        ),
        ("output-styles/terse.md", "Be terse.\n"),
        (
            ".mcp.json",
            r#"{"mcpServers": {
  "notes": {"command": "./server.sh", "args": ["${CLAUDE_PLUGIN_DATA}/notes", "${WHERE:-here}"], "env": {"ROOT": "${CLAUDE_PLUGIN_ROOT}"}},
  "docs": {"type": "http", "url": "https://mcp.example.com/mcp"},
  "old": {"type": "sse", "url": "https://old.example.com/sse"}
}}"#,
        ),
    ];
    for (file, text) in files {
        fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
        fs::write(dir.join(file), text).unwrap();
    }
}

// In T2, real Claude Code gives a plugin's server the guest's value of a
// variable. This checks that `ap build` leaves the reference to it.
// spec(PLUGIN): `ap` writes each component's fields as its plugin sets them, such as a command's `model` and allowed tools, a skill's or subagent's `model`, and an MCP server's `env`.
// spec(PLUGIN): `MODEL`, `EFFORT`, `MODE`, `ENV`, and `SECRET` don't change them, and a `${VAR}` in a server still resolves as [MCP](#mcp) says.
#[test]
fn a_plugin_s_fields_are_written_as_it_sets_them_whatever_the_agent_s_are() {
    let scratch = Scratch::new("plugin-fields");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    rich_plugin(&dir.join("tools"));
    // One that Claude Code gets rendered, and one that Codex does too.
    let skill = "---\nname: fmt\ndescription: Formats.\nmodel: haiku\n---\n\nFormat.\n";
    let env = r#""env": {"LEVEL": "${LEVEL}", "MODEL": "small", "TOKEN": "${TOKEN}"}"#;
    let portable = dir.join("portable");
    agent_plugin(&portable, "portable");
    let native = dir.join("native");
    antigravity_plugin(&native, "native");
    for (plugin, name, file) in [
        (&portable, "portable", "mcp.json"),
        (&native, "native", "mcp_config.json"),
    ] {
        fs::rename(plugin.join("skills/lint"), plugin.join("skills/fmt")).unwrap();
        fs::write(plugin.join("skills/fmt/SKILL.md"), skill).unwrap();
        let servers = fs::read_to_string(plugin.join(file)).unwrap();
        // Codex shows a server by its name alone, and starts only a bare
        // command or a file in the plugin.
        let servers = (servers.replace("\"command\":", &format!("{env}, \"command\":")))
            .replace("\"notes\"", &format!("\"{name}\""))
            .replace("\"/bin/sh\"", "\"sh\"");
        fs::write(plugin.join(file), servers).unwrap();
    }
    let subagent = "---\nname: reviewer\ndescription: Reviews.\nmodel: pro\n---\n\nReview.\n";
    fs::write(native.join("agents/review.md"), subagent).unwrap();

    let own = "MODEL opus\nEFFORT low\nMODE ask\nNETWORK +\nENV LEVEL 7\nENV MODEL large\n\
               SECRET TOKEN @api.example.com\n";
    let plugins = ["tools", "portable", "native"];
    for (harness, servers) in [("claude", ".mcp.json"), ("codex:0.171.0", "mcp.json")] {
        let built = |lines: &str| {
            let lines = plugins.map(|name| format!("PLUGIN ./{name}\n")).concat() + lines;
            let agentfile = format!("AGENT {harness}\nOS minimal\n{lines}");
            scratch.write_agentfile(&dir, &agentfile);
            scratch.build(&dir, &[]);
            [1, 2, 3].map(|index| {
                let name = plugins[index - 1];
                let at = match harness {
                    "claude" => claude_at(1, name),
                    _ => format!("{CODEX_PLUGINS}/{name}/local"),
                };
                plugin_files(&scratch, "notes", &format!("PLUGIN ./{name}"), &at)
            })
        };
        let found = built("");
        assert_eq!(built(own), found, "{harness}");

        let [tools, portable, native] = &found;
        let mut whole = vec![(tools, "tools", "skills/lint/SKILL.md")];
        if harness == "claude" {
            whole.extend([
                (tools, "tools", "commands/hello.md"),
                (tools, "tools", "agents/review.md"),
                (tools, "tools", "agents/deep/look.md"),
                (tools, "tools", ".mcp.json"),
            ]);
            let agent = file_text(native, "agents/review.md");
            assert!(agent.contains("\nmodel: pro\n"), "{agent}");
        }
        for (files, plugin, path) in whole {
            let source = fs::read_to_string(dir.join(plugin).join(path)).unwrap();
            assert_eq!(file_text(files, path), source, "{harness}: {path}");
        }
        for (files, name) in [(portable, "portable"), (native, "native")] {
            assert_eq!(file_text(files, "skills/fmt/SKILL.md"), skill, "{harness}");
            let server = json_server(&file_text(files, servers), &["mcpServers"], name);
            let written = server.get("env").unwrap_or_else(|| panic!("{server:?}"));
            let set = extensions::json::parse(&format!("{{{env}}}")).unwrap();
            assert_eq!(Some(written), set.get("env"), "{harness}");
        }
    }
}
