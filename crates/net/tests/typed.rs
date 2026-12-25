//! The rules that `ap run --network` adds for one run, merged with the
//! Agentfile's, by the command line under NETWORK in SPEC.md.

use std::net::IpAddr;

use agentfile::{Error, Instruction, Network, Scheme, Sign, parse, with_typed_network};
use net::{Connection, Request, decide};

/// The Agentfile's `lines`, after an `AGENT` line, with `typed` from the
/// command line.
fn merged(lines: &str, typed: &[&str]) -> Result<Vec<Instruction>, Vec<Error>> {
    let instructions = parse(&format!("AGENT claude\n{lines}")).unwrap();
    let typed: Vec<String> = typed.iter().map(|rule| rule.to_string()).collect();
    with_typed_network(&instructions, &typed)
}

/// The sign a connection to `name` on port 443 gets under the merged rules.
fn sign(lines: &str, typed: &[&str], name: &str) -> Sign {
    let merged = merged(lines, typed).unwrap_or_else(|errors| panic!("{errors:?}"));
    let network = Network::read(&merged).unwrap();
    let connection = Connection {
        name: Some(name),
        address: "192.0.2.1".parse::<IpAddr>().unwrap(),
        port: 443,
        request: None,
        on_your_host: false,
    };
    decide(&network.rules, network.default, &connection).sign
}

/// The sign an HTTPS request for `target` on `example.com` gets under the
/// merged rules.
fn request_sign(lines: &str, typed: &[&str], target: &str) -> Sign {
    let merged = merged(lines, typed).unwrap_or_else(|errors| panic!("{errors:?}"));
    let network = Network::read(&merged).unwrap();
    let connection = Connection {
        name: Some("example.com"),
        address: "192.0.2.1".parse::<IpAddr>().unwrap(),
        port: 443,
        request: Some(Request {
            scheme: Scheme::Https,
            target,
        }),
        on_your_host: false,
    };
    decide(&network.rules, network.default, &connection).sign
}

/// The messages of the errors the merge returns.
fn refused(lines: &str, typed: &[&str]) -> Vec<String> {
    let errors = merged(lines, typed).expect_err("the merged rules were accepted");
    errors.into_iter().map(|error| error.message).collect()
}

// spec(NETWORK): **Command line.** `ap run --network=<rule>` adds rules for a single run.
#[test]
fn a_typed_rule_adds_to_the_agentfile_s_rules() {
    let lines = "NETWORK -\nNETWORK +kagi.com\n";
    assert_eq!(sign(lines, &[], "example.com"), Sign::Deny);
    assert_eq!(sign(lines, &["+example.com"], "example.com"), Sign::Allow);
    // The Agentfile's own rules still apply.
    assert_eq!(sign(lines, &["+example.com"], "kagi.com"), Sign::Allow);
    assert_eq!(sign(lines, &["+example.com"], "other.net"), Sign::Deny);
}

// spec(NETWORK): A bare rule on the command line replaces the Agentfile's default, and command-line rules win ties against Agentfile rules.
#[test]
fn a_typed_bare_rule_replaces_the_default() {
    assert_eq!(sign("NETWORK -\n", &["+"], "example.com"), Sign::Allow);
    assert_eq!(sign("NETWORK +\n", &["-"], "example.com"), Sign::Deny);
    assert_eq!(sign("", &["no"], "example.com"), Sign::Deny);
    // The Agentfile's rules still beat the new default.
    assert_eq!(
        sign("NETWORK -\nNETWORK -evil.net\n", &["+"], "evil.net"),
        Sign::Deny
    );
}

