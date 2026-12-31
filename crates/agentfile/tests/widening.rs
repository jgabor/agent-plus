//! Which changes to an Agentfile widen its grants, by the list under SPEC.md's
//! Grants section.

use agentfile::{
    Auth, Destination, Grants, Harness, Location, NetworkRule, PathGrant, Reserved, Secret, Sign,
    Widening, parse,
};

/// Stands in for the adapters in `ap`, which own the real harness hosts.
fn adapter(harness: Harness, provider: Option<&str>) -> Reserved<'static> {
    let (key, hosts): (_, &'static [&'static str]) = match (harness, provider) {
        (Harness::Claude, _) => ("MODEL_KEY", &["model.test"]),
        (Harness::Codex, _) => ("CODEX_KEY", &["model.test", "sign-in.codex.test"]),
        (Harness::Antigravity, _) => ("GEMINI_KEY", &["generativelanguage.googleapis.com"]),
        (Harness::OpenCode, Some("model")) => ("MODEL_KEY", &["model.test"]),
        (Harness::OpenCode, Some("other")) => ("OTHER_KEY", &["other.test", "sign-in.other.test"]),
        (Harness::OpenCode, Some("other-go")) => ("OTHER_KEY", &["other.test"]),
        (Harness::OpenCode, _) => ("", &[]),
    };
    Reserved {
        key,
        hosts,
        ..Reserved::default()
    }
}

/// Resolves a host path the way a build in `/ctx` with home `/home/u` would,
/// without symlinks: relative paths land inside the build context.
fn resolve(text: &str) -> Result<Location, String> {
    let (path, outside) = if text == "." {
        ("/ctx".to_string(), false)
    } else if let Some(rest) = text.strip_prefix("./") {
        (format!("/ctx/{rest}"), false)
    } else if let Some(rest) = text.strip_prefix("~/") {
        (format!("/home/u/{rest}"), true)
    } else if text.starts_with('/') {
        (text.to_string(), true)
    } else {
        return Err(format!("{text} doesn't exist"));
    };
    Ok(Location { path, outside })
}

/// Parses `lines` after an `AGENT claude` line, and returns their grants.
fn grants_of(lines: &str) -> Grants {
    let instructions = parse(&format!("AGENT claude\n{lines}")).unwrap();
    Grants::read(&instructions, resolve).unwrap()
}

/// What `now` widens, compared with the grants approved from `approved`.
fn widened(approved: &str, now: &str) -> Vec<Widening> {
    grants_of(now).widening(&grants_of(approved), adapter)
}

/// What `now` widens, compared with `approved`, with a `NETWORK +` line
/// before each, so that `NETWORK` denies no bound host.
fn widened_open(approved: &str, now: &str) -> Vec<Widening> {
    widened(
        &format!("NETWORK +\n{approved}"),
        &format!("NETWORK +\n{now}"),
    )
}

fn host(sign: Sign, name: &str) -> NetworkRule {
    NetworkRule {
        sign,
        destination: Destination::Host {
            name: name.to_string(),
            port: None,
        },
    }
}

// spec(Grants): A build that only narrows grants does not ask, and neither does a change that touches no grant, such as a new `PLUGIN`.
#[test]
fn the_same_grants_widen_nothing() {
    let lines = "SHARE ~/notes /notes rw\nENV USER $USER\nSECRET T @a.com\n\
                 AUTH key\nNETWORK -\nNETWORK +a.com\nPOLICY +reviewer\n";
    assert_eq!(widened(lines, lines), []);
}

// spec(Grants): A build that only narrows grants does not ask, and neither does a change that touches no grant, such as a new `PLUGIN`.
#[test]
fn a_change_that_touches_no_grant_widens_nothing() {
    let approved = "NETWORK -\nPOLICY -\n";
    let now = "NETWORK -\nPOLICY -\nPLUGIN https://github.com/a/b\nMODEL opus\n\
               ADD ./src /src\nSHARE ./data /data\n";
    assert_eq!(widened(approved, now), []);
}

// spec(Grants): A grant widens when the Agentfile asks for anything in the table, other than network policy, that the approval doesn't hold, such as a new path, write access to an approved one, or a secret that becomes `visible`.
#[test]
fn a_new_host_path_outside_the_build_context_widens() {
    let approved = "SHARE ~/notes /notes\n";
    let now = "SHARE ~/notes /notes\nADD ~/.gitconfig /etc/gitconfig\n";
    assert_eq!(
        widened(approved, now),
        [Widening::Path(PathGrant {
            path: "/home/u/.gitconfig".to_string(),
            write: false,
        })]
    );
}

// spec(Grants): an approved path whose canonical location changed
#[test]
fn an_approved_path_whose_canonical_location_changed_widens() {
    let instructions = parse("AGENT claude\nSHARE ~/data /data\n").unwrap();
    let approved = Grants::read(&instructions, resolve).unwrap();
    let now = Grants::read(&instructions, |_: &str| {
        Ok(Location {
            path: "/home/u/.ssh".to_string(),
            outside: true,
        })
    })
    .unwrap();
    assert_eq!(
        now.widening(&approved, adapter),
        [Widening::Path(PathGrant {
            path: "/home/u/.ssh".to_string(),
            write: false,
        })]
    );
}

