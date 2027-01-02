//! The network process's loop: it passes frames between the link and the
//! stack, answers the guest's queries, and opens a connection of its own
//! for each flow the rules allow, on one thread.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixDatagram;
use std::rc::Rc;
use std::time::{Duration, Instant};

use agentfile::Network;
use net::{Blocked, Connection, NameCheck, YOUR_HOST, could_request, proxied, url_rules};
use netstack::{ConnectionId, Flow, Guard, Pipe, Resolver, Stack, Verdict};
use vmm::net::MAX_FRAME;

use super::Injection;
use super::RECEIVE_WAIT;
use super::blocked::Reporter;
use super::decisions::Rule;
use super::decrypt::{Decrypted, Decryption, Reads};
use super::lookup::Asker;

/// How long a connection waits for its lookup, and then for each address.
const LOOKUP_WAIT: Duration = Duration::from_secs(15);
const CONNECT_WAIT: Duration = Duration::from_secs(15);
/// How long after it started on one address a connection starts on the next,
/// which is what RFC 8305 recommends.
const NEXT_ADDRESS_WAIT: Duration = Duration::from_millis(250);
/// How long an open connection waits for the guest to finish its handshake.
const ACCEPT_WAIT: Duration = Duration::from_secs(30);
/// How long a connection that a name decided waits for the guest to send
/// first, before it connects anyway, for a protocol where the server
/// speaks first.
pub(super) const SILENT_WAIT: Duration = Duration::from_millis(250);
/// How long a UDP flow lasts with no datagram either way.
const UDP_IDLE: Duration = Duration::from_secs(60);
/// The UDP flows the guest may have at once. Each one takes one of your host's
/// ephemeral ports, which every program on it shares.
const UDP_FLOWS: usize = 2048;
/// The datagrams a UDP flow keeps while it waits for its lookup.
const UDP_WAITING: usize = 16;
/// The frames read from the link before the rest of the loop runs.
const FRAMES_AT_ONCE: usize = 64;

/// What the guest connects to, before the rules decide.
enum Target {
    /// A name from the pool, which `ap run` looks up.
    Name(String),
    /// Addresses to try in order, and the name they are attributed to.
    Addresses(Option<String>, Vec<IpAddr>),
}

/// A TCP connection that waits for its destination to open.
struct Opening {
    flow: Flow,
    name: Option<String>,
    since: Instant,
    step: Step,
    guest: Guest,
    /// Why the proxy decrypts it, if it does.
    decrypts: Option<Reads>,
}

/// The guest's end of an opening connection.
enum Guest {
    /// The stack holds its SYN.
    Held,
    /// The stack took it, and its name check passed these bytes.
    Taken(ConnectionId, Box<NameCheck>, Vec<u8>),
}

/// A connection that a name decided, which the stack takes before the
/// proxy connects, to read the guest's first bytes.
struct Checking {
    flow: Flow,
    /// The connection, once the stack accepted it, and when.
    accepted: Option<(ConnectionId, Instant)>,
    check: Box<NameCheck>,
    /// What the check has passed.
    passed: Vec<u8>,
    /// The addresses to connect to, once it has.
    addresses: Vec<IpAddr>,
    since: Instant,
}

/// The name check, as a pipe's guard.
struct Checked(Box<NameCheck>);

impl Guard for Checked {
    fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> bool {
        self.0.feed(input, out).is_ok()
    }

    fn holding(&self) -> bool {
        self.0.holding()
    }
}

enum Step {
    /// Waits for the answer with this id.
    Asking(u32),
    /// Waits for one of its addresses to answer.
    Connecting(Race),
}

/// The addresses that a connection tries, of which the first to answer
/// wins.
struct Race {
    /// Those that may still answer, in the order they started.
    attempts: Vec<Attempt>,
    /// Those to start on next, in order.
    rest: VecDeque<IpAddr>,
    port: u16,
}

/// A `socket` that connects to `address`.
struct Attempt {
    socket: OwnedFd,
    address: IpAddr,
    since: Instant,
}

impl Race {
    /// Starts on the first of `addresses` that takes a connect to `port`,
    /// or returns `None` if none does. IPv6 and IPv4 addresses take turns,
    /// so that a family that doesn't answer holds the other up only once.
    fn new(addresses: Vec<IpAddr>, port: u16, now: Instant) -> Option<Race> {
        let mut race = Race {
            attempts: Vec::new(),
            rest: in_turn(addresses),
            port,
        };
        race.start_next(now);
        (!race.attempts.is_empty()).then_some(race)
    }

    /// Starts on the next address that takes a connect.
    fn start_next(&mut self, now: Instant) {
        while let Some(address) = self.rest.pop_front() {
            if let Ok(socket) = open(SocketAddr::new(address, self.port), libc::SOCK_STREAM) {
                self.attempts.push(Attempt {
                    socket,
                    address,
                    since: now,
                });
                return;
            }
        }
    }

    /// The attempt that connected, by the sockets that are `ready`. Without
    /// one, it drops those that failed or waited too long, and starts on the
    /// next address when that is due. The race is lost once it has no
    /// attempts.
    fn winner(&mut self, ready: &[i32], now: Instant) -> Option<Attempt> {
        let mut at = 0;
        while let Some(attempt) = self.attempts.get(at) {
            let fd = attempt.socket.as_raw_fd();
            let done = ready.contains(&fd);
            if !done && now.duration_since(attempt.since) < CONNECT_WAIT {
                at += 1;
                continue;
            }
            let attempt = self.attempts.remove(at);
            if done && socket_error(fd).is_ok_and(|error| error == 0) {
                return Some(attempt);
            }
        }
        let due = |last: &Attempt| now.duration_since(last.since) >= NEXT_ADDRESS_WAIT;
        if self.attempts.last().is_none_or(due) {
            self.start_next(now);
        }
        None
    }
}

/// `addresses` with the IPv6 and IPv4 ones in turn, from the first's family,
/// and each family in its own order.
fn in_turn(addresses: Vec<IpAddr>) -> VecDeque<IpAddr> {
    let ipv6 = addresses.first().is_some_and(IpAddr::is_ipv6);
    let (first, other): (Vec<_>, Vec<_>) =
        (addresses.into_iter()).partition(|address| address.is_ipv6() == ipv6);
    let mut other = other.into_iter();
    let mut ordered = VecDeque::new();
    for address in first {
        ordered.push_back(address);
        ordered.extend(other.next());
    }
    ordered.extend(other);
    ordered
}

/// A connection open to its destination, which waits for the stack to
/// accept the guest's end.
struct Waiting {
    flow: Flow,
    upstream: TcpStream,
    since: Instant,
    /// The name it is decrypted for, if it is, the address connected to,
    /// and why.
    decrypts: Option<(String, IpAddr, Reads)>,
}

/// What reads a connection that the rules allow.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    /// Nothing: the bytes pass unread.
    Unread,
    /// The name check.
    Name,
    /// The name has URL rules, so each request is read and decided.
    Requests,
    /// A `+` rule that allows the name has a narrower `-` rule beneath it,
    /// so TLS to it is decrypted, and each request in it must name it.
    Hosts,
    /// The flow is UDP that the proxy refuses to the name.
    NoUdp(NoUdp),
    /// The name is a hidden secret's bound host and has no URL rules, so
    /// TLS to it is decrypted, and a name decided it if this says so.
    Injects(bool),
}

impl Check {
    /// Why a TCP connection it reads is decrypted, if it is.
    fn decrypts(self) -> Option<Reads> {
        match self {
            Check::Requests => Some(Reads::Requests),
            Check::Hosts => Some(Reads::Hosts),
            Check::Injects(by_name) => Some(Reads::Injects { by_name }),
            _ => None,
        }
    }

