//! Checks the arguments of `NETWORK` and `POLICY`, and reads them into a
//! typed [`Network`] and [`Policy`].
//!
//! A rule parses into its sign and its destination. [`name_rule`] and
//! [`address_rule`] decide which rule matches a connection, [`url_rules`]
//! whether the proxy reads each request to a host, and [`refused`] which
//! addresses it refuses, for the network proxy and for the checks here
//! alike.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::{Error, Instruction};

/// Whether a rule allows or denies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sign {
    Allow,
    Deny,
}

/// The scheme of a URL rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    /// The port a URL with this scheme and no port of its own names.
    pub fn port(self) -> u16 {
        match self {
            Scheme::Http => 80,
            Scheme::Https => 443,
        }
    }
}

/// What a `NETWORK` rule names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    /// A host and its subdomains, such as `github.com:22`. The name is in
    /// lowercase.
    Host { name: String, port: Option<u16> },
    /// An address, or a CIDR block, such as `10.1.0.0/16`. A single address
    /// has the full prefix: 32 for IPv4, and 128 for IPv6.
    Address {
        network: IpAddr,
        prefix: u8,
        port: Option<u16>,
    },
    /// A URL prefix, such as `https://github.com/jgabor`. The host is in
    /// lowercase, and the path starts with `/`.
    Url {
        scheme: Scheme,
        host: String,
        port: Option<u16>,
        path: String,
    },
}

/// One `NETWORK` line that isn't bare.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkRule {
    pub sign: Sign,
    pub destination: Destination,
}

impl NetworkRule {
    /// Whether this is a `-` rule narrower than the `+` host rule `broad`,
    /// for a connection on `port`, by the decryption under NETWORK in
    /// SPEC.md. Both rules must cover the port, since a reused connection
    /// reaches no other. The narrower rule is a host or URL rule for a name
    /// under `broad`'s, a URL rule for its own name, or a host rule for its
    /// own name on one port when `broad` names no port.
    pub fn narrows(&self, broad: &NetworkRule, port: u16) -> bool {
        let Destination::Host {
            name: broader,
            port: every,
        } = &broad.destination
        else {
            return false;
        };
        if self.sign != Sign::Deny
            || broad.sign != Sign::Allow
            || every.is_some_and(|at| at != port)
        {
            return false;
        }
        let (name, url, only) = match &self.destination {
            Destination::Host { name, port } => (name, false, *port),
            Destination::Url {
                scheme, host, port, ..
            } => (host, true, Some(port.unwrap_or(scheme.port()))),
            Destination::Address { .. } => return false,
        };
        only.is_none_or(|only| only == port)
            && (under(name, broader)
                || name == broader && (url || only.is_some() && every.is_none()))
    }
}

/// The `NETWORK` rules of an Agentfile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Network {
    /// What a bare rule set, or `Deny` without one.
    pub default: Sign,
    /// The rules in file order. Order never changes what they decide.
    pub rules: Vec<NetworkRule>,
}

impl Network {
    /// Reads the `NETWORK` lines of the instructions that [`crate::parse`]
    /// returned, and returns every error it finds, in line order.
    pub fn read(instructions: &[Instruction]) -> Result<Network, Vec<Error>> {
        let read = read_lines(instructions, "NETWORK", rule).whole()?;
        Ok(Network {
            default: read.bare.unwrap_or(Sign::Deny),
            rules: read.rules,
        })
    }

    /// Whether these rules deny every request to `host`, by the evaluation
    /// and the enforcement under NETWORK in SPEC.md. A name resolves only
    /// when a name rule or the default allows it, and then its real address
    /// still meets the IP rules, so a name is denied when no address it
    /// could have passes. A name is in any case, with or without a final
    /// dot.
    pub fn denies(&self, host: &str) -> bool {
        !self.reaches(&[], host, None)
    }