// spec(Grants): A grant widens when the Agentfile asks for anything in the table, other than network policy, that the approval doesn't hold, such as a new path, write access to an approved one, or a secret that becomes `visible`.
#[test]
fn write_access_to_a_path_that_did_not_have_it_widens() {
    assert_eq!(
        widened("SHARE ~/notes /notes\n", "SHARE ~/notes /notes rw\n"),
        [Widening::Write("/home/u/notes".to_string())]
    );
    assert_eq!(
        widened("SHARE ./out /out\n", "SHARE ./out /out rw\n"),
        [Widening::Path(PathGrant {
            path: "/ctx/out".to_string(),
            write: true,
        })]
    );
}

// spec(Grants): A build that only narrows grants does not ask, and neither does a change that touches no grant, such as a new `PLUGIN`.
#[test]
fn dropping_a_path_or_its_write_access_narrows() {
    let approved = "SHARE ~/notes /notes rw\nADD ~/.gitconfig /etc/gitconfig\n";
    assert_eq!(widened(approved, "SHARE ~/notes /notes\n"), []);
}

// spec(Grants): A grant widens when the Agentfile asks for anything in the table, other than network policy, that the approval doesn't hold, such as a new path, write access to an approved one, or a secret that becomes `visible`.
#[test]
fn a_new_host_environment_variable_widens() {
    assert_eq!(
        widened("ENV A $USER\n", "ENV A $USER\nENV B ${HOME}/x\n"),
        [Widening::Variable("HOME".to_string())]
    );
    assert_eq!(widened("ENV A $USER\nENV B $HOME\n", "ENV A $USER\n"), []);
}

// spec(Grants): A grant widens when the Agentfile asks for anything in the table, other than network policy, that the approval doesn't hold, such as a new path, write access to an approved one, or a secret that becomes `visible`.
#[test]
fn a_new_secret_widens() {
    assert_eq!(
        widened_open("", "SECRET GITHUB_TOKEN\n"),
        [Widening::Secret {
            secret: Secret {
                name: "GITHUB_TOKEN".to_string(),
                hosts: vec!["api.github.com".to_string(), "github.com".to_string()],
                visible: false,
            },
            sealed: false,
        }]
    );
    assert_eq!(
        widened("", "SEAL KEY visible\n"),
        [Widening::Secret {
            secret: Secret {
                name: "KEY".to_string(),
                hosts: Vec::new(),
                visible: true,
            },
            sealed: true,
        }]
    );
}

// spec(Grants): A grant widens when the Agentfile asks for anything in the table, other than network policy, that the approval doesn't hold, such as a new path, write access to an approved one, or a secret that becomes `visible`.
#[test]
fn a_new_bound_host_widens() {
    assert_eq!(
        widened_open("SECRET T @a.com\n", "SECRET T @a.com @b.com\n"),
        [Widening::Host {
            secret: "T".to_string(),
            host: "b.com".to_string(),
        }]
    );
    // An `@<host>` list replaces the adapter's defaults, so dropping it
    // brings them back.
    assert_eq!(
        widened_open("SECRET GITHUB_TOKEN @github.com\n", "SECRET GITHUB_TOKEN\n"),
        [Widening::Host {
            secret: "GITHUB_TOKEN".to_string(),
            host: "api.github.com".to_string(),
        }]
    );
    // A bound host matches in any case, with or without a final dot.
    assert_eq!(widened_open("SECRET T @a.com\n", "SECRET T @A.COM\n"), []);
    assert_eq!(widened_open("SECRET T @a.com\n", "SECRET T @a.com.\n"), []);
    assert_eq!(widened_open("SECRET T @A.com.\n", "SECRET T @a.COM\n"), []);
}

// spec(Grants): A grant widens when the Agentfile asks for anything in the table, other than network policy, that the approval doesn't hold, such as a new path, write access to an approved one, or a secret that becomes `visible`.
#[test]
fn a_secret_that_becomes_visible_widens() {
    assert_eq!(
        widened_open("SECRET T @a.com\n", "SECRET T @a.com visible\n"),
        [Widening::Visible("T".to_string())]
    );
}

// spec(Grants): moving a secret from `SECRET` to `SEAL`
#[test]
fn a_secret_that_moves_from_secret_to_seal_widens() {
    assert_eq!(
        widened_open("SECRET T @a.com\n", "SEAL T @a.com\n"),
        [Widening::Sealed("T".to_string())]
    );
}

// spec(Grants): A build that only narrows grants does not ask, and neither does a change that touches no grant, such as a new `PLUGIN`.
#[test]
fn a_secret_that_narrows_widens_nothing() {
    let approved = "SECRET T @a.com @b.com visible\nSEAL S @c.com\nSECRET GONE @d.com\n";
    let now = "SECRET T @a.com\nSECRET S @c.com\n";
    assert_eq!(widened_open(approved, now), []);
}

// spec(Grants): A grant widens when the Agentfile asks for anything in the table, other than network policy, that the approval doesn't hold, such as a new path, write access to an approved one, or a secret that becomes `visible`.
// spec(Grants): A later build that asks for `AUTH key` names the variable that it reads.
#[test]
fn adding_auth_key_or_token_widens() {
    let key = Widening::Key("MODEL_KEY".to_owned());
    assert_eq!(key.to_string(), "AUTH key, which reads MODEL_KEY");
    assert_eq!(widened("", "AUTH key\n"), [key]);
    assert_eq!(
        widened("AUTH login\n", "AUTH token\n"),
        [Widening::Auth(Auth::Token)]
    );
}

