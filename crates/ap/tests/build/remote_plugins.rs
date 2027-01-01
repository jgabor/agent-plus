use super::credentials::{SIGNED_IN, credential_helper, rebuild_hits};
use super::hooks::plugin_hooks;
use super::plugins::{
    CODEX_PLUGINS, agent_plugin, claude_at, claude_plugin, file_text, marketplace, plugin_files,
    rename_components, rich_plugin,
};
use super::repo::with_repo;
#[cfg(target_os = "linux")]
use super::repo::{grow_pack_indexes, oversize_pack_indexes};
use super::skills::skill;
use super::*;

/// A remote whose first commit holds what `fill` writes, beside
/// `README.md`. Its server serves it at `path`, where GitHub would serve
/// the repository `path`.
pub(super) fn plugin_remote(scratch: &Scratch, path: &str, fill: impl FnOnce(&Path)) -> Remote {
    Remote::serve_at(scratch, path, Access::Public, |work| {
        fill(work);
        common::repo::run(work, &["add", "."]);
    })
}

/// Commits a submodule at `path` to `remote`, which a fetch could get, because
/// it is the repository itself.
pub(super) fn add_submodule(remote: &mut Remote, path: &str) {
    let url = &remote.url;
    let module = format!("[submodule \"shared\"]\n\tpath = {path}\n\turl = {url}\n");
    fs::write(remote.work.join(".gitmodules"), module).unwrap();
    common::repo::run(&remote.work, &["add", ".gitmodules"]);
    let gitlink = format!("160000,{},{path}", remote.commits[0]);
    let args = ["update-index", "--add", "--cacheinfo", &gitlink];
    common::repo::run(&remote.work, &args);
    remote.advance("two, with a submodule\n");
}

/// Gives each file under `work` the mode that git keeps for it, so that a
/// local source has the modes that a remote one has.
pub(super) fn plain_modes(work: &Path) {
    let mut chmod = Command::new("chmod");
    let status = chmod.args(["-R", "u=rwX,go=rX"]).arg(work).status();
    assert!(status.unwrap().success());
}

// spec(PLUGIN): `PLUGIN` installs a harness plugin.
// spec(PLUGIN): Without names, a source with no plugin manifest and no marketplace manifest is read as a Claude Code plugin, from Claude Code's default locations, and is named after its directory.
// spec(PLUGIN): At the root of a remote source, that is the repository's name.
// spec(Sources): `ap build` does not fetch a remote source's submodules, so what it installs has none of their files.
// spec(Sources): Every ref resolves to a commit at build time and is recorded in the lockfile.
// spec(Sources): `ap build` fetches a remote source, which is any form but a local path, with the `git` on your host.
// spec(Build): Builds reuse locked resolutions; `ap update` resolves them again and rebuilds the agent.
#[test]
fn a_remote_plugin_source_installs_the_plugin_at_the_locked_commit() {
    let scratch = Scratch::new("plugin-remote");
    let mut remote = plugin_remote(&scratch, "plugged/tidy", |work| claude_plugin(work, None));
    let url = remote.url.clone();
    add_submodule(&mut remote, "skills/shared");
    let label = format!("PLUGIN {url}");
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    let locked = |commit: &str| [format!("SOURCE {url} HEAD refs/heads/main {commit}")];
    assert_eq!(source_lines(&dir), locked(remote.head()));
    let at = claude_at(1, "tidy");
    let found = plugin_files(&scratch, "notes", &label, &at);
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude-plugin/plugin.json",
            ".gitmodules",
            ".mcp.json",
            "README.md",
            "commands/hello.md",
            "server.sh",
            "skills/lint/SKILL.md"
        ]
    );
    // It has no manifest, so it gets one named after the repository.
    assert_eq!(
        file_text(&found, ".claude-plugin/plugin.json"),
        "{\n  \"name\": \"tidy\"\n}\n"
    );
    assert_eq!(
        found["server.sh"],
        common::erofs::Entry::File(0o755, b"#!/bin/sh\nexec cat\n".to_vec())
    );

    // A second build fetches nothing, though the remote moved.
    let locked_at = remote.head().to_string();
    let before = snapshot(&scratch.store());
    let moved = remote.advance("three\n");
    rebuild_hits(&scratch, &dir, &remote.server);
    assert_eq!(snapshot(&scratch.store()), before);
    assert_eq!(source_lines(&dir), locked(&locked_at));

    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(source_lines(&dir), locked(&moved));
    let found = plugin_files(&scratch, "notes", &label, &at);
    assert_eq!(file_text(&found, "README.md"), "three\n");
}

// spec(PLUGIN): `PLUGIN` installs a harness plugin.
// spec(Sources): A subdirectory that a remote source's commit doesn't have is an error that names it.
// spec(Sources): | Shorthand | `anthropics/skills/skills/algorithmic-art@main` | A GitHub repository (`owner/repo`), with an optional subdirectory and an optional `@ref` |
#[test]
fn a_remote_plugin_source_with_a_subdirectory_and_a_ref_installs_only_its_files() {
    let scratch = Scratch::new("plugin-remote-subdirectory");
    let mut remote = plugin_remote(&scratch, "plugged/many", |work| {
        claude_plugin(&work.join("external/tools"), Some("tools"));
        claude_plugin(&work.join("external/tidy"), None);
        rename_components(&work.join("external/tidy"));
    });
    // The tag names the first commit, and the branch moves past it.
    let first = remote.commits[0].clone();
    common::repo::run(&remote.bare, &["tag", "v1", &first]);
    let script = "#!/bin/sh\nexec tee\n";
    fs::write(remote.work.join("external/tools/server.sh"), script).unwrap();
    common::repo::run(&remote.work, &["add", "."]);
    let main = remote.advance("three\n");
    let via = PathBuf::from(common::git_server::Proxy::start(remote.server.port).url());
    let tools = "PLUGIN plugged/many/external/tools@v1";
    let tidy = "PLUGIN https://github.com/plugged/many/tree/main/external/tidy";
    let dir = scratch.project("notes", &with_repo(&format!("{tools}\n{tidy}\n")));
    let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let github = "https://github.com/plugged/many";
    assert_eq!(
        source_lines(&dir),
        [
            format!("SOURCE {github} v1 refs/tags/v1 {first}"),
            format!("SOURCE {github} main refs/heads/main {main}"),
        ]
    );
    let found = plugin_files(&scratch, "notes", tools, &claude_at(1, "tools"));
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
    assert_eq!(file_text(&found, "server.sh"), "#!/bin/sh\nexec cat\n");
    // With no manifest, it is named after its directory.
    let found = plugin_files(&scratch, "notes", tidy, &claude_at(1, "tidy"));
    assert_eq!(
        file_text(&found, ".claude-plugin/plugin.json"),
        "{\n  \"name\": \"tidy\"\n}\n"
    );

    scratch.write_agentfile(&dir, &with_repo("PLUGIN plugged/many/external/gone@main\n"));
    let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!("Agentfile:3: {github}: {main} has no directory `external/gone`\n")
    );
}

