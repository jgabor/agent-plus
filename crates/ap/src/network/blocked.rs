//! The hosts that `NETWORK` blocked in a run, which `ap run` prints when the
//! run ends, as SPEC.md's Run section says under **Blocked hosts**.
//!
//! The network process reports each host the first time it blocks it, as
//! one message on the socket it asks for lookups on: `!`, then `lookup
//! <name>`, or `connect <name or -> <address> <port>`, with ` yours` after
//! it when the address is known to be one of your host's own. Before
//! either, `alone ` says that no rule for the host alone would allow what
//! it blocked, and it reports the host again, without it, once it blocks
//! something that such a rule would. Past [`MOST_BLOCKED`] hosts, it
//! reports `more` once, and nothing after. `ap run` reads each report as
//! data, and works out each host's rule itself, from the run's rules.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::Write;
use std::io;
use std::net::{IpAddr, SocketAddr};

use agentfile::Network;
use net::Blocked;

use super::decisions::{self, Rule};

/// The first byte of a report, which no question starts with.
pub(super) const TAG: u8 = b'!';
/// The most hosts a run reports.
pub const MOST_BLOCKED: usize = 100;

/// What `ap run` got from the network process.
#[derive(Debug, Default)]
pub struct Reports {
    pub blocked: Vec<Blocked>,
    /// The hosts of `blocked` where no rule for the host alone would allow
    /// anything that was blocked.
    pub alone: HashSet<String>,
    /// Whether the network process blocked more hosts than it reported.
    pub more: bool,
}

impl Reports {
    /// Takes one report. A host it has already is taken once, unless no
    /// rule for it alone would allow what was blocked there before.
    pub(super) fn take(&mut self, message: &[u8]) {
        match read(message) {
            Some(Read::More) => self.more = true,
            Some(Read::Blocked(blocked, alone)) => {
                let host = blocked.host();
                let known = self.blocked.iter().position(|known| known.host() == host);
                match known {
                    Some(at) if !alone && self.alone.remove(&host) => self.blocked[at] = blocked,
                    Some(_) => {}
                    None if self.blocked.len() < MOST_BLOCKED => {
                        self.blocked.push(blocked);
                        if alone {
                            self.alone.insert(host);
                        }
                    }
                    None => {}
                }
            }
            None => {}
        }
    }
}

enum Read {
    /// A host it blocked, and whether no rule for the host alone would
    /// allow anything blocked there.
    Blocked(Blocked, bool),
    More,
}

/// The report of `blocked`, which says whether no rule for its host alone
/// would allow it.
fn write(blocked: &Blocked, alone: bool) -> Vec<u8> {
    let alone = if alone { "alone " } else { "" };
    [&[TAG][..], alone.as_bytes(), text(blocked).as_bytes()].concat()
}

/// `blocked` as a report writes it, after the tag.
pub(super) fn text(blocked: &Blocked) -> String {
    match blocked {
        Blocked::Lookup(name) => format!("lookup {name}"),
        Blocked::Connection {
            name,
            address,
            port,
            on_your_host,
        } => format!(
            "connect {} {address} {port}{}",
            name.as_deref().unwrap_or("-"),
            if *on_your_host { " yours" } else { "" }
        ),
    }
}

fn read(message: &[u8]) -> Option<Read> {
    let text = std::str::from_utf8(message.strip_prefix(&[TAG])?).ok()?;
    if text == "more" {
        return Some(Read::More);
    }
    let (text, alone) = match text.strip_prefix("alone ") {
        Some(text) => (text, true),
        None => (text, false),
    };
    Some(Read::Blocked(parse(text)?, alone))
}

/// What [`text`] wrote, if it reads as a host the network process could
/// have blocked.
pub(super) fn parse(text: &str) -> Option<Blocked> {
    let words: Vec<&str> = text.split(' ').collect();
    match words[..] {
        ["lookup", name] => Some(Blocked::Lookup(host_name(name)?)),
        ["connect", name, address, port, ref yours @ ..] => Some(Blocked::Connection {
            name: match name {
                "-" => None,
                name => Some(host_name(name)?),
            },
            address: address.parse::<IpAddr>().ok()?,
            port: port.parse().ok()?,
            on_your_host: match yours {
                [] => false,
                ["yours"] => true,
                _ => return None,
            },
        }),
        _ => None,
    }
}

/// `name`, if it is a name the resolver could have read: letters, digits,
/// hyphens, underscores, and dots. Nothing else reaches your terminal.
fn host_name(name: &str) -> Option<String> {
    let fits = !name.is_empty()
        && name.len() <= 253
        && (name.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte));
    fits.then(|| name.to_owned())
}

