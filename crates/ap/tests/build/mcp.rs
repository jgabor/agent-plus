use super::credentials::{SIGNED_IN, credential_helper, rebuild_hits};
use super::hosts::plugin_with_servers;
use super::plugins::file_text;
use super::remote_plugins::{add_submodule, plain_modes, plugin_remote};
use super::repo::with_repo;
use super::*;

/// Where `ap build` captures the `MCP` source `source`: a local one as
/// written, or what [`remote_mcp`] gives for a remote one.
fn mcp_dir(source: &str) -> String {
    let id = &store::sha256(source.as_bytes())[..16];
    format!("/usr/local/lib/ap/mcp/{id}")
}

/// A remote `MCP` source, as the text that names where it is captured.
fn remote_mcp(repository: &str, subdirectory: &str, reference: &str) -> String {
    [repository, subdirectory, reference]
        .map(|part| format!("{}:{part}", part.len()))
        .concat()
}

/// Writes an MCP source at `dir`: `file`, holding `manifest`, and a server
/// script beside it.
pub(super) fn mcp_source(dir: &Path, file: &str, manifest: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(file), manifest).unwrap();
    fs::write(dir.join("server.sh"), "#!/bin/sh\nexec cat\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    for (path, mode) in [(file, 0o644), ("server.sh", 0o755)] {
        fs::set_permissions(dir.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
}

pub(super) const CLAUDE_MCP: &str = "/etc/ap/mcp.json";
pub(super) const CODEX_MCP: &str = "/etc/codex/config.toml";
const ANTIGRAVITY_MCP: &str = "/home/agent/.gemini/config/mcp_config.json";
pub(super) const OPENCODE_MCP: &str = "/etc/opencode/opencode.json";

/// The server `name` in `file`, a harness's JSON, whose servers are at the
/// end of `keys`.
pub(super) fn json_server(file: &str, keys: &[&str], name: &str) -> extensions::json::Value {
    let parsed = extensions::json::parse(file).expect("not JSON");
    (keys.iter().chain([&name]))
        .try_fold(&parsed, |value, key| value.get(key))
        .unwrap_or_else(|| panic!("{name}: {file}"))
        .clone()
}

/// A Claude Code `.mcp.json` with one stdio server, `notes`, whose command
/// is the script beside it.
pub(super) const NOTES_MCP: &str = r#"{
  "mcpServers": {
    "notes": {
      "command": "./server.sh",
      "args": ["--root", "${NOTES_ROOT}"],
      "env": { "NOTES_TOKEN": "${NOTES_TOKEN}" }
    }
  }
}
"#;

/// An Agent Plugins 1.0 `mcp.json` with one stdio server, `notes`, whose
/// command is the script beside it.
pub(super) const NOTES_PLUGINS_MCP: &str = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "notes": {
      "type": "stdio",
      "command": "./server.sh",
      "args": ["--root", "${NOTES_ROOT}"]
    }
  }
}
"#;

// spec(MCP): The first form registers the servers declared in the source's `.mcp.json` or `mcp.json`.
// spec(MCP): `ap build` captures the source's directory.
// spec(MCP): A stdio server's `command` with a `/` that starts with neither `/` nor `$` names a file in it, and a bare name is looked up on `PATH`, as the harness does.
// spec(MCP): Every other value is written as it is, so `.` in `args` names the harness's working directory.
// spec(MCP): The adapter writes the servers from `MCP`, and `ap`'s own (see [Agents calling agents](#agents-calling-agents)), into a file it manages, and points the harness at it (`--mcp-config` for Claude Code) or writes it where the harness reads it, so a rebuild's changes reach a persisted home.
#[test]
fn a_local_mcp_source_registers_its_servers_for_claude_code() {
    let scratch = Scratch::new("mcp-local-claude");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nMCP ./servers\n");
    mcp_source(&dir.join("servers"), ".mcp.json", NOTES_MCP);

    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), "MCP ./servers".to_string())),
        "{out}"
    );
    let image = layer_image(&scratch, "notes", "MCP ./servers");
    let found = under(&image, &format!("{}/", mcp_dir("./servers")));
    assert_eq!(
        found["server.sh"],
        common::erofs::Entry::File(0o755, b"#!/bin/sh\nexec cat\n".to_vec())
    );
    assert!(found.contains_key(".mcp.json"), "{found:?}");

    let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
    let command = format!("\"command\": \"{}/server.sh\"", mcp_dir("./servers"));
    assert!(file.contains(&command), "{file}");
    assert!(file.contains("\"type\": \"stdio\""), "{file}");
    // A variable is left for Claude Code to expand in the guest.
    assert!(file.contains("\"${NOTES_ROOT}\""), "{file}");
    assert!(
        file.contains("\"NOTES_TOKEN\": \"${NOTES_TOKEN}\""),
        "{file}"
    );

    // A bare name, and an argument that names no file in the source, are
    // written as they are.
    let manifest = r#"{"mcpServers": {"node": {"command": "node", "args": ["./index.js"]}}}"#;
    fs::write(dir.join("servers/.mcp.json"), manifest).unwrap();
    scratch.build(&dir, &[]);
    let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
    assert!(file.contains("\"command\": \"node\""), "{file}");
    assert!(file.contains("\"args\": [\"./index.js\"]"), "{file}");
    // The file is outside the agent's home, so a persisted home can't keep
    // an old one.
    assert!(!CLAUDE_MCP.starts_with("/home/agent"));
}

// spec(MCP): The first form registers the servers declared in the source's `.mcp.json` or `mcp.json`.
// spec(MCP): `ap build` captures the source's directory.
// spec(MCP): A stdio server's `command` with a `/` that starts with neither `/` nor `$` names a file in it, and a bare name is looked up on `PATH`, as the harness does.
// spec(MCP): Every other value is written as it is, so `.` in `args` names the harness's working directory.
// spec(MCP): The adapter writes the servers from `MCP`, and `ap`'s own (see [Agents calling agents](#agents-calling-agents)), into a file it manages, and points the harness at it (`--mcp-config` for Claude Code) or writes it where the harness reads it, so a rebuild's changes reach a persisted home.
#[test]
fn a_local_mcp_source_registers_its_servers_for_codex() {
    let scratch = Scratch::new("mcp-local-codex");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nMCP ./servers\n");
    mcp_source(&dir.join("servers"), "mcp.json", NOTES_PLUGINS_MCP);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no MCP file");
    assert!(file.contains("[mcp_servers.\"notes\"]\n"), "{file}");
    let command = format!("command = \"{}/server.sh\"\n", mcp_dir("./servers"));
    assert!(file.contains(&command), "{file}");
    assert!(
        file.contains("args = [\"--root\", \"${NOTES_ROOT}\"]\n"),
        "{file}"
    );
    assert!(!CODEX_MCP.starts_with("/home/agent"));
}

// spec(MCP): The second form registers a remote server that speaks MCP over HTTP.
#[test]
fn an_mcp_line_with_a_url_registers_a_remote_server() {
    for (harness, path, expected) in [
        (
            "claude",
            CLAUDE_MCP,
            "\"docs\": {\n      \"type\": \"http\",\n      \"url\": \"https://mcp.example.com/mcp\"\n    }",
        ),
        (
            "codex:0.171.0",
            CODEX_MCP,
            "[mcp_servers.\"docs\"]\nurl = \"https://mcp.example.com/mcp\"\n",
        ),
        (
            "opencode:2.5.1",
            OPENCODE_MCP,
            "\"docs\": {\n        \"type\": \"remote\",\n        \"url\": \"https://mcp.example.com/mcp\",",
        ),
    ] {
        let scratch = Scratch::new(&format!("mcp-url-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nMCP docs https://mcp.example.com/mcp\n"),
        );
        let out = scratch.build(&dir, &[]);
        // A server with a URL needs no layer of its own.
        assert!(
            !layer_lines(&out)
                .iter()
                .any(|(_, label)| label.starts_with("MCP")),
            "{out}"
        );
        let file = configured(&scratch, "notes", path).expect("no MCP file");
        assert!(file.contains(expected), "{harness}: {file}");
    }
}

// spec(MCP): A server from `MCP` named `ap` fails the build in every tier, and the error names the server and its line, because `ap`'s own server has that name.
#[test]
fn an_mcp_server_named_ap_fails_the_build_in_every_tier() {
    let error = "Agentfile:3: the MCP server `ap` has the name of `ap`'s own MCP server";
    for (tier, os) in TIERS {
        let scratch = Scratch::new(&format!("mcp-named-ap-{tier}"));
        let agentfile = format!("AGENT claude\n{os}\nMCP ap https://mcp.example.com/mcp\n");
        let dir = scratch.project("notes", &agentfile);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{os}");
        let message = stderr(&output);
        assert!(message.contains(error), "{os}: {message}");
    }
    // A server that a source declares fails the same way.
    let scratch = Scratch::new("mcp-named-ap-source");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nMCP ./servers\n");
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        &NOTES_MCP.replace("\"notes\"", "\"ap\""),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.trim_end(), error, "{message}");
}

#[test]
fn an_agent_without_mcp_lines_has_no_mcp_file() {
    for (harness, path) in [
        ("claude", CLAUDE_MCP),
        ("codex:0.171.0", CODEX_MCP),
        ("antigravity:1.5.30", ANTIGRAVITY_MCP),
        ("opencode:2.5.1", OPENCODE_MCP),
    ] {
        let scratch = Scratch::new(&format!("mcp-none-{}", &harness[..5]));
        let dir = scratch.project("notes", &format!("AGENT {harness}\nOS minimal\n"));
        scratch.build(&dir, &[]);
        assert_eq!(configured(&scratch, "notes", path), None, "{harness}");
    }
}

