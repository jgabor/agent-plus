//! How the proxy decides a connection it would open to the real
//! destination: the rules and the default, the harness hosts, and your
//! host's loopback, by the enforcement under NETWORK in SPEC.md.

use std::net::IpAddr;

use agentfile::{Network, Scheme, Sign, parse};
use net::{By, Connection, Proxied, Request, could_allow, proxied};

/// Claude Code's hosts, as its adapter lists them.
const HARNESS: &[&str] = &[
    "api.anthropic.com",
    "claude.ai",
    "console.anthropic.com",
    "platform.claude.com",
];

/// The `NETWORK` rules of `lines`, after an `AGENT` line.
fn network(lines: &str) -> Network {
    let instructions = parse(&format!("AGENT claude\n{lines}")).unwrap();
    Network::read(&instructions).unwrap()
}

/// Whether the proxy connects to `address` on port 443 under `lines`, for
/// a connection attributed to `name`.
#[track_caller]
fn allows(lines: &str, name: Option<&str>, address: &str) -> bool {
    let network = network(lines);
    let connection = Connection {
        name,
        address: address.parse::<IpAddr>().unwrap(),
        port: 443,
        request: None,
        on_your_host: false,
    };
    proxied(&network, HARNESS, &connection).allows()
}

/// How the proxy decides a connection to `name` at `address` on port 443,
/// an address that isn't your host's own.
#[track_caller]
fn decided(network: &Network, name: Option<&str>, address: &str) -> String {
    decided_at(network, name, address, false)
}

/// How the proxy decides a connection to `name` at `address` on port 443,
/// which is one of your host's own addresses if `on_your_host`.
#[track_caller]
fn decided_at(network: &Network, name: Option<&str>, address: &str, on_your_host: bool) -> String {
    let connection = Connection {
        name,
        address: address.parse::<IpAddr>().unwrap(),
        port: 443,
        request: None,
        on_your_host,
    };
    match proxied(network, HARNESS, &connection) {
        Proxied::Decided(decision) => match decision.by {
            By::Rule(rule) => format!("{:?} by {:?}", decision.sign, rule.destination),
            By::Default => format!("{:?} by default", decision.sign),
            By::Path => format!("{:?} by path", decision.sign),
        },
        Proxied::Harness => "harness".to_owned(),
        Proxied::HarnessByDefault => "Allow by default".to_owned(),
        Proxied::Loopback => "loopback".to_owned(),
        Proxied::Metadata => "metadata".to_owned(),
        Proxied::Local => "local".to_owned(),
    }
}

// spec(NETWORK): `NETWORK` decides which destinations the agent can reach.
// spec(NETWORK): **Default.** A bare `NETWORK +` allows every destination that no rule denies, including your local network, services listening on your host's network addresses, and cloud metadata endpoints when the host runs in a cloud.
#[test]
fn the_rules_and_the_default_decide() {
    assert!(allows("NETWORK +\n", Some("example.com"), "93.184.215.14"));
    assert!(allows("NETWORK +\n", None, "93.184.215.14"));
    assert!(!allows(
        "NETWORK +\nNETWORK -example.com\n",
        Some("example.com"),
        "93.184.215.14"
    ));
    assert!(!allows("NETWORK -\n", Some("example.com"), "93.184.215.14"));
    assert!(allows(
        "NETWORK -\nNETWORK +example.com\n",
        Some("www.example.com"),
        "93.184.215.14"
    ));
    let open = network("NETWORK +\n");
    assert_eq!(
        decided(&open, Some("example.com"), "93.184.215.14"),
        "Allow by default"
    );
}

// spec(NETWORK): Without a bare rule, the default is `-`.
// spec(NETWORK): **Harness hosts.** The hosts the harness needs for its model API and sign-in stay allowed under `NETWORK -`, so an agent never loses its own model.
#[test]
fn with_no_network_line_only_the_harness_hosts_resolve_and_connect() {
    let closed = network("");
    for host in HARNESS {
        assert!(could_allow(&closed, HARNESS, host), "{host}");
        assert_eq!(
            decided(&closed, Some(host), "93.184.215.14"),
            "harness",
            "{host}"
        );
    }
    for name in [
        "example.com",
        "metadata.google.internal",
        "host.ap.internal",
    ] {
        assert!(!could_allow(&closed, HARNESS, name), "{name}");
    }
    for (name, address) in [
        (Some("example.com"), "93.184.215.14"),
        (None, "93.184.215.14"),
        (None, "192.168.1.20"),
        (None, "169.254.169.254"),
        (Some("host.ap.internal"), "127.0.0.1"),
    ] {
        assert!(!allows("", name, address), "{name:?} {address}");
    }
}

