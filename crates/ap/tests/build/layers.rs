use super::harness::download;
use super::mcp::{CLAUDE_MCP, CODEX_MCP, MORE_MCP, json_server, mcp_source};
use super::plugins::{agent_plugin, claude_at, claude_plugin, file_text, plugin_files};
use super::remote_plugins::plugin_remote;
use super::repo::check_clone;
use super::skills::{CLAUDE_SKILLS, skill, skill_names};
use super::*;

// spec(Agentfile reference): Agent+ builds agents from the instructions in an Agentfile.
// spec(Agentfile reference): `ap build` turns an Agentfile into an image in the local store.
// spec(Overview): **Build** instructions are resolved when you run `ap build`.
// spec(Overview): Their content is captured into the image.
#[test]
fn the_example_builds_into_an_image_that_holds_what_it_names() {
    let scratch = Scratch::new("example");
    common::seed_os_layers(&scratch.store());
    let agentfile = common::example(&scratch.root.join("notes"));
    let dir = scratch.project("notes", &agentfile);
    // Each server serves every repository, and GitHub's are fetched from the
    // last one. The two `.mcp.json` files are what GitHub has.
    let own = plugin_remote(&scratch, "jgabor/agent-plus", |_| {});
    let plugins = plugin_remote(&scratch, "anthropics/claude-plugins-official", |work| {
        for (name, manifest) in [
            (
                "github",
                r#"{"github": {"type": "http", "url": "https://api.githubcopilot.com/mcp/",
                    "headers": {"Authorization": "Bearer ${GITHUB_PERSONAL_ACCESS_TOKEN}"}}}"#,
            ),
            (
                "context7",
                r#"{"mcpServers": {"context7": {"type": "http",
                    "url": "https://mcp.context7.com/mcp?client=claude-code-plugin"}}}"#,
            ),
        ] {
            let plugin = work.join("external_plugins").join(name);
            fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
            fs::write(plugin.join(".mcp.json"), manifest).unwrap();
            let named = format!("{{\"name\": \"{name}\"}}\n");
            fs::write(plugin.join(".claude-plugin/plugin.json"), named).unwrap();
        }
    });
    let skills = plugin_remote(&scratch, "anthropics/skills", |work| {
        skill(&work.join("skills/algorithmic-art"));
    });
    let via = PathBuf::from(common::git_server::Proxy::start(skills.server.port).url());

    // Nothing in it is a warning.
    let built = scratch.ap_with(&dir, &["build", "--strict"], &[("https_proxy", &via)]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
    let locked = [
        ("jgabor/agent-plus HEAD", &own),
        ("anthropics/claude-plugins-official main", &plugins),
        ("anthropics/skills main", &skills),
    ]
    .map(|(source, remote)| {
        format!(
            "SOURCE https://github.com/{source} refs/heads/main {}",
            remote.head()
        )
    });
    let mut sources = source_lines(&dir);
    sources.sort();
    let mut expected = locked.to_vec();
    expected.sort();
    assert_eq!(sources, expected);

    // T1's `share` sees where a run with this line starts.
    let workdir = declared("WORKDIR", &["~/git/agent-plus"]);
    assert!(scratch.agent("notes").declared.contains(&workdir));

    // The image is in the store, and holds what each build instruction
    // names, even once the files are gone.
    fs::remove_dir_all(dir.join("fixtures")).unwrap();
    let system = configured(&scratch, "notes", ap::adapter::claude::INSTRUCTIONS).unwrap();
    assert!(system.contains("You are a helpful assistant"), "{system}");
    assert!(holds(
        &layer_image(&scratch, "notes", "ADD ./fixtures/database.sqlite"),
        "rows"
    ));
    let repo = layer_image(&scratch, "notes", "REPO jgabor/agent-plus");
    let clone = unpacked(&scratch, &repo, "/home/agent/git/agent-plus");
    check_clone(&clone, &own.work, own.head());
    let tree = "https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins";
    let plugin = plugin_files(
        &scratch,
        "notes",
        &format!("PLUGIN {tree}/context7"),
        &claude_at(1, "context7"),
    );
    assert!(
        file_text(&plugin, ".mcp.json").contains("https://mcp.context7.com/mcp"),
        "{plugin:?}"
    );
    let art = "SKILL https://github.com/anthropics/skills/tree/main/skills/algorithmic-art";
    let art = layer_image(&scratch, "notes", art);
    assert_eq!(skill_names(&art, CLAUDE_SKILLS), ["algorithmic-art"]);
    // The harness gets the variable, which holds the placeholder in the
    // guest. T1's `connects` sees the proxy swap in the value.
    let servers = configured(&scratch, "notes", CLAUDE_MCP).unwrap();
    let github = json_server(&servers, &["mcpServers"], "github");
    let sent = (github.get("headers")).and_then(|headers| headers.get("Authorization"));
    assert_eq!(
        sent.and_then(|value| value.as_str()),
        Some("Bearer ${GITHUB_PERSONAL_ACCESS_TOKEN}"),
        "{servers}"
    );
}

