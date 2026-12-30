//! Reads a marketplace manifest's entries, as Claude Code's and Codex's
//! publishers say. The fixtures follow the examples in their documentation.

use std::collections::BTreeMap;
use std::io;

use agentfile::{Form, Harness, Remote};
use extensions::json::{self, Layout};
use extensions::marketplace::{self, Entry, EntryProblem, Error, Format, Problem, Source};
use extensions::mcp::MAX_FILE;
use extensions::plugin::{self, CLAUDE_CODE};

fn read(format: Format, text: &str) -> Result<Vec<Entry>, Error> {
    marketplace::read(format, |path| {
        assert_eq!(path, format.file());
        Ok(text.as_bytes().to_vec())
    })
}

fn entries(format: Format, text: &str) -> Vec<(String, Source)> {
    let read = read(format, text).unwrap_or_else(|error| panic!("{error}"));
    (read.into_iter())
        .map(|entry| (entry.name, entry.source))
        .collect()
}

fn problem(format: Format, text: &str) -> Problem {
    match read(format, text) {
        Err(Error::Invalid { path, problem }) => {
            assert_eq!(path, format.file());
            problem
        }
        other => panic!("{other:?}"),
    }
}

fn path(dir: &str) -> Source {
    Source::Path(dir.to_string())
}

/// A git source at `subdirectory` and `reference`, where empty is none.
fn git(repository: &str, subdirectory: &str, reference: &str) -> Source {
    let some = |text: &str| Some(text.to_string()).filter(|text| !text.is_empty());
    Source::Git(Remote {
        form: Form::Git,
        repository: repository.to_string(),
        subdirectory: some(subdirectory),
        reference: some(reference),
    })
}