/// The same plugin from a local and a remote source is the same layer, byte
/// for byte, under every harness, whether `ap` installs it as it is or
/// renders it.
// spec(PLUGIN): `ap` renders a plugin's skills, commands, subagents, hooks, and MCP servers for the harness version in the lockfile, as a plugin in the harness's own format.
#[test]
fn a_remote_plugin_is_rendered_as_a_local_one_is() {
    let scratch = Scratch::new("plugin-remote-rendered");
    let fill = |work: &Path| {
        rich_plugin(work);
        fs::write(work.join("README.md"), "two\n").unwrap();
        // Antigravity's rendering edits each `SKILL.md`, and Codex's reads
        // the skill inside a skill, because of the hook.
        let text = "---\nname: lint\ndescription: Lints.\n---\nRun ${CLAUDE_PLUGIN_ROOT}/a.sh.\n";
        fs::write(work.join("skills/lint/SKILL.md"), text).unwrap();
        skill(&work.join("skills/lint/inner"));
        symlink("../../server.sh", work.join("skills/lint/run")).unwrap();
        // It leaves out a rule only for what its file says.
        fs::create_dir_all(work.join("rules")).unwrap();
        fs::write(work.join("rules/style.md"), "Be brief.\n").unwrap();
        fs::write(work.join("rules/always.md"), "---\ntrigger: glob\n---\n").unwrap();
        plain_modes(work);
    };
    let remote = plugin_remote(&scratch, "plugged/tools", fill);
    let line = format!("PLUGIN {}", remote.url);
    for agent in [
        "claude:2.1.3",
        "codex:0.171.0",
        "antigravity:1.5.30",
        "opencode:2.5.1",
    ] {
        let name = agent.split(':').next().unwrap();
        let mut layers = Vec::new();
        let mut warned = Vec::new();
        for (kind, plugin) in [("local", "PLUGIN ./tools"), ("remote", line.as_str())] {
            let name = format!("{name}-{kind}");
            let dir = scratch.project(&name, &format!("AGENT {agent}\nOS minimal\n{plugin}\n"));
            fill(&dir.join("tools"));
            let output = scratch.ap(&dir, &["build"]);
            assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
            warned.push(stderr(&output));
            let image = layer_image(&scratch, &name, plugin);
            layers.push(common::erofs::read_image(&image));
        }
        assert!(!layers[0].0.is_empty());
        assert_eq!(layers[0], layers[1], "{agent}");
        assert_eq!(warned[0], warned[1], "{agent}");
    }
}

// spec(PLUGIN): With `<name>` arguments, `<source>` must be a marketplace, and the names select the plugins to install.
// spec(PLUGIN): A source that is only a marketplace is an error that lists its plugins.
#[test]
fn names_select_plugins_from_a_remote_marketplace() {
    let scratch = Scratch::new("plugin-remote-marketplace");
    let remote = plugin_remote(&scratch, "plugged/market", |work| {
        marketplace(work, "claude");
        // An entry can name a directory that is a symlink out of the
        // repository, which `ap` doesn't follow.
        let manifest = work.join(".claude-plugin/marketplace.json");
        let text = fs::read_to_string(&manifest).unwrap();
        let linked = "\"plugins\": [{\"name\": \"linked\", \"source\": \"./plugins/linked\"}, ";
        fs::write(&manifest, text.replace("\"plugins\": [", linked)).unwrap();
        symlink("/etc", work.join("plugins/linked")).unwrap();
    });
    let url = &remote.url;
    let label = format!("PLUGIN {url} tidy tools");
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    scratch.build(&dir, &[]);
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {url} HEAD refs/heads/main {}",
            remote.head()
        )]
    );
    for (index, name) in [(1, "tidy"), (2, "tools")] {
        let at = claude_at(index, name);
        let found = plugin_files(&scratch, "notes", &label, &at);
        assert_eq!(
            file_text(&found, ".claude-plugin/plugin.json"),
            format!("{{\"name\": \"{name}\"}}\n")
        );
        assert!(!found.contains_key("README.md"), "{found:?}");
    }
    rebuild_hits(&scratch, &dir, &remote.server);

    let lines = ["", " nope", " remote", " linked"].map(|names| format!("PLUGIN {url}{names}\n"));
    scratch.write_agentfile(&dir, &with_repo(&lines.concat()));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let all = "it lists `linked`, `tools`, `tidy`, `remote`, `both`";
    let expected = [
        format!(
            "this is a marketplace, not a plugin, so name the plugins to install from it, and {all}"
        ),
        format!("the marketplace has no plugin named `nope`, and {all}"),
        "the source of the plugin `remote` is of the kind `npm`, and `ap` builds a marketplace's \
         plugin only from a directory in it or a git repository"
            .to_string(),
        "the plugin `linked` is at `./plugins/linked`, which isn't a directory in it".to_string(),
    ];
    let expected: String = (expected.iter().zip(3..))
        .map(|(why, line)| format!("Agentfile:{line}: {url}: {}: {why}\n", remote.head()))
        .collect();
    assert_eq!(stderr(&output), expected);
}

/// Writes a marketplace's manifest in `format`, `claude` or `codex`, at
/// `dir`, with `entries`, each a JSON object.
pub(super) fn listing(dir: &Path, format: &str, entries: &[String]) {
    let file = dir.join(match format {
        "claude" => ".claude-plugin/marketplace.json",
        _ => ".agents/plugins/marketplace.json",
    });
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let entries = entries.join(", ");
    let text = format!("{{\"name\": \"m\", \"plugins\": [{entries}]}}\n");
    fs::write(file, text).unwrap();
}

/// The entry that names the plugin `name`, whose source is the JSON object
/// `source`.
fn entry_from(name: &str, source: &str) -> String {
    format!("{{\"name\": \"{name}\", \"source\": {source}}}")
}