    /// The rule that refused a flow it reads, if it refuses whatever the
    /// host's rules say.
    fn refused(self) -> Option<Rule> {
        match self {
            Check::NoUdp(NoUdp::UrlRules) => Some(Rule::NotHttp),
            Check::NoUdp(NoUdp::Decryption) => Some(Rule::Decryption),
            _ => None,
        }
    }
}

/// Why the proxy refuses UDP to a name, whatever its rules allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoUdp {
    /// The name has URL rules, and UDP isn't HTTP.
    UrlRules,
    /// The proxy decrypts TLS to the name, which has no URL rules, and can't
    /// read the UDP, which could be QUIC on any port.
    Decryption,
}

/// Why the proxy refuses UDP to `name`, if it does, where `name` may be a
/// bound host of a hidden secret of `injection`. It refuses UDP on every port
/// to a host that it decrypts on any.
pub(super) fn no_udp(
    network: &Network,
    harness: &[&str],
    injection: &Injection,
    name: &str,
) -> Option<NoUdp> {
    if url_rules(network, name) {
        return Some(NoUdp::UrlRules);
    }
    let narrowed = |port| net::narrowed(network, harness, name, port);
    (injection.binds(name) || network.ports().into_iter().any(narrowed))
        .then_some(NoUdp::Decryption)
}

struct UdpFlow {
    guest: SocketAddr,
    destination: SocketAddr,
    name: Option<String>,
    used: Instant,
    state: UdpState,
}

enum UdpState {
    Asking(u32, Vec<Vec<u8>>),
    Open(UdpSocket),
    /// Nothing it may reach answered, so its datagrams are dropped.
    Failed,
}

pub struct Proxy {
    /// The rules, the harness's hosts, and where lookups go, or `None` when
    /// every flow is refused.
    policy: Option<(Network, Vec<String>, Asker)>,
    opening: Vec<Opening>,
    checking: Vec<Checking>,
    waiting: Vec<Waiting>,
    pipes: Vec<Pipe>,
    decrypted: Vec<Decrypted>,
    flows: Vec<UdpFlow>,
    /// The destination ports of the flows that closed since the stack last
    /// gave back the buffers of those that no flow uses.
    closed: Vec<u16>,
    /// Where it reports what it blocks, if anywhere.
    reporter: Option<Rc<Reporter>>,
    /// What it decrypts TLS with. Without it, TLS to a host with URL rules
    /// is refused.
    decryption: Option<Decryption>,
    /// The hidden secrets it puts in requests to their bound hosts.
    injection: Injection,
    /// Your host's own addresses among those that lookups found, as the
    /// last answer that held each said.
    yours: Vec<IpAddr>,
    /// What it tells the time by.
    clock: Box<dyn Fn() -> Instant>,
}

impl Proxy {
    /// A proxy that decides each flow by `network`, with `harness` as the
    /// harness's hosts, and asks for lookups on `lookups`.
    pub fn new(network: Network, harness: Vec<String>, lookups: UnixDatagram) -> Proxy {
        Proxy {
            policy: Some((network, harness, Asker::new(lookups))),
            ..Proxy::refusing()
        }
    }

    /// A proxy that refuses every flow but the resolver's.
    pub fn refusing() -> Proxy {
        Proxy {
            policy: None,
            opening: Vec::new(),
            checking: Vec::new(),
            waiting: Vec::new(),
            pipes: Vec::new(),
            decrypted: Vec::new(),
            flows: Vec::new(),
            closed: Vec::new(),
            reporter: None,
            decryption: None,
            injection: Injection::default(),
            yours: Vec::new(),
            clock: Box::new(Instant::now),
        }
    }

    /// This proxy, putting the hidden secrets of `injection` in requests to
    /// their bound hosts, which it decrypts.
    pub fn injecting(self, injection: Injection) -> Proxy {
        Proxy { injection, ..self }
    }

    /// This proxy, decrypting TLS to a host with URL rules with
    /// `decryption`.
    pub fn decrypting(self, decryption: Decryption) -> Proxy {
        Proxy {
            decryption: Some(decryption),
            ..self
        }
    }

    /// This proxy, telling the time by `clock`, so that a test can move it
    /// past a limit without waiting.
    pub fn clocked(self, clock: impl Fn() -> Instant + 'static) -> Proxy {
        Proxy {
            clock: Box::new(clock),
            ..self
        }
    }

    /// This proxy, reporting each host it blocks to `reporter`.
    pub(super) fn reporting(self, reporter: Rc<Reporter>) -> Proxy {
        Proxy {
            reporter: Some(reporter),
            ..self
        }
    }

    /// Passes frames between `link` and `stack` until the link's other end
    /// closes, or `ap run`'s end of the lookups does.
    pub fn serve(
        &mut self,
        link: &File,
        stack: &mut Stack,
        resolver: &mut Resolver,
    ) -> io::Result<()> {
        // One byte more than a frame, so that a longer message is seen.
        let mut buffer = vec![0; MAX_FRAME + 1];
        loop {
            let now = (self.clock)();
            let wait = stack.delay(now).unwrap_or(RECEIVE_WAIT).min(RECEIVE_WAIT);
            let ready = self.wait(link.as_raw_fd(), wait)?;
            let now = (self.clock)();
            for _ in 0..FRAMES_AT_ONCE {
                match recv(link.as_raw_fd(), &mut buffer)? {
                    None => break,
                    Some(0) => return Ok(()),
                    Some(len) if len > MAX_FRAME => {}
                    Some(len) => {
                        stack.receive_holding(&buffer[..len], now, |flow| {
                            self.decide(flow, resolver, now)
                        });
                        // The guest may reset a connection and open another
                        // from the same port in the next frame, and the
                        // stack can't tell the two apart.
                        self.accept(stack, now);
                    }
                }
            }
            match self.answers(stack, now) {
                // `ap run` ended, which ends the run.
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                answered => answered?,
            }
            self.connects(stack, &ready, now);
            self.accept(stack, now);
            self.checks(stack, now);
            self.datagrams(stack, resolver, now);
            self.pipes.retain_mut(|pipe| pipe.pump(stack));
            let (policy, reporter) = (&self.policy, self.reporter.as_deref());
            let (decryption, injection) = (self.decryption.as_ref(), &self.injection);
            let yours = &self.yours;
            let mut decide =
                |connection: &Connection| decide_request(policy, reporter, yours, connection);
            (self.decrypted).retain_mut(|decrypted| {
                let goes_on = decrypted.pump(stack, decryption, injection, &mut decide);
                if let (Some(reporter), Some((name, address, port))) =
                    (reporter, decrypted.not_http())
                {
                    let connection = Connection {
                        name: Some(name),
                        address,
                        port,
                        request: None,
                        on_your_host: yours.contains(&address),
                    };
                    reporter.refused(&Rule::NotHttp, &connection);
                }
                goes_on
            });
            stack.poll((self.clock)());
            while let Some(frame) = stack.transmit() {
                match (&*link).write(&frame) {
                    Ok(_) => {}
                    Err(error) if waited(&error) => {}
                    Err(error) if hung_up(&error) => return Ok(()),
                    Err(error) => return Err(error),
                }
            }
        }
    }