// spec(Grants): changing `AUTH key` to `AUTH token`, or `AUTH token` to `AUTH key`
#[test]
fn changing_auth_key_to_token_or_back_widens() {
    assert_eq!(
        widened("AUTH key\n", "AUTH token\n"),
        [Widening::Auth(Auth::Token)]
    );
    assert_eq!(
        widened("AUTH token\n", "AUTH key\n"),
        [Widening::Key("MODEL_KEY".to_owned())]
    );
}

// spec(Grants): A build that only narrows grants does not ask, and neither does a change that touches no grant, such as a new `PLUGIN`.
#[test]
fn dropping_auth_token_narrows() {
    assert_eq!(widened("AUTH token\n", "AUTH login\n"), []);
    assert_eq!(widened("AUTH token\n", ""), []);
}

// spec(Grants): removing `AUTH key`, or changing it to `AUTH login`, because the agent can then send data to the key's hosts with a key it brought itself
#[test]
fn dropping_auth_key_widens() {
    for network in ["NETWORK -\n", "NETWORK +\n"] {
        let key = format!("{network}AUTH key\n");
        for now in [network.to_string(), format!("{network}AUTH login\n")] {
            assert_eq!(widened(&key, &now), [Widening::Keyless], "{now}");
        }
    }
    assert_eq!(
        Widening::Keyless.to_string(),
        "AUTH key is gone, so the agent may use a key of its own"
    );
}

#[test]
fn a_new_allow_rule_widens() {
    assert_eq!(
        widened("NETWORK -\n", "NETWORK -\nNETWORK +github.com\n"),
        [Widening::Allow(host(Sign::Allow, "github.com"))]
    );
}

#[test]
fn removing_a_deny_rule_widens() {
    assert_eq!(
        widened("NETWORK +\nNETWORK -evil.com\n", "NETWORK +\n"),
        [Widening::Unblock(host(Sign::Deny, "evil.com"))]
    );
    // The proxy checks less without each of these rules too, and the rule
    // that went is the only one to show.
    for (rest, gone) in [
        ("NETWORK +\n", "NETWORK -https://github.com/x"),
        (
            "NETWORK -\nNETWORK +github.com\n",
            "NETWORK -gist.github.com",
        ),
    ] {
        assert_eq!(
            shown(&format!("{rest}{gone}\n"), rest),
            [format!("{gone} is gone")]
        );
    }
}

#[test]
fn changing_a_rule_widens_unless_it_only_drops_an_allow_or_adds_a_deny() {
    let approved = "NETWORK -\nNETWORK +github.com\n";
    assert_eq!(
        widened(approved, "NETWORK -\nNETWORK +github.com:22\n"),
        [Widening::Allow(NetworkRule {
            sign: Sign::Allow,
            destination: Destination::Host {
                name: "github.com".to_string(),
                port: Some(22),
            },
        })]
    );
    assert_eq!(widened(approved, "NETWORK -\nNETWORK -github.com\n"), []);
}

/// What `now` widens, compared with `approved`, each after an `AGENT` line
/// for its harness.
fn widened_with(approved: (&str, &str), now: (&str, &str)) -> Vec<Widening> {
    let grants = |(agent, lines): (&str, &str)| {
        let instructions = parse(&format!("AGENT {agent}\n{lines}")).unwrap();
        Grants::read(&instructions, resolve).unwrap()
    };
    grants(now).widening(&grants(approved), adapter)
}

// spec(Grants): any network change other than adding a `-` rule or removing a `+` rule outside the next two cases, including a change in the harness hosts that stay allowed under `NETWORK -`
#[test]
fn another_harness_under_network_deny_widens_by_its_new_hosts() {
    assert_eq!(
        widened_with(("claude", "NETWORK -\n"), ("codex", "NETWORK -\n")),
        [Widening::Harness {
            harness: Harness::Codex,
            provider: None,
            hosts: vec!["sign-in.codex.test".to_string()],
        }]
    );
}

// spec(Grants): A build that only narrows grants does not ask, and neither does a change that touches no grant, such as a new `PLUGIN`.
#[test]
fn another_version_or_a_harness_with_fewer_hosts_widens_nothing() {
    let approved = ("codex:0.169.0", "NETWORK -\n");
    assert_eq!(widened_with(approved, ("codex:0.170.0", "NETWORK -\n")), []);
    assert_eq!(widened_with(approved, ("claude", "NETWORK -\n")), []);
}

// spec(Grants): A build that only narrows grants does not ask, and neither does a change that touches no grant, such as a new `PLUGIN`.
#[test]
fn another_harness_widens_nothing_where_every_host_was_allowed() {
    let open = ("claude", "NETWORK +\n");
    assert_eq!(widened_with(open, ("codex", "NETWORK +\n")), []);
    assert_eq!(widened_with(open, ("codex", "NETWORK -\n")), []);
}

/// The harness widening when `approved`, under `AGENT claude`, changes to
/// `AGENT codex` with the same lines. Codex adds `sign-in.codex.test`.
fn codex_with(approved: &str) -> Vec<Widening> {
    widened_with(("claude", approved), ("codex", approved))
}

fn sign_in() -> Vec<Widening> {
    vec![Widening::Harness {
        harness: Harness::Codex,
        provider: None,
        hosts: vec!["sign-in.codex.test".to_string()],
    }]
}