/// A manifest with one entry `p`, whose source is `source`.
fn one(source: &str) -> String {
    format!(r#"{{"name": "m", "plugins": [{{"name": "p", "source": {source}}}]}}"#)
}

// The checks of plugins prove which manifests each format has.
// spec(PLUGIN): | Claude Code | `.claude-plugin/plugin.json` | `.claude-plugin/marketplace.json` |
// spec(PLUGIN): | Codex | The Agent Plugins 1.0 `plugin.json` at the plugin root, with `.codex-plugin/plugin.json` as a fallback | `.agents/plugins/marketplace.json` |
#[test]
fn each_format_has_its_own_file() {
    assert_eq!(Format::ClaudeCode.file(), ".claude-plugin/marketplace.json");
    assert_eq!(Format::Codex.file(), ".agents/plugins/marketplace.json");
}

#[test]
fn a_claude_code_entry_names_a_directory_in_the_marketplace() {
    let text = include_str!("marketplace/claude-code-my-marketplace.json");
    assert_eq!(
        entries(Format::ClaudeCode, text),
        [
            ("first".to_string(), path("plugins/my-first-plugin")),
            ("root".to_string(), path("")),
            ("bare".to_string(), path("plugins/formatter")),
            (
                "hub".to_string(),
                git("https://github.com/your-org/formatter", "", "")
            ),
            ("dots".to_string(), path("a/b")),
        ]
    );
}

#[test]
fn a_codex_entry_names_a_local_directory() {
    let text = include_str!("marketplace/codex-local-repo.json");
    assert_eq!(
        entries(Format::Codex, text),
        [
            ("my-plugin".to_string(), path("plugins/my-plugin")),
            ("text".to_string(), path("plugins/text")),
            ("npm".to_string(), Source::Other("npm".to_string())),
        ]
    );
}

#[test]
fn a_path_that_leaves_the_marketplace_or_has_no_dot_slash_fails() {
    for (format, source) in [
        (Format::ClaudeCode, r#""./../plugins/x""#),
        (Format::ClaudeCode, r#""plugins/x""#),
        (Format::ClaudeCode, r#""./plugins\\x""#),
        // A bare name needs `metadata.pluginRoot`.
        (Format::ClaudeCode, r#""x""#),
        (Format::Codex, r#"{"source": "local", "path": "x"}"#),
        (
            Format::Codex,
            r#"{"source": "local", "path": "./a/../../x"}"#,
        ),
    ] {
        let Problem::Entry(name, EntryProblem::Path(_)) = problem(format, &one(source)) else {
            panic!("{source}");
        };
        assert_eq!(name, "p");
    }
}

// spec(PLUGIN): `url` is that, a URL, or `user@host:path`.
#[test]
fn an_entry_names_a_git_repository_by_any_kind_of_git_source() {
    let sha = "5f0c6e1b2a3d4c5b6a7f8e9d0c1b2a3f4e5d6c7b";
    let hub = "https://github.com/me/tools";
    let cases = [
        (
            r#""github", "repo": "me/tools""#.to_string(),
            git(hub, "", ""),
        ),
        (
            r#""github", "repo": "me/tools", "ref": "v1""#.to_string(),
            git(hub, "", "v1"),
        ),
        (
            format!(r#""github", "repo": "me/tools", "ref": "v1", "sha": "{sha}""#),
            git(hub, "", sha),
        ),
        (
            r#""url", "url": "https://example.com/a/b.git""#.to_string(),
            git("https://example.com/a/b.git", "", ""),
        ),
        (
            format!(r#""url", "url": "me/tools", "path": "./x/y/", "sha": "{sha}""#),
            git(hub, "x/y", sha),
        ),
        (
            r#""url", "url": "git@example.com:a/b.git", "ref": "main""#.to_string(),
            git("git@example.com:a/b.git", "", "main"),
        ),
        (
            r#""git-subdir", "url": "ssh://git@example.com/a", "path": "x""#.to_string(),
            git("ssh://git@example.com/a", "x", ""),
        ),
        // Text that is blank counts as none.
        (
            r#""git-subdir", "url": " me/tools ", "path": ".", "ref": "", "sha": null"#.to_string(),
            git(hub, "", ""),
        ),
    ];
    for (source, expected) in cases {
        for format in [Format::ClaudeCode, Format::Codex] {
            let text = one(&format!(r#"{{"source": {source}}}"#));
            assert_eq!(
                entries(format, &text),
                [("p".to_string(), expected.clone())],
                "{source}"
            );
        }
    }
}

#[test]
fn a_git_source_that_names_no_repository_or_leaves_it_is_broken() {
    let repo = |raw: &str| EntryProblem::Repo(raw.to_string());
    let url = |raw: &str| EntryProblem::Url(raw.to_string());
    let below = |raw: &str| EntryProblem::Subdirectory(raw.to_string());
    let cases = [
        (r#""github""#, EntryProblem::Source),
        (r#""github", "repo": 3"#, EntryProblem::Source),
        (r#""url", "url": " ""#, EntryProblem::Source),
        (r#""git-subdir", "url": "me/tools""#, EntryProblem::Source),
        (r#""github", "repo": "tools""#, repo("tools")),
        (r#""github", "repo": "me/tools/x""#, repo("me/tools/x")),
        (r#""github", "repo": "../tools""#, repo("../tools")),
        (
            r#""github", "repo": "https://example.com/a""#,
            repo("https://example.com/a"),
        ),
        (r#""url", "url": "-u@x:y""#, url("-u@x:y")),
        (r#""url", "url": "https://x/a b""#, url("https://x/a b")),
        (r#""url", "url": "/srv/tools""#, url("/srv/tools")),
        (
            r#""git-subdir", "url": "me/tools", "path": "../x""#,
            below("../x"),
        ),
        (r#""url", "url": "me/tools", "path": "a\\b""#, below("a\\b")),
    ];
    for (source, expected) in cases {
        for format in [Format::ClaudeCode, Format::Codex] {
            let text = one(&format!(r#"{{"source": {source}}}"#));
            assert_eq!(
                entries(format, &text),
                [("p".to_string(), Source::Broken(expected.clone()))],
                "{source}"
            );
        }
    }
}

/// What the entry `p` with the source `source` and the keys `keys` makes of
/// the plugin whose files are `files`, for Claude Code.
fn merge(
    source: &str,
    keys: &str,
    files: &[(&str, &str)],
) -> Result<Option<plugin::Merged>, plugin::Error> {
    merge_for(Format::ClaudeCode, Harness::Claude, source, keys, files)
}

/// As [`merge`], for an entry of a marketplace in `format`, and for `target`.
fn merge_for(
    format: Format,
    target: Harness,
    source: &str,
    keys: &str,
    files: &[(&str, &str)],
) -> Result<Option<plugin::Merged>, plugin::Error> {
    let text = format!(
        r#"{{"plugins": [{{"name": "p", "source": "{source}", "version": "2", {keys}}}]}}"#
    );
    let mut read = read(format, &text).unwrap_or_else(|error| panic!("{error}"));
    let Some(components) = read.remove(0).components else {
        return Ok(None);
    };
    let files: BTreeMap<&str, &str> = files.iter().copied().collect();
    components.merge(target, files.keys().copied(), |path| {
        Ok(files[path].as_bytes())
    })
}

/// The manifest that [`merge`] makes, and the files that go.
fn merged(source: &str, keys: &str, files: &[(&str, &str)]) -> (json::Value, Vec<String>) {
    let merged = merge(source, keys, files).unwrap_or_else(|error| panic!("{error}"));
    let merged = merged.unwrap_or_else(|| panic!("{keys} adds nothing"));
    let manifest = json::object(&merged.manifest, MAX_FILE).unwrap();
    (manifest, merged.removed)
}

/// The value of `key` in the manifest that [`merge`] makes, as JSON.
fn value(keys: &str, files: &[(&str, &str)], key: &str) -> String {
    let (manifest, _) = merged("./p", keys, files);
    let value = manifest.get(key).unwrap_or_else(|| panic!("no {key}"));
    json::text(value, Layout::Compact)
}

const MANIFEST: (&str, &str) = (CLAUDE_CODE, r#"{"name": "own", "version": "1"}"#);

#[test]
fn an_entry_with_no_component_changes_nothing() {
    assert_eq!(merge("./p", r#""keywords": ["x"]"#, &[]).unwrap(), None);
    // These count only for a plugin with no manifest.
    let servers = r#""mcpServers": {"s": {"command": "s"}}, "strict": false"#;
    assert_eq!(merge("./p", servers, &[MANIFEST]).unwrap(), None);
    // A Codex entry adds only components that Codex takes, and `null` is none.
    let keys = r#""category": "x", "commands": "./c", "agents": "./a", "skills": null"#;
    let merged = merge_for(Format::Codex, Harness::Codex, "./p", keys, &[]);
    assert_eq!(merged.unwrap(), None);
}

#[test]
fn an_entry_is_the_manifest_of_a_plugin_with_none() {
    let keys = r#""commands": "./more", "lspServers": {"l": {}}, "strict": false"#;
    let (manifest, removed) = merged("./p", keys, &[("commands/a.md", "A")]);
    assert_eq!(
        json::text(&manifest, Layout::Compact),
        r#"{"name":"p","version":"2","lspServers":{"l":{}},"commands":["./commands","./more"]}"#
    );
    assert!(removed.is_empty(), "{removed:?}");
}

#[test]
fn an_entry_s_paths_add_to_the_plugin_s_own() {
    let own = r#"{"name": "own", "agents": "./a.md", "commands": ["./c.md"]}"#;
    let listed = [(CLAUDE_CODE, own)];
    assert_eq!(value(r#""agents": "./b.md""#, &listed, "name"), r#""own""#);
    assert_eq!(
        value(r#""agents": "./b.md""#, &listed, "agents"),
        r#"["./a.md","./b.md"]"#
    );
    assert_eq!(
        value(r#""commands": "./d.md""#, &listed, "commands"),
        r#"["./c.md","./d.md"]"#
    );
    // The key replaces these default locations, so they are listed too.
    let files = [
        MANIFEST,
        ("agents/a.md", "A"),
        ("output-styles/o.md", "O"),
        ("themes/t.json", "{}"),
    ];
    assert_eq!(
        value(r#""agents": "./b.md""#, &files, "agents"),
        r#"["./agents/a.md","./b.md"]"#
    );
    assert_eq!(
        value(r#""outputStyles": "./x""#, &files, "outputStyles"),
        r#"["./output-styles","./x"]"#
    );
    assert_eq!(
        value(r#""themes": "./x""#, &files, "themes"),
        r#"["./themes","./x"]"#
    );
    let own = r#"{"name": "own", "experimental": {"themes": "./t"}}"#;
    let experimental = [(CLAUDE_CODE, own)];
    let entry = r#""experimental": {"themes": "./x"}"#;
    assert_eq!(
        value(entry, &experimental, "experimental"),
        r#"{"themes":["./t","./x"]}"#
    );
    let own =
        r#"{"name": "own", "experimental": {"themes": "./t", "experimental": {"themes": "./u"}}}"#;
    assert_eq!(
        value(entry, &[(CLAUDE_CODE, own)], "experimental"),
        r#"{"themes":["./t","./x"],"experimental":{"themes":"./u"}}"#
    );
    // A plugin that is one skill keeps it, after those that the entry adds.
    let skill = [MANIFEST, ("SKILL.md", "S"), ("extra/SKILL.md", "E")];
    assert_eq!(
        value(r#""skills": "./extra""#, &skill, "skills"),
        r#"["./extra","./"]"#
    );
}

#[test]
fn an_entry_that_names_its_commands_keeps_the_plugin_s_own_names() {
    let files = [MANIFEST, ("commands/a.md", "A"), ("commands/x/b.md", "B")];
    let entry = r#""commands": {"go": {"source": "./go.md"}, "text": {"content": "T"}}"#;
    assert_eq!(
        value(entry, &files, "commands"),
        r#"{"a":{"source":"./commands/a.md"},"x:b":{"source":"./commands/x/b.md"},"go":{"source":"./go.md"}}"#
    );
    // A file is one command, whatever the entry calls it.
    let entry =
        r#""commands": {"a": {"source": "./commands/a.md"}, "c": {"source": "./commands/x/b.md"}}"#;
    assert_eq!(
        value(entry, &files, "commands"),
        r#"{"a":{"source":"./commands/a.md"},"x:b":{"source":"./commands/x/b.md"}}"#
    );
    // What it says of a command that the manifest declares counts.
    let own = |commands: &str, entry: &str| {
        let own = format!(r#"{{"name": "own", "commands": {commands}}}"#);
        let entry = format!(r#""commands": {{"go": {entry}}}"#);
        let files = [(CLAUDE_CODE, &own[..]), ("c/x.md", "X"), ("c/y.md", "Y")];
        value(&entry, &files, "commands")
    };
    let in_folder = r#"{"source":"./c/x.md","description":"Go"}"#;
    let both = format!(r#"{{"go":{in_folder},"y":{{"source":"./c/y.md"}}}}"#);
    assert_eq!(own(r#""./c""#, in_folder), both);
    assert_eq!(own(r#"["./c", "./c/", "./c"]"#, in_folder), both);
    let go = r#"{"source":"./x.md","description":"Go"}"#;
    let said = format!(r#"{{"go":{go}}}"#);
    assert_eq!(own(r#"["./x.md"]"#, go), said);
    assert_eq!(own(r#"{"go": {"source": "./x.md"}}"#, go), said);
    assert_eq!(own(r#"{"go": {"content": "T"}}"#, go), said);
    assert_eq!(
        own(r#"{"go": {"source": "./y.md"}, "t": {"content": "T"}}"#, go),
        format!(r#"{{"y":{{"source":"./y.md"}},"go":{go},"t":{{"content":"T"}}}}"#)
    );
    // A folder's commands have their own names, whatever the object calls it.
    let folder = r#"{"source":"./c","description":"Not used."}"#;
    let plain = r#"{"x":{"source":"./c/x.md"},"y":{"source":"./c/y.md"}}"#;
    assert_eq!(own(r#"["./c"]"#, folder), plain);
    assert_eq!(own(r#"["./c/x.md"]"#, folder), plain);
    for source in ["./commands/x", "./commands/a.md"] {
        let both = format!(r#""commands": {{"go": {{"source": "{source}", "content": "T"}}}}"#);
        let error = merge("./p", &both, &files).unwrap_err().to_string();
        assert!(error.contains("`go`"), "{error}");
    }
    let twice = r#""commands": {"a": {"source": "./other.md"}}"#;
    let error = merge("./p", twice, &files).unwrap_err().to_string();
    assert!(error.contains("two components are named `a`"), "{error}");
    assert!(error.contains("commands/a.md"), "{error}");
    assert!(error.contains("other.md"), "{error}");
}

// Claude Code loads the default folder before what an entry lists, but in a
// manifest that lists both, it loads a listed file first.
#[test]
fn an_entry_s_paths_in_the_default_folder_keep_its_names() {
    let files = [
        MANIFEST,
        ("commands/foo/SKILL.md", "S"),
        ("commands/foo/other.md", "O"),
        ("commands/foo/deep/z.md", "Z"),
        ("commands/x/b.md", "B"),
        ("more/c.md", "C"),
        ("more/y/d.md", "D"),
    ];
    let own = r#""foo":{"source":"./commands/foo/SKILL.md"},"x:b":{"source":"./commands/x/b.md"}"#;
    for listed in [
        "./commands/x/b.md",
        "./commands/x",
        "./commands/foo/other.md",
    ] {
        let entry = format!(r#""commands": "{listed}""#);
        assert_eq!(value(&entry, &files, "commands"), format!("{{{own}}}"));
    }
    // The default folder leaves out a file in a folder beside a `SKILL.md`.
    let entry = r#""commands": "./commands/foo/deep/z.md""#;
    let deep = r#""z":{"source":"./commands/foo/deep/z.md"}"#;
    assert_eq!(
        value(entry, &files, "commands"),
        format!("{{{own},{deep}}}")
    );
    let entry = r#""commands": ["./commands/x", "./more", "./more/y/d.md"]"#;
    let more = r#""d":{"source":"./more/y/d.md"},"c":{"source":"./more/c.md"}"#;
    assert_eq!(
        value(entry, &files, "commands"),
        format!("{{{own},{more}}}")
    );
}

// spec(PLUGIN): An entry's components count only when `ap` reads its plugin in Claude Code's format, so under `AGENT codex`, a plugin with a Codex manifest gets none of them.
#[test]
fn an_entry_adds_nothing_to_a_plugin_that_is_read_in_another_format() {
    let root = r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json"}"#;
    let codex = [(plugin::CODEX, r#"{"name": "own"}"#)];
    let both = [MANIFEST, codex[0]];
    let agent = [MANIFEST, (plugin::ROOT, root)];
    let keys = r#""hooks": {"Stop": [{"hooks": []}]}"#;
    let adds = |files: &[(&str, &str)]| {
        [Harness::Claude, Harness::Codex, Harness::OpenCode].map(|target| {
            let merged = merge_for(Format::ClaudeCode, target, "./p", keys, files);
            merged.unwrap_or_else(|error| panic!("{error}")).is_some()
        })
    };
    assert_eq!(adds(&[MANIFEST]), [true, true, true]);
    assert_eq!(adds(&[]), [true, true, true]);
    assert_eq!(adds(&codex), [true, false, true]);
    assert_eq!(adds(&both), [true, false, true]);
    assert_eq!(adds(&agent), [true, false, false]);
}

/// The entry's keys replace the plugin's default locations, as those of
/// `.codex-plugin/plugin.json` do, and each key that it lacks leaves its own.
#[test]
fn a_codex_entry_is_the_manifest_of_a_plugin_with_none() {
    let skill = |name: &str| format!("---\nname: {name}\ndescription: Does {name}.\n---\n");
    let (one, two) = (skill("one"), skill("two"));
    let hooks = r#"{"hooks": {"Stop": [{"hooks": []}]}}"#;
    let files = [
        ("skills/one/SKILL.md", one.as_str()),
        ("extra/group/two/SKILL.md", two.as_str()),
        (
            ".mcp.json",
            r#"{"mcpServers": {"own": {"command": "own"}}}"#,
        ),
        ("hooks/hooks.json", hooks),
        (".app.json", "{}"),
    ];
    // Its skills, its servers, its hooks' events, and where its apps are.
    let components = |target, keys: &str| {
        let merged = merge_for(Format::Codex, target, "./p", keys, &files);
        let merged = merged.unwrap_or_else(|error| panic!("{error}"));
        let merged = merged.unwrap_or_else(|| panic!("{keys} adds nothing"));
        assert!(merged.removed.is_empty(), "{:?}", merged.removed);
        let mut files: BTreeMap<&str, &[u8]> = (files.iter())
            .map(|(path, text)| (*path, text.as_bytes()))
            .collect();
        files.insert(merged.file, &merged.manifest);
        let read = plugin::read("dir", files.keys().copied(), target, |path| Ok(files[path]));
        let read = read.unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(read.format, plugin::Format::Codex);
        assert_eq!((&*read.name, read.version.as_deref()), ("p", Some("2")));
        let skills = read.skills.iter().map(|it| it.name.as_str());
        let servers = read.servers.iter().map(|it| it.name.as_str());
        let events = read.hooks.iter().map(|it| it.event.as_str());
        let apps = read.left_out.iter().map(|it| it.file.as_str());
        (skills.chain(servers).chain(events).chain(apps))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let servers = r#""mcpServers": {"entry": {"command": "entry"}}"#;
    let hooks = r#""hooks": {"hooks": {"SessionStart": [{"hooks": []}]}}"#;
    let all = format!(r#""skills": ["./extra"], {servers}, {hooks}, "apps": "./apps.json""#);
    for target in [
        Harness::Claude,
        Harness::Codex,
        Harness::Antigravity,
        Harness::OpenCode,
    ] {
        for (keys, expected) in [
            (r#""skills": "./extra""#, "two own Stop .app.json"),
            (servers, "one entry Stop .app.json"),
            (hooks, "one own SessionStart .app.json"),
            (
                r#""apps": "./a.json""#,
                "one own Stop .codex-plugin/plugin.json",
            ),
            (&*all, "two entry SessionStart .codex-plugin/plugin.json"),
        ] {
            assert_eq!(components(target, keys), expected, "{target:?}: {keys}");
        }
    }
}

#[test]
fn a_codex_entry_adds_nothing_to_a_plugin_with_a_manifest() {
    let agent = r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json"}"#;
    let merged = |target, files: &[(&str, &str)]| {
        let merged = merge_for(Format::Codex, target, "./p", r#""skills": "./s""#, files);
        merged.unwrap_or_else(|error| panic!("{error}"))
    };
    for target in [Harness::Claude, Harness::Codex] {
        for manifest in [
            MANIFEST,
            (plugin::ROOT, agent),
            (plugin::CODEX, r#"{"name": "own"}"#),
            (plugin::ANTIGRAVITY, "{}"),
        ] {
            assert_eq!(
                merged(target, &[manifest]),
                None,
                "{target:?}: {manifest:?}"
            );
        }
        // Codex passes over a root `plugin.json` that is no manifest.
        assert!(merged(target, &[(plugin::ROOT, "{}")]).is_some());
    }
}

#[test]
fn an_entry_s_hooks_replace_the_plugin_s_on_the_same_event() {
    let hooks = r#"{"hooks": {"Stop": [{"hooks": []}], "SessionEnd": [{"hooks": []}]}}"#;
    let entry = r#""hooks": {"Stop": [{"matcher": "entry", "hooks": []}]}"#;
    let files = [MANIFEST, ("hooks/hooks.json", hooks)];
    assert_eq!(
        value(entry, &files, "hooks"),
        r#"{"SessionEnd":[{"hooks":[]}],"Stop":[{"matcher":"entry","hooks":[]}]}"#
    );
    assert_eq!(merged("./p", entry, &files).1, ["hooks/hooks.json"]);
    assert_eq!(
        value(entry, &files[1..], "hooks"),
        r#"{"Stop":[{"matcher":"entry","hooks":[]}]}"#
    );
}

#[test]
fn an_entry_for_the_root_lists_all_of_its_skills() {
    let files = [("skills/a/SKILL.md", "A"), ("skills/b/SKILL.md", "B")];
    let gone = |source: &str, keys: &str| merged(source, keys, &files).1;
    assert_eq!(
        gone("./", r#""skills": ["./skills/a"]"#),
        ["skills/b/SKILL.md"]
    );
    assert!(gone("./", r#""skills": ["./skills"]"#).is_empty());
    assert!(gone("./p", r#""skills": ["./skills/a"]"#).is_empty());
}

// spec(PLUGIN): An entry that sets `agents` is an error when its plugin keeps a subagent in a folder of `agents/`, and has no manifest that sets `agents`.
#[test]
fn an_entry_that_cant_add_to_its_plugin_fails() {
    let problem = |keys: &str, files: &[(&str, &str)]| match merge("./p", keys, files) {
        Err(plugin::Error::Invalid { path, problem }) => {
            assert_eq!(path, CLAUDE_CODE);
            problem
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(
        problem(r#""skills": "./s", "strict": false"#, &[MANIFEST]),
        plugin::Problem::Strict("p".to_string())
    );
    let folders = [MANIFEST, ("agents/team/a.md", "A")];
    assert_eq!(
        problem(r#""agents": "./b.md""#, &folders),
        plugin::Problem::Folders
    );
    let listed = [
        (CLAUDE_CODE, r#"{"name": "own", "agents": []}"#),
        folders[1],
    ];
    assert_eq!(
        value(r#""agents": "./b.md""#, &listed, "agents"),
        r#"["./b.md"]"#
    );
    assert_eq!(
        problem(r#""hooks": {"Stop": 3}"#, &[MANIFEST]),
        plugin::Problem::Event("Stop".to_string())
    );
    assert!(matches!(
        problem(r#""agents": 3"#, &[MANIFEST]),
        plugin::Problem::Kind("agents", _)
    ));
}

/// The manifest that [`merge`] makes reads as any other does.
#[test]
fn a_merged_plugin_reads_as_one_with_that_manifest() {
    let skill = |name: &str| format!("---\nname: {name}\ndescription: Does {name}.\n---\n{name}\n");
    let (one, two) = (skill("one"), skill("two"));
    let files = vec![
        ("skills/one/SKILL.md", one.as_str()),
        ("extra/two/SKILL.md", two.as_str()),
        ("commands/a.md", "A"),
        ("b.md", "B"),
    ];
    let keys = r#""skills": "./extra", "commands": "./b.md""#;
    let merged = merge("./p", keys, &files).unwrap().unwrap();
    let files: BTreeMap<&str, &str> = files.into_iter().collect();
    let read = merged.read("dir", files.keys().copied(), Harness::Claude, |path| {
        Ok(files[path].as_bytes())
    });
    let read = read.unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(read.name, "p");
    let skills: Vec<&str> = read.skills.iter().map(|it| it.name.as_str()).collect();
    assert_eq!(skills, ["one", "two"]);
    let commands: Vec<&str> = read.commands.iter().map(|it| it.name.as_str()).collect();
    assert_eq!(commands, ["b", "a"]);
}

/// A manifest's limit is for what a publisher wrote, so the space between
/// what the entry sets isn't in the one that is made of it.
#[test]
fn a_compact_entry_near_the_limit_is_read_with_its_plugin() {
    let groups = vec![r#"{"hooks":[]}"#; 15_000].join(",");
    let events = format!(r#"{{"Stop":[{groups}]}}"#);
    let indented = json::text(&json::parse(&events).unwrap(), Layout::Indented);
    assert!(indented.len() > MAX_FILE, "{}", indented.len());
    let claude_code = format!(r#""hooks":{events}"#);
    let codex = format!(r#""hooks":{{"hooks":{events}}}"#);
    for (format, target, keys, files) in [
        (Format::ClaudeCode, Harness::Claude, &claude_code, &[][..]),
        (
            Format::ClaudeCode,
            Harness::Claude,
            &claude_code,
            &[MANIFEST],
        ),
        (Format::Codex, Harness::Codex, &codex, &[]),
    ] {
        let merged = merge_for(format, target, "./p", keys, files);
        let merged = merged.unwrap_or_else(|error| panic!("{error}"));
        let merged = merged.expect("the hooks add something");
        let read = plugin::read("p", [merged.file], target, |_| Ok(&*merged.manifest));
        let read = read.unwrap_or_else(|error| panic!("{format:?}, {files:?}: {error}"));
        assert_eq!(read.hooks.len(), 15_000, "{format:?}, {files:?}");
    }
}

/// The limit is for each file that a publisher wrote, and not for the
/// manifest that is made of two of them.
#[test]
fn a_manifest_made_of_files_within_the_limit_is_read_however_long_it_is() {
    let hooks = |event: &str, command: &str| {
        format!(r#"{{"{event}": [{{"hooks": [{{"type": "command", "command": "{command}"}}]}}]}}"#)
    };
    // Each line end is 2 bytes in the entry, and 6 in the manifest.
    let lines = hooks("Stop", &r"\n".repeat(50_000));
    let long = "x".repeat(150_000);
    let entry = hooks("Stop", &long);
    let own = format!(r#"{{"name": "own", "hooks": {}}}"#, hooks("Start", &long));
    let own = [(CLAUDE_CODE, own.as_str())];
    let codex = format!(r#"{{"hooks": {lines}}}"#);
    for (format, target, value, files, count) in [
        (Format::ClaudeCode, Harness::Claude, &lines, &[][..], 1),
        (Format::ClaudeCode, Harness::Claude, &lines, &[MANIFEST], 1),
        (Format::ClaudeCode, Harness::Claude, &entry, &own, 2),
        (Format::Codex, Harness::Codex, &codex, &[], 1),
    ] {
        for written in [value.as_str()]
            .into_iter()
            .chain(files.iter().map(|it| it.1))
        {
            assert!(written.len() < MAX_FILE, "{}", written.len());
        }
        let keys = format!(r#""hooks": {value}"#);
        let merged = merge_for(format, target, "./p", &keys, files);
        let merged = merged.unwrap_or_else(|error| panic!("{error}"));
        let merged = merged.expect("the hooks add something");
        assert!(
            merged.manifest.len() > MAX_FILE,
            "{}",
            merged.manifest.len()
        );
        let paths = files.iter().map(|(path, _)| *path);
        let read = merged.read("p", paths, target, |path| -> io::Result<&[u8]> {
            panic!("{path} is opened")
        });
        let read = read.unwrap_or_else(|error| panic!("{format:?}, {count}: {error}"));
        assert_eq!(read.hooks.len(), count, "{format:?}");
    }
    // The plugin's own manifest still has the limit.
    let long = format!(r#"{{"name": "own", "x": "{}"}}"#, "x".repeat(MAX_FILE));
    let merged = merge("./p", r#""skills": "./s""#, &[(CLAUDE_CODE, &long)]);
    assert!(
        matches!(
            &merged,
            Err(plugin::Error::Invalid { path, problem: plugin::Problem::TooLong })
                if path == CLAUDE_CODE
        ),
        "{merged:?}"
    );
}

// spec(PLUGIN): An entry whose `commands` or `agents` make `ap` name each file in folders of the plugin is an error when the paths of those files take more than 256 KiB in all.
#[test]
fn the_files_an_entry_makes_ap_list_have_a_limit() {
    let command = r#""commands": {"x": {"source": "./x.md"}}"#;
    let agent = r#""agents": "./x.md""#;
    let more = r#""commands": "./more""#;
    let own = (CLAUDE_CODE, r#"{"name": "own", "commands": "./more"}"#);
    let names = r#"{"name": "own", "commands": {"x": {"source": "./x.md"}}}"#;
    for (key, keys, folder, manifest) in [
        ("commands", command, "commands", None),
        ("commands", command, "more", Some(own)),
        ("commands", more, "more", Some((CLAUDE_CODE, names))),
        ("agents", agent, "agents", None),
        ("agents", agent, "agents", Some(MANIFEST)),
    ] {
        let list = |total: usize| {
            let count = total / 128;
            let mut paths: Vec<String> = (0..count)
                .map(|at| format!("{folder}/{at:0>width$}.md", width = 128 - folder.len() - 4))
                .collect();
            let last = paths.last_mut().expect("there is a file");
            last.insert_str(folder.len() + 1, &"0".repeat(total % 128));
            assert_eq!(paths.iter().map(String::len).sum::<usize>(), total);
            let files = paths.iter().map(|path| (path.as_str(), ""));
            let files: Vec<_> = files.chain([("x.md", "")]).chain(manifest).collect();
            // Paths to commands stay paths, which name no file in a folder.
            let plain = merge("./p", r#""commands": "./x.md""#, &files);
            assert!(plain.is_ok(), "{folder}: {plain:?}");
            merge("./p", keys, &files).map(|merged| (count, merged))
        };
        let (count, merged) = list(MAX_FILE).unwrap_or_else(|error| panic!("{folder}: {error}"));
        let manifest = json::object(&merged.unwrap().manifest, usize::MAX).unwrap();
        let named = match manifest.get(key) {
            Some(json::Value::Array(values)) => values.len(),
            Some(json::Value::Object(members)) => members.len(),
            other => panic!("{folder}: {other:?}"),
        };
        assert_eq!(named, count + 1, "{folder}");
        let error = list(MAX_FILE + 1).unwrap_err();
        assert!(
            matches!(
                &error,
                plugin::Error::Invalid { path, problem: plugin::Problem::Listed(found) }
                    if path == CLAUDE_CODE && *found == key
            ),
            "{folder}: {error}"
        );
    }
}

/// An entry can name the manifest that is made of it, which isn't one of the
/// plugin's files, as its file of MCP servers.
#[test]
fn a_made_manifest_that_names_itself_is_read_from_no_file() {
    for (format, target, file) in [
        (Format::ClaudeCode, Harness::Claude, CLAUDE_CODE),
        (Format::Codex, Harness::Codex, plugin::CODEX),
    ] {
        let keys = format!(r#""mcpServers": "./{file}""#);
        let merged = merge_for(format, target, "./p", &keys, &[])
            .unwrap()
            .unwrap();
        let read = merged.read("p", [], target, |path| -> io::Result<&[u8]> {
            panic!("{path} is opened")
        });
        assert!(matches!(read, Err(plugin::Error::Mcp(_))), "{read:?}");
    }
}

#[test]
fn an_empty_or_parent_source_is_no_bare_name_under_the_plugin_root() {
    for source in ["", ".."] {
        let text = format!(
            r#"{{"metadata": {{"pluginRoot": "./plugins"}}, "plugins": [{{"name": "p", "source": "{source}"}}]}}"#
        );
        assert_eq!(
            problem(Format::ClaudeCode, &text),
            Problem::Entry("p".to_string(), EntryProblem::Path(source.to_string()))
        );
    }
}

#[test]
fn a_manifest_that_breaks_its_format_fails() {
    let cases = [
        ("[]", Problem::NotObject),
        ("{", Problem::NotJson),
        (r#"{"name": "m"}"#, Problem::Plugins),
        (r#"{"plugins": [3]}"#, Problem::Plugins),
        (r#"{"plugins": [{"source": "./p"}]}"#, Problem::Unnamed(1)),
        (
            r#"{"plugins": [{"name": "p"}]}"#,
            Problem::Entry("p".to_string(), EntryProblem::Source),
        ),
        (
            r#"{"plugins": [{"name": "p", "source": {"repo": "x"}}]}"#,
            Problem::Entry("p".to_string(), EntryProblem::Source),
        ),
        (
            r#"{"plugins": [{"name": "p", "source": "./a", "source": "./b"}]}"#,
            Problem::Repeated("plugins.source".to_string()),
        ),
    ];
    for (text, expected) in cases {
        for format in [Format::ClaudeCode, Format::Codex] {
            assert_eq!(problem(format, text), expected, "{text}");
        }
    }
    let long = format!(r#"{{"plugins": [], "pad": "{}"}}"#, "x".repeat(MAX_FILE));
    assert_eq!(problem(Format::Codex, &long), Problem::TooLong);
}

#[test]
fn a_manifest_that_cant_be_read_names_its_file() {
    let error =
        marketplace::read(Format::Codex, |_| Err(std::io::ErrorKind::NotFound.into())).unwrap_err();
    assert!(
        error
            .to_string()
            .contains(".agents/plugins/marketplace.json"),
        "{error}"
    );
}