    /// Waits up to `wait` for the link, a lookup, or an upstream socket, and
    /// returns the connecting sockets that are ready.
    fn wait(&self, link: i32, wait: Duration) -> io::Result<Vec<i32>> {
        let event = |fd: i32, events: i16| libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let mut fds = vec![event(link, libc::POLLIN)];
        if let Some((_, _, asker)) = &self.policy {
            fds.push(event(asker.fd(), libc::POLLIN));
        }
        let connecting = fds.len();
        for opening in &self.opening {
            if let Step::Connecting(race) = &opening.step {
                for attempt in &race.attempts {
                    fds.push(event(attempt.socket.as_raw_fd(), libc::POLLOUT));
                }
            }
        }
        let mut watch = |fd: i32, read: bool, write: bool| {
            let mut events = 0;
            if read {
                events |= libc::POLLIN;
            }
            if write {
                events |= libc::POLLOUT;
            }
            // A socket that hung up or erred wakes the wait even for no
            // events, so an idle one stays out of the poll set while it
            // waits on the guest.
            if events != 0 {
                fds.push(event(fd, events));
            }
        };
        for pipe in &self.pipes {
            watch(
                pipe.upstream().as_raw_fd(),
                pipe.wants_to_read(),
                pipe.wants_to_write(),
            );
        }
        for decrypted in &self.decrypted {
            watch(
                decrypted.upstream().as_raw_fd(),
                decrypted.wants_to_read(),
                decrypted.wants_to_write(),
            );
        }
        for flow in &self.flows {
            if let UdpState::Open(socket) = &flow.state {
                fds.push(event(socket.as_raw_fd(), libc::POLLIN));
            }
        }
        let millis = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: `fds` holds `fds.len()` entries, which outlive the call.
        let polled = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) };
        if polled < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        Ok(fds[connecting..]
            .iter()
            .filter(|fd| fd.revents != 0)
            .map(|fd| fd.fd)
            .collect())
    }

    /// What the stack makes of a flow the guest opens.
    fn decide(&mut self, flow: &Flow, resolver: &Resolver, now: Instant) -> Verdict {
        if resolver.takes(flow) {
            return Verdict::Take;
        }
        let (guest, destination, tcp) = match *flow {
            Flow::Tcp {
                source,
                destination,
            } => (source, destination, true),
            Flow::Udp {
                source,
                destination,
            } => (source, destination, false),
        };
        let reporter = self.reporter.as_deref();
        let name = match destination.ip() {
            IpAddr::V4(v4) if resolver.owns(v4) => {
                let Some(name) = resolver.name_of(v4) else {
                    if let Some(reporter) = reporter {
                        reporter.unnamed(destination);
                    }
                    return Verdict::Refuse;
                };
                Some(name)
            }
            _ => None,
        };
        let Some((network, harness, asker)) = &mut self.policy else {
            report(reporter, name, destination.ip(), destination.port());
            return Verdict::Refuse;
        };
        if !tcp {
            let known = self
                .flows
                .iter_mut()
                .find(|known| known.guest == guest && known.destination == destination);
            if let Some(known) = known {
                if matches!(known.state, UdpState::Failed) {
                    return Verdict::Refuse;
                }
                known.used = now;
                return Verdict::Take;
            }
        }
        let target = match name {
            Some(name) if name == YOUR_HOST => Target::Addresses(
                Some(name.to_owned()),
                vec![Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()],
            ),
            Some(name) => Target::Name(name.to_owned()),
            None => Target::Addresses(None, vec![destination.ip()]),
        };
        let hosts: Vec<&str> = harness.iter().map(String::as_str).collect();
        let (name, step) = match target {
            Target::Name(name) => {
                if !net::could_allow(network, &hosts, &name) {
                    report(reporter, Some(&name), destination.ip(), destination.port());
                    return Verdict::Refuse;
                }
                match asker.ask(&name) {
                    Ok(id) => (Some(name), Ok(id)),
                    Err(_) => return Verdict::Refuse,
                }
            }
            Target::Addresses(name, addresses) => {
                let (allowed, check) = allowed(
                    network,
                    &hosts,
                    (name.as_deref(), &self.injection),
                    destination.port(),
                    (&addresses, &self.yours),
                    tcp,
                );
                // Each request is a decision of its own.
                if check != Check::Requests || allowed.is_empty() {
                    let found = (&addresses[..], &self.yours[..]);
                    answered(
                        reporter,
                        name.as_deref(),
                        destination,
                        found,
                        &allowed,
                        check,
                    );
                }
                if allowed.is_empty() {
                    return Verdict::Refuse;
                }
                if let (Check::Name, Some(name)) = (check, &name) {
                    self.checking.push(Checking::new(*flow, name, allowed, now));
                    return Verdict::Take;
                }
                (name, Err((allowed, check.decrypts())))
            }
        };
        let port = destination.port();
        if tcp {
            let (step, decrypts) = match step {
                Ok(id) => (Step::Asking(id), None),
                Err((addresses, decrypts)) => match Race::new(addresses, port, now) {
                    Some(race) => (Step::Connecting(race), decrypts),
                    None => return Verdict::Refuse,
                },
            };
            self.opening.push(Opening {
                flow: *flow,
                name,
                since: now,
                step,
                guest: Guest::Held,
                decrypts,
            });
            return Verdict::Hold;
        }
        let state = match step {
            Ok(id) => UdpState::Asking(id, Vec::new()),
            Err((addresses, _)) => match open_udp(&addresses, port) {
                Some(socket) => UdpState::Open(socket),
                None => return Verdict::Refuse,
            },
        };
        if self.flows.len() >= UDP_FLOWS
            && let Some((idlest, _)) =
                (self.flows.iter().enumerate()).min_by_key(|(_, flow)| flow.used)
        {
            let flow = self.flows.remove(idlest);
            self.closed.push(flow.destination.port());
        }
        self.flows.push(UdpFlow {
            guest,
            destination,
            name,
            used: now,
            state,
        });
        Verdict::Take
    }

    /// Takes the lookups that `ap run` answered.
    fn answers(&mut self, stack: &mut Stack, now: Instant) -> io::Result<()> {
        let Some((network, harness, asker)) = &mut self.policy else {
            return Ok(());
        };
        let hosts: Vec<&str> = harness.iter().map(String::as_str).collect();
        while let Some((id, answer)) = asker.answer()? {
            for &(address, yours) in &answer {
                self.yours.retain(|known| *known != address);
                if yours {
                    self.yours.push(address);
                }
            }
            let addresses: Vec<IpAddr> = answer.iter().map(|&(address, _)| address).collect();
            if let Some(at) = (self.opening.iter())
                .position(|opening| matches!(opening.step, Step::Asking(asked) if asked == id))
            {
                let opening = &mut self.opening[at];
                let destination = flow_destination(&opening.flow);
                let port = destination.port();
                let name = opening.name.as_deref();
                let (allowed, check) = allowed(
                    network,
                    &hosts,
                    (name, &self.injection),
                    port,
                    (&addresses, &self.yours),
                    true,
                );
                // Each request is a decision of its own.
                if check != Check::Requests || allowed.is_empty() {
                    answered(
                        self.reporter.as_deref(),
                        name,
                        destination,
                        (&addresses, &self.yours),
                        &allowed,
                        check,
                    );
                }
                opening.decrypts = check.decrypts();
                if let (Check::Name, false, Some(name)) = (check, allowed.is_empty(), name) {
                    let checking = Checking::new(opening.flow, name, allowed, now);
                    let opening = self.opening.remove(at);
                    stack.release(opening.flow, true, now);
                    self.checking.push(checking);
                    continue;
                }
                match Race::new(allowed, port, now) {
                    Some(race) => opening.step = Step::Connecting(race),
                    None => {
                        let opening = self.opening.remove(at);
                        stack.release(opening.flow, false, now);
                    }
                }
                continue;
            }
            let flow = (self.flows.iter_mut())
                .find(|flow| matches!(flow.state, UdpState::Asking(asked, _) if asked == id));
            if let Some(flow) = flow {
                let port = flow.destination.port();
                let name = flow.name.as_deref();
                let (allowed, check) = allowed(
                    network,
                    &hosts,
                    (name, &self.injection),
                    port,
                    (&addresses, &self.yours),
                    false,
                );
                answered(
                    self.reporter.as_deref(),
                    name,
                    flow.destination,
                    (&addresses, &self.yours),
                    &allowed,
                    check,
                );
                let waiting = match std::mem::replace(&mut flow.state, UdpState::Failed) {
                    UdpState::Asking(_, waiting) => waiting,
                    _ => Vec::new(),
                };
                if let Some(socket) = open_udp(&allowed, port) {
                    for datagram in waiting {
                        let _ = socket.send(&datagram);
                    }
                    flow.state = UdpState::Open(socket);
                }
            }
        }
        // Lookups that never came back.
        self.opening.retain(|opening| {
            let late = matches!(opening.step, Step::Asking(_))
                && now.duration_since(opening.since) > LOOKUP_WAIT;
            if late {
                answered(
                    self.reporter.as_deref(),
                    opening.name.as_deref(),
                    flow_destination(&opening.flow),
                    (&[], &[]),
                    &[],
                    Check::Unread,
                );
                stack.release(opening.flow, false, now);
            }
            !late
        });
        Ok(())
    }

    /// Moves on each connection with a socket that is `ready`, or that has
    /// waited long enough for its next address, or too long.
    fn connects(&mut self, stack: &mut Stack, ready: &[i32], now: Instant) {
        let mut at = 0;
        while at < self.opening.len() {
            let Step::Connecting(race) = &mut self.opening[at].step else {
                at += 1;
                continue;
            };
            let Some(attempt) = race.winner(ready, now) else {
                if race.attempts.is_empty() {
                    let opening = self.opening.remove(at);
                    refuse(stack, opening, now);
                } else {
                    at += 1;
                }
                continue;
            };
            let opening = self.opening.remove(at);
            let upstream = TcpStream::from(attempt.socket);
            match opening.guest {
                Guest::Held => {
                    stack.release(opening.flow, true, now);
                    self.waiting.push(Waiting {
                        flow: opening.flow,
                        upstream,
                        since: now,
                        decrypts: (opening.name)
                            .zip(opening.decrypts)
                            .map(|(name, reads)| (name, attempt.address, reads)),
                    });
                }
                Guest::Taken(id, check, passed) => {
                    let guard = Box::new(Checked(check));
                    self.pipes.push(Pipe::guarded(id, upstream, passed, guard));
                }
            }
        }
    }

    /// Pairs each connection the stack accepted with its open upstream, or
    /// its name check, and drops those that the guest won't finish opening.
    fn accept(&mut self, stack: &mut Stack, now: Instant) {
        while let Some(connection) = stack.accept() {
            let paired = self.waiting.iter().position(|waiting| {
                waiting.flow
                    == Flow::Tcp {
                        source: connection.source,
                        destination: connection.destination,
                    }
            });
            if let Some(at) = paired {
                let waiting = self.waiting.remove(at);
                match waiting.decrypts {
                    Some((name, address, reads)) => {
                        let to = SocketAddr::new(address, connection.destination.port());
                        let decrypted =
                            Decrypted::new(connection.id, waiting.upstream, &name, to, reads);
                        self.decrypted.push(decrypted);
                    }
                    None => self.pipes.push(Pipe::new(connection.id, waiting.upstream)),
                }
                continue;
            }
            let flow = Flow::Tcp {
                source: connection.source,
                destination: connection.destination,
            };
            let checking = (self.checking.iter_mut())
                .find(|checking| checking.accepted.is_none() && checking.flow == flow);
            match checking {
                Some(checking) => checking.accepted = Some((connection.id, now)),
                None => {
                    stack.abort(connection.id);
                    stack.forget(connection.id);
                }
            }
        }
        // The guest never finished its handshake, or reset the connection,
        // which the stack then dropped without a word.
        let mut opens = |flow, since| {
            if now.duration_since(since) >= ACCEPT_WAIT {
                stack.abandon(flow);
            }
            stack.is_opening(&flow)
        };
        (self.waiting).retain(|waiting| opens(waiting.flow, waiting.since));
        (self.checking)
            .retain(|checking| checking.accepted.is_some() || opens(checking.flow, checking.since));
    }

    /// Reads the first bytes of each connection a name decided, and
    /// connects it once its check passes something, or the guest has sent
    /// nothing for a while. One that the check refuses, or that the guest
    /// cuts off, gets a reset.
    fn checks(&mut self, stack: &mut Stack, now: Instant) {
        let mut buffer = [0; 16 * 1024];
        let mut at = 0;
        while at < self.checking.len() {
            let checking = &mut self.checking[at];
            let Some((id, accepted)) = checking.accepted else {
                at += 1;
                continue;
            };
            let late = now.duration_since(checking.since) >= ACCEPT_WAIT;
            let mut refused = false;
            loop {
                let n = stack.recv(id, &mut buffer);
                if n == 0 {
                    break;
                }
                if checking
                    .check
                    .feed(&buffer[..n], &mut checking.passed)
                    .is_err()
                {
                    refused = true;
                    break;
                }
            }
            let silent = !checking.check.started() && now.duration_since(accepted) >= SILENT_WAIT;
            let ready = !checking.passed.is_empty() || silent;
            let closed = stack.received_all(id);
            let cut_off = closed && (checking.check.holding() || checking.passed.is_empty());
            if refused || cut_off || late && !ready {
                stack.abort(id);
                stack.forget(id);
                self.checking.remove(at);
                continue;
            }
            if !ready {
                at += 1;
                continue;
            }
            let checking = self.checking.remove(at);
            let port = flow_destination(&checking.flow).port();
            let guest = Guest::Taken(id, checking.check, checking.passed);
            match Race::new(checking.addresses, port, now) {
                Some(race) => self.opening.push(Opening {
                    flow: checking.flow,
                    name: None,
                    since: now,
                    step: Step::Connecting(race),
                    guest,
                    decrypts: None,
                }),
                None => {
                    stack.abort(id);
                    stack.forget(id);
                }
            }
        }
    }

    /// Answers the guest's queries, and passes its other datagrams, and the
    /// answers to them.
    fn datagrams(&mut self, stack: &mut Stack, resolver: &mut Resolver, now: Instant) {
        while let Some(datagram) = stack.recv_datagram() {
            if resolver.serves(datagram.destination) {
                resolver.answer_datagram(stack, &datagram);
                continue;
            }
            let flow = self.flows.iter_mut().find(|flow| {
                flow.guest == datagram.source && flow.destination == datagram.destination
            });
            let Some(flow) = flow else { continue };
            match &mut flow.state {
                UdpState::Open(socket) => {
                    let _ = socket.send(&datagram.payload);
                }
                UdpState::Asking(_, waiting) if waiting.len() < UDP_WAITING => {
                    waiting.push(datagram.payload)
                }
                _ => {}
            }
        }
        // A flow closes before its replies are read, so that one which comes
        // in the turn after the limit stays dropped. One that came before it
        // woke an earlier turn.
        self.flows.retain(|flow| {
            let live = now.duration_since(flow.used) < UDP_IDLE;
            if !live {
                self.closed.push(flow.destination.port());
            }
            live
        });
        // A port that no flow uses any longer gives its buffers back.
        for port in self.closed.drain(..) {
            let used = (self.flows.iter()).any(|other| other.destination.port() == port);
            if !used && port != resolver.port() {
                stack.unbind(port);
            }
        }
        let mut buffer = [0; 65536];
        for flow in &mut self.flows {
            let UdpState::Open(socket) = &flow.state else {
                continue;
            };
            while let Ok(len) = socket.recv(&mut buffer) {
                flow.used = now;
                stack.send_datagram(flow.destination, flow.guest, &buffer[..len]);
            }
        }
    }
}

