//! Decides each connection from the `NETWORK` rules that `agentfile` reads,
//! by the evaluation under NETWORK in SPEC.md. It is pure functions: the
//! resolver and the proxy hand it what they know of a connection. Its
//! `hpack` module reads and writes HTTP/2's header blocks, and its `h2`
//! module HTTP/2's frames, for the proxy.

#![forbid(unsafe_code)]

mod check;
pub mod h2;
pub mod hpack;
mod inject;

pub use check::{NameCheck, Refused};
pub use inject::{LONGEST, Swap, has_header, has_parameter, has_path, has_value, inject};

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use agentfile::{
    Destination, Instruction, Network, NetworkRule, Scheme, Sign, address_rule, name_rule,
    normal_host, refused, unescape_unreserved,
};

/// A connection the agent makes.
#[derive(Clone, Copy, Debug)]
pub struct Connection<'a> {
    /// The name the connection is attributed to, if any.
    pub name: Option<&'a str>,
    /// The real destination address.
    pub address: IpAddr,
    pub port: u16,
    /// The HTTP request on the connection, where the proxy reads one.
    pub request: Option<Request<'a>>,
    /// Whether the real destination is one of your host's own addresses,
    /// as [`of_your_host`] says, at the time of the connection.
    pub on_your_host: bool,
}

/// An HTTP request.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub scheme: Scheme,
    /// The request target, such as `/jgabor/agent-plus?tab=readme`.
    pub target: &'a str,
}

/// What decided a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By<'a> {
    /// This rule. When rules disagree and the connection is denied, it is
    /// a `-` rule. Of equally specific rules that agree, it is one of them.
    Rule(&'a NetworkRule),
    /// The default, because no rule matched.
    Default,
    /// The request path, which a host with URL rules refuses: it has an
    /// encoded slash, a dot segment, an empty segment, a backslash, a `;`,
    /// or a broken escape, or it doesn't start with `/`, or the target has
    /// a `#`.
    Path,
}

/// Whether a connection is allowed, and what decided it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision<'a> {
    pub sign: Sign,
    pub by: By<'a>,
}

/// Decides `connection` from `rules`, and from `default` where no rule
/// matches.
pub fn decide<'a>(
    rules: &'a [NetworkRule],
    default: Sign,
    connection: &Connection,
) -> Decision<'a> {
    decision(rules, default, &Asked::from(connection))
}

/// A connection as [`decide`] and [`proxied`] read it, with its address
/// unknown when only its name is.
struct Asked<'a> {
    name: Option<&'a str>,
    address: Option<IpAddr>,
    port: u16,
    request: Option<Request<'a>>,
    on_your_host: bool,
}

impl<'a> From<&Connection<'a>> for Asked<'a> {
    fn from(connection: &Connection<'a>) -> Asked<'a> {
        Asked {
            name: connection.name,
            address: Some(connection.address),
            port: connection.port,
            request: connection.request,
            on_your_host: connection.on_your_host,
        }
    }
}

/// Decides a connection to `name` on `port`, with `request` on it, as
/// [`decide`] does, but by its name alone, as [`by_name`] does.
pub fn decide_by_name<'a>(
    rules: &'a [NetworkRule],
    default: Sign,
    name: &str,
    port: u16,
    request: Option<Request>,
) -> Decision<'a> {
    let asked = Asked {
        name: Some(name),
        address: None,
        port,
        request,
        on_your_host: false,
    };
    decision(rules, default, &asked)
}

/// Decides `connection` as [`decide`] does, by its name alone when its
/// address is unknown.
fn decision<'a>(rules: &'a [NetworkRule], default: Sign, connection: &Asked) -> Decision<'a> {
    let name = connection.name.map(normal_host);
    let mut path = None;
    if let (Some(name), Some(request)) = (&name, &connection.request)
        && agentfile::url_rules(rules, name)
    {
        match request_path(request.target) {
            Some(found) => path = Some(found),
            None => {
                return Decision {
                    sign: Sign::Deny,
                    by: By::Path,
                };
            }
        }
    }
    let by_name = name.and_then(|name| {
        let request = (connection.request.map(|request| request.scheme)).zip(path.as_deref());
        name_rule(rules, &name, connection.port, request)
    });
    let by_address =
        (connection.address).and_then(|address| address_rule(rules, address, connection.port));
    let rule = match (by_name, by_address) {
        (Some(name), Some(address)) if name.sign != address.sign => {
            if name.sign == Sign::Deny {
                name
            } else {
                address
            }
        }
        (Some(rule), _) | (None, Some(rule)) => rule,
        (None, None) => {
            return Decision {
                sign: default,
                by: By::Default,
            };
        }
    };
    Decision {
        sign: rule.sign,
        by: By::Rule(rule),
    }
}

