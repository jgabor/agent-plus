//! Reads a plugin into the neutral model, as SPEC.md's `PLUGIN` and each
//! format's publisher say. The fixtures are the manifests that the Agent
//! Plugins 1.0.0 specification, Codex's documentation, and Claude Code's
//! documentation publish.

use std::collections::BTreeMap;
use std::io;

use agentfile::Harness;
use extensions::marketplace;
use extensions::mcp::{self, MAX_FILE};
use extensions::plugin::{
    self, ANTIGRAVITY, ANTIGRAVITY_SCHEMA, Body, CLAUDE_CODE, CODEX, Error, Format, GEMINI, Kind,
    LeftOut, Origin, Part, Plugin, Problem, ROOT,
};
use extensions::skill::{self, MAX_FRONT_MATTER};

const SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
const MCP_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";

const BOTH: [Harness; 2] = [Harness::Claude, Harness::Codex];
const ALL: [Harness; 4] = [
    Harness::Claude,
    Harness::Codex,
    Harness::Antigravity,
    Harness::OpenCode,
];

/// A source's files, by path.
struct Source(BTreeMap<String, Vec<u8>>);

impl Source {
    fn new(files: &[(&str, &str)]) -> Source {
        Source(
            files
                .iter()
                .map(|(path, text)| (path.to_string(), text.as_bytes().to_vec()))
                .collect(),
        )
    }

    fn with(mut self, path: &str, text: &str) -> Source {
        self.0.insert(path.to_string(), text.as_bytes().to_vec());
        self
    }

    fn read(&self, target: Harness) -> Result<Plugin, Error> {
        plugin::read(
            "source",
            self.0.keys().map(String::as_str),
            target,
            |path| match self.0.get(path) {
                Some(bytes) => Ok(&bytes[..]),
                None => panic!("read a file the source doesn't have: {path}"),
            },
        )
    }

    fn plugin(&self, target: Harness) -> Plugin {
        self.read(target).unwrap_or_else(|e| panic!("{e}"))
    }

    /// The problem with the file at `path`, for each target.
    fn problem(&self, path: &str) -> Problem {
        let problems: Vec<Problem> = BOTH
            .iter()
            .map(|target| match self.read(*target) {
                Err(Error::Invalid {
                    path: found,
                    problem,
                }) => {
                    assert_eq!(found, path, "{problem:?}");
                    problem
                }
                other => panic!("expected a problem in {path}, got {other:?}"),
            })
            .collect();
        assert_eq!(problems[0], problems[1]);
        problems[0].clone()
    }
}

fn skill(name: &str) -> String {
    format!("---\nname: {name}\ndescription: Does {name}.\n---\nBody.\n")
}

