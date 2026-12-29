use super::mcp::mcp_source;
use super::plugins::claude_plugin;
use super::*;

/// Writes a Claude Code plugin named `tools` at `dir`, as [`claude_plugin`]
/// does, whose `.mcp.json` holds the servers `servers`, a JSON object.
pub(super) fn plugin_with_servers(dir: &Path, servers: &str) {
    claude_plugin(dir, Some("tools"));
    fs::write(
        dir.join(".mcp.json"),
        format!("{{\"mcpServers\": {servers}}}\n"),
    )
    .unwrap();
}

/// The lines of `ap build`'s output that list hosts.
fn host_lines(out: &str) -> Vec<&str> {
    out.lines()
        .filter(|line| line.starts_with("host "))
        .collect()
}

/// The rule that a host line suggests, if it suggests one.
fn suggested(line: &str) -> Option<&str> {
    line.split_once("Allow it with ").map(|(_, rule)| rule)
}

// spec(Build): **Network hints.** `ap build` lists the hosts that plugins and MCP servers declare, such as a remote MCP server's URL.
// spec(Build): It prints the list on standard output, after a line for each layer, as a line for each host in alphabetical order, such as `host mcp.example.com`.
// spec(Build): A host that a variable stands for, as in `https://${MCP_HOST}/mcp`, isn't listed, because only a run knows it.
#[test]
fn build_lists_the_hosts_that_plugins_and_mcp_servers_declare() {
    let scratch = Scratch::new("hosts-listed");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nNETWORK +\n\
         MCP docs https://mcp.example.com/mcp\n\
         PLUGIN ./tools\n\
         MCP more https://MCP.example.com:8443/more\n",
    );
    // A stdio server, and URLs whose host a variable stands for, declare
    // no host that the build can name.
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"notes": {"command": "${CLAUDE_PLUGIN_ROOT}/server.sh"},
            "api": {"type": "http", "url": "https://api.tools.dev/mcp"},
            "later": {"type": "http", "url": "${API_URL}/mcp"},
            "hosted": {"type": "http", "url": "https://${MCP_HOST}/mcp"}}"#,
    );
    let out = scratch.build(&dir, &[]);
    let lines: Vec<&str> = out.lines().collect();
    let (layers, rest) = lines.split_at(lines.len() - 3);
    assert_eq!(
        rest,
        ["host api.tools.dev", "host mcp.example.com", "agent notes"],
        "{out}"
    );
    assert!(!layers.is_empty(), "{out}");
    for line in layers {
        let (status, _) = line.split_once(' ').unwrap();
        assert!(["hit", "built", "fetched"].contains(&status), "{out}");
    }
}

// spec(Build): For each one that the network policy would deny, the line suggests a host rule for that exact host, such as `host mcp.context7.com, which NETWORK denies. Allow it with NETWORK +mcp.context7.com`.
#[test]
fn build_suggests_a_rule_for_each_host_the_policy_would_deny() {
    let scratch = Scratch::new("hosts-denied");
    let agentfile = "AGENT claude\nOS minimal\nNETWORK -\nNETWORK +example.com\n\
                     MCP docs https://mcp.example.com/mcp\n\
                     MCP context7 https://MCP.Context7.com/mcp\n\
                     MCP lan https://10.0.0.5/mcp\n\
                     MCP six https://[2001:db8::1]:8443/mcp\n\
                     MCP model https://api.anthropic.com/mcp\n\
                     PLUGIN ./tools\n";
    let dir = scratch.project("notes", agentfile);
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"api": {"type": "http", "url": "https://api.tools.dev/mcp"}}"#,
    );
    let out = scratch.build(&dir, &[]);
    let denied = |host: &str, rule: &str| {
        format!("host {host}, which NETWORK denies. Allow it with NETWORK +{rule}")
    };
    assert_eq!(
        host_lines(&out),
        [
            denied("10.0.0.5", "10.0.0.5"),
            // An IPv6 address goes in brackets in its rule.
            denied("2001:db8::1", "[2001:db8::1]"),
            // The harness's own host stays allowed under `NETWORK -`.
            "host api.anthropic.com".to_string(),
            denied("api.tools.dev", "api.tools.dev"),
            denied("mcp.context7.com", "mcp.context7.com"),
            // `+example.com` allows it, so it gets no rule.
            "host mcp.example.com".to_string(),
        ],
        "{out}"
    );

    // A second build takes each rule as a `NETWORK` line, and then the
    // policy denies none of the hosts.
    let rules: String = (host_lines(&out).into_iter())
        .filter_map(suggested)
        .map(|rule| format!("{rule}\n"))
        .collect();
    scratch.write_agentfile(&dir, &format!("{agentfile}{rules}"));
    let out = scratch.build(&dir, &[]);
    assert_eq!(
        host_lines(&out),
        [
            "host 10.0.0.5",
            "host 2001:db8::1",
            "host api.anthropic.com",
            "host api.tools.dev",
            "host mcp.context7.com",
            "host mcp.example.com",
        ],
        "{out}"
    );
}