// spec(Overview): **Run** instructions are stored in the image as declarations and bound each time the agent starts.
// spec(Overview): A run instruction never bakes content from your disk or environment into the image.
// spec(ENV): A host value is never baked into the image.
#[test]
fn a_run_instruction_is_stored_as_written_and_bakes_nothing() {
    let scratch = Scratch::new("run-declared");
    let lines = [
        ("ENV", &["GREETING hello $GREETED"][..]),
        ("SECRET", &["API_TOKEN", "@api.example.com"]),
        ("SECRET", &["NOTE", "visible"]),
        ("AUTH", &["key"]),
        ("SHARE", &["./notes", "rw"]),
        ("WORKDIR", &["~/notes"]),
        ("PERSIST", &["sessions"]),
        ("PERMISSIONS", &["-read:.env"]),
        ("PORT", &["5173"]),
        ("NETWORK", &["-"]),
        ("NETWORK", &["+api.example.com"]),
        ("POLICY", &["-"]),
    ];
    let agentfile: String = (lines.iter())
        .map(|(name, arguments)| format!("{name} {}\n", arguments.join(" ")))
        .collect();
    let dir = scratch.project("notes", &format!("AGENT claude\nOS minimal\n{agentfile}"));
    // Every run instruction is here.
    for definition in agentfile::INSTRUCTIONS {
        if definition.phase == agentfile::Phase::Run {
            let named = lines.iter().any(|(name, _)| *name == definition.name);
            assert!(named, "{}", definition.name);
        }
    }
    fs::create_dir(dir.join("notes")).unwrap();
    let file = "only-in-your-file";
    fs::write(dir.join("notes/.env"), file).unwrap();
    let variables = [
        ("GREETED", "only-in-greeted"),
        ("API_TOKEN", "only-in-api-token"),
        ("NOTE", "only-in-note"),
        ("ANTHROPIC_API_KEY", "only-in-the-key"),
    ];
    let set = variables.map(|(name, value)| (name, Path::new(value)));
    let output = scratch.ap_with(&dir, &["build"], &set);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    let agent = scratch.agent("notes");
    let expected: Vec<Declared> = (lines.iter())
        .map(|(name, arguments)| declared(name, arguments))
        .collect();
    assert_eq!(agent.declared[2..], expected);

    // No layer holds a value, and neither does another file in the store.
    // The OS layer is a stand-in that holds nothing of yours.
    let os = ap::fetch::os("minimal").sha256;
    let layers = Layers::new(scratch.store());
    let compressed = scratch.store().join("zstd-layers");
    let images = (agent.layers.iter())
        .filter(|layer| layer.digest != os)
        .map(|layer| {
            let image = layers.get(&layer.digest).unwrap();
            (layer.instruction.clone(), image)
        });
    let files = (snapshot(&scratch.store()).into_keys())
        .filter(|path| path.is_file() && !path.starts_with(&compressed))
        .map(|path| (path.display().to_string(), fs::read(&path).unwrap()));
    for (place, bytes) in images.chain(files) {
        for value in variables.iter().map(|(_, value)| *value).chain([file]) {
            assert!(!holds(&bytes, value), "{place} holds {value}");
        }
    }

    // Nor does a build depend on one.
    fs::write(dir.join("notes/.env"), "changed").unwrap();
    let out = scratch.build(&dir, &[]);
    assert!(rebuilt(&out).is_empty(), "{out}");
    assert_eq!(scratch.agent("notes").layers, agent.layers);
}

/// `ap` gives each `PLUGIN` line's plugin, and each `MCP` line's source, a
/// directory named after its place among them, so this has one of each. A run
/// reads the `NETWORK` and `PERMISSIONS` lines, and the checks of those in
/// `net` and `share` prove that their order doesn't matter either.
// spec(Format): Apart from `AGENT`, which comes first, instruction order matters only for text: repeated `SYSTEM` values concatenate in file order.
#[test]
fn instruction_order_matters_only_for_text() {
    let scratch = Scratch::new("order");
    let build = |lines: &[&str]| {
        scratch.write_agentfile(
            &scratch.root.join("notes"),
            &format!("AGENT claude\n{}\n", lines.join("\n")),
        );
        scratch.build(&scratch.root.join("notes"), &[]);
        let agent = scratch.agent("notes");
        // The last layer is the configuration, whose content comes below.
        let (_, own) = agent.layers.split_last().unwrap();
        let mut layers: Vec<(String, String)> = (own.iter())
            .map(|layer| (layer.instruction.clone(), layer.digest.clone()))
            .collect();
        layers.sort();
        let mut declared: Vec<(String, Vec<String>)> = (agent.declared.into_iter())
            .map(|line| (line.name, line.arguments))
            .collect();
        declared.sort();
        // The servers of two `MCP` lines come in file order, and each is an
        // entry with a name of its own, so the file's lines are compared,
        // and not their order.
        let (mut files, _) = common::erofs::read_image(&scratch.configuration("notes"));
        files.remove(CLAUDE_MCP);
        let mut servers: Vec<String> = (configured(&scratch, "notes", CLAUDE_MCP).unwrap())
            .lines()
            .map(|line| line.trim_end_matches(',').to_string())
            .collect();
        servers.sort();
        (layers, declared, files, servers)
    };
    let dir = scratch.project("notes", "AGENT claude\n");
    for file in ["a", "b"] {
        fs::write(dir.join(file), file).unwrap();
    }
    skill(&dir.join("review"));
    claude_plugin(&dir.join("lint"), Some("lint"));
    mcp_source(&dir.join("servers"), "mcp.json", MORE_MCP);
    let mut lines = vec![
        "OS minimal",
        "PROMPT Take notes.",
        "MODEL opus",
        "EFFORT high",
        "MODE full",
        "ADD ./a",
        "ADD ./b",
        "SKILL ./review",
        "PLUGIN ./lint",
        "MCP ./servers",
        "MCP docs https://mcp.example.com/mcp",
        "COMPRESSION 4",
        "ENV ONE 1",
        "ENV TWO 2",
        "SECRET TOKEN @mcp.example.com",
        "AUTH login",
        "SHARE ./a /srv/a",
        "WORKDIR ~/notes",
        "PERSIST sessions",
        "PERMISSIONS -read:/srv/a",
        "PORT 5173",
        "NETWORK -",
        "NETWORK +mcp.example.com",
        "POLICY -",
    ];
    let written = build(&lines);
    lines.reverse();
    assert_eq!(build(&lines), written);

    let system = || configured(&scratch, "notes", ap::adapter::claude::INSTRUCTIONS).unwrap();
    lines.extend(["SYSTEM One.", "SYSTEM Two."]);
    build(&lines);
    assert!(system().contains("One.\n\nTwo."), "{}", system());
    let end = lines.len();
    lines.swap(end - 1, end - 2);
    build(&lines);
    assert!(system().contains("Two.\n\nOne."), "{}", system());
}