/// The network process's side: it reports each decision, as
/// [`super::decisions`] says, and each host it blocks once.
pub(super) struct Reporter {
    fd: i32,
    /// The hosts reported, and whether no rule for the host alone would
    /// allow anything blocked there.
    hosts: RefCell<HashMap<String, bool>>,
    /// The rules and the harness's hosts, which name what decided.
    network: Network,
    harness: Vec<String>,
    /// The name the resolver refused in the last decision reported, which a
    /// lookup of its other records doesn't report again.
    refused: RefCell<Option<String>>,
}

impl Reporter {
    /// Reports on `fd`, the socket the process asks for lookups on, which
    /// it may write to once confined, the decisions of `network`, with
    /// `harness` as the harness's hosts.
    pub(super) fn new(fd: i32, network: Network, harness: Vec<String>) -> Reporter {
        Reporter {
            fd,
            hosts: RefCell::new(HashMap::new()),
            network,
            harness,
            refused: RefCell::new(None),
        }
    }

    /// Reports a connection that the proxy allows or not, or the request
    /// on it, and the rule that decided.
    pub(super) fn decided(&self, allow: bool, connection: &net::Connection) {
        let harness: Vec<&str> = self.harness.iter().map(String::as_str).collect();
        // Before any request, the proxy decides a connection as
        // `could_request` does, which names cloud metadata and local
        // addresses on a host with URL rules too.
        let proxied = match connection.request {
            None => net::could_request(&self.network, &harness, connection),
            Some(_) => net::proxied(&self.network, &harness, connection),
        };
        let net::Connection {
            name,
            address,
            port,
            request,
            ..
        } = *connection;
        let rule = Rule::decided(&self.network, proxied, (name, Some(address)), port, request);
        self.send_decision(allow, &rule, connection);
    }

    /// Reports `connection`, a flow that the proxy refused by `rule`, which
    /// no rule for the host could change: what came wasn't HTTP that the
    /// name's URL rules could decide, UDP or TCP that the request check
    /// refused, it was UDP to a host the proxy decrypts, which it can't, or
    /// the name got no address, or no name has the address, and its address
    /// is the one the guest connected to.
    pub(super) fn refused(&self, rule: &Rule, connection: &net::Connection) {
        self.send_decision(false, rule, connection);
    }

    /// Reports a connection to `destination`, an address in the resolver's
    /// pool that no name has, which the proxy refuses whatever the rules
    /// say. The rule is theirs where they deny it too. It is no host, so it
    /// isn't noted as one.
    pub(super) fn unnamed(&self, destination: SocketAddr) {
        let harness: Vec<&str> = self.harness.iter().map(String::as_str).collect();
        let connection = net::Connection {
            name: None,
            address: destination.ip(),
            port: destination.port(),
            request: None,
            on_your_host: false,
        };
        match net::proxied(&self.network, &harness, &connection).allows() {
            true => self.refused(&Rule::Pool, &connection),
            false => self.decided(false, &connection),
        }
    }

    fn send_decision(&self, allow: bool, rule: &Rule, connection: &net::Connection) {
        let message = decisions::write(allow, rule, &connection.into());
        if self.send(&message).is_ok() {
            *self.refused.borrow_mut() = None;
        }
    }

    /// Reports `blocked`, as a decision, and as a host unless its host was
    /// reported already. A reverse lookup, of the name for an address, is
    /// no host, so it isn't reported.
    pub(super) fn report(&self, blocked: Blocked) {
        if let Some(connection) = blocked.connection() {
            return self.blocked(&connection);
        }
        let name = blocked.host();
        if name.ends_with(".in-addr.arpa")
            || name.ends_with(".ip6.arpa")
            || name.parse::<IpAddr>().is_ok()
        {
            return;
        }
        let mut refused = self.refused.borrow_mut();
        if refused.as_ref() != Some(&name) {
            let rule = Rule::by(&self.network, net::refusing(&self.network, &name));
            if self.send(&decisions::write(false, &rule, &blocked)).is_ok() {
                *refused = Some(name);
            }
        }
        drop(refused);
        let harness: Vec<&str> = self.harness.iter().map(String::as_str).collect();
        let alone = net::allowing(&self.network, &harness, &blocked).is_none();
        self.note(&blocked, alone);
    }