// spec(NETWORK): A bare rule on the command line replaces the Agentfile's default, and command-line rules win ties against Agentfile rules.
#[test]
fn a_typed_rule_wins_a_tie_against_an_agentfile_rule() {
    assert_eq!(
        sign(
            "NETWORK +\nNETWORK +example.com\n",
            &["-example.com"],
            "example.com"
        ),
        Sign::Deny
    );
    // Two equally specific rules in the Agentfile would deny, so this one
    // shows the typed rule winning, not deny winning.
    assert_eq!(
        sign(
            "NETWORK -\nNETWORK -example.com\n",
            &["+example.com"],
            "example.com"
        ),
        Sign::Allow
    );
    assert_eq!(
        sign(
            "NETWORK -\nNETWORK -192.0.2.0/24\n",
            &["+192.0.2.0/24"],
            "x.org"
        ),
        Sign::Allow
    );
    // An IPv4 rule ties with the same block written IPv4-mapped.
    assert_eq!(
        sign(
            "NETWORK -\nNETWORK -192.0.2.0/24\n",
            &["+[::ffff:192.0.2.0]/120"],
            "x.org"
        ),
        Sign::Allow
    );
    // A more specific Agentfile rule still beats a typed one.
    assert_eq!(
        sign(
            "NETWORK -\nNETWORK -api.example.com\n",
            &["+example.com"],
            "api.example.com"
        ),
        Sign::Deny
    );
    // A rule for another port is no tie.
    assert_eq!(
        sign(
            "NETWORK -\nNETWORK +example.com:443\n",
            &["-example.com"],
            "example.com"
        ),
        Sign::Allow
    );
    // A URL rule ties with one whose path normalizes the same. As above,
    // the typed rule allows, because a tie in the Agentfile would deny.
    for (agentfile, typed) in [
        ("https://example.com/%7Euser", "https://example.com/~user"),
        ("https://example.com/~user", "https://example.com/%7euser"),
        ("https://example.com/a%3ab", "https://example.com/a%3Ab"),
    ] {
        let lines = format!("NETWORK -\nNETWORK -{agentfile}\n");
        let target = typed.strip_prefix("https://example.com").unwrap();
        assert_eq!(
            request_sign(&lines, &[&format!("+{typed}")], &format!("{target}/x")),
            Sign::Allow,
            "{lines:?} {typed}"
        );
    }
    // One that escapes the path another way is no tie, so each rule decides
    // the requests that write the path as it does.
    for (agentfile, typed) in [("/@private", "/%40private"), ("/%40private", "/@private")] {
        let lines = format!("NETWORK +example.com\nNETWORK -https://example.com{agentfile}\n");
        let rule = format!("+https://example.com{typed}");
        let sign = |path| request_sign(&lines, &[&rule], &format!("{path}/x"));
        assert_eq!(sign(typed), Sign::Allow, "{lines:?} {rule}");
        assert_eq!(sign(agentfile), Sign::Deny, "{lines:?} {rule}");
    }
    // A URL rule with its port written is more specific, so no tie.
    assert_eq!(
        request_sign(
            "NETWORK -\nNETWORK +https://example.com:443/~user\n",
            &["-https://example.com/~user"],
            "/~user/x"
        ),
        Sign::Allow
    );
    // Typed rules that tie with each other deny, as Agentfile rules do.
    assert_eq!(
        sign(
            "NETWORK -\n",
            &["+example.com", "-example.com"],
            "example.com"
        ),
        Sign::Deny
    );
}

// spec(NETWORK): An Agentfile rule that loses a tie this way decides nothing in that run.
#[test]
fn an_agentfile_rule_that_loses_a_tie_decides_nothing() {
    let lines = "NETWORK +example.com\nNETWORK -https://example.com/@private\n";
    let typed = ["+https://example.com/@private"];
    // The typed rule doesn't match the escaped path, but the rule it replaces
    // would.
    for target in ["/@private/x", "/%40private/x"] {
        assert_eq!(request_sign(lines, &[], target), Sign::Deny, "{target}");
        assert_eq!(request_sign(lines, &typed, target), Sign::Allow, "{target}");
    }
}

// spec(NETWORK): The checks that `ap build` runs on `NETWORK` and `SECRET` rules run again on the merged rules, and a failure fails the run.
#[test]
fn the_build_checks_run_on_the_merged_rules() {
    // The bound host was allowed when the agent was built.
    let lines = "SECRET STRIPE_API_KEY @api.stripe.com\nNETWORK +\n";
    merged(lines, &[]).unwrap();
    let denied = "`NETWORK` denies `api.stripe.com`, a bound host of `STRIPE_API_KEY`";
    for typed in [&["-"][..], &["-stripe.com"], &["-api.stripe.com"]] {
        let messages = refused(lines, typed);
        assert!(
            messages.iter().any(|message| message.starts_with(denied)),
            "{typed:?}: {messages:?}"
        );
    }
    assert_eq!(
        refused("NETWORK -\n", &["+", "-"]),
        ["`--network=-` disagrees with `--network=+`"]
    );
    assert_eq!(
        refused("NETWORK -\n", &["example.com"]),
        [
            "`--network=example.com`: a `NETWORK` rule starts with `+` or `-`, but found `example.com`"
        ]
    );
    let [message] = &refused("NETWORK -\n", &["+[::1"])[..] else {
        panic!("not one error");
    };
    assert!(message.starts_with("`--network=+[::1`: "), "{message}");
}