// spec(NETWORK): It leaves out a host when an approved host rule allows it on every port and no `-` rule, such as one for IP addresses, denies a connection to it, unless it has a URL rule, a narrower `-` rule beneath a `+` rule that covers it, or a secret bound to it, so with `+api.openai.com` approved, a change to `AGENT codex` names only `auth.openai.com` and `chatgpt.com`.
// spec(NETWORK): When the approved rules allow every host that the new harness adds, the build doesn't ask.
#[test]
fn another_harness_leaves_out_a_host_that_approved_rules_allow() {
    assert_eq!(
        widened_with(("claude", "NETWORK -\n"), ("antigravity", "NETWORK -\n")),
        [Widening::Harness {
            harness: Harness::Antigravity,
            provider: None,
            hosts: vec!["generativelanguage.googleapis.com".to_string()],
        }]
    );
    assert_eq!(
        widened_with(
            (
                "claude",
                "NETWORK -\nNETWORK +generativelanguage.googleapis.com\n"
            ),
            (
                "antigravity",
                "NETWORK -\nNETWORK +generativelanguage.googleapis.com\n"
            ),
        ),
        []
    );
    assert_eq!(codex_with("NETWORK -\nNETWORK +sign-in.codex.test\n"), []);
    assert_eq!(codex_with("NETWORK -\nNETWORK +codex.test\n"), []);
    // In any case, and on a port alongside the rule for every port.
    assert_eq!(codex_with("NETWORK -\nNETWORK +Sign-In.Codex.Test\n"), []);
    let both = "NETWORK -\nNETWORK +codex.test\nNETWORK +sign-in.codex.test:443\n";
    assert_eq!(codex_with(both), []);
    // A broader `-` rule that a more specific `+` rule beats decides nothing.
    let beaten = "NETWORK -\nNETWORK -codex.test\nNETWORK +sign-in.codex.test\n";
    assert_eq!(codex_with(beaten), []);
    // An IP rule that allows decides nothing against the host rule.
    let address = "NETWORK -\nNETWORK +sign-in.codex.test\nNETWORK +10.0.0.0/8\n";
    assert_eq!(codex_with(address), []);
}

// spec(NETWORK): It leaves out a host when an approved host rule allows it on every port and no `-` rule, such as one for IP addresses, denies a connection to it, unless it has a URL rule, a narrower `-` rule beneath a `+` rule that covers it, or a secret bound to it, so with `+api.openai.com` approved, a change to `AGENT codex` names only `auth.openai.com` and `chatgpt.com`.
#[test]
fn another_harness_names_a_host_that_approved_rules_allow_only_in_part() {
    for approved in [
        "NETWORK -\nNETWORK +sign-in.codex.test:443\n",
        // IP rules alone don't make the resolver answer the name.
        "NETWORK -\nNETWORK +0.0.0.0/0\nNETWORK +[::]/0\n",
        "NETWORK -\nNETWORK +sign-in.codex.test:443\nNETWORK +0.0.0.0/0\nNETWORK +[::]/0\n",
        // The proxy denies what isn't HTTP to a host with a URL rule.
        "NETWORK -\nNETWORK +https://sign-in.codex.test/\n",
        "NETWORK -\nNETWORK +sign-in.codex.test\nNETWORK +https://sign-in.codex.test/x\n",
        // The proxy reads what a `+` rule allows when a narrower `-` rule
        // lies under it, since a client can reuse one connection for both.
        "NETWORK -\nNETWORK +codex.test\nNETWORK -other.codex.test\n",
        "NETWORK -\nNETWORK +codex.test\nNETWORK -other.codex.test\nNETWORK +sign-in.codex.test\n",
        "NETWORK -\nNETWORK +codex.test\nNETWORK -https://codex.test/x\n",
        "NETWORK -\nNETWORK +codex.test\nNETWORK -sign-in.codex.test\n",
        "NETWORK -\nNETWORK +codex.test\nNETWORK -sign-in.codex.test:80\n",
        "NETWORK -\nNETWORK +sign-in.codex.test\nNETWORK -x.sign-in.codex.test\n",
        "NETWORK -\nNETWORK +sign-in.codex.test\nNETWORK -https://sign-in.codex.test/x\n",
        "NETWORK -\nNETWORK +sign-in.codex.test\nNETWORK -10.0.0.0/8\n",
        "NETWORK -\nNETWORK +sign-in.codex.test\nNETWORK -[::]/0:22\n",
        // Equally specific rules with opposite signs deny.
        "NETWORK -\nNETWORK +sign-in.codex.test\nNETWORK -sign-in.codex.test\n",
        // A rule for a subdomain, or for another host, doesn't reach it.
        "NETWORK -\nNETWORK +x.sign-in.codex.test\n",
        "NETWORK -\nNETWORK +in.codex.test\n",
    ] {
        assert_eq!(codex_with(approved), sign_in(), "{approved}");
    }
    // The proxy reads what goes to a secret's bound host. A bound host can't
    // be a harness host, so the secret goes with the change.
    let bound = "NETWORK -\nNETWORK +sign-in.codex.test\nSECRET T @Sign-In.Codex.Test\n";
    let now = ("codex", "NETWORK -\nNETWORK +sign-in.codex.test\n");
    assert_eq!(widened_with(("claude", bound), now), sign_in());
    let sealed = bound.replace("SECRET", "SEAL");
    assert_eq!(widened_with(("claude", &sealed), now), sign_in());
    // An approval written by hand can bind a name with a final dot.
    let approved: Grants = "AGENT claude\nSECRET T @sign-in.codex.test.\nNETWORK -\n\
                            NETWORK +sign-in.codex.test\nPOLICY +\n"
        .parse()
        .unwrap();
    let instructions = parse("AGENT codex\nNETWORK -\nNETWORK +sign-in.codex.test\n").unwrap();
    let now = Grants::read(&instructions, resolve).unwrap();
    assert_eq!(now.widening(&approved, adapter), sign_in());
}