/// Each kind of git source that Claude Code's and Codex's marketplaces have
/// installs the same plugin, at the commit that its `sha`, its `ref`, or the
/// default branch names.
// spec(PLUGIN): A marketplace's entry can name a plugin in another git repository.
// spec(PLUGIN): `ap build` fetches that repository as it fetches a remote source, and the lockfile records its commit.
// spec(PLUGIN): | `github` | `repo` | `ref`, `sha` |
// spec(PLUGIN): | `url` | `url` | `path`, `ref`, `sha` |
// spec(PLUGIN): | `git-subdir` | `url`, `path` | `ref`, `sha` |
// spec(PLUGIN): A `sha` counts before a `ref`, and without either it is the default branch.
// spec(PLUGIN): `path` is the plugin's directory in the repository.
// spec(PLUGIN): `repo` is `owner/repo` on GitHub.
#[test]
fn a_marketplace_s_plugin_can_be_in_another_repository() {
    for (format, agent) in [("claude", "claude:2.1.3"), ("codex", "codex:0.171.0")] {
        let scratch = Scratch::new(&format!("plugin-elsewhere-{format}"));
        let fill = |dir: &Path| match format {
            "claude" => claude_plugin(dir, Some("tools")),
            _ => agent_plugin(dir, "tools"),
        };
        let remote = plugin_remote(&scratch, "plugged/many", |work| {
            fill(work);
            fill(&work.join("external/tools"));
            fs::write(work.join("external/tools/inside"), "").unwrap();
        });
        let (first, main) = (remote.commits[0].clone(), remote.head().to_string());
        common::repo::run(&remote.bare, &["tag", "v1", &first]);
        let via = PathBuf::from(common::git_server::Proxy::start(remote.server.port).url());
        let (url, github) = (&remote.url, "https://github.com/plugged/many");
        let head = format!("HEAD refs/heads/main {main}");
        let v1 = format!("v1 refs/tags/v1 {first}");
        let sha = format!("{first} - {first}");
        let git = |kind: &str, rest: String| format!("{{\"source\": \"{kind}\", {rest}}}");
        let path = "\"path\": \"external/tools\"";
        let mut cases = vec![
            (git("url", format!("\"url\": \"{url}\"")), url, &head, false),
            (
                git(
                    "url",
                    format!("\"url\": \"{url}\", {path}, \"ref\": \"v1\""),
                ),
                url,
                &v1,
                true,
            ),
            (
                git("git-subdir", format!("\"url\": \"{url}\", {path}")),
                url,
                &head,
                true,
            ),
        ];
        let github = github.to_string();
        let shorthand = "\"url\": \"plugged/many\", \"path\": \"./external/tools/\"";
        let shorthand = format!("{shorthand}, \"ref\": \"main\", \"sha\": \"{first}\"");
        cases.push((git("git-subdir", shorthand), &github, &sha, true));
        if format == "claude" {
            let repo = "\"repo\": \"plugged/many\", \"ref\": \"v1\"".to_string();
            cases.push((git("github", repo), &github, &v1, false));
        }
        for (number, (source, repository, locked, below)) in cases.into_iter().enumerate() {
            let name = format!("notes-{number}");
            let label = "PLUGIN ./market tools";
            let dir = scratch.project(&name, &format!("AGENT {agent}\nOS minimal\n{label}\n"));
            listing(
                &dir.join("market"),
                format,
                &[entry_from("tools", &source), entry_from("other", "\"./x\"")],
            );
            let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
            assert_eq!(
                output.status.code(),
                Some(0),
                "{source}: {}",
                stderr(&output)
            );
            assert_eq!(
                source_lines(&dir),
                [format!("SOURCE {repository} {locked}")],
                "{source}"
            );
            let at = match format {
                "claude" => claude_at(1, "tools"),
                _ => format!("{CODEX_PLUGINS}/tools/local"),
            };
            let found = plugin_files(&scratch, &name, label, &at);
            assert!(found.contains_key("skills/lint/SKILL.md"), "{source}");
            assert_eq!(found.contains_key("inside"), below, "{source}");
            assert_eq!(found.contains_key("README.md"), !below, "{source}");
            rebuild_hits(&scratch, &dir, &remote.server);
        }
    }
}

/// The marketplace is in one repository, and lists a plugin in it and one in
/// another. The lockfile keeps both at their commits, even when the download
/// cache is gone, until `ap update`.
// spec(PLUGIN): `ap build` fetches that repository as it fetches a remote source, and the lockfile records its commit.
// spec(PLUGIN): A plugin there with no manifest is named after its entry.
// spec(PLUGIN): An error in a plugin there names that repository.
// spec(Build): Builds reuse locked resolutions; `ap update` resolves them again and rebuilds the agent.
#[test]
fn a_remote_marketplace_s_plugin_in_another_repository_stays_at_its_locked_commit() {
    let scratch = Scratch::new("plugin-elsewhere-remote");
    let mut other = plugin_remote(&scratch, "plugged/other", |work| {
        claude_plugin(&work.join("deep/x"), None);
        rename_components(&work.join("deep/x"));
    });
    let source = |path: &str| {
        let url = &other.url;
        format!("{{\"source\": \"git-subdir\", \"url\": \"{url}\", \"path\": \"{path}\"}}")
    };
    let entries = [
        entry_from("tools", "\"./plugins/tools\""),
        entry_from("tidy", &source("deep/x")),
        entry_from("gone", &source("deep/gone")),
    ];
    let market = plugin_remote(&scratch, "plugged/market", |work| {
        listing(work, "claude", &entries);
        claude_plugin(&work.join("plugins/tools"), Some("tools"));
    });
    let label = format!("PLUGIN {} tools tidy", market.url);
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    scratch.build(&dir, &[]);
    let locked = |other_at: &str| {
        [(&market.url, market.head()), (&other.url, other_at)]
            .map(|(url, commit)| format!("SOURCE {url} HEAD refs/heads/main {commit}"))
    };
    let first = other.head().to_string();
    let before = locked(&first);
    assert_eq!(source_lines(&dir), before);
    let found = plugin_files(&scratch, "notes", &label, &claude_at(2, "tidy"));
    assert_eq!(
        file_text(&found, ".claude-plugin/plugin.json"),
        "{\n  \"name\": \"tidy\"\n}\n"
    );
    assert!(found.contains_key("skills/sweep/SKILL.md"), "{found:?}");
    rebuild_hits(&scratch, &dir, &market.server);
    rebuild_hits(&scratch, &dir, &other.server);

    let agent = scratch.agent("notes");
    fs::remove_dir_all(scratch.home.join(".cache/ap/git")).unwrap();
    let url = other.url.clone();
    let moved = {
        fs::write(other.work.join("deep/x/new"), "").unwrap();
        common::repo::run(&other.work, &["add", "."]);
        other.advance("three\n")
    };
    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).iter().all(|(status, _)| status == "hit"),
        "{out}"
    );
    assert_eq!(source_lines(&dir), before);
    assert_eq!(scratch.agent("notes").layers, agent.layers);

    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        source_lines(&dir)[1],
        format!("SOURCE {url} HEAD refs/heads/main {moved}")
    );
    let found = plugin_files(&scratch, "notes", &label, &claude_at(2, "tidy"));
    assert!(found.contains_key("new"), "{found:?}");

    scratch.write_agentfile(&dir, &with_repo(&format!("PLUGIN {} gone\n", market.url)));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!("Agentfile:3: {url}: {moved} has no directory `deep/gone`\n")
    );
}

