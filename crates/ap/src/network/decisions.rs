//! A run's network decisions, which `ap logs` prints after the run's output,
//! as SPEC.md's `ap logs` section says.
//!
//! The network process reports each connection it decides, and each name
//! that the resolver refuses, as one message on the socket it asks for
//! lookups on: `!`, `allow` or `deny`, the rule that decided, then what it
//! decided, as [`super::blocked`] writes a host it blocked. The rule is the
//! number of a `NETWORK` rule, from 0 in the order of the run's rules, or
//! `default`, `harness`, `loopback`, `metadata`, `local`, `path`, `http`,
//! `decryption`, `unresolved`, or `pool`.
//! `ap run` reads each report as data, and keeps it in the run's log, with
//! the time it came and the rule as the Agentfile wrote it.
//!
//! `ap inspect --network` names the rule that decides a destination the
//! same way, as SPEC.md's `ap inspect` section says, from the same
//! functions of [`net`] that the network process decides with.

use std::ffi::OsString;
use std::net::{IpAddr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

use agentfile::{Destination, Instruction, Network, Scheme, Sign};
use net::{Blocked, By, Connection, Proxied, Request};

use super::blocked::{self, TAG};
use super::proxy::{self, NoUdp};
use super::secrets::Injection;
use crate::runs::{self, Log};

/// What decided.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Rule {
    /// The rule with this number.
    Numbered(usize),
    Default,
    /// A harness host that no rule decides.
    Harness,
    /// Your host's loopback, which only a `+` rule for
    /// [`net::YOUR_HOST`] reaches.
    Loopback,
    /// A cloud metadata address, which only an IP rule reaches when a name
    /// would allow it.
    Metadata,
    /// A local address that isn't cloud metadata, which only an IP rule
    /// reaches when a name would allow it.
    Local,
    /// The request path.
    Path,
    /// The host's URL rules, under which only HTTP passes.
    NotHttp,
    /// The proxy's decryption of a host with no URL rules, which only TCP
    /// passes.
    Decryption,
    /// Your host's resolver, which gave the name no address to connect to.
    Unresolved,
    /// The resolver's pool, where no name has the address.
    Pool,
}

impl Rule {
    /// The rule of `network` that `by` names.
    pub(super) fn by(network: &Network, by: By) -> Rule {
        match by {
            By::Rule(rule) => (network.rules.iter())
                .position(|known| std::ptr::eq(known, rule))
                .map_or(Rule::Default, Rule::Numbered),
            By::Default => Rule::Default,
            By::Path => Rule::Path,
        }
    }

    /// The rule of `network` that decided `proxied`.
    pub(super) fn proxied(network: &Network, proxied: Proxied) -> Rule {
        match proxied {
            Proxied::Decided(decision) => Rule::by(network, decision.by),
            Proxied::Harness => Rule::Harness,
            Proxied::HarnessByDefault => Rule::Default,
            Proxied::Loopback => Rule::Loopback,
            Proxied::Metadata => Rule::Metadata,
            Proxied::Local => Rule::Local,
        }
    }

    /// The rule of `network` that decided a connection to `name` at
    /// `address` on `port`, with `request` on it, which [`net::proxied`]
    /// decided as `proxied`, or [`net::by_name`] did, without an address.
    pub(super) fn decided(
        network: &Network,
        proxied: Proxied,
        (name, address): (Option<&str>, Option<IpAddr>),
        port: u16,
        request: Option<Request>,
    ) -> Rule {
        if !(proxied == Proxied::Loopback && (request.is_some() || address.is_none())) {
            return Rule::proxied(network, proxied);
        }
        // A request on a connection to your host, which got there, or a
        // connection to your host by name alone, is denied by a `-` rule,
        // its path, or else the default, not by its loopback, and never by
        // a `+` IP rule.
        let decision = match (name, address) {
            (_, Some(address)) => {
                let connection = Connection {
                    name,
                    address,
                    port,
                    request,
                    on_your_host: false,
                };
                net::decide(&network.rules, Sign::Deny, &connection)
            }
            (Some(name), None) => {
                net::decide_by_name(&network.rules, Sign::Deny, name, port, request)
            }
            (None, None) => return Rule::Default,
        };
        match decision {
            net::Decision {
                sign: Sign::Deny,
                by,
            } => Rule::by(network, by),
            _ => Rule::Default,
        }
    }