// spec(NETWORK): A bare `NETWORK -` denies every destination that no rule allows.
#[test]
fn without_a_bare_plus_a_plus_rule_allows_only_what_it_names() {
    for bare in ["", "NETWORK -\n"] {
        let lines = format!("{bare}NETWORK +example.com\nNETWORK +10.1.0.0/16\n");
        assert!(
            allows(&lines, Some("www.example.com"), "93.184.215.14"),
            "{lines}"
        );
        assert!(allows(&lines, None, "10.1.2.3"), "{lines}");
        assert!(
            !allows(&lines, Some("example.net"), "93.184.215.14"),
            "{lines}"
        );
        assert!(!allows(&lines, None, "10.2.0.1"), "{lines}");
        assert_eq!(
            decided(&network(&lines), Some("example.net"), "93.184.215.14"),
            "Deny by default",
            "{lines}"
        );
    }
    let open = "NETWORK +\nNETWORK +example.com\n";
    assert!(allows(open, Some("example.net"), "93.184.215.14"));
}

// spec(NETWORK): **Default.** A bare `NETWORK +` allows every destination that no rule denies, including your local network, services listening on your host's network addresses, and cloud metadata endpoints when the host runs in a cloud.
#[test]
fn a_bare_plus_reaches_the_local_network_your_host_and_cloud_metadata() {
    let open = network("NETWORK +\n");
    for address in [
        // Private and shared networks, where your host's own addresses are.
        "10.0.0.1",
        "172.16.0.1",
        "192.168.1.20",
        "100.64.0.1",
        "fd00::1",
        "::ffff:192.168.1.20",
        // Link-local, and the metadata endpoints of AWS, GCP, Azure, and
        // Alibaba Cloud.
        "169.254.169.254",
        "fe80::1",
        "fd00:ec2::254",
        "100.100.100.200",
        // Anywhere else.
        "93.184.215.14",
        "2606:4700::1111",
    ] {
        assert_eq!(
            decided(&open, None, address),
            "Allow by default",
            "{address}"
        );
    }
    for (name, address) in [
        ("metadata.google.internal", "169.254.169.254"),
        ("router.lan", "192.168.1.1"),
    ] {
        assert_eq!(
            decided(&open, Some(name), address),
            "Allow by default",
            "{name}"
        );
    }
}

// spec(NETWORK): Under `NETWORK +`, a deny rule for a name is best effort: a client that connects to a literal IP address without a name only meets IP rules.
#[test]
fn under_the_open_default_a_literal_address_meets_only_ip_rules() {
    let lines = "NETWORK +\nNETWORK -example.com\n";
    // By its name, the deny rule decides.
    assert!(!allows(lines, Some("example.com"), "93.184.215.14"));
    // By its address alone, the same server is allowed.
    let open = network(lines);
    assert_eq!(decided(&open, None, "93.184.215.14"), "Allow by default");
    // Only an IP rule meets a literal address.
    let lines = "NETWORK +\nNETWORK -example.com\nNETWORK -93.184.215.14\n";
    assert!(!allows(lines, None, "93.184.215.14"));
    assert!(allows(lines, None, "93.184.215.15"));
}