/// Reports to `reporter`, if there is one, how the rules decided a
/// connection that the guest made to `name` at `destination` once its lookup
/// found `addresses`, of which `yours` are your host's own, and of which it
/// may connect to `allowed`, and `check` reads.
fn answered(
    reporter: Option<&Reporter>,
    name: Option<&str>,
    destination: SocketAddr,
    (addresses, yours): (&[IpAddr], &[IpAddr]),
    allowed: &[IpAddr],
    check: Check,
) {
    let Some(reporter) = reporter else { return };
    let port = destination.port();
    let connection = |address: IpAddr| Connection {
        name,
        address,
        port,
        request: None,
        on_your_host: yours.contains(&address),
    };
    match (allowed.first(), addresses.first(), check.refused()) {
        (Some(&address), ..) => reporter.decided(true, &connection(address)),
        (None, Some(&address), Some(rule)) => reporter.refused(&rule, &connection(address)),
        (None, Some(&address), None) => reporter.blocked(&connection(address)),
        (None, None, _) => reporter.refused(&Rule::Unresolved, &connection(destination.ip())),
    }
}

impl Checking {
    fn new(flow: Flow, name: &str, addresses: Vec<IpAddr>, now: Instant) -> Checking {
        Checking {
            flow,
            accepted: None,
            check: Box::new(NameCheck::new(name)),
            passed: Vec::new(),
            addresses,
            since: now,
        }
    }
}