    /// Whether these rules allow some request to `host`, on the port `only`
    /// if there is one, as [`Network::denies`] reads them. A host of
    /// `harness`, the harness's own hosts, is allowed wherever no rule
    /// decides.
    pub fn reaches(&self, harness: &[&str], host: &str, only: Option<u16>) -> bool {
        let host = normal(host);
        let default = match harness.iter().any(|own| own.eq_ignore_ascii_case(&host)) {
            true => Sign::Allow,
            false => self.default,
        };
        let (mut ports, paths) = self.cases();
        ports.extend(only);
        let asked = |port: u16| only.is_none_or(|only| only == port);
        if let Ok(address) = host.parse::<IpAddr>() {
            return !refused(address)
                && ports.iter().any(|&port| {
                    asked(port)
                        && self.address_decision(address, port).unwrap_or(default) == Sign::Allow
                });
        }
        let mut names = Vec::new();
        for &port in &ports {
            for scheme in [Scheme::Https, Scheme::Http] {
                for path in &paths {
                    names.push((port, self.name_decision(&host, scheme, port, path)));
                }
            }
        }
        // Step 3 of the evaluation.
        let decide = |name: Option<Sign>, by_address: Option<Sign>| match (name, by_address) {
            (Some(one), Some(other)) if one != other => Sign::Deny,
            (Some(sign), _) | (None, Some(sign)) => sign,
            (None, None) => default,
        };
        // Your host is reachable only when a `+` rule names it, and IP rules
        // still check its real address, your host's loopback.
        if host == "host.ap.internal" {
            return names.iter().any(|&(port, name)| {
                asked(port)
                    && name == Some(Sign::Allow)
                    && ["127.0.0.1", "::1"].iter().any(|address| {
                        let by_address = self.address_decision(address.parse().unwrap(), port);
                        decide(name, by_address) == Sign::Allow
                    })
            });
        }
        // The resolver answers a name only when a name rule or the default
        // could allow a connection to it, on any port.
        if !names
            .iter()
            .any(|(_, name)| name.unwrap_or(default) == Sign::Allow)
        {
            return false;
        }
        // The address decisions that some address gets, for each port an IP
        // rule names, and under `None` for every other port.
        let mut seen: Vec<(Option<u16>, Vec<Option<Sign>>)> = Vec::new();
        for (port, name) in names.into_iter().filter(|&(port, _)| asked(port)) {
            let key = self
                .rules
                .iter()
                .any(|rule| {
                    matches!(rule.destination, Destination::Address { port: Some(only), .. } if only == port)
                })
                .then_some(port);
            let at = match seen.iter().position(|(other, _)| *other == key) {
                Some(at) => at,
                None => {
                    seen.push((key, self.address_decisions(port)));
                    seen.len() - 1
                }
            };
            if seen[at]
                .1
                .iter()
                .any(|&by_address| decide(name, by_address) == Sign::Allow)
            {
                return true;
            }
        }
        false
    }

    /// Whether these rules allow every connection to the name `host`, by the
    /// evaluation and the enforcement under NETWORK in SPEC.md: on every
    /// port, and to every address it could have that the proxy doesn't
    /// refuse. A name rule or the default must allow it, or the resolver
    /// doesn't answer it. A host whose traffic the proxy reads never counts,
    /// because it denies some of that traffic: a host with a URL rule, and a
    /// host under a `+` rule with a narrower `-` rule. Neither do your host,
    /// an address, and an empty name. A name is in any case, with or without
    /// a final dot.
    pub fn allows(&self, host: &str) -> bool {
        let host = normal(host);
        let url = url_rules(&self.rules, &host);
        let split = (self.rules.iter()).any(|broad| match &broad.destination {
            Destination::Host { name, .. } if broad.sign == Sign::Allow => {
                (host == *name || under(&host, name))
                    && (self.rules.iter()).any(|narrow| match &narrow.destination {
                        Destination::Host { name: other, .. }
                        | Destination::Url { host: other, .. } => {
                            narrow.sign == Sign::Deny && (other == name || under(other, name))
                        }
                        Destination::Address { .. } => false,
                    })
            }
            _ => false,
        });
        let named =
            !host.is_empty() && host != "host.ap.internal" && host.parse::<IpAddr>().is_err();
        if url || split || !named {
            return false;
        }
        let (ports, _) = self.cases();
        ports.iter().all(|&port| {
            let name = self.name_decision(&host, Scheme::Https, port, "/");
            name.unwrap_or(self.default) == Sign::Allow
                && !self.address_decisions(port).contains(&Some(Sign::Deny))
        })
    }

    /// Whether a `+` host rule covers a connection to `host` on `port` with a
    /// narrower `-` rule beneath it, by the decryption under NETWORK in
    /// SPEC.md. A name rule must allow the connection, and
    /// [`NetworkRule::narrows`] decides which rule is narrower. The default
    /// is never the `+` rule. `host` is [`crate::normal_host`].
    pub fn narrowed(&self, host: &str, port: u16) -> bool {
        let allowed = name_rule(&self.rules, host, port, None);
        allowed.is_some_and(|rule| rule.sign == Sign::Allow)
            && (self.rules.iter()).any(|broad| {
                matches!(&broad.destination, Destination::Host { name, .. }
                    if host == name || under(host, name))
                    && (self.rules.iter()).any(|narrow| narrow.narrows(broad, port))
            })
    }

    /// Whether the proxy checks less of some traffic that these rules still
    /// allow, because `gone`, a `+` rule of `before`, isn't one of them: it
    /// was its host's last URL rule, or it had a narrower `-` rule under it
    /// and no rule has the proxy decrypt the traffic now. `harness` is the
    /// harness's hosts now.
    pub(crate) fn unchecks(&self, before: &Network, gone: &NetworkRule, harness: &[&str]) -> bool {
        let broad = match &gone.destination {
            Destination::Url { host, .. } => {
                return !url_rules(&self.rules, host) && self.reaches(harness, host, None);
            }
            Destination::Host { name, .. } => name,
            Destination::Address { .. } => return false,
        };
        let both = Network {
            default: self.default,
            rules: [&before.rules[..], &self.rules].concat(),
        };
        let (mut ports, _) = both.cases();
        ports.retain(|&port| before.rules.iter().any(|rule| rule.narrows(gone, port)));
        // Host rules decide a name that none names as the nearest one above
        // it, and a URL rule is for its own host alone. So each name here
        // that `gone` covers, and one under it that no rule names, stand for
        // them all, but for a harness host and your host, which are decided
        // in their own way.
        (both.rules.iter())
            .filter_map(|rule| match &rule.destination {
                Destination::Host { name, .. } => Some(name.clone()),
                _ => None,
            })
            .chain(harness.iter().map(|own| normal(own)))
            .chain(["host.ap.internal".to_owned()])
            .filter(|name| name == broad || under(name, broad))
            .flat_map(|name| [format!("*.{name}"), name])
            .filter(|name| !url_rules(&self.rules, name))
            .any(|name| {
                ports.iter().any(|&port| {
                    before.narrowed(&name, port)
                        && !self.narrowed(&name, port)
                        && self.reaches(harness, &name, Some(port))
                })
            })
    }

