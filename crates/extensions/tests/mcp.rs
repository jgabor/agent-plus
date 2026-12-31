//! Reads the MCP servers that a source declares, as SPEC.md's `MCP` and each
//! format's publisher say. The fixtures are the examples that Claude Code's
//! documentation and the Agent Plugins 1.0.0 specification publish.

use std::collections::BTreeMap;
use std::io;

use agentfile::Harness;
use extensions::mcp::{self, Error, Format, MAX_FILE, Problem, Server, Transport};
use extensions::plugin;

const SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";

/// The servers in a source whose only file is `format`'s, holding `text`.
fn servers(format: Format, text: &str) -> Result<Vec<Server>, Error> {
    let (read, servers) = mcp::find([format.file()], format, |path| {
        assert_eq!(path, format.file());
        Ok(text.as_bytes())
    })?;
    assert_eq!(read, format);
    Ok(servers)
}

/// The problem with `text` read as `format`, and the server it names.
fn problem(format: Format, text: &str) -> (Option<String>, Problem) {
    match servers(format, text) {
        Err(Error::Invalid {
            path,
            server,
            problem,
        }) => {
            assert_eq!(path, format.file());
            (server, problem)
        }
        other => panic!("expected a problem, got {other:?}"),
    }
}

/// The problem with one Agent Plugins server, whose entry is `entry`.
fn plugins_problem(entry: &str) -> Problem {
    let text = format!(r#"{{"$schema": "{SCHEMA}", "mcpServers": {{"s": {entry}}}}}"#);
    let (server, problem) = problem(Format::AgentPlugins, &text);
    assert_eq!(server.as_deref(), Some("s"), "{problem:?}");
    problem
}

fn plugins_server(entry: &str) -> Transport {
    let text = format!(r#"{{"$schema": "{SCHEMA}", "mcpServers": {{"s": {entry}}}}}"#);
    let mut servers = servers(Format::AgentPlugins, &text).unwrap();
    assert_eq!(servers.len(), 1);
    servers.remove(0).transport
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn stdio(command: &str, args: &[&str], env: &[(&str, &str)], cwd: Option<&str>) -> Transport {
    Transport::Stdio {
        command: command.to_string(),
        args: strings(args),
        env: map(env),
        cwd: cwd.map(str::to_string),
    }
}

fn server(name: &str, transport: Transport) -> Server {
    Server {
        name: name.to_string(),
        by_name: Default::default(),
        transport,
    }
}

/// `server`, with the variables and headers `given` by name.
fn by_name(mut server: Server, given: &[&str]) -> Server {
    server.by_name.given = given.iter().map(|key| key.to_string()).collect();
    server
}

/// The example `mcp.json` in §7.2.1 of the Agent Plugins specification, at
/// tag v1.0.0.
const PLUGINS_EXAMPLE: &str = include_str!("mcp/agent-plugins-servers.json");

#[test]
fn reads_the_agent_plugins_example() {
    let servers = servers(Format::AgentPlugins, PLUGINS_EXAMPLE).unwrap();
    assert_eq!(
        servers,
        [
            server(
                "local-validator",
                stdio(
                    "./bin/validator",
                    &["--data", "${PLUGIN_DATA}/validator"],
                    &[("CONFIG", "${PLUGIN_ROOT}/config.json")],
                    Some("${PLUGIN_ROOT}"),
                ),
            ),
            server(
                "deployment-api",
                Transport::Http {
                    url: "https://deploy.example.com/mcp".to_string(),
                    headers: map(&[("X-Tenant", "public-tenant")]),
                },
            ),
            server(
                "legacy-events",
                Transport::Sse {
                    url: "https://legacy.example.com/sse".to_string(),
                    headers: map(&[]),
                },
            ),
        ]
    );
}

#[test]
fn reads_the_agent_plugins_expansion_and_path_examples() {
    // §9.2, the example of plugin variable expansion.
    let expansion = include_str!("mcp/agent-plugins-expansion.json");
    assert_eq!(
        servers(Format::AgentPlugins, expansion).unwrap(),
        [server(
            "database",
            stdio(
                "npx",
                &["--config", "${PLUGIN_ROOT}/config/db.json"],
                &[("DATA_DIR", "${PLUGIN_DATA}/database")],
                Some("${PLUGIN_ROOT}"),
            ),
        )]
    );
    // §4.1, the valid and the invalid relative paths.
    let valid = include_str!("mcp/agent-plugins-paths.json");
    assert_eq!(
        servers(Format::AgentPlugins, valid).unwrap(),
        [server(
            "server",
            stdio("./bin/server", &[], &[], Some("./data"))
        )]
    );
    let invalid = valid
        .replace("./bin/server", "../bin/server")
        .replace("./data", "data");
    assert_eq!(
        problem(Format::AgentPlugins, &invalid),
        (
            Some("server".to_string()),
            Problem::Command("../bin/server".to_string())
        )
    );
}

#[test]
fn reads_codexs_extensions_in_an_agent_plugins_server() {
    // Codex's example of MCP authentication, in its plugin documentation.
    let codex = include_str!("mcp/codex-auth.json");
    assert_eq!(
        servers(Format::AgentPlugins, codex).unwrap(),
        [server(
            "docs",
            Transport::Http {
                url: "https://example.com/mcp".to_string(),
                headers: map(&[]),
            },
        )]
    );
    assert_eq!(
        plugins_problem(r#"{"type": "stdio", "command": "c", "extensions": []}"#),
        Problem::Kind("extensions")
    );
}

#[test]
fn reads_the_claude_code_examples() {
    // A plugin's `.mcp.json`, from Claude Code's MCP documentation.
    let plugin = include_str!("mcp/claude-code-plugin.json");
    assert_eq!(
        servers(Format::ClaudeCode, plugin).unwrap(),
        [server(
            "database-tools",
            stdio(
                "${CLAUDE_PLUGIN_ROOT}/servers/db-server",
                &["--config", "${CLAUDE_PLUGIN_ROOT}/config.json"],
                &[("DB_URL", "${DB_URL}")],
                None,
            ),
        )]
    );
    // A project's `.mcp.json`, with a default in a reference.
    let project = include_str!("mcp/claude-code-project.json");
    assert_eq!(
        servers(Format::ClaudeCode, project).unwrap(),
        [server(
            "api-server",
            Transport::Http {
                url: "${API_BASE_URL:-https://api.example.com}/mcp".to_string(),
                headers: map(&[("Authorization", "Bearer ${API_KEY}")]),
            },
        )]
    );
    // A plugin's `.mcp.json` may leave out the `mcpServers` wrapper.
    let bare = r#"{"db": {"command": "node", "args": ["${CLAUDE_PLUGIN_ROOT}/server.js"]}}"#;
    assert_eq!(
        servers(Format::ClaudeCode, bare).unwrap(),
        [server(
            "db",
            stdio("node", &["${CLAUDE_PLUGIN_ROOT}/server.js"], &[], None)
        )]
    );
}

#[test]
fn claude_code_names_each_transport_its_own_way() {
    let text = r#"{"mcpServers": {
  "a": {"type": "stdio", "command": "a"},
  "b": {"type": "streamable-http", "url": "https://b.example/mcp"},
  "c": {"type": "sse", "url": "https://c.example/sse"},
  "d": {"type": "ws", "url": "wss://mcp.example.com/socket",
        "headers": {"Authorization": "Bearer YOUR_TOKEN"}}
}}"#;
    let transports: Vec<Transport> = servers(Format::ClaudeCode, text)
        .unwrap()
        .into_iter()
        .map(|server| server.transport)
        .collect();
    assert_eq!(
        transports,
        [
            stdio("a", &[], &[], None),
            Transport::Http {
                url: "https://b.example/mcp".to_string(),
                headers: map(&[]),
            },
            Transport::Sse {
                url: "https://c.example/sse".to_string(),
                headers: map(&[]),
            },
            Transport::WebSocket {
                url: "wss://mcp.example.com/socket".to_string(),
                headers: map(&[("Authorization", "Bearer YOUR_TOKEN")]),
            },
        ]
    );
}

#[test]
fn claude_code_skips_keys_the_model_has_no_place_for() {
    let text = r#"{"mcpServers": {"api": {
  "type": "http", "url": "https://mcp.example.com/mcp", "timeout": 600000,
  "alwaysLoad": true, "headersHelper": "/opt/bin/get-mcp-auth-headers.sh",
  "oauth": {"clientId": "your-client-id", "callbackPort": 8080}
}}, "other": 1}"#;
    assert_eq!(
        servers(Format::ClaudeCode, text).unwrap(),
        [server(
            "api",
            Transport::Http {
                url: "https://mcp.example.com/mcp".to_string(),
                headers: map(&[]),
            },
        )]
    );
}