#[test]
fn an_approval_that_names_no_harness_under_network_deny_widens_by_every_host() {
    let approved: Grants = "NETWORK -\nPOLICY +\n".parse().unwrap();
    let instructions = parse("AGENT codex\nNETWORK -\n").unwrap();
    let now = Grants::read(&instructions, resolve).unwrap();
    assert_eq!(
        now.widening(&approved, adapter),
        [Widening::Harness {
            harness: Harness::Codex,
            provider: None,
            hosts: vec!["model.test".to_string(), "sign-in.codex.test".to_string()],
        }]
    );
    assert_eq!(
        now.widening(&approved, adapter)[0].to_string(),
        "AGENT codex, which may reach model.test and sign-in.codex.test"
    );
}

// spec(NETWORK under OpenCode): A build that changes `MODEL`'s provider under `NETWORK -` asks again, and names the hosts the new provider adds, as a change of harness does.
#[test]
fn another_provider_under_network_deny_widens_by_its_new_hosts() {
    let model = ("opencode", "MODEL model/a\nNETWORK -\n");
    let other = ("opencode", "MODEL other/a\nNETWORK -\n");
    let other_go = ("opencode", "MODEL other-go/a\nNETWORK -\n");
    let none = ("opencode", "NETWORK -\n");
    let hosts = ["other.test", "sign-in.other.test"].map(str::to_owned);
    let wider = [Widening::Harness {
        harness: Harness::OpenCode,
        provider: Some("other".to_owned()),
        hosts: hosts.to_vec(),
    }];
    assert_eq!(widened_with(model, other), wider);
    assert_eq!(widened_with(none, other), wider);
    assert_eq!(
        wider[0].to_string(),
        "AGENT opencode other, which may reach other.test and sign-in.other.test"
    );
    // It names only the hosts that the approved grants don't reach.
    assert_eq!(
        widened_with(other_go, other)[0].to_string(),
        "AGENT opencode other, which may reach sign-in.other.test"
    );
    // Another model of the same provider, a provider with fewer hosts, one
    // with no host, and the same host from another harness add nothing.
    let same = ("opencode", "MODEL other/b\nNETWORK -\n");
    for now in [
        same,
        other_go,
        none,
        ("opencode", "MODEL new/a\nNETWORK -\n"),
    ] {
        assert_eq!(widened_with(other, now), [], "{now:?}");
    }
    assert_eq!(widened_with(("claude", "NETWORK -\n"), model), []);
}

// spec(Grants): changing `AGENT` so that `AUTH key` reads another variable, because the agent can then send data to the first key's hosts with a key it brought itself
#[test]
fn another_harness_whose_auth_key_reads_another_variable_widens() {
    let key = Widening::Key("GEMINI_KEY".to_owned());
    // Both rules still allow `model.test`, the first key's host.
    let open = "NETWORK +\nAUTH key\n";
    assert_eq!(
        widened_with(("claude", open), ("antigravity", open)),
        std::slice::from_ref(&key)
    );
    let rule = "NETWORK -\nNETWORK +model.test\nAUTH key\n";
    let wider = widened_with(("claude", rule), ("antigravity", rule));
    assert!(matches!(wider[0], Widening::Harness { .. }), "{wider:?}");
    assert_eq!(wider[1..], [key]);
}

// spec(Grants under OpenCode): With `AUTH key` under OpenCode, a `MODEL` whose provider's key is in another variable widens a grant.
#[test]
fn a_provider_whose_key_is_in_another_variable_widens() {
    let model = ("opencode", "MODEL model/a\nNETWORK +\nAUTH key\n");
    let other = ("opencode", "MODEL other/a\nNETWORK +\nAUTH key\n");
    let other_go = ("opencode", "MODEL other-go/a\nNETWORK +\nAUTH key\n");
    let key = [Widening::Key("OTHER_KEY".to_owned())];
    assert_eq!(widened_with(model, other), key);
    assert_eq!(key[0].to_string(), "AUTH key, which reads OTHER_KEY");
    // Under `NETWORK -`, the key widens beside the hosts.
    let old = model.1.replace("NETWORK +", "NETWORK -");
    let now = other.1.replace("NETWORK +", "NETWORK -");
    let wider = widened_with(("opencode", &old), ("opencode", &now));
    assert!(matches!(wider[0], Widening::Harness { .. }), "{wider:?}");
    assert_eq!(wider[1..], key);
    // Two providers can share a variable, and so can another harness.
    assert_eq!(widened_with(other, other_go), []);
    assert_eq!(widened_with(other_go, other), []);
    let claude = ("claude", "NETWORK +\nAUTH key\n");
    assert_eq!(widened_with(claude, model), []);
    assert_eq!(widened_with(claude, other), key);
    // A new `AUTH key` names the variable too, though the approved grants
    // named its provider for the hosts.
    let without = ("opencode", "MODEL model/a\nNETWORK +\n");
    assert_eq!(widened_with(without, other), key);
    let hosts = ("opencode", "MODEL other/a\nNETWORK -\n");
    assert_eq!(
        widened_with(hosts, ("opencode", "MODEL other/a\nNETWORK -\nAUTH key\n")),
        key
    );
    // Any other method reads no provider's key.
    let token = ("claude", "NETWORK +\nAUTH token\n");
    assert_eq!(widened_with(model, token), [Widening::Auth(Auth::Token)]);
    // An approval written by hand may not say which key it was for.
    let approved: Grants = "AUTH key\nNETWORK +\nPOLICY -\n".parse().unwrap();
    let instructions = parse("AGENT opencode\nMODEL other/a\nNETWORK +\nAUTH key\n").unwrap();
    let now = Grants::read(&instructions, resolve).unwrap();
    assert_eq!(now.widening(&approved, adapter), key);
    // One that names OpenCode without a provider covers no other harness's key.
    let approved: Grants = "AGENT opencode\nAUTH key\nNETWORK +\nPOLICY -\n"
        .parse()
        .unwrap();
    let instructions = parse("AGENT codex\nNETWORK +\nAUTH key\n").unwrap();
    let now = Grants::read(&instructions, resolve).unwrap();
    assert_eq!(
        now.widening(&approved, adapter),
        [Widening::Key("CODEX_KEY".to_owned())]
    );
}