// spec(NETWORK): **Harness hosts.** The hosts the harness needs for its model API and sign-in stay allowed under `NETWORK -`, so an agent never loses its own model.
// spec(NETWORK): An explicit `-` rule for such a host still wins.
#[test]
fn harness_hosts_stay_allowed_unless_a_rule_denies_them() {
    let closed = network("NETWORK -\n");
    assert_eq!(
        decided(&closed, Some("api.anthropic.com"), "160.79.104.10"),
        "harness"
    );
    assert_eq!(
        decided(&closed, Some("API.Anthropic.com."), "160.79.104.10"),
        "harness"
    );
    // Only the hosts themselves, not their neighbors.
    assert!(!allows(
        "NETWORK -\n",
        Some("anthropic.com"),
        "160.79.104.10"
    ));
    assert!(!allows(
        "NETWORK -\nNETWORK -api.anthropic.com\n",
        Some("api.anthropic.com"),
        "160.79.104.10"
    ));
    assert!(!allows(
        "NETWORK +\nNETWORK -anthropic.com\n",
        Some("api.anthropic.com"),
        "160.79.104.10"
    ));
    // An IP rule on the real address still decides.
    assert!(!allows(
        "NETWORK -\nNETWORK -160.79.104.0/24\n",
        Some("api.anthropic.com"),
        "160.79.104.10"
    ));
}

// spec(NETWORK): **Your host.** Services on your host's loopback interface are reachable only as `host.ap.internal`, and only when a `+` rule names it.
#[test]
fn your_host_is_reachable_only_by_its_name_and_a_rule_that_names_it() {
    for address in ["127.0.0.1", "::1"] {
        assert!(allows(
            "NETWORK -\nNETWORK +host.ap.internal\n",
            Some("host.ap.internal"),
            address
        ));
        assert!(allows(
            "NETWORK -\nNETWORK +HOST.ap.internal:443\n",
            Some("host.ap.internal."),
            address
        ));
        // The default never names it.
        assert!(!allows("NETWORK +\n", Some("host.ap.internal"), address));
        assert!(!allows(
            "NETWORK +\nNETWORK -host.ap.internal\n",
            Some("host.ap.internal"),
            address
        ));
        // Nor does a rule for another port.
        assert!(!allows(
            "NETWORK -\nNETWORK +host.ap.internal:22\n",
            Some("host.ap.internal"),
            address
        ));
    }
    // An IP rule still checks the real address.
    assert!(!allows(
        "NETWORK -\nNETWORK +host.ap.internal\nNETWORK -127.0.0.1\n",
        Some("host.ap.internal"),
        "127.0.0.1"
    ));
    assert_eq!(
        decided(
            &network("NETWORK +\n"),
            Some("host.ap.internal"),
            "127.0.0.1"
        ),
        "loopback"
    );
}

// spec(NETWORK): The proxy refuses any other connection whose real destination is a loopback or unspecified address, including IPv4-mapped forms, and an IP rule can't allow one.
#[test]
fn any_other_connection_to_a_loopback_or_unspecified_address_is_refused() {
    let lines = "NETWORK +\nNETWORK +127.0.0.0/8\nNETWORK +0.0.0.0/0\nNETWORK +[::]/0\nNETWORK +loop.test\n";
    let open = network(lines);
    for address in [
        "127.0.0.1",
        "127.1.2.3",
        "0.0.0.0",
        "::1",
        "::",
        "::ffff:127.0.0.1",
        "::ffff:0.0.0.0",
    ] {
        assert_eq!(decided(&open, None, address), "loopback", "{address}");
        // Nor does a name that resolves there.
        assert_eq!(
            decided(&open, Some("loop.test"), address),
            "loopback",
            "{address}"
        );
    }
    // Other addresses are the rules' to decide.
    assert!(allows(lines, None, "10.0.0.1"));
    assert!(allows(lines, None, "::ffff:10.0.0.1"));
}

// spec(NETWORK): **Address decision.** Among IP rules that match the real destination address, take the one with the longest prefix.
#[test]
fn ip_rules_meet_the_real_destination_address() {
    let lines = "NETWORK -\nNETWORK +example.com\nNETWORK -93.184.0.0/16\n";
    // The name allows, and the real address denies, so the connection is
    // denied.
    assert!(!allows(lines, Some("example.com"), "93.184.215.14"));
    assert!(allows(lines, Some("example.com"), "23.192.228.80"));
    let denied = network(lines);
    assert_eq!(
        decided(&denied, Some("example.com"), "93.184.215.14"),
        format!("{:?} by {:?}", Sign::Deny, denied.rules[1].destination)
    );
    // A literal address meets only the IP rules.
    assert!(allows(
        "NETWORK -\nNETWORK +192.0.2.0/24\n",
        None,
        "192.0.2.7"
    ));
    assert!(!allows(
        "NETWORK -\nNETWORK +192.0.2.0/24\n",
        None,
        "192.0.3.7"
    ));
}