    /// Reports a connection that the proxy refused, or a request on one
    /// that it denied, as a decision, and its host as
    /// [`Reporter::report`] does.
    pub(super) fn blocked(&self, connection: &net::Connection) {
        self.decided(false, connection);
        let harness: Vec<&str> = self.harness.iter().map(String::as_str).collect();
        let alone = net::allowing_request(&self.network, &harness, connection).is_none();
        self.note(&connection.into(), alone);
    }

    /// Notes the host of `blocked`, and whether no rule for the host alone
    /// would allow it, unless it was noted already. A host noted as one
    /// that no such rule would allow is noted again once one would.
    fn note(&self, blocked: &Blocked, alone: bool) {
        let mut hosts = self.hosts.borrow_mut();
        let host = blocked.host();
        let more = hosts.len() == MOST_BLOCKED && !hosts.contains_key(&host);
        let message = match hosts.get(&host) {
            Some(&known) if alone || !known => return,
            Some(_) => write(blocked, alone),
            None if hosts.len() > MOST_BLOCKED => return,
            None if more => [&[TAG][..], b"more"].concat(),
            None => write(blocked, alone),
        };
        // The socket doesn't wait. A report that doesn't fit is sent again
        // the next time the host is blocked. Past `more`, nothing is.
        if self.send(&message).is_ok() {
            hosts.insert(host, alone && !more);
        }
    }