#[test]
fn a_rebuild_with_nothing_changed_is_a_hit_and_writes_nothing() {
    let scratch = Scratch::new("hit");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSYSTEM ./system.md\nADD ./data\nADD ./src /work\nSHARE ./out\n",
    );
    fs::write(dir.join("system.md"), "Be careful.\n").unwrap();
    fs::write(dir.join("data"), "one").unwrap();
    fs::create_dir_all(dir.join("src/lib")).unwrap();
    fs::write(dir.join("src/lib/main.rs"), "fn main() {}\n").unwrap();
    fs::create_dir(dir.join("out")).unwrap();

    let first = layer_lines(&scratch.build(&dir, &[]));
    assert_eq!(first.len(), 5, "{first:?}");
    // The store already has the OS layer.
    assert_eq!(first[0], ("hit".to_string(), "OS minimal".to_string()));
    assert!(
        first[1..].iter().all(|(status, _)| status == "built"),
        "{first:?}"
    );
    let before = snapshot(&scratch.store());

    let second = layer_lines(&scratch.build(&dir, &[]));
    let labels = |lines: &[(String, String)]| -> Vec<String> {
        lines.iter().map(|(_, label)| label.clone()).collect()
    };
    assert_eq!(labels(&second), labels(&first));
    assert!(
        second.iter().all(|(status, _)| status == "hit"),
        "{second:?}"
    );
    assert_eq!(snapshot(&scratch.store()), before);
}

// spec(Build): Layers are independent, so a change rebuilds only the layers made from what changed, such as the configuration layer for a new `SYSTEM`, or that layer and the plugin's own for a new `PLUGIN` under Codex.
#[test]
fn changing_one_added_file_rebuilds_only_its_layer() {
    let scratch = Scratch::new("one-layer");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nADD ./a\nADD ./b\n");
    fs::write(dir.join("a"), "one").unwrap();
    fs::write(dir.join("b"), "two").unwrap();
    scratch.build(&dir, &[]);
    let before = scratch.agent("notes").layers;

    fs::write(dir.join("b"), "three").unwrap();
    let lines = layer_lines(&scratch.build(&dir, &[]));
    let statuses: Vec<&str> = lines.iter().map(|(status, _)| status.as_str()).collect();
    assert_eq!(statuses, ["hit", "hit", "hit", "built", "hit"], "{lines:?}");
    let after = scratch.agent("notes").layers;
    assert_eq!(after[..3], before[..3]);
    assert_ne!(after[3], before[3]);
    assert_eq!(after[4], before[4]);
    // The layer nothing uses any more is freed.
    assert_eq!(scratch.layer_files().len(), 5);
}

/// The label of each layer that `ap build` didn't find in the store.
fn rebuilt(out: &str) -> Vec<String> {
    (layer_lines(out).into_iter())
        .filter(|(status, _)| status != "hit")
        .map(|(_, label)| label)
        .collect()
}

// spec(Build): **Layers.** The agent's lowest layers are those of its tier's OS image.
// spec(Build): `AGENT` produces one layer, and so does each `ADD`, `REPO`, `SKILL`, `PLUGIN`, and `MCP <source>`.
// spec(Build): `SYSTEM`, `PROMPT`, `MODEL`, `EFFORT`, `MODE`, and `COMPRESSION` produce no layer of their own.
#[test]
fn which_instructions_produce_a_layer_of_their_own() {
    let scratch = Scratch::new("layer-each");
    common::seed_os_layers(&scratch.store());
    let remote = Remote::new(&scratch, "tools");
    let lines = format!(
        "ADD ./a\nREPO {}\nSKILL ./review\nADD ./b\nPLUGIN ./lint\nMCP ./servers\n\
         MCP docs https://mcp.example.com/mcp\n",
        remote.url
    );
    let dir = scratch.project(
        "notes",
        &format!("AGENT claude:2.1.3\nOS standard\n{lines}"),
    );
    fs::write(dir.join("a"), "one").unwrap();
    fs::write(dir.join("b"), "two").unwrap();
    skill(&dir.join("review"));
    claude_plugin(&dir.join("lint"), Some("lint"));
    mcp_source(&dir.join("servers"), "mcp.json", MORE_MCP);
    // The layers the store records for the agent, lowest first.
    let layers = || -> Vec<String> {
        (scratch.agent("notes").layers.into_iter())
            .map(|layer| layer.instruction)
            .collect()
    };
    let repo = format!("REPO {}", remote.url);
    let each = [
        "OS minimal",
        "OS standard",
        "AGENT claude:2.1.3",
        "ADD ./a",
        repo.as_str(),
        "SKILL ./review",
        "ADD ./b",
        "PLUGIN ./lint",
        "MCP ./servers",
        "harness configuration",
    ];
    scratch.build(&dir, &[]);
    assert_eq!(layers(), each);

    scratch.write_agentfile(
        &dir,
        &format!(
            "AGENT claude:2.1.3\nOS standard\nSYSTEM Be careful.\nPROMPT Take notes.\n\
             MODEL opus\nEFFORT high\nMODE full\nCOMPRESSION 9\n{lines}"
        ),
    );
    scratch.build(&dir, &[]);
    assert_eq!(layers(), each);
}