/// The name that the guest reaches your host's loopback by.
pub const YOUR_HOST: &str = "host.ap.internal";

/// How the proxy decides a connection it would open to the real
/// destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proxied<'a> {
    /// The rules, or the default.
    Decided(Decision<'a>),
    /// Allowed, because the name is a harness host that no rule decides.
    Harness,
    /// Allowed by the default, where the name is a harness host, and the
    /// real destination is a cloud metadata address or a local one, which
    /// neither a harness host nor a host or URL rule ever allows.
    HarnessByDefault,
    /// Refused, because the real destination is a loopback or unspecified
    /// address that no `+` rule for [`YOUR_HOST`] reaches.
    Loopback,
    /// Refused, because the real destination is a cloud metadata address
    /// that a host or URL rule, or a harness host, would allow, where no IP
    /// rule matches it and the default is `-`.
    Metadata,
    /// Refused, as [`Proxied::Metadata`] is, because the real destination
    /// is a local address that isn't cloud metadata.
    Local,
}

impl Proxied<'_> {
    /// Whether the connection gets the name check: a host or URL rule
    /// decided it, or no rule did and the name is a harness host.
    pub fn by_name(&self) -> bool {
        match self {
            Proxied::Decided(Decision {
                by: By::Rule(rule), ..
            }) => !matches!(rule.destination, Destination::Address { .. }),
            Proxied::Harness | Proxied::HarnessByDefault => true,
            Proxied::Decided(_) | Proxied::Loopback | Proxied::Metadata | Proxied::Local => false,
        }
    }

    pub fn allows(&self) -> bool {
        match self {
            Proxied::Decided(decision) => decision.sign == Sign::Allow,
            Proxied::Harness | Proxied::HarnessByDefault => true,
            Proxied::Loopback | Proxied::Metadata | Proxied::Local => false,
        }
    }
}

/// Decides `connection` as the proxy does, where its address is the real
/// destination: by `network`'s rules and default, with `harness` as the
/// harness's hosts. A harness host is allowed wherever no rule decides. A
/// loopback or unspecified address is refused, unless the connection is to
/// [`YOUR_HOST`] and a `+` rule for that name decides it. A host or URL
/// rule, or a harness host, never allows a cloud metadata address, or
/// another local address, so the IP rules decide a connection to one, or
/// else the default.
pub fn proxied<'a>(network: &'a Network, harness: &[&str], connection: &Connection) -> Proxied<'a> {
    proxied_at(network, harness, &Asked::from(connection))
}

/// Decides a connection to `name` on `port`, with `request` on it, as
/// [`proxied`] does, but by its name alone, as before the name resolves:
/// no IP rule decides it, and its address is refused as loopback only for
/// [`YOUR_HOST`], whose address is your host's loopback.
pub fn by_name<'a>(
    network: &'a Network,
    harness: &[&str],
    name: &str,
    port: u16,
    request: Option<Request>,
) -> Proxied<'a> {
    let asked = Asked {
        name: Some(name),
        address: None,
        port,
        request,
        on_your_host: false,
    };
    proxied_at(network, harness, &asked)
}

/// Decides `connection` as [`proxied`] does, by its name alone when its
/// address is unknown.
fn proxied_at<'a>(network: &'a Network, harness: &[&str], connection: &Asked) -> Proxied<'a> {
    let name = connection.name.map(normal_host);
    let loopback = match connection.address {
        Some(address) => refused(address),
        None => name.as_deref() == Some(YOUR_HOST),
    };
    if name.as_deref() == Some(YOUR_HOST) {
        let decision = decision(&network.rules, Sign::Deny, connection);
        return match decision.by {
            By::Rule(_) if decision.sign == Sign::Deny => Proxied::Decided(decision),
            By::Rule(rule) if !matches!(rule.destination, Destination::Address { .. }) => {
                Proxied::Decided(decision)
            }
            _ if loopback => Proxied::Loopback,
            _ => Proxied::Decided(Decision {
                sign: Sign::Deny,
                by: By::Default,
            }),
        };
    }
    if loopback {
        return Proxied::Loopback;
    }
    let decided = decision(&network.rules, network.default, connection);
    let harness_host = name
        .as_deref()
        .is_some_and(|name| harness.iter().any(|host| host.eq_ignore_ascii_case(name)));
    let proxied = match decided.by {
        By::Default if harness_host => Proxied::Harness,
        _ => Proxied::Decided(decided),
    };
    let refusal = match connection.address {
        _ if !proxied.allows() || !proxied.by_name() => return proxied,
        Some(address) if metadata(address) => Proxied::Metadata,
        Some(address) if connection.on_your_host || local(address) => Proxied::Local,
        _ => return proxied,
    };
    let alone = Asked {
        name: None,
        request: None,
        ..*connection
    };
    match decision(&network.rules, network.default, &alone) {
        by_address if by_address.sign == Sign::Deny => refusal,
        Decision {
            by: By::Default, ..
        } if harness_host => Proxied::HarnessByDefault,
        by_address => Proxied::Decided(by_address),
    }
}