/// Your approval of your git credentials for a marketplace's repository
/// covers no other repository that its entries name.
// spec(PLUGIN): Your git credentials for that repository are a [grant](#grants) of its own, which the grant for the marketplace doesn't cover.
// spec(Sources): The lockfile records it, so a later build asks before it fetches.
#[test]
fn a_private_repository_that_an_entry_names_asks_for_your_credentials_too() {
    let scratch = Scratch::new("plugin-elsewhere-private");
    plugin_remote(&scratch, "plugged/hidden", |work| {
        claude_plugin(work, Some("tools"));
    });
    // One server, which serves both only with credentials.
    let served = scratch.root.join("served");
    let private = git_server(&served, Access::Password(SIGNED_IN));
    let (url, hidden) = (private.url("plugged/market"), private.url("plugged/hidden"));
    let source = format!("{{\"source\": \"url\", \"url\": \"{hidden}\"}}");
    plugin_remote(&scratch, "plugged/market", |work| {
        listing(work, "claude", &[entry_from("tools", &source)]);
    });
    let marker = credential_helper(&scratch);
    let dir = scratch.project("notes", &with_repo(&format!("PLUGIN {url} tools\n")));
    let grant = |url: &str| format!("CREDENTIALS {url}\n");

    let asks = |also: &str, url: &str| {
        let output = scratch.ap_granting(&dir, &["build"], &[], also);
        assert_eq!(output.status.code(), Some(1));
        let message = stderr(&output);
        assert!(
            message.contains(&format!("\n  {}", grant(url))),
            "{message}"
        );
        assert!(source_lines(&dir).is_empty());
    };
    asks("", &url);
    assert!(!marker.exists(), "a credential helper ran");
    let before = private.authorizations().len();
    asks(&grant(&url), &hidden);
    let sent = private.authorizations().split_off(before);
    assert_eq!(
        sent.last(),
        Some(&None),
        "the credentials reached {hidden}: {sent:?}"
    );

    let both = grant(&url) + &grant(&hidden);
    let output = scratch.ap_granting(&dir, &["build"], &[], &both);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let locked = source_lines(&dir);
    assert_eq!(locked.len(), 2, "{locked:?}");
    assert!(
        locked.iter().all(|line| line.ends_with(" credentials")),
        "{locked:?}"
    );
    let _ = fs::remove_file(&marker);
    rebuild_hits(&scratch, &dir, &private);

    // On another machine, with the same lockfile, the build asks before it
    // runs `git`, as soon as it knows the repository.
    fs::remove_dir_all(scratch.home.join(".cache/ap/git")).unwrap();
    fs::remove_dir_all(scratch.store().join("approvals")).unwrap();
    let before = private.authorizations().len();
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant(&url));
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(
        message.contains(&format!("\n  {}", grant(&hidden))),
        "{message}"
    );
    // `git` asks for the marketplace without them, and then with them. A
    // request for the other repository would be the last one, without them.
    let sent = private.authorizations().split_off(before);
    assert!(
        matches!(sent.last(), Some(Some(_))),
        "{hidden} was asked first: {sent:?}"
    );
    assert_eq!(source_lines(&dir), locked);
}