// spec(Build): A harness or OS layer is keyed by its name and the digests of what `ap` downloads for it, and any other layer by the instruction, its arguments, and its resolved inputs: commit SHAs and file hashes.
#[test]
fn a_harness_or_os_layer_is_keyed_by_its_name_and_its_digests() {
    let scratch = Scratch::new("pinned-key");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    let path = dir.join("Agentfile.lock");
    let read = || fs::read_to_string(&path).unwrap();
    let build = |agentfile: &str, lock: &str| {
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        fs::write(&path, lock).unwrap();
        rebuilt(&scratch.build(&dir, &[]))
    };
    let layers = || scratch.agent("notes").layers;
    let none = Vec::<String>::new();
    scratch.build(&dir, &[]);
    let (first, lock) = (layers(), read());

    // The version that the lockfile records, named in the Agentfile.
    assert_eq!(build("AGENT claude:0.0.0\nOS minimal\n", &lock), none);
    assert_eq!((layers(), read()), (first.clone(), lock.clone()));
    // Another version of each, with the same digest.
    let os_version = format!(" {} ", ap::fetch::os_version("minimal"));
    let newer_os = format!("{}0 ", os_version.trim_end());
    let newer = (lock.replace(" claude 0.0.0 ", " claude 0.0.1 ")).replace(&os_version, &newer_os);
    assert!(newer.contains(" claude 0.0.1 ") && newer.contains(&newer_os));
    assert_eq!(build("AGENT claude:0.0.1\nOS minimal\n", &newer), none);
    assert_eq!(layers()[0], first[0]);
    assert_eq!(layers()[1].key, first[1].key);

    // Another tier, which stands on the same `OS minimal` layer.
    common::seed_os_layers(&scratch.store());
    assert_eq!(build("AGENT claude\nOS standard\n", &lock), none);
    let standard = layers();
    assert_eq!(standard[0], first[0]);
    assert_eq!(standard[1].instruction, "OS standard");
    assert_eq!(standard[2..], first[1..]);
    // Another name, with the same version and digest. A build finds an OS
    // layer by its digest, so only the key it records tells the two apart.
    let standard_version = format!(" {} ", ap::fetch::os_version("standard"));
    let same = (read().replace(&standard[1].digest, &first[0].digest))
        .replace(&os_version, &newer_os)
        .replace(&standard_version, &newer_os);
    assert_eq!(same.matches(&newer_os).count(), 2, "{same}");
    assert_eq!(build("AGENT claude\nOS standard\n", &same), none);
    let same = layers();
    assert_eq!(same[1].digest, same[0].digest);
    assert_eq!(same[0].key, first[0].key);
    assert_ne!(same[1].key, same[0].key);

    // Another digest for each.
    let file = common::codex_file();
    let digest = common::digest(&file);
    fs::write(common::cached(&scratch.home, &digest), file).unwrap();
    common::seed_layer(&scratch.store(), &digest);
    let other = (lock.replace(&first[0].digest, &digest))
        .replace(&common::digest(common::HARNESS), &digest);
    let agent = "AGENT claude:0.0.0";
    assert_eq!(build("AGENT claude\nOS minimal\n", &other), [agent]);
    assert_eq!(layers()[0].digest, digest);
    assert_ne!(layers()[0].key, first[0].key);

    // Another harness, with that same digest, and then with each other file
    // that Codex can have added, and changed.
    let file = store::compress(b"another file", 3);
    let changed = common::digest(&file);
    fs::write(common::cached(&scratch.home, &changed), file).unwrap();
    scratch.write_agentfile(&dir, "AGENT codex:0.169.0\nOS minimal\n");
    let agent = ("built".to_string(), "AGENT codex:0.169.0".to_string());
    let (lock, alone) = (read(), format!("{digest} - -"));
    assert!(lock.contains(&alone), "{lock}");
    for files in [
        alone.clone(),
        format!("{digest} {digest} -"),
        format!("{digest} {changed} -"),
        format!("{digest} - {changed}"),
        format!("{digest} {changed} {digest}"),
        format!("{digest} {changed} {changed}"),
    ] {
        fs::write(&path, lock.replace(&alone, &files)).unwrap();
        assert_eq!(harness_line(&scratch.build(&dir, &[])), agent, "{files}");
    }
}

// spec(Build): A harness or OS layer is keyed by its name and the digests of what `ap` downloads for it, and any other layer by the instruction, its arguments, and its resolved inputs: commit SHAs and file hashes.
#[test]
fn a_layer_is_built_again_when_its_instruction_an_argument_or_an_input_changes() {
    let scratch = Scratch::new("layer-key");
    let mut remote = Remote::new(&scratch, "tools");
    let repo = format!("REPO {}", remote.url);
    let agentfile = |first: &str, third: &str| {
        format!("AGENT claude:2.1.3\nOS minimal\n{first}\nADD ./b\n{third}\n{repo}\n")
    };
    let dir = scratch.project("notes", &agentfile("ADD ./a /opt/a", "ADD ./review"));
    fs::write(dir.join("a"), "one").unwrap();
    fs::write(dir.join("b"), "two").unwrap();
    skill(&dir.join("review"));
    scratch.build(&dir, &[]);
    // Nothing changed, so every layer is a hit.
    let out = scratch.build(&dir, &[]);
    assert!(rebuilt(&out).is_empty(), "{out}");

    // The instruction, with the same arguments and files. No two
    // instructions put their content in the same place, so the content
    // changes too.
    scratch.write_agentfile(&dir, &agentfile("ADD ./a /opt/a", "SKILL ./review"));
    assert_eq!(rebuilt(&scratch.build(&dir, &[])), ["SKILL ./review"]);

    // An argument: the same file, from another path, to the same place. The
    // layer holds what it held, and is built again all the same.
    let before = layer_image(&scratch, "notes", "ADD ./a /opt/a");
    fs::write(dir.join("c"), "one").unwrap();
    scratch.write_agentfile(&dir, &agentfile("ADD ./c /opt/a", "SKILL ./review"));
    assert_eq!(rebuilt(&scratch.build(&dir, &[])), ["ADD ./c /opt/a"]);
    assert_eq!(layer_image(&scratch, "notes", "ADD ./c /opt/a"), before);

    // A commit SHA, which `ap update` resolves again, with the same files.
    common::repo::run(
        &remote.work,
        &["commit", "-q", "--allow-empty", "-m", "empty"],
    );
    remote.push();
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(rebuilt(&stdout(&output)), [repo.as_str()]);

    // A file hash, with the same size.
    fs::write(dir.join("b"), "owt").unwrap();
    assert_eq!(rebuilt(&scratch.build(&dir, &[])), ["ADD ./b"]);
}