/// The addresses outside the link-local blocks where clouds serve metadata
/// or credentials, as SPEC.md's NETWORK says:
/// Alibaba Cloud's, Azure's platform address, AWS's for an instance and for
/// EKS Pod Identity, Google Cloud's, Oracle Cloud's, Akamai's, and
/// Scaleway's.
const METADATA: [IpAddr; 8] = [
    IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200)),
    IpAddr::V4(Ipv4Addr::new(168, 63, 129, 16)),
    IpAddr::V6(Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)),
    IpAddr::V6(Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x23)),
    IpAddr::V6(Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254)),
    IpAddr::V6(Ipv6Addr::new(0xfd00, 0xc1, 0, 0, 0, 0, 0xa9fe, 0xa9fe)),
    IpAddr::V6(Ipv6Addr::new(0xfd00, 0xa9fe, 0xa9fe, 0, 0, 0, 0, 1)),
    IpAddr::V6(Ipv6Addr::new(0xfd00, 0x42, 0, 0, 0, 0, 0, 0x42)),
];

/// Whether `address` is a cloud metadata address: a link-local one, or one
/// of [`METADATA`], in either family or IPv4-mapped.
fn metadata(address: IpAddr) -> bool {
    let address = address.to_canonical();
    let link_local = match address {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unicast_link_local(),
    };
    link_local || METADATA.contains(&address)
}

/// The blocks of local addresses, as SPEC.md's NETWORK says, each as an
/// address and the length of its prefix: those that IANA's special-purpose
/// address registries mark as not globally reachable, and multicast.
const LOCAL: [(IpAddr, u8); 24] = [
    // IPv4: "this network", the private networks, shared address space,
    // loopback, link-local, IETF protocol assignments, the documentation
    // networks, benchmarking, multicast, and the reserved block, which ends
    // with the broadcast address.
    (v4(0, 0, 0, 0), 8),
    (v4(10, 0, 0, 0), 8),
    (v4(100, 64, 0, 0), 10),
    (v4(127, 0, 0, 0), 8),
    (v4(169, 254, 0, 0), 16),
    (v4(172, 16, 0, 0), 12),
    (v4(192, 0, 0, 0), 24),
    (v4(192, 0, 2, 0), 24),
    (v4(192, 168, 0, 0), 16),
    (v4(198, 18, 0, 0), 15),
    (v4(198, 51, 100, 0), 24),
    (v4(203, 0, 113, 0), 24),
    (v4(224, 0, 0, 0), 4),
    (v4(240, 0, 0, 0), 4),
    // IPv6: local-use NAT64, discard-only, the dummy prefix, IETF protocol
    // assignments, the documentation prefixes, SRv6 SIDs, unique local
    // addresses, link-local, and multicast.
    (v6([0x64, 0xff9b, 1, 0]), 48),
    (v6([0x100, 0, 0, 0]), 64),
    (v6([0x100, 0, 0, 1]), 64),
    (v6([0x2001, 0, 0, 0]), 23),
    (v6([0x2001, 0xdb8, 0, 0]), 32),
    (v6([0x3fff, 0, 0, 0]), 20),
    (v6([0x5f00, 0, 0, 0]), 16),
    (v6([0xfc00, 0, 0, 0]), 7),
    (v6([0xfe80, 0, 0, 0]), 10),
    (v6([0xff00, 0, 0, 0]), 8),
];