// spec(MCP): A source with both files is read from `.mcp.json` for `claude`, and from `mcp.json`, Agent Plugins 1.0's file, for any other harness.
#[test]
fn a_source_with_both_files_is_read_from_the_targets_own() {
    let plugins = NOTES_PLUGINS_MCP.replace("\"notes\"", "\"plugins\"");
    for (harness, path, server) in [
        ("claude", CLAUDE_MCP, "notes"),
        ("codex:0.171.0", CODEX_MCP, "plugins"),
        ("antigravity:1.5.30", ANTIGRAVITY_MCP, "plugins"),
        ("opencode:2.5.1", OPENCODE_MCP, "plugins"),
    ] {
        let scratch = Scratch::new(&format!("mcp-both-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nMCP ./servers\n"),
        );
        mcp_source(&dir.join("servers"), ".mcp.json", NOTES_MCP);
        fs::write(dir.join("servers/mcp.json"), &plugins).unwrap();
        scratch.build(&dir, &[]);
        let file = configured(&scratch, "notes", path).expect("no MCP file");
        let other = if server == "notes" {
            "plugins"
        } else {
            "notes"
        };
        assert!(file.contains(&format!("\"{server}\"")), "{harness}: {file}");
        assert!(!file.contains(&format!("\"{other}\"")), "{harness}: {file}");
    }
}

// spec(Build): Layers are independent, so a change rebuilds only the layers made from what changed, such as the configuration layer for a new `SYSTEM`, or that layer and the plugin's own for a new `PLUGIN` under Codex.
#[test]
fn an_mcp_layer_is_a_hit_until_a_file_in_it_changes() {
    let scratch = Scratch::new("mcp-hit");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nMCP ./servers\nMCP docs https://mcp.example.com/mcp\n",
    );
    mcp_source(&dir.join("servers"), ".mcp.json", NOTES_MCP);
    scratch.build(&dir, &[]);
    let before = snapshot(&scratch.store());

    let second = layer_lines(&scratch.build(&dir, &[]));
    assert!(
        second.iter().all(|(status, _)| status == "hit"),
        "{second:?}"
    );
    assert_eq!(snapshot(&scratch.store()), before);

    fs::write(dir.join("servers/server.sh"), "#!/bin/sh\nexec tee\n").unwrap();
    let third = layer_lines(&scratch.build(&dir, &[]));
    let statuses: Vec<(&str, &str)> = (third.iter())
        .map(|(status, label)| (status.as_str(), label.as_str()))
        .collect();
    assert_eq!(
        statuses[2..],
        [("built", "MCP ./servers"), ("hit", "harness configuration")],
        "{third:?}"
    );
}

// spec(Build): Layers are independent, so a change rebuilds only the layers made from what changed, such as the configuration layer for a new `SYSTEM`, or that layer and the plugin's own for a new `PLUGIN` under Codex.
#[test]
fn an_mcp_layer_stays_a_hit_when_the_lines_around_it_change() {
    let scratch = Scratch::new("mcp-around");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nMCP ./one\nMCP ./two\n");
    mcp_source(&dir.join("one"), ".mcp.json", NOTES_MCP);
    mcp_source(&dir.join("two"), "mcp.json", MORE_MCP);
    scratch.build(&dir, &[]);

    // The first line goes, and then comes back below the second.
    for lines in ["MCP ./two\n", "MCP ./two\nMCP ./one\n"] {
        scratch.write_agentfile(&dir, &format!("AGENT claude\nOS minimal\n{lines}"));
        let built = layer_lines(&scratch.build(&dir, &[]));
        let two = ("hit".to_string(), "MCP ./two".to_string());
        assert!(built.contains(&two), "{lines}: {built:?}");
        let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
        let command = format!("\"{}/server.sh\"", mcp_dir("./two"));
        assert!(file.contains(&command), "{lines}: {file}");
    }
}

// Nothing in a source with no servers clashes, so two lines can name it.
#[test]
fn two_mcp_lines_can_name_one_source_with_no_servers() {
    let scratch = Scratch::new("mcp-same-source");
    let agentfile = "AGENT claude\nOS minimal\nMCP ./none\nMCP ./none\n";
    let dir = scratch.project("notes", agentfile);
    mcp_source(&dir.join("none"), ".mcp.json", r#"{"mcpServers": {}}"#);
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let image = layer_image(&scratch, "notes", "MCP ./none");
    let found = under(&image, &format!("{}/", mcp_dir("./none")));
    assert!(found.contains_key("server.sh"), "{found:?}");
}

// spec(PLUGIN): The same holds for a server that breaks the format of the file that an [`MCP`](#mcp) source is read from.
#[test]
fn an_mcp_source_with_no_manifest_or_a_rejected_one_fails() {
    let scratch = Scratch::new("mcp-bad");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nMCP ./empty\nMCP ./broken\n",
    );
    fs::create_dir_all(dir.join("empty")).unwrap();
    mcp_source(
        &dir.join("broken"),
        ".mcp.json",
        r#"{"mcpServers": {"good": {"command": "true"}, "bad": {"command": 7}}}"#,
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    assert!(lines[0].starts_with("Agentfile:3: "), "{message}");
    assert!(lines[0].contains(".mcp.json"), "{message}");
    assert!(lines[0].contains("mcp.json"), "{message}");
    assert!(
        lines[0].contains(&dir.join("empty").display().to_string()),
        "{message}"
    );
    assert!(lines[1].starts_with("Agentfile:4: "), "{message}");
    let file = dir.join("broken/.mcp.json");
    assert!(lines[1].contains(&file.display().to_string()), "{message}");
    assert!(lines[1].contains("`bad`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(PLUGIN): Two components that the harness shows by the same name, from any combination of `PLUGIN`, `SKILL`, and `MCP` instructions, are an error.
#[test]
fn two_mcp_servers_with_one_name_fail_and_the_error_names_both_lines() {
    let scratch = Scratch::new("mcp-twice");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nMCP ./one\nMCP ./two\nMCP notes https://mcp.example.com/mcp\n",
    );
    mcp_source(&dir.join("one"), ".mcp.json", NOTES_MCP);
    mcp_source(&dir.join("two"), ".mcp.json", NOTES_MCP);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    for (line, number) in lines.iter().zip(4..) {
        assert!(
            line.starts_with(&format!("Agentfile:{number}: ")),
            "{message}"
        );
        assert!(line.contains("`notes`"), "{message}");
        assert!(line.contains("line 3"), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

/// Writes an agent whose source declares an `sse`, a `ws`, and a stdio
/// server, and returns its directory.
fn transports(scratch: &Scratch, harness: &str) -> PathBuf {
    let agentfile = format!("AGENT {harness}\nOS minimal\nMCP ./servers\n");
    let dir = scratch.project("notes", &agentfile);
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {
          "events": {"type": "sse", "url": "https://mcp.example.com/sse"},
          "socket": {"type": "ws", "url": "wss://mcp.example.com/ws"},
          "notes": {"command": "./server.sh"}
        }}"#,
    );
    dir
}

/// Checks that the agent of `transports` at `dir` builds with a warning for
/// its `sse` and its `ws` server, and without them in the file at `path`, and
/// that it doesn't build with `--strict`.
fn leaves_out_sse_and_ws(scratch: &Scratch, dir: &Path, path: &str) {
    let output = scratch.ap(dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    for (line, server) in lines.iter().zip(["events", "socket"]) {
        assert!(line.starts_with("Agentfile:3: warning: "), "{message}");
        assert!(line.contains(&format!("`{server}`")), "{message}");
    }
    let file = configured(scratch, "notes", path).expect("no MCP file");
    assert!(file.contains("\"notes\""), "{file}");
    assert!(
        !file.contains("events") && !file.contains("socket"),
        "{file}"
    );

    let output = scratch.ap(dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("Agentfile:3: "),
        "{}",
        stderr(&output)
    );
}

// spec(MCP under Antigravity): Antigravity has neither `sse` nor `ws`, so under `AGENT antigravity`, a server with either transport gets the build warning that [MCP](#mcp) gives for a transport the harness doesn't have, and isn't registered.
// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn a_transport_antigravity_doesnt_have_is_a_warning() {
    let scratch = Scratch::new("mcp-sse-antigravity");
    let dir = transports(&scratch, "antigravity:1.5.30");
    leaves_out_sse_and_ws(&scratch, &dir, ANTIGRAVITY_MCP);
}

// spec(MCP under OpenCode): OpenCode has neither `sse` nor `ws`, so under OpenCode, a server with either transport gets the build warning that [MCP](#mcp) gives for a transport the harness doesn't have, and isn't registered.
// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn a_transport_opencode_doesnt_have_is_a_warning() {
    let scratch = Scratch::new("mcp-sse-opencode");
    let dir = transports(&scratch, "opencode:2.5.1");
    leaves_out_sse_and_ws(&scratch, &dir, OPENCODE_MCP);
}

// spec(MCP): A server whose transport the harness doesn't have, `sse` or `ws` on Codex, produces a build warning that names it, and isn't registered.
// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn a_transport_codex_doesnt_have_is_a_warning() {
    let scratch = Scratch::new("mcp-sse-codex");
    let dir = transports(&scratch, "codex:0.171.0");
    leaves_out_sse_and_ws(&scratch, &dir, CODEX_MCP);

    // Claude Code has both.
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nMCP ./servers\nNETWORK +\n");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
    assert!(file.contains("\"type\": \"sse\""), "{file}");
    assert!(file.contains("\"type\": \"ws\""), "{file}");
}

// spec(MCP under Codex): On Codex, a server whose name the locked version won't start fails the build, and the error names the server.
// spec(MCP under Codex): Codex 0.152.0 and later start a name made of ASCII letters, digits, and `_-:@/.`, and older versions start one made of ASCII letters, digits, and `_-`.
#[test]
fn a_name_codex_wont_start_fails_the_build() {
    let scratch = Scratch::new("mcp-name-codex");
    let dir = scratch.project("notes", "AGENT codex:0.171.0\nOS minimal\nMCP ./servers\n");
    // A `.mcp.json` with a stdio server by each name.
    let manifest = |names: &[&str]| {
        let servers: Vec<String> = (names.iter())
            .map(|name| format!("{name:?}: {{\"command\": \"./server.sh\"}}"))
            .collect();
        format!("{{\"mcpServers\": {{{}}}}}", servers.join(", "))
    };
    let names = [
        "a b", "a+b", "a~b", "é", "a.b", "a:b", "a/b", "a@b", "Ab_9-x",
    ];
    mcp_source(&dir.join("servers"), ".mcp.json", &manifest(&names));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    let refused: Vec<&str> = (names.iter().copied())
        .filter(|name| lines.iter().any(|line| line.contains(&format!("`{name}`"))))
        .collect();
    assert_eq!(refused, ["a b", "a+b", "a~b", "é"], "{message}");
    assert_eq!(lines.len(), refused.len(), "{message}");
    for line in lines {
        assert!(line.starts_with("Agentfile:3: Codex 0.171.0 "), "{message}");
    }
    assert!(scratch.agents().get("notes").unwrap().is_none());

    // Codex 0.151.0 starts no name with `:`, `@`, `/`, or `.`.
    let names = ["a.b", "a:b", "a/b", "a@b", "Ab_9-x"];
    mcp_source(&dir.join("servers"), ".mcp.json", &manifest(&names));
    scratch.write_agentfile(&dir, "AGENT codex:0.151.0\nOS minimal\nMCP ./servers\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    let refused: Vec<&str> = (names.iter().copied())
        .filter(|name| lines.iter().any(|line| line.contains(&format!("`{name}`"))))
        .collect();
    assert_eq!(refused, ["a.b", "a:b", "a/b", "a@b"], "{message}");
    assert_eq!(lines.len(), refused.len(), "{message}");
    for line in lines {
        assert!(line.starts_with("Agentfile:3: Codex 0.151.0 "), "{message}");
    }

    // Codex 0.171.0 starts them all, so they build.
    scratch.write_agentfile(&dir, "AGENT codex:0.171.0\nOS minimal\nMCP ./servers\n");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no MCP file");
    for name in names {
        assert!(file.contains(&format!("{name:?}")), "{file}");
    }
}

// spec(MCP): A `.mcp.json` with no `mcpServers` key is read as the servers themselves, as Claude Code reads a plugin's.
// spec(MCP): `ap` drops the keys of a server that it doesn't translate, such as Claude Code's `headersHelper` and `oauth`, even for Claude Code.
#[test]
fn a_flat_mcp_json_registers_its_servers_and_unknown_keys_are_dropped() {
    let scratch = Scratch::new("mcp-flat");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nMCP ./servers\n");
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        r#"{"docs": {"type": "http", "url": "https://mcp.example.com/mcp",
          "headersHelper": "./headers.sh", "oauth": {"clientId": "x"}}}"#,
    );
    scratch.build(&dir, &[]);
    let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
    assert!(file.contains("\"docs\""), "{file}");
    assert!(!file.contains("headersHelper"), "{file}");
    assert!(!file.contains("oauth"), "{file}");
}