// spec(Build): A final, small layer holds the harness configuration rendered from `SYSTEM`, `PROMPT`, and `MCP`, and from other instructions where the harness needs them, such as `MODE` for Claude Code and `PLUGIN` for Codex.
// spec(Build): Layers are independent, so a change rebuilds only the layers made from what changed, such as the configuration layer for a new `SYSTEM`, or that layer and the plugin's own for a new `PLUGIN` under Codex.
#[test]
fn the_last_layer_holds_the_configuration_the_adapter_renders() {
    use ap::adapter::{claude, codex};
    // Each harness, with the line that only its configuration renders, that
    // line changed, the file and text the change puts there, and the layer
    // of its own that the change builds, if any.
    for (agent, instructions, servers, (line, changed, own, put, built)) in [
        (
            "claude:2.1.323",
            claude::INSTRUCTIONS,
            CLAUDE_MCP,
            (
                "MODE auto",
                "MODE full",
                claude::SETTINGS,
                "skipDangerous",
                None,
            ),
        ),
        (
            "codex:0.171.0",
            codex::INSTRUCTIONS,
            CODEX_MCP,
            (
                "PLUGIN ./tools",
                "PLUGIN ./tidy",
                CODEX_MCP,
                "tidy@ap",
                Some("PLUGIN ./tidy"),
            ),
        ),
    ] {
        let scratch = Scratch::new(&format!("layer-configuration-{}", &agent[..5]));
        let agentfile = |system: &str, prompt: &str, host: &str, line: &str| {
            format!(
                "AGENT {agent}\nOS minimal\nSYSTEM {system}\nPROMPT {prompt}\n{line}\n\
                 ADD ./big\nMCP ./servers\nMCP docs https://{host}/mcp\n"
            )
        };
        let dir = scratch.project(
            "notes",
            &agentfile("Be careful.", "Take notes.", "one.test", line),
        );
        // The configuration is smaller than this one file, which another
        // layer holds.
        let big = 1 << 20;
        fs::write(dir.join("big"), vec![b'x'; big]).unwrap();
        mcp_source(&dir.join("servers"), "mcp.json", MORE_MCP);
        agent_plugin(&dir.join("tools"), "tools");
        agent_plugin(&dir.join("tidy"), "tidy");
        scratch.build(&dir, &[]);
        let layers = scratch.agent("notes").layers;
        assert_eq!(layers.last().unwrap().instruction, "harness configuration");
        let size = scratch.configuration("notes").len();
        assert!(size < big, "{agent}: the configuration takes {size} bytes");
        let file = |path: &str| configured(&scratch, "notes", path).unwrap_or_default();
        assert!(file(instructions).contains("Be careful."), "{agent}");
        assert_eq!(file("/etc/ap/prompt"), "Take notes.", "{agent}");
        assert!(file(servers).contains("more"), "{agent}: {}", file(servers));
        assert!(
            file(servers).contains("one.test"),
            "{agent}: {}",
            file(servers)
        );
        assert!(!file(own).contains(put), "{agent}: {}", file(own));

        // A change to each one reaches the configuration, and no other
        // layer but a plugin's own.
        for (system, prompt, host, setting, path, text, also) in [
            (
                "Be brief.",
                "Take notes.",
                "one.test",
                line,
                instructions,
                "Be brief.",
                None,
            ),
            (
                "Be brief.",
                "Read notes.",
                "one.test",
                line,
                "/etc/ap/prompt",
                "Read notes.",
                None,
            ),
            (
                "Be brief.",
                "Read notes.",
                "two.test",
                line,
                servers,
                "two.test",
                None,
            ),
            (
                "Be brief.",
                "Read notes.",
                "two.test",
                changed,
                own,
                put,
                built,
            ),
        ] {
            scratch.write_agentfile(&dir, &agentfile(system, prompt, host, setting));
            let out = scratch.build(&dir, &[]);
            let expected: Vec<&str> = also.into_iter().chain(["harness configuration"]).collect();
            assert_eq!(rebuilt(&out), expected, "{agent}: {out}");
            assert!(file(path).contains(text), "{agent}: {}", file(path));
        }
    }
}

// spec(Build): **Store.** Layers are stored by the digest of their uncompressed content and shared across every agent in the store.
#[test]
fn agents_share_their_layers() {
    let scratch = Scratch::new("shared");
    let one = scratch.project("one", SIMPLE);
    let two = scratch.project("two", SIMPLE);
    fs::write(one.join("data"), "same").unwrap();
    fs::write(two.join("data"), "same").unwrap();
    scratch.build(&one, &[]);
    let lines = layer_lines(&scratch.build(&two, &[]));
    assert!(lines.iter().all(|(status, _)| status == "hit"), "{lines:?}");
    assert_eq!(scratch.agent("one").layers, scratch.agent("two").layers);
    assert_eq!(scratch.layer_files().len(), 4);
}

// spec(Text values): **Bare path.** A value that is one [argument](#arguments) and starts with an unquoted `./`, `../`, `/`, or `~/` is the path of a host file whose content is the text.
// spec(Overview): **Build** instructions are resolved when you run `ap build`.
// spec(Overview): Their content is captured into the image.
#[test]
fn a_text_path_is_read_at_build_time() {
    let scratch = Scratch::new("text-path");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSYSTEM ./system.md\nPROMPT ./prompt.md\nADD ./data\n",
    );
    fs::write(dir.join("system.md"), "Be careful.\n").unwrap();
    fs::write(dir.join("prompt.md"), "Review the notes.\n").unwrap();
    fs::write(dir.join("data"), "one").unwrap();
    scratch.build(&dir, &[]);
    let before = scratch.agent("notes").layers;
    let image = scratch.configuration("notes");
    assert!(holds(&image, "Be careful.\n"));
    assert!(holds(&image, "Review the notes.\n"));

    for file in ["system.md", "prompt.md"] {
        fs::write(dir.join(file), "Something else.\n").unwrap();
        let lines = layer_lines(&scratch.build(&dir, &[]));
        let statuses: Vec<&str> = lines.iter().map(|(status, _)| status.as_str()).collect();
        assert_eq!(
            statuses,
            ["hit", "hit", "hit", "built"],
            "{file}: {lines:?}"
        );
    }
    let after = scratch.agent("notes").layers;
    assert_eq!(after[..3], before[..3]);
    assert_ne!(after[3], before[3]);
}

// spec(SYSTEM): The values of repeated `SYSTEM` lines concatenate in file order, separated by a blank line.
#[test]
fn system_values_concatenate_with_a_blank_line() {
    let scratch = Scratch::new("system-join");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSYSTEM One.\nSYSTEM ./two.md\nSYSTEM\n```\nThree.\n```\n",
    );
    // A value's own blank lines are kept.
    fs::write(dir.join("two.md"), "Two.\n\n").unwrap();
    scratch.build(&dir, &[]);
    let image = scratch.configuration("notes");
    assert!(holds(&image, "One.\n\nTwo.\n\n\nThree.\n"));
    assert!(holds(&image, "CLAUDE.md"));
}