    /// Each port and path a rule names, and one that none names, so that
    /// every way a request can match the rules gets tried.
    fn cases(&self) -> (Vec<u16>, Vec<String>) {
        let mut ports = vec![80, 443];
        let mut paths = Vec::new();
        for rule in &self.rules {
            match &rule.destination {
                Destination::Host { port, .. } | Destination::Address { port, .. } => {
                    ports.extend(*port)
                }
                Destination::Url { port, path, .. } => {
                    ports.extend(*port);
                    paths.push(unescape_unreserved(path).unwrap_or_else(|| path.clone()));
                }
            }
        }
        let longest = paths.iter().map(String::len).max().unwrap_or(0);
        paths.push(format!("/{}", "x".repeat(longest)));
        ports.extend((1..=u16::MAX).find(|port| !ports.contains(port)));
        ports.sort_unstable();
        ports.dedup();
        (ports, paths)
    }

    /// Every decision the IP rules give on `port` to some address that the
    /// proxy doesn't refuse, with `None` where no IP rule matches. It splits
    /// the address space only where a rule or a refused block starts inside
    /// a block. A rule starts in each form that [`address_rule`] matches: an
    /// IPv4 rule also in the IPv4-mapped block, and an IPv6 rule inside that
    /// block also as IPv4.
    fn address_decisions(&self, port: u16) -> Vec<Option<Sign>> {
        let starts: Vec<(IpAddr, u8)> = self
            .rules
            .iter()
            .filter_map(|rule| match rule.destination {
                Destination::Address {
                    network, prefix, ..
                } => Some((network, prefix)),
                _ => None,
            })
            .flat_map(|(network, prefix)| {
                let other = match network {
                    IpAddr::V4(v4) => Some((IpAddr::V6(v4.to_ipv6_mapped()), prefix + 96)),
                    IpAddr::V6(v6) => {
                        mapped_v4(v6, prefix).map(|(v4, prefix)| (IpAddr::V4(v4), prefix))
                    }
                };
                std::iter::once((network, prefix)).chain(other)
            })
            .chain(
                REFUSED
                    .iter()
                    .map(|&(network, prefix)| (network.parse().unwrap(), prefix)),
            )
            .collect();
        let mut found = Vec::new();
        let mut blocks = vec![(IpAddr::V4(0.into()), 0), (IpAddr::V6(0.into()), 0)];
        while let Some((network, prefix)) = blocks.pop() {
            let split = starts
                .iter()
                .any(|&(start, length)| length > prefix && masked(start, prefix) == Some(network));
            if split {
                let half = match network {
                    IpAddr::V4(bits) => IpAddr::V4((u32::from(bits) | 1 << (31 - prefix)).into()),
                    IpAddr::V6(bits) => IpAddr::V6((u128::from(bits) | 1 << (127 - prefix)).into()),
                };
                blocks.extend([(network, prefix + 1), (half, prefix + 1)]);
            } else if !refused(network) {
                let decision = self.address_decision(network, port);
                if !found.contains(&decision) {
                    found.push(decision);
                }
            }
        }
        found
    }

    /// The sign of the most specific URL or host rule that matches a
    /// request to `host`, if any matches.
    fn name_decision(&self, host: &str, scheme: Scheme, port: u16, path: &str) -> Option<Sign> {
        name_rule(&self.rules, host, port, Some((scheme, path))).map(|rule| rule.sign)
    }

    /// The sign of the IP rule with the longest prefix that matches a
    /// connection to `address`, if any matches.
    fn address_decision(&self, address: IpAddr, port: u16) -> Option<Sign> {
        address_rule(&self.rules, address, port).map(|rule| rule.sign)
    }
}

/// The IP rule of `rules` with the longest prefix that matches a connection
/// to `address` on `port`, by the evaluation under NETWORK in SPEC.md. An
/// IPv4-mapped IPv6 address meets the IPv4 rules for the address it maps,
/// and the IPv6 rules for itself. Prefixes compare in IPv6 bits, so an IPv4
/// `/8` is a `/104`.
pub fn address_rule(rules: &[NetworkRule], address: IpAddr, port: u16) -> Option<&NetworkRule> {
    let v4 = match address.to_canonical() {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(_) => None,
    };
    most_specific(rules.iter().filter_map(|rule| {
        let Destination::Address {
            network,
            prefix,
            port: only,
        } = rule.destination
        else {
            return None;
        };
        let matches = match (network, address) {
            (IpAddr::V4(network), _) => {
                v4.is_some_and(|v4| masked(v4.into(), prefix) == Some(network.into()))
            }
            (IpAddr::V6(_), IpAddr::V6(_)) => masked(address, prefix) == Some(network),
            // A plain IPv4 address meets an IPv6 rule only inside the
            // IPv4-mapped block.
            (IpAddr::V6(v6), IpAddr::V4(v4)) => mapped_v4(v6, prefix)
                .is_some_and(|(network, prefix)| masked(v4.into(), prefix) == Some(network.into())),
        };
        let bits = match network {
            IpAddr::V4(_) => prefix + 96,
            IpAddr::V6(_) => prefix,
        };
        (matches && only.is_none_or(|only| only == port)).then_some(((bits, only.is_some()), rule))
    }))
}