    /// What `ap logs` calls this rule, of `rules`, which [`written`] gave.
    pub(super) fn named(&self, rules: &[String]) -> Option<String> {
        Some(match self {
            Rule::Numbered(number) => format!("NETWORK {}", rules.get(*number)?),
            Rule::Default => "the default".to_owned(),
            Rule::Harness => "the harness's hosts".to_owned(),
            Rule::Loopback => {
                "your host's loopback, which only host.ap.internal reaches".to_owned()
            }
            Rule::Metadata => "cloud metadata, which only an IP rule reaches".to_owned(),
            Rule::Local => "a local address, which only an IP rule reaches".to_owned(),
            Rule::Path => "the request path".to_owned(),
            Rule::NotHttp => "the host's URL rules, which only HTTP meets".to_owned(),
            Rule::Decryption => "the host's decryption, which only TCP passes".to_owned(),
            Rule::Unresolved => "no address from your host's resolver".to_owned(),
            Rule::Pool => "the resolver's pool, where no name has this address".to_owned(),
        })
    }
}

/// The rules in a network process's `args`, which [`super::arguments`]
/// made, as the Agentfile wrote them, in their order. A bare rule sets the
/// default, and has no number.
fn written(args: &[OsString]) -> Vec<String> {
    let rules = args.iter().position(|arg| arg == super::RULES);
    let rules = rules.map_or(&[][..], |at| &args[at + 1..]);
    (rules.iter())
        .filter_map(|arg| {
            let text = arg.to_str()?;
            let read = Network::read(&[line(text)]).ok()?;
            (!read.rules.is_empty()).then(|| text.to_owned())
        })
        .collect()
}

/// `text` as the argument of a `NETWORK` line.
fn line(text: &str) -> Instruction {
    Instruction {
        line: 1,
        name: "NETWORK".to_owned(),
        arguments: vec![text.to_owned()],
        text: None,
    }
}

/// A destination that `ap inspect --network` asks about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asked {
    /// A name, on its port, if one is known. A URL also has its request: its
    /// scheme, and its target, from the path on.
    Name {
        name: String,
        port: Option<u16>,
        request: Option<(Scheme, String)>,
    },
    Address {
        address: IpAddr,
        port: Option<u16>,
    },
}