/// Refuses the guest's end of a connection whose destination didn't open.
fn refuse(stack: &mut Stack, opening: Opening, now: Instant) {
    match opening.guest {
        Guest::Held => stack.release(opening.flow, false, now),
        Guest::Taken(id, ..) => {
            stack.abort(id);
            stack.forget(id);
        }
    }
}

/// Reports to `reporter`, if there is one, a connection it blocked before
/// any lookup, so `address` is the one the guest connected to.
fn report(reporter: Option<&Reporter>, name: Option<&str>, address: IpAddr, port: u16) {
    if let Some(reporter) = reporter {
        reporter.report(Blocked::Connection {
            name: name.map(str::to_owned),
            address,
            port,
            on_your_host: false,
        });
    }
}

fn flow_destination(flow: &Flow) -> SocketAddr {
    match *flow {
        Flow::Tcp { destination, .. } | Flow::Udp { destination, .. } => destination,
    }
}

/// The addresses of `addresses` that the proxy may connect to on `port`,
/// of which `yours` are your host's own, for a connection attributed to
/// `name`, which may be a bound host of a hidden secret of `injection`,
/// over TCP if `tcp`, and what reads it: the request check, if the name has
/// URL rules, decryption to check each request's host, if a `+` rule with a
/// narrower `-` rule beneath it allows the name, decryption for the secret,
/// if it is bound, or else the name check, if a name decided any of them.
fn allowed(
    network: &Network,
    harness: &[&str],
    (name, injection): (Option<&str>, &Injection),
    port: u16,
    (addresses, yours): (&[IpAddr], &[IpAddr]),
    tcp: bool,
) -> (Vec<IpAddr>, Check) {
    let requests = name.is_some_and(|name| url_rules(network, name));
    let bound = name.is_some_and(|name| injection.binds(name));
    let narrowed = name.is_some_and(|name| net::narrowed(network, harness, name, port));
    let mut by_name = false;
    let allowed: Vec<IpAddr> = addresses
        .iter()
        .copied()
        .filter(|&address| {
            let connection = Connection {
                name,
                address,
                port,
                request: None,
                on_your_host: yours.contains(&address),
            };
            if requests {
                return could_request(network, harness, &connection).allows();
            }
            let decided = proxied(network, harness, &connection);
            let allows = decided.allows();
            by_name |= allows && decided.by_name();
            allows
        })
        .collect();
    if let (false, false, Some(name)) = (tcp, allowed.is_empty(), name)
        && let Some(why) = no_udp(network, harness, injection, name)
    {
        return (Vec::new(), Check::NoUdp(why));
    }
    let check = match (requests, by_name) {
        (true, _) => Check::Requests,
        (false, true) if narrowed && tcp => Check::Hosts,
        (false, by_name) if bound && tcp => Check::Injects(by_name),
        // The name check reads TCP alone.
        (false, true) if tcp => Check::Name,
        (false, _) => Check::Unread,
    };
    (allowed, check)
}

/// Decides a request on a connection to a host with URL rules, by
/// `policy`, where `yours` are your host's own addresses, and reports the
/// decision to `reporter`, if there is one.
fn decide_request(
    policy: &Option<(Network, Vec<String>, Asker)>,
    reporter: Option<&Reporter>,
    yours: &[IpAddr],
    connection: &Connection,
) -> bool {
    let Some((network, harness, _)) = policy else {
        return false;
    };
    let hosts: Vec<&str> = harness.iter().map(String::as_str).collect();
    let connection = Connection {
        on_your_host: yours.contains(&connection.address),
        ..*connection
    };
    let allows = proxied(network, &hosts, &connection).allows();
    match reporter {
        Some(reporter) if connection.name.is_some() && connection.request.is_some() => match allows
        {
            true => reporter.decided(true, &connection),
            false => reporter.blocked(&connection),
        },
        _ => {}
    }
    allows
}

/// A UDP socket connected to the first of `addresses` that takes one.
fn open_udp(addresses: &[IpAddr], port: u16) -> Option<UdpSocket> {
    addresses.iter().find_map(|&address| {
        open(SocketAddr::new(address, port), libc::SOCK_DGRAM)
            .ok()
            .map(UdpSocket::from)
    })
}

/// A non-blocking socket of `kind` that connects to `to`. A TCP connect
/// goes on after this returns.
fn open(to: SocketAddr, kind: libc::c_int) -> io::Result<OwnedFd> {
    let (family, address, length) = sockaddr(to);
    let socket = nonblocking_socket(family, kind)?;
    let socket = if kind == libc::SOCK_STREAM {
        // Nagle's algorithm would hold a small write until the destination
        // acknowledges the last one, and the guest can't turn it off here.
        let stream = TcpStream::from(socket);
        stream.set_nodelay(true)?;
        stream.into()
    } else {
        socket
    };
    // SAFETY: `address` holds `length` bytes of a socket address.
    let connected =
        unsafe { libc::connect(socket.as_raw_fd(), (&raw const address).cast(), length) };
    if connected != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error);
        }
    }
    Ok(socket)
}