/// The most specific URL or host rule of `rules` that matches a connection
/// to `host` on `port`, by the evaluation under NETWORK in SPEC.md. `host`
/// is [`crate::normal_host`]. A URL rule needs the request's scheme and its path, with
/// unreserved characters unescaped, and matches nothing without them. A `-`
/// URL rule compares the paths with every escape decoded, as many servers
/// read them.
pub fn name_rule<'a>(
    rules: &'a [NetworkRule],
    host: &str,
    port: u16,
    request: Option<(Scheme, &str)>,
) -> Option<&'a NetworkRule> {
    let request = request.map(|(scheme, path)| (scheme, path, unescape(path)));
    most_specific(rules.iter().filter_map(|rule| {
        let key = match &rule.destination {
            Destination::Host { name, port: only } => ((host == name || under(host, name))
                && only.is_none_or(|only| only == port))
            .then(|| (false, name.split('.').count(), only.is_some())),
            Destination::Url {
                scheme: only,
                host: name,
                port: only_port,
                path: prefix,
            } => {
                let (scheme, path, decoded) = request.as_ref()?;
                if host != name || only != scheme || only_port.unwrap_or(scheme.port()) != port {
                    return None;
                }
                let whole = unescape(prefix);
                let matches = match rule.sign {
                    Sign::Deny => below(decoded, &whole),
                    // Only escapes, so a rule's dots never move it elsewhere.
                    Sign::Allow => {
                        let prefix = unescape_unreserved(prefix).unwrap_or_else(|| prefix.clone());
                        below(path.as_bytes(), prefix.as_bytes())
                    }
                };
                matches.then_some((true, whole.len(), only_port.is_some()))
            }
            Destination::Address { .. } => None,
        };
        key.map(|key| (key, rule))
    }))
}

/// Whether `path` is `prefix`, or under it at a segment boundary.
fn below(path: &[u8], prefix: &[u8]) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || prefix.ends_with(b"/") || rest.starts_with(b"/"))
}

/// Whether the name `host` is a subdomain of `name`. Both are
/// [`crate::normal_host`].
fn under(host: &str, name: &str) -> bool {
    host.strip_suffix(name)
        .is_some_and(|start| start.ends_with('.'))
}

/// `host` in lowercase, without a final dot, as the rules hold a name.
pub fn normal(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    host.strip_suffix('.').unwrap_or(&host).to_string()
}