/// A `.mcp.json` whose servers name files in their source by relative
/// arguments and by `${CLAUDE_PLUGIN_ROOT}`, beside arguments that name no
/// file in it.
const FILES_MCP: &str = r#"{"mcpServers": {
  "node": {"command": "node", "args": ["./dist/index.js", "--again", "dist/index.js",
    "-y", "@scope/server", "./missing.js", ".", "dist", "../servers/server.sh",
    "config.json", "./link.js", "dist/index.js/"]},
  "plugin": {"command": "${CLAUDE_PLUGIN_ROOT}/server.sh",
    "args": ["--config", "${CLAUDE_PLUGIN_ROOT}/config.json"],
    "env": {"DATA": "${CLAUDE_PLUGIN_ROOT}/data"}}
}}"#;

// spec(MCP): `${CLAUDE_PLUGIN_ROOT}` in a stdio server's `command`, `args`, or `env` names the source's directory on every harness, as it names a plugin's directory in Claude Code.
// spec(MCP): An argument that is a relative path to a file in the source's directory names that file, as in `"args": ["./dist/index.js"]`.
// spec(MCP): Every other value is written as it is, so `.` in `args` names the harness's working directory.
// spec(MCP under OpenCode): Under OpenCode, `${CLAUDE_PLUGIN_ROOT}`, `${PLUGIN_ROOT}`, `${PLUGIN_DATA}`, and a relative `cwd` name the directories that [MCP](#mcp) says, because `ap` writes each directory's path in the guest in their place.
#[test]
fn an_mcp_server_finds_a_file_in_its_source_by_an_argument_or_the_plugin_root() {
    for (harness, path) in [
        ("claude", CLAUDE_MCP),
        ("codex:0.171.0", CODEX_MCP),
        ("antigravity:1.5.30", ANTIGRAVITY_MCP),
        ("opencode:2.5.1", OPENCODE_MCP),
    ] {
        let scratch = Scratch::new(&format!("mcp-files-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nMCP ./servers\n"),
        );
        let source = dir.join("servers");
        mcp_source(&source, ".mcp.json", FILES_MCP);
        fs::create_dir_all(source.join("dist")).unwrap();
        fs::write(source.join("dist/index.js"), "").unwrap();
        fs::write(source.join("config.json"), "{}").unwrap();
        std::os::unix::fs::symlink("dist/index.js", source.join("link.js")).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        // Codex gets no `${VAR}` to warn about.
        assert_eq!(stderr(&output), "", "{harness}");

        let file = configured(&scratch, "notes", path).expect("no MCP file");
        let at = |rest: &str| format!("\"{}/{rest}\"", mcp_dir("./servers"));
        assert_eq!(file.matches(&at("dist/index.js")).count(), 2, "{file}");
        assert_eq!(file.matches(&at("config.json")).count(), 2, "{file}");
        for value in ["server.sh", "data", "link.js"] {
            assert!(file.contains(&at(value)), "{harness}: {value}: {file}");
        }
        assert!(!file.contains("CLAUDE_PLUGIN_ROOT"), "{file}");
        // What names no file in the source is written as it is.
        for value in [
            "@scope/server",
            "./missing.js",
            ".",
            "dist",
            "../servers/server.sh",
            "dist/index.js/",
        ] {
            assert!(
                file.contains(&format!("\"{value}\"")),
                "{harness}: {value}: {file}"
            );
        }
    }
}

// spec(MCP): A relative `command` that leaves the directory, such as `../tools/server`, fails the build, and the error names the server.
#[test]
fn a_relative_command_that_leaves_the_source_fails() {
    let scratch = Scratch::new("mcp-leaves");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nMCP ./servers\n");
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {
          "up": {"command": "../tools/server"},
          "around": {"command": "./bin/../../tools/server"},
          "doubled": {"command": ".//../tools/server"},
          "inside": {"command": "./bin/../server.sh"}
        }}"#,
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 3, "{message}");
    for (server, command) in [
        ("up", "../tools/server"),
        ("around", "./bin/../../tools/server"),
        ("doubled", ".//../tools/server"),
    ] {
        let line = (lines.iter())
            .find(|line| line.contains(&format!("`{server}`")))
            .unwrap_or_else(|| panic!("{message}"));
        assert!(line.starts_with("Agentfile:3: "), "{message}");
        assert!(line.contains(&format!("`{command}`")), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

/// An Agent Plugins `mcp.json` whose servers print the directory they start
/// in, from each form of `cwd` in the source's directory, and their
/// arguments.
const CWD_MCP: &str = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "relative": {"type": "stdio", "command": "./pwd.sh", "args": ["a b", "c"],
      "cwd": "./data"},
    "root": {"type": "stdio", "command": "./pwd.sh", "cwd": "${PLUGIN_ROOT}"},
    "below": {"type": "stdio", "command": "./pwd.sh", "cwd": "${PLUGIN_ROOT}/data/"}
  }
}"#;

/// The directory each server in [`CWD_MCP`] starts in, below the source's,
/// and the arguments it prints after it, one to a line.
const CWD_STARTS: [(&str, &str, &str); 3] = [
    ("relative", "data", "a b\nc\n"),
    ("root", "", ""),
    ("below", "data", ""),
];

/// `at` below `dir`, or `dir` when `at` is empty.
fn below(dir: &str, at: &str) -> String {
    match at {
        "" => dir.to_string(),
        at => format!("{dir}/{at}"),
    }
}