/// The blocks inside [`LOCAL`] that the registries mark as globally
/// reachable: PCP and TURN anycast in IPv4, and in IPv6 PCP, TURN, and
/// DNS-SD SRP anycast, AMT, AS112, ORCHIDv2, and DRIP DETs.
const GLOBAL: [(IpAddr, u8); 9] = [
    (v4(192, 0, 0, 9), 32),
    (v4(192, 0, 0, 10), 32),
    (IpAddr::V6(Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 1)), 128),
    (IpAddr::V6(Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 2)), 128),
    (IpAddr::V6(Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 3)), 128),
    (v6([0x2001, 3, 0, 0]), 32),
    (v6([0x2001, 4, 0x112, 0]), 48),
    (v6([0x2001, 0x20, 0, 0]), 28),
    (v6([0x2001, 0x30, 0, 0]), 28),
];

const fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(a, b, c, d))
}

/// The IPv6 address that starts with `prefix`, and is zero after it.
const fn v6([a, b, c, d]: [u16; 4]) -> IpAddr {
    IpAddr::V6(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
}

/// Whether `address` is a local address by itself, whoever's it is: in one
/// of [`LOCAL`] and none of [`GLOBAL`], once [`carried`].
fn local(address: IpAddr) -> bool {
    let address = carried(address);
    within(address, &LOCAL) && !within(address, &GLOBAL)
}

/// Whether `address` is in one of `blocks`. `agentfile` has a mask of its
/// own, but the compositor's published OS layer is built from `agentfile`,
/// so it stays private there.
fn within(address: IpAddr, blocks: &[(IpAddr, u8)]) -> bool {
    let bits = |address| match address {
        IpAddr::V4(v4) => (u128::from(u32::from(v4)), 32_u32),
        IpAddr::V6(v6) => (u128::from(v6), 128),
    };
    let (address, width) = bits(address);
    blocks.iter().any(|&(block, length)| {
        let (block, block_width) = bits(block);
        let host = width.checked_sub(u32::from(length));
        let differs = |host| (address ^ block).checked_shr(host).unwrap_or(0) != 0;
        block_width == width && host.is_some_and(|host| !differs(host))
    })
}

/// The IPv4 address that `address` carries, as IPv4-mapped,
/// IPv4-compatible, NAT64 (`64:ff9b::/96`), and 6to4 (`2002::/16`)
/// addresses do, or else `address`.
fn carried(address: IpAddr) -> IpAddr {
    let IpAddr::V6(v6) = address else {
        return address;
    };
    if let Some(v4) = v6.to_ipv4() {
        return IpAddr::V4(v4);
    }
    match v6.segments() {
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] | [0x2002, high, low, ..] => {
            IpAddr::V4(Ipv4Addr::from(u32::from(high) << 16 | u32::from(low)))
        }
        _ => address,
    }
}

/// Whether `address` is one of `yours`, your host's own addresses, or
/// carries one of them, as [`Connection::on_your_host`] reads.
pub fn of_your_host(address: IpAddr, yours: &[IpAddr]) -> bool {
    yours.contains(&address) || yours.contains(&carried(address))
}

/// Whether `network` has URL rules for `name`, so that the proxy reads
/// each HTTP request on a connection to it.
pub fn url_rules(network: &Network, name: &str) -> bool {
    agentfile::url_rules(&network.rules, &normal_host(name))
}

/// Whether a `+` host rule of `network` covers a connection to `name` on
/// `port` with a narrower `-` rule beneath it, so that the proxy decrypts
/// TLS to `name` and checks each request's host, because a client can reuse
/// one connection for several names, as [`Network::narrowed`] decides. A
/// harness host, one of `harness`, is never decrypted for a rule. A name is
/// in any case, with or without a final dot.
pub fn narrowed(network: &Network, harness: &[&str], name: &str, port: u16) -> bool {
    let name = &normal_host(name);
    if harness.iter().any(|host| host.eq_ignore_ascii_case(name)) {
        return false;
    }
    network.narrowed(name, port)
}