/// Cloud metadata addresses, each with an IP rule that allows it: the
/// metadata service of AWS, GCP, Azure, and Oracle Cloud, AWS's container
/// credentials, an IPv6 link-local address, the addresses outside the
/// link-local blocks, and an IPv4-mapped form.
const METADATA: [(&str, &str); 12] = [
    ("169.254.169.254", "169.254.169.254"),
    ("169.254.170.2", "169.254.0.0/16"),
    ("fe80::a9fe:a9fe", "[fe80::]/10"),
    ("100.100.100.200", "100.100.100.200"),
    ("168.63.129.16", "168.63.128.0/17"),
    ("fd00:ec2::254", "[fd00:ec2::254]"),
    ("fd00:ec2::23", "[fd00:ec2::23]"),
    ("fd20:ce::254", "[fd20:ce::254]"),
    ("fd00:c1::a9fe:a9fe", "[fd00:c1::a9fe:a9fe]"),
    ("fd00:a9fe:a9fe::1", "[fd00:a9fe:a9fe::1]"),
    ("fd00:42::42", "[fd00:42::42]:443"),
    ("::ffff:169.254.169.254", "169.254.169.254"),
];

// spec(NETWORK): **Cloud metadata and local addresses.** A host or URL rule, or a harness host, never allows a connection whose real destination is a cloud metadata address, including in IPv4-mapped form, or a local address.
// spec(NETWORK): So under `NETWORK -`, a name you allow reaches such an address only when an IP rule allows the address too, as `NETWORK +10.20.0.0/16` can for an internal name such as `git.corp.example`.
#[test]
fn a_name_reaches_cloud_metadata_only_when_an_ip_rule_allows_the_address() {
    let lines = "NETWORK -\nNETWORK +updates.tool.dev\nNETWORK +https://tool.dev/latest\n";
    let closed = network(lines);
    for (address, rule) in METADATA {
        // The DNS answer for a name that a host rule allows, or for a
        // harness host, points at the metadata service.
        for name in ["updates.tool.dev", "api.anthropic.com"] {
            assert_eq!(
                decided(&closed, Some(name), address),
                "metadata",
                "{name} {address}"
            );
        }
        // So does the answer for a name that a URL rule allows.
        let request = Connection {
            name: Some("tool.dev"),
            address: address.parse().unwrap(),
            port: 443,
            request: Some(Request {
                scheme: Scheme::Https,
                target: "/latest/meta-data/iam/security-credentials/role",
            }),
            on_your_host: false,
        };
        assert_eq!(proxied(&closed, HARNESS, &request), Proxied::Metadata);
        // An IP rule that allows the address lets each of them through.
        let opened = network(&format!("{lines}NETWORK +{rule}\n"));
        for name in ["updates.tool.dev", "api.anthropic.com"] {
            assert_eq!(
                decided(&opened, Some(name), address),
                format!("{:?} by {:?}", Sign::Allow, opened.rules[2].destination),
                "{name} {address}"
            );
        }
        assert!(proxied(&opened, HARNESS, &request).allows(), "{address}");
    }
}

// spec(NETWORK): The IP rules decide such a connection, or else the default, and a `-` host or URL rule still denies it.
#[test]
fn the_ip_rules_or_else_the_default_decide_a_named_connection_to_cloud_metadata() {
    let name = Some("updates.tool.dev");
    // Under the open default, the default decides, as for the address
    // alone.
    let open = network("NETWORK +\nNETWORK +updates.tool.dev\n");
    assert_eq!(decided(&open, name, "169.254.169.254"), "Allow by default");
    assert_eq!(
        decided(&open, Some("api.anthropic.com"), "fd00:ec2::254"),
        "Allow by default"
    );
    // An IP rule that denies the address decides too.
    let denied = network("NETWORK +\nNETWORK +updates.tool.dev\nNETWORK -169.254.0.0/16\n");
    assert_eq!(
        decided(&denied, name, "169.254.169.254"),
        format!("{:?} by {:?}", Sign::Deny, denied.rules[1].destination)
    );
    // A `-` host or URL rule denies it, whatever the IP rules say.
    for lines in [
        "NETWORK +\nNETWORK -tool.dev\nNETWORK +169.254.169.254\n",
        "NETWORK -\nNETWORK -tool.dev\nNETWORK +169.254.169.254\n",
    ] {
        let rules = network(lines);
        assert_eq!(
            decided(&rules, name, "169.254.169.254"),
            format!("{:?} by {:?}", Sign::Deny, rules.rules[0].destination),
            "{lines}"
        );
    }
    let rules = network("NETWORK +\nNETWORK -https://tool.dev/latest\nNETWORK +169.254.169.254\n");
    let request = Connection {
        name: Some("tool.dev"),
        address: "169.254.169.254".parse().unwrap(),
        port: 443,
        request: Some(Request {
            scheme: Scheme::Https,
            target: "/latest/meta-data",
        }),
        on_your_host: false,
    };
    assert!(!proxied(&rules, HARNESS, &request).allows());
}