/// The problem with one Codex server, whose entry is `entry`.
fn codex_problem(entry: &str) -> Problem {
    let text = format!(r#"{{"mcpServers": {{"s": {entry}}}}}"#);
    let (server, problem) = problem(Format::Codex, &text);
    assert_eq!(server.as_deref(), Some("s"), "{problem:?}");
    problem
}

#[test]
fn reads_codexs_published_example() {
    // The `.mcp.json` that Codex's submission page publishes for its
    // `.codex-plugin/plugin.json` example. Codex's
    // `codex-rs/codex-mcp/src/plugin_config.rs`, at commit
    // ae78265f08244e7543e783f217a8b07102653208, drops `type` and reads the
    // rest as `codex-rs/config/src/mcp_types.rs` does, where a `url` with
    // no `command` is a Streamable HTTP server.
    let codex = include_str!("mcp/codex-plugin.json");
    assert_eq!(
        servers(Format::Codex, codex).unwrap(),
        [server(
            "notes",
            Transport::Http {
                url: "https://example.com/mcp".to_string(),
                headers: map(&[]),
            },
        )]
    );
}

#[test]
fn codex_reads_a_command_as_stdio_and_a_url_as_http() {
    let text = r#"{"mcpServers": {
  "a": {"command": "a", "args": ["x"], "env": {"K": "v"}, "cwd": "bin",
        "env_vars": ["TOKEN"], "startup_timeout_sec": 5},
  "b": {"type": "stdio", "command": "b"},
  "c": {"url": "https://c.example/mcp", "http_headers": {"X-Tenant": "t"},
        "headers": {"X-Ignored": "i"}, "bearer_token_env_var": "TOKEN",
        "oauth": {"clientId": "id"}},
  "d": {"type": "http", "url": "https://d.example/mcp"},
  "e": {"type": "streamable_http", "url": "https://e.example/mcp"},
  "f": {"type": "streamable-http", "url": "https://f.example/mcp"}
}}"#;
    let http = |url: &str, headers: &[(&str, &str)]| Transport::Http {
        url: url.to_string(),
        headers: map(headers),
    };
    assert_eq!(
        servers(Format::Codex, text).unwrap(),
        [
            by_name(
                server(
                    "a",
                    stdio(
                        "a",
                        &["x"],
                        &[("K", "v"), ("TOKEN", "${TOKEN}")],
                        Some("./bin"),
                    ),
                ),
                &["TOKEN"],
            ),
            server("b", stdio("b", &[], &[], None)),
            // Codex reads its headers from `http_headers`, and skips
            // Claude Code's `headers`.
            by_name(
                server(
                    "c",
                    http(
                        "https://c.example/mcp",
                        &[("Authorization", "Bearer ${TOKEN}"), ("X-Tenant", "t")],
                    ),
                ),
                &["Authorization"],
            ),
            server("d", http("https://d.example/mcp", &[])),
            server("e", http("https://e.example/mcp", &[])),
            server("f", http("https://f.example/mcp", &[])),
        ]
    );
    // Like Claude Code, Codex reads a file with no `mcpServers` as the
    // servers themselves.
    assert_eq!(
        servers(Format::Codex, r#"{"s": {"command": "c"}}"#).unwrap(),
        [server("s", stdio("c", &[], &[], None))]
    );
}