    /// Sends `message`, which fails when it doesn't fit.
    pub(super) fn send(&self, message: &[u8]) -> io::Result<()> {
        // SAFETY: `message` holds the bytes the call reads.
        let sent = unsafe { libc::write(self.fd, message.as_ptr().cast(), message.len()) };
        match sent {
            0.. => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// What `ap run` prints when a run ends, for the network process's `args`,
/// which [`super::arguments`] made, or `None` when it blocked nothing.
pub fn report(args: &[OsString], reports: &Reports) -> Option<String> {
    if reports.blocked.is_empty() {
        return None;
    }
    let (network, harness) = super::rules(args).ok()?;
    let harness: Vec<&str> = harness.iter().map(String::as_str).collect();
    let hosts: Vec<String> = reports.blocked.iter().map(Blocked::host).collect();
    let width = hosts.iter().map(String::len).max().unwrap_or(0);
    let count = match hosts.len() {
        1 => "1 host".to_owned(),
        count => format!("{count} hosts"),
    };
    let mut text = format!("ap: NETWORK blocked {count}. The rule beside each would allow it:\n");
    for (blocked, host) in reports.blocked.iter().zip(&hosts) {
        let allowing = match reports.alone.contains(host) {
            true => None,
            false => net::allowing(&network, &harness, blocked),
        };
        let rule = match (allowing, blocked) {
            (Some(rule), _) => format!("NETWORK {rule}"),
            // SPEC.md's NETWORK, under **Your host**.
            (
                None,
                Blocked::Connection {
                    name: None,
                    address,
                    ..
                },
            ) if agentfile::refused(*address) => {
                "your host's loopback, which only host.ap.internal reaches".to_owned()
            }
            // SPEC.md's NETWORK, under **Cloud metadata and local
            // addresses**.
            (None, _) => (blocked.connection())
                .and_then(|connection| by_ip_rule_alone(&network, &harness, &connection))
                .and_then(|rule| rule.named(&[]))
                .unwrap_or_else(|| "no rule for this host alone allows it".to_owned()),
        };
        let _ = writeln!(text, "  {host:width$}  {rule}");
    }
    if reports.more {
        let _ = writeln!(text, "  and others, left out past the first {MOST_BLOCKED}");
    }
    Some(text)
}

/// What refuses `connection` because only an IP rule reaches its address, if
/// that is why: cloud metadata, or a local address.
fn by_ip_rule_alone(
    network: &Network,
    harness: &[&str],
    connection: &net::Connection,
) -> Option<Rule> {
    match net::could_request(network, harness, connection) {
        net::Proxied::Metadata => Some(Rule::Metadata),
        net::Proxied::Local => Some(Rule::Local),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_reads_back() {
        let reports = [
            Blocked::Lookup("example.com".to_owned()),
            Blocked::Connection {
                name: None,
                address: "2001:db8::7".parse().unwrap(),
                port: 443,
                on_your_host: true,
            },
            Blocked::Connection {
                name: Some("host.ap.internal".to_owned()),
                address: "127.0.0.1".parse().unwrap(),
                port: 22,
                on_your_host: false,
            },
        ];
        for blocked in reports {
            for alone in [false, true] {
                let read = read(&write(&blocked, alone));
                assert!(
                    matches!(&read, Some(Read::Blocked(read, was)) if *read == blocked && *was == alone)
                );
            }
        }
        assert!(matches!(read(b"!more"), Some(Read::More)));
        // Nothing that could change your terminal gets through.
        assert!(read(b"!lookup \x1b[2Jexample.com").is_none());
        assert!(read(b"!connect - 192.0.2.1 99999").is_none());
        assert!(read(b"!connect - 192.0.2.1 443 mine").is_none());
        assert!(read(b"lookup example.com").is_none());
    }

    // spec(Run): It lists each host once, and at most 100 hosts, and then says that it left others out.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_run_lists_each_host_once_and_at_most_100() {
        let (mine, theirs) = super::super::link().unwrap();
        // The socket doesn't wait, as in the network process, and `ap run`
        // reads as the reports arrive. So what fits in the socket's buffer,
        // which differs between machines, decides nothing here.
        let theirs = std::os::unix::net::UnixDatagram::from(theirs);
        theirs.set_nonblocking(true).unwrap();
        let mine = std::os::unix::net::UnixDatagram::from(mine);
        mine.set_nonblocking(true).unwrap();
        let reporter = Reporter::new(
            std::os::fd::AsRawFd::as_raw_fd(&theirs),
            super::super::rules(&super::super::arguments(&[], &[]))
                .unwrap()
                .0,
            Vec::new(),
        );
        let mut reports = Reports::default();
        let mut buffer = [0; 512];
        for round in 0..2 {
            for host in 0..150 {
                reporter.report(Blocked::Lookup(format!("host{host}.example")));
                let port = 80 + round;
                let address = format!("192.0.2.{host}").parse().unwrap();
                reporter.report(Blocked::Connection {
                    name: None,
                    address,
                    port,
                    on_your_host: false,
                });
                while let Ok(len @ 1..) = mine.recv(&mut buffer) {
                    reports.take(&buffer[..len]);
                }
            }
        }
        let args = super::super::arguments(&[], &[]);
        let text = report(&args, &reports).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            "ap: NETWORK blocked 100 hosts. The rule beside each would allow it:"
        );
        assert_eq!(lines.len(), 1 + 100 + 1, "{text}");
        assert_eq!(
            lines[1].split_whitespace().collect::<Vec<_>>(),
            ["host0.example", "NETWORK", "+host0.example"]
        );
        assert_eq!(
            lines[2].split_whitespace().collect::<Vec<_>>(),
            ["192.0.2.0", "NETWORK", "+192.0.2.0"]
        );
        assert_eq!(lines[101], "  and others, left out past the first 100");
        let hosts: HashSet<&str> = lines[1..101]
            .iter()
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        assert_eq!(hosts.len(), 100, "{text}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_report_that_didn_t_fit_is_sent_the_next_time() {
        let (mine, theirs) = super::super::link().unwrap();
        let theirs = std::os::unix::net::UnixDatagram::from(theirs);
        theirs.set_nonblocking(true).unwrap();
        while theirs.send(b"!filler").is_ok() {}
        let reporter = Reporter::new(
            std::os::fd::AsRawFd::as_raw_fd(&theirs),
            super::super::rules(&super::super::arguments(&[], &[]))
                .unwrap()
                .0,
            Vec::new(),
        );
        let blocked = Blocked::Lookup("example.com".to_owned());
        reporter.report(blocked.clone());
        let mine = std::os::unix::net::UnixDatagram::from(mine);
        mine.set_nonblocking(true).unwrap();
        let mut buffer = [0; 512];
        let mut drained = Vec::new();
        while let Ok(len @ 1..) = mine.recv(&mut buffer) {
            drained.push(buffer[..len].to_vec());
        }
        assert!(drained.iter().all(|message| message == b"!filler"));
        reporter.report(blocked);
        let len = mine.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..len], b"!deny default lookup example.com");
        let len = mine.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..len], b"!lookup example.com");
    }

    // spec(ap logs): On a host with URL rules, the rule can also be the request path, or, for traffic that isn't HTTP, the host's URL rules.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_request_denied_on_your_host_names_what_denied_it() {
        let (mine, theirs) = super::super::link().unwrap();
        let args: Vec<OsString> = [
            "--",
            "-",
            "+https://host.ap.internal/allowed",
            "-https://host.ap.internal/allowed/secret",
            "+127.0.0.1",
        ]
        .map(OsString::from)
        .to_vec();
        let (network, _) = super::super::rules(&args).unwrap();
        let reporter = Reporter::new(
            std::os::fd::AsRawFd::as_raw_fd(&theirs),
            network,
            Vec::new(),
        );
        let address = "127.0.0.1".parse().unwrap();
        for target in ["/other", "/allowed/secret", "/allowed/../x"] {
            reporter.blocked(&net::Connection {
                name: Some("host.ap.internal"),
                address,
                port: 443,
                request: Some(net::Request {
                    scheme: agentfile::Scheme::Https,
                    target,
                }),
                on_your_host: false,
            });
        }
        reporter.refused(
            &Rule::NotHttp,
            &net::Connection {
                name: Some("host.ap.internal"),
                address,
                port: 443,
                request: None,
                on_your_host: false,
            },
        );
        let mine = std::os::unix::net::UnixDatagram::from(mine);
        mine.set_nonblocking(true).unwrap();
        let mut buffer = [0; 512];
        let mut rules = Vec::new();
        while let Ok(len @ 1..) = mine.recv(&mut buffer) {
            if let Some((_, rule, _)) = decisions::read(&buffer[..len]) {
                rules.push(rule);
            }
        }
        // A `+` rule never names a denial, and the IP rule doesn't reach a
        // request that its path decides.
        assert_eq!(
            rules,
            [Rule::Default, Rule::Numbered(1), Rule::Path, Rule::NotHttp]
        );
    }

    // spec(Run): It leaves out what a host's URL rules refuse because it isn't HTTP, UDP included.
    #[cfg(target_os = "linux")]
    #[test]
    fn traffic_that_url_rules_refuse_as_not_http_is_no_blocked_host() {
        let (mine, theirs) = super::super::link().unwrap();
        let args: Vec<OsString> = ["--", "+", "-https://example.com/secret"]
            .map(OsString::from)
            .to_vec();
        let (network, _) = super::super::rules(&args).unwrap();
        let reporter = Reporter::new(
            std::os::fd::AsRawFd::as_raw_fd(&theirs),
            network,
            Vec::new(),
        );
        let address = "192.0.2.7".parse().unwrap();
        // UDP, and TCP that isn't HTTP.
        for port in [443, 22] {
            reporter.refused(
                &Rule::NotHttp,
                &net::Connection {
                    name: Some("example.com"),
                    address,
                    port,
                    request: None,
                    on_your_host: false,
                },
            );
        }
        drop(theirs);
        let mine = std::os::unix::net::UnixDatagram::from(mine);
        let mut reports = Reports::default();
        let mut buffer = [0; 512];
        let mut decisions = 0;
        while let Ok(len @ 1..) = mine.recv(&mut buffer) {
            decisions += usize::from(decisions::read(&buffer[..len]).is_some());
            reports.take(&buffer[..len]);
        }
        assert_eq!(decisions, 2);
        assert_eq!(report(&args, &reports), None);
    }

    // spec(Run): Where no rule for a host alone would allow what it blocked, such as a request that a `-` URL rule denies, it says so.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_denied_request_gets_a_rule_only_where_the_rule_would_allow_it() {
        let (mine, theirs) = super::super::link().unwrap();
        let args: Vec<OsString> = [
            "--",
            "-",
            "+https://example.com/open",
            "-https://example.com/open/secret",
            "-https://example.net/secret",
            "+https://example.org/open",
            "-example.org:8080",
        ]
        .map(OsString::from)
        .to_vec();
        let (network, _) = super::super::rules(&args).unwrap();
        let reporter = Reporter::new(
            std::os::fd::AsRawFd::as_raw_fd(&theirs),
            network,
            Vec::new(),
        );
        let address = "93.184.215.14".parse().unwrap();
        let deny = |name, target| {
            reporter.blocked(&net::Connection {
                name: Some(name),
                address,
                port: 443,
                request: Some(net::Request {
                    scheme: agentfile::Scheme::Https,
                    target,
                }),
                on_your_host: false,
            });
        };
        // A rule for the host would allow the second request, and only it.
        deny("example.com", "/open/secret");
        deny("example.com", "/other");
        // None would allow this one.
        deny("example.net", "/secret");
        // No rule for the host alone would allow the connection, but one
        // would allow the request after it, and nothing after that changes it.
        reporter.report(Blocked::Connection {
            name: Some("example.org".to_owned()),
            address,
            port: 8080,
            on_your_host: false,
        });
        deny("example.org", "/other");
        deny("example.org", "/open/../x");
        drop(theirs);
        let mine = std::os::unix::net::UnixDatagram::from(mine);
        let mut reports = Reports::default();
        let mut buffer = [0; 512];
        while let Ok(len @ 1..) = mine.recv(&mut buffer) {
            reports.take(&buffer[..len]);
        }
        let text = report(&args, &reports).unwrap();
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "  example.com  NETWORK +example.com",
                "  example.net  no rule for this host alone allows it",
                "  example.org  NETWORK +example.org",
            ],
            "{text}"
        );
    }

    #[test]
    fn a_host_no_rule_of_its_own_allows_says_why() {
        let args: Vec<OsString> = ["--", "+", "-example.com"].map(OsString::from).to_vec();
        let reports = Reports {
            blocked: vec![
                Blocked::Lookup("example.com".to_owned()),
                Blocked::Connection {
                    name: None,
                    address: "127.0.0.1".parse().unwrap(),
                    port: 8080,
                    on_your_host: false,
                },
            ],
            ..Reports::default()
        };
        let text = report(&args, &reports).unwrap();
        assert!(
            text.contains("example.com  no rule for this host alone"),
            "{text}"
        );
        assert!(text.contains("127.0.0.1    your host's loopback"), "{text}");
        assert_eq!(report(&args, &Reports::default()), None);
    }

    // spec(Run): Where a host or URL rule, or a harness host, would allow a connection to cloud metadata or a local address that the default `-` denies, it gives the same reason as `ap logs`, cloud metadata or a local address.
    #[test]
    fn a_name_at_an_address_only_an_ip_rule_reaches_names_the_address() {
        let args = [
            "api.test",
            "--",
            "-",
            "+own.test",
            "+https://url.test/latest",
        ]
        .map(OsString::from);
        for (address, why) in [
            ("169.254.169.254", "cloud metadata"),
            ("10.20.0.5", "a local address"),
        ] {
            let at = |name: &str| Blocked::Connection {
                name: Some(name.to_owned()),
                address: address.parse().unwrap(),
                port: 443,
                on_your_host: false,
            };
            let reports = Reports {
                blocked: ["own.test", "url.test", "api.test"].map(at).to_vec(),
                ..Reports::default()
            };
            let text = report(&args, &reports).unwrap();
            let lines: Vec<&str> = text.lines().skip(1).collect();
            assert_eq!(
                lines,
                [
                    format!("  own.test  {why}, which only an IP rule reaches"),
                    format!("  url.test  {why}, which only an IP rule reaches"),
                    format!("  api.test  {why}, which only an IP rule reaches"),
                ],
                "{text}"
            );
        }
    }

    // spec(Run): Where no rule for a host alone would allow what it blocked, such as a request that a `-` URL rule denies, it says so.
    // spec(Run): Where a host or URL rule, or a harness host, would allow a connection to cloud metadata or a local address that the default `-` denies, it gives the same reason as `ap logs`, cloud metadata or a local address.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_refused_at_your_host_s_own_address_names_a_local_address() {
        let (mine, theirs) = super::super::link().unwrap();
        let args = [
            "api.test",
            "--",
            "-",
            "+own.test",
            "+https://url.test/latest",
        ]
        .map(OsString::from);
        let (network, harness) = super::super::rules(&args).unwrap();
        let reporter = Reporter::new(std::os::fd::AsRawFd::as_raw_fd(&theirs), network, harness);
        // A public address, which is local only because it is your host's.
        for name in ["own.test", "url.test", "api.test"] {
            reporter.blocked(&net::Connection {
                name: Some(name),
                address: "93.184.215.14".parse().unwrap(),
                port: 443,
                request: None,
                on_your_host: true,
            });
        }
        drop(theirs);
        let mine = std::os::unix::net::UnixDatagram::from(mine);
        let mut reports = Reports::default();
        let mut buffer = [0; 512];
        while let Ok(len @ 1..) = mine.recv(&mut buffer) {
            reports.take(&buffer[..len]);
        }
        let text = report(&args, &reports).unwrap();
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "  own.test  a local address, which only an IP rule reaches",
                "  url.test  a local address, which only an IP rule reaches",
                "  api.test  a local address, which only an IP rule reaches",
            ]
        );
    }

    #[test]
    fn each_host_is_taken_once() {
        let mut reports = Reports::default();
        reports.take(b"!connect - 192.0.2.1 443");
        reports.take(b"!connect - 192.0.2.1 80");
        reports.take(b"!lookup example.com");
        assert_eq!(reports.blocked.len(), 2, "{reports:?}");
    }
}