// spec(NETWORK): The cloud metadata addresses are the link-local blocks, `169.254.0.0/16` and `fe80::/10`, and the addresses outside them where clouds serve metadata or credentials: `100.100.100.200`, `168.63.129.16`, `fd00:ec2::254`, `fd00:ec2::23`, `fd20:ce::254`, `fd00:c1::a9fe:a9fe`, `fd00:a9fe:a9fe::1`, and `fd00:42::42`.
#[test]
fn cloud_metadata_is_link_local_and_where_clouds_serve_it_outside() {
    let closed = network("NETWORK -\nNETWORK +updates.tool.dev\n");
    let name = Some("updates.tool.dev");
    let edges = [
        "169.254.0.0",
        "169.254.255.255",
        "fe80::",
        "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "::ffff:169.254.0.1",
    ];
    for address in METADATA.map(|(address, _)| address).iter().chain(&edges) {
        assert_eq!(decided(&closed, name, address), "metadata", "{address}");
    }
    // Their neighbors are the rules' to decide.
    let allowed = format!("{:?} by {:?}", Sign::Allow, closed.rules[0].destination);
    for address in [
        "169.253.255.255",
        "169.255.0.0",
        "fe7f:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "fec0::",
        "168.63.129.15",
        "168.63.129.17",
        "93.184.215.14",
    ] {
        assert_eq!(decided(&closed, name, address), allowed, "{address}");
    }
    // Or local addresses, as the private networks are.
    for address in [
        "100.100.100.199",
        "100.100.100.201",
        "fd00:ec2::253",
        "fd00:ec2::255",
        "fd00:ec2::22",
        "fd20:ce::253",
        "fd00:c1::a9fe:a9ff",
        "fd00:a9fe:a9fe::2",
        "fd00:42::43",
        "10.0.0.1",
        "192.168.1.1",
        "100.64.0.1",
        "fd00::1",
    ] {
        assert_eq!(decided(&closed, name, address), "local", "{address}");
    }
}

/// Local addresses that aren't cloud metadata, each with an IP rule that
/// allows it: the private networks, shared address space, a unique local
/// address, multicast, the broadcast address, and an IPv4-mapped form.
const LOCAL: [(&str, &str); 9] = [
    ("10.20.3.4", "10.20.0.0/16"),
    ("172.16.0.1", "172.16.0.0/12"),
    ("192.168.1.1", "192.168.1.1"),
    ("100.64.0.1", "100.64.0.0/10"),
    ("fd12:3456::1", "[fd12:3456::]/32"),
    ("224.0.0.251", "224.0.0.0/4"),
    ("ff02::fb", "[ff02::fb]"),
    ("255.255.255.255", "255.255.255.255:443"),
    ("::ffff:192.168.1.1", "192.168.1.0/24"),
];