#[test]
fn the_adapter_layer_is_the_same_for_two_builds() {
    let agentfile =
        "AGENT claude:2.1.323\nOS minimal\nSYSTEM Be careful.\nMODEL opus\nEFFORT max\nMODE full\n";
    let images: Vec<(String, Vec<u8>)> = ["adapter-one", "adapter-two"]
        .into_iter()
        .map(|name| {
            let scratch = Scratch::new(name);
            let dir = scratch.project("notes", agentfile);
            scratch.build(&dir, &[]);
            let digest = scratch.agent("notes").layers.last().unwrap().digest.clone();
            (digest, scratch.configuration("notes"))
        })
        .collect();
    assert_eq!(images[0].0, images[1].0);
    let image = &images[0].1;
    for text in [
        "CLAUDE.md",
        "Be careful.\n",
        "settings.json",
        "\"DISABLE_AUTOUPDATER\": \"1\"",
        "\"skipDangerousModePermissionPrompt\": true",
        ".claude.json",
        "\"hasCompletedOnboarding\": true",
        "\"hasTrustDialogAccepted\": true",
    ] {
        assert!(holds(image, text), "the layer doesn't hold {text}");
    }
}

#[test]
fn the_codex_adapter_layer_is_the_same_for_two_builds() {
    let agentfile = "AGENT codex:0.169.0\nOS minimal\nSYSTEM Be careful.\nMODEL gpt-5.5-codex\nEFFORT max\nMODE edit\n";
    let images: Vec<(String, Vec<u8>)> = ["codex-adapter-one", "codex-adapter-two"]
        .into_iter()
        .map(|name| {
            let scratch = Scratch::new(name);
            let dir = scratch.project("notes", agentfile);
            scratch.build(&dir, &[]);
            let digest = scratch.agent("notes").layers.last().unwrap().digest.clone();
            (digest, scratch.configuration("notes"))
        })
        .collect();
    assert_eq!(images[0].0, images[1].0);
    let image = &images[0].1;
    for text in [
        "AGENTS.md",
        "Be careful.\n",
        "config.toml",
        "check_for_update_on_startup = false",
        "screen_reader_detection_done = true",
    ] {
        assert!(holds(image, text), "the layer doesn't hold {text}");
    }
}

#[test]
fn literal_text_is_captured_too() {
    let scratch = Scratch::new("text-literal");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nSYSTEM Be careful.\n");
    scratch.build(&dir, &[]);
    let before = scratch.agent("notes").layers;
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nSYSTEM Be bold.\n");
    scratch.build(&dir, &[]);
    assert_ne!(scratch.agent("notes").layers, before);
}

// spec(Overview): **Run** instructions are stored in the image as declarations and bound each time the agent starts.
// spec(Overview): A run instruction never bakes content from your disk or environment into the image.
#[test]
fn an_image_stores_a_share_as_a_request() {
    let scratch = Scratch::new("share-request");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSHARE ./notes\nSHARE ./work rw\nSHARE ./todo.md ro\n",
    );
    let yours = [
        ("notes/shared.md", "A note that only your files hold.\n"),
        ("work/plan.md", "A plan that only your files hold.\n"),
        ("todo.md", "A list that only your files hold.\n"),
    ];
    for (path, text) in yours {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    scratch.build(&dir, &[]);
    let agent = scratch.agent("notes");
    for share in [
        declared("SHARE", &["./notes"]),
        declared("SHARE", &["./work", "rw"]),
        declared("SHARE", &["./todo.md", "ro"]),
    ] {
        assert!(agent.declared.contains(&share), "{:?}", agent.declared);
    }
    // The OS layer is a stand-in that holds nothing of yours.
    let layers = Layers::new(scratch.store());
    let os = ap::fetch::os("minimal").sha256;
    for layer in agent.layers.iter().filter(|layer| layer.digest != os) {
        let image = layers.get(&layer.digest).unwrap();
        for (path, text) in yours {
            assert!(!holds(&image, text), "{path} is in {}", layer.digest);
        }
    }

    // Your files can change, and no layer does.
    fs::write(dir.join("notes/shared.md"), "Changed.\n").unwrap();
    fs::write(dir.join("notes/more.md"), "More.\n").unwrap();
    fs::write(dir.join("todo.md"), "Changed too.\n").unwrap();
    let lines = layer_lines(&scratch.build(&dir, &[]));
    assert!(lines.iter().all(|(status, _)| status == "hit"), "{lines:?}");
    assert_eq!(scratch.agent("notes").layers, agent.layers);
}

// spec(Run): **Headless or interactive.** A run is headless when it has a non-empty prompt, either `PROMPT` or `-p`/`--prompt` on the command line.
#[test]
fn an_empty_prompt_is_not_recorded_so_its_runs_are_interactive() {
    let scratch = Scratch::new("empty-prompt");
    let dir = scratch.project("quiet", "AGENT claude:2.1.319\nOS minimal\nPROMPT \"\"\n");
    scratch.build(&dir, &[]);
    assert_eq!(
        scratch.agent("quiet").declared,
        [
            declared("AGENT", &["claude:2.1.319"]),
            declared("OS", &["minimal"]),
        ]
    );
}

#[test]
fn settings_and_run_instructions_are_recorded() {
    let scratch = Scratch::new("recorded");
    let dir = scratch.project(
        "notes",
        "AGENT claude:2.1.319\n\
         OS minimal\n\
         SYSTEM Be careful.\n\
         PROMPT Take notes.\n\
         MODEL opus\n\
         EFFORT high\n\
         MODE auto\n\
         ADD ./data\n\
         ENV LOG_LEVEL debug\n\
         SHARE ./out rw\n\
         WORKDIR ~/out\n\
         NETWORK +example.com\n",
    );
    fs::write(dir.join("data"), "one").unwrap();
    fs::create_dir(dir.join("out")).unwrap();
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    scratch.build(&dir, &[]);
    let agent = scratch.agent("notes");
    assert_eq!(
        agent.declared,
        [
            declared("AGENT", &["claude:2.1.319"]),
            declared("OS", &["minimal"]),
            declared("PROMPT", &[]),
            declared("MODEL", &["opus"]),
            declared("EFFORT", &["high"]),
            declared("MODE", &["auto"]),
            declared("ADD", &["./data"]),
            declared("ENV", &["LOG_LEVEL debug"]),
            declared("SHARE", &["./out", "rw"]),
            declared("WORKDIR", &["~/out"]),
            declared("NETWORK", &["+example.com"]),
        ]
    );
    // Nothing is resolved, so the lockfile is only read.
    assert_eq!(
        fs::read_to_string(dir.join("Agentfile.lock")).unwrap(),
        lock
    );
    let mut names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["Agentfile", "Agentfile.lock", "data", "out"]);
}