#[test]
fn codex_s_values_by_name_win_as_codex_has_them_win() {
    // `create_env_for_mcp_server` and `build_default_headers` in
    // `codex-rs/rmcp-client/src/utils.rs`, and `post_message` in
    // `codex-rs/rmcp-client/src/http_client_adapter.rs`, at tag
    // `rust-v0.171.0`.
    let read = |entry: &str| {
        let text = format!(r#"{{"mcpServers": {{"s": {entry}}}}}"#);
        servers(Format::Codex, &text).unwrap().remove(0)
    };
    // A variable in `env` wins over the same one in `env_vars`.
    assert_eq!(
        read(
            r#"{"command": "c", "env": {"A": "${A}"},
                "env_vars": ["A", {"name": "B"}, {"name": "C", "source": "local"},
                             {"name": "D", "source": null}]}"#
        ),
        by_name(
            server(
                "s",
                stdio(
                    "c",
                    &[],
                    &[("A", "${A}"), ("B", "${B}"), ("C", "${C}"), ("D", "${D}")],
                    None
                )
            ),
            &["B", "C", "D"]
        )
    );
    // A header by name wins over a static one, in any case, and the token
    // wins over both.
    assert_eq!(
        read(
            r#"{"url": "https://a.example", "bearer_token_env_var": "T",
                "http_headers": {"x-key": "static", "X-Other": "o", "authorization": "static"},
                "env_http_headers": {"X-Key": "KEY", "AUTHORIZATION": "OTHER"}}"#
        ),
        by_name(
            server(
                "s",
                Transport::Http {
                    url: "https://a.example".to_string(),
                    headers: map(&[
                        ("Authorization", "Bearer ${T}"),
                        ("X-Key", "${KEY}"),
                        ("X-Other", "o"),
                    ]),
                }
            ),
            &["Authorization", "X-Key"]
        )
    );
    // Codex reads a `null` as no value.
    assert_eq!(
        read(r#"{"command": "c", "env_vars": null, "bearer_token_env_var": null}"#),
        server("s", stdio("c", &[], &[], None))
    );
}

#[test]
fn a_variable_that_the_guest_can_t_have_is_missing_from_its_server() {
    let text = r#"{"mcpServers": {
  "a": {"command": "a", "env": {"SET": "s"},
        "env_vars": ["MY-TOKEN", {"name": "FAR", "source": "remote"}, "NEAR", "MY-TOKEN",
                     {"name": "SET", "source": "remote"}, {"name": "NEAR", "source": "remote"},
                     {"name": "BOTH", "source": "remote"}, "BOTH"]},
  "b": {"url": "https://b.example", "bearer_token_env_var": "",
        "http_headers": {"X-Key": "static"}, "env_http_headers": {"X-Key": "1KEY"}}
}}"#;
    let missing = |pairs: &[(&'static str, &str)]| {
        (pairs.iter())
            .map(|(key, name)| (*key, name.to_string()))
            .collect::<Vec<_>>()
    };
    let read = servers(Format::Codex, text).unwrap();
    assert_eq!(
        read[0].by_name.missing,
        missing(&[("env_vars", "MY-TOKEN"), ("env_vars", "FAR")])
    );
    assert_eq!(
        read[0].transport,
        stdio(
            "a",
            &[],
            &[("BOTH", "${BOTH}"), ("NEAR", "${NEAR}"), ("SET", "s")],
            None
        )
    );
    assert_eq!(
        read[1].by_name.missing,
        missing(&[("env_http_headers", "1KEY"), ("bearer_token_env_var", "")])
    );
    assert_eq!(
        read[1].transport,
        Transport::Http {
            url: "https://b.example".to_string(),
            headers: map(&[("X-Key", "static")]),
        }
    );
}