// spec(MCP): A stdio server's relative `cwd`, or one that starts with `${PLUGIN_ROOT}`, names a directory in the source's directory, and the server starts there on every harness.
// spec(MCP under Claude Code): Claude Code ignores a `cwd` in its configuration, so the adapter starts a stdio server with a `cwd` through `/bin/sh`, which changes to the directory first.
// spec(MCP under OpenCode): Under OpenCode, `${CLAUDE_PLUGIN_ROOT}`, `${PLUGIN_ROOT}`, `${PLUGIN_DATA}`, and a relative `cwd` name the directories that [MCP](#mcp) says, because `ap` writes each directory's path in the guest in their place.
#[test]
fn an_mcp_server_starts_in_the_directory_its_cwd_names() {
    for harness in [
        "claude",
        "codex:0.171.0",
        "antigravity:1.5.30",
        "opencode:2.5.1",
    ] {
        let scratch = Scratch::new(&format!("mcp-cwd-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nMCP ./servers\n"),
        );
        let source = dir.join("servers");
        mcp_source(&source, "mcp.json", CWD_MCP);
        fs::create_dir_all(source.join("data")).unwrap();
        fs::write(
            source.join("pwd.sh"),
            "#!/bin/sh\npwd -P\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\"; done\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(source.join("pwd.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

        let native: Option<(&str, &[&str])> = match &harness[..5] {
            "antig" => Some((ANTIGRAVITY_MCP, &["mcpServers"])),
            "openc" => Some((OPENCODE_MCP, &["mcp", "servers"])),
            _ => None,
        };
        if let Some((path, keys)) = native {
            let file = configured(&scratch, "notes", path).expect("no MCP file");
            for (name, at, _) in CWD_STARTS {
                let server = json_server(&file, keys, name);
                assert_eq!(
                    server.get("cwd").and_then(extensions::json::Value::as_str),
                    Some(below(&mcp_dir("./servers"), at).as_str()),
                    "{name}: {file}"
                );
            }
            continue;
        }
        if harness != "claude" {
            let file = configured(&scratch, "notes", CODEX_MCP).expect("no MCP file");
            for (name, at, _) in CWD_STARTS {
                let table = format!("[mcp_servers.\"{name}\"]\n");
                let start = file.find(&table).unwrap_or_else(|| panic!("{file}"));
                let rest = &file[start + table.len()..];
                let table = &rest[..rest.find("\n[").unwrap_or(rest.len())];
                let cwd = format!("cwd = \"{}\"\n", below(&mcp_dir("./servers"), at));
                assert!(table.contains(&cwd), "{name}: {file}");
            }
            continue;
        }
        // Each server's command runs on the host, from the source in place
        // of its capture, and prints where it started.
        let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
        let parsed = extensions::json::parse(&file).expect("not JSON");
        let host = source.canonicalize().unwrap();
        let host = host.to_str().unwrap();
        for (name, at, printed_args) in CWD_STARTS {
            let server = (parsed
                .get("mcpServers")
                .and_then(|servers| servers.get(name)))
            .unwrap_or_else(|| panic!("{name}: {file}"));
            let text = |value: &extensions::json::Value| {
                value.as_str().unwrap().replace(&mcp_dir("./servers"), host)
            };
            let command = text(server.get("command").unwrap());
            assert_eq!(command, "/bin/sh", "{name}: {file}");
            assert!(server.get("cwd").is_none(), "{name}: {file}");
            let args: Vec<String> = server
                .get("args")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(text)
                .collect();
            let output = Command::new(&command)
                .args(&args)
                .current_dir(&scratch.home)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(0), "{name}: {}", stderr(&output));
            let printed = String::from_utf8(output.stdout).unwrap();
            let expected = format!("{}\n{printed_args}", below(host, at));
            assert_eq!(printed, expected, "{name}");
        }
    }
}

// spec(MCP under Codex): A server with any other `${VAR}` produces a build warning that names it, and gets the text as it is.
#[test]
fn a_variable_in_a_cwd_is_a_warning_on_codex() {
    let scratch = Scratch::new("mcp-cwd-variable");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nMCP ./servers\nENV NOTES_DIR dir\n",
    );
    let manifest = NOTES_PLUGINS_MCP.replace("${NOTES_ROOT}", "notes").replace(
        "\"type\": \"stdio\",",
        "\"type\": \"stdio\",\n      \"cwd\": \"./${NOTES_DIR}\",",
    );
    mcp_source(&dir.join("servers"), "mcp.json", &manifest);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: warning: "), "{message}");
    assert!(message.contains("`notes`"), "{message}");
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no MCP file");
    let cwd = format!("cwd = \"{}/${{NOTES_DIR}}\"\n", mcp_dir("./servers"));
    assert!(file.contains(&cwd), "{file}");
}

/// The plugin data directory of the `MCP` source `./servers`, from
/// `printf ./servers | sha256sum`.
const SERVERS_DATA: &str = "/home/agent/.local/share/ap/mcp/447c1124d0c85856";

/// The plugin data directory of the `MCP` source `./more`, from
/// `printf ./more | sha256sum`.
const MORE_DATA: &str = "/home/agent/.local/share/ap/mcp/532dc8860f38835d";

/// An Agent Plugins `mcp.json` whose server `notes` names its plugin data
/// directory in its `cwd`, an argument, and its `env`.
const DATA_MCP: &str = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "notes": {"type": "stdio", "command": "./server.sh",
      "args": ["--data", "${PLUGIN_DATA}/notes"], "env": {"NOTES_DIR": "${PLUGIN_DATA}"},
      "cwd": "${PLUGIN_DATA}/cache/../index/"}
  }
}"#;

/// An Agent Plugins `mcp.json` whose server `more` names its plugin data
/// directory nowhere.
pub(super) const MORE_MCP: &str = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {"more": {"type": "stdio", "command": "./server.sh"}}
}"#;

// spec(MCP): Each `MCP` line with a local source has a plugin data directory, as Agent Plugins 1.0 defines one, at `~/.local/share/ap/mcp/<id>`, where `<id>` is the first 16 hex digits of the SHA-256 of the source as written.
// spec(MCP): `ap build` makes the directory, empty, in the image, and the agent owns it.
// spec(MCP): `${PLUGIN_DATA}` in a stdio server's `args`, `env`, or `cwd` names that directory on every harness, and the adapter sets `PLUGIN_DATA` to it in the server's environment.
// spec(MCP): `ap build` makes a `cwd` in it too.
// spec(MCP under OpenCode): Under OpenCode, `${CLAUDE_PLUGIN_ROOT}`, `${PLUGIN_ROOT}`, `${PLUGIN_DATA}`, and a relative `cwd` name the directories that [MCP](#mcp) says, because `ap` writes each directory's path in the guest in their place.
#[test]
fn an_mcp_server_gets_a_plugin_data_directory() {
    for harness in [
        "claude",
        "codex:0.171.0",
        "antigravity:1.5.30",
        "opencode:2.5.1",
    ] {
        let scratch = Scratch::new(&format!("mcp-data-{}", &harness[..5]));
        // `./servers` is on the second line it can take, and `./more` on
        // the first.
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nMCP ./more\nMCP ./servers\n"),
        );
        mcp_source(&dir.join("servers"), "mcp.json", DATA_MCP);
        mcp_source(&dir.join("more"), "mcp.json", MORE_MCP);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        // Codex gets no `${VAR}` to warn about.
        assert_eq!(stderr(&output), "", "{harness}");

        // Each directory is empty, but for the `cwd` that `notes` starts in,
        // which has no `..` in it.
        let image = layer_image(&scratch, "notes", "harness configuration");
        let (found, owners) = common::erofs::read_image(&image);
        let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
        let index = format!("{SERVERS_DATA}/index");
        for (data, made) in [(SERVERS_DATA, vec![&index]), (MORE_DATA, vec![])] {
            let inside: Vec<&String> = (found.keys())
                .filter(|path| path.starts_with(&format!("{data}/")))
                .collect();
            assert_eq!(inside, made, "{harness}");
            for path in std::iter::once(data).chain(made.iter().map(|path| path.as_str())) {
                assert_eq!(found[path], common::erofs::Entry::Dir(0o755), "{path}");
                assert_eq!(owners[path], agent, "{path}");
            }
        }

        let notes = format!("{SERVERS_DATA}/notes");
        if harness == "claude" {
            let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
            let parsed = extensions::json::parse(&file).expect("not JSON");
            let server = |name: &str| {
                (parsed.get("mcpServers").and_then(|all| all.get(name)))
                    .unwrap_or_else(|| panic!("{name}: {file}"))
                    .clone()
            };
            let text = |value: &extensions::json::Value| value.as_str().unwrap().to_string();
            let (more, served) = (server("more"), server("notes"));
            assert_eq!(
                text(more.get("command").unwrap()),
                format!("{}/server.sh", mcp_dir("./more"))
            );
            assert!(more.get("args").is_none(), "{file}");
            let env = more.get("env").unwrap().as_object().unwrap();
            assert_eq!(env.len(), 2, "{file}");
            for (key, value) in [
                ("PLUGIN_DATA", MORE_DATA),
                ("PLUGIN_ROOT", mcp_dir("./more").as_str()),
            ] {
                assert_eq!(text(more.get("env").unwrap().get(key).unwrap()), value);
            }

            assert_eq!(text(served.get("command").unwrap()), "/bin/sh", "{file}");
            let args: Vec<String> = (served.get("args").unwrap().as_array().unwrap().iter())
                .map(text)
                .collect();
            let command = format!("{}/server.sh", mcp_dir("./servers"));
            assert_eq!(args[3..], [&index, &command, "--data", &notes], "{file}");
            let env = served.get("env").unwrap();
            for key in ["NOTES_DIR", "PLUGIN_DATA"] {
                assert_eq!(text(env.get(key).unwrap()), SERVERS_DATA, "{key}: {file}");
            }
            continue;
        }
        if harness.starts_with("antigravity") {
            let file = configured(&scratch, "notes", ANTIGRAVITY_MCP).expect("no MCP file");
            let parsed = extensions::json::parse(&file).expect("not JSON");
            let server = |name: &str| {
                (parsed.get("mcpServers").and_then(|all| all.get(name)))
                    .unwrap_or_else(|| panic!("{name}: {file}"))
                    .clone()
            };
            let text = |value: &extensions::json::Value| value.as_str().unwrap().to_string();
            let (more, served) = (server("more"), server("notes"));
            assert_eq!(
                text(more.get("command").unwrap()),
                format!("{}/server.sh", mcp_dir("./more"))
            );
            assert!(more.get("args").is_none(), "{file}");
            assert_eq!(
                text(more.get("env").unwrap().get("PLUGIN_DATA").unwrap()),
                MORE_DATA
            );
            assert_eq!(
                text(served.get("command").unwrap()),
                format!("{}/server.sh", mcp_dir("./servers"))
            );
            let args: Vec<String> = (served.get("args").unwrap().as_array().unwrap().iter())
                .map(text)
                .collect();
            assert_eq!(args, ["--data", &notes], "{file}");
            assert_eq!(text(served.get("cwd").unwrap()), index, "{file}");
            let env = served.get("env").unwrap();
            for key in ["NOTES_DIR", "PLUGIN_DATA"] {
                assert_eq!(text(env.get(key).unwrap()), SERVERS_DATA, "{key}: {file}");
            }
            continue;
        }
        if harness.starts_with("opencode") {
            let file = configured(&scratch, "notes", OPENCODE_MCP).expect("no MCP file");
            let member = |name: &str, key: &str| {
                let server = json_server(&file, &["mcp", "servers"], name);
                let value = server.get(key).unwrap_or_else(|| panic!("{key}: {file}"));
                extensions::json::text(value, extensions::json::Layout::Spaced)
            };
            let more = format!("[\"{}/server.sh\"]", mcp_dir("./more"));
            assert_eq!(member("more", "command"), more);
            let more = format!(
                "{{\"PLUGIN_DATA\": \"{MORE_DATA}\", \"PLUGIN_ROOT\": \"{}\"}}",
                mcp_dir("./more")
            );
            assert_eq!(member("more", "environment"), more);
            let command = format!(
                "[\"{}/server.sh\", \"--data\", \"{notes}\"]",
                mcp_dir("./servers")
            );
            assert_eq!(member("notes", "command"), command);
            assert_eq!(member("notes", "cwd"), format!("\"{index}\""));
            let env = format!(
                "{{\"NOTES_DIR\": \"{SERVERS_DATA}\", \"PLUGIN_DATA\": \"{SERVERS_DATA}\", \
                 \"PLUGIN_ROOT\": \"{}\"}}",
                mcp_dir("./servers")
            );
            assert_eq!(member("notes", "environment"), env);
            continue;
        }
        let file = configured(&scratch, "notes", CODEX_MCP).expect("no MCP file");
        let table = |name: &str| {
            let table = format!("[mcp_servers.\"{name}\"]\n");
            let start = file.find(&table).unwrap_or_else(|| panic!("{file}"));
            let rest = &file[start + table.len()..];
            rest[..rest.find("\n[").unwrap_or(rest.len())].to_string()
        };
        let more = format!(
            "command = \"{0}/server.sh\"\n\
             env = {{ \"PLUGIN_DATA\" = \"{MORE_DATA}\", \"PLUGIN_ROOT\" = \"{0}\" }}\n",
            mcp_dir("./more")
        );
        assert_eq!(table("more"), more, "{file}");
        let notes = [
            format!("args = [\"--data\", \"{notes}\"]\n"),
            format!("cwd = \"{index}\"\n"),
            format!(
                "env = {{ \"NOTES_DIR\" = \"{SERVERS_DATA}\", \"PLUGIN_DATA\" = \"{SERVERS_DATA}\", \
                 \"PLUGIN_ROOT\" = \"{}\" }}\n",
                mcp_dir("./servers")
            ),
        ];
        let served = table("notes");
        for line in notes {
            assert!(served.contains(&line), "{line}: {file}");
        }
    }
}