/// The line `ap build` printed for the harness layer.
pub(super) fn harness_line(out: &str) -> (String, String) {
    layer_lines(out)
        .into_iter()
        .find(|(_, label)| label.starts_with("AGENT "))
        .expect("no harness layer")
}

// spec(Build): A kernel, OS, or harness layer is downloaded once, however many agents use it.
#[test]
fn agents_that_lock_one_harness_share_its_layer() {
    let scratch = Scratch::new("harness-shared");
    let one = scratch.project("one", "AGENT claude\nOS minimal\nSYSTEM One.\n");
    let two = scratch.project("two", "AGENT claude\nOS minimal\nSYSTEM Two.\n");
    let first = scratch.build(&one, &[]);
    assert_eq!(
        harness_line(&first),
        ("built".to_string(), "AGENT claude:0.0.0".to_string())
    );
    let second = scratch.build(&two, &[]);
    assert_eq!(
        harness_line(&second),
        ("hit".to_string(), "AGENT claude:0.0.0".to_string())
    );
    let (one, two) = (scratch.agent("one").layers, scratch.agent("two").layers);
    assert_eq!(one[1], two[1]);
    assert_eq!(one[1].instruction, "AGENT claude:0.0.0");
    // The OS, one harness layer, and each agent's own configuration.
    assert_eq!(scratch.layer_files().len(), 4);
    let image = Layers::new(scratch.store()).get(&one[1].digest).unwrap();
    assert!(holds(&image, std::str::from_utf8(common::HARNESS).unwrap()));
    assert!(holds(&image, "claude"));
}

/// An agent's bottom layers are its tier's OS image, lowest first, and the
/// lockfile records each one, for both architectures. An Agentfile with no
/// `OS` line gets the `desktop` tier's. A lock that records another tier's
/// image gets the one `ap` pins for this tier.
// spec(OS): `OS` chooses one of three curated operating system images.
// spec(OS): The default is `desktop`.
// spec(Build): A lockfile that records no OS image for the agent's tier, because it is from before `ap` recorded one or because `OS` changed, gets the one that `ap` pins for that tier.
// spec(Build): **Layers.** The agent's lowest layers are those of its tier's OS image.
#[test]
fn each_tier_builds_on_the_layers_of_its_image() {
    let scratch = Scratch::new("os-tiers");
    common::seed_os_layers(&scratch.store());
    // Written out, because `ap` reads each tier's layers from the table that
    // `ap::lock::pinned` reads.
    let minimal = &["OS minimal"][..];
    let standard = &["OS minimal", "OS standard"][..];
    let desktop = &["OS minimal", "OS standard", "OS desktop", "OS compositor"][..];
    for (agentfile, os, labels) in [
        ("AGENT claude\nOS standard\n", Os::Standard, standard),
        ("AGENT claude\nOS desktop\n", Os::Desktop, desktop),
        ("AGENT claude\n", Os::Desktop, desktop),
        ("AGENT claude\nOS minimal\n", Os::Minimal, minimal),
    ] {
        let dir = scratch.project("notes", agentfile);
        let out = scratch.build(&dir, &[]);
        let lines = layer_lines(&out);
        let agent = scratch.agent("notes");
        let built: Vec<(&str, &str)> = (lines.iter())
            .map(|(status, label)| (&**status, &**label))
            .take_while(|(_, label)| label.starts_with("OS "))
            .collect();
        let hits: Vec<(&str, &str)> = labels.iter().map(|label| ("hit", *label)).collect();
        assert_eq!(built, hits, "{agentfile}");
        assert!(lines[labels.len()].1.starts_with("AGENT "), "{out}");
        for (index, image) in ap::lock::pinned(os).iter().enumerate() {
            assert_eq!(agent.layers[index].digest, image.own());
            assert_eq!(agent.layers[index].instruction, labels[index]);
        }
        let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
        let (header, rest) = lock.split_once('\n').unwrap();
        assert_eq!(header, "LOCK 1", "{lock}");
        let (harness, os_lines) = rest.split_once('\n').unwrap();
        assert!(harness.starts_with("HARNESS claude "), "{lock}");
        let locked: Vec<&str> = (os_lines.lines())
            .map(|line| &line[..line.match_indices(' ').nth(1).unwrap().0])
            .collect();
        assert_eq!(locked, labels, "{agentfile}");
        assert_eq!(os_lines, common::os_lines(os), "{agentfile}");
        for (line, label) in os_lines.lines().zip(labels) {
            for arch in Arch::ALL {
                let pin = ap::fetch::os_on(arch, &label["OS ".len()..]);
                let digest = format!(" {} {}", arch.name(), pin.sha256);
                assert!(line.contains(&digest), "{line}");
            }
        }
    }
}

/// The `OS` layers of the agent `name`, each with its digest, lowest first.
fn os_layers(scratch: &Scratch, name: &str) -> Vec<(String, String)> {
    (scratch.agent(name).layers.into_iter())
        .filter(|layer| layer.instruction.starts_with("OS "))
        .map(|layer| (layer.instruction, layer.digest))
        .collect()
}