// spec(NETWORK): **Cloud metadata and local addresses.** A host or URL rule, or a harness host, never allows a connection whose real destination is a cloud metadata address, including in IPv4-mapped form, or a local address.
// spec(NETWORK): So under `NETWORK -`, a name you allow reaches such an address only when an IP rule allows the address too, as `NETWORK +10.20.0.0/16` can for an internal name such as `git.corp.example`.
#[test]
fn a_name_reaches_a_local_address_only_when_an_ip_rule_allows_the_address() {
    let lines = "NETWORK -\nNETWORK +updates.tool.dev\nNETWORK +https://tool.dev/latest\n";
    let closed = network(lines);
    for (address, rule) in LOCAL {
        // The DNS answer for a name that a host rule allows, or for a
        // harness host, points at a local address.
        for name in ["updates.tool.dev", "api.anthropic.com"] {
            assert_eq!(
                decided(&closed, Some(name), address),
                "local",
                "{name} {address}"
            );
        }
        // So does the answer for a name that a URL rule allows.
        let request = Connection {
            name: Some("tool.dev"),
            address: address.parse().unwrap(),
            port: 443,
            request: Some(Request {
                scheme: Scheme::Https,
                target: "/latest/release.json",
            }),
            on_your_host: false,
        };
        assert_eq!(proxied(&closed, HARNESS, &request), Proxied::Local);
        // An IP rule that allows the address lets each of them through.
        let opened = network(&format!("{lines}NETWORK +{rule}\n"));
        for name in ["updates.tool.dev", "api.anthropic.com"] {
            assert_eq!(
                decided(&opened, Some(name), address),
                format!("{:?} by {:?}", Sign::Allow, opened.rules[2].destination),
                "{name} {address}"
            );
        }
        assert!(proxied(&opened, HARNESS, &request).allows(), "{address}");
    }
    // The same goes for a public address that is one of your host's own.
    for (address, rule) in [
        ("93.184.215.14", "93.184.215.14"),
        ("2606:4700::1111", "[2606:4700::1111]"),
    ] {
        assert_eq!(
            decided_at(&closed, Some("updates.tool.dev"), address, true),
            "local",
            "{address}"
        );
        let opened = network(&format!("{lines}NETWORK +{rule}\n"));
        assert_eq!(
            decided_at(&opened, Some("updates.tool.dev"), address, true),
            format!("{:?} by {:?}", Sign::Allow, opened.rules[2].destination),
            "{address}"
        );
    }
}

// spec(NETWORK): So under `NETWORK -`, a name you allow reaches such an address only when an IP rule allows the address too, as `NETWORK +10.20.0.0/16` can for an internal name such as `git.corp.example`.
#[test]
fn an_internal_name_needs_an_ip_rule_for_its_addresses() {
    let name = Some("git.corp.example");
    let alone = network("NETWORK -\nNETWORK +git.corp.example\n");
    assert_eq!(decided(&alone, name, "10.20.3.4"), "local");
    let both = network("NETWORK -\nNETWORK +git.corp.example\nNETWORK +10.20.0.0/16\n");
    assert_eq!(
        decided(&both, name, "10.20.3.4"),
        format!("{:?} by {:?}", Sign::Allow, both.rules[1].destination)
    );
    // The IP rule alone doesn't let the name resolve, so the agent needs
    // both.
    assert!(!net::could_allow(
        &network("NETWORK -\nNETWORK +10.20.0.0/16\n"),
        HARNESS,
        "git.corp.example"
    ));
}