/// A `.mcp.json` whose server names its plugin data directory in its
/// `command`, an argument, and its `env`, as Claude Code lets a plugin's.
const CLAUDE_VARIABLES_MCP: &str = r#"{"mcpServers": {
  "claude": {"command": "${CLAUDE_PLUGIN_DATA}/bin/serve",
    "args": ["--data=${CLAUDE_PLUGIN_DATA}/notes"],
    "env": {"NOTES_DIR": "${CLAUDE_PLUGIN_DATA}"}}
}}"#;

/// An Agent Plugins `mcp.json` whose server names its plugin root in an
/// argument and its `env`.
const ROOT_MCP: &str = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "agent": {"type": "stdio", "command": "./server.sh",
      "args": ["--config=${PLUGIN_ROOT}/config.json"], "env": {"SOURCE": "${PLUGIN_ROOT}"}}
  }
}"#;

// spec(MCP): `${PLUGIN_ROOT}` in a stdio server's `args` or `env` names the source's directory on every harness, and the adapter sets `PLUGIN_ROOT` to that directory in the server's environment.
// spec(MCP): `${CLAUDE_PLUGIN_DATA}` in a stdio server's `command`, `args`, or `env` names the plugin data directory on every harness, as it names a plugin's data directory in Claude Code.
#[test]
fn an_mcp_server_gets_every_plugin_variable_its_format_defines() {
    for (harness, path) in [
        ("claude", CLAUDE_MCP),
        ("codex:0.171.0", CODEX_MCP),
        ("antigravity:1.5.30", ANTIGRAVITY_MCP),
        ("opencode:2.5.1", OPENCODE_MCP),
    ] {
        let scratch = Scratch::new(&format!("mcp-variables-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nMCP ./servers\nMCP ./more\n"),
        );
        mcp_source(&dir.join("servers"), ".mcp.json", CLAUDE_VARIABLES_MCP);
        mcp_source(&dir.join("more"), "mcp.json", ROOT_MCP);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        // No harness gets a `${VAR}` to warn about.
        assert_eq!(stderr(&output), "", "{harness}");

        let file = configured(&scratch, "notes", path).expect("no MCP file");
        assert!(!file.contains("${"), "{harness}: {file}");
        let (servers, more) = (mcp_dir("./servers"), mcp_dir("./more"));
        for value in [
            format!("\"{SERVERS_DATA}/bin/serve\""),
            format!("\"--data={SERVERS_DATA}/notes\""),
            format!("\"--config={more}/config.json\""),
        ] {
            assert!(file.contains(&value), "{harness}: {value}: {file}");
        }
        // Codex's file is TOML, and the others are JSON.
        let equals = if path == CODEX_MCP { " = " } else { ": " };
        for (key, value) in [
            ("NOTES_DIR", SERVERS_DATA),
            ("SOURCE", more.as_str()),
            ("PLUGIN_ROOT", servers.as_str()),
            ("PLUGIN_ROOT", more.as_str()),
        ] {
            let entry = format!("\"{key}\"{equals}\"{value}\"");
            assert!(file.contains(&entry), "{harness}: {entry}: {file}");
        }
    }
}

// spec(MCP under Codex): A server with any other `${VAR}` produces a build warning that names it, and gets the text as it is.
// spec(MCP under Codex): `ap build --strict` makes that an error.
#[test]
fn a_variable_codex_wont_expand_is_a_warning() {
    let scratch = Scratch::new("mcp-variable-codex");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nMCP ./servers\nMCP plain https://mcp.example.com/mcp\nNETWORK +\nENV NOTES_ROOT /notes\n",
    );
    mcp_source(&dir.join("servers"), "mcp.json", NOTES_PLUGINS_MCP);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: warning: "), "{message}");
    assert!(message.contains("`notes`"), "{message}");
    let file = configured(&scratch, "notes", CODEX_MCP).expect("no MCP file");
    assert!(file.contains("\"${NOTES_ROOT}\""), "{file}");

    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("Agentfile:3: "),
        "{}",
        stderr(&output)
    );

    // Claude Code expands it.
    scratch.write_agentfile(
        &dir,
        "AGENT claude\nOS minimal\nMCP ./servers\nENV NOTES_ROOT /notes\n",
    );
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

// spec(MCP under OpenCode): Under OpenCode, the adapter expands each `${VAR}` and `${VAR:-default}` in its file at every run's start, as [MCP under Antigravity](#mcp-under-antigravity) says.
#[test]
fn a_variable_stays_in_an_opencode_image_for_each_run_to_expand() {
    let scratch = Scratch::new("mcp-default-opencode");
    let dir = scratch.project(
        "notes",
        "AGENT opencode:2.5.1\nOS minimal\nENV NOTES_ROOT /notes\nMCP ./servers\n",
    );
    for variable in ["${NOTES_ROOT}", "${NOTES_ROOT:-/srv}"] {
        let manifest = NOTES_PLUGINS_MCP.replace("${NOTES_ROOT}", variable);
        mcp_source(&dir.join("servers"), "mcp.json", &manifest);
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let file = configured(&scratch, "notes", OPENCODE_MCP).expect("no MCP file");
        assert!(file.contains(&format!("\"{variable}\"")), "{file}");
    }
}

// spec(SKILL under OpenCode): Under OpenCode, the harness's skills directory is `~/.config/opencode/skills`.
#[test]
fn an_opencode_agent_gets_its_skill_and_aps_own_server() {
    let scratch = Scratch::new("opencode-extensions");
    let dir = scratch.project(
        "notes",
        "AGENT opencode:2.5.1\nOS minimal\nSKILL ./lint\nPOLICY +reviewer\n",
    );
    fs::create_dir_all(dir.join("lint")).unwrap();
    let skill = "---\nname: lint\ndescription: Lints the code.\n---\n\nRun the linter.\n";
    fs::write(dir.join("lint/SKILL.md"), skill).unwrap();
    let out = scratch.build(&dir, &[]);
    let built = ("built".to_string(), "SKILL ./lint".to_string());
    assert!(layer_lines(&out).contains(&built), "{out}");
    let image = layer_image(&scratch, "notes", "SKILL ./lint");
    let found = under(&image, "/home/agent/.config/opencode/skills/");
    assert!(found.contains_key("lint/SKILL.md"), "{found:?}");
    let file = configured(&scratch, "notes", OPENCODE_MCP).expect("no MCP file");
    let own = json_server(&file, &["mcp", "servers"], "ap");
    let url = own.get("url").and_then(extensions::json::Value::as_str);
    assert_eq!(url, Some("http://127.0.0.1:999/mcp"), "{file}");
}