/// The errors from `NETWORK` rules that would make the proxy decrypt a
/// connection to one of `hosts`, the harness's own hosts, by the decryption
/// under NETWORK in SPEC.md: a URL rule for one, and a `-` rule narrower than
/// a `+` host rule that one is under, when a name rule allows a connection to
/// it on a port that both rules cover. It reads no IP rule. Each error is
/// on the line of the rule that turns decryption on. While a `NETWORK` line
/// has an error of its own, it finds only the URL rules, because that line
/// could decide what a `-` rule does.
pub(crate) fn decrypting(
    instructions: &[Instruction],
    harness: &str,
    hosts: &[&str],
) -> Vec<Error> {
    let read = read_lines(instructions, "NETWORK", rule);
    let whole = read.errors.is_empty();
    let written = read.written;
    let network = Network {
        default: read.bare.unwrap_or(Sign::Deny),
        rules: read.rules,
    };
    let shown = |at: usize| written[at].arguments[0].as_str();
    let (ports, _) = network.cases();
    // Each harness host that no URL rule names, each port that a name rule
    // allows it on, and each host rule it is under, in that order. `narrows`
    // checks that the rule is `+` and covers the port. It doesn't depend on
    // the `-` rule, so it is found once.
    let covered: Vec<(String, u16, usize)> = (hosts.iter())
        .map(|own| own.to_ascii_lowercase())
        .filter(|own| whole && !url_rules(&network.rules, own))
        .flat_map(|own| {
            (ports.iter().copied())
                .filter(|&port| {
                    network.name_decision(&own, Scheme::Https, port, "/") == Some(Sign::Allow)
                })
                .flat_map(|port| {
                    (network.rules.iter().enumerate())
                        .filter(|(_, broad)| {
                            matches!(&broad.destination, Destination::Host { name: broader, .. }
                                if own == *broader || under(&own, broader))
                        })
                        .map(|(at, _)| (own.clone(), port, at))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let mut errors = Vec::new();
    for (at, narrow) in network.rules.iter().enumerate() {
        let own = |name: &str| (hosts.iter()).find(|own| own.eq_ignore_ascii_case(name));
        let message = match &narrow.destination {
            Destination::Url { host, .. } if let Some(own) = own(host) => format!(
                "`{}` is a URL rule for `{own}`, one of {harness}'s own hosts, so the proxy would decrypt its connections, which can carry your subscription sign-in",
                shown(at)
            ),
            _ => {
                let found = (covered.iter())
                    .find(|&&(_, port, broad)| narrow.narrows(&network.rules[broad], port));
                let Some(&(ref own, _, broad)) = found else {
                    continue;
                };
                format!(
                    "`{}` under `{}` would make the proxy decrypt connections to `{own}`, one of {harness}'s own hosts, which can carry your subscription sign-in",
                    shown(at),
                    shown(broad)
                )
            }
        };
        errors.push(Error::new(written[at].line, message));
    }
    errors
}

/// Whether `rules` has a URL rule for the name `host`, so that the proxy
/// reads each HTTP request on a connection to it. `host` is
/// [`crate::normal_host`].
pub fn url_rules(rules: &[NetworkRule], host: &str) -> bool {
    (rules.iter()).any(
        |rule| matches!(&rule.destination, Destination::Url { host: name, .. } if name == host),
    )
}

/// The loopback and unspecified blocks, which the proxy refuses whatever
/// the IP rules say, including their IPv4-mapped forms.
const REFUSED: [(&str, u8); 6] = [
    ("127.0.0.0", 8),
    ("0.0.0.0", 32),
    ("::1", 128),
    ("::", 128),
    ("::ffff:127.0.0.0", 104),
    ("::ffff:0.0.0.0", 128),
];

/// Whether the proxy refuses a connection to `address`, whatever the IP
/// rules say: a loopback or unspecified address, in either family or
/// IPv4-mapped.
pub fn refused(address: IpAddr) -> bool {
    let address = address.to_canonical();
    address.is_loopback() || address.is_unspecified()
}

/// The match with the highest key. Among equally specific matches with
/// opposite signs, a `-` rule.
fn most_specific<'a, K: Ord>(
    matches: impl Iterator<Item = (K, &'a NetworkRule)>,
) -> Option<&'a NetworkRule> {
    let mut best: Option<(K, &NetworkRule)> = None;
    for (key, rule) in matches {
        match &best {
            Some((top, _)) if key < *top => {}
            Some((top, top_rule)) if key == *top && top_rule.sign == Sign::Deny => {}
            _ => best = Some((key, rule)),
        }
    }
    best.map(|(_, rule)| rule)
}

/// `address` with the bits past `prefix` cleared, or `None` when the prefix
/// is longer than the address.
fn masked(address: IpAddr, prefix: u8) -> Option<IpAddr> {
    let prefix = u32::from(prefix);
    Some(match address {
        IpAddr::V4(address) => {
            let mask = u32::MAX.checked_shl(32_u32.checked_sub(prefix)?);
            IpAddr::V4((u32::from(address) & mask.unwrap_or(0)).into())
        }
        IpAddr::V6(address) => {
            let mask = u128::MAX.checked_shl(128_u32.checked_sub(prefix)?);
            IpAddr::V6((u128::from(address) & mask.unwrap_or(0)).into())
        }
    })
}

/// The IPv4 block that an IPv6 CIDR inside `::ffff:0:0/96` names.
fn mapped_v4(network: Ipv6Addr, prefix: u8) -> Option<(Ipv4Addr, u8)> {
    Some((network.to_ipv4_mapped()?, prefix.checked_sub(96)?))
}

/// The instructions with `typed`, the rules from `ap run --network`, merged
/// into their `NETWORK` lines, by the command line under NETWORK in SPEC.md.
/// A typed bare rule replaces the Agentfile's, and a typed rule replaces an
/// Agentfile rule it ties with: one for the same destination, which is the
/// only rule that is as specific and matches the same connections. An IPv4
/// block is the same destination as its IPv4-mapped form. A URL is the same
/// as one that only escapes its path another way, if the proxy ignores that
/// for the Agentfile rule's sign. The typed rules come last, on lines past
/// the Agentfile's. It returns the errors that `ap build`'s checks of
/// `NETWORK` and `SECRET` find in the merged rules.
pub fn with_typed_network(
    instructions: &[Instruction],
    typed: &[String],
) -> Result<Vec<Instruction>, Vec<Error>> {
    let next = (instructions.iter().map(|instruction| instruction.line)).max();
    let typed: Vec<Instruction> = (next.unwrap_or(0) + 1..)
        .zip(typed)
        .map(|(line, rule)| Instruction {
            line,
            name: "NETWORK".to_owned(),
            arguments: vec![rule.clone()],
            text: None,
        })
        .collect();
    let mut errors = Vec::new();
    let mut bare: Option<(&str, Sign)> = None;
    let mut replaced = Vec::new();
    for instruction in &typed {
        let shown = instruction.arguments[0].as_str();
        let mut fail = |message: String| errors.push(Error::new(instruction.line, message));
        match line(instruction, rule) {
            Err(message) => fail(format!("`--network={shown}`: {message}")),
            Ok(Line::Bare(sign)) => match bare {
                Some((first, other)) if other != sign => fail(format!(
                    "`--network={shown}` disagrees with `--network={first}`"
                )),
                Some(_) => {}
                None => bare = Some((shown, sign)),
            },
            Ok(Line::Rule(rule)) => replaced.push(rule.destination),
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let kept = instructions.iter().filter(|instruction| {
        instruction.name != "NETWORK"
            || match line(instruction, rule) {
                Ok(Line::Bare(_)) => bare.is_none(),
                Ok(Line::Rule(NetworkRule { sign, destination })) => {
                    let own = canonical(sign, destination);
                    !(replaced.iter()).any(|typed| canonical(sign, typed.clone()) == own)
                }
                Err(_) => true,
            }
    });
    let merged: Vec<Instruction> = kept.chain(&typed).cloned().collect();
    Network::read(&merged)?;
    crate::Secrets::read(&merged)?;
    Ok(merged)
}

/// `destination` with an IPv4 block in its IPv4-mapped form, and a URL path
/// with its escapes decoded as the proxy matches it for a rule with `sign`,
/// so two destinations are equal exactly when the proxy gives them the same
/// specificity and rules with that sign match the same connections.
fn canonical(sign: Sign, destination: Destination) -> Destination {
    match destination {
        Destination::Url {
            scheme,
            host,
            port,
            path,
        } => Destination::Url {
            scheme,
            host,
            port,
            path: match sign {
                Sign::Allow => unescape_unreserved(&path).unwrap_or(path),
                Sign::Deny => unescape(&path).escape_ascii().to_string(),
            },
        },
        Destination::Address {
            network: IpAddr::V4(v4),
            prefix,
            port,
        } => Destination::Address {
            network: IpAddr::V6(v4.to_ipv6_mapped()),
            prefix: prefix + 96,
            port,
        },
        other => other,
    }
}

/// The `POLICY` rules of an Agentfile: which agents this one may call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    /// What a bare rule set, or `Deny` without one.
    pub default: Sign,
    /// Each named agent and its sign, in file order.
    pub rules: Vec<(Sign, String)>,
}

impl Policy {
    /// Reads the `POLICY` lines of the instructions that [`crate::parse`]
    /// returned, and returns every error it finds, in line order.
    pub fn read(instructions: &[Instruction]) -> Result<Policy, Vec<Error>> {
        let read = read_lines(instructions, "POLICY", agent_rule).whole()?;
        Ok(Policy {
            default: read.bare.unwrap_or(Sign::Deny),
            rules: read.rules,
        })
    }

    /// Whether this agent may call the agent named `agent`. Rules with
    /// opposite signs for one name deny it.
    pub fn allows(&self, agent: &str) -> bool {
        let mut signs = self
            .rules
            .iter()
            .filter(|(_, name)| name == agent)
            .map(|(sign, _)| *sign);
        match signs.next() {
            None => self.default == Sign::Allow,
            Some(first) => first == Sign::Allow && signs.all(|sign| sign == Sign::Allow),
        }
    }

    /// Whether this agent may call any agent at all: every agent but the
    /// ones it denies, or one it names.
    pub fn allows_any(&self) -> bool {
        self.default == Sign::Allow || (self.rules.iter()).any(|(_, name)| self.allows(name))
    }
}

/// One line of `NETWORK` or `POLICY`: a bare rule, or a rule.
pub(crate) enum Line<T> {
    Bare(Sign),
    Rule(T),
}

/// The bare rule, if any, and the other rules with the instructions that
/// wrote them, beside every error, including bare rules that disagree.
struct ReadLines<'a, T> {
    bare: Option<Sign>,
    written: Vec<&'a Instruction>,
    rules: Vec<T>,
    errors: Vec<Error>,
}

impl<T> ReadLines<'_, T> {
    /// The rules, or the errors if there are any.
    fn whole(self) -> Result<Self, Vec<Error>> {
        match self.errors.is_empty() {
            true => Ok(self),
            false => Err(self.errors),
        }
    }
}

/// Reads every line named `name`, with `read` for the part after the sign of
/// a rule.
fn read_lines<'a, T>(
    instructions: &'a [Instruction],
    name: &str,
    read: fn(Sign, &str) -> Result<T, String>,
) -> ReadLines<'a, T> {
    let mut errors = disagreements(instructions, name);
    let mut bare = None;
    let mut written = Vec::new();
    let mut rules = Vec::new();
    for instruction in instructions.iter().filter(|i| i.name == name) {
        match line(instruction, read) {
            Err(message) => errors.push(Error::new(instruction.line, message)),
            Ok(Line::Rule(rule)) => {
                written.push(instruction);
                rules.push(rule);
            }
            Ok(Line::Bare(sign)) => bare = Some(sign),
        }
    }
    errors.sort_by_key(|error| error.line);
    ReadLines {
        bare,
        written,
        rules,
        errors,
    }
}