/// How the proxy decides whether it may open `connection`, to a host with
/// URL rules, before any request, as [`proxied`] decides it. It may when it
/// allows the connection before any request, or would allow a request for
/// the path of one of its `+` URL rules. It refuses the connection as cloud
/// metadata, or as a local address, when such a request would be, and else
/// as before any request.
/// Each request on it is decided again. For a host without URL rules, it
/// is what [`proxied`] decides.
pub fn could_request<'a>(
    network: &'a Network,
    harness: &[&str],
    connection: &Connection,
) -> Proxied<'a> {
    let opened = proxied(network, harness, connection);
    if opened.allows() {
        return opened;
    }
    let name = normal_host(connection.name.unwrap_or_default());
    let mut refused = opened;
    for rule in &network.rules {
        let Destination::Url {
            scheme, host, path, ..
        } = &rule.destination
        else {
            continue;
        };
        if rule.sign != Sign::Allow || *host != name {
            continue;
        }
        let request = Request {
            scheme: *scheme,
            target: path,
        };
        let connection = Connection {
            request: Some(request),
            ..*connection
        };
        match proxied(network, harness, &connection) {
            allowed if allowed.allows() => return allowed,
            refusal @ (Proxied::Metadata | Proxied::Local) => refused = refusal,
            _ => {}
        }
    }
    refused
}

/// Whether `network`, with `harness` as the harness's hosts, could allow a
/// connection to `name`, so that the resolver answers it. A harness host is
/// allowed wherever no rule decides, so only an explicit `-` rule takes it
/// away. A name is in any case, with or without a final dot. An address, or
/// an empty name, is never one to answer.
pub fn could_allow(network: &Network, harness: &[&str], name: &str) -> bool {
    // `reaches` drops the final dot itself, so it gets `name` as it came.
    let normal = normal_host(name);
    if normal.is_empty() || normal.parse::<IpAddr>().is_ok() {
        return false;
    }
    network.reaches(harness, name, None)
}

/// What decided that the resolver refuses `name`, which [`could_allow`]
/// refuses: the most specific `-` host rule that names it on every port,
/// the `-` IP rule that refuses your host's loopback for [`YOUR_HOST`], or
/// else the default.
pub fn refusing<'a>(network: &'a Network, name: &str) -> By<'a> {
    let name = &normal_host(name);
    let port = any_port(network);
    let rule = name_rule(&network.rules, name, port, None);
    if let Some(rule) = rule.filter(|rule| rule.sign == Sign::Deny) {
        return By::Rule(rule);
    }
    if name != YOUR_HOST {
        return By::Default;
    }
    // Where a `+` rule names your host, on any port, the IP rules refused
    // its loopback.
    let ports = (network.rules.iter()).filter_map(|rule| match &rule.destination {
        Destination::Host {
            port: Some(only), ..
        } => Some(*only),
        _ => None,
    });
    let loopback = [Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()];
    std::iter::once(port)
        .chain(ports)
        .filter(|&port| {
            name_rule(&network.rules, name, port, None).is_some_and(|rule| rule.sign == Sign::Allow)
        })
        .flat_map(|port| loopback.map(|address| (address, port)))
        .find_map(|(address, port)| {
            address_rule(&network.rules, address, port).filter(|rule| rule.sign == Sign::Deny)
        })
        .map_or(By::Default, By::Rule)
}

/// A port that no rule of `network` names, so that only a rule for every
/// port matches a connection on it.
pub fn any_port(network: &Network) -> u16 {
    let port = (1..=u16::MAX).find(|&port| {
        !network.rules.iter().any(|rule| match &rule.destination {
            Destination::Host { port: only, .. }
            | Destination::Address { port: only, .. }
            | Destination::Url { port: only, .. } => *only == Some(port),
        })
    });
    port.unwrap_or(0)
}

/// Something that `NETWORK` blocked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Blocked {
    /// A name the resolver wouldn't answer.
    Lookup(String),
    /// A connection the proxy refused: the name it is attributed to, if
    /// any, its real destination address, its port, and whether the address
    /// is your host's own, as [`Connection::on_your_host`] says.
    Connection {
        name: Option<String>,
        address: IpAddr,
        port: u16,
        on_your_host: bool,
    },
}

impl From<&Connection<'_>> for Blocked {
    /// `connection`, without its request.
    fn from(connection: &Connection) -> Blocked {
        Blocked::Connection {
            name: connection.name.map(str::to_owned),
            address: connection.address,
            port: connection.port,
            on_your_host: connection.on_your_host,
        }
    }
}

impl Blocked {
    /// The host it was for: the name, or else the address.
    pub fn host(&self) -> String {
        match self {
            Blocked::Lookup(name)
            | Blocked::Connection {
                name: Some(name), ..
            } => name.clone(),
            Blocked::Connection { address, .. } => address.to_string(),
        }
    }