impl Asked {
    /// Reads a destination as a `NETWORK` rule writes one, without its
    /// sign: a URL, a host, a host with a port, or an address with or
    /// without a port. A URL's path may be one that a rule can't have,
    /// since the proxy decides such a path too. The error says what is
    /// wrong.
    pub fn read(text: &str) -> Result<Asked, String> {
        let shown = agentfile::print_argument(text);
        if text.starts_with(['+', '-']) {
            return Err(format!(
                "`{shown}` is a rule. Ask about its destination without the sign, or add the rule to a run with `ap run --network`"
            ));
        }
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(format!(
                "`{shown}` isn't a destination: a URL, a host, or an address"
            ));
        }
        let unread = |errors: Vec<agentfile::Error>| {
            let messages: Vec<String> = errors.into_iter().map(|error| error.message).collect();
            messages.join("; ")
        };
        // A URL's authority is read as a rule's, and its target as the proxy
        // reads a request's.
        let (rule, target) = match text.split_once("://") {
            Some((scheme, rest)) => {
                let (authority, target) = split_url_target(rest);
                (format!("+{scheme}://{authority}"), Some(target))
            }
            None => (format!("+{text}"), None),
        };
        let read = Network::read(&[line(&rule)]).map_err(unread)?;
        let Some(rule) = read.rules.into_iter().next() else {
            return Err(format!("`{shown}` isn't a destination"));
        };
        match (rule.destination, target) {
            (
                Destination::Url {
                    scheme, host, port, ..
                },
                Some(target),
            ) => Ok(Asked::Name {
                name: host,
                port: Some(port.unwrap_or(scheme.port())),
                request: Some((scheme, target)),
            }),
            (Destination::Host { name, port }, None) => Ok(Asked::Name {
                name,
                port,
                request: None,
            }),
            (
                Destination::Address {
                    network,
                    prefix,
                    port,
                },
                None,
            ) if prefix == if network.is_ipv4() { 32 } else { 128 } => Ok(Asked::Address {
                address: network,
                port,
            }),
            _ => Err(format!(
                "`{shown}` is a block of addresses. Ask about one address"
            )),
        }
    }

    /// Reads a remote server's URL (`http`, `https`, `ws`, or `wss`), whose
    /// host may be a name or an IP address, with its port (defaulting to the
    /// scheme's) and its request target. A user before the host changes
    /// nothing, and a port that a `${VAR}` stands for isn't known. `None` when
    /// the URL has no host a `NETWORK` rule can name, such as one a `${VAR}`
    /// stands for.
    pub fn url(text: &str) -> Option<Asked> {
        let (scheme, rest) = text.split_once("://")?;
        let scheme = match scheme.to_ascii_lowercase().as_str() {
            "http" | "ws" => Scheme::Http,
            "https" | "wss" => Scheme::Https,
            _ => return None,
        };
        let (authority, target) = split_url_target(rest);
        let (_, host, port) = agentfile::split_authority(authority);
        // Strip at most one trailing dot from a hostname or IPv4 address so
        // FQDN URLs match as `agentfile::normal_host` does.
        let host = host.strip_suffix('.').unwrap_or(host);
        let known = !port.starts_with(':') || crate::adapter::references(port).is_empty();
        let port = if known { port } else { "" };
        let on = |port: Option<u16>| known.then(|| port.unwrap_or(scheme.port()));
        match Asked::read(&format!("{host}{port}")).ok()? {
            Asked::Name { name, port, .. } => Some(Asked::Name {
                name,
                port: on(port),
                request: Some((scheme, target)),
            }),
            Asked::Address { address, port } => Some(Asked::Address {
                address,
                port: on(port),
            }),
        }
    }

    /// Whether this destination is on the guest's own loopback (`localhost`,
    /// or a loopback or unspecified address), which never leaves the guest
    /// and never meets `NETWORK`.
    pub fn is_guest_loopback(&self) -> bool {
        match self {
            Asked::Name { name, .. } => name == "localhost",
            Asked::Address { address, .. } => agentfile::refused(*address),
        }
    }

    /// The destination's host, as a name or an address, without port or path.
    pub fn host(&self) -> String {
        match self {
            Asked::Name { name, .. } => name.clone(),
            Asked::Address { address, .. } => address.to_string(),
        }
    }

    /// The rule that [`net::allowing`] suggests for this destination: for a
    /// name lookup, or for a connection to an address on its port. Without a
    /// port, it is the address's rule for every port, if that allows some.
    pub fn allowing(&self, network: &Network, harness: &[&str]) -> Option<String> {
        let connection = |address, port| {
            let blocked = Blocked::Connection {
                name: None,
                address,
                port,
                on_your_host: false,
            };
            net::allowing(network, harness, &blocked)
        };
        match *self {
            Asked::Name { ref name, .. } => {
                net::allowing(network, harness, &Blocked::Lookup(name.clone()))
            }
            Asked::Address {
                address,
                port: Some(port),
            } => connection(address, port),
            Asked::Address {
                address,
                port: None,
            } => (network.ports().into_iter()).find_map(|port| {
                connection(address, port).filter(|rule| !rule.ends_with(&format!(":{port}")))
            }),
        }
    }

    /// The rule that denies this destination under the network process's
    /// `args`, named as `ap inspect --network` names it, or `None` when the
    /// destination is allowed, on the guest's own loopback, or `args` can't
    /// be read. Without a port, it is denied only when it is on every port.
    pub fn denied(&self, args: &[OsString]) -> Option<String> {
        if self.is_guest_loopback() {
            return None;
        }
        let (Asked::Name { port, .. } | Asked::Address { port, .. }) = self;
        if port.is_none() {
            let (network, _) = super::rules(args).ok()?;
            for some in network.ports() {
                let mut asked = self.clone();
                let (Asked::Name { port, .. } | Asked::Address { port, .. }) = &mut asked;
                *port = Some(some);
                asked.denied(args)?;
            }
        }
        // What a secret is bound to never changes which rule decides.
        let answer = answer(args, &Injection::default(), self)?;
        (!answer.allows).then_some(answer.rule)
    }
}