/// Claude Code gives a plugin the components that its entry sets, and the
/// plugin that `ap` installs has them in its manifest, in every harness's
/// rendering.
// spec(PLUGIN): The keys `commands`, `agents`, `skills`, `hooks`, `outputStyles`, and `themes` of a Claude Code marketplace's entry add to its plugin's components, as Claude Code reads them.
// spec(PLUGIN): The hooks on an event in the entry replace the plugin's own on that event.
// spec(PLUGIN): When the plugin has no `.claude-plugin/plugin.json`, the entry is its manifest, so its hooks replace all of the plugin's own, and its `mcpServers`, `lspServers`, `userConfig`, and `channels` count too.
#[test]
fn a_marketplace_entry_s_components_are_its_plugin_s() {
    let scratch = Scratch::new("plugin-entry");
    let entry = "{\"name\": \"tidy\", \"source\": \"./plugins/tidy\", \"version\": \"1.2.0\", \
                 \"strict\": false, \"commands\": [\"./extra/deploy.md\"], \
                 \"skills\": \"./extra/skills\", \"agents\": \"./extra/judge.md\", \
                 \"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \
                 \"command\": \"entry\"}]}]}, \
                 \"mcpServers\": {\"entry\": {\"command\": \"./server.sh\"}}, \
                 \"lspServers\": {\"rust\": {\"command\": \"rust-analyzer\", \
                 \"extensionToLanguage\": {\".rs\": \"rust\"}}}, \
                 \"userConfig\": {\"team\": {\"type\": \"string\"}}, \
                 \"channels\": [{\"server\": \"entry\"}]}";
    let fill = |market: &Path| {
        let tidy = market.join("plugins/tidy");
        listing(market, "claude", &[entry.to_string()]);
        claude_plugin(&tidy, None);
        plugin_hooks(&tidy, &["Stop", "SessionStart"]);
        skill(&tidy.join("extra/skills/polish"));
        fs::write(tidy.join("extra/deploy.md"), "Deploy.\n").unwrap();
        let judge = "---\nname: judge\ndescription: Judges.\n---\nJudge.\n";
        fs::write(tidy.join("extra/judge.md"), judge).unwrap();
    };
    let label = "PLUGIN ./market tidy";
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    fill(&dir.join("market"));
    scratch.build(&dir, &[]);
    let found = plugin_files(&scratch, "notes", label, &claude_at(1, "tidy"));
    let manifest = file_text(&found, ".claude-plugin/plugin.json");
    let value = extensions::json::object(manifest.as_bytes(), 1 << 20).unwrap();
    let text = |key: &str| {
        let value = value
            .get(key)
            .unwrap_or_else(|| panic!("{key}: {manifest}"));
        extensions::json::text(value, extensions::json::Layout::Compact)
    };
    assert_eq!(text("name"), "\"tidy\"");
    assert_eq!(text("version"), "\"1.2.0\"");
    assert_eq!(text("commands"), "[\"./commands\",\"./extra/deploy.md\"]");
    assert_eq!(text("agents"), "[\"./extra/judge.md\"]");
    assert_eq!(text("skills"), "[\"./extra/skills\"]");
    assert_eq!(
        text("hooks"),
        "{\"Stop\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"entry\"}]}]}"
    );
    assert!(text("lspServers").contains("rust-analyzer"), "{manifest}");
    assert!(text("mcpServers").contains("\"entry\""), "{manifest}");
    assert!(text("userConfig").contains("\"team\""), "{manifest}");
    assert!(text("channels").contains("\"entry\""), "{manifest}");
    assert!(!found.contains_key("hooks/hooks.json"), "{found:?}");
    assert!(found.contains_key("commands/hello.md"), "{found:?}");

    // A change to the entry alone makes the layer again.
    let file = dir.join("market/.claude-plugin/marketplace.json");
    let changed = fs::read_to_string(&file).unwrap().replace("1.2.0", "1.3.0");
    fs::write(&file, changed).unwrap();
    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.to_string())),
        "{out}"
    );

    let dir = scratch.project(
        "codex",
        &format!("AGENT codex:0.171.0\nOS minimal\n{label}\n"),
    );
    fill(&dir.join("market"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    for warned in ["`hello`", "`deploy`", "`judge`"] {
        assert!(message.contains(warned), "{message}");
    }
    let found = plugin_files(
        &scratch,
        "codex",
        label,
        &format!("{CODEX_PLUGINS}/tidy/local"),
    );
    for path in ["skills/lint/SKILL.md", "skills/polish/SKILL.md"] {
        assert!(found.contains_key(path), "{found:?}");
    }
    let servers = file_text(&found, ".mcp.json");
    assert!(servers.contains("\"entry\""), "{servers}");
    assert!(servers.contains("\"notes\""), "{servers}");
}

/// Three entries share one root, as in `anthropics/skills`, and each lists
/// its own skills.
// spec(PLUGIN): An entry whose source is the marketplace's root, and that sets `skills`, gives its plugin only the skills that it lists.
#[test]
fn entries_that_share_the_marketplace_s_root_each_get_the_skills_they_list() {
    let scratch = Scratch::new("plugin-entry-root");
    let label = "PLUGIN ./market documents examples";
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    let market = dir.join("market");
    let entry = |name: &str, skills: &str| {
        format!(
            "{{\"name\": \"{name}\", \"source\": \"./\", \"strict\": false, \"skills\": [{skills}]}}"
        )
    };
    let entries = [
        entry("documents", "\"./skills/pdf\", \"./skills/docx\""),
        entry("examples", "\"./skills/art\""),
    ];
    listing(&market, "claude", &entries);
    for name in ["pdf", "docx", "art"] {
        skill(&market.join("skills").join(name));
    }
    scratch.build(&dir, &[]);
    for (index, name, skills) in [
        (1, "documents", vec!["docx", "pdf"]),
        (2, "examples", vec!["art"]),
    ] {
        let at = claude_at(index, name);
        let found = plugin_files(&scratch, "notes", label, &at);
        let manifest = file_text(&found, ".claude-plugin/plugin.json");
        assert!(manifest.contains(name), "{manifest}");
        let has: Vec<&str> = (found.keys())
            .filter_map(|path| path.strip_prefix("skills/")?.strip_suffix("/SKILL.md"))
            .collect();
        assert_eq!(has, skills, "{name}");
    }
}

/// Each of two repositories has a plugin whose components take a little more
/// than half of what one `PLUGIN` line may read.
// spec(PLUGIN): For a `PLUGIN` whose names pick a plugin in another repository, each of these limits counts that repository too, once `ap build` has read the marketplace.
#[test]
fn a_plugin_s_repositories_share_its_limits() {
    let scratch = Scratch::new("plugin-elsewhere-limits");
    let remotes = ["one", "two"].map(|name| {
        plugin_remote(&scratch, &format!("plugged/{name}"), |work| {
            claude_plugin(work, Some(name));
            for at in 0..32 {
                let text = format!("Say {at}.\n").repeat(1 << 16);
                fs::write(work.join(format!("commands/c{at:02}.md")), text).unwrap();
            }
        })
    });
    let entry = |(remote, name): (&Remote, &str)| {
        let source = format!("{{\"source\": \"url\", \"url\": \"{}\"}}", remote.url);
        entry_from(name, &source)
    };
    let entries: Vec<String> = remotes.iter().zip(["one", "two"]).map(entry).collect();
    let dir = scratch.project("notes", &with_repo("PLUGIN ./market one\n"));
    listing(&dir.join("market"), "claude", &entries);
    scratch.build(&dir, &[]);
    scratch.write_agentfile(&dir, &with_repo("PLUGIN ./market one two\n"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let start = format!("Agentfile:3: {}: couldn't read ", remotes[1].url);
    assert!(message.starts_with(&start), "{message}");
    let exceeded = ": the manifests and components would take more than 16 MiB\n";
    assert!(message.ends_with(exceeded), "{message}");
}

/// Each of two repositories has a pack index of 512 MiB, the most that one can
/// have. The build fails before it reads either, which are no indexes.
// spec(PLUGIN): For a `PLUGIN` whose names pick a plugin in another repository, each of these limits counts that repository too, once `ap build` has read the marketplace.
#[cfg(target_os = "linux")]
#[test]
fn a_plugin_s_repositories_share_the_limit_on_pack_indexes() {
    let scratch = Scratch::new("plugin-elsewhere-indexes");
    let remotes = ["one", "two"].map(|name| {
        plugin_remote(&scratch, &format!("plugged/{name}"), |work| {
            claude_plugin(work, Some(name));
        })
    });
    let entries: Vec<String> = (remotes.iter().zip(["one", "two"]))
        .map(|(remote, name)| {
            let source = format!("{{\"source\": \"url\", \"url\": \"{}\"}}", remote.url);
            entry_from(name, &source)
        })
        .collect();
    let dir = scratch.project("notes", &with_repo("PLUGIN ./market one two\n"));
    listing(&dir.join("market"), "claude", &entries);
    scratch.build(&dir, &[]);
    for remote in &remotes {
        let fetched = scratch.home.join(".cache/ap/git").join(remote.head());
        let pack = fetched.join("objects/pack");
        assert_eq!(grow_pack_indexes(&pack, 512 << 20).len(), 1);
    }
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(
        message.starts_with(&format!("Agentfile:3: {}: ", remotes[1].url)),
        "{message}"
    );
    let exceeded = ": the pack indexes would take more than 512 MiB\n";
    assert!(message.ends_with(exceeded), "{message}");
}

// spec(PLUGIN): An entry whose git source lacks what its kind needs, or gives it in another form, or whose `path` leaves the repository, is an error only when you name its plugin.
#[test]
fn an_entry_that_names_no_repository_fails_only_when_it_is_picked() {
    let scratch = Scratch::new("plugin-elsewhere-broken");
    let dir = scratch.project("notes", &with_repo("PLUGIN ./market tidy\n"));
    let market = dir.join("market");
    claude_plugin(&market.join("tidy"), Some("tidy"));
    let below = "{\"source\": \"git-subdir\", \"url\": \"me/tools\", \"path\": \"../x\"}";
    let entries = [
        entry_from("tidy", "\"./tidy\""),
        entry_from("nowhere", "{\"source\": \"github\", \"repo\": \"tools\"}"),
        entry_from("outside", below),
        entry_from("empty", "{\"source\": \"github\"}"),
        entry_from("local", "{\"source\": \"url\", \"url\": \"/srv/tools\"}"),
    ];
    listing(&market, "claude", &entries);
    scratch.build(&dir, &[]);
    scratch.write_agentfile(
        &dir,
        &with_repo(
            "PLUGIN ./market nowhere\nPLUGIN ./market outside\n\
             PLUGIN ./market empty\nPLUGIN ./market local\n",
        ),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 4, "{message}");
    assert!(
        lines[3].ends_with(
            "the entry `local` has the `url` `/srv/tools`, which must be a URL, \
             `user@host:path`, or `owner/repo` on GitHub"
        ),
        "{message}"
    );
    assert!(
        lines[2].contains("the entry `empty` has no `source` that names a place"),
        "{message}"
    );
    assert!(
        lines[0].ends_with(
            ".claude-plugin/marketplace.json: the entry `nowhere` has the `repo` `tools`, \
             which must be `owner/repo` on GitHub"
        ),
        "{message}"
    );
    assert!(
        lines[1].contains("the entry `outside` has the path `../x`"),
        "{message}"
    );
}

// spec(PLUGIN): In a plugin in the harness's own format, which `ap` installs as it is, a symlink at or above a file or folder where that format keeps a component by default, such as `hooks -> elsewhere`, or in such a folder, such as `skills/<name> -> elsewhere`, is an error that names it, because `ap` reads no component through a symlink.
#[test]
fn a_symlink_in_a_remote_plugin_is_never_followed() {
    let scratch = Scratch::new("plugin-remote-symlink");
    let mut remote = plugin_remote(&scratch, "plugged/tools", |work| {
        claude_plugin(work, Some("tools"));
        symlink("/etc/hostname", work.join("skills/lint/host")).unwrap();
    });
    let url = remote.url.clone();
    let label = format!("PLUGIN {url}");
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    scratch.build(&dir, &[]);
    let found = plugin_files(&scratch, "notes", &label, &claude_at(1, "tools"));
    assert_eq!(
        found["skills/lint/host"],
        common::erofs::Entry::Symlink(b"/etc/hostname".to_vec())
    );

    let outside = scratch.root.join("outside");
    skill(&outside);
    symlink(&outside, remote.work.join("skills/more")).unwrap();
    common::repo::run(&remote.work, &["add", "."]);
    let commit = remote.advance("three\n");
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!(
            "Agentfile:3: {url}: skills/more: the plugin `tools` keeps components here, and `ap` \
             reads none through a symlink\n"
        ),
        "{commit}"
    );
}

/// A private source of a `PLUGIN` asks for your credentials as a `SKILL`'s
/// does. A second `PLUGIN` whose commit the download cache holds from a
/// fetch without them, from a repository that a `REPO` layer then finds
/// needs them, is fetched again with them.
// spec(Grants): | Your git credentials, for sources that need them | `REPO`, `PLUGIN`, `SKILL`, `MCP` |
// spec(Sources): The lockfile records it, so a later build asks before it fetches.
#[test]
fn a_private_remote_plugin_source_uses_your_credentials_once_you_approve_them() {
    let scratch = Scratch::new("plugin-remote-private");
    let open = plugin_remote(&scratch, "plugged/hidden", |work| {
        claude_plugin(work, Some("tools"));
    });
    // The same repository, which another server serves only with credentials.
    let served = scratch.root.join("served");
    let private = git_server(&served, Access::Password(SIGNED_IN));
    let url = private.url("plugged/hidden");
    let marker = credential_helper(&scratch);
    let label = format!("PLUGIN {url}");
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    let grant = format!("CREDENTIALS {url}\n");

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains(&format!("\n  {grant}")), "{message}");
    assert!(!marker.exists(), "a credential helper ran");
    assert!(source_lines(&dir).is_empty());

    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
    let head = open.head();
    let locked = [format!(
        "SOURCE {url} HEAD refs/heads/main {head} credentials"
    )];
    assert_eq!(source_lines(&dir), locked);
    fs::remove_file(&marker).unwrap();
    rebuild_hits(&scratch, &dir, &private);

    // The download cache now holds the commit from the open server too.
    let other = scratch.project("other", &with_repo(&format!("PLUGIN {}\n", open.url)));
    scratch.build(&other, &[]);
    // A lock that pins the private one, without the mark, so only the
    // `REPO`, which needs the whole history, finds that it needs them.
    let lock = fs::read_to_string(other.join("Agentfile.lock")).unwrap();
    let harness = common::locked_harness(&lock);
    fs::write(
        other.join("Agentfile.lock"),
        format!("LOCK 1\n{harness}\nSOURCE {url} HEAD refs/heads/main {head}\n"),
    )
    .unwrap();
    let lines = format!("REPO {url} /opt/full history\n{label}\n");
    scratch.write_agentfile(&other, &with_repo(&lines));
    let output = scratch.ap_granting(&other, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(source_lines(&other), locked);
    let layer = |name: &str| {
        let agent = scratch.agent(name);
        let layer = agent.layers.iter().find(|it| it.instruction == label);
        layer.expect("no layer").key.clone()
    };
    assert_eq!(layer("other"), layer("notes"));
    fs::remove_file(&marker).unwrap();
    rebuild_hits(&scratch, &other, &private);
}

/// A tool of a server that a remote `PLUGIN` or `MCP` registers gets no
/// warning on the first build, which reads the Agentfile before it fetches the
/// source. A tool of no server gets its warning once.
#[test]
fn a_remote_source_s_servers_are_known_before_a_tool_is_a_warning() {
    for (name, tool) in [
        ("PLUGIN", "mcp__plugin_tools_notes__add"),
        ("MCP", "mcp__notes__add"),
    ] {
        let scratch = Scratch::new(&format!("remote-tools-{name}"));
        let remote = plugin_remote(&scratch, "plugged/tools", |work| {
            claude_plugin(work, Some("tools"));
        });
        let lines = format!("{name} {}\nSKILL ./review\n", remote.url);
        let dir = scratch.project("notes", &with_repo(&lines));
        skill(&dir.join("review"));
        let tools = format!("{tool} mcp__gone__add");
        let text =
            format!("---\nname: review\ndescription: Reviews.\nallowed-tools: {tools}\n---\n");
        fs::write(dir.join("review/SKILL.md"), text).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.contains("mcp__gone__add"), "{message}");
    }
}

/// The error of a build in `dir`, whose one source is at `url`, with the
/// address space limited to `memory` and the CPU time to `seconds`.
#[cfg(target_os = "linux")]
fn bounded_error(scratch: &Scratch, dir: &Path, url: &str, memory: u64, seconds: u64) -> String {
    let mut command = scratch.command(dir, &["build"], &[], "");
    common::repo::limit_cpu(&mut command, seconds);
    common::repo::limit_memory(&mut command, memory);
    let output = command.output().unwrap();
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    let start = format!("Agentfile:3: {url}: ");
    let why = message.strip_prefix(&start).expect(&message);
    why.strip_suffix('\n').unwrap().to_string()
}

/// The instructions that read [`plugin_at_root`] within the same limits, since
/// a plugin's `.mcp.json` makes its directory an `MCP` source too.
#[cfg(target_os = "linux")]
const LIMITED: [&str; 2] = ["PLUGIN", "MCP"];

/// A remote whose root is the Claude Code plugin `tools`, with an empty
/// `README` beside it, which [`common::repo::commit_wide`] names.
#[cfg(target_os = "linux")]
fn plugin_at_root(scratch: &Scratch) -> Remote {
    plugin_remote(scratch, "plugged/tools", |work| {
        claude_plugin(work, Some("tools"));
        fs::write(work.join("README"), "").unwrap();
    })
}

/// The remote's tree names one tree from 62 entries, which names one from
/// 62, and so on, four deep: about 15 million entries from a few small
/// objects. The CPU limit only stops a hang.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 1 GiB of tree read, or 4 GiB for a `SKILL` | Fails when finding what to install would read more than 1 GiB, or 4 GiB for a `SKILL`, of the tree below the source's subdirectory, and of each plugin with a hook that it renders for Codex, where each entry it reads takes its path's length in whole blocks of 4 KiB, and at least one. `REPO` has no such limit |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_whose_tree_names_one_tree_many_times_fails_within_a_bound() {
    let scratch = Scratch::new("plugin-wide-tree");
    let mut remote = plugin_at_root(&scratch);
    common::repo::commit_wide(&remote.work, "wide", &[62, 62, 62, 62]);
    remote.push();
    for name in LIMITED {
        let line = format!("{name} {}\n", remote.url);
        let dir = scratch.project(&name.to_lowercase(), &with_repo(&line));
        assert_eq!(
            bounded_error(&scratch, &dir, &remote.url, 2 << 30, 60),
            "listing the files would read more than 1 GiB",
            "{name}"
        );
    }
}