// spec(Build): **Network hints.** `ap build` lists the hosts that plugins and MCP servers declare, such as a remote MCP server's URL.
// spec(Build): For each one that the network policy would deny, the line suggests a host rule for that exact host, such as `host mcp.context7.com, which NETWORK denies. Allow it with NETWORK +mcp.context7.com`.
#[test]
fn build_lists_the_host_of_a_url_with_a_user_a_final_dot_or_a_variable_port() {
    let scratch = Scratch::new("hosts-authority");
    let agentfile = "AGENT claude\nOS minimal\nNETWORK -\nENV PORT 8443\n\
                     MCP user https://me@User.example.com/mcp\n\
                     MCP dot https://Dot.example.com./mcp\n\
                     MCP port https://Port.example.com:${PORT}/mcp\n\
                     MCP lan https://me@10.0.0.5:${PORT}/mcp\n\
                     MCP six https://[2001:db8::1]:${PORT}/mcp\n\
                     PLUGIN ./tools\n";
    let dir = scratch.project("notes", agentfile);
    // A host that a variable stands for is still one that only a run knows.
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"all": {"type": "http", "url": "https://me:pw@All.example.com.:${PORT:-8443}/mcp"},
            "hosted": {"type": "http", "url": "https://me@${MCP_HOST}:${PORT}/mcp"}}"#,
    );
    let out = scratch.build(&dir, &[]);
    let hosts = [
        ("10.0.0.5", "10.0.0.5"),
        ("2001:db8::1", "[2001:db8::1]"),
        ("all.example.com", "all.example.com"),
        ("dot.example.com", "dot.example.com"),
        ("port.example.com", "port.example.com"),
        ("user.example.com", "user.example.com"),
    ];
    let denied = hosts.map(|(host, rule)| {
        format!("host {host}, which NETWORK denies. Allow it with NETWORK +{rule}")
    });
    assert_eq!(host_lines(&out), denied, "{out}");

    // With the rules it suggests, the policy denies none of the hosts.
    let rules = hosts.map(|(_, rule)| format!("NETWORK +{rule}\n")).concat();
    scratch.write_agentfile(&dir, &format!("{agentfile}{rules}"));
    let out = scratch.build(&dir, &[]);
    let allowed = hosts.map(|(host, _)| format!("host {host}"));
    assert_eq!(host_lines(&out), allowed, "{out}");
}