// spec(MCP): The first form registers the servers declared in the source's `.mcp.json` or `mcp.json`.
// spec(MCP): `ap build` captures the source's directory.
// spec(Sources): `ap build` does not fetch a remote source's submodules, so what it installs has none of their files.
// spec(Sources): Every ref resolves to a commit at build time and is recorded in the lockfile.
// spec(Build): Builds reuse locked resolutions; `ap update` resolves them again and rebuilds the agent.
#[test]
fn a_remote_mcp_source_registers_its_servers_at_the_locked_commit() {
    let scratch = Scratch::new("mcp-remote");
    let mut remote = plugin_remote(&scratch, "served/notes", |work| {
        mcp_source(work, ".mcp.json", NOTES_MCP);
    });
    let url = remote.url.clone();
    add_submodule(&mut remote, "shared");
    let label = format!("MCP {url}");
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    let locked = |commit: &str| [format!("SOURCE {url} HEAD refs/heads/main {commit}")];
    assert_eq!(source_lines(&dir), locked(remote.head()));
    let at = mcp_dir(&remote_mcp(&url, "", "HEAD"));
    let captured = || {
        let image = layer_image(&scratch, "notes", &label);
        under(&image, &format!("{at}/"))
    };
    let found = captured();
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    let expected = [
        ".gitmodules",
        ".mcp.json",
        "README.md",
        "server.sh",
        "shared",
    ];
    assert_eq!(paths, expected);
    assert_eq!(found["shared"], common::erofs::Entry::Dir(0o755));
    assert_eq!(
        found["server.sh"],
        common::erofs::Entry::File(0o755, b"#!/bin/sh\nexec cat\n".to_vec())
    );
    let command = format!("\"command\": \"{at}/server.sh\"");
    let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
    assert!(file.contains(&command), "{file}");

    // A second build fetches nothing, though the remote moved.
    let locked_at = remote.head().to_string();
    let before = snapshot(&scratch.store());
    let moved = remote.advance("three\n");
    rebuild_hits(&scratch, &dir, &remote.server);
    assert_eq!(snapshot(&scratch.store()), before);
    assert_eq!(source_lines(&dir), locked(&locked_at));

    // With an empty download cache, a build fetches the locked commit.
    let git = scratch.home.join(".cache/ap/git");
    fs::remove_dir_all(&git).unwrap();
    scratch.build(&dir, &[]);
    assert!(git.join(&locked_at).is_dir());
    assert_eq!(source_lines(&dir), locked(&locked_at));

    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(source_lines(&dir), locked(&moved));
    assert_eq!(file_text(&captured(), "README.md"), "three\n");
    // The new commit's servers have the same configuration, and so the same
    // plugin data directory.
    assert_eq!(configured(&scratch, "notes", CLAUDE_MCP), Some(file));
}

/// The plugin data directory of the `MCP` source
/// `https://github.com/served/many/tree/<ref>/external/notes`, from
/// `printf https://github.com/served/many/external/notes | sha256sum`.
const REMOTE_DATA: &str = "/home/agent/.local/share/ap/mcp/d9f830deb0e0cb4b";

// spec(MCP): The first form registers the servers declared in the source's `.mcp.json` or `mcp.json`.
// spec(Sources): A subdirectory that a remote source's commit doesn't have is an error that names it.
// spec(MCP): Each `MCP` line with a remote source has one too, where `<id>` comes in the same way from the URL of the source's repository, followed by `/` and the subdirectory if it names one.
// spec(MCP): For a shorthand, that URL is `https://github.com/<owner>/<repo>`.
// spec(MCP): `<id>` leaves out the ref, so moving to another commit, tag, or branch keeps the directory.
// spec(Sources): | Shorthand | `anthropics/skills/skills/algorithmic-art@main` | A GitHub repository (`owner/repo`), with an optional subdirectory and an optional `@ref` |
#[test]
fn a_remote_mcp_source_with_a_subdirectory_and_a_ref_captures_only_its_files() {
    let scratch = Scratch::new("mcp-remote-subdirectory");
    let mut remote = plugin_remote(&scratch, "served/many", |work| {
        mcp_source(&work.join("external/notes"), ".mcp.json", NOTES_MCP);
        mcp_source(&work.join("external/more"), "mcp.json", MORE_MCP);
    });
    // The tag names the first commit, and the branch moves past it.
    let first = remote.commits[0].clone();
    common::repo::run(&remote.bare, &["tag", "v1", &first]);
    let script = "#!/bin/sh\nexec tee\n";
    fs::write(remote.work.join("external/notes/server.sh"), script).unwrap();
    common::repo::run(&remote.work, &["add", "."]);
    let main = remote.advance("three\n");
    let via = PathBuf::from(common::git_server::Proxy::start(remote.server.port).url());
    let build = |dir: &Path| scratch.ap_with(dir, &["build"], &[("https_proxy", &via)]);
    let github = "https://github.com/served/many";

    let dir = scratch.project("notes", "");
    for (line, reference, locked, script) in [
        (
            "MCP served/many/external/notes@v1",
            "v1",
            format!("SOURCE {github} v1 refs/tags/v1 {first}"),
            "#!/bin/sh\nexec cat\n",
        ),
        (
            "MCP https://github.com/served/many/tree/main/external/notes",
            "main",
            format!("SOURCE {github} main refs/heads/main {main}"),
            script,
        ),
    ] {
        scratch.write_agentfile(&dir, &with_repo(&format!("{line}\n")));
        let output = build(&dir);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(source_lines(&dir).contains(&locked), "{locked}");
        let at = mcp_dir(&remote_mcp(github, "external/notes", reference));
        let found = under(&layer_image(&scratch, "notes", line), &format!("{at}/"));
        let paths: Vec<&str> = found.keys().map(String::as_str).collect();
        assert_eq!(paths, [".mcp.json", "server.sh"]);
        assert_eq!(file_text(&found, "server.sh"), script);
        // Both forms, at either ref, have one plugin data directory.
        let image = layer_image(&scratch, "notes", "harness configuration");
        let (made, _) = common::erofs::read_image(&image);
        assert_eq!(made[REMOTE_DATA], common::erofs::Entry::Dir(0o755));
        let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
        let data = format!("\"PLUGIN_DATA\": \"{REMOTE_DATA}\"");
        assert!(file.contains(&data), "{file}");
    }

    scratch.write_agentfile(&dir, &with_repo("MCP served/many/external/gone@main\n"));
    let output = build(&dir);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!("Agentfile:3: {github}: {main} has no directory `external/gone`\n")
    );
}