/// Splits the part of a URL after `<scheme>://` into its authority and its
/// request target, starting with `/`.
fn split_url_target(rest: &str) -> (&str, String) {
    let at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, target) = rest.split_at(at);
    let target = match target.starts_with('/') {
        true => target.to_owned(),
        false => format!("/{target}"),
    };
    (authority, target)
}

/// What `ap inspect --network` answers.
#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    /// Whether the rules allow the destination.
    pub allows: bool,
    /// The rule that decides, as `ap logs` names it.
    pub rule: String,
    /// Why the proxy refuses UDP to a name without a request, if it does: on
    /// its port, or on some port when it has none.
    pub no_udp: Option<NoUdp>,
}

/// Whether the network process with `args`, which [`super::arguments`]
/// made, allows a connection to `asked`, the rule that decides, and, with
/// the bound hosts of `injection`, why it refuses UDP. A name is decided by
/// name alone, as before it resolves, and a destination without a port on a
/// port that no rule names. `None` when `args` can't be read.
pub fn answer(args: &[OsString], injection: &Injection, asked: &Asked) -> Option<Answer> {
    let (network, harness) = super::rules(args).ok()?;
    let harness: Vec<&str> = harness.iter().map(String::as_str).collect();
    let any_port = net::any_port(&network);
    let (allows, rule) = match asked {
        Asked::Address { address, port } => {
            let port = port.unwrap_or(any_port);
            let connection = Connection {
                name: None,
                address: *address,
                port,
                request: None,
                on_your_host: false,
            };
            let proxied = net::proxied(&network, &harness, &connection);
            (proxied.allows(), Rule::proxied(&network, proxied))
        }
        Asked::Name {
            name,
            port,
            request,
        } => {
            let port = port.unwrap_or(any_port);
            let request = (request.as_ref()).map(|(scheme, target)| Request {
                scheme: *scheme,
                target,
            });
            let proxied = net::by_name(&network, &harness, name, port, request);
            let rule = Rule::decided(&network, proxied, (Some(name), None), port, request);
            (proxied.allows(), rule)
        }
    };
    let no_udp = match asked {
        Asked::Name {
            name,
            port,
            request: None,
        } => {
            // A key's host gets no UDP on any port, and every other host that
            // the proxy decrypts gets none on QUIC's.
            let port = port.unwrap_or(Scheme::Https.port());
            proxy::no_udp(&network, &harness, injection, name, port)
        }
        _ => None,
    };
    Some(Answer {
        allows,
        rule: rule.named(&written(args))?,
        no_udp,
    })
}