// spec(Build): `ap build` never adds rules itself.
#[test]
fn build_adds_no_rule_that_it_suggests() {
    let scratch = Scratch::new("hosts-no-rule");
    let agentfile =
        "AGENT claude\nOS minimal\nNETWORK -\nMCP context7 https://mcp.context7.com/mcp\n";
    let dir = scratch.project("notes", agentfile);
    let out = scratch.build(&dir, &[]);
    assert_eq!(
        suggested(host_lines(&out)[0]),
        Some("NETWORK +mcp.context7.com"),
        "{out}"
    );
    assert_eq!(
        fs::read(dir.join("Agentfile")).unwrap(),
        agentfile.as_bytes()
    );
    let network: Vec<Declared> = (scratch.agent("notes").declared.into_iter())
        .filter(|declared| declared.name == "NETWORK")
        .collect();
    assert_eq!(network, [declared("NETWORK", &["-"])]);
    // The approved rules, which a run uses, still deny the host.
    let output = scratch.ap(&dir, &["inspect", "notes", "--network=mcp.context7.com"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stdout(&output).starts_with("- mcp.context7.com "),
        "{}",
        stdout(&output)
    );
}

// spec(Build): A host on the guest's own loopback, `localhost` or a loopback or unspecified address, gets no rule, because a connection to it never leaves the guest.
#[test]
fn a_host_on_the_guest_s_loopback_gets_no_rule() {
    let scratch = Scratch::new("hosts-loopback");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nNETWORK -\n\
         MCP four http://127.0.0.1:8080/mcp\n\
         MCP six http://[::1]:8080/mcp\n\
         MCP any http://0.0.0.0:8080/mcp\n\
         PLUGIN ./tools\n",
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"local": {"type": "http", "url": "http://LocalHost:3000/mcp"}}"#,
    );
    let out = scratch.build(&dir, &[]);
    assert_eq!(
        host_lines(&out),
        [
            "host 0.0.0.0",
            "host 127.0.0.1",
            "host ::1",
            "host localhost"
        ],
        "{out}"
    );
}

// spec(Build): Where no rule for the host alone would allow it, such as under `NETWORK -mcp.context7.com`, its line says so.
#[test]
fn a_host_that_no_rule_alone_would_allow_gets_no_rule() {
    let scratch = Scratch::new("hosts-no-rule-alone");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nNETWORK -mcp.context7.com\n\
         MCP context7 https://mcp.context7.com/mcp\n",
    );
    let out = scratch.build(&dir, &[]);
    // `+mcp.context7.com` would tie with the `-` rule, and a tie denies.
    assert_eq!(
        host_lines(&out),
        ["host mcp.context7.com, which NETWORK denies. No rule for this host alone allows it"],
        "{out}"
    );
}

// spec(Build): Neither is the host of a server that the harness doesn't register, such as an `sse` server on Codex.
#[test]
fn a_server_the_harness_doesn_t_register_has_no_host_listed() {
    let scratch = Scratch::new("hosts-unregistered");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nNETWORK +\nMCP ./servers\nPLUGIN ./tools\n",
    );
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {
          "events": {"type": "sse", "url": "https://events.example.com/sse"},
          "socket": {"type": "ws", "url": "wss://socket.example.com/ws"},
          "docs": {"type": "http", "url": "https://mcp.example.com/mcp"}
        }}"#,
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"stream": {"type": "sse", "url": "https://stream.example.com/sse"}}"#,
    );
    let out = scratch.build(&dir, &[]);
    assert_eq!(host_lines(&out), ["host mcp.example.com"], "{out}");

    // Claude Code registers them all.
    scratch.write_agentfile(
        &dir,
        "AGENT claude\nOS minimal\nNETWORK +\nMCP ./servers\nPLUGIN ./tools\n",
    );
    let out = scratch.build(&dir, &[]);
    assert_eq!(
        host_lines(&out),
        [
            "host events.example.com",
            "host mcp.example.com",
            "host socket.example.com",
            "host stream.example.com",
        ],
        "{out}"
    );
}