/// The source names one file of 256 MiB from 17 entries, which takes more
/// than 4 GiB in the layer, and is read once.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 4 GiB in the layer | Fails when what the instruction installs would take more than 4 GiB in its layer, where each file, directory, and symlink, a clone's `.git` too, takes its size in whole blocks of 4 KiB, and at least one |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_that_would_take_more_than_4_gib_fails_within_a_bound() {
    let scratch = Scratch::new("plugin-wide");
    let mut remote = plugin_at_root(&scratch);
    common::repo::commit_zeros(&remote.work, "README", 256 << 20, false);
    common::repo::commit_wide(&remote.work, "wide", &[17]);
    remote.push();
    for name in LIMITED {
        let line = format!("{name} {}\n", remote.url);
        let dir = scratch.project(&name.to_lowercase(), &with_repo(&line));
        assert_eq!(
            bounded_error(&scratch, &dir, &remote.url, 1 << 30, 600),
            "the layer would take more than 4 GiB",
            "{name}"
        );
    }
}

/// Each skill of the plugin is in a hidden folder of the one before it, where
/// Codex doesn't look for a skill, and the last one holds 33480 files. The
/// manifest names each as a skill of its own, so a rendering for Codex has a
/// copy of the last one in each. `ap` counts the copies before it makes them,
/// so 40 would take more than a layer may. 10 fit there, but `ap` lists them
/// to look for the skills that Codex finds in a plugin with a hook, and counts
/// their paths first.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 1 GiB of tree read, or 4 GiB for a `SKILL` | Fails when finding what to install would read more than 1 GiB, or 4 GiB for a `SKILL`, of the tree below the source's subdirectory, and of each plugin with a hook that it renders for Codex, where each entry it reads takes its path's length in whole blocks of 4 KiB, and at least one. `REPO` has no such limit |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_plugin_whose_skills_nest_fails_within_a_bound() {
    for (count, exceeded) in [
        (40, "the layer would take more than 4 GiB"),
        (10, "listing the files would read more than 1 GiB"),
    ] {
        let scratch = Scratch::new(&format!("plugin-nested-{count}"));
        let mut deepest = "deep".to_string();
        let mut remote = plugin_remote(&scratch, "plugged/tools", |work| {
            let mut skills = Vec::new();
            for at in 0..count {
                deepest.push_str(&format!("/.in/s{at}"));
                let text = format!("---\nname: s{at}\ndescription: Nests.\n---\n");
                fs::create_dir_all(work.join(&deepest)).unwrap();
                fs::write(work.join(&deepest).join("SKILL.md"), text).unwrap();
                skills.push(format!("\"./{deepest}\""));
            }
            // The deepest first, because a skill inside one read before
            // belongs to it.
            skills.reverse();
            fs::create_dir_all(work.join(".claude-plugin")).unwrap();
            fs::write(
                work.join(".claude-plugin/plugin.json"),
                format!(
                    "{{\"name\": \"tools\", \"skills\": [{}]}}",
                    skills.join(", ")
                ),
            )
            .unwrap();
            plugin_hooks(work, &["Stop"]);
            fs::write(work.join("README"), "").unwrap();
        });
        common::repo::commit_wide(&remote.work, "wide", &[62, 60, 9]);
        let below = format!("--prefix={deepest}/wide/");
        common::repo::run(&remote.work, &["read-tree", &below, "HEAD:wide"]);
        common::repo::run(&remote.work, &["commit", "-q", "-m", "deepest"]);
        remote.push();
        let agent = "AGENT codex:0.171.0\nOS minimal\n";
        let dir = scratch.project("notes", &format!("{agent}PLUGIN {}\n", remote.url));
        assert_eq!(
            bounded_error(&scratch, &dir, &remote.url, 2 << 30, 600),
            exceeded
        );
    }
}