// spec(NETWORK): The IP rules decide such a connection, or else the default, and a `-` host or URL rule still denies it.
#[test]
fn the_ip_rules_or_else_the_default_decide_a_named_connection_to_a_local_address() {
    let name = Some("updates.tool.dev");
    // Under the open default, the default decides, as for the address
    // alone.
    let open = network("NETWORK +\nNETWORK +updates.tool.dev\n");
    assert_eq!(decided(&open, name, "192.168.1.1"), "Allow by default");
    assert_eq!(
        decided_at(&open, name, "93.184.215.14", true),
        "Allow by default"
    );
    assert_eq!(
        decided(&open, Some("api.anthropic.com"), "10.0.0.1"),
        "Allow by default"
    );
    // An IP rule that denies the address decides too.
    let denied = network("NETWORK +\nNETWORK +updates.tool.dev\nNETWORK -192.168.0.0/16\n");
    assert_eq!(
        decided(&denied, name, "192.168.1.1"),
        format!("{:?} by {:?}", Sign::Deny, denied.rules[1].destination)
    );
    // A `-` host or URL rule denies it, whatever the IP rules say.
    for lines in [
        "NETWORK +\nNETWORK -tool.dev\nNETWORK +192.168.1.1\n",
        "NETWORK -\nNETWORK -tool.dev\nNETWORK +192.168.1.1\n",
    ] {
        let rules = network(lines);
        for on_your_host in [false, true] {
            assert_eq!(
                decided_at(&rules, name, "192.168.1.1", on_your_host),
                format!("{:?} by {:?}", Sign::Deny, rules.rules[0].destination),
                "{lines}"
            );
        }
    }
    let rules = network("NETWORK +\nNETWORK -https://tool.dev/latest\nNETWORK +192.168.1.1\n");
    let request = Connection {
        name: Some("tool.dev"),
        address: "192.168.1.1".parse().unwrap(),
        port: 443,
        request: Some(Request {
            scheme: Scheme::Https,
            target: "/latest/release.json",
        }),
        on_your_host: false,
    };
    assert!(!proxied(&rules, HARNESS, &request).allows());
    // A literal address meets only the IP rules, as it did.
    let closed = network("NETWORK -\nNETWORK +updates.tool.dev\nNETWORK +192.168.1.1\n");
    assert_eq!(
        decided(&closed, None, "192.168.1.1"),
        format!("{:?} by {:?}", Sign::Allow, closed.rules[1].destination)
    );
    assert_eq!(decided(&closed, None, "192.168.1.2"), "Deny by default");
}

/// The first and last address of each block that IANA's special-purpose
/// address registries mark as not globally reachable, outside the cloud
/// metadata addresses, and of the multicast blocks.
const BLOCK_EDGES: [&str; 50] = [
    // IPv4: "this network", the private networks, shared address space,
    // loopback, IETF protocol assignments, the documentation networks,
    // benchmarking, multicast, and the reserved block, which ends with the
    // broadcast address.
    "0.0.0.1",
    "0.255.255.255",
    "10.0.0.0",
    "10.255.255.255",
    "100.64.0.0",
    "100.127.255.255",
    "172.16.0.0",
    "172.31.255.255",
    "192.0.0.0",
    "192.0.0.255",
    "192.0.2.0",
    "192.0.2.255",
    "192.168.0.0",
    "192.168.255.255",
    "198.18.0.0",
    "198.19.255.255",
    "198.51.100.0",
    "198.51.100.255",
    "203.0.113.0",
    "203.0.113.255",
    "224.0.0.0",
    "239.255.255.255",
    "240.0.0.0",
    "255.255.255.255",
    // IPv6: local-use NAT64, discard-only, the dummy prefix, IETF protocol
    // assignments, the documentation prefixes, SRv6 SIDs, unique local
    // addresses, and multicast.
    "64:ff9b:1::",
    "64:ff9b:1:ffff:ffff:ffff:ffff:ffff",
    "100::",
    "100::ffff:ffff:ffff:ffff",
    "100:0:0:1::",
    "100::1:ffff:ffff:ffff:ffff",
    "2001::",
    "2001:1ff:ffff:ffff:ffff:ffff:ffff:ffff",
    "2001:db8::",
    "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff",
    "3fff::",
    "3fff:fff:ffff:ffff:ffff:ffff:ffff:ffff",
    "5f00::",
    "5f00:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
    "fc00::",
    "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
    "ff00::",
    "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
    // Teredo, ORCHID, and benchmarking, inside IETF protocol assignments.
    "2001::1",
    "2001:10::1",
    "2001:2::1",
    // The addresses of IPv4's IETF protocol assignments that aren't
    // anycast, and its dummy address.
    "192.0.0.8",
    "192.0.0.11",
    "192.0.0.170",
    "192.0.0.171",
    "192.0.0.1",
];