// spec(MCP): A remote server, from an `MCP` line or a plugin, whose URL the network policy denies gets a build warning that names the server and the rule that decides, named as `ap inspect --network` names it.
#[test]
fn remote_mcp_denied_by_network_gets_a_build_warning() {
    let scratch = Scratch::new("mcp-network-warn");

    // Missing `NETWORK` defaults to `-`: both an `MCP` line and a plugin server
    // get a warning naming the server and `the default`, matching `ap inspect --network`.
    let dir = scratch.project(
        "missing",
        "AGENT claude\nOS minimal\nMCP docs https://mcp.example.com/mcp\nPLUGIN ./tools\n",
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"api": {"type": "http", "url": "https://api.tools.dev/mcp"}}"#,
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    let lines: Vec<&str> = warnings.lines().collect();
    assert_eq!(lines.len(), 2, "{warnings}");
    assert!(lines[0].starts_with("Agentfile:3: warning: "), "{lines:?}");
    assert!(
        lines[0].contains("`docs`") && lines[0].contains("the default"),
        "{lines:?}"
    );
    assert!(lines[1].starts_with("Agentfile:4: warning: "), "{lines:?}");
    assert!(
        lines[1].contains("`api`") && lines[1].contains("the default"),
        "{lines:?}"
    );
    // The rule name matches `ap inspect --network`.
    for (url, warning) in [
        ("https://mcp.example.com/mcp", lines[0]),
        ("https://api.tools.dev/mcp", lines[1]),
    ] {
        let inspect = scratch.ap(&dir, &["inspect", "missing", &format!("--network={url}")]);
        assert_eq!(inspect.status.code(), Some(1), "{}", stderr(&inspect));
        let inspected = stdout(&inspect);
        let rule = inspected.trim().split("  ").nth(1).unwrap();
        assert!(warning.contains(rule), "warning={warning} rule={rule}");
    }
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(1), "{}", stderr(&strict));
    assert!(
        stderr(&strict).contains("Agentfile:3: "),
        "{}",
        stderr(&strict)
    );

    // URL path rules, explicit deny rules, IP rules, and `host.ap.internal`.
    let dir = scratch.project(
        "rules",
        "AGENT claude\nOS minimal\n\
         NETWORK -\n\
         NETWORK +https://scoped.example.com/v1\n\
         NETWORK -https://scoped.example.com/v1/admin\n\
         NETWORK -blocked.example.com\n\
         NETWORK +10.0.0.0/8\n\
         NETWORK -10.0.0.5\n\
         MCP ok https://scoped.example.com/v1/mcp\n\
         MCP other_path https://scoped.example.com/v2/mcp\n\
         MCP admin https://scoped.example.com/v1/admin/mcp\n\
         MCP dotdot https://scoped.example.com/v1/../v2\n\
         MCP blocked https://blocked.example.com/mcp\n\
         MCP lan_bad https://10.0.0.5/mcp\n\
         MCP lan_ok https://10.0.0.6/mcp\n\
         MCP yours https://host.ap.internal:8080/mcp\n\
         MCP model https://api.anthropic.com/mcp\n\
         PLUGIN ./tools\n",
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"denied_plug": {"type": "http", "url": "https://blocked.example.com/p"}}"#,
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    let lines: Vec<&str> = warnings.lines().collect();
    let expected = [
        (10, "other_path", "the default"),
        (11, "admin", "NETWORK -https://scoped.example.com/v1/admin"),
        (12, "dotdot", "the request path"),
        (13, "blocked", "NETWORK -blocked.example.com"),
        (14, "lan_bad", "NETWORK -10.0.0.5"),
        (16, "yours", "the default"),
        (18, "denied_plug", "NETWORK -blocked.example.com"),
    ];
    assert_eq!(lines.len(), expected.len(), "{warnings}");
    for (got, (line, server, rule)) in lines.iter().zip(expected) {
        assert!(
            got.starts_with(&format!("Agentfile:{line}: warning: ")),
            "got={got} expected line {line}"
        );
        assert!(got.contains(&format!("`{server}`")), "{got}");
        assert!(got.contains(rule), "got={got} expected rule={rule}");
    }
    assert!(!warnings.contains("`ok`"), "{warnings}");
    assert!(!warnings.contains("`lan_ok`"), "{warnings}");
    assert!(!warnings.contains("`model`"), "{warnings}");

    // Clean tree: every remote server allowed -> no warning, `--strict` passes.
    let dir = scratch.project(
        "clean",
        "AGENT claude\nOS minimal\n\
         NETWORK -\n\
         NETWORK +https://scoped.example.com/v1\n\
         NETWORK +host.ap.internal\n\
         NETWORK +api.tools.dev\n\
         MCP ok https://scoped.example.com/v1/mcp\n\
         MCP yours https://host.ap.internal:8080/mcp\n\
         MCP model https://api.anthropic.com/mcp\n\
         PLUGIN ./tools\n",
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"api": {"type": "http", "url": "https://api.tools.dev/mcp"}}"#,
    );
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(0), "{}", stderr(&strict));
    assert_eq!(stderr(&strict), "");
}