/// The same directory from a local and a remote source is the same layer,
/// byte for byte, under every harness, and configures its servers the same
/// way, but for the names of the directories of its files and plugin data.
// spec(MCP): A source with both files is read from `.mcp.json` for `claude`, and from `mcp.json`, Agent Plugins 1.0's file, for any other harness.
// spec(MCP): A stdio server's `command` with a `/` that starts with neither `/` nor `$` names a file in it, and a bare name is looked up on `PATH`, as the harness does.
// spec(MCP): `${CLAUDE_PLUGIN_ROOT}` in a stdio server's `command`, `args`, or `env` names the source's directory on every harness, as it names a plugin's directory in Claude Code.
// spec(MCP): An argument that is a relative path to a file in the source's directory names that file, as in `"args": ["./dist/index.js"]`.
// spec(MCP): A stdio server's relative `cwd`, or one that starts with `${PLUGIN_ROOT}`, names a directory in the source's directory, and the server starts there on every harness.
// spec(MCP): `${PLUGIN_DATA}` in a stdio server's `args`, `env`, or `cwd` names that directory on every harness, and the adapter sets `PLUGIN_DATA` to it in the server's environment.
#[test]
fn a_remote_mcp_source_is_read_as_a_local_one_is() {
    let scratch = Scratch::new("mcp-remote-as-local");
    let sources = ["files", "cwd", "data"];
    let fill = |work: &Path| {
        let files = work.join("files");
        mcp_source(&files, ".mcp.json", FILES_MCP);
        fs::create_dir_all(files.join("dist")).unwrap();
        fs::write(files.join("dist/index.js"), "").unwrap();
        fs::write(files.join("config.json"), "{}").unwrap();
        symlink("dist/index.js", files.join("link.js")).unwrap();
        // One with both files, whose servers differ.
        let cwd = work.join("cwd");
        mcp_source(&cwd, "mcp.json", CWD_MCP);
        mcp_source(
            &cwd,
            ".mcp.json",
            &NOTES_MCP.replace("\"notes\"", "\"own\""),
        );
        fs::create_dir_all(cwd.join("data")).unwrap();
        fs::write(cwd.join("data/kept"), "").unwrap();
        mcp_source(&work.join("data"), "mcp.json", DATA_MCP);
        plain_modes(work);
    };
    let remote = plugin_remote(&scratch, "served/three", fill);
    let via = PathBuf::from(common::git_server::Proxy::start(remote.server.port).url());
    // The name of a directory for a source, by its `<id>`.
    let id = |source: String| store::sha256(source.as_bytes())[..16].to_string();
    for agent in [
        "claude:2.1.3",
        "codex:0.171.0",
        "antigravity:1.5.30",
        "opencode:2.5.1",
    ] {
        let name = agent.split(':').next().unwrap();
        let mut built = Vec::new();
        for (kind, at) in [("local", "./"), ("remote", "served/three/")] {
            let name = format!("{name}-{kind}");
            let lines: Vec<String> = (sources.iter())
                .map(|source| format!("MCP {at}{source}"))
                .collect();
            let agentfile = format!("AGENT {agent}\nOS minimal\n{}\n", lines.join("\n"));
            let dir = scratch.project(&name, &agentfile);
            fill(&dir);
            let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
            assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
            // A remote source's directory for its files is named with its
            // ref, and its data directory without it.
            let renamed = |text: &str| {
                sources.iter().fold(text.to_string(), |text, source| {
                    let github = "https://github.com/served/three";
                    let local = id(format!("./{source}"));
                    text.replace(&id(remote_mcp(github, source, "HEAD")), &local)
                        .replace(&id(format!("{github}/{source}")), &local)
                })
            };
            let layers: Vec<_> = (lines.iter())
                .map(|line| {
                    let image = layer_image(&scratch, &name, line);
                    let (found, owners) = common::erofs::read_image(&image);
                    let found = found
                        .into_iter()
                        .map(|(path, entry)| (renamed(&path), entry));
                    let owners = owners.into_iter().map(|(path, id)| (renamed(&path), id));
                    (BTreeMap::from_iter(found), BTreeMap::from_iter(owners))
                })
                .collect();
            let image = layer_image(&scratch, &name, "harness configuration");
            let (found, owners) = common::erofs::read_image(&image);
            let found: BTreeMap<String, String> = (found.iter())
                .map(|(path, entry)| {
                    let entry = match entry {
                        common::erofs::Entry::File(mode, data) => {
                            format!("{mode:o} {}", renamed(std::str::from_utf8(data).unwrap()))
                        }
                        entry => format!("{entry:?}"),
                    };
                    (renamed(path), entry)
                })
                .collect();
            let owners: BTreeMap<String, _> = (owners.iter())
                .map(|(path, owner)| (renamed(path), *owner))
                .collect();
            built.push((layers, found, owners, stderr(&output)));
        }
        assert_eq!(built[0], built[1], "{agent}");
        let written: String = built[1].1.values().cloned().collect();
        for (source, file) in [
            ("files", "dist/index.js"),
            ("cwd", ""),
            ("data", "server.sh"),
        ] {
            let at = below(&mcp_dir(&format!("./{source}")), file);
            assert!(written.contains(&at), "{agent}: {at}: {written}");
        }
    }
}

// spec(MCP): A relative `command` that leaves the directory, such as `../tools/server`, fails the build, and the error names the server.
// spec(PLUGIN): The same holds for a server that breaks the format of the file that an [`MCP`](#mcp) source is read from.
#[test]
fn a_remote_mcp_source_that_breaks_a_rule_fails_and_the_error_names_it() {
    let scratch = Scratch::new("mcp-remote-bad");
    let remote = plugin_remote(&scratch, "served/bad", |work| {
        fs::create_dir_all(work.join("empty")).unwrap();
        fs::write(work.join("empty/README"), "").unwrap();
        let broken = r#"{"mcpServers": {"bad": {"command": 7}}}"#;
        mcp_source(&work.join("broken"), ".mcp.json", broken);
        let up = r#"{"mcpServers": {"up": {"command": "../tools/server"}}}"#;
        mcp_source(&work.join("up"), ".mcp.json", up);
        mcp_source(&work.join("link"), "servers.json", NOTES_MCP);
        symlink("servers.json", work.join("link/.mcp.json")).unwrap();
    });
    let via = PathBuf::from(common::git_server::Proxy::start(remote.server.port).url());
    let lines = ["empty", "broken", "up", "link"].map(|name| format!("MCP served/bad/{name}\n"));
    let dir = scratch.project("notes", &with_repo(&lines.concat()));
    let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
    assert_eq!(output.status.code(), Some(1));
    let url = "https://github.com/served/bad";
    let expected = [
        format!(
            "{url}: {}: the source has no `.mcp.json` and no `mcp.json`",
            remote.head()
        ),
        format!("{url}: broken/.mcp.json: the server `bad`: `command` must be text"),
        format!(
            "the MCP server `up` in `{url}/up` runs `../tools/server`, which is outside the source"
        ),
        format!("{url}: couldn't read link/.mcp.json: it is a symlink"),
    ];
    let expected: String = (expected.iter().zip(3..))
        .map(|(why, line)| format!("Agentfile:{line}: {why}\n"))
        .collect();
    assert_eq!(stderr(&output), expected);
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(Grants): | Your git credentials, for sources that need them | `REPO`, `PLUGIN`, `SKILL`, `MCP` |
// spec(Sources): The lockfile records it, so a later build asks before it fetches.
#[test]
fn a_private_remote_mcp_source_uses_your_credentials_once_you_approve_them() {
    let scratch = Scratch::new("mcp-remote-private");
    let access = Access::Password(SIGNED_IN);
    let remote = Remote::serve_at(&scratch, "served/hidden", access, |work| {
        mcp_source(work, ".mcp.json", NOTES_MCP);
        common::repo::run(work, &["add", "."]);
    });
    let marker = credential_helper(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("MCP {url}\n")));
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
    let head = remote.head();
    let locked = [format!(
        "SOURCE {url} HEAD refs/heads/main {head} credentials"
    )];
    assert_eq!(source_lines(&dir), locked);
    let file = configured(&scratch, "notes", CLAUDE_MCP).expect("no MCP file");
    assert!(file.contains("\"notes\""), "{file}");
    fs::remove_file(&marker).unwrap();
    rebuild_hits(&scratch, &dir, &remote.server);
}