// spec(NETWORK): The local addresses are those that IANA's special-purpose address registries mark as not globally reachable, multicast addresses, and each address on one of your host's own interfaces at the time of the connection.
#[test]
fn local_addresses_are_what_iana_marks_not_globally_reachable_multicast_and_your_host_s() {
    let closed = network("NETWORK -\nNETWORK +updates.tool.dev\n");
    let name = Some("updates.tool.dev");
    for address in BLOCK_EDGES {
        assert_eq!(decided(&closed, name, address), "local", "{address}");
    }
    // Their neighbors, and the addresses inside them that the registries
    // mark as globally reachable, are the rules' to decide.
    let allowed = format!("{:?} by {:?}", Sign::Allow, closed.rules[0].destination);
    for address in [
        "1.0.0.0",
        "9.255.255.255",
        "11.0.0.0",
        "100.63.255.255",
        "100.128.0.0",
        "126.255.255.255",
        "128.0.0.0",
        "172.15.255.255",
        "172.32.0.0",
        "191.255.255.255",
        "192.0.1.0",
        "192.0.3.0",
        "192.167.255.255",
        "192.169.0.0",
        "198.17.255.255",
        "198.20.0.0",
        "198.51.99.255",
        "198.51.101.0",
        "203.0.112.255",
        "203.0.114.0",
        "223.255.255.255",
        // PCP and TURN anycast, AS112, AMT, direct delegation AS112, and
        // the deprecated 6to4 relay anycast.
        "192.0.0.9",
        "192.0.0.10",
        "192.31.196.1",
        "192.52.193.1",
        "192.175.48.1",
        "192.88.99.1",
        "64:ff9b:0:1::",
        "64:ff9b:2::",
        "100:0:0:2::",
        "2000:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "2001:200::",
        "2001:db7:ffff:ffff:ffff:ffff:ffff:ffff",
        "2001:db9::",
        "3ffe:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "3fff:1000::",
        "5eff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "5f01::",
        "fbff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "fe00::",
        "feff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        // PCP, TURN, and DNS-SD SRP anycast, AMT, AS112, ORCHIDv2, DRIP
        // DETs, and direct delegation AS112.
        "2001:1::1",
        "2001:1::2",
        "2001:1::3",
        "2001:3::1",
        "2001:4:112::1",
        "2001:20::",
        "2001:3f:ffff:ffff:ffff:ffff:ffff:ffff",
        "2620:4f:8000::1",
        "2606:4700::1111",
    ] {
        assert_eq!(decided(&closed, name, address), allowed, "{address}");
    }
    // Any address is local where it is one of your host's own.
    for address in ["93.184.215.14", "2606:4700::1111", "192.0.0.9"] {
        assert_eq!(
            decided_at(&closed, name, address, true),
            "local",
            "{address}"
        );
    }
}

// spec(NETWORK): An IPv6 address that carries an IPv4 address, as IPv4-mapped, IPv4-compatible, NAT64 (`64:ff9b::/96`), and 6to4 (`2002::/16`) addresses do, is local exactly when that IPv4 address is.
#[test]
fn an_ipv6_address_that_carries_an_ipv4_address_counts_as_it() {
    let closed = network("NETWORK -\nNETWORK +updates.tool.dev\n");
    let name = Some("updates.tool.dev");
    // Each form, carrying 10.0.0.1 and then 93.184.215.14.
    let local = [
        "::ffff:10.0.0.1",
        "::10.0.0.1",
        "64:ff9b::a00:1",
        "2002:a00:1::",
        "2002:a00:1:ffff:ffff:ffff:ffff:ffff",
    ];
    let public = [
        "::ffff:93.184.215.14",
        "::93.184.215.14",
        "64:ff9b::5db8:d70e",
        "2002:5db8:d70e::1",
    ];
    for address in local {
        assert_eq!(decided(&closed, name, address), "local", "{address}");
    }
    let allowed = format!("{:?} by {:?}", Sign::Allow, closed.rules[0].destination);
    for address in public {
        assert_eq!(decided(&closed, name, address), allowed, "{address}");
    }
    // An address that carries one of your host's own counts as your
    // host's.
    let yours: [IpAddr; 2] = [
        "93.184.215.14".parse().unwrap(),
        "2606:4700::1".parse().unwrap(),
    ];
    for address in public.iter().chain(&["93.184.215.14", "2606:4700::1"]) {
        let address: IpAddr = address.parse().unwrap();
        assert!(net::of_your_host(address, &yours), "{address}");
    }
    for address in [
        "93.184.215.15",
        "2606:4700::2",
        "64:ff9b::5db8:d70f",
        "2002:5db8:d70f::1",
    ] {
        let address: IpAddr = address.parse().unwrap();
        assert!(!net::of_your_host(address, &yours), "{address}");
    }
}