pub(crate) fn check(instruction: &Instruction) -> Result<(), Error> {
    let result = match instruction.name.as_str() {
        "NETWORK" => line(instruction, rule).map(drop),
        _ => line(instruction, agent_rule).map(drop),
    };
    result.map_err(|message| Error::new(instruction.line, message))
}

/// The errors between instructions: bare rules that disagree.
pub(crate) fn check_together(instructions: &[Instruction]) -> Vec<Error> {
    let mut errors = disagreements(instructions, "NETWORK");
    errors.extend(disagreements(instructions, "POLICY"));
    errors
}

/// An error on each bare `name` rule that disagrees with the first one.
fn disagreements(instructions: &[Instruction], name: &str) -> Vec<Error> {
    let mut errors = Vec::new();
    let mut first: Option<(usize, Sign)> = None;
    for instruction in instructions.iter().filter(|i| i.name == name) {
        let Ok(Line::Bare(sign)) = line(instruction, |_, _| Ok(())) else {
            continue;
        };
        match first {
            Some((line, other)) if other != sign => errors.push(Error::new(
                instruction.line,
                format!("this bare `{name}` rule disagrees with the one on line {line}"),
            )),
            Some(_) => {}
            None => first = Some((instruction.line, sign)),
        }
    }
    errors
}