// spec(MCP): A `${VAR}` without a default, in a server's configuration, gets a build warning that names the server and the variable, unless an `ENV` key, a `SECRET`, or a `SEAL` names it, or [Guest environment](#guest-environment) lists it for this agent.
// spec(MCP): The plugin variables `CLAUDE_PLUGIN_ROOT`, `CLAUDE_PLUGIN_DATA`, `PLUGIN_ROOT`, and `PLUGIN_DATA` get no such warning.
// spec(MCP): A server that needs a header is declared in a `.mcp.json` instead (the first form), where `${VAR}` can name a `SECRET`.
#[test]
fn unbound_mcp_variables_warn_unless_bound_or_in_guest_env() {
    let scratch = Scratch::new("mcp-unbound-vars");
    common::seed_os_layers(&scratch.store());

    // 1. Breaking tree: unbound `${VAR}` in stdio (`command`, `args`, `env`, `cwd`),
    // remote (`url`, `headers`), inline remote `MCP`, and `PLUGIN` servers; plus
    // desktop-only variables (`WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, `DISPLAY`) in
    // `OS minimal` and `OS standard`.
    for tier in ["minimal", "standard"] {
        let dir = scratch.project(
            &format!("breaking-{tier}"),
            &format!(
                "AGENT claude\nOS {tier}\nNETWORK +\n\
                 MCP inline https://${{INLINE_HOST}}/mcp\n\
                 MCP ./servers\n\
                 PLUGIN ./tools\n"
            ),
        );
        mcp_source(
            &dir.join("servers"),
            ".mcp.json",
            r#"{"mcpServers": {
              "local": {
                "command": "${BIN_DIR}/srv",
                "args": ["--root", "${UNSET_ARG}", "${UNSET_ARG}"],
                "env": {
                  "TOKEN": "${UNSET_ENV}",
                  "DISP": "${DISPLAY}",
                  "WAY": "${WAYLAND_DISPLAY}",
                  "XDG": "${XDG_RUNTIME_DIR}"
                }
              },
              "remote": {
                "type": "http",
                "url": "https://${REMOTE_HOST}/mcp",
                "headers": {"X-Key": "Bearer ${REMOTE_KEY}"}
              }
            }}"#,
        );
        plugin_with_servers(
            &dir.join("tools"),
            r#"{"plug_stdio": {
                "command": "server",
                "args": ["--cfg", "${PLUG_ARG}"],
                "env": {"K": "${PLUG_ENV}"}
            },
            "plug_http": {
                "type": "http",
                "url": "https://plug.example.com/mcp",
                "headers": {"Authorization": "Bearer ${PLUG_TOKEN}"}
            }}"#,
        );

        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{tier}: {}", stderr(&output));
        let warnings = stderr(&output);
        let lines: Vec<&str> = warnings.lines().collect();
        let expected = [
            (4, "inline", "INLINE_HOST"),
            (5, "local", "BIN_DIR"),
            (5, "local", "UNSET_ARG"),
            (5, "local", "DISPLAY"),
            (5, "local", "WAYLAND_DISPLAY"),
            (5, "local", "XDG_RUNTIME_DIR"),
            (5, "local", "UNSET_ENV"),
            (5, "remote", "REMOTE_HOST"),
            (5, "remote", "REMOTE_KEY"),
            (6, "plug_stdio", "PLUG_ARG"),
            (6, "plug_stdio", "PLUG_ENV"),
            (6, "plug_http", "PLUG_TOKEN"),
        ];
        assert_eq!(lines.len(), expected.len(), "{tier}:\n{warnings}");
        for (line, server, var) in expected {
            assert!(
                lines.iter().any(|got| {
                    got.starts_with(&format!("Agentfile:{line}: warning: "))
                        && got.contains(&format!("`{server}`"))
                        && got.contains(var)
                }),
                "{tier}: missing warning for line {line} server `{server}` var `{var}` in:\n{warnings}"
            );
        }

        let strict = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(strict.status.code(), Some(1), "{tier}: {}", stderr(&strict));
        assert!(
            stderr(&strict).contains("Agentfile:4: "),
            "{tier}: {}",
            stderr(&strict)
        );
    }

    // 2. Clean tree: `ENV`, hidden/visible `SECRET`, every-run guest environment
    // variables, desktop-only variables in `OS desktop`, plugin variables, and
    // `${VAR:-default}` / `${VAR:-}` references produce zero warnings.
    let dir = scratch.project(
        "clean-desktop",
        "AGENT claude\nOS desktop\nNETWORK +\n\
         ENV CUSTOM_ENV ok\n\
         SECRET API_KEY @api.example.com\n\
         SECRET VIS_KEY visible\n\
         MCP inline https://${CUSTOM_ENV}/mcp\n\
         MCP ./servers\n\
         PLUGIN ./tools\n",
    );
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {
          "all_bound": {
            "command": "${CLAUDE_PLUGIN_ROOT}/server.sh",
            "args": [
              "${CLAUDE_PLUGIN_DATA}/state",
              "${PLUGIN_ROOT}/a",
              "${PLUGIN_DATA}/b",
              "${UNSET_WITH_DEFAULT:-fallback}",
              "${UNSET_EMPTY_DEFAULT:-}",
              "${HOME}", "${USER}", "${LOGNAME}", "${PATH}", "${BROWSER}",
              "${NODE_EXTRA_CA_CERTS}", "${SSL_CERT_FILE}",
              "${REQUESTS_CA_BUNDLE}", "${CURL_CA_BUNDLE}", "${GIT_SSL_CAINFO}",
              "${WAYLAND_DISPLAY}", "${XDG_RUNTIME_DIR}", "${DISPLAY}",
              "${CUSTOM_ENV}", "${VIS_KEY}"
            ],
            "env": {"DATA": "${PLUGIN_DATA}"}
          },
          "remote_ok": {
            "type": "http",
            "url": "https://api.example.com/mcp",
            "headers": {
              "Authorization": "Bearer ${API_KEY}",
              "X-Opt": "${OPT_HDR:-none}"
            }
          }
        }}"#,
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"plug_ok": {
            "command": "${CLAUDE_PLUGIN_ROOT}/run.sh",
            "args": ["${CLAUDE_PLUGIN_DATA}", "${PLUGIN_ROOT}", "${PLUGIN_DATA}", "${CUSTOM_ENV}", "${FALLBACK:-x}"],
            "env": {"DISP": "${DISPLAY}", "HOME_DIR": "${HOME}"}
        }}"#,
    );
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(0), "{}", stderr(&strict));
    assert_eq!(stderr(&strict), "");
    // The harness puts the secret's placeholder in the header.
    let file = configured(&scratch, "clean-desktop", CLAUDE_MCP).expect("no MCP file");
    assert!(file.contains("Bearer ${API_KEY}"), "{file}");

    // 3. Harness-specific variables from `SPEC.md#guest-environment` -> Harnesses:
    // `ANTHROPIC_API_KEY` with `AUTH key`, `CLAUDE_CONFIG_DIR` with `AUTH login`,
    // `CLAUDE_CODE_SANDBOXED`, `DISABLE_AUTOUPDATER` get no warning; without
    // `AUTH key` / `AUTH login`, `ANTHROPIC_API_KEY` / `CLAUDE_CONFIG_DIR` warn.
    // `CLAUDE_CODE_MCP_STARTUP_WAIT_MS` warns too, because a server from `MCP`
    // has the adapter leave it out.
    let claude_key = scratch.project(
        "claude-key",
        "AGENT claude\nOS minimal\nAUTH key\nMCP ./servers\n",
    );
    mcp_source(
        &claude_key.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {"srv": {
          "command": "server",
          "args": ["${ANTHROPIC_API_KEY}", "${CLAUDE_CODE_SANDBOXED}", "${DISABLE_AUTOUPDATER}"]
        }}}"#,
    );
    let strict = scratch.ap(&claude_key, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(0), "{}", stderr(&strict));
    assert_eq!(stderr(&strict), "");

    let claude_no_key =
        scratch.project("claude-no-key", "AGENT claude\nOS minimal\nMCP ./servers\n");
    mcp_source(
        &claude_no_key.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {"srv": {
          "command": "server",
          "args": ["${ANTHROPIC_API_KEY}", "${CLAUDE_CONFIG_DIR}", "${CLAUDE_CODE_MCP_STARTUP_WAIT_MS}"]
        }}}"#,
    );
    let output = scratch.ap(&claude_no_key, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    for name in [
        "ANTHROPIC_API_KEY",
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CODE_MCP_STARTUP_WAIT_MS",
    ] {
        assert!(warnings.contains(name), "no {name} in {warnings}");
    }
}

// spec(PLUGIN): A skill, a command, or a subagent that the harness doesn't take gets no other build warning, and neither does an MCP server that it doesn't register.
// spec(MCP): A `${VAR}` without a default, in a server's configuration, gets a build warning that names the server and the variable, unless an `ENV` key, a `SECRET`, or a `SEAL` names it, or [Guest environment](#guest-environment) lists it for this agent.
#[test]
fn unregistered_mcp_server_gets_no_unbound_variable_warning_and_codex_keeps_both() {
    let scratch = Scratch::new("mcp-unbound-codex");

    // 1. Unregistered transports (`sse`, `ws`) on Codex, Antigravity, and OpenCode
    // get no unbound-variable warning.
    for harness in ["codex:0.171.0", "antigravity:1.5.30", "opencode:2.5.1"] {
        let tag = harness.split(':').next().unwrap();
        let dir = scratch.project(
            &format!("unreg-{tag}"),
            &format!("AGENT {harness}\nOS minimal\nNETWORK +\nMCP ./servers\nPLUGIN ./tools\n"),
        );
        mcp_source(
            &dir.join("servers"),
            ".mcp.json",
            r#"{"mcpServers": {
              "events": {
                "type": "sse",
                "url": "https://${UNSET_SSE_HOST}/sse",
                "headers": {"Authorization": "Bearer ${UNSET_SSE_KEY}"}
              }
            }}"#,
        );
        plugin_with_servers(
            &dir.join("tools"),
            r#"{"stream": {
                "type": "ws",
                "url": "wss://${UNSET_WS_HOST}/ws",
                "headers": {"Authorization": "Bearer ${UNSET_WS_KEY}"}
            }}"#,
        );
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{harness}: {}",
            stderr(&output)
        );
        let warnings = stderr(&output);
        for var in [
            "UNSET_SSE_HOST",
            "UNSET_SSE_KEY",
            "UNSET_WS_HOST",
            "UNSET_WS_KEY",
        ] {
            assert!(
                !warnings.contains(var),
                "{harness}: unregistered server got unbound variable warning for {var}:\n{warnings}"
            );
        }
    }

    // 2. On Codex, a registered server with an unbound `${VAR}` gets BOTH
    // Codex's expansion warning and the unbound-variable warning.
    let dir = scratch.project(
        "codex-both",
        "AGENT codex:0.171.0\nOS minimal\nNETWORK +\nMCP ./servers\nPLUGIN ./tools\n",
    );
    mcp_source(
        &dir.join("servers"),
        "mcp.json",
        r#"{
          "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
          "mcpServers": {
            "notes": {
              "type": "stdio",
              "command": "server",
              "args": ["--root", "${UNSET_CODEX}"],
              "env": {"NOTES_TOKEN": "${UNSET_TOKEN}"}
            }
          }
        }"#,
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"plug_srv": {
            "command": "server",
            "args": ["--dir", "${UNSET_PLUG}"]
        },
        "dropped_abs": {
            "command": "/usr/bin/serve",
            "args": ["--key", "${UNSET_DROPPED_ABS}"]
        },
        "dropped_var": {
            "command": "${BIN_DIR}/serve",
            "args": ["--key", "${UNSET_DROPPED_VAR}"]
        }}"#,
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    let lines: Vec<&str> = warnings.lines().collect();
    for var in ["UNSET_DROPPED_ABS", "UNSET_DROPPED_VAR"] {
        assert!(
            !warnings.contains(var),
            "dropped Codex plugin server got unbound variable warning for {var}:\n{warnings}"
        );
    }
    assert!(
        !lines.iter().any(
            |l| (l.contains("`dropped_abs`") || l.contains("`dropped_var`"))
                && l.contains("isn't set")
        ),
        "dropped Codex plugin server got unbound variable warning:\n{warnings}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:4: warning: ")
            && l.contains("Codex expands no `${VAR}`")
            && l.contains("`notes`")),
        "missing Codex expansion warning:\n{warnings}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:4: warning: ")
            && l.contains("`notes`")
            && l.contains("UNSET_CODEX")),
        "missing unbound warning for UNSET_CODEX:\n{warnings}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:4: warning: ")
            && l.contains("`notes`")
            && l.contains("UNSET_TOKEN")),
        "missing unbound warning for UNSET_TOKEN:\n{warnings}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:5: warning: ")
            && l.contains("`plug_srv`")
            && l.contains("UNSET_PLUG")
            && l.contains("isn't set")),
        "missing unbound warning for plugin server UNSET_PLUG:\n{warnings}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Agentfile:5: warning: ")
            && l.contains("`plug_srv`")
            && l.contains("UNSET_PLUG")
            && !l.contains("isn't set")),
        "missing plugin unexpanded warning alongside unbound warning:\n{warnings}"
    );
}