/// Below 480 nested folders, the source has 30,752 Markdown files that are one
/// empty blob. The `skills` of its Claude Code manifest names each folder, and
/// then the `commands` of its entry in a marketplace does, which makes a list
/// of files that is too long. `ap build` lists the files about once either way.
/// The CPU limit is far above what that takes, and far below what listing them
/// again for each folder does.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_plugin_that_names_many_nested_folders_is_read_within_a_bound() {
    let folders: Vec<String> = (0..480)
        .map(|depth| format!("\"./wide{}\"", "/0".repeat(depth)))
        .collect();
    let folders = folders.join(",");
    let hello = "\"commands\": {\"hello\": {\"source\": \"./commands/hello.md\"}}";
    let skills = format!("\"skills\": [{folders}]");
    let commands = format!("\"commands\": [{folders}]");
    for (case, keys, entry, code, why) in [
        ("skills", &*skills, "\"version\": \"1\"", 0, ""),
        ("commands", hello, &*commands, 1, "longer than 262144"),
    ] {
        let scratch = Scratch::new(&format!("plugin-named-{case}"));
        let mut remote = plugin_remote(&scratch, "plugged/tools", |work| {
            claude_plugin(work, Some("tools"));
            let manifest = format!("{{\"name\": \"tools\", {keys}}}");
            fs::write(work.join(".claude-plugin/plugin.json"), manifest).unwrap();
            let entry = format!("{{\"name\": \"tools\", \"source\": \"./\", {entry}}}");
            listing(work, "claude", &[entry]);
            fs::write(work.join("README"), "").unwrap();
        });
        let widths = [&[62, 62, 8][..], &[1; 479]].concat();
        common::repo::commit_wide_of(&remote.work, "wide", &widths, ".md");
        remote.push();
        let line = format!("PLUGIN {} tools\n", remote.url);
        let dir = scratch.project("notes", &with_repo(&line));

        let mut command = scratch.command(&dir, &["build"], &[], "");
        common::repo::limit_cpu(&mut command, 20);
        let output = command.output().unwrap();

        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(code), "{case}: {message}");
        assert!(message.contains(why), "{case}: {message}");
    }
}