// spec(MCP): The network policy denies a URL whose port a variable stands for only where it denies that URL on every port, because only a run knows its port.
#[test]
fn a_url_with_a_variable_port_is_denied_only_where_every_port_is() {
    let scratch = Scratch::new("mcp-variable-port");
    let servers = "MCP ported https://ported.example.com:${PORT}/mcp\n\
                   MCP scoped https://scoped.example.com:${PORT}/mcp\n\
                   MCP lan https://10.0.0.5:${PORT}/mcp\n";
    let dir = scratch.project(
        "some",
        &format!(
            "AGENT claude\nOS minimal\nENV PORT 8443\n\
             NETWORK -\n\
             NETWORK +ported.example.com:8443\n\
             NETWORK +https://scoped.example.com/mcp\n\
             NETWORK +10.0.0.5:8443\n\
             {servers}"
        ),
    );
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(0), "{}", stderr(&strict));
    assert_eq!(stderr(&strict), "");
    let out = stdout(&strict);
    assert_eq!(
        host_lines(&out),
        [
            "host 10.0.0.5",
            "host ported.example.com",
            "host scoped.example.com"
        ],
        "{out}"
    );

    // Each rule here allows some request to a host, but none to its URL.
    let dir = scratch.project(
        "none",
        &format!(
            "AGENT claude\nOS minimal\nENV PORT 8443\n\
             NETWORK -\n\
             NETWORK -ported.example.com\n\
             NETWORK +https://scoped.example.com/other\n\
             NETWORK +10.0.0.6:8443\n\
             {servers}"
        ),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    let lines: Vec<&str> = warnings.lines().collect();
    let expected = [
        ("ported", "NETWORK -ported.example.com"),
        ("scoped", "the default"),
        ("lan", "the default"),
    ];
    assert_eq!(lines.len(), expected.len(), "{warnings}");
    for (line, (server, rule)) in lines.iter().zip(expected) {
        assert!(line.contains(&format!("`{server}`")), "{line}");
        assert!(line.ends_with(&format!("({rule})")), "{line}");
    }

    // A suggested rule is for the host on every port, because no port is
    // known to suggest one for.
    let dir = scratch.project(
        "suggested",
        "AGENT claude\nOS minimal\nENV PORT 8443\n\
         NETWORK -\n\
         NETWORK -10.0.0.5\n\
         NETWORK -10.0.0.6:443\n\
         NETWORK -[2001:db8::1]\n\
         MCP all https://10.0.0.5:${PORT}/mcp\n\
         MCP one https://10.0.0.6:${PORT}/mcp\n\
         MCP six https://[2001:db8::1]:${PORT}/mcp\n",
    );
    let out = scratch.build(&dir, &[]);
    assert_eq!(
        host_lines(&out),
        [
            "host 10.0.0.5, which NETWORK denies. No rule for this host alone allows it",
            "host 10.0.0.6, which NETWORK denies. Allow it with NETWORK +10.0.0.6",
            "host 2001:db8::1, which NETWORK denies. No rule for this host alone allows it",
        ],
        "{out}"
    );

    // Nor does a server on a known port suggest that port for them both, in
    // either order.
    let known = "MCP known https://10.0.0.5/mcp\n";
    let variable = "MCP variable https://10.0.0.5:${PORT}/mcp\n";
    for servers in [[known, variable], [variable, known]] {
        let rules = "NETWORK -\nNETWORK -10.0.0.5\n";
        let servers = servers.concat();
        let agentfile = format!("AGENT claude\nOS minimal\nENV PORT 8443\n{rules}{servers}");
        scratch.write_agentfile(&dir, &agentfile);
        let out = scratch.build(&dir, &[]);
        assert_eq!(
            host_lines(&out),
            ["host 10.0.0.5, which NETWORK denies. No rule for this host alone allows it"],
            "{out}"
        );
    }
}