fn root(name: &str) -> String {
    format!(r#"{{"$schema": "{SCHEMA}", "name": "{name}"}}"#)
}

fn named(name: &str) -> String {
    format!(r#"{{"name": "{name}"}}"#)
}

fn names(plugin: &Plugin) -> BTreeMap<&'static str, Vec<String>> {
    BTreeMap::from([
        (
            "skills",
            plugin.skills.iter().map(|s| s.name.clone()).collect(),
        ),
        (
            "commands",
            plugin.commands.iter().map(|c| c.name.clone()).collect(),
        ),
        (
            "agents",
            plugin.agents.iter().map(|a| a.name.clone()).collect(),
        ),
        (
            "hooks",
            plugin.hooks.iter().map(|h| h.event.clone()).collect(),
        ),
        (
            "servers",
            plugin.servers.iter().map(|s| s.name.clone()).collect(),
        ),
    ])
}

fn listed(pairs: &[(&'static str, &[&str])]) -> BTreeMap<&'static str, Vec<String>> {
    let mut all: BTreeMap<&'static str, Vec<String>> =
        ["skills", "commands", "agents", "hooks", "servers"]
            .into_iter()
            .map(|kind| (kind, Vec::new()))
            .collect();
    for (kind, names) in pairs {
        all.insert(kind, names.iter().map(|name| name.to_string()).collect());
    }
    all
}

fn hooks_file(event: &str) -> String {
    format!(
        r#"{{"hooks": {{"{event}": [{{"hooks": [{{"type": "command", "command": "true"}}]}}]}}}}"#
    )
}

const CLAUDE_MCP: &str = r#"{"mcpServers": {"db": {"command": "node"}}}"#;

fn plugins_mcp(server: &str) -> String {
    format!(
        r#"{{"$schema": "{MCP_SCHEMA}", "mcpServers": {{"{server}": {{"type": "stdio", "command": "x"}}}}}}"#
    )
}

#[test]
fn reads_the_agent_plugins_examples() {
    let minimal = include_str!("plugin/agent-plugins-minimal.json");
    let source = Source::new(&[(ROOT, minimal)]);
    for target in BOTH {
        let plugin = source.plugin(target);
        assert_eq!(plugin.name, "minimal-plugin");
        assert_eq!(plugin.format, Format::AgentPlugins);
        assert_eq!(names(&plugin), listed(&[]));
    }

    // §6.1's reports-plugin, with the full manifest of §5.2.
    let full = include_str!("plugin/agent-plugins-full.json");
    let source = Source::new(&[
        (ROOT, full),
        ("skills/summarize/SKILL.md", &skill("summarize")),
        ("mcp.json", include_str!("mcp/agent-plugins-servers.json")),
    ]);
    for target in BOTH {
        let plugin = source.plugin(target);
        assert_eq!(plugin.name, "plugin-name");
        assert_eq!(plugin.skills[0].directory, "skills/summarize");
        assert_eq!(
            names(&plugin),
            listed(&[
                ("skills", &["summarize"]),
                (
                    "servers",
                    &["local-validator", "deployment-api", "legacy-events"]
                ),
            ])
        );
    }

    let extensions = include_str!("plugin/agent-plugins-extensions.json");
    let plugin = Source::new(&[(ROOT, extensions)]).plugin(Harness::Claude);
    assert_eq!(plugin.name, "example-plugin");
}

#[test]
fn reads_the_codex_examples() {
    let first = Source::new(&[
        (ROOT, include_str!("plugin/codex-first-plugin.json")),
        ("skills/hello/SKILL.md", &skill("hello")),
    ]);
    let plugin = first.plugin(Harness::Codex);
    assert_eq!(plugin.name, "my-first-plugin");
    assert_eq!(names(&plugin), listed(&[("skills", &["hello"])]));

    let openai = Source::new(&[
        (ROOT, include_str!("plugin/codex-openai.json")),
        ("skills/setup/SKILL.md", &skill("setup")),
        ("hooks/hooks.json", &hooks_file("SessionStart")),
        (".app.json", r#"{"apps": {}}"#),
    ]);
    let plugin = openai.plugin(Harness::Codex);
    assert_eq!(plugin.name, "my-plugin");
    // Codex loads no hooks from a root `plugin.json`.
    assert_eq!(names(&plugin), listed(&[("skills", &["setup"])]));

    // The same notes plugin in both of Codex's formats.
    let skills = ("skills/get-started/SKILL.md", skill("get-started"));
    let portable = Source::new(&[
        (ROOT, include_str!("plugin/codex-notes-plugin.json")),
        (skills.0, &skills.1),
        (
            "mcp.json",
            &format!(
                r#"{{"$schema": "{MCP_SCHEMA}", "mcpServers": {{"notes": {{"type": "streamable-http", "url": "https://example.com/mcp"}}}}}}"#
            ),
        ),
    ]);
    // Its `.mcp.json` is the one the submission page publishes, with a
    // `url` and no `type`, which Codex reads as a Streamable HTTP server.
    let codex_mcp = include_str!("mcp/codex-plugin.json");
    let legacy = Source::new(&[
        (CODEX, include_str!("plugin/codex-notes-legacy.json")),
        (skills.0, &skills.1),
        (".mcp.json", codex_mcp),
    ]);
    for (source, format) in [(portable, Format::AgentPlugins), (legacy, Format::Codex)] {
        for target in BOTH {
            let plugin = source.plugin(target);
            assert_eq!(plugin.name, "acme-notes");
            assert_eq!(plugin.format, format);
            assert_eq!(
                names(&plugin),
                listed(&[("skills", &["get-started"]), ("servers", &["notes"])])
            );
            assert_eq!(
                plugin.servers[0].transport,
                mcp::Transport::Http {
                    url: "https://example.com/mcp".to_string(),
                    headers: BTreeMap::new(),
                }
            );
        }
    }

    // Servers inline in Codex's manifest are read the same way.
    let inline = Source::new(&[(
        CODEX,
        r#"{"mcpServers": {"notes": {"url": "https://example.com/mcp"}}}"#,
    )]);
    assert_eq!(names(&inline.plugin(Harness::Codex))["servers"], ["notes"]);

    // A Claude Code plugin's `.mcp.json` is still read as Claude Code reads
    // it, which takes a `url` with no `type` for a stdio server.
    let claude = Source::new(&[
        (CLAUDE_CODE, &named("acme-notes")),
        (".mcp.json", codex_mcp),
    ]);
    for target in BOTH {
        match claude.read(target) {
            Err(Error::Mcp(mcp::Error::Invalid { path, problem, .. })) => {
                assert_eq!(path, ".mcp.json");
                assert_eq!(problem, mcp::Problem::NoType);
            }
            other => panic!("expected a problem, got {other:?}"),
        }
    }
}

#[test]
fn reads_the_claude_code_example() {
    let source = Source::new(&[
        (
            CLAUDE_CODE,
            include_str!("plugin/claude-code-deploy-tools.json"),
        ),
        ("extra-skills/audit/SKILL.md", &skill("audit")),
        ("skills/deploy/SKILL.md", &skill("deploy")),
        ("commands/status.md", "Show the status.\n"),
        (
            "commands/ignored.md",
            "The manifest replaces this folder.\n",
        ),
        ("agents/reviewer.md", "---\nname: reviewer\n---\nReview.\n"),
        ("config/extra-hooks.json", &hooks_file("PreToolUse")),
        ("hooks/hooks.json", &hooks_file("PostToolUse")),
        ("server.js", ""),
        (".lsp.json", "{}"),
        ("styles/terse.md", ""),
        ("themes/dark.json", "{}"),
        ("config/monitors.json", "[]"),
    ]);
    let plugin = source.plugin(Harness::Claude);
    assert_eq!(plugin.name, "deploy-tools");
    assert_eq!(plugin.format, Format::ClaudeCode);
    assert_eq!(
        names(&plugin),
        listed(&[
            ("skills", &["deploy", "audit"]),
            ("commands", &["status", "about"]),
            ("agents", &["reviewer"]),
            ("hooks", &["PostToolUse", "PreToolUse"]),
            ("servers", &["deploy-api"]),
        ])
    );
    let about = &plugin.commands[1];
    assert_eq!(
        about.body,
        Body::Inline("Explain what the deploy-tools plugin provides.".into())
    );
    assert_eq!(about.description.as_deref(), Some("Describe this plugin"));
    assert_eq!(
        plugin.commands[0].body,
        Body::File("commands/status.md".into(), 0)
    );
    // Its `lspServers` adds to `.lsp.json`, and its other keys replace
    // their folders, such as `themes/`.
    assert_eq!(
        left_out(&plugin),
        [
            (Part::LspServers, ".lsp.json", None),
            (Part::LspServers, CLAUDE_CODE, Some("lspServers")),
            (Part::OutputStyles, CLAUDE_CODE, Some("outputStyles")),
            (Part::Themes, CLAUDE_CODE, Some("experimental.themes")),
            (Part::Monitors, CLAUDE_CODE, Some("experimental.monitors")),
            (Part::UserConfig, CLAUDE_CODE, Some("userConfig")),
        ]
    );
}

// The checks of marketplaces prove which file each format has for one.
// spec(PLUGIN): | Claude Code | `.claude-plugin/plugin.json` | `.claude-plugin/marketplace.json` |
// spec(PLUGIN): | Codex | The Agent Plugins 1.0 `plugin.json` at the plugin root, with `.codex-plugin/plugin.json` as a fallback | `.agents/plugins/marketplace.json` |
#[test]
fn each_format_is_known_by_its_own_manifests() {
    let portable = root("p");
    let own = named("p");
    for target in ALL {
        for (path, manifest, format) in [
            (".claude-plugin/plugin.json", &own, Format::ClaudeCode),
            ("plugin.json", &portable, Format::AgentPlugins),
            (".codex-plugin/plugin.json", &own, Format::Codex),
        ] {
            let plugin = Source::new(&[(path, manifest)]).plugin(target);
            assert_eq!((&*plugin.name, plugin.format), ("p", format), "{target:?}");
        }
    }
}

// spec(PLUGIN): | Codex | The Agent Plugins 1.0 `plugin.json` at the plugin root, with `.codex-plugin/plugin.json` as a fallback | `.agents/plugins/marketplace.json` |
#[test]
fn a_plugin_with_several_manifests_is_read_from_the_targets_first() {
    let all = Source::new(&[
        (CLAUDE_CODE, &named("from-claude")),
        (ROOT, &root("from-root")),
        (CODEX, &named("from-codex")),
    ]);
    let name = |source: &Source, target| source.plugin(target).name;
    assert_eq!(name(&all, Harness::Claude), "from-claude");
    assert_eq!(name(&all, Harness::Codex), "from-root");

    // Agent Plugins comes before the others.
    let no_claude = Source::new(&[(ROOT, &root("from-root")), (CODEX, &named("from-codex"))]);
    assert_eq!(name(&no_claude, Harness::Claude), "from-root");
    let no_root = Source::new(&[
        (CLAUDE_CODE, &named("from-claude")),
        (CODEX, &named("from-codex")),
    ]);
    assert_eq!(name(&no_root, Harness::Claude), "from-claude");
    assert_eq!(name(&no_root, Harness::Codex), "from-codex");
    let only_claude = Source::new(&[(CLAUDE_CODE, &named("from-claude"))]);
    assert_eq!(name(&only_claude, Harness::Codex), "from-claude");
    let only_codex = Source::new(&[(CODEX, &named("from-codex"))]);
    assert_eq!(name(&only_codex, Harness::Claude), "from-codex");
    assert_eq!(only_codex.plugin(Harness::Claude).format, Format::Codex);

    // A root `plugin.json` that isn't Agent Plugins' is no manifest, when
    // the plugin has another.
    for text in [named("other").as_str(), "not json"] {
        let source = Source::new(&[(ROOT, text), (CODEX, &named("from-codex"))]);
        for target in BOTH {
            assert_eq!(name(&source, target), "from-codex");
        }
    }
}

// spec(PLUGIN): A plugin that ships several manifests is read from the one native to the target harness, then from Agent Plugins 1.0, then from the others in table order.
// spec(PLUGIN under Antigravity): A plugin rendered for Antigravity gets `.antigravity-plugin/plugin.json`, which Antigravity reads before a root `plugin.json` that the plugin keeps among its other files.
// spec(PLUGIN): | Antigravity | `.antigravity-plugin/plugin.json`, with `.gemini-plugin/plugin.json` and then a `plugin.json` at the plugin root whose `$schema` is `https://antigravity.google/schemas/v1/plugin.json` as fallbacks | none |
#[test]
fn an_antigravity_plugin_is_read_from_its_manifest_first_under_antigravity() {
    assert_eq!(ANTIGRAVITY, ".antigravity-plugin/plugin.json");
    assert_eq!(GEMINI, ".gemini-plugin/plugin.json");
    assert_eq!(ROOT, "plugin.json");
    assert_eq!(
        ANTIGRAVITY_SCHEMA,
        "https://antigravity.google/schemas/v1/plugin.json"
    );
    let antigravity_root = format!(r#"{{"$schema": "{ANTIGRAVITY_SCHEMA}", "name": "from-root"}}"#);
    let all = Source::new(&[
        (CLAUDE_CODE, &named("from-claude")),
        (ROOT, &root("from-root")),
        (CODEX, &named("from-codex")),
        (ANTIGRAVITY, &named("from-antigravity")),
    ]);
    let read = |source: &Source, target| {
        let plugin = source.plugin(target);
        (plugin.name, plugin.format)
    };
    assert_eq!(read(&all, Harness::Claude).0, "from-claude");
    assert_eq!(read(&all, Harness::Codex).0, "from-root");
    assert_eq!(
        read(&all, Harness::Antigravity),
        ("from-antigravity".into(), Format::Antigravity)
    );

    // Agent Plugins comes before the others, and Antigravity's comes last
    // for another harness.
    let no_antigravity = Source::new(&[(ROOT, &root("from-root")), (CODEX, &named("from-codex"))]);
    assert_eq!(read(&no_antigravity, Harness::Antigravity).0, "from-root");
    let no_root = Source::new(&[
        (CLAUDE_CODE, &named("from-claude")),
        (CODEX, &named("from-codex")),
    ]);
    assert_eq!(read(&no_root, Harness::Antigravity).0, "from-claude");
    // OpenCode has no format of its own, so Agent Plugins comes first.
    assert_eq!(read(&all, Harness::OpenCode).0, "from-root");
    assert_eq!(read(&no_root, Harness::OpenCode).0, "from-claude");
    let last = Source::new(&[
        (CODEX, &named("from-codex")),
        (ANTIGRAVITY, &named("from-antigravity")),
    ]);
    assert_eq!(read(&last, Harness::Claude).0, "from-codex");
    let only = Source::new(&[(ANTIGRAVITY, &named("from-antigravity"))]);
    for target in ALL {
        assert_eq!(
            read(&only, target),
            ("from-antigravity".into(), Format::Antigravity)
        );
    }

    // A root `plugin.json` with Antigravity's `$schema` is its manifest,
    // read after `.antigravity-plugin/plugin.json`.
    let root_only = Source::new(&[(ROOT, &antigravity_root)]);
    for target in ALL {
        assert_eq!(
            read(&root_only, target),
            ("from-root".into(), Format::Antigravity)
        );
    }
    let both = Source::new(&[
        (ROOT, &antigravity_root),
        (ANTIGRAVITY, &named("from-antigravity")),
    ]);
    for target in ALL {
        assert_eq!(
            read(&both, target),
            ("from-antigravity".into(), Format::Antigravity)
        );
    }

    // `.gemini-plugin/plugin.json` is its manifest too, read between them.
    let gemini = named("from-gemini");
    let gemini_only = Source::new(&[(GEMINI, &gemini)]);
    let gemini_and_root = Source::new(&[(GEMINI, &gemini), (ROOT, &antigravity_root)]);
    for source in [&gemini_only, &gemini_and_root] {
        for target in ALL {
            assert_eq!(
                read(source, target),
                ("from-gemini".into(), Format::Antigravity)
            );
        }
    }
    let gemini_last = Source::new(&[(GEMINI, &gemini), (ANTIGRAVITY, &named("from-antigravity"))]);
    for target in ALL {
        assert_eq!(read(&gemini_last, target).0, "from-antigravity");
    }
    // Only Antigravity reads it before another format's manifest.
    for (file, text, name) in [
        (CLAUDE_CODE, named("from-claude"), "from-claude"),
        (ROOT, root("from-root"), "from-root"),
        (CODEX, named("from-codex"), "from-codex"),
    ] {
        let source = Source::new(&[(GEMINI, &gemini), (file, &text)]);
        assert_eq!(read(&source, Harness::Antigravity).0, "from-gemini");
        for target in BOTH {
            assert_eq!(read(&source, target).0, name);
        }
    }

    // Antigravity has no marketplace manifest, so a source with only its
    // manifests holds no marketplace's file, and is one plugin. A format
    // added to `marketplace::Format` must be matched here.
    for format in [marketplace::Format::ClaudeCode, marketplace::Format::Codex] {
        let file = match format {
            marketplace::Format::ClaudeCode | marketplace::Format::Codex => format.file(),
        };
        for source in [&only, &root_only, &both, &gemini_only, &gemini_and_root] {
            assert!(!source.0.contains_key(file), "{file}");
        }
    }
}

// spec(PLUGIN): A root `plugin.json` with neither the Agent Plugins 1.0 `$schema` nor Antigravity's, in a plugin with no other manifest, is an error that names the `$schema` it has, if any.
#[test]
fn a_root_plugin_json_with_no_agent_plugins_schema_and_no_other_manifest_is_an_error() {
    let other = r#"{"$schema": "https://example.com/plugin.json", "name": "p"}"#;
    assert_eq!(
        Source::new(&[(ROOT, other)]).problem(ROOT),
        Problem::Schema(Some("https://example.com/plugin.json".into()))
    );
    assert_eq!(
        Source::new(&[(ROOT, &named("p"))]).problem(ROOT),
        Problem::Schema(None)
    );
    let older = SCHEMA.replace("1.0.0", "0.9.0");
    let message = Source::new(&[(ROOT, &format!(r#"{{"$schema": "{older}", "name": "p"}}"#))])
        .read(Harness::Codex)
        .unwrap_err()
        .to_string();
    assert!(
        message.contains(ROOT)
            && message.contains(&older)
            && message.contains(SCHEMA)
            && message.contains(ANTIGRAVITY_SCHEMA),
        "{message}"
    );
    assert_eq!(
        Source::new(&[(ROOT, "[]")]).problem(ROOT),
        Problem::NotObject
    );
}

/// An Antigravity plugin with one of each component, and a Claude Code
/// plugin's folders, which Antigravity doesn't read.
fn antigravity_plugin() -> Source {
    Source::new(&[
        (
            ANTIGRAVITY,
            r#"{"name": "ag", "version": "1.2.0", "skills": "./extra"}"#,
        ),
        ("skills/tidy/SKILL.md", &skill("tidy")),
        ("extra/more/SKILL.md", &skill("more")),
        (
            "agents/review.md",
            "---\nname: reviewer\ndescription: Reviews.\n---\nReview.\n",
        ),
        (
            "agents/deep/nested.md",
            "---\nname: nested\n---\nNot read.\n",
        ),
        ("agents/notes.txt", "Not a subagent.\n"),
        (
            "hooks.json",
            r#"{"ag": {"SessionStart": [{"type": "command", "command": "./start.sh"}],
                "PreToolUse": [{"matcher": "run_command",
                    "hooks": [{"type": "command", "command": "./check.sh"}]}]},
              "off": {"enabled": false, "Stop": [{"command": "true"}]}}"#,
        ),
        (
            "mcp_config.json",
            r#"{"mcpServers": {
                "local": {"command": "./server.sh", "args": ["${PLUGIN_ROOT}/db"],
                    "env": {"KEY": "v"}, "cwd": "./work", "timeoutSeconds": 30},
                "remote": {"serverUrl": "https://example.com/mcp",
                    "headers": {"X-Key": "k"}},
                "plain": {"url": "https://example.com/plain", "disabled": false}}}"#,
        ),
        ("rules/AGENTS.md", "Be brief.\n"),
        ("commands/hello.md", "Not read.\n"),
        (".mcp.json", "not read"),
        ("hooks/hooks.json", "not read"),
    ])
}

// spec(PLUGIN): An Antigravity plugin's skills come from `skills/` and the folders that its manifest's `skills` names, its subagents from the Markdown files directly in `agents/`, its hooks from `hooks.json`, and its MCP servers from `mcp_config.json`.
#[test]
fn an_antigravity_plugin_has_its_skills_subagents_hooks_and_servers() {
    for target in ALL {
        let plugin = antigravity_plugin().plugin(target);
        assert_eq!(plugin.format, Format::Antigravity);
        assert_eq!(plugin.version.as_deref(), Some("1.2.0"));
        assert_eq!(
            names(&plugin),
            listed(&[
                ("skills", &["tidy", "more"]),
                ("agents", &["reviewer"]),
                ("hooks", &["SessionStart", "PreToolUse"]),
                ("servers", &["local", "remote", "plain"]),
            ])
        );
        assert_eq!(plugin.agents[0].file, "agents/review.md");
        // A flat list of handlers is one group with no matcher.
        let groups: Vec<String> = (plugin.hooks.iter())
            .map(|hook| extensions::json::text(&hook.group, extensions::json::Layout::Compact))
            .collect();
        assert_eq!(
            groups,
            [
                r#"{"hooks":[{"type":"command","command":"./start.sh"}]}"#,
                r#"{"matcher":"run_command","hooks":[{"type":"command","command":"./check.sh"}]}"#,
            ]
        );
        let local = mcp::Transport::Stdio {
            command: "./server.sh".into(),
            args: vec!["${PLUGIN_ROOT}/db".into()],
            env: BTreeMap::from([("KEY".into(), "v".into())]),
            cwd: Some("./work".into()),
        };
        let remote = |url: &str, headers: &[(&str, &str)]| mcp::Transport::Http {
            url: url.into(),
            headers: (headers.iter())
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        };
        let transports: Vec<&mcp::Transport> = (plugin.servers.iter())
            .map(|server| &server.transport)
            .collect();
        assert_eq!(
            transports,
            [
                &local,
                &remote("https://example.com/mcp", &[("X-Key", "k")]),
                &remote("https://example.com/plain", &[]),
            ]
        );
        // Its rules have no place in the model.
        assert_eq!(left_out(&plugin), [(Part::Rules, "rules", None)]);
    }
}

// spec(PLUGIN): Its `name` is its directory's when its manifest has none or an empty one, and a hook in `hooks.json` that sets `enabled` to false is left out.
#[test]
fn an_antigravity_plugin_with_no_name_is_named_after_its_directory() {
    for manifest in ["{}", r#"{"name": ""}"#] {
        let source = Source::new(&[(ANTIGRAVITY, manifest), ("skills/a/SKILL.md", &skill("a"))]);
        assert_eq!(source.plugin(Harness::Antigravity).name, "source");
    }
    let off = r#"{"h": {"enabled": false, "Stop": [{"command": "true"}]}}"#;
    let plugin = Source::new(&[(ANTIGRAVITY, "{}"), ("hooks.json", off)]).plugin(Harness::Claude);
    assert!(plugin.hooks.is_empty(), "{:?}", plugin.hooks);
}

// spec(PLUGIN): A plugin rendered for Antigravity, or read from Antigravity's manifest, whose name can't be the name of a folder, such as `..`, is an error that names it, because Antigravity keeps each plugin in a folder named after it.
#[test]
fn an_antigravity_plugin_whose_name_cant_be_a_folders_is_an_error() {
    for name in ["..", ".", "a/b", "a\\b", &"x".repeat(256)] {
        let manifest = format!(r#"{{"name": {:?}}}"#, name);
        let source = Source::new(&[(ANTIGRAVITY, &manifest)]);
        for target in ALL {
            match source.read(target) {
                Err(Error::Invalid { path, problem }) => {
                    assert_eq!(path, ANTIGRAVITY);
                    assert_eq!(problem, Problem::Name(name.to_string()));
                }
                other => panic!("expected an error for {name:?}, got {other:?}"),
            }
        }
    }
    // Antigravity takes a name that isn't kebab-case, as a note.
    let source = Source::new(&[(ANTIGRAVITY, r#"{"name": "Has Space"}"#)]);
    assert_eq!(source.plugin(Harness::Antigravity).name, "Has Space");
    assert!(plugin::antigravity_name("x_y.z"));
}

// spec(PLUGIN): A subagent with no `name` in its front matter is an error that names its file, because Antigravity loads none without one.
#[test]
fn a_broken_antigravity_component_is_an_error_that_names_its_file() {
    let broken = |path: &str, text: &str| {
        let source = Source::new(&[(ANTIGRAVITY, "{}"), (path, text)]);
        match source.read(Harness::Antigravity) {
            Err(Error::Invalid {
                path: found,
                problem,
            }) => {
                assert_eq!(found, path);
                problem
            }
            Err(Error::Mcp(mcp::Error::Invalid {
                path: found,
                problem,
                ..
            })) => {
                assert_eq!(found, path);
                Problem::Unknown(problem.to_string())
            }
            other => panic!("expected an error in {path}, got {other:?}"),
        }
    };
    // Antigravity loads no subagent without a `name`.
    assert_eq!(
        broken("agents/a.md", "---\ndescription: d\n---\nx\n"),
        Problem::Missing("name")
    );
    assert_eq!(
        broken("agents/a.md", "No front matter.\n"),
        Problem::Missing("name")
    );
    assert_eq!(
        broken("hooks.json", r#"{"h": []}"#),
        Problem::Hook("h".into())
    );
    assert_eq!(
        broken("hooks.json", r#"{"h": {"Stop": {}}}"#),
        Problem::Event("Stop".into())
    );
    assert_eq!(
        broken("hooks.json", r#"{"h": {"enabled": "no"}}"#),
        Problem::Kind("enabled", "true or false")
    );
    assert_eq!(
        broken("hooks.json", r#"{"h": {"Stop": []}, "h": {}}"#),
        Problem::Repeated("h".into())
    );
    assert_eq!(
        broken("mcp_config.json", r#"{"mcpServers": {"x": {"args": []}}}"#),
        Problem::Unknown("it has no `command`".into())
    );
    assert_eq!(
        broken(
            "mcp_config.json",
            r#"{"mcpServers": {"x": {"command": 1}}}"#
        ),
        Problem::Unknown("`command` must be text".into())
    );
}

#[test]
fn a_source_with_no_manifest_is_read_from_claude_codes_default_locations() {
    let source = Source::new(&[
        ("skills/review/SKILL.md", &skill("review")),
        ("commands/db/migrate.md", "Migrate.\n"),
        ("commands/notes.txt", "Not a command.\n"),
        (
            "agents/review/security.md",
            "---\nname: audit\n---\nAudit.\n",
        ),
        ("agents/helper.md", "No front matter.\n"),
        ("hooks/hooks.json", &hooks_file("Stop")),
        (".mcp.json", CLAUDE_MCP),
        ("mcp.json", "an Agent Plugins file, which isn't read"),
        ("README.md", "Hello.\n"),
    ]);
    for target in BOTH {
        let plugin = source.plugin(target);
        assert_eq!(plugin.name, "source");
        assert_eq!(plugin.format, Format::ClaudeCode);
        assert_eq!(
            names(&plugin),
            listed(&[
                ("skills", &["review"]),
                ("commands", &["db:migrate"]),
                ("agents", &["helper", "review:audit"]),
                ("hooks", &["Stop"]),
                ("servers", &["db"]),
            ])
        );
        assert_eq!(plugin.agents[1].file, "agents/review/security.md");
    }

    // With no `skills/`, a `SKILL.md` at the root is the one skill.
    let single = Source::new(&[("SKILL.md", &skill("source"))]);
    let plugin = single.plugin(Harness::Claude);
    assert_eq!(names(&plugin), listed(&[("skills", &["source"])]));
    assert_eq!(plugin.skills[0].directory, "");

    // The name comes from the directory, so it must be one a plugin may
    // have.
    let result = plugin::read("a:b", ["commands/c.md"], Harness::Claude, |_| {
        Ok(io::empty())
    });
    assert!(matches!(result, Err(Error::Directory(name)) if name == "a:b"));
}

// spec(PLUGIN): A source with nothing in those locations either is an error.
#[test]
fn a_source_with_nothing_in_those_locations_is_an_error() {
    let sources = [
        Source::new(&[]),
        Source::new(&[("README.md", "Hello.\n"), ("src/main.rs", "")]),
        Source::new(&[("skills/notes.md", ""), ("commands/a.txt", "")]),
        Source::new(&[(".mcp.json", "{}")]),
    ];
    for source in sources {
        for target in ALL {
            assert!(matches!(source.read(target), Err(Error::Empty)));
        }
    }
    // Before its directory's name is looked at.
    let empty = plugin::read("a b", ["README.md"], Harness::Claude, |_| Ok(io::empty()));
    assert!(matches!(empty, Err(Error::Empty)), "{empty:?}");
}

// spec(PLUGIN): A root `plugin.json` with the Agent Plugins 1.0 `$schema` is read as Codex reads it, whatever the target harness.
// spec(PLUGIN): The plugin's name comes from `plugin.json`, its skills from `skills/`, and its MCP servers from `mcp.json`, as Agent Plugins 1.0 says.
#[test]
fn a_root_plugin_json_reads_skills_and_mcp_servers_as_agent_plugins_says() {
    let source = Source::new(&[
        (ROOT, &root("p")),
        ("skills/a/SKILL.md", &skill("a")),
        // Only an immediate child of `skills/` is a skill.
        ("skills/group/b/SKILL.md", &skill("b")),
        ("mcp.json", &plugins_mcp("portable")),
        // These are Claude Code's and Antigravity's, which a root
        // `plugin.json` doesn't read.
        (".mcp.json", CLAUDE_MCP),
        ("mcp_config.json", CLAUDE_MCP),
        ("hooks.json", &hooks_file("Stop")),
        ("commands/c.md", ""),
        ("agents/d.md", "---\nname: d\n---\n"),
        ("SKILL.md", &skill("source")),
    ]);
    for target in ALL {
        let plugin = source.plugin(target);
        assert_eq!(plugin.name, "p");
        assert_eq!(plugin.format, Format::AgentPlugins);
        assert_eq!(
            names(&plugin),
            listed(&[("skills", &["a"]), ("servers", &["portable"])])
        );
        assert_eq!(plugin, source.plugin(Harness::Codex));
    }
    // Codex skips a hidden folder.
    let hidden = source.with("skills/.c/SKILL.md", &skill("c"));
    for target in ALL {
        assert_eq!(names(&hidden.plugin(target))["skills"], ["a"]);
    }
}

// spec(PLUGIN): It has no hooks, because Codex loads none from it.
#[test]
fn a_root_plugin_json_reads_hooks_as_codex_does() {
    let openai = |hooks: &str| {
        format!(
            r#"{{"$schema": "{SCHEMA}", "name": "p", "extensions": {{"com.openai": {{{hooks}}}}}}}"#
        )
    };
    let files = [
        ("hooks/hooks.json", hooks_file("Default")),
        ("hooks/a.json", hooks_file("A")),
        ("hooks/b.json", hooks_file("B")),
    ];
    let source = |manifest: &str| {
        let mut source = Source::new(&[(ROOT, manifest)]);
        for (path, text) in &files {
            source = source.with(path, text);
        }
        source
    };
    // The hooks the reader left out, as (file, key). It reads none.
    let unread = |source: Source| -> Vec<(String, Option<&str>)> {
        let plugin = source.plugin(Harness::Codex);
        for target in ALL {
            assert_eq!(source.plugin(target), plugin, "{target:?}");
        }
        assert_eq!(plugin.hooks, [], "{:?}", source.0.keys());
        (plugin.left_out.into_iter())
            .filter(|left_out| left_out.part == Part::Hooks)
            .map(|LeftOut { file, key, .. }| (file, key))
            .collect()
    };
    let key = |file: &str, key| vec![(file.to_string(), Some(key))];
    let default = vec![("hooks/hooks.json".to_string(), None)];

    // The `hooks` key of `com.openai`, in each of its forms, and in forms
    // Codex would refuse, which `ap` doesn't read either.
    let named = [
        r#""hooks": "./hooks/a.json""#,
        r#""hooks": ["./hooks/a.json", "./hooks/b.json"]"#,
        r#""hooks": {"hooks": {"Inline": [{"hooks": []}]}}"#,
        r#""hooks": [{"hooks": {"One": []}}, {"description": "d", "hooks": {"Two": [{}]}}]"#,
        r#""hooks": {"Stop": []}"#,
        r#""hooks": ["./hooks/a.json", {"hooks": {}}]"#,
        r#""hooks": "./nothing""#,
        r#""hooks": "./../x""#,
        r#""hooks": 1"#,
    ];
    for hooks in named {
        let expected = key(ROOT, "extensions.com.openai.hooks");
        assert_eq!(unread(source(&openai(hooks))), expected, "{hooks}");
    }
    // A key that is absent, `null`, or empty names none.
    for hooks in [
        "",
        r#""hooks": null"#,
        r#""hooks": """#,
        r#""hooks": []"#,
        r#""hooks": {}"#,
    ] {
        assert_eq!(unread(source(&openai(hooks))), default, "{hooks}");
    }

    // With no `com.openai` object, `.codex-plugin/plugin.json` has them.
    let overlay = r#"{"name": "o", "hooks": "./hooks/b.json"}"#;
    assert_eq!(
        unread(source(&root("p")).with(CODEX, overlay)),
        key(CODEX, "hooks")
    );
    let refused = r#"{"name": "o", "hooks": [1, "./nothing"]}"#;
    assert_eq!(
        unread(source(&root("p")).with(CODEX, refused)),
        key(CODEX, "hooks")
    );
    let none = r#"{"name": "o", "hooks": null}"#;
    assert_eq!(unread(source(&root("p")).with(CODEX, none)), default);
    // An object that is there replaces it, even without `hooks`.
    let other = openai(r#""interface": {}"#);
    assert_eq!(unread(source(&other).with(CODEX, overlay)), default);
    // An `extensions` that isn't an object is ignored, as §8.1 says.
    let ignored = format!(r#"{{"$schema": "{SCHEMA}", "name": "p", "extensions": []}}"#);
    assert_eq!(
        unread(source(&ignored).with(CODEX, overlay)),
        key(CODEX, "hooks")
    );

    // `hooks/hooks.json` is left out unread, even when it isn't JSON, and
    // a plugin without it leaves out none.
    assert_eq!(unread(source(&root("p"))), default);
    let broken = source(&root("p")).with("hooks/hooks.json", "not json");
    assert_eq!(unread(broken), default);
    assert_eq!(unread(Source::new(&[(ROOT, &root("p"))])), []);

    // The manifest is still one, with no key twice in an object.
    let twice = openai(r#""hooks": "./hooks/a.json", "hooks": "./hooks/b.json""#);
    assert_eq!(
        source(&twice).problem(ROOT),
        Problem::Repeated("extensions.com.openai.hooks".into())
    );
}

#[test]
fn a_claude_code_manifest_reads_each_component_key_as_claude_code_does() {
    let base = || {
        Source::new(&[
            ("skills/a/SKILL.md", &skill("a")),
            ("more/b/SKILL.md", &skill("b")),
            ("one/SKILL.md", &skill("one")),
            ("commands/c.md", ""),
            ("other/d.md", ""),
            ("other/sub/e.md", ""),
            ("agents/f.md", ""),
            ("custom/review/g.md", ""),
            ("hooks/hooks.json", &hooks_file("Default")),
            ("hooks/more.json", &hooks_file("More")),
            (".mcp.json", CLAUDE_MCP),
            (
                "servers.json",
                r#"{"api": {"type": "http", "url": "https://a"}}"#,
            ),
        ])
    };
    let with = |keys: &str| {
        base()
            .with(CLAUDE_CODE, &format!(r#"{{"name": "p"{keys}}}"#))
            .plugin(Harness::Claude)
    };
    assert_eq!(
        names(&with("")),
        listed(&[
            ("skills", &["a"]),
            ("commands", &["c"]),
            ("agents", &["f"]),
            ("hooks", &["Default"]),
            ("servers", &["db"]),
        ])
    );
    let plugin = with(
        r#", "skills": ["./more/", "./one"],
        "commands": ["./other", "./commands/c.md"],
        "agents": "./custom/review/g.md",
        "hooks": ["./hooks/more.json", {"Inline": [{}]}],
        "mcpServers": ["./servers.json", {"inline": {"command": "x"}}]"#,
    );
    assert_eq!(
        names(&plugin),
        listed(&[
            // `skills` adds to `skills/`, and `commands` and `agents` replace
            // their folders.
            ("skills", &["a", "b", "one"]),
            ("commands", &["c", "d", "sub:e"]),
            // A subagent the manifest names has no folder in its name.
            ("agents", &["g"]),
            // `hooks` and `mcpServers` add to their files.
            ("hooks", &["Default", "More", "Inline"]),
            ("servers", &["db", "api", "inline"]),
        ])
    );
    assert_eq!(plugin.skills[2].directory, "one");
    // `.` is the plugin's root, whose `one/` holds a skill.
    let root_skill = with(r#", "skills": ".""#);
    assert_eq!(names(&root_skill)["skills"], ["a", "one"]);
}

#[test]
fn a_claude_code_manifest_refuses_what_claude_code_refuses() {
    let base = Source::new(&[
        ("commands/c.md", ""),
        ("x.json", "{}"),
        ("h.json", &hooks_file("Stop")),
        ("dir/a.txt", ""),
    ]);
    let manifest = |keys: &str| {
        let source = Source(base.0.clone());
        source.with(CLAUDE_CODE, &format!(r#"{{"name": "p", {keys}}}"#))
    };
    let cases = [
        (
            r#""commands": "commands/c.md""#,
            Problem::Path("commands/c.md".into()),
        ),
        (
            r#""commands": "./../c.md""#,
            Problem::Path("./../c.md".into()),
        ),
        (
            r#""commands": "./nothing.md""#,
            Problem::NotFound("./nothing.md".into()),
        ),
        (r#""agents": "./dir""#, Problem::NotMarkdown("./dir".into())),
        (
            r#""agents": "./x.json""#,
            Problem::NotMarkdown("./x.json".into()),
        ),
        (
            r#""skills": "./x.json""#,
            Problem::NotFound("./x.json".into()),
        ),
        (
            r#""mcpServers": "./bundle.mcpb""#,
            Problem::Bundle("./bundle.mcpb".into()),
        ),
        (
            r#""mcpServers": "https://example.com/s.mcpb""#,
            Problem::Bundle("https://example.com/s.mcpb".into()),
        ),
        (
            r#""commands": {"a": {"source": "./commands/c.md", "content": "x"}}"#,
            Problem::Command("a".into()),
        ),
        (r#""commands": {"a": {}}"#, Problem::Command("a".into())),
        (
            r#""commands": 1"#,
            Problem::Kind("commands", "a path, a list of paths, or an object"),
        ),
        (
            r#""hooks": [1]"#,
            Problem::Kind("hooks", "a path, a hooks object, or a list of them"),
        ),
        (r#""name": "q""#, Problem::Repeated("name".into())),
        // The root is a skills path only.
        (r#""commands": "./""#, Problem::Path("./".into())),
        (r#""agents": ".""#, Problem::Path(".".into())),
        (
            r#""commands": {"a": {"source": "./commands/c.md", "source": "./x.md"}}"#,
            Problem::Repeated("commands.a.source".into()),
        ),
    ];
    for (keys, problem) in cases {
        assert_eq!(manifest(keys).problem(CLAUDE_CODE), problem, "{keys}");
    }
    let names = [
        ("", ""),
        ("a b", "a b"),
        ("a@b", "a@b"),
        ("a:b", "a:b"),
        ("a/b", "a/b"),
        (r"a\\b", "a\\b"),
        ("a\u{202e}b", "a\u{202e}b"),
        (r"a\u0001b", "a\u{1}b"),
    ];
    for (json, name) in names {
        let source = Source::new(&[(CLAUDE_CODE, &format!(r#"{{"name": "{json}"}}"#))]);
        assert_eq!(source.problem(CLAUDE_CODE), Problem::Name(name.into()));
    }
    let source = Source::new(&[(CLAUDE_CODE, "{}")]);
    assert_eq!(source.problem(CLAUDE_CODE), Problem::Missing("name"));
}

/// Each kind of skill that breaks the Agent Skills specification: its folder,
/// its `SKILL.md`, and how the error or the warning names what is wrong.
const BROKEN_SKILLS: [(&str, &str, &str); 12] = [
    (
        "list",
        "---\nname: list\ndescription: d\nallowed-tools: [Read, \"Bash(git:*)\"]\n---\n",
        "`allowed-tools` isn't text",
    ),
    (
        "nested",
        "---\nname: nested\ndescription: d\nmetadata: {a: {b: c}}\n---\n",
        "`metadata` isn't a mapping",
    ),
    (
        "other",
        "---\nname: elsewhere\ndescription: d\n---\n",
        "the skill's directory is `other`",
    ),
    (
        "My.Skill",
        "---\nname: My Skill\ndescription: d\n---\n",
        "`name` is `My Skill`",
    ),
    ("unnamed", "---\ndescription: d\n---\n", "no `name`"),
    ("silent", "---\nname: silent\n---\n", "no `description`"),
    (
        "blank",
        "---\nname: blank\ndescription: \"\"\n---\n",
        "`description` must be",
    ),
    ("bare", "# bare\n", "no front matter"),
    (
        "open",
        "---\nname: open\ndescription: d\n",
        "no closing `---`",
    ),
    (
        "yaml",
        "---\nname: yaml\ndescription: Use this: now\n---\n",
        "isn't valid YAML",
    ),
    (
        "twice",
        "---\nname: twice\ndescription: c\ndescription: d\n---\n",
        "`description` appears twice",
    ),
    ("items", "---\n- name\n---\n", "isn't one YAML mapping"),
];

// spec(PLUGIN): Under `AGENT claude`, a skill that breaks that specification gets a build warning instead, which names the plugin, the skill, and what is wrong, and `ap` installs the skill, because Claude Code loads it.
#[test]
fn claude_code_takes_each_skill_that_breaks_the_specification() {
    let long = format!(
        "---\nname: long\ndescription: d\nx: {}\n---\n",
        "y".repeat(MAX_FRONT_MATTER)
    );
    let kinds = BROKEN_SKILLS.into_iter();
    for (folder, text, what) in kinds.chain([("long", &*long, "is longer than")]) {
        let file = format!("skills/{folder}/SKILL.md");
        for manifest in [CLAUDE_CODE, CODEX, ROOT, ANTIGRAVITY] {
            let manifest_text = match manifest {
                ROOT => root("p"),
                _ => named("p"),
            };
            let source = Source::new(&[(manifest, &manifest_text), (&file, text)]);
            let plugin = source.plugin(Harness::Claude);
            let [one] = &plugin.skills[..] else {
                panic!("{folder} in {manifest}: {:?}", plugin.skills);
            };
            assert_eq!(one.directory, format!("skills/{folder}"));
            let fault = one.fault.as_ref().expect("a fault").to_string();
            assert!(fault.contains(what), "{folder}: {fault}");
            // Every other harness's plugin has none of it.
            for target in [Harness::Codex, Harness::Antigravity, Harness::OpenCode] {
                match source.read(target) {
                    Err(Error::Skill(skill::Error::Invalid { path, problem })) => {
                        assert_eq!((path, problem.to_string()), (file.clone(), fault.clone()));
                    }
                    other => panic!("{folder} in {manifest} for {target:?}: {other:?}"),
                }
            }
        }
    }
    let good = Source::new(&[
        (CLAUDE_CODE, &named("p")),
        ("skills/a/SKILL.md", &skill("a")),
    ]);
    assert_eq!(good.plugin(Harness::Claude).skills[0].fault, None);
}

#[test]
fn a_skill_that_breaks_the_specification_keeps_what_claude_code_reads() {
    let one = |folder: &str| {
        let (_, text, _) = BROKEN_SKILLS
            .into_iter()
            .find(|one| one.0 == folder)
            .unwrap();
        let file = format!("skills/{folder}/SKILL.md");
        let source = Source::new(&[(CLAUDE_CODE, &named("p")), (&file, text)]);
        source.plugin(Harness::Claude).skills.remove(0)
    };
    let list = one("list");
    assert_eq!(list.allowed_tools(), ["Read", "Bash(git:*)"]);
    assert_eq!(list.fields, ["allowed-tools", "description", "name"]);
    assert_eq!(list.description, "d");
    assert_eq!(one("yaml").description, "Use this: now");
    assert_eq!(one("twice").description, "d");
    assert_eq!(one("bare").description, "");
}

// spec(PLUGIN): `ap` names such a skill as Claude Code does, with a `-` for each character but a letter from A to Z in either case, a digit, `_`, and `-`: after its folder when that is in a folder of skills, and otherwise after its `name` without a leading `<plugin>:`, or after its folder when that leaves nothing.
#[test]
fn a_skill_that_breaks_the_specification_has_the_name_that_claude_code_shows() {
    let front = |name: &str| format!("---\nname: {name}\ndescription: d\n---\n");
    let shown = |manifest: &str, file: &str, text: &str| {
        let plugin = Source::new(&[(CLAUDE_CODE, manifest), (file, text)]).plugin(Harness::Claude);
        assert_eq!(plugin.skills.len(), 1, "{file}");
        assert!(plugin.skills[0].fault.is_some(), "{file}");
        plugin.skills[0].name.clone()
    };
    let children = [("a", "a"), ("My.Skill_1", "My-Skill_1"), ("é😀", "---")];
    for (folder, name) in children {
        let file = format!("skills/{folder}/SKILL.md");
        assert_eq!(shown(&named("p"), &file, &front("Else")), name);
    }
    let own = [
        ("Else Where!", "Else-Where-"),
        ("p:pre", "pre"),
        ("q:pre", "q-pre"),
        ("''", "b-c"),
        ("[x]", "b-c"),
    ];
    for (name, expected) in own {
        // The skill's own folder, and the plugin's root.
        let manifest = r#"{"name": "p", "skills": "./extra/b.c"}"#;
        assert_eq!(
            shown(manifest, "extra/b.c/SKILL.md", &front(name)),
            expected
        );
        let expected = expected.replace("b-c", "source");
        assert_eq!(shown(&named("p"), "SKILL.md", &front(name)), expected);
    }
    let none = Source::new(&[("SKILL.md", &front("source:pre"))]);
    assert_eq!(none.plugin(Harness::Claude).skills[0].name, "pre");

    // Two that it shows by one name are an error.
    let same = Source::new(&[
        (CLAUDE_CODE, &named("p")),
        ("skills/a.b/SKILL.md", &front("x")),
        ("skills/a-b/SKILL.md", &front("y")),
    ]);
    match same.read(Harness::Claude) {
        Err(Error::Twice { name, .. }) => assert_eq!(name, "a-b"),
        other => panic!("{other:?}"),
    }
}

// spec(PLUGIN): Such a skill stays an error when its plugin's name and its own take more than 255 characters together, because Claude Code doesn't load it then.
#[test]
fn a_skill_whose_shown_name_is_too_long_for_claude_code_is_an_error() {
    let read = |plugin: &str, folder: &str| {
        let file = format!("skills/{folder}/SKILL.md");
        let text = "---\ndescription: d\n---\n";
        Source::new(&[(CLAUDE_CODE, &named(plugin)), (&file, text)]).read(Harness::Claude)
    };
    let folder = "f".repeat(250);
    let plugin = read("plugi", &folder).unwrap();
    assert_eq!(plugin.skills[0].name, folder);
    match read("plugin", &folder) {
        Err(Error::Skill(skill::Error::Invalid { path, problem })) => {
            assert_eq!(path, format!("skills/{folder}/SKILL.md"));
            assert_eq!(problem, skill::Problem::Missing("name"));
        }
        other => panic!("{other:?}"),
    }
}

// spec(PLUGIN): A file that a manifest reaches twice, such as a default location that it names again, is read once, as the first component that reached it.
// spec(PLUGIN): Except in `.codex-plugin/plugin.json`, a skill inside a skill read before belongs to it, so the order of a Claude Code manifest's `skills` matters: `["./extra/a", "./extra/a/sub"]` gives the skill `a`, and `["./extra/a/sub", "./extra/a"]` gives `sub` and `a`.
#[test]
fn a_file_is_read_as_one_component_at_most() {
    // Naming a default location again adds nothing, as it adds nothing to
    // Claude Code.
    let source = Source::new(&[
        (
            CLAUDE_CODE,
            r#"{"name": "p", "skills": ["./skills/", "./skills/x"],
            "hooks": ["./hooks/hooks.json", "./hooks/hooks.json"],
            "mcpServers": "./.mcp.json",
            "commands": ["./a", "./a/b", "./a/b/c", "./a"]}"#,
        ),
        ("skills/x/SKILL.md", &skill("x")),
        ("hooks/hooks.json", &hooks_file("Stop")),
        (".mcp.json", CLAUDE_MCP),
        ("a/b/c/y.md", ""),
    ]);
    let plugin = source.plugin(Harness::Claude);
    assert_eq!(
        names(&plugin),
        listed(&[
            ("skills", &["x"]),
            // Nested folders don't make one file many commands.
            ("commands", &["y"]),
            ("hooks", &["Stop"]),
            ("servers", &["db"]),
        ])
    );

    // A file two kinds of component reach is the first one's.
    let both = Source::new(&[
        (
            CLAUDE_CODE,
            r#"{"name": "p", "commands": "./x.md", "agents": "./x.md",
            "hooks": "./x.json", "mcpServers": "./x.json"}"#,
        ),
        ("x.md", ""),
        ("x.json", &hooks_file("Stop")),
    ]);
    assert_eq!(
        names(&both.plugin(Harness::Claude)),
        listed(&[("commands", &["x"]), ("hooks", &["Stop"])])
    );

    // A skill inside one read before was read with it, so the order of
    // `skills` matters.
    let nested = |skills: &str| {
        let source = Source::new(&[
            (
                CLAUDE_CODE,
                &format!(r#"{{"name": "p", "skills": {skills}}}"#),
            ),
            ("extra/a/SKILL.md", &skill("a")),
            ("extra/a/sub/SKILL.md", &skill("sub")),
        ]);
        names(&source.plugin(Harness::Claude))["skills"].clone()
    };
    assert_eq!(nested(r#"["./extra/a", "./extra/a/sub"]"#), ["a"]);
    assert_eq!(nested(r#"["./extra/a/sub", "./extra/a"]"#), ["sub", "a"]);
    // A compatibility manifest reads each as a skill, in either order.
    for skills in [
        r#"["./extra/a", "./extra/a/sub"]"#,
        r#"["./extra/a/sub", "./extra/a"]"#,
    ] {
        let source = Source::new(&[
            (CODEX, &format!(r#"{{"name": "p", "skills": {skills}}}"#)),
            ("extra/a/SKILL.md", &skill("a")),
            ("extra/a/sub/SKILL.md", &skill("sub")),
        ]);
        let mut found = names(&source.plugin(Harness::Codex))["skills"].clone();
        found.sort();
        assert_eq!(found, ["a", "sub"], "{skills}");
    }

    // So what the reader holds grows with the files, not with the
    // manifest's paths times the files.
    let depth = 300;
    let dirs: Vec<String> = (1..=depth).map(|n| "d/".repeat(n)).collect();
    let listed: Vec<String> = dirs.iter().map(|dir| format!("\"./{dir}\"")).collect();
    let manifest = format!(r#"{{"name": "p", "commands": [{}]}}"#, listed.join(", "));
    let mut source = Source::new(&[(CLAUDE_CODE, &manifest)]);
    for (n, dir) in dirs.iter().enumerate() {
        source = source.with(&format!("{dir}{n}.md"), "");
    }
    assert_eq!(source.plugin(Harness::Claude).commands.len(), depth);
}

/// The commands of a plugin whose manifest sets `keys` too, and whose files are
/// `files`, each with its file.
fn commands(keys: &str, files: &[&str]) -> Vec<(String, String)> {
    let manifest = format!(r#"{{"name": "p"{keys}}}"#);
    let source = files
        .iter()
        .fold(Source::new(&[(CLAUDE_CODE, &manifest)]), |source, file| {
            source.with(file, "")
        });
    let commands = source.plugin(Harness::Claude).commands;
    (commands.iter())
        .map(|command| (command.name.clone(), command.file().to_string()))
        .collect()
}

/// `pairs`, as [`commands`] gives them.
fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    (pairs.iter())
        .map(|(name, file)| (name.to_string(), file.to_string()))
        .collect()
}

// Claude Code 2.1.323 lists these names in its `system/init` message, with
// `--plugin-dir`.
//
// spec(PLUGIN): `ap` names the commands of a Claude Code plugin as Claude Code does.
// spec(PLUGIN): A file that the `commands` key names is read before each folder that it names, so `["./commands", "./commands/x/b.md"]` gives the command `b`, and not `x:b`.
// spec(PLUGIN): In an object, a `source` can be a folder, whose commands take their names from their files and folders, and nothing else in the object.
#[test]
fn a_manifest_s_commands_are_read_from_its_files_and_then_its_folders() {
    let files = ["commands/a.md", "commands/x/b.md"];
    let read = pairs(&[("b", "commands/x/b.md"), ("a", "commands/a.md")]);
    for listed in [
        r#"["./commands", "./commands/x/b.md"]"#,
        r#"["./commands/x/b.md", "./commands"]"#,
        r#"["./commands", "./commands/x/b.md", "./commands/", "./commands/x/b.md"]"#,
    ] {
        assert_eq!(
            commands(&format!(r#", "commands": {listed}"#), &files),
            read
        );
    }

    let files = ["more/one.md", "more/sub/two.md"];
    let folder = r#""k": {"source": "./more", "description": "Not used."}"#;
    assert_eq!(
        commands(&format!(r#", "commands": {{{folder}}}"#), &files),
        pairs(&[("one", "more/one.md"), ("sub:two", "more/sub/two.md")])
    );
    let manifest = format!(r#"{{"name": "p", "commands": {{{folder}}}}}"#);
    let source = Source::new(&[(CLAUDE_CODE, &manifest), (files[0], "")]);
    let commands_read = source.plugin(Harness::Claude).commands;
    assert_eq!(commands_read.len(), 1);
    assert_eq!(commands_read[0].description, None);
    assert!(commands_read[0].fields.is_empty());
    let named = r#""named": {"source": "./more/sub/two.md"}"#;
    assert_eq!(
        commands(&format!(r#", "commands": {{{folder}, {named}}}"#), &files),
        pairs(&[("named", "more/sub/two.md"), ("one", "more/one.md")])
    );
}

// Claude Code 2.1.323 lists these names too, in either order.
//
// spec(PLUGIN): A command inside two folders that the key names takes its name from the nearer one, whatever their order, so `["./a", "./a/b"]` gives the command `x` for `a/b/x.md`, and not `b:x`.
#[test]
fn a_command_in_two_listed_folders_is_named_from_the_nearer_one() {
    let named = |folders: &str, files: &[&str]| {
        let mut found = commands(&format!(r#", "commands": [{folders}]"#), files);
        found.sort();
        found
    };
    for folders in [r#""./a", "./a/b""#, r#""./a/b", "./a""#] {
        assert_eq!(
            named(folders, &["a/b/x.md"]),
            pairs(&[("x", "a/b/x.md")]),
            "{folders}"
        );
    }
    let files = ["a/b/c/x.md", "a/b/y.md", "a/z.md"];
    for folders in [r#""./a", "./a/b/c""#, r#""./a/b/c", "./a""#] {
        assert_eq!(
            named(folders, &files),
            pairs(&[("b:y", files[1]), ("x", files[0]), ("z", files[2])]),
            "{folders}"
        );
    }

    // So is a folder that is one command itself.
    let files = ["a/b/c/SKILL.md", "a/foo/SKILL.md", "a/foo/deep/z.md"];
    assert_eq!(
        named(r#""./a", "./a/foo", "./a/foo/deep", "./a/b/c""#, &files),
        pairs(&[("c", files[0]), ("foo", files[1]), ("z", files[2])])
    );
}

// Claude Code 2.1.323 lists these names too.
//
// spec(PLUGIN): A folder with a `SKILL.md`, with `SKILL` in any case, gives one command, which has the folder's name, such as `foo` for `commands/foo/SKILL.md`, and the other files in it and below it give none.
// spec(PLUGIN): A `SKILL.md` that the key names itself is the command `SKILL`, unless an object gives it another name.
#[test]
fn a_folder_of_commands_with_a_skill_md_is_one_command() {
    let files = [
        "commands/a/bar/SKILL.md",
        "commands/foo/SKILL.md",
        "commands/foo/deep/z.md",
        "commands/foo/other.md",
        "commands/low/other.md",
        "commands/low/skill.md",
        "commands/plain.md",
    ];
    let default = [
        ("a:bar", "commands/a/bar/SKILL.md"),
        ("foo", "commands/foo/SKILL.md"),
        ("low", "commands/low/skill.md"),
        ("plain", "commands/plain.md"),
    ];
    assert_eq!(commands("", &files), pairs(&default));
    let all = r#", "commands": ["./commands", "./commands"]"#;
    assert_eq!(commands(all, &files), pairs(&default));

    // A listed folder has its own name.
    let foo = ("foo", "commands/foo/SKILL.md");
    let one = r#", "commands": "./commands/foo""#;
    assert_eq!(commands(one, &files), pairs(&[foo]));
    assert_eq!(
        commands(
            "",
            &["commands/SKILL.md", "commands/x.md", "commands/y/z.md"]
        ),
        pairs(&[("commands", "commands/SKILL.md")])
    );
    // What the folder leaves out can be listed too.
    let deep = r#", "commands": ["./commands/foo", "./commands/foo/deep"]"#;
    assert_eq!(
        commands(deep, &files),
        pairs(&[foo, ("z", "commands/foo/deep/z.md")])
    );
    let other = r#", "commands": ["./commands/foo", "./commands/foo/other.md"]"#;
    assert_eq!(
        commands(other, &files),
        pairs(&[("other", "commands/foo/other.md"), foo])
    );
    let itself = r#", "commands": "./commands/foo/SKILL.md""#;
    assert_eq!(
        commands(itself, &files),
        pairs(&[("SKILL", "commands/foo/SKILL.md")])
    );
    let named = r#", "commands": {"custom": {"source": "./commands/foo/SKILL.md"}}"#;
    assert_eq!(
        commands(named, &files),
        pairs(&[("custom", "commands/foo/SKILL.md")])
    );

    // What the folder leaves out can be a subagent.
    let manifest = r#"{"name": "p", "agents": "./commands/foo/other.md"}"#;
    let source = Source::new(&[
        (CLAUDE_CODE, manifest),
        ("commands/foo/SKILL.md", ""),
        ("commands/foo/other.md", ""),
    ]);
    let read = names(&source.plugin(Harness::Claude));
    assert_eq!(read["commands"], ["foo"]);
    assert_eq!(read["agents"], ["other"]);
}

// The reader can't tell a symlink from a file, so it says where one would
// lead the harness to a skill or a command.
#[test]
fn a_plugin_says_which_folders_its_manifest_names() {
    let files = [
        "extra/a",
        "own/SKILL.md",
        "own/in/x",
        "cmds/a.md",
        "cmds/b/c",
    ];
    let named = |keys: &str| {
        let manifest = format!(r#"{{"name": "p"{keys}}}"#);
        let mut source = Source::new(&[(CLAUDE_CODE, &manifest)]);
        for file in files {
            source = source.with(file, &skill("own"));
        }
        let plugin = source.plugin(Harness::Claude);
        (plugin.skill_folders, Vec::from_iter(plugin.command_folders))
    };
    let none: [&str; 0] = [];
    // One that is a skill, or is inside one, has only files of the skill.
    let (skills, commands) = named(r#", "skills": ["./extra", "./own", "./own/in"]"#);
    assert_eq!(skills, ["extra"]);
    assert_eq!(commands, ["commands"]);
    assert_eq!(named(r#", "skills": "./""#).0, [""]);

    let (skills, commands) = named(r#", "commands": ["./cmds/b", "./cmds", "./cmds/"]"#);
    assert_eq!(skills, none);
    assert_eq!(commands, ["cmds", "cmds/b"]);
    let object = r#", "commands": {"c": {"source": "./cmds/b"}, "d": {"content": "Hi."}}"#;
    assert_eq!(named(object).1, ["cmds/b"]);
    assert_eq!(named(r#", "commands": "./cmds/a.md""#).1, none);
}

// Claude Code 2.1.323 lists each name that a case here expects, and no other.
//
// spec(PLUGIN): A folder with a `SKILL.md`, with `SKILL` in any case, gives one command, which has the folder's name, such as `foo` for `commands/foo/SKILL.md`, and the other files in it and below it give none.
#[test]
fn a_folder_in_both_skills_and_commands_gives_both() {
    let lint = ("skills", &["lint"][..]);
    let deploy = ("commands", &["deploy"][..]);
    let extra = ["extra/lint/SKILL.md", "extra/lint/notes.md"];
    let cases = [
        // The skill's own file isn't a command too, nor is one beside it.
        (
            r#", "skills": "./extra", "commands": "./extra""#,
            &[extra[0], extra[1], "extra/deploy.md"][..],
            &[lint, deploy][..],
        ),
        (
            r#", "skills": "./extra/lint", "commands": "./extra""#,
            &extra[..],
            &[lint][..],
        ),
        // So one with the skill's name doesn't clash with it.
        (
            r#", "skills": "./lint", "commands": "./lint""#,
            &["lint/SKILL.md", "lint/lint.md"][..],
            &[lint][..],
        ),
        (
            "",
            &["commands/lint/SKILL.md", "commands/lint/notes.md"][..],
            &[("commands", &["lint"][..])][..],
        ),
    ];
    for (keys, files, read) in cases {
        let manifest = format!(r#"{{"name": "p"{keys}}}"#);
        let text = skill("lint");
        let mut all = vec![(CLAUDE_CODE, manifest.as_str())];
        all.extend(files.iter().map(|file| (*file, text.as_str())));
        let source = Source::new(&all);
        for target in BOTH {
            assert_eq!(names(&source.plugin(target)), listed(read), "{manifest}");
        }
    }
}

#[test]
fn a_codex_compatibility_manifest_reads_as_codex_does() {
    // With no keys, skills are in `skills/` at any depth, servers in
    // `.mcp.json`, and hooks in `hooks/hooks.json`.
    let source = Source::new(&[
        (CODEX, "{}"),
        ("skills/group/x/SKILL.md", &skill("x")),
        // Codex reads a skill inside another as a skill of its own.
        ("skills/group/x/y/SKILL.md", &skill("y")),
        // Six folders down at most, as Codex's own test has it, and none
        // hidden.
        ("skills/a/b/c/d/e/SKILL.md", &skill("e")),
        ("skills/a/b/c/d/e/f/SKILL.md", &skill("f")),
        ("skills/a/b/c/d/e/f/g/SKILL.md", &skill("g")),
        ("skills/.hidden/h/SKILL.md", &skill("h")),
        (".mcp.json", CLAUDE_MCP),
        ("hooks/hooks.json", r#"{"description": "d"}"#),
        ("commands/c.md", ""),
    ]);
    for target in BOTH {
        let plugin = source.plugin(target);
        // A blank or missing `name` is the directory's.
        assert_eq!(plugin.name, "source");
        assert_eq!(plugin.format, Format::Codex);
        assert_eq!(
            names(&plugin),
            listed(&[("skills", &["e", "f", "x", "y"]), ("servers", &["db"])])
        );
    }
    // An empty `skills` is no `skills`.
    let empty = Source(source.0.clone()).with(CODEX, r#"{"skills": []}"#);
    assert_eq!(
        names(&empty.plugin(Harness::Codex))["skills"],
        ["e", "f", "x", "y"]
    );
    let blank = source.with(
        CODEX,
        r#"{"name": " ", "mcpServers": {"m": {"command": "x"}}}"#,
    );
    let plugin = blank.plugin(Harness::Codex);
    assert_eq!(plugin.name, "source");
    // Servers inline in the manifest replace `.mcp.json`.
    assert_eq!(names(&plugin)["servers"], ["m"]);
    let long = Source::new(&[(CODEX, &named(&"a".repeat(65)))]);
    assert_eq!(long.problem(CODEX), Problem::Name("a".repeat(65)));
    let hooks = Source::new(&[(CODEX, "{}"), ("hooks/hooks.json", r#"{"Stop": []}"#)]);
    assert_eq!(
        hooks.problem("hooks/hooks.json"),
        Problem::Unknown("Stop".into())
    );
    let hooks = Source::new(&[(CODEX, "{}"), ("hooks/hooks.json", r#"{"description": 1}"#)]);
    assert_eq!(
        hooks.problem("hooks/hooks.json"),
        Problem::Kind("description", "text")
    );
}

#[test]
fn a_codex_manifest_reads_inline_servers_wrapped_in_mcp_servers() {
    // Codex's `codex-rs/core-plugins/src/loader.rs`, at commit
    // ae78265f08244e7543e783f217a8b07102653208, parses an inline
    // `mcpServers` with `parse_plugin_mcp_config`, as it does a `.mcp.json`,
    // which unwraps the servers in its own `mcpServers`.
    let wrapped =
        r#"{"mcpServers": {"mcpServers": {"notes": {"url": "https://example.com/mcp"}}}}"#;
    let codex = Source::new(&[(CODEX, wrapped)]);
    let plugin = codex.plugin(Harness::Codex);
    assert_eq!(names(&plugin)["servers"], ["notes"]);
    assert_eq!(
        plugin.servers[0].transport,
        mcp::Transport::Http {
            url: "https://example.com/mcp".to_string(),
            headers: BTreeMap::new(),
        }
    );
    // A wrapper that holds no object of servers is the manifest's error.
    let bad = Source::new(&[(CODEX, r#"{"mcpServers": {"mcpServers": []}}"#)]);
    match bad.read(Harness::Codex) {
        Err(Error::Mcp(mcp::Error::Invalid {
            path,
            server,
            problem,
        })) => assert_eq!(
            (path.as_str(), server, problem),
            (CODEX, None, mcp::Problem::Kind("mcpServers"))
        ),
        other => panic!("{other:?}"),
    }
    // Claude Code reads the inline object as the servers themselves, so the
    // one it wraps is a server named `mcpServers`, with no `command`.
    let claude = Source::new(&[(
        CLAUDE_CODE,
        r#"{"name": "p", "mcpServers": {"mcpServers": {"notes": {"url": "https://example.com/mcp"}}}}"#,
    )]);
    match claude.read(Harness::Claude) {
        Err(Error::Mcp(mcp::Error::Invalid {
            path,
            server,
            problem,
        })) => assert_eq!(
            (path.as_str(), server.as_deref(), problem),
            (
                CLAUDE_CODE,
                Some("mcpServers"),
                mcp::Problem::Missing("command")
            )
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_root_plugin_json_refuses_what_agent_plugins_refuses() {
    let manifest = |rest: &str| {
        Source::new(&[(
            ROOT,
            &format!(r#"{{"$schema": "{SCHEMA}", "name": "p"{rest}}}"#),
        )])
    };
    let cases = [
        (r#", "version": 1"#, Problem::Kind("version", "text")),
        (
            r#", "author": {"name": "a", "x": "y"}"#,
            Problem::Kind("author", "an object of `name`, `email`, and `url` text"),
        ),
        (
            r#", "keywords": [1]"#,
            Problem::Kind("keywords", "a list of text"),
        ),
        (
            r#", "extensions": {"com.example": 1}"#,
            Problem::Kind("extensions", "an object of objects"),
        ),
        (r#", "name": "q""#, Problem::Repeated("name".into())),
    ];
    for (rest, problem) in cases {
        assert_eq!(manifest(rest).problem(ROOT), problem, "{rest}");
    }
    // An unknown key is reported and ignored, as §5.2 says, and `ap` has no
    // report for it.
    assert_eq!(
        manifest(r#", "skills": 1"#).plugin(Harness::Codex).name,
        "p"
    );

    for name in ["My-Plugin", "-start", "has--double", "too.many..dots", ""] {
        let source = Source::new(&[(ROOT, &root(name))]);
        assert_eq!(source.problem(ROOT), Problem::Name(name.into()));
    }
    for name in ["my-plugin", "acme.tools", "lint3r", "a", &"a".repeat(64)] {
        let source = Source::new(&[(ROOT, &root(name))]);
        assert_eq!(source.plugin(Harness::Claude).name, name);
    }
    let long = Source::new(&[(ROOT, &root(&"a".repeat(65)))]);
    assert_eq!(long.problem(ROOT), Problem::Name("a".repeat(65)));
}

// spec(PLUGIN): A skill and a command with one name have the same name, because Claude Code runs both as `/<plugin>:<name>`.
// spec(PLUGIN): A subagent and an MCP server each have names of their own, so a skill and a subagent may share one.
// spec(PLUGIN): An MCP server in both `.mcp.json` and a Claude Code manifest's `mcpServers` is an error too.
#[test]
fn two_components_with_one_name_are_an_error_that_names_both() {
    let twice = |source: Source| match source.read(Harness::Claude) {
        Err(Error::Twice {
            name,
            first,
            second,
        }) => (name, first, second),
        other => panic!("expected two with one name, got {other:?}"),
    };
    let at = |kind, file: &str| Origin {
        kind,
        file: file.to_string(),
    };
    // A skill and a command are both run as `/<plugin>:<name>`.
    let (name, first, second) = twice(Source::new(&[
        ("skills/review/SKILL.md", &skill("review")),
        ("commands/review.md", ""),
    ]));
    assert_eq!(name, "review");
    assert_eq!(first, at(Kind::Skill, "skills/review/SKILL.md"));
    assert_eq!(second, at(Kind::Command, "commands/review.md"));

    let (name, first, second) = twice(Source::new(&[
        ("agents/a.md", "---\nname: b\n---\n"),
        ("agents/b.md", ""),
    ]));
    assert_eq!(name, "b");
    assert_eq!(first, at(Kind::Agent, "agents/a.md"));
    assert_eq!(second, at(Kind::Agent, "agents/b.md"));

    let (name, first, second) = twice(Source::new(&[
        (".mcp.json", CLAUDE_MCP),
        (
            CLAUDE_CODE,
            r#"{"name": "p", "mcpServers": {"db": {"command": "y"}}}"#,
        ),
    ]));
    assert_eq!(name, "db");
    assert_eq!(first, at(Kind::Server, ".mcp.json"));
    assert_eq!(second, at(Kind::Server, CLAUDE_CODE));

    let (name, first, second) = twice(Source::new(&[
        (CLAUDE_CODE, r#"{"name": "p", "skills": "./more"}"#),
        ("skills/x/SKILL.md", &skill("x")),
        ("more/x/SKILL.md", &skill("x")),
    ]));
    assert_eq!(name, "x");
    assert_eq!(first, at(Kind::Skill, "skills/x/SKILL.md"));
    assert_eq!(second, at(Kind::Skill, "more/x/SKILL.md"));

    let message = Error::Twice {
        name: "review".into(),
        first: at(Kind::Skill, "skills/review/SKILL.md"),
        second: at(Kind::Command, "commands/review.md"),
    }
    .to_string();
    assert!(
        message.contains("`review`")
            && message.contains("skills/review/SKILL.md")
            && message.contains("commands/review.md"),
        "{message}"
    );

    // A subagent may share a name with a command or a skill, and an MCP
    // server with any of them, because Claude Code names them apart.
    let plugin = Source::new(&[
        ("agents/x.md", ""),
        ("commands/x.md", ""),
        ("agents/y.md", ""),
        ("skills/y/SKILL.md", &skill("y")),
        (".mcp.json", r#"{"mcpServers": {"y": {"command": "node"}}}"#),
    ]);
    assert_eq!(
        names(&plugin.plugin(Harness::Claude)),
        listed(&[
            ("skills", &["y"]),
            ("commands", &["x"]),
            ("agents", &["x", "y"]),
            ("servers", &["y"]),
        ])
    );
}

#[test]
fn each_error_names_its_file() {
    let bad_skill = Source::new(&[("skills/a/SKILL.md", "no front matter")]);
    match bad_skill.read(Harness::Codex) {
        Err(error @ Error::Skill(_)) => {
            assert!(error.to_string().contains("skills/a/SKILL.md"), "{error}")
        }
        other => panic!("{other:?}"),
    }
    let bad_root_skill = Source::new(&[("SKILL.md", &skill("other"))]);
    assert!(
        bad_root_skill
            .read(Harness::Codex)
            .unwrap_err()
            .to_string()
            .contains("SKILL.md")
    );
    let bad_mcp = Source::new(&[(ROOT, &root("p")), ("mcp.json", CLAUDE_MCP)]);
    match bad_mcp.read(Harness::Codex) {
        Err(Error::Mcp(mcp::Error::Invalid { path, .. })) => assert_eq!(path, "mcp.json"),
        other => panic!("{other:?}"),
    }
    let bad_inline = Source::new(&[(
        CLAUDE_CODE,
        r#"{"name": "p", "mcpServers": {"s": {"url": "https://a"}}}"#,
    )]);
    match bad_inline.read(Harness::Claude) {
        Err(Error::Mcp(mcp::Error::Invalid { path, server, .. })) => {
            assert_eq!((path.as_str(), server.as_deref()), (CLAUDE_CODE, Some("s")))
        }
        other => panic!("{other:?}"),
    }
    let bad_hooks = Source::new(&[("hooks/hooks.json", r#"{"Stop": []}"#)]);
    assert_eq!(
        bad_hooks.problem("hooks/hooks.json"),
        Problem::Missing("hooks")
    );
    let bad_events = Source::new(&[("hooks/hooks.json", r#"{"hooks": {"Stop": [1]}}"#)]);
    assert_eq!(
        bad_events.problem("hooks/hooks.json"),
        Problem::Event("Stop".into())
    );
    assert_eq!(
        Source::new(&[(CLAUDE_CODE, "{")]).problem(CLAUDE_CODE),
        Problem::NotJson
    );
    for (path, problem) in [
        (CLAUDE_CODE, Problem::NotJson),
        ("hooks/hooks.json", Problem::Missing("hooks")),
    ] {
        let error = Error::Invalid {
            path: path.to_string(),
            problem,
        };
        assert!(
            error.to_string().starts_with(&format!("{path}: ")),
            "{error}"
        );
    }
    let unread = plugin::read("source", [CLAUDE_CODE], Harness::Claude, |_| {
        Err::<io::Empty, _>(io::Error::other("gone"))
    });
    match unread {
        Err(error @ Error::Read { .. }) => {
            assert!(error.to_string().contains(CLAUDE_CODE), "{error}")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_file_longer_than_the_bound_is_refused_before_it_is_read_as_json() {
    let long = format!(r#"{{"name": "p", "x": "{}"}}"#, "a".repeat(MAX_FILE));
    assert_eq!(
        Source::new(&[(CLAUDE_CODE, &long)]).problem(CLAUDE_CODE),
        Problem::TooLong
    );
    let hooks = Source::new(&[("hooks/hooks.json", &long)]);
    assert_eq!(hooks.problem("hooks/hooks.json"), Problem::TooLong);
    // A subagent's name comes from no more than its front matter's bound.
    let far = format!(
        "---\ndescription: {}\nname: far\n---\n",
        "a".repeat(MAX_FRONT_MATTER)
    );
    let plugin = Source::new(&[("agents/near.md", &far)]).plugin(Harness::Claude);
    assert_eq!(plugin.agents[0].name, "near");
}

// spec(PLUGIN): So does one longer than 256 KiB, the most of a manifest that `ap` reads, and it is an error that names it when it is the first.
#[test]
fn a_root_manifest_that_is_too_long_is_not_skipped_for_another_under_any_harness() {
    let long = root("from-root") + &" ".repeat(MAX_FILE);
    let source = Source::new(&[(ROOT, &long), (CODEX, &named("from-codex"))]);
    for target in ALL {
        let read = source.read(target);
        assert!(
            matches!(&read, Err(Error::Invalid { path, problem: Problem::TooLong }) if path == ROOT),
            "{target:?}: {read:?}"
        );
    }
}

/// Reads a plugin whose one file, at `path`, never ends. Returns what was
/// read, and how many bytes of the file were taken.
fn endless(path: &str) -> (Result<Plugin, Error>, u64) {
    let mut file = io::Read::take(io::Read::chain(&b"---\n"[..], io::repeat(b'#')), u64::MAX);
    let mut opened = Some(&mut file);
    let read = plugin::read("source", [path], Harness::Claude, |_| {
        Ok(opened.take().expect("the file is opened once"))
    });
    (read, u64::MAX - file.limit())
}

#[test]
fn an_endless_file_is_read_one_byte_past_its_bound() {
    let (json, front_matter) = (MAX_FILE as u64 + 1, MAX_FRONT_MATTER as u64 + 1);
    for path in [CLAUDE_CODE, "hooks/hooks.json"] {
        let (read, taken) = endless(path);
        assert!(
            matches!(&read, Err(Error::Invalid { path: at, problem: Problem::TooLong }) if at == path),
            "{read:?}"
        );
        assert_eq!(taken, json, "{path}");
    }

    let (read, taken) = endless(".mcp.json");
    assert!(
        matches!(
            &read,
            Err(Error::Mcp(mcp::Error::Invalid {
                problem: mcp::Problem::TooLong,
                ..
            }))
        ),
        "{read:?}"
    );
    assert_eq!(taken, json);

    let (read, taken) = endless("skills/s/SKILL.md");
    let fault = read.unwrap().skills.remove(0).fault;
    assert_eq!(fault, Some(skill::Problem::TooLong));
    assert_eq!(taken, front_matter);

    // A subagent's name comes from its front matter, so no more of its file
    // is read.
    let (read, taken) = endless("agents/a.md");
    assert_eq!(read.unwrap().agents[0].name, "a");
    assert_eq!(taken, front_matter);
}

#[test]
fn a_subagent_is_named_by_its_front_matter_or_else_its_file() {
    let long = "a".repeat(257);
    let cases = [
        ("---\nname: given\n---\n", "given"),
        ("---\nname: [not, text]\n---\n", "file"),
        ("---\nname: a: b\n---\n", "a: b"),
        ("---\nname: ~\n---\n", "file"),
        ("---\nname: first\nname: last\n---\n", "last"),
        ("\u{feff}---\nname: given\n---\n", "given"),
        ("---\nname: given\n\"\n---\n", "file"),
        (&*format!("---\nname: {long}\n---\n"), "file"),
        (&*format!("---\nname: {}\n---\n", &long[1..]), &long[1..]),
        ("No front matter.\n", "file"),
    ];
    for (text, name) in cases {
        let plugin = Source::new(&[("agents/file.md", text)]).plugin(Harness::Claude);
        assert_eq!(plugin.agents[0].name, name, "{text:?}");
    }
}

// Claude Code reads front matter that isn't YAML again, with each value that
// YAML trips on in quotes, and takes `tools` as text or a list, split at each
// comma and space outside parentheses.
#[test]
fn a_subagent_has_the_description_and_tools_of_its_front_matter() {
    let read = |yaml: &str| {
        let text = format!("---\n{yaml}---\nGo.\n");
        let mut plugin = Source::new(&[("agents/a.md", &*text)]).plugin(Harness::Claude);
        let agent = plugin.agents.remove(0);
        assert_eq!(&text[agent.body..], "Go.\n", "{text:?}");
        agent
    };
    let some = |tools: &[&str]| Some(tools.iter().map(|it| it.to_string()).collect::<Vec<_>>());
    for (yaml, tools) in [
        ("", None),
        ("tools: Read, Bash\n", some(&["Read", "Bash"])),
        (
            "tools: Read Bash(git add, git rm:*),Edit\n",
            some(&["Read", "Bash(git add, git rm:*)", "Edit"]),
        ),
        (
            "tools: [Read, \"Edit, Write\"]\n",
            some(&["Read", "Edit", "Write"]),
        ),
        (
            "tools:\n  - Read\n  - {a: b}\n  - Bash\n",
            some(&["Read", "Bash"]),
        ),
        ("tools: []\n", some(&[])),
        ("tools:\n", some(&[])),
        ("tools: {Read: true}\n", some(&[])),
        ("tools: \"*\"\n", None),
        ("tools: [Read, \"*\"]\n", None),
        // Claude Code takes each tab at the start of a line as two spaces, when
        // the front matter isn't YAML with it.
        ("tools:\n\t- Read\n\t- Bash\n", some(&["Read", "Bash"])),
        (
            "tools: Read\nhooks:\n\tStop:\n\t\t- matcher: a\n",
            some(&["Read"]),
        ),
        // It takes a tab after a key too, wherever the key is.
        ("tools:\tRead\n", some(&["Read"])),
        (
            "description: |\n  Reviews.\ntools:\tRead\n",
            some(&["Read"]),
        ),
        ("tools: Read\nhooks:\n  Stop:\tfoo\n", some(&["Read"])),
        // YAML takes neither value as it is written.
        ("description: Use this: now\ntools: *\n", None),
        (
            "description: Use this: now\ntools: [Read, Bash]\n",
            some(&["Read", "Bash"]),
        ),
    ] {
        assert_eq!(read(yaml).tools, tools, "{yaml:?}");
    }
    let agent = read("disallowedTools: Write, Bash(rm:*)\n");
    assert_eq!(agent.disallowed_tools, ["Write", "Bash(rm:*)"]);
    assert!(read("tools: Read\n").disallowed_tools.is_empty());
    for (yaml, description) in [
        ("description: \" Helps. \"\n", Some("Helps.")),
        (
            "description: Use this: it \"helps\" \\o/.\n",
            Some("Use this: it \"helps\" \\o/."),
        ),
        ("description: |\n  One.\n  Two.\n", Some("One.\nTwo.")),
        ("description: \"\"\nwhen_to_use: Now.\n", Some("Now.")),
        ("when-to-use: Now.\n", Some("Now.")),
        ("description: [a]\n", None),
        ("", None),
    ] {
        assert_eq!(read(yaml).description.as_deref(), description, "{yaml:?}");
    }

    // With no front matter, the whole file is the prompt.
    let plugin = Source::new(&[("agents/a.md", "Go.\n")]).plugin(Harness::Claude);
    let agent = &plugin.agents[0];
    assert_eq!(
        (agent.body, &agent.description, &agent.tools),
        (0, &None, &None)
    );
}

// The manifest's entry for a command wins over the front matter of its file,
// as in Claude Code.
#[test]
fn opencode_gets_what_a_command_s_front_matter_sets() {
    let text = "---\ndescription: From its file.\nargument-hint: <a>\n\
                model: anthropic/a\nallowed-tools: Read\ncontext:\n---\nGo.\n";
    let manifest = r#"{"name": "tools", "commands": {
        "both": {"source": "./both.md", "description": "From the entry.", "argumentHint": "<b>"},
        "inline": {"content": "Go: !`date`\n", "model": "b"}
    }}"#;
    let source = Source::new(&[(CLAUDE_CODE, manifest), ("both.md", text)]);
    let plugin = source.plugin(Harness::OpenCode);
    let [both, inline] = &plugin.commands[..] else {
        panic!("{:?}", plugin.commands);
    };
    assert_eq!(both.description.as_deref(), Some("From the entry."));
    assert_eq!(both.model.as_deref(), Some("anthropic/a"));
    let Body::File(file, start) = &both.body else {
        panic!("{both:?}");
    };
    assert_eq!((&file[..], &text[*start..]), ("both.md", "Go.\n"));
    let fields = |command: &plugin::Command| {
        let mut fields = command.fields.clone();
        fields.sort();
        fields
    };
    let in_file = |(file, key): (&str, &str)| (file.to_string(), key.to_string());
    let expected = [
        (CLAUDE_CODE, "argumentHint"),
        (CLAUDE_CODE, "description"),
        ("both.md", "allowed-tools"),
        ("both.md", "model"),
    ];
    assert_eq!(fields(both), expected.map(in_file));
    assert!(!both.runs_shell && inline.runs_shell);
    assert_eq!(inline.model.as_deref(), Some("b"));
    assert_eq!(fields(inline), [(CLAUDE_CODE, "model")].map(in_file));

    let source = Source::new(&[("commands/go.md", text)]);
    for (target, description) in [
        (Harness::OpenCode, Some("From its file.")),
        // Each of these gets the file as it is, or has no commands.
        (Harness::Claude, None),
        (Harness::Codex, None),
        (Harness::Antigravity, None),
    ] {
        let command = source.plugin(target).commands.remove(0);
        assert_eq!(command.description.as_deref(), description, "{target:?}");
        assert_eq!(command.fields.is_empty(), description.is_none());
    }
}

#[test]
fn a_subagent_has_the_model_and_each_field_of_its_front_matter() {
    let text =
        "---\nname: a\nmodel: ' sonnet '\ncolor: blue\nhooks: {Stop: []}\ntools:\n---\nGo.\n";
    let plugin = Source::new(&[("agents/a.md", text)]).plugin(Harness::OpenCode);
    let agent = &plugin.agents[0];
    assert_eq!(agent.model.as_deref(), Some("sonnet"));
    // One with no value sets nothing.
    assert_eq!(agent.fields, ["color", "hooks", "model", "name"]);
}

// What OpenCode 2.5.1 runs is `!` and then text in backticks, once it has put
// the command's arguments in, which can be nothing.
#[test]
fn opencode_gets_whether_a_command_s_text_runs_a_shell_command() {
    for (text, runs) in [
        ("Now: !`date`.\n", true),
        ("---\ndescription: !`date`\n---\nNow.\n", false),
        ("Go!\n`date`\n", false),
        ("Go !`` and `date`.\n", false),
        ("Go !`date\n", false),
        ("Go !`` and !`date\nand more`.\n", true),
        ("Go: !`echo hi!`.\n", true),
        ("Go: !$2`date` and $1.\n", true),
        ("Go: !$10$ARGUMENTS`date`.\n", true),
        ("Go: !$0`date` and $2`date`.\n", false),
        (&format!("{}!`date`\n", "\n".repeat(MAX_FRONT_MATTER)), true),
    ] {
        let source = Source::new(&[("commands/go.md", text)]);
        let command = source.plugin(Harness::OpenCode).commands.remove(0);
        assert_eq!(command.runs_shell, runs, "{text:?}");
    }
}

/// What the reader left out of `plugin`, as (part, file, key).
fn left_out(plugin: &Plugin) -> Vec<(Part, &str, Option<&str>)> {
    (plugin.left_out.iter())
        .map(|LeftOut { part, file, key }| (*part, file.as_str(), *key))
        .collect()
}

#[test]
fn each_part_the_model_has_no_place_for_is_named_with_where_it_is() {
    // Each of Claude Code's, in its default location.
    let defaults = Source::new(&[
        (".lsp.json", "{}"),
        ("output-styles/terse.md", ""),
        ("workflows/release.js", ""),
        ("themes/dark.json", "{}"),
        ("monitors/monitors.json", "[]"),
        ("bin/deploy-tool", ""),
    ]);
    for target in BOTH {
        let plugin = defaults.plugin(target);
        assert_eq!(names(&plugin), listed(&[]));
        assert_eq!(
            left_out(&plugin),
            [
                (Part::LspServers, ".lsp.json", None),
                (Part::OutputStyles, "output-styles", None),
                (Part::Workflows, "workflows", None),
                (Part::Themes, "themes", None),
                (Part::Monitors, "monitors/monitors.json", None),
                (Part::Executables, "bin", None),
            ]
        );
    }

    // The rest of Claude Code's keys, and the old top-level places of
    // `themes` and `monitors`, which still load.
    let keys = Source::new(&[
        (
            CLAUDE_CODE,
            r#"{"name": "p", "workflows": "./flows/", "themes": "./t/",
                "monitors": [{"name": "m", "command": "true"}],
                "channels": [{"server": "chat"}]}"#,
        ),
        ("flows/a.js", ""),
        ("workflows/ignored.js", ""),
        ("t/dark.json", "{}"),
        ("bin/tool", ""),
    ]);
    assert_eq!(
        left_out(&keys.plugin(Harness::Claude)),
        [
            (Part::Workflows, CLAUDE_CODE, Some("workflows")),
            (Part::Themes, CLAUDE_CODE, Some("themes")),
            (Part::Monitors, CLAUDE_CODE, Some("monitors")),
            (Part::Executables, "bin", None),
            (Part::Channels, CLAUDE_CODE, Some("channels")),
        ]
    );

    // Codex's, under its object in a root `plugin.json`, which an overlay
    // doesn't add to.
    let openai = Source::new(&[
        (ROOT, include_str!("plugin/codex-openai.json")),
        (
            CODEX,
            r#"{"apps": "./.app.json", "extensions": {"com.openai": {"onboardingSkill": "./x"}}}"#,
        ),
        ("skills/setup/SKILL.md", &skill("setup")),
        ("hooks/hooks.json", &hooks_file("SessionStart")),
        (".app.json", r#"{"apps": {}}"#),
    ]);
    for target in BOTH {
        assert_eq!(
            left_out(&openai.plugin(target)),
            [
                (Part::Hooks, ROOT, Some("extensions.com.openai.hooks")),
                (Part::Apps, ROOT, Some("extensions.com.openai.apps")),
                (
                    Part::OnboardingSkill,
                    ROOT,
                    Some("extensions.com.openai.onboardingSkill")
                ),
            ]
        );
    }

    // Codex's in its compatibility manifest, whether that is the plugin's
    // manifest or the overlay on a root `plugin.json`.
    let overlay = r#"{"apps": "./apps.json",
        "extensions": {"com.openai": {"onboardingSkill": "skills/setup/SKILL.md"}}}"#;
    let codex = Source::new(&[
        (CODEX, overlay),
        ("skills/setup/SKILL.md", &skill("setup")),
        ("apps.json", r#"{"apps": {}}"#),
        (".app.json", r#"{"apps": {}}"#),
    ]);
    let portable = Source(codex.0.clone()).with(ROOT, &root("p"));
    for source in [codex, portable] {
        assert_eq!(
            left_out(&source.plugin(Harness::Codex)),
            [
                (Part::Apps, CODEX, Some("apps")),
                (
                    Part::OnboardingSkill,
                    CODEX,
                    Some("extensions.com.openai.onboardingSkill")
                ),
            ]
        );
    }

    // With no `apps`, or a null one, Codex's compatibility manifest reads
    // `.app.json`. A root `plugin.json` never does.
    for manifest in ["{}", r#"{"apps": null}"#] {
        let default = Source::new(&[(CODEX, manifest), (".app.json", r#"{"apps": {}}"#)]);
        assert_eq!(
            left_out(&default.plugin(Harness::Codex)),
            [(Part::Apps, ".app.json", None)]
        );
        let portable = default.with(ROOT, &root("p"));
        assert_eq!(left_out(&portable.plugin(Harness::Codex)), []);
    }
}

#[test]
fn a_plugin_with_none_of_those_parts_has_none_left_out() {
    let sources = [
        Source::new(&[(ROOT, include_str!("plugin/agent-plugins-minimal.json"))]),
        Source::new(&[
            (ROOT, include_str!("plugin/codex-first-plugin.json")),
            ("skills/hello/SKILL.md", &skill("hello")),
        ]),
        Source::new(&[("skills/review/SKILL.md", &skill("review"))]),
        // Another format's parts are no part of this one.
        Source::new(&[(CLAUDE_CODE, &named("p")), (".app.json", "{}")]),
        Source::new(&[(ROOT, &root("p")), (".lsp.json", "{}"), ("bin/tool", "")]),
        Source::new(&[(CODEX, "{}"), ("themes/dark.json", "{}")]),
        // A key with nothing in it declares nothing, and still replaces
        // its folder. A file isn't a folder.
        Source::new(&[
            (
                CLAUDE_CODE,
                r#"{"name": "p", "userConfig": {}, "channels": [], "lspServers": [],
                    "outputStyles": [], "experimental": {"themes": []}}"#,
            ),
            ("output-styles/terse.md", ""),
            ("themes/dark.json", "{}"),
            ("bin", ""),
        ]),
        Source::new(&[(
            CODEX,
            r#"{"apps": "", "extensions": {"com.openai": {"onboardingSkill": null}}}"#,
        )]),
    ];
    for source in sources {
        for target in BOTH {
            let plugin = source.plugin(target);
            assert_eq!(left_out(&plugin), [], "{:?}", source.0.keys());
        }
    }
}

// spec(PLUGIN): A broken component of a plugin, such as a skill that breaks the Agent Skills specification, a hooks file that isn't one, or an MCP server that breaks its file's format, is an error that names the component's file, and the server if it is one.
#[test]
fn a_broken_component_fails_the_whole_plugin_and_names_its_file() {
    // Each beside a sound component of its kind.
    let sound = [
        ("skills/good/SKILL.md", skill("good")),
        ("hooks/good.json", hooks_file("Stop")),
    ];
    let broken = [
        (
            "skills/bad/SKILL.md",
            "no front matter",
            "skills/bad/SKILL.md",
        ),
        ("hooks/hooks.json", r#"{"Stop": []}"#, "hooks/hooks.json"),
        (
            ".mcp.json",
            r#"{"mcpServers": {"good": {"command": "node"}, "bad": {"url": "https://a"}}}"#,
            ".mcp.json: the server `bad`",
        ),
    ];
    for (path, text, named) in broken {
        let mut source = Source::new(&[
            (
                CLAUDE_CODE,
                r#"{"name": "p", "hooks": "./hooks/good.json"}"#,
            ),
            (path, text),
        ]);
        for (path, text) in &sound {
            source = source.with(path, text);
        }
        // Claude Code loads the broken skill, which gets a warning instead.
        let is_loaded = |target| target == Harness::Claude && path.ends_with("SKILL.md");
        for target in BOTH.into_iter().filter(|target| !is_loaded(*target)) {
            let error = source.read(target).unwrap_err();
            assert!(error.to_string().contains(named), "{error}");
        }
    }
}

// spec(PLUGIN): A key twice in any one object of a plugin's manifest, hooks file, or MCP file, or of the file that an `MCP` source is read from, is an error that names the file and the key, even in an object that `ap` doesn't read.
#[test]
fn a_key_twice_in_any_object_is_an_error_that_names_it() {
    let group = r#"{"Stop": [{"matcher": "a", "matcher": "b", "hooks": []}]}"#;
    let mcp =
        r#"{"type": "stdio", "command": "x", "extensions": {"com.openai": {"a": 1, "a": 2}}}"#;
    let cases = [
        (
            Source::new(&[(CLAUDE_CODE, r#"{"name": "p", "name": "q"}"#)]),
            CLAUDE_CODE,
            "name",
        ),
        (
            Source::new(&[(
                CLAUDE_CODE,
                &format!(r#"{{"name": "p", "hooks": {group}}}"#),
            )]),
            CLAUDE_CODE,
            "hooks.Stop.matcher",
        ),
        (
            Source::new(&[(
                CLAUDE_CODE,
                r#"{"name": "p", "userConfig": {"k": {"type": "string", "type": "number"}}}"#,
            )]),
            CLAUDE_CODE,
            "userConfig.k.type",
        ),
        (
            Source::new(&[(
                ROOT,
                &format!(
                    r#"{{"$schema": "{SCHEMA}", "name": "p", "extensions": {{"com.example": {{"a": 1, "a": 2}}}}}}"#
                ),
            )]),
            ROOT,
            "extensions.com.example.a",
        ),
        (
            Source::new(&[(CODEX, r#"{"name": "p", "interface": {"a": "x", "a": "y"}}"#)]),
            CODEX,
            "interface.a",
        ),
        (
            Source::new(&[("hooks/hooks.json", &format!(r#"{{"hooks": {group}}}"#))]),
            "hooks/hooks.json",
            "hooks.Stop.matcher",
        ),
    ];
    for (source, path, key) in &cases {
        assert_eq!(
            source.problem(path),
            Problem::Repeated(key.to_string()),
            "{key}"
        );
    }
    // `mcp` reads an MCP file, so the error is `mcp`'s.
    let mcp_cases = [
        (
            Source::new(&[
                (ROOT, &root("p")),
                (
                    "mcp.json",
                    &format!(r#"{{"$schema": "{MCP_SCHEMA}", "mcpServers": {{"s": {mcp}}}}}"#),
                ),
            ]),
            "mcp.json",
            "extensions.com.openai.a",
        ),
        (
            Source::new(&[(".mcp.json", r#"{"mcpServers": {}, "mcpServers": {}}"#)]),
            ".mcp.json",
            "mcpServers",
        ),
    ];
    for (source, path, key) in cases.iter().chain(&mcp_cases) {
        for target in BOTH {
            let message = source.read(target).unwrap_err().to_string();
            assert!(
                message.starts_with(&format!("{path}: ")) && message.contains(&format!("`{key}`")),
                "{message}"
            );
        }
    }
}

// spec(PLUGIN): A manifest's `name`, or a key that `ap` reads skills, commands, subagents, hooks, or MCP servers from, is an error that names it when its value is `null` or of a kind the format doesn't take.
#[test]
fn a_component_key_that_is_null_or_the_wrong_kind_is_an_error_that_names_it() {
    let kind = |source: Source, path: &str| match source.problem(path) {
        Problem::Kind(key, _) => key,
        other => panic!("expected the wrong kind, got {other:?}"),
    };
    for value in ["null", "1"] {
        let claude = [
            "name",
            "skills",
            "commands",
            "agents",
            "hooks",
            "mcpServers",
        ];
        for key in claude {
            let manifest = format!(r#"{{"name": "p", "{key}": {value}}}"#);
            let manifest = manifest.replacen(r#""name": "p", "name""#, r#""name""#, 1);
            let source = Source::new(&[(CLAUDE_CODE, &manifest)]);
            assert_eq!(kind(source, CLAUDE_CODE), key, "{manifest}");
        }
        for key in ["name", "skills", "hooks", "mcpServers"] {
            let manifest = format!(r#"{{"{key}": {value}}}"#);
            let source = Source::new(&[(CODEX, &manifest)]);
            assert_eq!(kind(source, CODEX), key, "{manifest}");
        }
        let manifest = format!(r#"{{"$schema": "{SCHEMA}", "name": {value}}}"#);
        assert_eq!(kind(Source::new(&[(ROOT, &manifest)]), ROOT), "name");
    }
}

// spec(PLUGIN): A path that `ap` reads skills, commands, subagents, hooks, or MCP servers from is an error that names it when it doesn't start with `./`, has a `..` part, or names nothing in the plugin.
// spec(PLUGIN): The plugin's root, `./` or `.`, is a path only in a Claude Code manifest's `skills`.
#[test]
fn a_manifest_path_starts_with_dot_slash_and_names_something_in_the_plugin() {
    let files = [
        ("skills/s/SKILL.md", skill("s")),
        ("commands/c.md", String::new()),
        ("hooks/hooks.json", hooks_file("Stop")),
        (".mcp.json", CLAUDE_MCP.to_string()),
    ];
    let source = |manifest: (&str, String)| {
        let mut source = Source::new(&[(manifest.0, &manifest.1)]);
        for (path, text) in &files {
            source = source.with(path, text);
        }
        source
    };
    let claude = |key: &str, raw: &str| {
        let manifest = format!(r#"{{"name": "p", "{key}": "{raw}"}}"#);
        (CLAUDE_CODE, manifest)
    };
    let codex = |key: &str, raw: &str| (CODEX, format!(r#"{{"name": "p", "{key}": "{raw}"}}"#));
    type Manifest = fn(&str, &str) -> (&'static str, String);
    let keys: [(Manifest, &[&str]); 2] = [
        (
            claude,
            &["skills", "commands", "agents", "hooks", "mcpServers"],
        ),
        (codex, &["skills", "hooks", "mcpServers"]),
    ];
    for (manifest, keys) in keys {
        for key in keys {
            for raw in ["hooks/hooks.json", "./../x", "./a/../b", "./nothing"] {
                let (path, text) = manifest(key, raw);
                let problem = source((path, text.clone())).problem(path);
                let expected = match raw {
                    "./nothing" => Problem::NotFound(raw.into()),
                    raw => Problem::Path(raw.into()),
                };
                assert_eq!(problem, expected, "{text}");
                let message = source((path, text)).read(Harness::Claude).unwrap_err();
                assert!(message.to_string().contains(raw), "{message}");
            }
            for raw in ["./", "."] {
                let (path, text) = manifest(key, raw);
                if path == CLAUDE_CODE && *key == "skills" {
                    let plugin = source((path, text)).plugin(Harness::Claude);
                    assert_eq!(names(&plugin)["skills"], ["s"]);
                    continue;
                }
                let problem = source((path, text.clone())).problem(path);
                assert_eq!(problem, Problem::Path(raw.into()), "{text}");
            }
        }
    }
    // Only a whole part is `..`.
    let dots = Source::new(&[
        (CLAUDE_CODE, r#"{"name": "p", "commands": "./a..b.md"}"#),
        ("a..b.md", ""),
    ]);
    assert_eq!(names(&dots.plugin(Harness::Claude))["commands"], ["a..b"]);
}

// spec(PLUGIN): A list in a `hooks` key that Codex loads is an error when it mixes paths and hooks objects.
#[test]
fn a_hooks_list_that_codex_reads_doesnt_mix_paths_and_objects() {
    let mixed = r#"["./hooks/a.json", {"hooks": {"Stop": []}}]"#;
    let what = "a path, a list of paths, a hooks object, or a list of hooks objects";
    let a = hooks_file("A");
    let compatibility = format!(r#"{{"name": "p", "hooks": {mixed}}}"#);
    let source = Source::new(&[(CODEX, &compatibility), ("hooks/a.json", &a)]);
    assert_eq!(source.problem(CODEX), Problem::Kind("hooks", what));
    // Claude Code's `hooks` takes one.
    let claude = r#"{"name": "p", "hooks": ["./hooks/a.json", {"B": [{}]}]}"#;
    let source = Source::new(&[(CLAUDE_CODE, claude), ("hooks/a.json", &a)]);
    assert_eq!(names(&source.plugin(Harness::Claude))["hooks"], ["A", "B"]);
}
