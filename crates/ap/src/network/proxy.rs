//! The network process's loop: it passes frames between the link and the
//! stack, answers the guest's queries, and opens a connection of its own
//! for each flow the rules allow, on one thread.

use std::fs::File;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
#[cfg(target_os = "linux")]
use std::os::fd::FromRawFd;
use std::os::fd::{AsRawFd, OwnedFd};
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
/// How long an open connection waits for the guest to finish its handshake.
const ACCEPT_WAIT: Duration = Duration::from_secs(30);
/// How long a connection that a name decided waits for the guest to send
/// first, before it connects anyway, for a protocol where the server
/// speaks first.
pub(super) const SILENT_WAIT: Duration = Duration::from_millis(250);
/// How long a UDP flow lasts with no datagram either way.
const UDP_IDLE: Duration = Duration::from_secs(60);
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
    /// Waits for `socket` to connect to `address`, with `rest` to try
    /// after it.
    Connecting {
        socket: OwnedFd,
        address: IpAddr,
        rest: Vec<IpAddr>,
        since: Instant,
    },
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
    /// The name has URL rules, and the flow is UDP, which isn't HTTP.
    NotHttp,
    /// The proxy decrypts TLS to the name, which has no URL rules, and the
    /// flow is UDP that it would have to read: QUIC's, or any UDP to a
    /// host whose every request must carry a placeholder.
    NotTcp,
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
            Check::NotHttp => Some(Rule::NotHttp),
            Check::NotTcp => Some(Rule::Decryption),
            _ => None,
        }
    }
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
                    reporter.refused(&Rule::NotHttp, Some(name), address, port);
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
            if let Step::Connecting { socket, .. } = &opening.step {
                fds.push(event(socket.as_raw_fd(), libc::POLLOUT));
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
        let Some((network, harness, asker)) = &mut self.policy else {
            // A connection to the pool's address is to no host, since the
            // resolver answers no name.
            let pooled = matches!(destination.ip(), IpAddr::V4(v4) if resolver.owns(v4));
            if !pooled {
                report(reporter, None, destination.ip(), destination.port());
            }
            return Verdict::Refuse;
        };
        if !tcp {
            let known = self
                .flows
                .iter()
                .find(|known| known.guest == guest && known.destination == destination);
            if let Some(known) = known {
                return match known.state {
                    UdpState::Failed => Verdict::Refuse,
                    _ => Verdict::Take,
                };
            }
        }
        let target = match destination.ip() {
            IpAddr::V4(v4) if resolver.owns(v4) => match resolver.name_of(v4) {
                Some(name) if name == YOUR_HOST => Target::Addresses(
                    Some(name.to_owned()),
                    vec![Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()],
                ),
                Some(name) => Target::Name(name.to_owned()),
                // An address the resolver never handed out.
                None => return Verdict::Refuse,
            },
            address => Target::Addresses(None, vec![address]),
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
                Err((addresses, decrypts)) => match connecting(addresses, port, now) {
                    Some(step) => (step, decrypts),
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
                match connecting(allowed, port, now) {
                    Some(step) => opening.step = step,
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

    /// Moves on each connection whose socket is `ready`, or that has waited
    /// too long.
    fn connects(&mut self, stack: &mut Stack, ready: &[i32], now: Instant) {
        let mut at = 0;
        while at < self.opening.len() {
            let opening = &mut self.opening[at];
            let Step::Connecting {
                socket,
                rest,
                since,
                ..
            } = &mut opening.step
            else {
                at += 1;
                continue;
            };
            let fd = socket.as_raw_fd();
            let done = ready.contains(&fd);
            if !done && now.duration_since(*since) < CONNECT_WAIT {
                at += 1;
                continue;
            }
            let connected = done.then(|| socket_error(fd)).and_then(Result::ok) == Some(0);
            if connected {
                let opening = self.opening.remove(at);
                let Step::Connecting {
                    socket, address, ..
                } = opening.step
                else {
                    unreachable!()
                };
                let upstream = TcpStream::from(socket);
                match opening.guest {
                    Guest::Held => {
                        stack.release(opening.flow, true, now);
                        self.waiting.push(Waiting {
                            flow: opening.flow,
                            upstream,
                            since: now,
                            decrypts: (opening.name)
                                .zip(opening.decrypts)
                                .map(|(name, reads)| (name, address, reads)),
                        });
                    }
                    Guest::Taken(id, check, passed) => {
                        let guard = Box::new(Checked(check));
                        self.pipes.push(Pipe::guarded(id, upstream, passed, guard));
                    }
                }
                continue;
            }
            let port = flow_destination(&opening.flow).port();
            match connecting(std::mem::take(rest), port, now) {
                Some(step) => {
                    opening.step = step;
                    at += 1;
                }
                None => {
                    let opening = self.opening.remove(at);
                    refuse(stack, opening, now);
                }
            }
        }
    }

    /// Pairs each connection the stack accepted with its open upstream.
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
        // The guest never finished its handshake.
        self.waiting.retain(|waiting| {
            let late = now.duration_since(waiting.since) >= ACCEPT_WAIT;
            if late {
                stack.abandon(waiting.flow);
            }
            !late
        });
    }

    /// Reads the first bytes of each connection a name decided, and
    /// connects it once its check passes something, or the guest has sent
    /// nothing for a while. One that the check refuses, or that the guest
    /// cuts off or never opens, gets a reset.
    fn checks(&mut self, stack: &mut Stack, now: Instant) {
        let mut buffer = [0; 16 * 1024];
        let mut at = 0;
        while at < self.checking.len() {
            let checking = &mut self.checking[at];
            let late = now.duration_since(checking.since) >= ACCEPT_WAIT;
            let Some((id, accepted)) = checking.accepted else {
                if late {
                    stack.abandon(checking.flow);
                    self.checking.remove(at);
                } else {
                    at += 1;
                }
                continue;
            };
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
            match connecting(checking.addresses, port, now) {
                Some(step) => self.opening.push(Opening {
                    flow: checking.flow,
                    name: None,
                    since: now,
                    step,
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
            flow.used = now;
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
        let (live, idle): (Vec<_>, Vec<_>) =
            (self.flows.drain(..)).partition(|flow| now.duration_since(flow.used) < UDP_IDLE);
        self.flows = live;
        // A port that no flow uses any longer gives its buffers back.
        for flow in idle {
            let port = flow.destination.port();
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
        (None, Some(&address), Some(rule)) => reporter.refused(&rule, name, address, port),
        (None, Some(&address), None) => reporter.blocked(&connection(address)),
        (None, None, _) => reporter.refused(&Rule::Unresolved, name, destination.ip(), port),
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

/// Reports to `reporter`, if there is one, a connection it blocked.
fn report(reporter: Option<&Reporter>, name: Option<&str>, address: IpAddr, port: u16) {
    if let Some(reporter) = reporter {
        reporter.report(Blocked::Connection {
            name: name.map(str::to_owned),
            address,
            port,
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
    let url = name.is_some_and(|name| url_rules(network, name));
    let bound = name.is_some_and(|name| injection.binds(name));
    let narrowed = name.is_some_and(|name| net::narrowed(network, harness, name, port));
    // UDP to such a host, QUIC among it, isn't HTTP. QUIC to another host
    // the proxy decrypts would carry what the proxy can't read: a request
    // for another name, or the placeholder. A host whose every request must
    // carry a placeholder gets no UDP at all.
    let required = name.is_some_and(|name| injection.requires(name));
    if url && !tcp {
        return (Vec::new(), Check::NotHttp);
    }
    if ((bound || narrowed) && port == 443 || required) && !tcp {
        return (Vec::new(), Check::NotTcp);
    }
    let requests = url;
    let mut by_name = false;
    let allowed = addresses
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

/// Starts connecting to the first of `addresses` that takes a connect, and
/// keeps the rest to try after it.
fn connecting(mut addresses: Vec<IpAddr>, port: u16, now: Instant) -> Option<Step> {
    while !addresses.is_empty() {
        let address = addresses.remove(0);
        if let Ok(socket) = open(SocketAddr::new(address, port), libc::SOCK_STREAM) {
            return Some(Step::Connecting {
                socket,
                address,
                rest: addresses,
                since: now,
            });
        }
    }
    None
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
#[cfg(target_os = "linux")]
fn open(to: SocketAddr, kind: libc::c_int) -> io::Result<OwnedFd> {
    let (family, address, length) = sockaddr(to);
    // SAFETY: a plain call, whose result is checked.
    let fd = unsafe { libc::socket(family, kind | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is new, and nothing else owns it.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: `address` holds `length` bytes of a socket address.
    let connected = unsafe { libc::connect(fd, (&raw const address).cast(), length) };
    if connected != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error);
        }
    }
    Ok(socket)
}

/// macOS has no `SOCK_NONBLOCK` or `SOCK_CLOEXEC`, and no stand-in for them
/// yet.
#[cfg(target_os = "macos")]
fn open(_to: SocketAddr, _kind: libc::c_int) -> io::Result<OwnedFd> {
    Err(crate::not_on_macos())
}

/// `address` as the socket address that `connect` takes.
#[cfg(target_os = "linux")]
fn sockaddr(address: SocketAddr) -> (libc::c_int, libc::sockaddr_storage, libc::socklen_t) {
    // SAFETY: an all-zero `sockaddr_storage` is valid.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    match address {
        SocketAddr::V4(v4) => {
            let raw = libc::sockaddr_in {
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
            io::ErrorKind::WouldBlock => return Ok(None),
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

/// Whether a socket call only ran out of time, or was interrupted.
fn waited(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

/// Whether the link's other end has closed.
fn hung_up(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::net::TcpListener;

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

    /// What the network process reads of the `NETWORK` rules of `rules`,
    /// for a harness with no hosts.
    #[cfg(target_os = "linux")]
    fn read_rules(rules: &[&str]) -> (Network, Vec<String>) {
        let args: Vec<std::ffi::OsString> = (std::iter::once("--").chain(rules.iter().copied()))
            .map(Into::into)
            .collect();
        super::super::rules(&args).unwrap()
    }

    /// The line `ap logs` shows for UDP to `example.com` on `port`, under
    /// the `NETWORK` rules of `rules`, with the secrets of `injection`.
    #[cfg(target_os = "linux")]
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
    #[cfg(target_os = "linux")]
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
        let decryption = "deny   example.com:443  the host's decryption, which only TCP passes";
        // QUIC to a narrowed host, and to a hidden secret's bound host.
        assert_eq!(udp_line(&narrowed, Injection::default(), 443), decryption);
        assert_eq!(udp_line(&host, secret(false), 443), decryption);
        // A key's host gets no UDP on any port.
        assert_eq!(
            udp_line(&host, secret(true), 53),
            decryption.replace(":443", ":53")
        );
        // A host with URL rules gets none either, by its URL rules.
        let url = ["-", "+example.com", "-https://example.com/secret"];
        assert_eq!(
            udp_line(&url, secret(false), 443),
            "deny   example.com:443  the host's URL rules, which only HTTP meets"
        );
    }

    /// The pool's address that `resolver` answers `example.com` with.
    #[cfg(target_os = "linux")]
    fn pooled(resolver: &mut Resolver) -> IpAddr {
        let query = b"\x12\x34\x01\0\0\x01\0\0\0\0\0\0\x07example\x03com\0\0\x01\0\x01";
        let answer = resolver.answer(query).unwrap();
        let address: [u8; 4] = *answer.last_chunk().unwrap();
        address.into()
    }

    // spec(ap logs): A connection to a name that gets no address is denied, and its rule says that your host's resolver gave none.
    // spec(ap logs): A TCP connection whose lookup takes longer than 15 seconds counts as one.
    // spec(Run): It leaves out a connection to a name that gets no address.
    #[cfg(target_os = "linux")]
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

        let destination = SocketAddr::new(pooled(&mut resolver), 443);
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

        let (mut keeper, log) = super::super::decisions::tests::keeper(&rules);
        let reports = UnixDatagram::from(reports);
        let mut message = [0; 512];
        while let Ok(len @ 1..) = reports.recv(&mut message) {
            // Each report is a decision, and none is a blocked host.
            assert!(keeper.take(&message[..len]));
        }
        let line = "deny   example.com:443  no address from your host's resolver";
        assert_eq!(super::super::decisions::tests::lines(log), [line; 3]);
    }

    /// A proxy that looked `example.com` up for a guest's connection.
    #[cfg(target_os = "linux")]
    struct Raced {
        proxy: Proxy,
        stack: Stack,
        /// When the lookup was answered.
        start: Instant,
        link: OwnedFd,
        /// The other ends of the link and of the lookups.
        _ends: (OwnedFd, UnixDatagram),
    }

    #[cfg(target_os = "linux")]
    impl Raced {
        /// One whose lookup found `addresses`, for a connection to `port`.
        fn new(addresses: [Ipv4Addr; 2], port: u16) -> Raced {
            // An IP rule allows loopback, and nothing reads the connection.
            let (network, harness) = read_rules(&["+", "+127.0.0.0/8"]);
            let (guest, link) = super::super::link().unwrap();
            let (ap_run, lookups) = super::super::link().unwrap();
            let ap_run = UnixDatagram::from(ap_run);
            let mut resolver = super::super::resolver_for(&network, &harness, None).unwrap();
            let mut proxy = Proxy::new(network, harness, UnixDatagram::from(lookups));
            let mut stack = super::super::stack();
            let flow = Flow::Tcp {
                source: SocketAddr::from((guest::net::IPV4, 49152)),
                destination: SocketAddr::new(pooled(&mut resolver), port),
            };
            let start = Instant::now();
            proxy.decide(&flow, &resolver, start);
            let mut question = [0; 512];
            ap_run.recv(&mut question).unwrap();
            let mut answer = question[1..5].to_vec();
            for address in addresses {
                answer.push(4);
                answer.extend(address.octets());
            }
            ap_run.send(&answer).unwrap();
            proxy.answers(&mut stack, start).unwrap();
            Raced {
                proxy,
                stack,
                start,
                link,
                _ends: (guest, ap_run),
            }
        }

        /// Takes a turn `millis` after the lookup, with no socket ready.
        fn pass(&mut self, millis: u64) {
            let now = self.start + Duration::from_millis(millis);
            self.proxy.connects(&mut self.stack, &[], now);
        }

        /// Waits for a socket to be ready, takes a turn `millis` after the
        /// lookup, and returns the address the connection opened to, if it
        /// did. The wait's limit only guards against a hang.
        fn opened(&mut self, millis: u64) -> Option<IpAddr> {
            let now = self.start + Duration::from_millis(millis);
            let guard = Duration::from_secs(10);
            let ready = self.proxy.wait(self.link.as_raw_fd(), guard).unwrap();
            self.proxy.connects(&mut self.stack, &ready, now);
            let waiting = self.proxy.waiting.first()?;
            Some(waiting.upstream.peer_addr().unwrap().ip())
        }
    }

    /// The addresses a lookup finds, in its order.
    #[cfg(target_os = "linux")]
    const FIRST: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
    #[cfg(target_os = "linux")]
    const SECOND: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);

    /// A listener on `address` that answers no connection until the one it
    /// holds is accepted, and that one.
    #[cfg(target_os = "linux")]
    fn silent(address: Ipv4Addr, port: u16) -> (TcpListener, TcpStream) {
        let listener = TcpListener::bind((address, port)).unwrap();
        // SAFETY: a plain call on a socket that `listener` owns.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let held = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        poll_ready(listener.as_raw_fd(), libc::POLLIN);
        (listener, held)
    }

    // spec(NETWORK): **Several addresses.** The proxy opens a TCP connection to a name through the first to answer of the name's addresses that the rules allow.
    // spec(NETWORK): It starts on the next address 250 milliseconds after it started on the last one, or as soon as that one fails, and the earlier ones can still answer.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_s_next_address_is_tried_250_milliseconds_after_a_silent_one() {
        let second = TcpListener::bind((SECOND, 0)).unwrap();
        second.set_nonblocking(true).unwrap();
        let port = second.local_addr().unwrap().port();
        let _first = silent(FIRST, port);
        let mut raced = Raced::new([FIRST, SECOND], port);
        raced.pass(249);
        assert!(waited(&second.accept().unwrap_err()));
        raced.pass(250);
        assert_eq!(raced.opened(250), Some(SECOND.into()));
    }

    // spec(NETWORK): It starts on the next address 250 milliseconds after it started on the last one, or as soon as that one fails, and the earlier ones can still answer.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_s_earlier_address_can_still_answer() {
        let (first, _held) = silent(FIRST, 0);
        let port = first.local_addr().unwrap().port();
        let _second = silent(SECOND, port);
        let mut raced = Raced::new([FIRST, SECOND], port);
        raced.pass(250);
        // It answers the next SYN that the kernel sends it.
        first.accept().unwrap();
        assert_eq!(raced.opened(250), Some(FIRST.into()));
    }

    // spec(NETWORK): It starts on the next address 250 milliseconds after it started on the last one, or as soon as that one fails, and the earlier ones can still answer.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_s_next_address_is_tried_as_soon_as_one_fails() {
        // Nothing listens on the first address, so it refuses.
        let second = TcpListener::bind((SECOND, 0)).unwrap();
        let port = second.local_addr().unwrap().port();
        let mut raced = Raced::new([FIRST, SECOND], port);
        assert_eq!(raced.opened(0), None);
        assert_eq!(raced.opened(0), Some(SECOND.into()));
    }

    /// `ap run` holds the other end of the socket the proxy asks for
    /// lookups on, so it ending ends the run, and the proxy with it. The
    /// network process says something only when its proxy fails.
    #[cfg(target_os = "linux")]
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
        use std::collections::VecDeque;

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

    #[cfg(target_os = "linux")]
    #[test]
    fn wait_sleeps_when_an_idle_pipe_s_upstream_hung_up_or_reset() {
        use std::net::Shutdown;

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