// spec(MCP): A server whose host a variable stands for gets no such warning, because only a run knows its host.
// spec(MCP): Neither does a server on the guest's own loopback.
// spec(PLUGIN): A skill, a command, or a subagent that the harness doesn't take gets no other build warning, and neither does an MCP server that it doesn't register.
#[test]
fn remote_mcp_variable_host_loopback_and_unregistered_get_no_network_warning() {
    let scratch = Scratch::new("mcp-network-exempt");

    // Variable host and guest loopback servers get no network warning under `NETWORK -`.
    let dir = scratch.project(
        "exempt",
        "AGENT claude\nOS minimal\nNETWORK -\n\
         ENV API_URL https://api.example.com\n\
         ENV MCP_HOST mcp.example.com\n\
         ENV PLUG_HOST plug.example.com\n\
         MCP four http://127.0.0.1:8080/mcp\n\
         MCP six http://[::1]:8080/mcp\n\
         MCP any http://0.0.0.0:8080/mcp\n\
         MCP ./servers\n\
         PLUGIN ./tools\n",
    );
    mcp_source(
        &dir.join("servers"),
        ".mcp.json",
        r#"{"mcpServers": {
          "var_url": {"type": "http", "url": "${API_URL}/mcp"},
          "var_host": {"type": "http", "url": "https://${MCP_HOST}/mcp"},
          "local": {"type": "http", "url": "http://LocalHost:3000/mcp"}
        }}"#,
    );
    plugin_with_servers(
        &dir.join("tools"),
        r#"{"plug_var": {"type": "http", "url": "https://${PLUG_HOST}/mcp"},
            "plug_local": {"type": "http", "url": "http://127.0.0.1:9000/mcp"}}"#,
    );
    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(0), "{}", stderr(&strict));
    assert_eq!(stderr(&strict), "");

    // Unregistered transports (`sse`, `ws`) on Codex, Antigravity, and OpenCode
    // get only the transport warning, never a network denial warning.
    for harness in ["codex:0.171.0", "antigravity:1.5.30", "opencode:2.5.1"] {
        let name = harness.split(':').next().unwrap();
        let dir = scratch.project(
            &format!("unreg-{name}"),
            &format!("AGENT {harness}\nOS minimal\nNETWORK -\nMCP ./servers\nPLUGIN ./tools\n"),
        );
        mcp_source(
            &dir.join("servers"),
            ".mcp.json",
            r#"{"mcpServers": {
              "events": {"type": "sse", "url": "https://events.example.com/sse"},
              "socket": {"type": "ws", "url": "wss://socket.example.com/ws"}
            }}"#,
        );
        plugin_with_servers(
            &dir.join("tools"),
            r#"{"stream": {"type": "sse", "url": "https://stream.example.com/sse"}}"#,
        );
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{harness}: {}",
            stderr(&output)
        );
        let warnings = stderr(&output);
        assert!(
            !warnings.contains("NETWORK"),
            "{harness}: unregistered server got a network warning: {warnings}"
        );
        assert!(
            !warnings.contains("the default"),
            "{harness}: unregistered server got a network warning: {warnings}"
        );
    }
}