// spec(Grants under OpenCode): So does a change of `AGENT` from the one you approved, to or from OpenCode, that makes `AUTH key` read another variable, and the build names that variable.
#[test]
fn a_change_from_opencode_to_a_harness_with_another_key_widens() {
    for default in ["+", "-"] {
        let lines = format!("NETWORK {default}\nAUTH key\n");
        let model = format!("MODEL model/a\n{lines}");
        let other = format!("MODEL other/a\n{lines}");
        let key = |now: (&str, &str), old: (&str, &str)| {
            let mut wider = widened_with(old, now);
            wider.retain(|one| !matches!(one, Widening::Harness { .. }));
            wider
        };
        let reads = |name: &str| [Widening::Key(name.to_owned())];
        let (claude, codex) = (("claude", &lines[..]), ("codex", &lines[..]));
        assert_eq!(key(codex, ("opencode", &model)), reads("CODEX_KEY"));
        assert_eq!(key(claude, ("opencode", &other)), reads("MODEL_KEY"));
        assert_eq!(key(("opencode", &model), codex), reads("MODEL_KEY"));
        // Both read the same key.
        assert_eq!(key(claude, ("opencode", &model)), []);
        assert_eq!(key(("opencode", &model), claude), []);
    }
}

#[test]
fn opening_the_network_default_widens() {
    assert_eq!(widened("NETWORK -\n", "NETWORK +\n"), [Widening::Open]);
    // Without a bare rule, the default is `-`, so adding `NETWORK +` widens,
    // and a bare `-` changes nothing.
    assert_eq!(widened("", "NETWORK +\n"), [Widening::Open]);
    assert_eq!(widened("", "NETWORK -\n"), []);
    assert_eq!(widened("NETWORK -\n", ""), []);
}

/// The lines that show what `now` widens, compared with `approved`.
fn shown(approved: &str, now: &str) -> Vec<String> {
    (widened(approved, now).iter())
        .map(ToString::to_string)
        .collect()
}

// spec(Grants): removing a host's last URL rule, when the host stays allowed
#[test]
fn removing_the_last_url_rule_of_a_host_that_stays_allowed_widens() {
    let gone = "NETWORK +https://github.com/x is gone, so the proxy checks less of what goes to github.com";
    let url = "NETWORK +https://github.com/x\n";
    for (approved, now) in [
        // A host rule for the name, or for a name above it, allows it.
        ("NETWORK -\nNETWORK +github.com\n", ""),
        ("NETWORK -\nNETWORK +github.com:22\n", ""),
        // So does the default.
        ("NETWORK +\n", ""),
        // An IP rule or a `-` rule that leaves some of it allowed.
        ("NETWORK +\nNETWORK -10.0.0.0/8\n", ""),
        ("NETWORK +\nNETWORK -github.com:22\n", ""),
        // A URL rule for another host, a subdomain among them, isn't one for
        // this host.
        (
            "NETWORK +\nNETWORK +https://api.github.com/x\n",
            "NETWORK -evil.com\n",
        ),
    ] {
        let now = format!("{approved}{now}");
        assert_eq!(shown(&format!("{approved}{url}"), &now), [gone], "{now}");
    }
    // Each `+` URL rule that went is one line.
    assert_eq!(
        shown(
            &format!("NETWORK +\n{url}NETWORK +http://github.com/y\n"),
            "NETWORK +\n"
        ),
        [
            "NETWORK +http://github.com/y is gone, so the proxy checks less of what goes to github.com",
            gone
        ]
    );
}

// spec(Grants): A build that only narrows grants does not ask, and neither does a change that touches no grant, such as a new `PLUGIN`.
#[test]
fn removing_a_url_rule_narrows_when_its_host_keeps_another_or_is_denied() {
    let url = "NETWORK +https://github.com/x\n";
    for rest in [
        "NETWORK +\nNETWORK +http://github.com/y\n",
        "NETWORK +\nNETWORK -https://github.com/x/y\n",
        // Nothing allows the host any more.
        "NETWORK -\n",
        "NETWORK -\nNETWORK +api.github.com\n",
        "NETWORK +\nNETWORK -github.com\n",
        "NETWORK -\nNETWORK +10.0.0.0/8\n",
    ] {
        assert_eq!(shown(&format!("{rest}{url}"), rest), [""; 0], "{rest}");
    }
}