    /// The connection it was, without a request, if it was one.
    pub fn connection(&self) -> Option<Connection<'_>> {
        match self {
            Blocked::Lookup(_) => None,
            Blocked::Connection {
                name,
                address,
                port,
                on_your_host,
            } => Some(Connection {
                name: name.as_deref(),
                address: *address,
                port: *port,
                request: None,
                on_your_host: *on_your_host,
            }),
        }
    }
}

/// The rule that, added to `network`'s rules, allows `blocked`, with
/// `harness` as the harness's hosts, as it would be written after
/// `NETWORK`. It is a rule for the host alone, or with the port where a
/// rule for the host would tie with a `-` rule or lose to one. `None` when
/// neither would allow it.
pub fn allowing(network: &Network, harness: &[&str], blocked: &Blocked) -> Option<String> {
    if let Some(connection) = blocked.connection() {
        return allowing_request(network, harness, &connection);
    }
    let name = blocked.host();
    suggest(network, blocked, |added| could_allow(added, harness, &name))
}

/// The rule that [`allowing`] suggests for `connection`, which allows the
/// connection's request too, if it has one. `None` where the request's
/// URL rules or its path decide it, because no rule for the host alone
/// beats them.
pub fn allowing_request(
    network: &Network,
    harness: &[&str],
    connection: &Connection,
) -> Option<String> {
    suggest(network, &Blocked::from(connection), |added| {
        proxied(added, harness, connection).allows()
    })
}

/// The first rule for the host of `blocked`, alone or with its port, that
/// `allows` once it is added to `network`'s rules.
fn suggest(
    network: &Network,
    blocked: &Blocked,
    allows: impl Fn(&Network) -> bool,
) -> Option<String> {
    let host = match blocked {
        Blocked::Connection {
            name: None,
            address: IpAddr::V6(v6),
            ..
        } => format!("[{v6}]"),
        _ => blocked.host(),
    };
    let mut candidates = vec![format!("+{host}")];
    if let Blocked::Connection { port, .. } = blocked {
        candidates.push(format!("+{host}:{port}"));
    }
    candidates.into_iter().find(|text| {
        let line = Instruction {
            line: 1,
            name: "NETWORK".to_owned(),
            arguments: vec![text.clone()],
            text: None,
        };
        let Ok(mut added) = Network::read(&[line]) else {
            return false;
        };
        added.default = network.default;
        added.rules.splice(..0, network.rules.iter().cloned());
        allows(&added)
    })
}

/// The normalized path of a request target, which [`decide`] matches URL
/// rules against, or `None` when a host with URL rules refuses it.
pub fn request_path(target: &str) -> Option<String> {
    if target.contains('#') {
        return None;
    }
    let path = target.split('?').next().unwrap_or_default();
    let path = unescape_unreserved(path.strip_prefix('/')?)?;
    // An empty segment is refused, but not the empty last one of `/a/`.
    if path.contains("%2F")
        || path.contains(['\\', ';'])
        || path.contains("%5C")
        || path.contains("%3B")
        || path.starts_with('/')
        || path.contains("//")
        || path
            .split('/')
            .any(|segment| segment == "." || segment == "..")
    {
        return None;
    }
    Some(format!("/{path}"))
}

/// Normalizes a path by RFC 3986 section 6.2.2: escapes of unreserved
/// characters decode, other escapes are written in uppercase, and dot
/// segments go as section 5.2.4 says. `None` when a `%` doesn't start an
/// escape of two hex digits.
pub fn normalize_path(path: &str) -> Option<String> {
    Some(remove_dot_segments(&unescape_unreserved(path)?))
}

/// The algorithm of RFC 3986 section 5.2.4.
fn remove_dot_segments(path: &str) -> String {
    let mut input = path;
    let mut output = String::with_capacity(path.len());
    while !input.is_empty() {
        if let Some(rest) = input
            .strip_prefix("../")
            .or_else(|| input.strip_prefix("./"))
        {
            input = rest;
        } else if input.starts_with("/./") {
            input = &input[2..];
        } else if input == "/." {
            input = "/";
        } else if input.starts_with("/../") || input == "/.." {
            input = if input == "/.." { "/" } else { &input[3..] };
            output.truncate(output.rfind('/').unwrap_or(0));
        } else if input == "." || input == ".." {
            input = "";
        } else {
            let start = usize::from(input.starts_with('/'));
            let end = input[start..]
                .find('/')
                .map_or(input.len(), |at| at + start);
            output.push_str(&input[..end]);
            input = &input[end..];
        }
    }
    output
}