/// Reads one line, with `read` for the part after the sign of a rule.
pub(crate) fn line<T>(
    instruction: &Instruction,
    read: fn(Sign, &str) -> Result<T, String>,
) -> Result<Line<T>, String> {
    let name = instruction.name.as_str();
    let [value] = instruction.arguments.as_slice() else {
        return Err(format!(
            "`{name}` takes one rule: `+` or `-`, or a rule that starts with one"
        ));
    };
    let bare = match value.as_str() {
        "+" | "true" | "yes" | "1" => Some(Sign::Allow),
        "-" | "false" | "no" | "0" => Some(Sign::Deny),
        _ => None,
    };
    if let Some(sign) = bare {
        return Ok(Line::Bare(sign));
    }
    let (sign, rest) = if let Some(rest) = value.strip_prefix('+') {
        (Sign::Allow, rest)
    } else if let Some(rest) = value.strip_prefix('-') {
        (Sign::Deny, rest)
    } else {
        return Err(format!(
            "a `{name}` rule starts with `+` or `-`, but found `{value}`"
        ));
    };
    read(sign, rest).map(Line::Rule)
}

pub(crate) fn rule(sign: Sign, text: &str) -> Result<NetworkRule, String> {
    let destination = if let Some((scheme, rest)) = text.split_once("://") {
        url(scheme, rest).map_err(|reason| format!("`{text}` isn't a URL rule: {reason}"))?
    } else {
        destination(text)?
    };
    Ok(NetworkRule { sign, destination })
}

/// Reads a host or IP rule, with its optional `:<port>`.
fn destination(text: &str) -> Result<Destination, String> {
    if let Some(rest) = text.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once(']') else {
            return Err(format!("`{text}` opens a bracket and never closes it"));
        };
        let Ok(IpAddr::V6(v6)) = inside.parse::<IpAddr>() else {
            return Err(format!(
                "brackets hold an IPv6 address, but found `[{inside}]`"
            ));
        };
        let (prefix, port) = match after.split_once(':') {
            Some((prefix, port)) => (prefix, Some(port_of(port)?)),
            None => (after, None),
        };
        let prefix = match prefix.strip_prefix('/') {
            Some(digits) => prefix_of(text, digits, 128)?,
            None if prefix.is_empty() => 128,
            None => return Err(format!("`{text}` has `{prefix}` after its address")),
        };
        return address(IpAddr::V6(v6), prefix, port);
    }
    if text.matches(':').count() > 1 {
        return Err(format!(
            "IPv6 addresses go in brackets, such as `[2606:4700::]/32`, but found `{text}`"
        ));
    }
    let (text, port) = match text.split_once(':') {
        Some((text, port)) => (text, Some(port_of(port)?)),
        None => (text, None),
    };
    let (text, prefix) = match text.split_once('/') {
        Some((text, digits)) => (text, Some(digits)),
        None => (text, None),
    };
    if let Ok(found @ IpAddr::V4(_)) = text.parse::<IpAddr>() {
        let prefix = match prefix {
            Some(digits) => prefix_of(text, digits, 32)?,
            None => 32,
        };
        return address(found, prefix, port);
    }
    if prefix.is_some() {
        return Err(format!(
            "a host rule has no path, but found `{text}/`. Use a URL rule, such as `+https://{text}/...`"
        ));
    }
    Ok(Destination::Host {
        name: host_name(text)?,
        port,
    })
}

/// Checks that `network` has no bits set past `prefix`.
fn address(network: IpAddr, prefix: u8, port: Option<u16>) -> Result<Destination, String> {
    let masked = masked(network, prefix).unwrap_or(network);
    if masked != network {
        let shown = match masked {
            IpAddr::V4(_) => format!("{masked}/{prefix}"),
            IpAddr::V6(_) => format!("[{masked}]/{prefix}"),
        };
        return Err(format!(
            "`{network}/{prefix}` has bits set past its prefix. Write `{shown}`"
        ));
    }
    Ok(Destination::Address {
        network,
        prefix,
        port,
    })
}

fn prefix_of(text: &str, digits: &str, most: u8) -> Result<u8, String> {
    digits
        .parse::<u8>()
        .ok()
        .filter(|prefix| *prefix <= most && digits.len() == prefix.to_string().len())
        .ok_or_else(|| format!("the prefix in `{text}` must be from 0 to {most}"))
}

