use super::*;

// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
#[test]
fn env_cannot_set_what_the_adapter_sets_or_a_sign_in_name() {
    let scratch = Scratch::new("env-reserved");
    for (agent, key) in [
        ("claude", "CLAUDE_CONFIG_DIR"),
        ("claude", "SSL_CERT_FILE"),
        ("claude", "NODE_EXTRA_CA_CERTS"),
        ("claude", "ANTHROPIC_API_KEY"),
        ("claude", "CLAUDE_CODE_OAUTH_TOKEN"),
        ("claude", "ANTHROPIC_CUSTOM_HEADERS"),
        ("codex", "GIT_SSL_CAINFO"),
        ("codex", "OPENAI_API_KEY"),
        ("codex", "CODEX_API_KEY"),
    ] {
        let dir = scratch.project(
            &format!("{agent}-{key}"),
            &format!("AGENT {agent}\nOS minimal\nENV OK 1\nENV {key} x\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{agent} {key}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:4: "), "{message}");
        assert!(message.contains(&format!("`{key}`")), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
#[test]
fn only_the_desktop_tier_keeps_the_display_variables() {
    let scratch = Scratch::new("display-reserved");
    common::seed_os_layers(&scratch.store());
    // An Agentfile with no `OS` is in the `desktop` tier.
    for (at, (os, line, key)) in [
        ("OS desktop", "ENV WAYLAND_DISPLAY x", "WAYLAND_DISPLAY"),
        ("OS desktop", "ENV XDG_RUNTIME_DIR x", "XDG_RUNTIME_DIR"),
        ("OS desktop", "ENV DISPLAY x", "DISPLAY"),
        ("OS desktop", "SECRET DISPLAY visible", "DISPLAY"),
        ("OS desktop", "SEAL DISPLAY visible", "DISPLAY"),
        ("", "ENV DISPLAY x", "DISPLAY"),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = scratch.project(
            &format!("desktop-{at}"),
            &format!("AGENT claude\n{os}\nENV OK 1\n{line}\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{os} {line}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:4: "), "{message}");
        assert!(message.contains(&format!("`{key}`")), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    // `ap` sets none of them in the other tiers.
    for os in ["minimal", "standard"] {
        let dir = scratch.project(os, &format!("AGENT claude\nOS {os}\nENV DISPLAY :1\n"));
        scratch.build(&dir, &[]);
    }
}

// spec(SECRET): A bound host that is one of the harness's own hosts is an error.
// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
// spec(SECRET): A bound host matches in any case, with or without a final dot.
#[test]
fn a_secret_cannot_bind_a_harness_host_or_use_a_sign_in_name() {
    let scratch = Scratch::new("secret-reserved");
    for (agent, line, named) in [
        (
            "claude",
            "SECRET MINE @api.anthropic.com",
            "api.anthropic.com",
        ),
        (
            "claude",
            "SECRET MINE @API.Anthropic.com.",
            "API.Anthropic.com.",
        ),
        (
            "claude",
            "SECRET MINE @Api.Anthropic.Com",
            "Api.Anthropic.Com",
        ),
        (
            "claude",
            "SECRET MINE @platform.claude.com visible",
            "platform.claude.com",
        ),
        ("claude", "SECRET ANTHROPIC_API_KEY", "ANTHROPIC_API_KEY"),
        (
            "claude",
            "SECRET ANTHROPIC_AUTH_TOKEN @example.com",
            "ANTHROPIC_AUTH_TOKEN",
        ),
        ("codex", "SECRET MINE @chatgpt.com", "chatgpt.com"),
        ("codex", "SECRET OPENAI_API_KEY", "OPENAI_API_KEY"),
        (
            "codex",
            "SECRET CODEX_ACCESS_TOKEN visible",
            "CODEX_ACCESS_TOKEN",
        ),
    ] {
        let dir = scratch.project(
            &format!("{agent}-{named}"),
            &format!("AGENT {agent}\nOS minimal\nSECRET OK @example.com\n{line}\nNETWORK +\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{agent} {line}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:4: "), "{message}");
        assert!(message.contains(&format!("`{named}`")), "{message}");
        assert!(message.contains("`AUTH`"), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(NETWORK): Names match in any case, with or without a final dot.
#[test]
fn a_rule_allows_a_bound_host_with_a_final_dot() {
    let scratch = Scratch::new("final-dot");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nNETWORK -\nNETWORK +github.com\n\
         SECRET GH_TOKEN @github.com. @API.GitHub.com.\n",
    );
    scratch.build(&dir, &[]);
    assert_eq!(scratch.agents().list().unwrap().agents.len(), 1);
}

// spec(SECRET): A bound host that `NETWORK` denies is an error.
#[test]
fn a_denied_bound_host_with_a_final_dot_suggests_a_rule_that_parses() {
    let scratch = Scratch::new("final-dot-denied");
    let agentfile = "AGENT claude\nOS minimal\nNETWORK -\nSECRET X @github.com.\n";
    let dir = scratch.project("notes", agentfile);
    let output = scratch.ap(&dir, &["build", "-t", "notes"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    let rule = message
        .split_once("`NETWORK +")
        .and_then(|(_, after)| after.split_once('`'))
        .map(|(host, _)| format!("NETWORK +{host}"))
        .unwrap_or_else(|| panic!("no rule in {message}"));
    assert_eq!(rule, "NETWORK +github.com", "{message}");
    let dir = scratch.project("allowed", &format!("{agentfile}{rule}\n"));
    scratch.build(&dir, &[]);
    assert_eq!(scratch.agents().list().unwrap().agents.len(), 1);
}

// spec(SECRET): Any other bound host, such as `@.`, `@a..com`, `@-a.com`, `@1.2.3`, or a name with a label longer than 63 characters, is an error.
#[test]
fn a_bound_host_with_an_empty_label_is_an_error() {
    let scratch = Scratch::new("empty-label");
    for host in [".", "..", "a..com", ".com"] {
        let dir = scratch.project(
            &format!("x{}", host.replace('.', "d")),
            &format!("AGENT claude\nOS minimal\nSECRET X @{host}\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{host}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        assert!(message.contains(&format!("`@{host}`")), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
#[test]
fn env_cannot_set_what_every_run_sets() {
    let scratch = Scratch::new("env-run-set");
    for (agent, key) in [("claude", "HOME"), ("claude", "USER"), ("codex", "LOGNAME")] {
        let dir = scratch.project(
            &format!("{agent}-{key}"),
            &format!("AGENT {agent}\nOS minimal\nENV OK 1\nENV {key} x\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{agent} {key}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:4: "), "{message}");
        assert!(message.contains(&format!("`{key}`")), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
#[test]
fn a_secret_cannot_use_a_name_ap_or_the_adapter_sets() {
    let scratch = Scratch::new("secret-set");
    for (agent, line, named) in [
        ("claude", "SECRET HOME @example.com", "HOME"),
        ("claude", "SECRET USER visible", "USER"),
        ("codex", "SECRET LOGNAME visible", "LOGNAME"),
        (
            "claude",
            "SECRET CLAUDE_CONFIG_DIR @example.com",
            "CLAUDE_CONFIG_DIR",
        ),
        ("claude", "SECRET SSL_CERT_FILE visible", "SSL_CERT_FILE"),
        (
            "codex",
            "SECRET GIT_SSL_CAINFO @example.com",
            "GIT_SSL_CAINFO",
        ),
    ] {
        let dir = scratch.project(
            &format!("{agent}-{named}"),
            &format!("AGENT {agent}\nOS minimal\nSECRET OK @example.com\n{line}\nNETWORK +\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{agent} {line}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:4: "), "{message}");
        assert!(message.contains(&format!("`{named}`")), "{message}");
        assert!(message.contains("`SECRET`"), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
// spec(SECRET): A bound host that is one of the harness's own hosts is an error.
#[test]
fn a_seal_cannot_use_a_reserved_name_or_bind_a_harness_host() {
    let scratch = Scratch::new("seal-reserved");
    for (agent, line, named, says) in [
        ("claude", "SEAL HOME @example.com", "HOME", "`SEAL`"),
        ("codex", "SEAL LOGNAME visible", "LOGNAME", "`SEAL`"),
        (
            "claude",
            "SEAL SSL_CERT_FILE visible",
            "SSL_CERT_FILE",
            "`SEAL`",
        ),
        (
            "claude",
            "SEAL ANTHROPIC_API_KEY",
            "ANTHROPIC_API_KEY",
            "`SEAL`. Use `AUTH`",
        ),
        (
            "codex",
            "SEAL CODEX_ACCESS_TOKEN visible",
            "CODEX_ACCESS_TOKEN",
            "`SEAL`. Use `AUTH`",
        ),
        (
            "claude",
            "SEAL MINE @api.anthropic.com",
            "api.anthropic.com",
            "`AUTH`",
        ),
        ("codex", "SEAL MINE @chatgpt.com", "chatgpt.com", "`AUTH`"),
    ] {
        let dir = scratch.project(
            &format!("{agent}-{named}"),
            &format!("AGENT {agent}\nOS minimal\nSEAL OK @example.com\n{line}\nNETWORK +\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{agent} {line}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        assert!(message.starts_with("Agentfile:4: "), "{message}");
        assert!(message.contains(&format!("`{named}`")), "{message}");
        assert!(message.contains(says), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(Overview): `ap build` reports every error it can find in the Agentfile itself.
#[test]
fn a_reserved_name_is_reported_with_other_errors() {
    let scratch = Scratch::new("reserved-with-others");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nENV ANTHROPIC_API_KEY x\nNOPE x\n",
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    assert!(lines[0].starts_with("Agentfile:3: "), "{message}");
    assert!(lines[1].starts_with("Agentfile:4: "), "{message}");
}

// spec(NETWORK): **Harness hosts are never decrypted for a rule.** A rule set that would need it, such as a URL rule for a harness host or `-console.anthropic.com` under `+anthropic.com`, is a build error, because those connections can carry your subscription sign-in.
#[test]
fn a_rule_that_would_decrypt_a_harness_host_fails_the_build() {
    let scratch = Scratch::new("decrypt-harness");
    for (agent, rules, rule, named) in [
        (
            "claude",
            "NETWORK +https://api.anthropic.com/v1/messages",
            "+https://api.anthropic.com/v1/messages",
            "api.anthropic.com",
        ),
        (
            "claude",
            "NETWORK +anthropic.com\nNETWORK -console.anthropic.com",
            "-console.anthropic.com",
            "api.anthropic.com",
        ),
        (
            "codex:0.169.0",
            "NETWORK -https://chatgpt.com/backend-api",
            "-https://chatgpt.com/backend-api",
            "chatgpt.com",
        ),
        (
            "codex:0.169.0",
            "NETWORK +openai.com\nNETWORK -https://platform.openai.com/docs",
            "-https://platform.openai.com/docs",
            "api.openai.com",
        ),
    ] {
        let dir = scratch.project(
            &format!("{}-{named}", agent.replace(':', "-")),
            &format!("AGENT {agent}\nOS minimal\nNETWORK +example.com\n{rules}\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{agent} {rules}");
        let message = stderr(&output);
        assert_eq!(message.lines().count(), 1, "{message}");
        let at = 3 + rules.lines().count();
        assert!(
            message.starts_with(&format!("Agentfile:{at}: ")),
            "{message}"
        );
        assert!(message.contains(&format!("`{rule}`")), "{message}");
        assert!(message.contains(&format!("`{named}`")), "{message}");
        assert!(message.contains("subscription sign-in"), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(NETWORK): **Harness hosts are never decrypted for a rule.** A rule set that would need it, such as a URL rule for a harness host or `-console.anthropic.com` under `+anthropic.com`, is a build error, because those connections can carry your subscription sign-in.
#[test]
fn the_same_rules_on_another_harnesss_hosts_build() {
    let scratch = Scratch::new("decrypt-other");
    for (agent, rules) in [
        (
            "codex:0.169.0",
            "NETWORK +https://api.anthropic.com/v1/messages",
        ),
        (
            "codex:0.169.0",
            "NETWORK +anthropic.com\nNETWORK -console.anthropic.com",
        ),
        ("claude", "NETWORK -https://chatgpt.com/backend-api"),
        (
            "claude",
            "NETWORK +openai.com\nNETWORK -https://platform.openai.com/docs",
        ),
        // The harness's own hosts are denied, so nothing decrypts them.
        (
            "claude",
            "NETWORK +anthropic.com\nNETWORK -api.anthropic.com\nNETWORK -console.anthropic.com",
        ),
    ] {
        let dir = scratch.project(
            &format!("{}-{}", agent.replace(':', "-"), rules.len()),
            &format!("AGENT {agent}\nOS minimal\n{rules}\n"),
        );
        let output = scratch.ap(&dir, &["build", "-t", "notes", "--replace"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{agent} {rules}: {}",
            stderr(&output)
        );
    }
}