// spec(Grants): removing a `+` rule with a narrower `-` rule under it, when a connection that the `+` rule covered stays allowed, and the proxy no longer decrypts it for a rule
#[test]
fn removing_an_allow_rule_over_a_narrower_deny_rule_widens() {
    let broad = "NETWORK +github.com\n";
    let gone = "NETWORK +github.com is gone, so the proxy checks less of what goes to github.com or its subdomains";
    for rest in [
        // The default still allows them all, and never decrypts them.
        "NETWORK +\nNETWORK -gist.github.com\n",
        "NETWORK +\nNETWORK -gist.github.com:443\n",
        // github.com keeps a URL rule, but its subdomains have none.
        "NETWORK +\nNETWORK -https://github.com/x\n",
        // A `+` rule for another port doesn't cover the connections to 443.
        "NETWORK +\nNETWORK +github.com:22\nNETWORK -gist.github.com\n",
        // A `+` rule below the one that went has no narrower `-` rule.
        "NETWORK -\nNETWORK +api.github.com\nNETWORK -gist.github.com\n",
        // A URL rule keeps its own host decrypted, but not the names under it.
        "NETWORK -\nNETWORK +api.github.com\nNETWORK +https://api.github.com/x\nNETWORK -gist.github.com\n",
    ] {
        assert_eq!(shown(&format!("{rest}{broad}"), rest), [gone], "{rest}");
    }
    // The rule for port 22 keeps the name resolving, so the IP rule still
    // allows connections to 443.
    let by_address = "NETWORK -\nNETWORK +github.com:22\nNETWORK +140.82.112.0/20\nNETWORK -gist.github.com:443\n";
    // New `-` rules for some ports leave the others allowed.
    let rest = "NETWORK +\nNETWORK -gist.github.com\n";
    let ports = "NETWORK -github.com:1\nNETWORK -github.com:80\nNETWORK -github.com:443\n";
    assert_eq!(
        [
            shown(
                &format!("{by_address}NETWORK +github.com:443\n"),
                by_address
            ),
            shown(&format!("{rest}{broad}"), &format!("{rest}{ports}")),
        ],
        [
            [
                "NETWORK +github.com:443 is gone, so the proxy checks less of what goes to github.com or its subdomains"
            ],
            [gone],
        ]
    );
    // Your host's name, which only a `+` rule allows, meets the IP rules for
    // its loopback, so it can stay allowed where no other name does.
    let yours = "NETWORK -\nNETWORK +ap.internal\nNETWORK -x.internal\nNETWORK -0.0.0.0/0\nNETWORK -[::]/0\nNETWORK +127.0.0.1\n";
    assert_eq!(
        shown(&format!("{yours}NETWORK +internal\n"), yours),
        [
            "NETWORK +internal is gone, so the proxy checks less of what goes to internal or its subdomains"
        ]
    );
}