fn port_of(digits: &str) -> Result<u16, String> {
    digits
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0 && digits.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| format!("a port is a number from 1 to 65535, but found `{digits}`"))
}

/// Whether `host` can be a `SECRET` or `SEAL` bound host, by the rule under
/// SECRET in SPEC.md: a name that a host rule takes, as [`host_name`] reads
/// one, with an optional final dot.
pub(crate) fn names_bound_host(host: &str) -> bool {
    host_name(host.strip_suffix('.').unwrap_or(host)).is_ok()
}

/// Reads a DNS name: labels of letters, digits, and `-`, each 1 to 63
/// characters long, neither starting nor ending with `-`. The last label
/// isn't all digits, so a mistyped address isn't read as a name.
fn host_name(text: &str) -> Result<String, String> {
    let labels: Vec<&str> = text.split('.').collect();
    let label_fits = |label: &&str| {
        (1..=63).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    let numeric = labels
        .last()
        .is_some_and(|label| label.bytes().all(|b| b.is_ascii_digit()));
    if text.len() > 253 || !labels.iter().all(label_fits) || numeric {
        return Err(format!(
            "a host rule takes a host name, such as `kagi.com`, an address, or a CIDR block, but found `{text}`"
        ));
    }
    Ok(text.to_ascii_lowercase())
}

/// Reads the part of a URL rule after `<scheme>://`.
fn url(scheme: &str, rest: &str) -> Result<Destination, String> {
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "https" => Scheme::Https,
        "http" => Scheme::Http,
        _ => return Err("the scheme must be `https` or `http`".to_string()),
    };
    let (authority, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, "/"),
    };
    if path.contains(['?', '#']) {
        return Err("a URL rule has no query or fragment".to_string());
    }
    if !path_is_written_right(path) {
        return Err("its path has a character that RFC 3986 doesn't allow there".to_string());
    }
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2f") {
        return Err("its path has an encoded slash".to_string());
    }
    if path.contains(';') || lower.contains("%5c") || lower.contains("%3b") {
        return Err("its path has a backslash or a `;`".to_string());
    }
    if lower.split('/').any(|segment| {
        let segment = segment.replace("%2e", ".");
        segment == "." || segment == ".."
    }) {
        return Err("its path has a `.` or `..` segment".to_string());
    }
    if path.contains("//") {
        return Err("its path has an empty segment".to_string());
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port_of(port)?)),
        None => (authority, None),
    };
    let host = host_name(host).map_err(|_| "it needs a host name".to_string())?;
    Ok(Destination::Url {
        scheme,
        host,
        port,
        path: path.to_string(),
    })
}

/// Whether every character of `path` is one RFC 3986 allows in a path, and
/// every `%` starts an escape of two hex digits.
fn path_is_written_right(path: &str) -> bool {
    let bytes = path.as_bytes();
    let mut at = 0;
    while let Some(&b) = bytes.get(at) {
        if b == b'%' {
            if !bytes
                .get(at + 1..at + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            {
                return false;
            }
            at += 3;
            continue;
        }
        if !(b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/".contains(&b)) {
            return false;
        }
        at += 1;
    }
    true
}

/// `path` with each escape of an unreserved character decoded, and every
/// other escape in uppercase, by RFC 3986 section 6.2.2. The proxy matches
/// request paths and the paths of `+` URL rules in this form. `None` when a
/// `%` doesn't start an escape of two hex digits.
pub fn unescape_unreserved(path: &str) -> Option<String> {
    let mut out = String::with_capacity(path.len());
    let mut rest = path;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        let byte = escaped(&rest[at + 1..])?;
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&rest[at..at + 3].to_ascii_uppercase());
        }
        rest = &rest[at + 3..];
    }
    out.push_str(rest);
    Some(out)
}

/// The bytes of `path` with every escape decoded once, as many servers read
/// it. A `%` that doesn't start an escape of two hex digits stays.
fn unescape(path: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len());
    let mut rest = path;
    while let Some(at) = rest.find('%') {
        out.extend_from_slice(&rest.as_bytes()[..at]);
        let (byte, end) = match escaped(&rest[at + 1..]) {
            Some(byte) => (byte, at + 3),
            None => (b'%', at + 1),
        };
        out.push(byte);
        rest = &rest[end..];
    }
    out.extend_from_slice(rest.as_bytes());
    out
}

/// The byte that an escape stands for, where `rest` is what follows its `%`.
/// `None` when `rest` doesn't start with two hex digits.
fn escaped(rest: &str) -> Option<u8> {
    let hex = rest.get(..2)?;
    // `from_str_radix` would take a sign too.
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u8::from_str_radix(hex, 16).ok()
}

/// Reads an agent name, by the rule under `ap build` in SPEC.md: 1 to 63
/// lowercase letters, digits, and `-`, starting and ending with a letter or
/// digit.
pub(crate) fn agent_rule(sign: Sign, name: &str) -> Result<(Sign, String), String> {
    let fits = (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if !fits {
        return Err(format!(
            "a `POLICY` rule names an agent: 1 to 63 lowercase letters, digits, and `-`, but found `{name}`"
        ));
    }
    Ok((sign, name.to_string()))
}