/// The plugin's twelve hooks files name 192,000 events that no harness fires.
/// Codex gets a rendering of the plugin, and Claude Code gets what its entry in
/// a marketplace makes of it, which names the first 16,000 events too. A second
/// build gets another plugin, so it plans its layers twice, and warns only once
/// of what both plans warn of. The CPU limit is far above what a build that
/// looks each event and each warning up once takes, and far below what comparing
/// each one with every one before it does.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
// spec(PLUGIN): A plugin in the harness's own format gets the same warning for a component that the harness wouldn't load or run as written, and keeps the component, because `ap` installs such a plugin as it is.
// spec(PLUGIN): The hooks on an event in the entry replace the plugin's own on that event.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_plugin_whose_hooks_name_many_events_is_read_within_a_bound() {
    const IN_FILE: usize = 16_000;
    const FILES: usize = 12;
    let name = |event: usize| format!("e{event:06}");
    let hooks = |file: usize| {
        let events = file * IN_FILE..(file + 1) * IN_FILE;
        let events: Vec<String> = events
            .map(|event| format!("\"{}\":[{{}}]", name(event)))
            .collect();
        format!("{{{}}}", events.join(","))
    };
    let files: Vec<String> = (0..FILES).map(|at| format!("\"./h{at}.json\"")).collect();
    let manifest = format!("{{\"name\": \"tools\", \"hooks\": [{}]}}", files.join(","));
    let entry = format!(
        "{{\"name\": \"tools\", \"source\": \"./\", \"hooks\": {}}}",
        hooks(0)
    );
    // The entry's events come after the plugin's own.
    let moved = (IN_FILE..FILES * IN_FILE).chain(0..IN_FILE).collect();
    let plain = (0..FILES * IN_FILE).collect::<Vec<usize>>();
    for (case, agent, shown, entry, order) in [
        ("plain", "codex:0.171.0", "Codex", None, plain),
        ("entry", "claude:2.1.3", "Claude Code", Some(entry), moved),
    ] {
        let scratch = Scratch::new(&format!("plugin-events-{case}"));
        let remote = plugin_remote(&scratch, "plugged/tools", |work| {
            claude_plugin(work, Some("tools"));
            fs::write(work.join(".claude-plugin/plugin.json"), &manifest).unwrap();
            for at in 0..FILES {
                let text = format!("{{\"hooks\":{}}}", hooks(at));
                fs::write(work.join(format!("h{at}.json")), text).unwrap();
            }
            if let Some(entry) = &entry {
                listing(work, "claude", std::slice::from_ref(entry));
            }
        });
        let last = FILES * IN_FILE;
        let more = plugin_remote(&scratch, "plugged/more", |work| {
            let manifest = work.join(".claude-plugin/plugin.json");
            fs::create_dir(work.join(".claude-plugin")).unwrap();
            fs::write(manifest, "{\"name\": \"more\"}").unwrap();
            plugin_hooks(work, &[&name(last)]);
        });
        let names = if entry.is_some() { " tools" } else { "" };
        let one = format!("AGENT {agent}\nOS minimal\nPLUGIN {}{names}\n", remote.url);
        let two = format!("{one}PLUGIN {}\n", more.url);
        let dir = scratch.project("notes", &one);

        for (lines, last) in [(one, None), (two, Some(last))] {
            scratch.write_agentfile(&dir, &lines);
            let mut command = scratch.command(&dir, &["build"], &[], "");
            common::repo::limit_cpu(&mut command, 20);
            let output = command.output().unwrap();

            let message = stderr(&output);
            let start: String = message.chars().take(2000).collect();
            let end = message.lines().last();
            assert_eq!(
                output.status.code(),
                Some(0),
                "{case}, {lines}: {start}, then {end:?}"
            );
            // Each event has one warning, in the order of the events.
            let never = format!("{shown} never fires `");
            let warned = (message.lines())
                .filter_map(|line| Some(line.split_once(&never)?.1.split_once('`')?.0));
            let order = order.iter().copied().chain(last).map(name);
            assert!(warned.eq(order), "{case}, {lines}: {start}");
        }
    }
}

/// The plugin is Claude Code's, which Codex gets a rendering of, and holds
/// directories about as deep as git's own default, 2048, lets a remote send
/// them. No reader of the tree runs out of stack.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_plugin_nests_as_deep_as_git_sends_it() {
    let scratch = Scratch::new("plugin-deep");
    let mut remote = plugin_at_root(&scratch);
    let agent = "AGENT codex:0.171.0\nOS minimal\n";
    let dir = scratch.project("notes", &format!("{agent}PLUGIN {}\n", remote.url));
    common::repo::commit_stacked(&remote.work, "deep", [false; 2040]);
    remote.push();
    scratch.build(&dir, &[]);
}

// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 512 MiB for pack indexes in all | Fails before `ap build` reads a pack index when the source's are larger than 512 MiB in all |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_with_an_object_or_a_pack_index_larger_than_512_mib_fails_before_it_reads_it() {
    let scratch = Scratch::new("source-large-object");
    let mut remote = plugin_at_root(&scratch);
    common::repo::commit_zeros(&remote.work, "big", (512 << 20) + 1, false);
    remote.push();
    for name in LIMITED {
        let line = format!("{name} {}\n", remote.url);
        let dir = scratch.project(&name.to_lowercase(), &with_repo(&line));
        let why = bounded_error(&scratch, &dir, &remote.url, 1 << 30, 600);
        assert!(why.contains("larger than the limit"), "{name}: {why}");
    }

    for case in ["index", "indexes"] {
        let scratch = Scratch::new(&format!("source-large-{case}"));
        let remote = plugin_at_root(&scratch);
        let dirs = LIMITED.map(|name| {
            let line = format!("{name} {}\n", remote.url);
            let dir = scratch.project(&name.to_lowercase(), &with_repo(&line));
            scratch.build(&dir, &[]);
            dir
        });
        let expected = oversize_pack_indexes(&scratch, &remote, case == "indexes");
        for dir in dirs {
            let why = bounded_error(&scratch, &dir, &remote.url, 1 << 30, 600);
            assert_eq!(why, expected);
        }
    }
}

/// The plugin has 65 commands that are one file of 1 MiB, of which `ap
/// build` reads 256 KiB for each, and so 16 MiB for 64 of them. Then it has
/// one skill of 17 MiB.
// spec(PLUGIN): `ap build` also fails, with an error that names the source, when a remote `PLUGIN`'s plugins' manifests, the marketplace's, and the files that `ap build` reads components from would take more than 16 MiB, where each takes its first 256 KiB at most, in whole blocks of 4 KiB, and at least one, and one that `ap` changes for the harness takes its whole size too.
#[test]
fn a_remote_plugin_with_more_than_16_mib_of_components_fails() {
    let scratch = Scratch::new("plugin-many-components");
    let mut remote = plugin_remote(&scratch, "plugged/tools", |work| {
        claude_plugin(work, Some("tools"));
        for at in 0..62 {
            let text = format!("Say {at}.\n").repeat(1 << 16);
            fs::write(work.join(format!("commands/c{at:02}.md")), text).unwrap();
        }
    });
    // With the manifest, the skill, and the command `hello`, 62 commands fit.
    let dir = scratch.project("notes", &with_repo(&format!("PLUGIN {}\n", remote.url)));
    scratch.build(&dir, &[]);

    for at in 62..64 {
        let text = "Say more.\n".repeat(1 << 16);
        fs::write(remote.work.join(format!("commands/c{at:02}.md")), text).unwrap();
    }
    common::repo::run(&remote.work, &["add", "."]);
    remote.advance("three\n");
    let output = scratch.ap(&dir, &["update"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    let start = format!("Agentfile:3: {}: couldn't read ", remote.url);
    assert!(message.starts_with(&start), "{message}");
    let exceeded = ": the manifests and components would take more than 16 MiB\n";
    assert!(message.ends_with(exceeded), "{message}");

    // Antigravity gets the plugin's directory in each skill's text, so `ap`
    // reads all of this one, which Claude Code gets as it is.
    let text = "---\nname: lint\ndescription: Lints.\n---\n${CLAUDE_PLUGIN_ROOT}\n";
    let long = text.to_string() + &"${CLAUDE_PLUGIN_ROOT}\n".repeat(800_000);
    fs::write(remote.work.join("skills/lint/SKILL.md"), long).unwrap();
    fs::remove_dir_all(remote.work.join("commands")).unwrap();
    common::repo::run(&remote.work, &["add", "."]);
    remote.advance("four\n");
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let lines = format!(
        "AGENT antigravity:1.5.30\nOS minimal\nPLUGIN {}\n",
        remote.url
    );
    scratch.write_agentfile(&dir, &lines);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let exceeded = format!("Agentfile:3: {}{exceeded}", remote.url);
    assert_eq!(stderr(&output), exceeded);
}