/// Whatever else an Agentfile says, its agent stands on the OS layers `ap`
/// pins for its tier, and a file it adds over the OS's own goes in a layer
/// of its own.
// spec(OS): The OS images are not customizable.
// spec(OS): Every harness gets the same filesystem, toolchains, and browser.
#[test]
fn every_agent_on_a_tier_stands_on_the_same_os_layers() {
    let scratch = Scratch::new("os-same");
    for (word, os) in [
        ("minimal", Os::Minimal),
        ("standard", Os::Standard),
        ("desktop", Os::Desktop),
    ] {
        // A rebuild frees each layer that no agent uses.
        common::seed_os_layers(&scratch.store());
        let pinned: Vec<(String, String)> = (ap::lock::pinned(os).iter())
            .map(|image| {
                (
                    format!("OS {}", image.layer.name()),
                    image.own().to_string(),
                )
            })
            .collect();
        let stored = |digest: &str| fs::read(scratch.store().join("zstd-layers").join(digest));
        let before: Vec<Vec<u8>> = (pinned.iter())
            .map(|(_, digest)| stored(digest).unwrap())
            .collect();
        let claude = scratch.project(
            "claude",
            &format!("AGENT claude\nOS {word}\nSYSTEM Be careful.\nADD ./chromium /opt/chromium\n"),
        );
        fs::write(claude.join("chromium"), "not Chromium").unwrap();
        let codex = scratch.project(
            "codex",
            &format!("AGENT codex:0.169.0\nOS {word}\nMODEL o3\n"),
        );
        scratch.build(&claude, &[]);
        scratch.build(&codex, &[]);

        assert_eq!(os_layers(&scratch, "claude"), pinned, "{word}");
        assert_eq!(os_layers(&scratch, "codex"), pinned, "{word}");
        let after: Vec<Vec<u8>> = (pinned.iter())
            .map(|(_, digest)| stored(digest).unwrap())
            .collect();
        assert_eq!(after, before, "{word}");
        let added = layer_image(&scratch, "claude", "ADD ./chromium /opt/chromium");
        assert!(holds(&added, "not Chromium"));
    }
}

/// The pinned OS layer is every agent's bottom layer, which a build finds in
/// the store and doesn't download again.
#[test]
fn the_os_layer_is_the_bottom_layer() {
    let scratch = Scratch::new("os-bottom");
    let dir = scratch.project("notes", SIMPLE);
    fs::write(dir.join("data"), "one").unwrap();
    let lines = layer_lines(&scratch.build(&dir, &[]));
    assert_eq!(lines[0], ("hit".to_string(), "OS minimal".to_string()));
    let bottom = &scratch.agent("notes").layers[0];
    assert_eq!(bottom.digest, ap::fetch::os("minimal").sha256);
    assert_eq!(bottom.instruction, "OS minimal");
}

// spec(Build): When no other build is storing layers, they also free every other layer that nothing needs, such as one that a failed or killed build stored.
#[test]
fn a_layer_that_a_failed_build_stored_is_freed_by_ap_rm() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new("failed-record");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nADD ./src\n");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/data"), "one").unwrap();
    scratch.build(&dir, &[]);
    let recorded = scratch.agent("notes");
    let before = scratch.layer_files();

    // The rebuild stores the new layer, then can't write the record.
    fs::write(dir.join("src/data"), "two").unwrap();
    let agents = scratch.store().join("agents");
    let mode = |mode| fs::set_permissions(&agents, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o500);
    let failed = scratch.ap(&dir, &["build"]);
    mode(0o700);
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    assert_eq!(scratch.agent("notes"), recorded);
    assert_eq!(scratch.layer_files().len(), before.len() + 1);

    let rm = scratch.ap(&dir, &["rm", "notes"]);
    assert_eq!(rm.status.code(), Some(0), "{}", stderr(&rm));
    assert_eq!(scratch.layer_files(), Vec::<String>::new());
}

/// The directory in the store of `scratch` that `ap` downloads a kernel into.
fn kernels(scratch: &Scratch) -> PathBuf {
    let kernel = ap::store::Store::new(scratch.store()).path(&common::digest(b"kernel"));
    kernel.unwrap().parent().unwrap().to_path_buf()
}

/// Calls `check` with each command that frees layers, on an agent that this
/// builds: a rebuild that changes the agent, then `ap rm`.
fn each_command_that_frees(scratch: &Scratch, check: impl Fn(&dyn Fn())) {
    scratch.build_offline();
    let dir = scratch.root.join("offline");
    check(&|| {
        fs::write(dir.join("data"), "two").unwrap();
        scratch.build(&dir, &[]);
    });
    check(&|| {
        let rm = scratch.ap(&dir, &["rm", "offline"]);
        assert_eq!(rm.status.code(), Some(0), "{}", stderr(&rm));
    });
}

// spec(Build): They also remove a kernel that a killed `ap` left unfinished there, and keep one that another `ap` is still downloading.
#[test]
fn a_kernel_that_a_killed_ap_left_unfinished_is_freed() {
    let scratch = Scratch::new("killed-kernel");
    let kernels = kernels(&scratch);
    each_command_that_frees(&scratch, |free| {
        drop(download(&kernels));
        assert_ne!(unfinished(&kernels), [""; 0], "the kill left nothing");
        free();
        assert_eq!(unfinished(&kernels), [""; 0]);
    });
}

// spec(Build): They also remove a kernel that a killed `ap` left unfinished there, and keep one that another `ap` is still downloading.
#[test]
fn a_kernel_that_another_ap_is_downloading_stays() {
    let scratch = Scratch::new("live-kernel");
    let kernels = kernels(&scratch);
    let _download = download(&kernels);
    let live = unfinished(&kernels);
    each_command_that_frees(&scratch, |free| {
        free();
        assert_eq!(unfinished(&kernels), live);
    });
}

// spec(ADD): `ap build` keeps up to 16 MiB of a line's files in memory, reads each file that doesn't fit again as it writes the layer, and fails when one of those changed in between.
#[cfg(target_os = "linux")]
#[test]
fn a_build_takes_less_memory_than_the_files_that_its_lines_name() {
    const MEMORY: u64 = 256 << 20;
    let scratch = Scratch::new("larger-than-memory");
    let lines = [
        "ADD ./tools",
        "SKILL ./tools",
        "MCP ./tools",
        "PLUGIN ./tools",
    ];
    let agentfile = format!("AGENT claude\nOS minimal\n{}\n", lines.join("\n"));
    let dir = scratch.project("large", &agentfile);
    let tools = dir.join("tools");
    skill(&tools);
    fs::write(tools.join(".mcp.json"), r#"{"mcpServers": {}}"#).unwrap();
    fs::create_dir(tools.join(".claude-plugin")).unwrap();
    let manifest = tools.join(".claude-plugin/plugin.json");
    fs::write(manifest, r#"{"name": "tools"}"#).unwrap();
    common::sparse(&tools.join("data"), b"", MEMORY + 1);

    let mut ap = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_memory(&mut ap, MEMORY);
    let output = ap.output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let built = layer_lines(&stdout(&output));
    for line in lines {
        assert!(built.contains(&("built".into(), line.into())), "{built:?}");
    }
}