#[test]
fn codex_refuses_a_value_by_name_of_another_kind() {
    for (entry, key) in [
        (r#"{"command": "c", "env_vars": "A"}"#, "env_vars"),
        (r#"{"command": "c", "env_vars": [1]}"#, "env_vars"),
        (
            r#"{"command": "c", "env_vars": [{"source": "local"}]}"#,
            "env_vars",
        ),
        (
            r#"{"command": "c", "env_vars": [{"name": "A", "source": "far"}]}"#,
            "env_vars",
        ),
        (
            r#"{"command": "c", "env_vars": [{"name": "A", "from": "remote"}]}"#,
            "env_vars",
        ),
        (
            r#"{"url": "https://a.example", "bearer_token_env_var": 1}"#,
            "bearer_token_env_var",
        ),
        (
            r#"{"url": "https://a.example", "env_http_headers": ["A"]}"#,
            "env_http_headers",
        ),
    ] {
        assert_eq!(codex_problem(entry), Problem::Kind(key), "{entry}");
    }
}

#[test]
fn a_server_that_its_plugin_turns_off_is_left_out() {
    // Codex 0.171.0 reads `enabled` as an `Option<bool>`, in
    // `codex-rs/config/src/mcp_types.rs`. Antigravity 1.5.30's
    // `agy plugin validate` takes a `disabled` of `null`, and says that it
    // skips a server whose `disabled` is text or a number.
    for (format, manifest, key, off, on) in [
        (Format::Codex, plugin::CODEX, "enabled", "false", "true"),
        (
            Format::Antigravity,
            plugin::ANTIGRAVITY,
            "disabled",
            "true",
            "false",
        ),
    ] {
        let read = |servers: String| {
            let text = format!(r#"{{"mcpServers": {{{servers}}}}}"#);
            let paths = [manifest, format.file()];
            plugin::read("source", paths, Harness::Claude, |path| {
                let manifest = r#"{"name": "tools"}"#;
                let text = if path == format.file() {
                    &text
                } else {
                    manifest
                };
                Ok(io::Cursor::new(text.as_bytes().to_vec()))
            })
        };
        let plugin = read(format!(
            r#""off": {{"command": "a", "{key}": {off}}},
               "on": {{"command": "b", "{key}": {on}}},
               "null": {{"command": "c", "{key}": null}},
               "unset": {{"command": "d"}}"#
        ))
        .unwrap();
        let names: Vec<&str> = (plugin.servers.iter())
            .map(|server| server.name.as_str())
            .collect();
        assert_eq!(names, ["on", "null", "unset"], "{format:?}");

        // One that is off still has to be a server, and can't share its name.
        for (servers, expected) in [
            (
                format!(r#""s": {{"command": "a", "{key}": "{off}"}}"#),
                Problem::Kind(key),
            ),
            (
                format!(r#""s": {{"command": 1, "{key}": {off}}}"#),
                Problem::Kind("command"),
            ),
            (
                format!(r#""s": {{"command": "a", "{key}": {off}}}, "s": {{"command": "b"}}"#),
                Problem::Twice,
            ),
        ] {
            match read(servers) {
                Err(plugin::Error::Mcp(Error::Invalid {
                    path,
                    server,
                    problem,
                })) => {
                    assert_eq!(path, format.file());
                    assert_eq!((server.as_deref(), problem), (Some("s"), expected));
                }
                other => panic!("expected {expected:?}, got {other:?}"),
            }
        }
    }
    // Claude Code has neither key.
    let text = r#"{"s": {"command": "a", "enabled": false, "disabled": true}}"#;
    assert_eq!(
        servers(Format::ClaudeCode, text).unwrap(),
        [server("s", stdio("a", &[], &[], None))]
    );
}

#[test]
fn codex_refuses_a_type_that_names_another_transport() {
    // Codex drops `type`, and warns when it names no transport it knows.
    // Claude Code, and the file's author, read each of these as the
    // transport it names, so a server that Codex reads as another is
    // refused.
    for (entry, kind) in [
        (r#"{"type": "sse", "url": "https://a.example"}"#, "sse"),
        (r#"{"type": "ws", "url": "wss://a.example"}"#, "ws"),
        (r#"{"type": "stdio", "url": "https://a.example"}"#, "stdio"),
        (r#"{"type": "http", "command": "c"}"#, "http"),
    ] {
        assert_eq!(
            codex_problem(entry),
            Problem::Transport(kind.to_string(), Format::Codex)
        );
    }
    let error = servers(
        Format::Codex,
        r#"{"s": {"type": "sse", "url": "https://a.example"}}"#,
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        ".mcp.json: the server `s`: `type` is `sse`, but Codex reads a server with a \
         `command` as `stdio`, and one with a `url` as `http`"
    );
}

#[test]
fn codex_refuses_a_key_of_the_other_transport() {
    // Codex refuses each of these, with a value of its kind, in
    // `mcp_types.rs`.
    for (key, value) in [
        ("url", r#""https://a.example""#),
        ("bearer_token_env_var", r#""TOKEN""#),
        ("bearer_token", r#""t""#),
        ("http_headers_helper", r#""/bin/h""#),
        ("http_headers", r#"{"A": "b"}"#),
        ("env_http_headers", r#"{"A": "B"}"#),
        ("oauth", r#"{"client_id": "x"}"#),
        ("oauth_resource", r#""https://a.example""#),
        ("auth", r#""oauth""#),
    ] {
        let entry = format!(r#"{{"command": "c", "{key}": {value}}}"#);
        assert_eq!(codex_problem(&entry), Problem::Foreign(key, "stdio"));
    }
    for (key, value) in [
        ("args", r#"["a"]"#),
        ("env", r#"{"A": "b"}"#),
        ("env_vars", r#"["A"]"#),
        ("cwd", r#""./""#),
        ("bearer_token", r#""t""#),
    ] {
        let entry = format!(r#"{{"url": "https://a.example", "{key}": {value}}}"#);
        assert_eq!(codex_problem(&entry), Problem::Foreign(key, "http"));
    }
    // Codex reads a `null` as no value, and drops an `oauth` that isn't
    // an object with a key.
    let text = r#"{"mcpServers": {
  "a": {"command": "a", "url": null, "oauth": {}},
  "b": {"command": "b", "oauth": "x"},
  "c": {"command": null, "url": "https://c.example/mcp", "type": null,
        "http_headers": null},
  "d": {"command": "d", "args": null, "env": null, "cwd": null}
}}"#;
    assert_eq!(
        servers(Format::Codex, text).unwrap(),
        [
            server("a", stdio("a", &[], &[], None)),
            server("b", stdio("b", &[], &[], None)),
            server(
                "c",
                Transport::Http {
                    url: "https://c.example/mcp".to_string(),
                    headers: map(&[]),
                },
            ),
            server("d", stdio("d", &[], &[], None)),
        ]
    );
    assert_eq!(codex_problem("{}"), Problem::Missing("url"));
    assert_eq!(
        codex_problem(r#"{"url": "https://a.example", "http_headers": []}"#),
        Problem::Kind("http_headers")
    );
}

#[test]
fn codex_reads_a_relative_cwd_from_the_plugin_root() {
    // Codex joins a relative `cwd` to the plugin's root, which Agent
    // Plugins writes with `./`.
    let entry = |cwd: &str| format!(r#"{{"command": "c", "cwd": "{cwd}"}}"#);
    for (cwd, read) in [
        ("bin", "./bin"),
        ("./bin", "./bin"),
        ("a/../b", "./a/../b"),
        ("", "./"),
    ] {
        let text = format!(r#"{{"s": {}}}"#, entry(cwd));
        assert_eq!(
            servers(Format::Codex, &text).unwrap(),
            [server("s", stdio("c", &[], &[], Some(read)))]
        );
    }
    // Codex keeps an absolute path as a path on the host, and expands no
    // `${PLUGIN_ROOT}`.
    for cwd in ["/srv", "../x", "a/../../x", "${PLUGIN_ROOT}/bin", "$HOME"] {
        assert_eq!(
            codex_problem(&entry(cwd)),
            Problem::Cwd(cwd.to_string(), Format::Codex)
        );
    }
}

#[test]
fn a_source_with_both_files_is_read_from_the_one_the_caller_prefers() {
    let both = [".mcp.json", "mcp.json", "server.sh"];
    for (prefer, file) in [
        (Format::ClaudeCode, ".mcp.json"),
        (Format::AgentPlugins, "mcp.json"),
        (Format::Codex, ".mcp.json"),
    ] {
        let mut asked = Vec::new();
        let read = mcp::find(both, prefer, |path| {
            asked.push(path.to_string());
            Ok(io::Cursor::new(match path {
                ".mcp.json" => br#"{"mcpServers": {"claude": {"command": "c"}}}"#.to_vec(),
                _ => format!(r#"{{"$schema": "{SCHEMA}", "mcpServers": {{}}}}"#).into_bytes(),
            }))
        });
        assert_eq!(asked, [file]);
        let (format, servers) = read.unwrap();
        assert_eq!(format, prefer);
        let names: Vec<String> = servers.into_iter().map(|s| s.name).collect();
        let expected: &[&str] = match prefer {
            Format::ClaudeCode | Format::Codex => &["claude"],
            Format::AgentPlugins | Format::Antigravity => &[],
        };
        assert_eq!(names, expected);
    }
}

#[test]
fn a_source_with_one_file_is_read_from_it_for_either_target() {
    for prefer in [Format::ClaudeCode, Format::AgentPlugins] {
        for (file, format, text) in [
            (
                ".mcp.json",
                Format::ClaudeCode,
                r#"{"one": {"command": "one"}}"#.to_string(),
            ),
            (
                "mcp.json",
                Format::AgentPlugins,
                format!(
                    r#"{{"$schema": "{SCHEMA}",
                    "mcpServers": {{"one": {{"type": "stdio", "command": "one"}}}}}}"#
                ),
            ),
        ] {
            let read = mcp::find([file, "README.md"], prefer, |path| {
                assert_eq!(path, file);
                Ok(text.as_bytes())
            });
            assert_eq!(
                read.unwrap(),
                (format, vec![server("one", stdio("one", &[], &[], None))])
            );
        }
    }
}

#[test]
fn a_source_with_neither_file_is_an_error() {
    let read = mcp::find(
        ["sub/.mcp.json", "sub/mcp.json", "x.mcp.json"],
        Format::ClaudeCode,
        |_| -> io::Result<&[u8]> { panic!("nothing should be read") },
    );
    assert!(matches!(read, Err(Error::NoFile)), "{read:?}");
    assert_eq!(
        Error::NoFile.to_string(),
        "the source has no `.mcp.json` and no `mcp.json`"
    );
}

#[test]
fn a_file_that_cant_be_read_is_an_error_that_names_it() {
    let read = mcp::find(["mcp.json"], Format::ClaudeCode, |_| {
        Err::<&[u8], _>(io::Error::other("gone"))
    });
    match read {
        Err(error @ Error::Read { .. }) => {
            assert_eq!(error.to_string(), "couldn't read mcp.json: gone");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_file_that_isnt_json_is_an_error_that_names_it() {
    for format in [Format::ClaudeCode, Format::AgentPlugins] {
        for text in [
            "",
            "{",
            "{'a': 1}",
            "{\"a\": {}} x",
            "\u{feff}{}",
            "\"\\ud800\"",
        ] {
            assert_eq!(
                problem(format, text),
                (None, Problem::NotJson),
                "{format:?} {text:?}"
            );
        }
        let read = mcp::find([format.file()], format, |_| Ok(&b"\"\xff\""[..]));
        assert!(
            matches!(
                read,
                Err(Error::Invalid {
                    problem: Problem::NotJson,
                    ..
                })
            ),
            "{read:?}"
        );
    }
    let error = servers(Format::AgentPlugins, "{").unwrap_err();
    assert_eq!(error.to_string(), "mcp.json: it isn't JSON");
}

#[test]
fn a_file_that_isnt_an_object_is_an_error() {
    for format in [Format::ClaudeCode, Format::AgentPlugins] {
        for text in ["[]", "null", "\"mcpServers\""] {
            assert_eq!(problem(format, text), (None, Problem::NotObject));
        }
    }
    assert_eq!(
        problem(Format::ClaudeCode, r#"{"mcpServers": []}"#),
        (None, Problem::Kind("mcpServers"))
    );
    assert_eq!(
        problem(Format::ClaudeCode, r#"{"s": "npx"}"#),
        (Some("s".to_string()), Problem::NotObject)
    );
    let error = servers(Format::ClaudeCode, r#"{"s": "npx"}"#).unwrap_err();
    assert_eq!(
        error.to_string(),
        ".mcp.json: the server `s`: it isn't an object"
    );
}

#[test]
fn a_file_longer_than_the_bound_is_refused() {
    let fits = format!("{}{{}}", " ".repeat(MAX_FILE - 2));
    assert_eq!(servers(Format::ClaudeCode, &fits).unwrap(), []);
    let long = format!(" {fits}");
    assert_eq!(problem(Format::ClaudeCode, &long), (None, Problem::TooLong));
    // An endless file is read only one byte past the bound.
    let mut file = io::Read::take(io::repeat(b' '), u64::MAX);
    let read = mcp::find([".mcp.json"], Format::ClaudeCode, |_| Ok(&mut file));
    assert!(
        matches!(
            read,
            Err(Error::Invalid {
                problem: Problem::TooLong,
                ..
            })
        ),
        "{read:?}"
    );
    assert_eq!(u64::MAX - file.limit(), MAX_FILE as u64 + 1);
}

#[test]
fn two_servers_with_one_name_are_an_error_that_names_both() {
    let claude = r#"{"mcpServers": {"a": {"command": "x"}, "b": {"command": "y"},
        "a": {"command": "z"}}}"#;
    assert_eq!(
        problem(Format::ClaudeCode, claude),
        (Some("a".to_string()), Problem::Twice)
    );
    let plugins = format!(
        r#"{{"$schema": "{SCHEMA}", "mcpServers": {{
        "a": {{"type": "stdio", "command": "x"}},
        "a": {{"type": "sse", "url": "https://a.example/sse"}}}}}}"#
    );
    let error = servers(Format::AgentPlugins, &plugins).unwrap_err();
    assert_eq!(
        error.to_string(),
        "mcp.json: the server `a` is declared twice"
    );
}

#[test]
fn a_key_given_twice_is_an_error() {
    assert_eq!(
        problem(
            Format::ClaudeCode,
            r#"{"s": {"command": "safe", "command": "other"}}"#
        ),
        (
            Some("s".to_string()),
            Problem::Repeated("command".to_string())
        )
    );
    assert_eq!(
        problem(
            Format::ClaudeCode,
            r#"{"s": {"command": "c", "env": {"A": "1", "A": "2"}}}"#
        ),
        (
            Some("s".to_string()),
            Problem::Repeated("env.A".to_string())
        )
    );
    assert_eq!(
        problem(
            Format::ClaudeCode,
            r#"{"mcpServers": {}, "mcpServers": {"s": {"command": "c"}}}"#
        ),
        (None, Problem::Repeated("mcpServers".to_string()))
    );
    assert_eq!(
        plugins_problem(
            r#"{"type": "sse", "url": "https://a.example", "headers": {"A": "1", "A": "2"}}"#
        ),
        Problem::Repeated("headers.A".to_string())
    );
}

// spec(PLUGIN): A key twice in any one object of a plugin's manifest, hooks file, or MCP file, or of the file that an `MCP` source is read from, is an error that names the file and the key, even in an object that `ap` doesn't read.
#[test]
fn a_key_twice_in_any_object_of_a_file_names_the_file_and_the_key() {
    let twice = r#"{"a": [{"b": 1, "b": 2}]}"#;
    let plugins = |entry: &str, rest: &str| {
        format!(r#"{{"$schema": "{SCHEMA}", "mcpServers": {{"s": {entry}}}{rest}}}"#)
    };
    let cases = [
        (
            Format::ClaudeCode,
            format!(r#"{{"mcpServers": {{"s": {{"command": "x", "oauth": {twice}}}}}}}"#),
            Some("s"),
            "oauth.a.b",
        ),
        (
            Format::ClaudeCode,
            format!(r#"{{"mcpServers": {{"s": {{"command": "x"}}}}, "other": {twice}}}"#),
            None,
            "other.a.b",
        ),
        (
            Format::Codex,
            format!(r#"{{"s": {{"command": "x", "startup_timeout_sec": {twice}}}}}"#),
            Some("s"),
            "startup_timeout_sec.a.b",
        ),
        (
            Format::Codex,
            format!(r#"{{"mcpServers": {{"s": {{"command": "x"}}}}, "other": {twice}}}"#),
            None,
            "other.a.b",
        ),
        (
            Format::AgentPlugins,
            plugins(
                &format!(r#"{{"type": "stdio", "command": "x", "extensions": {twice}}}"#),
                "",
            ),
            Some("s"),
            "extensions.a.b",
        ),
        (
            Format::AgentPlugins,
            plugins(
                r#"{"type": "stdio", "command": "x"}"#,
                r#", "$schema": "other""#,
            ),
            None,
            "$schema",
        ),
    ];
    for (format, text, server, key) in cases {
        assert_eq!(
            problem(format, &text),
            (
                server.map(str::to_string),
                Problem::Repeated(key.to_string())
            ),
            "{text}"
        );
        let message = servers(format, &text).unwrap_err().to_string();
        assert!(
            message.starts_with(&format!("{}: ", format.file()))
                && message.contains(&format!("`{key}`")),
            "{message}"
        );
    }
}

#[test]
fn a_server_with_no_transport_the_reader_knows_is_an_error() {
    for kind in ["sdk", "grpc", "HTTP", ""] {
        let text = format!(r#"{{"s": {{"type": "{kind}", "url": "https://a.example"}}}}"#);
        assert_eq!(
            problem(Format::ClaudeCode, &text),
            (
                Some("s".to_string()),
                Problem::Transport(kind.to_string(), Format::ClaudeCode)
            )
        );
    }
    for kind in ["http", "ws", "sdk"] {
        let entry = format!(r#"{{"type": "{kind}", "url": "https://a.example"}}"#);
        assert_eq!(
            plugins_problem(&entry),
            Problem::Transport(kind.to_string(), Format::AgentPlugins)
        );
    }
    let error = servers(Format::ClaudeCode, r#"{"s": {"type": "sdk"}}"#).unwrap_err();
    assert_eq!(
        error.to_string(),
        ".mcp.json: the server `s`: `type` is `sdk`, but the transports are `stdio`, \
         `http` or `streamable-http`, `sse`, and `ws`"
    );
    let error = servers(
        Format::AgentPlugins,
        &format!(r#"{{"$schema": "{SCHEMA}", "mcpServers": {{"s": {{"type": "ws"}}}}}}"#),
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "mcp.json: the server `s`: `type` is `ws`, but the transports are `stdio`, \
         `streamable-http`, and `sse`"
    );
}

#[test]
fn claude_code_reads_a_url_with_no_type_as_an_error() {
    assert_eq!(
        problem(
            Format::ClaudeCode,
            r#"{"s": {"url": "https://a.example/mcp"}}"#
        ),
        (Some("s".to_string()), Problem::NoType)
    );
    // With no `url` and no `type`, it is a stdio server.
    assert_eq!(
        problem(Format::ClaudeCode, r#"{"s": {"args": []}}"#),
        (Some("s".to_string()), Problem::Missing("command"))
    );
}

#[test]
fn a_value_of_the_wrong_kind_is_an_error() {
    for (entry, key) in [
        (r#"{"command": 1}"#, "command"),
        (r#"{"command": "c", "args": "a b"}"#, "args"),
        (r#"{"command": "c", "args": ["a", 1]}"#, "args"),
        (r#"{"command": "c", "env": ["A=1"]}"#, "env"),
        (r#"{"command": "c", "env": {"A": 1}}"#, "env"),
        (r#"{"type": 1, "command": "c"}"#, "type"),
        (r#"{"type": "http", "url": null}"#, "url"),
        (
            r#"{"type": "http", "url": "u", "headers": {"A": true}}"#,
            "headers",
        ),
    ] {
        let text = format!(r#"{{"s": {entry}}}"#);
        assert_eq!(
            problem(Format::ClaudeCode, &text),
            (Some("s".to_string()), Problem::Kind(key)),
            "{entry}"
        );
    }
    assert_eq!(
        plugins_problem(r#"{"type": "stdio", "command": "c", "cwd": ["./a"]}"#),
        Problem::Kind("cwd")
    );
    assert_eq!(
        plugins_problem(r#"{"type": "streamable-http"}"#),
        Problem::Missing("url")
    );
}

#[test]
fn agent_plugins_requires_its_schema_and_nothing_else_at_the_top() {
    let text = |top: &str| format!(r#"{{{top} "mcpServers": {{}}}}"#);
    assert_eq!(
        problem(Format::AgentPlugins, &text("")),
        (None, Problem::Schema(None))
    );
    let older = "https://agent-plugins.org/schemas/0.9.0/mcp.schema.json";
    assert_eq!(
        problem(
            Format::AgentPlugins,
            &text(&format!(r#""$schema": "{older}","#))
        ),
        (None, Problem::Schema(Some(older.to_string())))
    );
    assert_eq!(
        problem(Format::AgentPlugins, &text(r#""$schema": 1,"#)),
        (None, Problem::Kind("$schema"))
    );
    assert_eq!(
        problem(
            Format::AgentPlugins,
            &format!(r#"{{"$schema": "{SCHEMA}"}}"#)
        ),
        (None, Problem::Missing("mcpServers"))
    );
    assert_eq!(
        problem(
            Format::AgentPlugins,
            &text(&format!(r#""$schema": "{SCHEMA}", "servers": {{}},"#))
        ),
        (None, Problem::Unknown("servers".to_string()))
    );
    // The `$schema` says which rules the other keys are read by.
    assert_eq!(
        problem(
            Format::AgentPlugins,
            &text(&format!(r#""$schema": "{older}", "servers": {{}},"#))
        ),
        (None, Problem::Schema(Some(older.to_string())))
    );
    let error = servers(Format::AgentPlugins, &text("")).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("mcp.json: its `$schema` isn't `{SCHEMA}`")
    );
    let error = servers(
        Format::AgentPlugins,
        &text(&format!(r#""$schema": "{older}","#)),
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("mcp.json: its `$schema` is `{older}`, not `{SCHEMA}`")
    );
}

#[test]
fn agent_plugins_servers_are_closed() {
    assert_eq!(
        plugins_problem(r#"{"command": "c"}"#),
        Problem::Missing("type")
    );
    // A key the variant doesn't define, or one that belongs to another.
    for (entry, key) in [
        (
            r#"{"type": "stdio", "command": "c", "timeout": 1}"#,
            "timeout",
        ),
        (
            r#"{"type": "stdio", "command": "c", "url": "https://a.example"}"#,
            "url",
        ),
        (
            r#"{"type": "sse", "url": "https://a.example", "env": {}}"#,
            "env",
        ),
        (
            r#"{"type": "streamable-http", "url": "https://a.example", "cwd": "./"}"#,
            "cwd",
        ),
    ] {
        assert_eq!(plugins_problem(entry), Problem::Unknown(key.to_string()));
    }
}

#[test]
fn agent_plugins_commands_are_a_bare_name_or_a_path_inside_the_plugin() {
    let entry = |command: &str| format!(r#"{{"type": "stdio", "command": "{command}"}}"#);
    for command in ["npx", "./bin/server", "./a/../b", "${PLUGIN_ROOT}"] {
        assert_eq!(
            plugins_server(&entry(command)),
            stdio(command, &[], &[], None)
        );
    }
    for command in [
        "",
        ".",
        "..",
        "./",
        "./.",
        "./a/..",
        "bin/server",
        "/usr/bin/node",
        "../x",
        "./a/../../x",
        "./..",
    ] {
        assert_eq!(
            plugins_problem(&entry(command)),
            Problem::Command(command.to_string())
        );
    }
}

#[test]
fn agent_plugins_working_directories_take_the_specifications_forms() {
    let entry = |cwd: &str| format!(r#"{{"type": "stdio", "command": "c", "cwd": "{cwd}"}}"#);
    for cwd in [
        "./",
        "./data",
        "${PLUGIN_ROOT}",
        "${PLUGIN_ROOT}/a",
        "${PLUGIN_DATA}",
        "${PLUGIN_DATA}/a/../b",
    ] {
        assert_eq!(plugins_server(&entry(cwd)), stdio("c", &[], &[], Some(cwd)));
    }
    for cwd in [
        "",
        "data",
        "/tmp",
        ".",
        "../x",
        "./../x",
        "${PLUGIN_ROOT}x",
        "${PLUGIN_DATA}/..",
        "${HOME}",
    ] {
        assert_eq!(
            plugins_problem(&entry(cwd)),
            Problem::Cwd(cwd.to_string(), Format::AgentPlugins)
        );
    }
}

#[test]
fn agent_plugins_reserves_its_own_environment_variables() {
    for name in ["PLUGIN_ROOT", "PLUGIN_DATA"] {
        let entry = format!(r#"{{"type": "stdio", "command": "c", "env": {{"{name}": "x"}}}}"#);
        assert_eq!(plugins_problem(&entry), Problem::Reserved(name.to_string()));
    }
    // Claude Code reserves no such names.
    let text = r#"{"s": {"command": "c", "env": {"PLUGIN_ROOT": "x"}}}"#;
    assert_eq!(
        servers(Format::ClaudeCode, text).unwrap(),
        [server("s", stdio("c", &[], &[("PLUGIN_ROOT", "x")], None))]
    );
}

#[test]
fn agent_plugins_urls_are_absolute_and_https_unless_on_loopback() {
    let entry = |url: &str| format!(r#"{{"type": "streamable-http", "url": "{url}"}}"#);
    for url in [
        "https://deploy.example.com/mcp",
        "HTTPS://deploy.example.com",
        "https://deploy.example.com:8443/mcp?x=1",
        "http://localhost:8080/mcp",
        "http://LOCALHOST:65535",
        "http://127.0.0.1/mcp",
        "http://127.9.9.9:1",
        "http://[::1]:3000/mcp",
    ] {
        assert_eq!(
            plugins_server(&entry(url)),
            Transport::Http {
                url: url.to_string(),
                headers: map(&[]),
            }
        );
    }
    for url in [
        "",
        "/mcp",
        "deploy.example.com/mcp",
        "ftp://deploy.example.com",
        "ws://localhost",
        "https://",
        "https:///mcp",
        "https://user@deploy.example.com/mcp",
        "https://deploy.example.com/mcp#part",
        "https://deploy.example.com/a b",
        "http://deploy.example.com/mcp",
        "http://10.0.0.1/mcp",
        "http://localhost.example.com",
        "http://[::2]/mcp",
        "http://128.0.0.1",
        "https://deploy.example.com:65536/mcp",
        "https://deploy.example.com:x/mcp",
        "https://${HOST}/mcp",
    ] {
        assert_eq!(
            plugins_problem(&entry(url)),
            Problem::Url(url.to_string()),
            "{url}"
        );
    }
}

#[test]
fn agent_plugins_headers_are_valid_fields_named_once_in_any_case() {
    let entry = |headers: &str| {
        format!(r#"{{"type": "sse", "url": "https://a.example", "headers": {headers}}}"#)
    };
    assert_eq!(
        plugins_server(&entry(r#"{"X-Tenant": "a b\tc", "Accept": ""}"#)),
        Transport::Sse {
            url: "https://a.example".to_string(),
            headers: map(&[("X-Tenant", "a b\tc"), ("Accept", "")]),
        }
    );
    for (headers, name) in [
        (r#"{"": "a"}"#, ""),
        (r#"{"X Tenant": "a"}"#, "X Tenant"),
        (r#"{"X:Tenant": "a"}"#, "X:Tenant"),
        (r#"{"X-Tenant": "a\r\nInjected: b"}"#, "X-Tenant"),
        (r#"{"X-Tenant": "a\u0000"}"#, "X-Tenant"),
        (r#"{"X-Tenant": " a"}"#, "X-Tenant"),
        (r#"{"X-Tenant": "a\t"}"#, "X-Tenant"),
        (r#"{"X-Tenant": "a", "x-tenant": "b"}"#, "x-tenant"),
    ] {
        assert_eq!(
            plugins_problem(&entry(headers)),
            Problem::Header(name.to_string()),
            "{headers}"
        );
    }
}

#[test]
fn each_problem_reads_as_a_sentence() {
    for (problem, text) in [
        (
            Problem::TooLong,
            format!("it is longer than {MAX_FILE} bytes"),
        ),
        (Problem::NotObject, "it isn't an object".to_string()),
        (Problem::Twice, "is declared twice".to_string()),
        (
            Problem::Repeated("env.A".to_string()),
            "`env.A` appears twice".to_string(),
        ),
        (
            Problem::Missing("command"),
            "it has no `command`".to_string(),
        ),
        (
            Problem::Kind("args"),
            "`args` must be a list of text".to_string(),
        ),
        (
            Problem::Kind("env"),
            "`env` must be an object of text".to_string(),
        ),
        (
            Problem::Kind("mcpServers"),
            "`mcpServers` must be an object".to_string(),
        ),
        (
            Problem::Kind("enabled"),
            "`enabled` must be true or false".to_string(),
        ),
        (
            Problem::Kind("disabled"),
            "`disabled` must be true or false".to_string(),
        ),
        (
            Problem::Kind("command"),
            "`command` must be text".to_string(),
        ),
        (
            Problem::NoType,
            "it has a `url` but no `type`, so Claude Code reads it as a stdio server".to_string(),
        ),
        (
            Problem::Kind("http_headers"),
            "`http_headers` must be an object of text".to_string(),
        ),
        (
            Problem::Cwd("/srv".to_string(), Format::Codex),
            "`cwd` is `/srv`, but it must be a relative path inside the plugin, with no `$`"
                .to_string(),
        ),
        (
            Problem::Foreign("url", "stdio"),
            "`url` isn't a key of a `stdio` server, so Codex refuses it".to_string(),
        ),
        (
            Problem::Unknown("timeout".to_string()),
            "`timeout` isn't a key the format defines".to_string(),
        ),
        (
            Problem::Command("../x".to_string()),
            "`command` is `../x`, but it must be a bare name or a path inside the plugin that \
             starts with `./`"
                .to_string(),
        ),
        (
            Problem::Cwd("/tmp".to_string(), Format::AgentPlugins),
            "`cwd` is `/tmp`, but it must start with `./`, `${PLUGIN_ROOT}`, or \
             `${PLUGIN_DATA}`, and stay inside it"
                .to_string(),
        ),
        (
            Problem::Reserved("PLUGIN_ROOT".to_string()),
            "`env` sets `PLUGIN_ROOT`, which the harness sets itself".to_string(),
        ),
        (
            Problem::Url("http://a".to_string()),
            "`url` is `http://a`, but it must be an absolute HTTPS URL, or HTTP on loopback, \
             with no user and no fragment"
                .to_string(),
        ),
        (
            Problem::Header("X Y".to_string()),
            "the header `X Y` isn't a valid HTTP field, or is named twice".to_string(),
        ),
    ] {
        assert_eq!(problem.to_string(), text);
    }
}