/// A socket of `kind` in `family` that never blocks, and that a program this
/// process starts doesn't inherit.
#[cfg(target_os = "linux")]
fn nonblocking_socket(family: libc::c_int, kind: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: a plain call, whose result is checked.
    let fd = unsafe { libc::socket(family, kind | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is new, and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// A socket of `kind` in `family` that never blocks, and that a program this
/// process starts doesn't inherit. macOS has no `SOCK_NONBLOCK` or
/// `SOCK_CLOEXEC`, so this sets each once the socket is made, which Linux's
/// filter would refuse.
#[cfg(target_os = "macos")]
fn nonblocking_socket(family: libc::c_int, kind: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: a plain call, whose result is checked.
    let fd = unsafe { libc::socket(family, kind, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is new, and nothing else owns it.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: neither call takes a pointer, and each result is checked.
    let set = unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == 0
            && libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) == 0
    };
    match set {
        true => Ok(socket),
        false => Err(io::Error::last_os_error()),
    }
}

/// `address` as the socket address that `connect` takes.
fn sockaddr(address: SocketAddr) -> (libc::c_int, libc::sockaddr_storage, libc::socklen_t) {
    // SAFETY: an all-zero `sockaddr_storage` is valid.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    match address {
        SocketAddr::V4(v4) => {
            let raw = libc::sockaddr_in {
                #[cfg(target_os = "macos")]
                sin_len: size_of::<libc::sockaddr_in>() as u8,
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: v4.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from(*v4.ip()).to_be(),
                },
                sin_zero: [0; 8],
            };
            // SAFETY: `sockaddr_storage` is larger than `sockaddr_in`.
            unsafe { (&raw mut storage).cast::<libc::sockaddr_in>().write(raw) };
            (
                libc::AF_INET,
                storage,
                size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        }
        SocketAddr::V6(v6) => {
            let raw = libc::sockaddr_in6 {
                #[cfg(target_os = "macos")]
                sin6_len: size_of::<libc::sockaddr_in6>() as u8,
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: 0,
                sin6_addr: libc::in6_addr {
                    s6_addr: v6.ip().octets(),
                },
                sin6_scope_id: 0,
            };
            // SAFETY: `sockaddr_storage` is larger than `sockaddr_in6`.
            unsafe { (&raw mut storage).cast::<libc::sockaddr_in6>().write(raw) };
            (
                libc::AF_INET6,
                storage,
                size_of::<libc::sockaddr_in6>() as libc::socklen_t,
            )
        }
    }
}

/// The error a connecting socket ended with, or 0 if it connected.
fn socket_error(fd: i32) -> io::Result<i32> {
    let mut error: libc::c_int = 0;
    let mut length = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `error` and `length` outlive the call, and `length` is the
    // size of `error`.
    let got = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&raw mut error).cast(),
            &mut length,
        )
    };
    match got {
        0 => Ok(error),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Reads one message from `fd` without waiting: `None` if none has come,
/// and `Some(0)` once the other end closed.
pub(super) fn recv(fd: i32, buffer: &mut [u8]) -> io::Result<Option<usize>> {
    let mut closed = false;
    loop {
        // SAFETY: `buffer` has room for the bytes the call writes.
        let got = unsafe {
            libc::recv(
                fd,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if got >= 0 {
            return Ok(Some(got as usize));
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            // What came before the other end closed is read first.
            io::ErrorKind::WouldBlock if closed => return Ok(Some(0)),
            io::ErrorKind::WouldBlock => {
                closed = vmm::net::other_end_closed(fd);
                if !closed {
                    return Ok(None);
                }
            }
            _ if hung_up(&error) => return Ok(Some(0)),
            _ => return Err(error),
        }
    }
}

/// Sends one message on `fd`.
pub(super) fn send(fd: i32, message: &[u8]) -> io::Result<()> {
    // SAFETY: `message` holds the bytes the call reads.
    let sent = unsafe {
        libc::send(
            fd,
            message.as_ptr().cast(),
            message.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
        )
    };
    match sent {
        0.. => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Whether a socket call only ran out of time, or was interrupted. A link on
/// macOS that has no room says so at once, with `ENOBUFS`.
fn waited(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    ) || cfg!(target_os = "macos") && error.raw_os_error() == Some(libc::ENOBUFS)
}

/// Whether the link's other end has closed. On macOS, only the first call
/// after that gets a reset, a write after it has no address to go to, and one
/// that meets the close isn't connected.
fn hung_up(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::NotConnected
    ) || error.raw_os_error() == Some(libc::EDESTADDRREQ)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What reads a connection to `name` over TCP on port 443 under the
    /// `NETWORK` lines of `lines`, and whether UDP to the same port opens.
    fn read(lines: &str, name: &str) -> (Check, bool) {
        let instructions = agentfile::parse(&format!("AGENT claude\n{lines}")).unwrap();
        let network = Network::read(&instructions).unwrap();
        let injection = Injection::default();
        let addresses: [IpAddr; 1] = [Ipv4Addr::new(93, 184, 215, 14).into()];
        let at = |tcp| {
            allowed(
                &network,
                &[],
                (Some(name), &injection),
                443,
                (&addresses, &[]),
                tcp,
            )
        };
        let (allowed, check) = at(true);
        assert_eq!(allowed, addresses, "{lines}");
        (check, !at(false).0.is_empty())
    }

    // spec(NETWORK): The default is never such a rule, so under `NETWORK +`, a `-` rule on its own never causes decryption.
    #[test]
    fn a_minus_rule_on_its_own_under_network_plus_causes_no_decryption() {
        let open = "NETWORK +\nNETWORK -gist.github.com\n";
        assert!(read(open, "github.com") == (Check::Unread, true));
        // An explicit `+` rule above it is a broader rule.
        let explicit = "NETWORK +\nNETWORK +github.com\nNETWORK -gist.github.com\n";
        assert!(read(explicit, "github.com") == (Check::Hosts, false));
        assert!(read(explicit, "api.github.com") == (Check::Hosts, false));
        // Under `NETWORK -`, a `+` rule with nothing beneath it gets the
        // name check alone.
        let closed = "NETWORK -\nNETWORK +github.com\n";
        assert!(read(closed, "github.com") == (Check::Name, true));
    }

    #[test]
    fn a_tcp_connection_to_a_destination_never_holds_back_a_small_write() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let to = listener.local_addr().unwrap();
        let upstream = TcpStream::from(open(to, libc::SOCK_STREAM).unwrap());
        assert!(upstream.nodelay().unwrap());
    }

    /// What the network process reads of the `NETWORK` rules of `rules`,
    /// for a harness with no hosts.
    fn read_rules(rules: &[&str]) -> (Network, Vec<String>) {
        let args: Vec<std::ffi::OsString> = (std::iter::once("--").chain(rules.iter().copied()))
            .map(Into::into)
            .collect();
        super::super::rules(&args).unwrap()
    }

    /// The line `ap logs` shows for UDP to `example.com` on `port`, under
    /// the `NETWORK` rules of `rules`, with the secrets of `injection`.
    fn udp_line(rules: &[&str], injection: Injection, port: u16) -> String {
        let (network, harness) = read_rules(rules);
        let (mine, theirs) = super::super::link().unwrap();
        let reporter = Reporter::new(theirs.as_raw_fd(), network.clone(), harness);
        let (mut keeper, log) = super::super::decisions::tests::keeper(rules);
        let name = Some("example.com");
        let addresses: [IpAddr; 1] = [Ipv4Addr::new(93, 184, 215, 14).into()];
        let found = (&addresses[..], &[][..]);
        let (passed, check) = allowed(&network, &[], (name, &injection), port, found, false);
        let destination = SocketAddr::new(addresses[0], port);
        answered(Some(&reporter), name, destination, found, &passed, check);
        let mine = UnixDatagram::from(mine);
        mine.set_nonblocking(true).unwrap();
        let mut message = [0; 512];
        let len = mine.recv(&mut message).unwrap();
        assert!(keeper.take(&message[..len]));
        super::super::decisions::tests::lines(log).remove(0)
    }

    // spec(ap logs): On a host the proxy decrypts that has no URL rules, the rule for UDP that decryption denies, such as QUIC, is the host's decryption.
    #[test]
    fn udp_that_decryption_denies_is_logged_as_the_host_s_decryption() {
        let host = ["-", "+example.com"];
        let narrowed = ["-", "+example.com", "-gist.example.com"];
        let secret = |required| {
            let secret = super::super::Hidden {
                name: "API_TOKEN".to_owned(),
                value: b"value".to_vec(),
                placeholder: b"placeholder".to_vec(),
                hosts: vec!["example.com".to_owned()],
                required,
            };
            Injection {
                secrets: vec![secret],
                ..Injection::default()
            }
        };
        for port in [443, 53] {
            let decryption =
                format!("deny   example.com:{port}  the host's decryption, which only TCP passes");
            // A narrowed host, a hidden secret's bound host, and a key's.
            assert_eq!(udp_line(&narrowed, Injection::default(), port), decryption);
            assert_eq!(udp_line(&host, secret(false), port), decryption);
            assert_eq!(udp_line(&host, secret(true), port), decryption);
        }
        // UDP that no rule allows is denied without it.
        let on_one_port = ["-", "+example.com:443", "-gist.example.com"];
        assert_eq!(
            udp_line(&on_one_port, Injection::default(), 53),
            "deny   example.com:53  the default"
        );
        // A host with URL rules gets none either, by its URL rules.
        let url = ["-", "+example.com", "-https://example.com/secret"];
        assert_eq!(
            udp_line(&url, secret(false), 443),
            "deny   example.com:443  the host's URL rules, which only HTTP meets"
        );
    }

    /// The lines `ap logs` shows for what came on `reports`, whose other end
    /// is closed, under the `NETWORK` rules of `rules`. Each report must be a
    /// decision, and none a blocked host.
    fn logged(rules: &[&str], reports: OwnedFd) -> Vec<String> {
        let (mut keeper, log) = super::super::decisions::tests::keeper(rules);
        let reports = UnixDatagram::from(reports);
        let mut message = [0; 512];
        while let Ok(len @ 1..) = reports.recv(&mut message) {
            assert!(keeper.take(&message[..len]), "{rules:?}");
        }
        super::super::decisions::tests::lines(log)
    }

    // spec(ap logs): A connection to a name that gets no address is denied, and its rule says that your host's resolver gave none.
    // spec(ap logs): A TCP connection whose lookup takes longer than 15 seconds counts as one.
    // spec(Run): It leaves out a connection to a name that gets no address.
    #[test]
    fn a_name_that_gets_no_address_is_logged_and_is_no_blocked_host() {
        let rules = ["-", "+example.com"];
        let (network, harness) = read_rules(&rules);
        let (reports, theirs) = super::super::link().unwrap();
        let reporter = Reporter::new(theirs.as_raw_fd(), network.clone(), harness.clone());
        let (ap_run, lookups) = super::super::link().unwrap();
        let ap_run = UnixDatagram::from(ap_run);
        let mut resolver = super::super::resolver_for(&network, &harness, None).unwrap();
        let mut proxy =
            Proxy::new(network, harness, UnixDatagram::from(lookups)).reporting(Rc::new(reporter));
        let mut stack = super::super::stack();

        let pooled = super::super::tests::example_com(&mut resolver);
        let destination = SocketAddr::from((pooled, 443));
        let source = |port| SocketAddr::from((guest::net::IPV4, port));
        let tcp = |port| Flow::Tcp {
            source: source(port),
            destination,
        };
        let udp = Flow::Udp {
            source: source(49152),
            destination,
        };
        let now = Instant::now();
        for flow in [tcp(49152), udp] {
            proxy.decide(&flow, &resolver, now);
            let mut question = [0; 512];
            ap_run.recv(&mut question).unwrap();
            // An answer with no address is the question's id alone.
            ap_run.send(&question[1..5]).unwrap();
            proxy.answers(&mut stack, now).unwrap();
        }
        // The lookup of this one never comes back.
        proxy.decide(&tcp(49153), &resolver, now);
        proxy.answers(&mut stack, now + LOOKUP_WAIT).unwrap();
        let late = now + LOOKUP_WAIT + Duration::from_millis(1);
        proxy.answers(&mut stack, late).unwrap();
        drop((proxy, theirs));

        let line = "deny   example.com:443  no address from your host's resolver";
        assert_eq!(logged(&rules, reports), [line; 3]);
    }

    // spec(NETWORK): A connection to an address in the pool that no name has is refused.
    #[test]
    fn a_pool_address_that_no_name_has_is_refused_whatever_the_rules() {
        let open = vec!["+"];
        let denied = [&open[..], &super::super::tests::PRIVATE_BLOCKS_DENIED].concat();
        for rules in [open, denied] {
            let (network, harness) = read_rules(&rules);
            let mut resolver = super::super::resolver_for(&network, &harness, None).unwrap();
            let named = super::super::tests::example_com(&mut resolver);
            let unnamed = Ipv4Addr::from_bits(named.to_bits() + 1);
            assert!(resolver.owns(unnamed));

            let (_ap_run, lookups) = super::super::link().unwrap();
            let mut proxy = Proxy::new(network, harness, UnixDatagram::from(lookups));
            let mut refuses = |flow| {
                let verdict = proxy.decide(&flow, &resolver, Instant::now());
                matches!(verdict, Verdict::Refuse)
            };
            let source = SocketAddr::from((guest::net::IPV4, 49152));
            for (address, refused) in [(named, false), (unnamed, true)] {
                let destination = SocketAddr::from((address, 443));
                let tcp = Flow::Tcp {
                    source,
                    destination,
                };
                let udp = Flow::Udp {
                    source,
                    destination,
                };
                assert_eq!(refuses(tcp), refused, "{rules:?} {address}");
                assert_eq!(refuses(udp), refused, "{rules:?} {address}");
            }
        }
    }

    // spec(ap logs): Where the rules would allow a connection to an address in the resolver's pool that no name has, the rule is the resolver's pool (see [`NETWORK`](#network)).
    // spec(Run): It leaves out a connection to an address in the resolver's pool that no name has.
    #[test]
    fn a_pool_address_that_no_name_has_is_logged_and_is_no_blocked_host() {
        let pool = "the resolver's pool, where no name has this address";
        let denied = [&["+"][..], &super::super::tests::PRIVATE_BLOCKS_DENIED].concat();
        for (rules, rule) in [
            (&["+"][..], pool),
            (&["-", "+example.com"], "the default"),
            // The proxy of a run that can reach nothing.
            (&["-"], "the default"),
            (&denied, "NETWORK -198.18.0.0/15"),
        ] {
            let (network, harness) = read_rules(rules);
            let resolver = super::super::resolver_for(&network, &harness, None).unwrap();
            // A host rule moves no pool, so this is an address of the pool,
            // which this resolver gave no name.
            let (open, _) = read_rules(&[rules, &["+example.com"]].concat());
            let mut naming = super::super::resolver_for(&open, &harness, None).unwrap();
            let address = super::super::tests::example_com(&mut naming);
            assert!(resolver.owns(address), "{rules:?} {address}");

            let (reports, theirs) = super::super::link().unwrap();
            let reporter = Reporter::new(theirs.as_raw_fd(), network.clone(), harness.clone());
            let (_ap_run, lookups) = super::super::link().unwrap();
            let proxy = match super::super::reaches_nothing(&network, &harness) {
                true => Proxy::refusing(),
                false => Proxy::new(network, harness, UnixDatagram::from(lookups)),
            };
            let mut proxy = proxy.reporting(Rc::new(reporter));
            let source = SocketAddr::from((guest::net::IPV4, 49152));
            let destination = SocketAddr::from((address, 443));
            let tcp = Flow::Tcp {
                source,
                destination,
            };
            let udp = Flow::Udp {
                source,
                destination,
            };
            for flow in [tcp, udp] {
                let verdict = proxy.decide(&flow, &resolver, Instant::now());
                assert!(matches!(verdict, Verdict::Refuse), "{rules:?}");
            }
            drop((proxy, theirs));

            let line = format!("deny   {destination}  {rule}");
            assert_eq!(logged(rules, reports), [line.clone(), line], "{rules:?}");
        }
    }

    // spec(NETWORK): It tries them in the order your host's resolver gives, but with IPv6 and IPv4 addresses in turn.
    #[test]
    fn a_name_s_addresses_are_tried_with_the_families_in_turn() {
        let ordered = |addresses: &[&str]| -> Vec<String> {
            let addresses = addresses.iter().map(|address| address.parse().unwrap());
            (in_turn(addresses.collect()).iter())
                .map(IpAddr::to_string)
                .collect()
        };
        assert_eq!(
            ordered(&["::1", "::2", "::3", "1.1.1.1", "1.1.1.2"]),
            ["::1", "1.1.1.1", "::2", "1.1.1.2", "::3"]
        );
        assert_eq!(
            ordered(&["1.1.1.1", "::1", "::2", "::3"]),
            ["1.1.1.1", "::1", "::2", "::3"]
        );
    }

    /// `ap run` holds the other end of the socket the proxy asks for
    /// lookups on, so it ending ends the run, and the proxy with it. The
    /// network process says something only when its proxy fails.
    #[test]
    fn the_proxy_ends_without_failing_when_ap_run_ends_first() {
        let instructions = agentfile::parse("AGENT claude\nNETWORK +\n").unwrap();
        let network = Network::read(&instructions).unwrap();
        let (guest, link) = super::super::link().unwrap();
        let (ap_run, lookups) = super::super::link().unwrap();
        drop(ap_run);
        let mut resolver = super::super::resolver_for(&network, &[], None).unwrap();
        let mut proxy = Proxy::new(network, Vec::new(), UnixDatagram::from(lookups));
        let served = proxy.serve(&File::from(link), &mut super::super::stack(), &mut resolver);
        assert!(served.is_ok(), "{served:?}");
        drop(guest);
    }

    /// Completes one TCP handshake from an in-memory guest into `stack`, and
    /// returns the connection `stack` accepted.
    #[cfg(target_os = "linux")]
    fn accepted_connection(stack: &mut Stack) -> ConnectionId {
        use smoltcp::iface::{Config as IfaceConfig, Interface, SocketSet};
        use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
        use smoltcp::socket::tcp;
        use smoltcp::time::Instant as SmolInstant;
        use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr};

        #[derive(Default)]
        struct LoopbackLink {
            to_guest: VecDeque<Vec<u8>>,
            from_guest: VecDeque<Vec<u8>>,
        }
        struct Rx(Vec<u8>);
        struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);
        impl phy::RxToken for Rx {
            fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
                f(&self.0)
            }
        }
        impl phy::TxToken for Tx<'_> {
            fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
                let mut frame = vec![0; len];
                let result = f(&mut frame);
                self.0.push_back(frame);
                result
            }
        }
        impl Device for LoopbackLink {
            type RxToken<'a> = Rx;
            type TxToken<'a> = Tx<'a>;
            fn receive(&mut self, _: SmolInstant) -> Option<(Rx, Tx<'_>)> {
                let frame = self.to_guest.pop_front()?;
                Some((Rx(frame), Tx(&mut self.from_guest)))
            }
            fn transmit(&mut self, _: SmolInstant) -> Option<Tx<'_>> {
                Some(Tx(&mut self.from_guest))
            }
            fn capabilities(&self) -> DeviceCapabilities {
                let mut caps = DeviceCapabilities::default();
                caps.medium = Medium::Ethernet;
                caps.max_transmission_unit = 1514;
                caps
            }
        }

        let mut link = LoopbackLink::default();
        let config = IfaceConfig::new(HardwareAddress::Ethernet(EthernetAddress(guest::net::MAC)));
        let mut iface = Interface::new(config, &mut link, SmolInstant::from_millis(0));
        iface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::new(
                    IpAddress::Ipv4(guest::net::IPV4),
                    guest::net::IPV4_PREFIX,
                ))
                .unwrap();
        });
        iface
            .routes_mut()
            .add_default_ipv4_route(guest::net::IPV4_GATEWAY)
            .unwrap();
        let mut sockets = SocketSet::new(Vec::new());
        let buffer = || tcp::SocketBuffer::new(vec![0; 4096]);
        let mut socket = tcp::Socket::new(buffer(), buffer());
        socket
            .connect(
                iface.context(),
                SocketAddr::from(([203, 0, 113, 7], 80)),
                49152,
            )
            .unwrap();
        sockets.add(socket);

        let now = Instant::now();
        for step in 0..64 {
            iface.poll(SmolInstant::from_millis(step), &mut link, &mut sockets);
            while let Some(frame) = link.from_guest.pop_front() {
                stack.receive(&frame, now, |_| true);
            }
            if let Some(connection) = stack.accept() {
                return connection.id;
            }
            while let Some(frame) = stack.transmit() {
                link.to_guest.push_back(frame);
            }
        }
        panic!("stack never accepted the guest's TCP connection");
    }

    /// Waits for `fd` to report an event for `events`, retrying on `EINTR`.
    #[cfg(target_os = "linux")]
    fn poll_ready(fd: i32, events: i16) -> i16 {
        loop {
            let mut polled = libc::pollfd {
                fd,
                events,
                revents: 0,
            };
            // SAFETY: `polled` is one valid `pollfd` that outlives the call.
            let ready = unsafe { libc::poll(&raw mut polled, 1, 5_000) };
            if ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            assert_eq!(
                ready,
                1,
                "poll({fd}, {events}) failed: {}",
                io::Error::last_os_error()
            );
            return polled.revents;
        }
    }

    #[cfg(target_os = "linux")]
    fn assert_wait_sleeps_with_idle_pipe(pipe: Pipe) {
        assert!(!pipe.wants_to_read());
        assert!(!pipe.wants_to_write());
        let fd = pipe.upstream().as_raw_fd();
        let (guest, link) = super::super::link().unwrap();
        let mut proxy = Proxy::refusing();
        proxy.pipes.push(pipe);
        let wait = Duration::from_millis(50);
        let started = Instant::now();
        let ready = proxy.wait(link.as_raw_fd(), wait).unwrap();
        let elapsed = started.elapsed();
        assert!(
            !ready.contains(&fd),
            "idle pipe fd {fd} woke Proxy::wait: {ready:?}"
        );
        assert!(
            elapsed >= wait,
            "Proxy::wait returned early after {elapsed:?} (expected at least {wait:?})"
        );
        drop(guest);
    }

    /// Only Linux's `poll` returns for such a socket when it's asked for no
    /// events.
    #[cfg(target_os = "linux")]
    #[test]
    fn wait_sleeps_when_an_idle_pipe_s_upstream_hung_up_or_reset() {
        use std::net::{Shutdown, TcpListener};

        let loopback_pipe = |stack: &mut Stack| {
            let id = accepted_connection(stack);
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let upstream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            upstream.set_nonblocking(true).unwrap();
            let (server, _) = listener.accept().unwrap();
            (Pipe::new(id, upstream), server)
        };

        // Both halves of the upstream socket are shut (POLLHUP).
        let mut stack = super::super::stack();
        let (mut pipe, server) = loopback_pipe(&mut stack);
        drop(server);
        assert_ne!(
            poll_ready(pipe.upstream().as_raw_fd(), libc::POLLIN) & libc::POLLIN,
            0
        );
        assert!(pipe.pump(&mut stack));
        pipe.upstream().shutdown(Shutdown::Write).unwrap();
        assert_ne!(
            poll_ready(pipe.upstream().as_raw_fd(), 0) & libc::POLLHUP,
            0
        );
        assert_wait_sleeps_with_idle_pipe(pipe);

        // Guest buffer is full so `to_guest` stays non-empty, and the peer
        // resets the upstream socket (POLLERR).
        let mut stack = super::super::stack();
        let (mut pipe, mut server) = loopback_pipe(&mut stack);
        server.set_nonblocking(true).unwrap();
        let chunk = [b'x'; 16 * 1024];
        while pipe.wants_to_read() {
            match server.write(&chunk) {
                Ok(n) => assert!(n > 0),
                Err(error) if waited(&error) => {}
                Err(error) => panic!("{error}"),
            }
            poll_ready(pipe.upstream().as_raw_fd(), libc::POLLIN);
            assert!(pipe.pump(&mut stack));
        }
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: `linger` is valid for `SO_LINGER` and outlives the call.
        let set = unsafe {
            libc::setsockopt(
                server.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const linger).cast(),
                size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        assert_eq!(set, 0, "{}", io::Error::last_os_error());
        drop(server);
        assert_ne!(
            poll_ready(pipe.upstream().as_raw_fd(), 0) & libc::POLLERR,
            0
        );
        assert_wait_sleeps_with_idle_pipe(pipe);
    }
}