// spec(Grants): removing a host's last URL rule, when the host stays allowed
// spec(Grants): removing a `+` rule with a narrower `-` rule under it, when a connection that the `+` rule covered stays allowed, and the proxy no longer decrypts it for a rule
#[test]
fn a_host_that_stays_allowed_as_the_new_harness_s_own_widens() {
    let narrower = "NETWORK -x.codex.test\n";
    for (gone, rest, to) in [
        ("+https://sign-in.codex.test/x", "", "sign-in.codex.test"),
        ("+codex.test", narrower, "codex.test or its subdomains"),
    ] {
        let approved = format!("NETWORK +\n{rest}NETWORK {gone}\n");
        let now = |more: &str| {
            let now = format!("NETWORK -\n{rest}{more}");
            (widened_with(("claude", &approved), ("codex", &now)).iter())
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        let line = format!("NETWORK {gone} is gone, so the proxy checks less of what goes to {to}");
        assert_eq!(now(""), [line]);
        // A `-` rule denies a harness host too.
        assert_eq!(now("NETWORK -sign-in.codex.test\n"), [""; 0], "{gone}");
    }
}

// spec(Grants): A build that only narrows grants does not ask, and neither does a change that touches no grant, such as a new `PLUGIN`.
#[test]
fn removing_an_allow_rule_narrows_without_a_connection_that_loses_decryption() {
    let broad = "NETWORK +github.com\n";
    for rest in [
        // No `-` rule is narrower.
        "NETWORK +\n",
        "NETWORK +\nNETWORK -evil.com\n",
        "NETWORK +\nNETWORK -10.0.0.0/8\n",
        // Nothing that the rule allowed stays allowed.
        "NETWORK -\nNETWORK -gist.github.com\n",
        // A broader `+` rule has the same narrower `-` rule.
        "NETWORK +\nNETWORK +com\nNETWORK -gist.github.com\n",
        // The more specific `-` rule already denied what the rule covers.
        "NETWORK +\nNETWORK -github.com\nNETWORK -gist.github.com\n",
        // All that stays allowed is the URL rule's host, still decrypted,
        // whether that rule allows it or an IP rule does.
        "NETWORK -\nNETWORK +https://github.com/x\nNETWORK -gist.github.com\n",
        "NETWORK -\nNETWORK +https://github.com/x\nNETWORK +140.82.112.0/20\nNETWORK -gist.github.com\n",
    ] {
        assert_eq!(shown(&format!("{rest}{broad}"), rest), [""; 0], "{rest}");
    }
    // The narrower `-` rule covers another port than the rule that went.
    let ports = "NETWORK +\nNETWORK -gist.github.com:80\n";
    assert_eq!(
        shown(&format!("{ports}NETWORK +github.com:443\n"), ports),
        [""; 0]
    );
    // The IP rules deny every address on the only port that was decrypted.
    let denied =
        "NETWORK +\nNETWORK -gist.github.com:443\nNETWORK -0.0.0.0/0:443\nNETWORK -[::]/0:443\n";
    assert_eq!(
        shown(&format!("{denied}NETWORK +github.com:443\n"), denied),
        [""; 0]
    );
}

// spec(Grants): A build that only narrows grants does not ask, and neither does a change that touches no grant, such as a new `PLUGIN`.
#[test]
fn removing_allow_rules_and_adding_deny_rules_narrows() {
    let approved = "NETWORK +\nNETWORK +a.com\nNETWORK -b.com\n";
    let now = "NETWORK -\nNETWORK -b.com\nNETWORK -c.com\n";
    assert_eq!(widened(approved, now), []);
}

// spec(Grants): A grant widens when the Agentfile asks for anything in the table, other than network policy, that the approval doesn't hold, such as a new path, write access to an approved one, or a secret that becomes `visible`.
#[test]
fn a_policy_that_lets_the_agent_call_a_new_agent_widens() {
    assert_eq!(
        widened("POLICY +reviewer\n", "POLICY +reviewer\nPOLICY +tester\n"),
        [Widening::Call("tester".to_string())]
    );
    assert_eq!(
        widened("POLICY +\nPOLICY -stranger\n", "POLICY +\n"),
        [Widening::Call("stranger".to_string())]
    );
    // Opposite signs for one name deny it, so dropping the deny allows it.
    assert_eq!(
        widened("POLICY -\nPOLICY +a\nPOLICY -a\n", "POLICY -\nPOLICY +a\n"),
        [Widening::Call("a".to_string())]
    );
}

// spec(Grants): A grant widens when the Agentfile asks for anything in the table, other than network policy, that the approval doesn't hold, such as a new path, write access to an approved one, or a secret that becomes `visible`.
#[test]
fn a_policy_that_opens_its_default_widens() {
    assert_eq!(widened("POLICY -\n", "POLICY +\n"), [Widening::CallAny]);
    // Without a bare rule, the default is `-` too.
    assert_eq!(widened("", "POLICY +\n"), [Widening::CallAny]);
    assert_eq!(widened("", "POLICY -\n"), []);
    assert_eq!(widened("POLICY -\n", ""), []);
    assert_eq!(
        widened("POLICY +reviewer\n", "POLICY +\nPOLICY -stranger\n"),
        [Widening::CallAny]
    );
}

// spec(Grants): A build that only narrows grants does not ask, and neither does a change that touches no grant, such as a new `PLUGIN`.
#[test]
fn a_policy_that_only_narrows_widens_nothing() {
    assert_eq!(widened("POLICY +\n", "POLICY +\nPOLICY -stranger\n"), []);
    assert_eq!(widened("POLICY +\n", "POLICY +reviewer\n"), []);
    assert_eq!(widened("POLICY +a\nPOLICY +b\n", "POLICY +a\n"), []);
    assert_eq!(widened("POLICY +a\n", "POLICY +a\nPOLICY -a\n"), []);
}

#[test]
fn each_widening_is_listed() {
    let approved = "NETWORK -\nPOLICY -\n";
    let now = "SHARE ~/n /n\nENV A $USER\nAUTH key\nNETWORK +\nPOLICY +r\n";
    assert_eq!(
        widened(approved, now),
        [
            Widening::Path(PathGrant {
                path: "/home/u/n".to_string(),
                write: false,
            }),
            Widening::Variable("USER".to_string()),
            Widening::Key("MODEL_KEY".to_owned()),
            Widening::Open,
            Widening::Call("r".to_string()),
        ]
    );
}

// spec(Grants): A later build that **widens** a grant asks again and shows what changed.
#[test]
fn each_widening_shows_as_one_line() {
    let approved = "SHARE ~/a /a\nSECRET T @a.com\nSECRET S @s.com\n\
                    NETWORK -\nNETWORK +a.com\nNETWORK +s.com\nNETWORK -evil.com\nPOLICY -\n";
    let now = "SHARE ~/a /a rw\nSHARE ~/b /b\nSHARE ~/c /c rw\nENV USER $USER\n\
               SECRET T @a.com @b.com visible\n\
               SEAL S @s.com\nSEAL N @n.com\nAUTH token\nNETWORK +\nNETWORK +github.com\n\
               POLICY +\nPOLICY -writer\n";
    let lines: Vec<String> = widened(approved, now)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        lines,
        [
            "PATH /home/u/a rw, which was read-only",
            "PATH /home/u/b",
            "PATH /home/u/c rw",
            "VARIABLE USER",
            "T becomes visible",
            "T may go to @b.com",
            "SEAL N @n.com",
            "S moves from SECRET to SEAL",
            "AUTH token",
            "NETWORK + replaces NETWORK -",
            "NETWORK +github.com",
            "NETWORK -evil.com is gone",
            "POLICY + replaces POLICY -",
        ]
    );
}

// spec(Grants): Approval prompts escape control characters and bidirectional overrides in paths, names, and hosts, so a grant shows as it is.
#[test]
fn a_widening_escapes_what_would_hide() {
    let path = Widening::Path(PathGrant {
        path: "/home/u/\u{202e}txt.sh\n".to_string(),
        write: false,
    });
    assert_eq!(path.to_string(), "PATH /home/u/\\u{202e}txt.sh\\u{a}");
    let host = Widening::Host {
        secret: "T".to_string(),
        host: "a.com\u{1b}[2K".to_string(),
    };
    assert_eq!(host.to_string(), "T may go to @a.com\\u{1b}[2K");
    assert_eq!(
        Widening::Call("re viewer".to_string()).to_string(),
        "may call \"re viewer\""
    );
}