/// The report of a decision: whether it allows, the rule that decided, and
/// what it decided.
pub(super) fn write(allow: bool, rule: &Rule, about: &Blocked) -> Vec<u8> {
    let verdict = if allow { "allow" } else { "deny" };
    let rule = match rule {
        Rule::Numbered(number) => number.to_string(),
        Rule::Default => "default".to_owned(),
        Rule::Harness => "harness".to_owned(),
        Rule::Loopback => "loopback".to_owned(),
        Rule::Metadata => "metadata".to_owned(),
        Rule::Local => "local".to_owned(),
        Rule::Path => "path".to_owned(),
        Rule::NotHttp => "http".to_owned(),
        Rule::Decryption => "decryption".to_owned(),
        Rule::Unresolved => "unresolved".to_owned(),
        Rule::Pool => "pool".to_owned(),
    };
    let text = format!("{verdict} {rule} {}", blocked::text(about));
    [&[TAG][..], text.as_bytes()].concat()
}

pub(super) fn read(message: &[u8]) -> Option<(bool, Rule, Blocked)> {
    let text = std::str::from_utf8(message.strip_prefix(&[TAG])?).ok()?;
    let (verdict, text) = text.split_once(' ')?;
    let (rule, text) = text.split_once(' ')?;
    let allow = match verdict {
        "allow" => true,
        "deny" => false,
        _ => return None,
    };
    let rule = match rule {
        "default" => Rule::Default,
        "harness" => Rule::Harness,
        "loopback" => Rule::Loopback,
        "metadata" => Rule::Metadata,
        "local" => Rule::Local,
        "path" => Rule::Path,
        "http" => Rule::NotHttp,
        "decryption" => Rule::Decryption,
        "unresolved" => Rule::Unresolved,
        "pool" => Rule::Pool,
        number if number.bytes().all(|byte| byte.is_ascii_digit()) => {
            Rule::Numbered(number.parse().ok()?)
        }
        _ => return None,
    };
    Some((allow, rule, blocked::parse(text)?))
}

/// Where `ap run` keeps a run's decisions: the run's log.
pub struct Keeper {
    /// The run's rules, as the Agentfile wrote them, in their order.
    rules: Vec<String>,
    log: Log,
}

impl Keeper {
    /// Keeps the decisions of a network process with the `args` that
    /// [`super::arguments`] made in `log`, which `ap run` writes its output
    /// to too.
    pub fn new(args: &[OsString], log: Log) -> Keeper {
        Keeper {
            rules: written(args),
            log,
        }
    }