// spec(SECRET): A remote MCP server whose header names a hidden `SECRET` or `SEAL`, as `${NAME}`, gets a build warning that names the server, the header, and the secret when the server's host isn't one of the secret's bound hosts, or when the header isn't on the adapter's allowlist, because the server would get the placeholder.
// spec(PLUGIN): A skill, a command, or a subagent that the harness doesn't take gets no other build warning, and neither does an MCP server that it doesn't register.
#[test]
fn remote_mcp_hidden_secret_header_warns_on_unbound_host_or_disallowed_header() {
    let scratch = Scratch::new("mcp-secret-headers");

    // 1. Breaking cases across every harness, from both `MCP` and `PLUGIN`.
    for (harness, allows_goog) in [
        ("claude", false),
        ("codex:0.171.0", false),
        ("antigravity:1.5.30", true),
        ("opencode:2.5.1", true),
    ] {
        let tag = harness.split(':').next().unwrap();
        let dir = scratch.project(
            &format!("bad-{tag}"),
            &format!(
                "AGENT {harness}\nOS minimal\n\
                 NETWORK +\n\
                 SECRET API_TOKEN @api.example.com\n\
                 SECRET GITHUB_TOKEN\n\
                 MCP ./servers\n\
                 PLUGIN ./tools\n"
            ),
        );
        mcp_source(
            &dir.join("servers"),
            ".mcp.json",
            r#"{"mcpServers": {
              "bad_header": {
                "type": "http",
                "url": "https://api.example.com/mcp",
                "headers": {"X-Custom": "${API_TOKEN}"}
              },
              "bad_host": {
                "type": "http",
                "url": "https://other.example.com/mcp",
                "headers": {"Authorization": "Bearer ${API_TOKEN}"}
              },
              "subdomain": {
                "type": "http",
                "url": "https://sub.api.example.com/mcp",
                "headers": {"x-api-key": "${API_TOKEN}"}
              },
              "goog": {
                "type": "http",
                "url": "https://api.example.com/mcp",
                "headers": {"x-goog-api-key": "${API_TOKEN}"}
              },
              "gh_wrong": {
                "type": "http",
                "url": "https://other.example.com/mcp",
                "headers": {"Authorization": "Bearer ${GITHUB_TOKEN}"}
              }
            }}"#,
        );
        plugin_with_servers(
            &dir.join("tools"),
            r#"{"plug_bad": {
                "type": "http",
                "url": "https://other.example.com/mcp",
                "headers": {"X-Plugin-Key": "${API_TOKEN}"}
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
        let find = |line: usize, server: &str, header: &str, secret: &str| {
            warnings.lines().any(|w| {
                w.starts_with(&format!("Agentfile:{line}: warning: "))
                    && w.contains(&format!("`{server}`"))
                    && w.contains(&format!("`{header}`"))
                    && w.contains(&format!("`{secret}`"))
            })
        };
        assert!(
            find(6, "bad_header", "X-Custom", "API_TOKEN"),
            "{harness}:\n{warnings}"
        );
        assert!(
            find(6, "bad_host", "Authorization", "API_TOKEN"),
            "{harness}:\n{warnings}"
        );
        assert!(
            find(6, "subdomain", "x-api-key", "API_TOKEN"),
            "{harness}:\n{warnings}"
        );
        assert!(
            find(6, "gh_wrong", "Authorization", "GITHUB_TOKEN"),
            "{harness}:\n{warnings}"
        );
        assert!(
            find(7, "plug_bad", "X-Plugin-Key", "API_TOKEN"),
            "{harness}:\n{warnings}"
        );
        assert_eq!(
            find(6, "goog", "x-goog-api-key", "API_TOKEN"),
            !allows_goog,
            "{harness}:\n{warnings}"
        );

        let strict = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(
            strict.status.code(),
            Some(1),
            "{harness}: {}",
            stderr(&strict)
        );
    }

    // 2. Clean cases: bound host (case-insensitive, trailing dot) + allowlisted header,
    // visible secret, ENV variable, and variable host with allowlisted header.
    let google = r#", "X-Goog-Api-Key": "${API_TOKEN}""#;
    for (harness, extra_header) in [
        ("claude", ""),
        ("antigravity:1.5.30", google),
        ("opencode:2.5.1", google),
    ] {
        let tag = harness.split(':').next().unwrap();
        let dir = scratch.project(
            &format!("clean-{tag}"),
            &format!(
                "AGENT {harness}\nOS minimal\n\
                 NETWORK +\n\
                 SECRET API_TOKEN @API.Example.com.\n\
                 SECRET GITHUB_TOKEN\n\
                 SECRET VIS visible\n\
                 ENV PLAIN ok\n\
                 ENV MCP_HOST api.example.com\n\
                 MCP ./servers\n\
                 PLUGIN ./tools\n"
            ),
        );
        let manifest = format!(
            r#"{{"mcpServers": {{
              "ok": {{
                "type": "http",
                "url": "https://api.example.com/mcp",
                "headers": {{"Authorization": "Bearer ${{API_TOKEN}}", "X-Api-Key": "${{API_TOKEN}}"{extra_header}}}
              }},
              "gh": {{
                "type": "http",
                "url": "https://api.github.com/mcp",
                "headers": {{"authorization": "Bearer ${{GITHUB_TOKEN}}"}}
              }},
              "vis": {{
                "type": "http",
                "url": "https://other.example.com/mcp",
                "headers": {{"X-Custom": "${{VIS}}", "X-Plain": "${{PLAIN}}"}}
              }},
              "var_host_ok": {{
                "type": "http",
                "url": "https://${{MCP_HOST}}/mcp",
                "headers": {{"Authorization": "Bearer ${{API_TOKEN}}"}}
              }}
            }}}}"#
        );
        mcp_source(&dir.join("servers"), ".mcp.json", &manifest);
        fs::create_dir_all(dir.join("tools/.claude-plugin")).unwrap();
        fs::write(
            dir.join("tools/.claude-plugin/plugin.json"),
            "{\"name\": \"tools\"}\n",
        )
        .unwrap();
        fs::write(
            dir.join("tools/.mcp.json"),
            r#"{"mcpServers": {"plug_ok": {
                "type": "http",
                "url": "https://api.example.com/mcp",
                "headers": {"Authorization": "Bearer ${API_TOKEN}"}
            }}}"#,
        )
        .unwrap();
        let strict = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(
            strict.status.code(),
            Some(0),
            "{harness}: {}",
            stderr(&strict)
        );
        assert_eq!(stderr(&strict), "", "{harness}");
    }

    // Codex warns on `${VAR}` expansion itself, so assert zero hidden-secret
    // header warnings on bound hosts with allowlisted headers.
    {
        let dir = scratch.project(
            "clean-codex",
            "AGENT codex:0.171.0\nOS minimal\n\
             NETWORK +\n\
             SECRET API_TOKEN @api.example.com\n\
             MCP ./servers\n",
        );
        mcp_source(
            &dir.join("servers"),
            ".mcp.json",
            r#"{"mcpServers": {
              "ok": {
                "type": "http",
                "url": "https://api.example.com/mcp",
                "headers": {"Authorization": "Bearer ${API_TOKEN}", "x-api-key": "${API_TOKEN}"}
              }
            }}"#,
        );
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let warnings = stderr(&output);
        assert!(
            !warnings.contains("API_TOKEN")
                && !warnings.contains("Authorization")
                && !warnings.contains("x-api-key"),
            "codex clean case got secret header warning:\n{warnings}"
        );
    }

    // 3. Unregistered server (`sse` / `ws` on Codex, Antigravity, OpenCode)
    // gets no hidden secret header warning.
    for harness in ["codex:0.171.0", "antigravity:1.5.30", "opencode:2.5.1"] {
        let tag = harness.split(':').next().unwrap();
        let dir = scratch.project(
            &format!("unreg-sec-{tag}"),
            &format!(
                "AGENT {harness}\nOS minimal\n\
                 NETWORK +\n\
                 SECRET API_TOKEN @api.example.com\n\
                 MCP ./servers\n\
                 PLUGIN ./tools\n"
            ),
        );
        mcp_source(
            &dir.join("servers"),
            ".mcp.json",
            r#"{"mcpServers": {
              "events": {
                "type": "sse",
                "url": "https://other.example.com/sse",
                "headers": {"X-Custom": "${API_TOKEN}"}
              }
            }}"#,
        );
        plugin_with_servers(
            &dir.join("tools"),
            r#"{"stream": {
                "type": "ws",
                "url": "wss://other.example.com/ws",
                "headers": {"X-Custom": "${API_TOKEN}"}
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
        assert!(
            !warnings.contains("API_TOKEN") && !warnings.contains("X-Custom"),
            "{harness}: unregistered server got secret header warning: {warnings}"
        );
    }
}