    /// Takes one report, and returns whether it was a decision. A report
    /// it can't read is dropped.
    pub(super) fn take(&mut self, message: &[u8]) -> bool {
        let Some(line) = self.line(message) else {
            return false;
        };
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64);
        // As with the run's output, a failed write doesn't change the run.
        let _ = runs::write_decision(&mut self.log, at, &line);
        true
    }

    /// The line that `ap logs` prints for a report, after the time.
    fn line(&self, message: &[u8]) -> Option<String> {
        let (allow, rule, about) = read(message)?;
        let rule = rule.named(&self.rules)?;
        let destination = match about {
            Blocked::Lookup(name) => name,
            Blocked::Connection {
                name: Some(name),
                port,
                ..
            } => format!("{name}:{port}"),
            Blocked::Connection {
                name: None,
                address,
                port,
                ..
            } => SocketAddr::new(address, port).to_string(),
        };
        let verdict = if allow { "allow" } else { "deny" };
        Some(format!("{verdict:5}  {destination}  {rule}"))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::fs::File;

    /// A keeper for a run with the `NETWORK` rules of `rules`, and its log,
    /// to read back.
    pub(in super::super) fn keeper(rules: &[&str]) -> (Keeper, File) {
        let args = super::super::arguments(&[], &[]);
        let mut args: Vec<OsString> = args;
        args.extend(rules.iter().map(OsString::from));
        let path = std::env::temp_dir().join(format!(
            "ap-decisions-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let log = File::options()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        let reader = log.try_clone().unwrap();
        (Keeper::new(&args, Log::new(log).unwrap()), reader)
    }

    /// The lines of the decisions in `log`, which holds nothing else.
    #[cfg(target_os = "linux")]
    pub(in super::super) fn lines(mut log: File) -> Vec<String> {
        std::io::Seek::rewind(&mut log).unwrap();
        let mut lines = Vec::new();
        while let Some(part) = crate::runs::read_log(&mut log).unwrap() {
            match part {
                crate::runs::Logged::Decision(_, line) => lines.push(line),
                other => panic!("{other:?}"),
            }
        }
        lines
    }

    // spec(ap logs): A connection's destination is its name, or else its address, with its port.
    // spec(ap logs): A name that the resolver refuses is a decision too, and its destination is the name alone.
    // spec(ap logs): The rule is the `NETWORK` line that decided, or else the default, the harness's hosts, or your host's loopback.
    #[test]
    fn a_decision_reads_back_as_its_line() {
        let (keeper, _) = keeper(&["-", "-evil.net", "+", "+host.ap.internal"]);
        let to_host = Blocked::Connection {
            name: Some("host.ap.internal".to_owned()),
            address: "127.0.0.1".parse().unwrap(),
            port: 8080,
            on_your_host: false,
        };
        let literal = Blocked::Connection {
            name: None,
            address: "2001:db8::7".parse().unwrap(),
            port: 443,
            on_your_host: false,
        };
        let lookup = Blocked::Lookup("api.evil.net".to_owned());
        let line = |allow, rule, about| keeper.line(&write(allow, &rule, about));
        assert_eq!(
            line(true, Rule::Numbered(1), &to_host).as_deref(),
            Some("allow  host.ap.internal:8080  NETWORK +host.ap.internal")
        );
        assert_eq!(
            line(false, Rule::Numbered(0), &lookup).as_deref(),
            Some("deny   api.evil.net  NETWORK -evil.net")
        );
        assert_eq!(
            line(false, Rule::Default, &literal).as_deref(),
            Some("deny   [2001:db8::7]:443  the default")
        );
        assert_eq!(
            line(true, Rule::Harness, &to_host).as_deref(),
            Some("allow  host.ap.internal:8080  the harness's hosts")
        );
        assert!(
            line(false, Rule::Loopback, &literal)
                .unwrap()
                .contains("loopback")
        );
        assert_eq!(
            line(false, Rule::NotHttp, &to_host).as_deref(),
            Some("deny   host.ap.internal:8080  the host's URL rules, which only HTTP meets")
        );
        assert_eq!(
            line(false, Rule::Decryption, &to_host).as_deref(),
            Some("deny   host.ap.internal:8080  the host's decryption, which only TCP passes")
        );
    }

    // spec(ap logs): Where a host or URL rule, or a harness host, would allow a connection to a cloud metadata address that the default `-` denies, the rule is cloud metadata.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_refused_at_cloud_metadata_names_cloud_metadata() {
        use std::os::fd::AsRawFd;
        let rules = ["-", "+updates.tool.dev", "+https://tool.dev/latest"];
        let (keeper, _) = keeper(&rules);
        let args: Vec<OsString> = (["api.anthropic.com", "--"].iter().chain(&rules))
            .map(OsString::from)
            .collect();
        let (network, harness) = super::super::rules(&args).unwrap();
        let (mine, theirs) = super::super::link().unwrap();
        let reporter = super::super::blocked::Reporter::new(theirs.as_raw_fd(), network, harness);
        let at = |name: &str, address: &str, port| Blocked::Connection {
            name: Some(name.to_owned()),
            address: address.parse().unwrap(),
            port,
            on_your_host: false,
        };
        reporter.report(at("updates.tool.dev", "169.254.169.254", 80));
        reporter.report(at("api.anthropic.com", "fd00:ec2::254", 443));
        // The proxy refuses a host with URL rules before any request.
        reporter.report(at("tool.dev", "fd20:ce::254", 443));
        let public = net::Connection {
            name: Some("updates.tool.dev"),
            address: "93.184.215.14".parse().unwrap(),
            port: 80,
            request: None,
            on_your_host: false,
        };
        reporter.decided(true, &public);
        drop(theirs);
        let mine = std::os::unix::net::UnixDatagram::from(mine);
        let mut buffer = [0; 512];
        let mut lines = Vec::new();
        while let Ok(len @ 1..) = mine.recv(&mut buffer) {
            lines.extend(keeper.line(&buffer[..len]));
        }
        assert_eq!(
            lines,
            [
                "deny   updates.tool.dev:80  cloud metadata, which only an IP rule reaches",
                "deny   api.anthropic.com:443  cloud metadata, which only an IP rule reaches",
                "deny   tool.dev:443  cloud metadata, which only an IP rule reaches",
                "allow  updates.tool.dev:80  NETWORK +updates.tool.dev",
            ]
        );
    }

    // spec(ap logs): Where a host or URL rule, or a harness host, would allow a connection to a local address that isn't cloud metadata, and the default `-` denies it, the rule is a local address.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_refused_at_a_local_address_names_a_local_address() {
        use std::os::fd::AsRawFd;
        let rules = [
            "-",
            "+updates.tool.dev",
            "+https://tool.dev/latest",
            "+10.20.0.0/16",
        ];
        let (keeper, _) = keeper(&rules);
        let args: Vec<OsString> = (["api.anthropic.com", "--"].iter().chain(&rules))
            .map(OsString::from)
            .collect();
        let (network, harness) = super::super::rules(&args).unwrap();
        let (mine, theirs) = super::super::link().unwrap();
        let reporter = super::super::blocked::Reporter::new(theirs.as_raw_fd(), network, harness);
        let at = |name, address: &str, port, on_your_host| net::Connection {
            name: Some(name),
            address: address.parse().unwrap(),
            port,
            request: None,
            on_your_host,
        };
        reporter.blocked(&at("updates.tool.dev", "192.168.1.1", 80, false));
        reporter.blocked(&at("api.anthropic.com", "fd12:3456::1", 443, false));
        // The proxy refuses a host with URL rules before any request.
        reporter.blocked(&at("tool.dev", "10.0.0.1", 443, false));
        // Your host's own address is local, whatever it is.
        reporter.blocked(&at("updates.tool.dev", "93.184.215.14", 80, true));
        // Cloud metadata is named as cloud metadata.
        reporter.blocked(&at("updates.tool.dev", "169.254.169.254", 80, false));
        // An IP rule reaches a local address.
        reporter.decided(true, &at("updates.tool.dev", "10.20.3.4", 80, false));
        drop(theirs);
        let mine = std::os::unix::net::UnixDatagram::from(mine);
        let mut buffer = [0; 512];
        let mut lines = Vec::new();
        while let Ok(len @ 1..) = mine.recv(&mut buffer) {
            lines.extend(keeper.line(&buffer[..len]));
        }
        let local = "a local address, which only an IP rule reaches";
        assert_eq!(
            lines,
            [
                format!("deny   updates.tool.dev:80  {local}"),
                format!("deny   api.anthropic.com:443  {local}"),
                format!("deny   tool.dev:443  {local}"),
                format!("deny   updates.tool.dev:80  {local}"),
                "deny   updates.tool.dev:80  cloud metadata, which only an IP rule reaches"
                    .to_owned(),
                "allow  updates.tool.dev:80  NETWORK +10.20.0.0/16".to_owned(),
            ]
        );
    }

    #[test]
    fn a_report_ap_run_can_t_read_is_dropped() {
        let (mut keeper, mut log) = keeper(&["+example.com"]);
        for bad in [
            &b"!allow 1 lookup example.com"[..],
            b"!allow -1 lookup example.com",
            b"!maybe default lookup example.com",
            b"!allow nobody lookup example.com",
            b"!allow default lookup \x1b[2Jexample.com",
            b"!allow default connect - 192.0.2.1 99999",
            b"allow default lookup example.com",
            b"!lookup example.com",
            b"!allow default",
            b"!\xffallow",
        ] {
            assert!(!keeper.take(bad), "{bad:?}");
        }
        assert!(keeper.take(b"!allow 0 lookup example.com"));
        use std::io::Seek;
        log.rewind().unwrap();
        let read = crate::runs::read_log(&mut log).unwrap();
        assert!(
            matches!(&read, Some(crate::runs::Logged::Decision(_, line))
                if line == "allow  example.com  NETWORK +example.com"),
            "{read:?}"
        );
        assert_eq!(crate::runs::read_log(&mut log).unwrap(), None);
    }

    #[test]
    fn asked_url_parses_remote_servers_and_denies_as_inspect_does() {
        assert_eq!(Asked::url("${API_URL}/mcp"), None);
        assert_eq!(Asked::url("https://${MCP_HOST}/mcp"), None);
        assert_eq!(Asked::url("ftp://example.com/mcp"), None);

        let named = Asked::url("https://API.Example.com./v1/mcp").unwrap();
        assert_eq!(named.host(), "api.example.com");
        assert!(!named.is_guest_loopback());

        let ws = Asked::url("wss://socket.example.com:9443/ws").unwrap();
        assert_eq!(ws.host(), "socket.example.com");

        // A user, and a port that only a run knows.
        let user = Asked::url("https://me:pw@API.Example.com./v1/mcp").unwrap();
        assert_eq!(user, named);
        assert!(matches!(
            Asked::url("https://api.example.com:${PORT:-8443}/mcp"),
            Some(Asked::Name { name, port: None, .. }) if name == "api.example.com"
        ));
        assert_eq!(Asked::url("https://me@${MCP_HOST}:${PORT}/mcp"), None);
        assert_eq!(Asked::url("https://api.example.com:port/mcp"), None);
        assert_eq!(Asked::url("https://[2001:db8::1]${PORT}/mcp"), None);

        let ip = Asked::url("https://10.0.0.5/mcp").unwrap();
        assert_eq!(ip.host(), "10.0.0.5");
        assert!(!ip.is_guest_loopback());

        for local in [
            "http://LocalHost:3000/mcp",
            "http://127.0.0.1:8080/mcp",
            "http://[::1]:8080/mcp",
            "http://0.0.0.0:8080/mcp",
        ] {
            let asked = Asked::url(local).unwrap();
            assert!(asked.is_guest_loopback(), "{local}");
            assert_eq!(asked.denied(&super::super::arguments(&[], &[])), None);
        }

        // Empty rules default to `-`.
        let default_args = super::super::arguments(&["api.anthropic.com"], &[]);
        assert_eq!(named.denied(&default_args).as_deref(), Some("the default"));
        assert_eq!(ip.denied(&default_args).as_deref(), Some("the default"));
        assert_eq!(
            Asked::url("https://api.anthropic.com/mcp")
                .unwrap()
                .denied(&default_args),
            None
        );

        // URL path rules and explicit deny rules.
        let instructions = agentfile::parse(
            "AGENT claude\n\
             NETWORK +https://api.example.com/v1\n\
             NETWORK -https://api.example.com/v1/admin\n",
        )
        .unwrap();
        let args = super::super::arguments(&[], &instructions);
        assert_eq!(named.denied(&args), None);
        assert_eq!(
            Asked::url("https://api.example.com/v2/mcp")
                .unwrap()
                .denied(&args)
                .as_deref(),
            Some("the default")
        );
        assert_eq!(
            Asked::url("https://api.example.com/v1/admin/x")
                .unwrap()
                .denied(&args)
                .as_deref(),
            Some("NETWORK -https://api.example.com/v1/admin")
        );
        assert_eq!(
            Asked::url("https://api.example.com/v1/../v2")
                .unwrap()
                .denied(&args)
                .as_deref(),
            Some("the request path")
        );
    }
}
