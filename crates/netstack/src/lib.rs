//! The network process's TCP/IP stack: one Ethernet interface on the guest's
//! link that ends every TCP connection, and takes every UDP datagram, to any
//! unicast address and port. It routes nothing and opens no socket on the host. Frames
//! come in through [`Stack::receive`] and go out through [`Stack::transmit`].
//! The caller takes or refuses each new [`Flow`]: a refused TCP connection
//! gets a reset, and a refused datagram is dropped, with no answer. It can
//! also hold a TCP connection at its SYN, while it connects to the real
//! destination, and then take or refuse it. It decides what to do with each
//! connection and datagram it takes, and a [`Pipe`] forwards a connection
//! to a stream the caller opened.

#![forbid(unsafe_code)]

mod pipe;
mod resolver;

pub use pipe::{Guard, Pipe};
pub use resolver::{Pool, Resolver};

use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::time::Instant;

use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, ChecksumCapabilities, Device, DeviceCapabilities, Medium};
use smoltcp::socket::{Socket, raw, tcp, udp};
use smoltcp::time::{Duration as SmolDuration, Instant as SmolInstant};
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, ETHERNET_HEADER_LEN, EthernetAddress, EthernetFrame,
    EthernetProtocol, HardwareAddress, IPV4_HEADER_LEN, IPV6_HEADER_LEN, Icmpv6Message,
    Icmpv6Packet, IpAddress, IpCidr, IpProtocol, IpVersion, Ipv4Packet, Ipv4Repr, Ipv6ExtHeader,
    Ipv6ExtHeaderRepr, Ipv6FragmentHeader, Ipv6FragmentRepr, Ipv6HopByHopHeader, Ipv6HopByHopRepr,
    Ipv6OptionFailureType, Ipv6OptionRepr, Ipv6Packet, Ipv6Repr, TcpControl, TcpPacket, TcpRepr,
    UDP_HEADER_LEN, UdpPacket, UdpRepr,
};

/// Bytes each TCP connection buffers in each direction.
const TCP_BUFFER: usize = 64 * 1024;
/// Datagrams, and their bytes, each UDP port buffers in each direction.
const UDP_DATAGRAMS: usize = 32;
const UDP_BUFFER: usize = 64 * 1024;
/// The TCP connections the guest may have started but not finished opening,
/// whether the stack took or the caller holds them.
const HALF_OPEN: usize = 64;
/// The TCP connections the guest may have at once, with those, and those that
/// the caller forgot and that still have a reset to send. Each one the stack
/// took costs two [`TCP_BUFFER`]s, and the caller's [`Pipe`] for it two more
/// buffers.
const CONNECTIONS: usize = 2048;
/// The destination ports the guest may send UDP to at once. Each one costs
/// a [`UDP_BUFFER`], and up to another for its replies.
const UDP_PORTS: usize = 32;
/// How long the reset of a forgotten connection, or a UDP reply, may wait for
/// the guest's address to answer.
const ADDRESS_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// How long the stack waits before it asks for the same address again, which
/// is how long smoltcp waits before it asks for any.
const ASK_AGAIN: SmolDuration = SmolDuration::from_secs(1);
/// The addresses the stack asks for in that time, which is as many as UDP
/// replies can wait for at once.
const ASKS: usize = UDP_PORTS * UDP_DATAGRAMS;
/// The largest Ethernet frame on the link, without its check sequence.
const MAX_FRAME: usize = 1514;
/// The largest IP packet that a frame holds.
const MAX_PACKET: usize = MAX_FRAME - ETHERNET_HEADER_LEN;
/// The bytes of an IPv6 fragment header.
const IPV6_FRAGMENT_HEADER_LEN: usize = 8;
/// The bytes of a datagram that each IPv6 fragment but the last carries,
/// which is a multiple of 8.
const IPV6_FRAGMENT: usize = (MAX_PACKET - IPV6_HEADER_LEN - IPV6_FRAGMENT_HEADER_LEN) / 8 * 8;

/// The stack's place on the guest's link.
pub struct Config {
    pub mac: [u8; 6],
    pub ipv4: (Ipv4Addr, u8),
    pub ipv6: (Ipv6Addr, u8),
    /// Seeds the initial sequence numbers and ports the stack picks.
    pub seed: u64,
}

/// A connection the stack accepted, for [`Stack::recv`] and [`Stack::send`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionId(SocketHandle);

/// A TCP connection from the guest, and the destination it asked for.
#[derive(Debug)]
pub struct Connection {
    pub id: ConnectionId,
    pub source: SocketAddr,
    pub destination: SocketAddr,
}

/// What the guest opens, for the caller to take or refuse: a TCP connection,
/// at its SYN, or one UDP datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Tcp {
        source: SocketAddr,
        destination: SocketAddr,
    },
    Udp {
        source: SocketAddr,
        destination: SocketAddr,
    },
}

/// What the caller makes of a new [`Flow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Take,
    Refuse,
    /// Neither yet: the SYN of a TCP connection waits, unanswered, for
    /// [`Stack::release`]. The guest's copies of it go unanswered too, and
    /// aren't asked about. A datagram held is dropped.
    Hold,
}

/// A UDP datagram from the guest, and the destination it was sent to.
#[derive(Debug)]
pub struct Datagram {
    pub source: SocketAddr,
    pub destination: SocketAddr,
    pub payload: Vec<u8>,
}

pub struct Stack {
    config: Config,
    iface: Interface,
    sockets: SocketSet<'static>,
    link: Link,
    start: Instant,
    /// TCP sockets that listen for, or are still opening, a guest connection.
    opening: Vec<SocketHandle>,
    accepted: VecDeque<Connection>,
    /// The UDP socket for each destination port the guest has sent to.
    udp: BTreeMap<u16, SocketHandle>,
    /// The datagrams for the guest.
    replies: Vec<Reply>,
    /// Identifies the fragments of the last one over IPv6 that is larger
    /// than one frame.
    last_fragmented: u32,
    /// The SYN of each connection the caller holds.
    held: Vec<(Flow, Vec<u8>)>,
    /// TCP sockets the caller is done with, and the first poll since. Each
    /// is freed once it has sent the reset that an abort queued, or after a
    /// while if it never can.
    forgotten: Vec<(SocketHandle, Option<Instant>)>,
}

impl Stack {
    pub fn new(config: Config) -> Stack {
        let start = Instant::now();
        let mut link = Link::default();
        let iface = interface(&config, &mut link);
        Stack {
            config,
            iface,
            sockets: SocketSet::new(Vec::new()),
            link,
            start,
            opening: Vec::new(),
            accepted: VecDeque::new(),
            udp: BTreeMap::new(),
            replies: Vec::new(),
            last_fragmented: 0,
            held: Vec::new(),
            forgotten: Vec::new(),
        }
    }

    /// Takes one Ethernet frame from the guest, and handles it. If it opens a
    /// [`Flow`], `take` decides whether the stack takes it, as
    /// [`Stack::receive_holding`] says.
    pub fn receive(&mut self, frame: &[u8], now: Instant, take: impl FnOnce(&Flow) -> bool) {
        self.receive_holding(frame, now, |flow| match take(flow) {
            true => Verdict::Take,
            false => Verdict::Refuse,
        });
    }

    /// Takes one Ethernet frame from the guest, and handles it. If it opens a
    /// [`Flow`], `decide` says what the stack makes of it. A flow past the
    /// stack's limits on connections and UDP ports is dropped, unasked.
    pub fn receive_holding(
        &mut self,
        frame: &[u8],
        now: Instant,
        decide: impl FnOnce(&Flow) -> Verdict,
    ) {
        match self.classify(frame) {
            Seen::Drop => return,
            Seen::Other => {}
            // A SYN sent again is no new flow.
            Seen::Flow(flow) if self.is_opening(&flow) => {}
            Seen::Flow(flow) if self.held.iter().any(|(held, _)| *held == flow) => return,
            // The guest sends a SYN again, and a datagram is best effort.
            Seen::Flow(flow) if self.full(&flow) => return,
            Seen::Flow(flow) => match (decide(&flow), flow) {
                (Verdict::Take, Flow::Tcp { destination, .. }) => self.listen(destination),
                (Verdict::Take, Flow::Udp { destination, .. }) => self.bind(destination.port()),
                (Verdict::Hold, Flow::Tcp { .. }) => {
                    self.held.push((flow, frame.to_vec()));
                    return;
                }
                // With no socket to take it, smoltcp answers a SYN with a
                // reset.
                (Verdict::Refuse, Flow::Tcp { .. }) => self.link.refused = Some(flow),
                // smoltcp would answer it with a port unreachable message.
                (Verdict::Refuse | Verdict::Hold, Flow::Udp { .. }) => return,
            },
        }
        self.link.rx.push_back(frame.to_vec());
        self.poll(now);
    }

    /// Takes or refuses a connection the caller held. Its SYN is handled
    /// now, as if it had just come.
    pub fn release(&mut self, flow: Flow, take: bool, now: Instant) {
        let Some(at) = self.held.iter().position(|(held, _)| *held == flow) else {
            return;
        };
        let (_, frame) = self.held.remove(at);
        match flow {
            Flow::Tcp { destination, .. } if take => self.listen(destination),
            _ => self.link.refused = Some(flow),
        }
        self.link.rx.push_back(frame);
        self.poll(now);
    }

    /// Runs the stack's timers, and sends what its sockets have queued.
    pub fn poll(&mut self, now: Instant) {
        let at = self.at(now);
        let (iface, link, config) = (&mut self.iface, &mut self.link, &self.config);
        link.asked.retain(|_, last| at < *last + ASK_AGAIN);
        iface.poll(at, link, &mut self.sockets);
        let (refused, waits) = (link.refused.take(), std::mem::take(&mut link.waits));
        // If the stack has asked for no address lately, then a packet waits
        // only because its address is off the stack's subnets. A refused SYN
        // has no answer only for that reason too, or because an open
        // connection took it.
        if !link.asked.is_empty() {
            // The reset waits in no socket, so the guest's next SYN gets it.
            if let Some(Flow::Tcp {
                source,
                destination,
            }) = refused
            {
                link.ask(config, at, destination, source);
            }
            // smoltcp doesn't say which connection waits, so this asks for
            // the address of each.
            if waits {
                for (_, socket) in self.sockets.iter() {
                    if let Socket::Tcp(socket) = socket
                        && let (Some(local), Some(remote)) =
                            (socket.local_endpoint(), socket.remote_endpoint())
                    {
                        link.ask(config, at, local.into(), remote.into());
                    }
                }
            }
        }
        self.replies.retain_mut(|reply| {
            let late = (reply.waiting)
                .is_some_and(|since| now.saturating_duration_since(since) >= ADDRESS_WAIT);
            if late {
                return false;
            }
            // smoltcp sends one IPv4 fragment at each poll, and would
            // overwrite the rest with another such datagram, so each one
            // goes out whole before the next.
            loop {
                let sent = link.tx.len();
                iface.poll_egress(at, link, &mut reply.sockets);
                if link.tx.len() == sent {
                    break;
                }
            }
            if std::mem::take(&mut link.waits) {
                link.ask(config, at, reply.from, reply.to);
            }
            // One that waits for the guest's address stays.
            reply.waiting.get_or_insert(now);
            iface.poll_at(at, &reply.sockets).is_some()
        });
        let sockets = &mut self.sockets;
        self.forgotten.retain_mut(|(handle, since)| {
            let handle = *handle;
            let since = *since.get_or_insert(now);
            let socket = sockets.get::<tcp::Socket>(handle);
            // smoltcp keeps the endpoint of an aborted socket until its
            // reset has gone out, which waits for the guest's address.
            let resetting =
                socket.state() == tcp::State::Closed && socket.remote_endpoint().is_some();
            let keep = resetting && now.saturating_duration_since(since) < ADDRESS_WAIT;
            if !keep {
                sockets.remove(handle);
            }
            keep
        });
        let sockets = &mut self.sockets;
        let accepted = &mut self.accepted;
        self.opening.retain(|&handle| {
            let socket = sockets.get::<tcp::Socket>(handle);
            match socket.state() {
                tcp::State::SynReceived => true,
                // A socket that took no SYN, or went back to listening when
                // its connection was reset, would take a SYN nobody asked
                // about.
                tcp::State::Listen | tcp::State::Closed => {
                    sockets.remove(handle);
                    false
                }
                _ => {
                    if let (Some(local), Some(remote)) =
                        (socket.local_endpoint(), socket.remote_endpoint())
                    {
                        accepted.push_back(Connection {
                            id: ConnectionId(handle),
                            source: remote.into(),
                            destination: local.into(),
                        });
                    }
                    false
                }
            }
        });
    }

    /// How long the stack can wait for a frame before its timers need
    /// [`Stack::poll`], or `None` if they never do.
    pub fn delay(&mut self, now: Instant) -> Option<std::time::Duration> {
        let at = self.at(now);
        let replies = self.replies.iter().map(|reply| &reply.sockets);
        std::iter::once(&self.sockets)
            .chain(replies)
            .filter_map(|sockets| self.iface.poll_delay(at, sockets))
            .min()
            .map(|delay| std::time::Duration::from_micros(delay.total_micros()))
    }

    /// `now`, as smoltcp counts it.
    fn at(&self, now: Instant) -> SmolInstant {
        let millis = now.saturating_duration_since(self.start).as_millis();
        SmolInstant::from_millis(i64::try_from(millis).unwrap_or(i64::MAX))
    }

    /// How many TCP and UDP sockets the stack keeps.
    pub fn sockets(&self) -> usize {
        self.sockets.iter().count()
    }

    /// How many SYNs the caller holds.
    pub fn held(&self) -> usize {
        self.held.len()
    }

    /// The next Ethernet frame for the guest.
    pub fn transmit(&mut self) -> Option<Vec<u8>> {
        self.link.tx.pop_front()
    }

    /// The next connection the guest opened.
    pub fn accept(&mut self) -> Option<Connection> {
        self.accepted.pop_front()
    }

    /// Reads what the guest sent on a connection, and returns how many bytes.
    pub fn recv(&mut self, id: ConnectionId, buf: &mut [u8]) -> usize {
        self.sockets
            .get_mut::<tcp::Socket>(id.0)
            .recv_slice(buf)
            .unwrap_or(0)
    }

    /// Queues bytes for the guest on a connection, and returns how many fit.
    /// They go out at the next [`Stack::poll`].
    pub fn send(&mut self, id: ConnectionId, bytes: &[u8]) -> usize {
        self.sockets
            .get_mut::<tcp::Socket>(id.0)
            .send_slice(bytes)
            .unwrap_or(0)
    }

    /// Sends what is queued on a connection, then a FIN.
    pub fn close(&mut self, id: ConnectionId) {
        self.sockets.get_mut::<tcp::Socket>(id.0).close();
    }

    /// Resets a connection.
    pub fn abort(&mut self, id: ConnectionId) {
        self.sockets.get_mut::<tcp::Socket>(id.0).abort();
    }

    /// Whether the guest has closed its half of a connection, or reset it,
    /// and everything it sent has been read.
    pub fn received_all(&self, id: ConnectionId) -> bool {
        !self.sockets.get::<tcp::Socket>(id.0).may_recv()
    }

    /// Whether a connection has ended on both sides, or was reset, and
    /// everything the guest sent has been read. The caller then forgets it.
    pub fn ended(&self, id: ConnectionId) -> bool {
        self.closed(id) && self.received_all(id)
    }

    /// Whether a connection has ended on both sides, or was reset. What the
    /// guest sent on it can still be read, but in TIME-WAIT only for 10
    /// seconds, because smoltcp then clears the socket's buffers.
    pub fn closed(&self, id: ConnectionId) -> bool {
        matches!(
            self.sockets.get::<tcp::Socket>(id.0).state(),
            tcp::State::Closed | tcp::State::TimeWait
        )
    }

    /// Frees a connection, which the caller must not use again, once the
    /// next [`Stack::poll`] has sent what it queued.
    pub fn forget(&mut self, id: ConnectionId) {
        self.forgotten.push((id.0, None));
    }

    /// Whether the stack took a connection for `flow`, and the guest has
    /// neither finished opening it nor reset it. One that the guest finished
    /// opening comes from [`Stack::accept`] instead.
    pub fn is_opening(&self, flow: &Flow) -> bool {
        let Flow::Tcp {
            source,
            destination,
        } = *flow
        else {
            return false;
        };
        self.opening.iter().any(|&handle| {
            let socket = self.sockets.get::<tcp::Socket>(handle);
            socket.local_endpoint().map(SocketAddr::from) == Some(destination)
                && socket.remote_endpoint().map(SocketAddr::from) == Some(source)
        })
    }

    /// Resets and frees a connection that the stack took for `flow` but
    /// hasn't accepted yet, because the guest never finished opening it.
    pub fn abandon(&mut self, flow: Flow) {
        let Flow::Tcp {
            source,
            destination,
        } = flow
        else {
            return;
        };
        let sockets = &mut self.sockets;
        let forgotten = &mut self.forgotten;
        self.opening.retain(|&handle| {
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            let ours = socket.local_endpoint().map(SocketAddr::from) == Some(destination)
                && socket.remote_endpoint().map(SocketAddr::from) == Some(source);
            if ours {
                socket.abort();
                forgotten.push((handle, None));
            }
            !ours
        });
    }

    /// Frees the socket that takes datagrams to `port`, so the next one
    /// there is a new flow to decide.
    pub fn unbind(&mut self, port: u16) {
        if let Some(handle) = self.udp.remove(&port) {
            self.sockets.remove(handle);
            self.replies.retain(|reply| reply.from.port() != port);
        }
    }

    /// The next datagram the guest sent.
    pub fn recv_datagram(&mut self) -> Option<Datagram> {
        for (&port, &handle) in &self.udp {
            let socket = self.sockets.get_mut::<udp::Socket>(handle);
            if let Ok((payload, meta)) = socket.recv() {
                let Some(local) = meta.local_address else {
                    continue;
                };
                return Some(Datagram {
                    source: meta.endpoint.into(),
                    destination: SocketAddr::new(IpAddr::from(local), port),
                    payload: payload.to_vec(),
                });
            }
        }
        None
    }

    /// Queues `payload` for the guest as one UDP datagram from `from` to
    /// `to`, on a port the guest has sent to. It goes out at the next
    /// [`Stack::poll`], in fragments if it is larger than one frame. While
    /// `to` doesn't answer, it waits for up to [`ADDRESS_WAIT`], and makes
    /// room for others when the port is full. Returns whether it was queued.
    pub fn send_datagram(&mut self, from: SocketAddr, to: SocketAddr, payload: &[u8]) -> bool {
        let port = from.port();
        if !self.udp.contains_key(&port) {
            return false;
        }
        let sockets = match (from, to) {
            (SocketAddr::V6(from), SocketAddr::V6(to))
                if IPV6_HEADER_LEN + UDP_HEADER_LEN + payload.len() > MAX_PACKET =>
            {
                self.last_fragmented = self.last_fragmented.wrapping_add(1);
                fragmented_ipv6(from, to, payload, self.last_fragmented)
            }
            (SocketAddr::V4(_), SocketAddr::V4(_)) | (SocketAddr::V6(_), SocketAddr::V6(_)) => {
                whole(from, to, payload)
            }
            _ => None,
        };
        let Some(sockets) = sockets else {
            return false;
        };
        while !self.has_room(port, payload.len()) {
            let waiting = |reply: &Reply| reply.from.port() == port && reply.waiting.is_some();
            let Some(oldest) = self.replies.iter().position(waiting) else {
                return false;
            };
            self.replies.remove(oldest);
        }
        self.replies.push(Reply {
            from,
            to,
            len: payload.len(),
            sockets,
            waiting: None,
        });
        true
    }

    /// Whether `port` can queue another reply, of `len` bytes.
    fn has_room(&self, port: u16, len: usize) -> bool {
        let queued = || {
            self.replies
                .iter()
                .filter(|reply| reply.from.port() == port)
        };
        let bytes: usize = queued().map(|reply| reply.len).sum();
        queued().count() < UDP_DATAGRAMS && bytes + len <= UDP_BUFFER
    }

    /// What `frame` is to the stack. Only a frame the stack can decide on
    /// reaches smoltcp: a flow sent to the stack, or a frame that opens
    /// none. It parses each header, and checks each checksum, as smoltcp
    /// does, so a frame smoltcp would refuse opens no flow. It reads past
    /// one hop-by-hop header, and drops what smoltcp drops for its
    /// addresses. A frame that hides its transport, such as behind any
    /// other IPv6 extension header or in a fragment, or a flow sent to every
    /// station, is dropped, because smoltcp would take it without asking. So
    /// is a flow to an address that isn't unicast.
    fn classify(&self, frame: &[u8]) -> Seen {
        let Ok(ethernet) = EthernetFrame::new_checked(frame) else {
            return Seen::Drop;
        };
        let to = ethernet.dst_addr();
        let ours = to == EthernetAddress(self.config.mac);
        if !ours && !to.is_broadcast() && !to.is_multicast() {
            return Seen::Drop;
        }
        let checksums = self.link.capabilities().checksum;
        let (source, destination, protocol, payload): (IpAddr, IpAddr, IpProtocol, &[u8]) =
            match ethernet.ethertype() {
                EthernetProtocol::Arp => return Seen::Other,
                EthernetProtocol::Ipv4 => {
                    let Ok(ip) = Ipv4Packet::new_checked(ethernet.payload()) else {
                        return Seen::Drop;
                    };
                    let Ok(repr) = Ipv4Repr::parse(&ip, &checksums) else {
                        return Seen::Drop;
                    };
                    if ip.more_frags() || ip.frag_offset() != 0 {
                        return Seen::Drop;
                    }
                    (
                        IpAddr::V4(repr.src_addr),
                        IpAddr::V4(repr.dst_addr),
                        repr.next_header,
                        ip.payload(),
                    )
                }
                EthernetProtocol::Ipv6 => {
                    let Ok(ip) = Ipv6Packet::new_checked(ethernet.payload()) else {
                        return Seen::Drop;
                    };
                    let Ok(repr) = Ipv6Repr::parse(&ip) else {
                        return Seen::Drop;
                    };
                    let (protocol, payload) = match repr.next_header {
                        IpProtocol::HopByHop => match behind_hop_by_hop(ip.payload()) {
                            Some(behind) => behind,
                            None => return Seen::Drop,
                        },
                        protocol => (protocol, ip.payload()),
                    };
                    (
                        IpAddr::V6(repr.src_addr),
                        IpAddr::V6(repr.dst_addr),
                        protocol,
                        payload,
                    )
                }
                _ => return Seen::Drop,
            };
        // smoltcp drops a packet from an address that isn't unicast, except
        // an IPv4 packet from no address. It drops a TCP segment from or to
        // no address.
        if !self.unicast(source) && source != IpAddr::V4(Ipv4Addr::UNSPECIFIED) {
            return Seen::Drop;
        }
        match protocol {
            // Neighbor discovery, and the stack's own ICMP.
            IpProtocol::Icmp | IpProtocol::Icmpv6 => Seen::Other,
            // smoltcp would take a flow sent to every station, and answer a
            // segment to an address for many stations from that address,
            // which RFC 1122 (4.2.3.10) says not to do. A datagram to such an
            // address is for the guest's link, where the stack is the only
            // other station, and it forwards nothing onto any other.
            IpProtocol::Tcp | IpProtocol::Udp if !ours || !self.unicast(destination) => Seen::Drop,
            IpProtocol::Tcp if !source.is_unspecified() => {
                let tcp = TcpPacket::new_checked(payload).and_then(|tcp| {
                    TcpRepr::parse(&tcp, &source.into(), &destination.into(), &checksums)
                });
                match tcp {
                    Ok(tcp) if tcp.control == TcpControl::Syn && tcp.ack_number.is_none() => {
                        Seen::Flow(Flow::Tcp {
                            source: SocketAddr::new(source, tcp.src_port),
                            destination: SocketAddr::new(destination, tcp.dst_port),
                        })
                    }
                    // smoltcp gives a segment of no connection a reset.
                    Ok(_) => Seen::Other,
                    Err(_) => Seen::Drop,
                }
            }
            IpProtocol::Udp => {
                let udp = UdpPacket::new_checked(payload).and_then(|udp| {
                    UdpRepr::parse(&udp, &source.into(), &destination.into(), &checksums)
                });
                match udp {
                    Ok(udp) => Seen::Flow(Flow::Udp {
                        source: SocketAddr::new(source, udp.src_port),
                        destination: SocketAddr::new(destination, udp.dst_port),
                    }),
                    Err(_) => Seen::Drop,
                }
            }
            _ => Seen::Drop,
        }
    }

    /// Whether smoltcp calls `address` unicast: not one for many stations,
    /// such as the broadcast address of the stack's IPv4 subnet, and not
    /// unspecified.
    fn unicast(&self, address: IpAddr) -> bool {
        match address {
            IpAddr::V4(address) => {
                let subnet = self.iface.ip_addrs().iter().any(
                    |cidr| matches!(cidr, IpCidr::Ipv4(cidr) if cidr.broadcast() == Some(address)),
                );
                !(address.is_broadcast()
                    || address.is_multicast()
                    || address.is_unspecified()
                    || subnet)
            }
            IpAddr::V6(address) => !(address.is_multicast() || address.is_unspecified()),
        }
    }

    /// Whether the stack holds all it may of what a new `flow` would need.
    fn full(&self, flow: &Flow) -> bool {
        match flow {
            Flow::Tcp { .. } => {
                let taken = self.sockets() - self.udp.len();
                self.opening.len() + self.held.len() >= HALF_OPEN
                    || taken + self.held.len() >= CONNECTIONS
            }
            Flow::Udp { destination, .. } => {
                self.udp.len() >= UDP_PORTS && !self.udp.contains_key(&destination.port())
            }
        }
    }

    /// Opens a socket that takes the next SYN to `destination`. The stack
    /// polls before it returns, so the SYN is the one it was opened for.
    fn listen(&mut self, destination: SocketAddr) {
        let buffer = || tcp::SocketBuffer::new(vec![0; TCP_BUFFER]);
        let mut socket = tcp::Socket::new(buffer(), buffer());
        // Nagle's algorithm would hold a small write until the guest
        // acknowledges the last one, which it can delay.
        socket.set_nagle_enabled(false);
        if socket.listen(destination).is_ok() {
            self.opening.push(self.sockets.add(socket));
        }
    }

    /// Makes sure a socket takes datagrams to `port` on any address.
    fn bind(&mut self, port: u16) {
        if port == 0 || self.udp.contains_key(&port) {
            return;
        }
        // Each reply has a socket of its own.
        let mut socket = udp::Socket::new(udp_buffer(UDP_DATAGRAMS, UDP_BUFFER), udp_buffer(0, 0));
        if socket.bind(port).is_ok() {
            self.udp.insert(port, self.sockets.add(socket));
        }
    }
}

/// The stack's addresses, each with its subnet.
fn subnets(config: &Config) -> [IpCidr; 2] {
    let ((v4, v4_prefix), (v6, v6_prefix)) = (config.ipv4, config.ipv6);
    [
        IpCidr::new(v4.into(), v4_prefix),
        IpCidr::new(v6.into(), v6_prefix),
    ]
}

/// A smoltcp interface that is the stack's place on the guest's link.
fn interface(config: &Config, link: &mut Link) -> Interface {
    let mac = EthernetAddress(config.mac);
    let mut iface_config = IfaceConfig::new(HardwareAddress::Ethernet(mac));
    iface_config.random_seed = config.seed;
    let mut iface = Interface::new(iface_config, link, SmolInstant::from_millis(0));
    // Two addresses fit smoltcp's default IFACE_MAX_ADDR_COUNT.
    iface.update_ip_addrs(|addrs| addrs.extend(subnets(config)));
    // Take every destination as the stack's own, so a connection to any
    // address ends here.
    iface.set_any_ip(true);
    iface
}

/// The address whose MAC address `frame` asks for, with an ARP request or a
/// neighbor solicitation. `None` if it asks for none.
fn asks_for(frame: &[u8]) -> Option<IpAddress> {
    let ethernet = EthernetFrame::new_checked(frame).ok()?;
    match ethernet.ethertype() {
        EthernetProtocol::Arp => {
            let arp = ArpPacket::new_checked(ethernet.payload()).ok()?;
            match ArpRepr::parse(&arp).ok()? {
                ArpRepr::EthernetIpv4 {
                    operation: ArpOperation::Request,
                    target_protocol_addr,
                    ..
                } => Some(target_protocol_addr.into()),
                _ => None,
            }
        }
        EthernetProtocol::Ipv6 => {
            let ip = Ipv6Packet::new_checked(ethernet.payload()).ok()?;
            if ip.next_header() != IpProtocol::Icmpv6 {
                return None;
            }
            let icmp = Icmpv6Packet::new_checked(ip.payload()).ok()?;
            (icmp.msg_type() == Icmpv6Message::NeighborSolicit).then(|| icmp.target_addr().into())
        }
        _ => None,
    }
}

/// A UDP datagram for the guest.
struct Reply {
    from: SocketAddr,
    to: SocketAddr,
    /// The bytes of its payload.
    len: usize,
    /// The one socket that sends it, apart from the stack's others, so that
    /// smoltcp can send all of it before it sends another, and holds up no
    /// other while it waits for the guest's address.
    sockets: SocketSet<'static>,
    /// The first poll that didn't send it, because it waits for the guest's
    /// address.
    waiting: Option<Instant>,
}

/// A buffer for up to `datagrams` UDP datagrams, of `bytes` in all.
fn udp_buffer(datagrams: usize, bytes: usize) -> udp::PacketBuffer<'static> {
    udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; datagrams], vec![0; bytes])
}

/// The socket of a [`Reply`] that sends `payload` as one packet, which
/// smoltcp fragments over IPv4. `None` if it is more than a datagram holds,
/// or to no port or address.
fn whole(from: SocketAddr, to: SocketAddr, payload: &[u8]) -> Option<SocketSet<'static>> {
    u16::try_from(IPV4_HEADER_LEN + UDP_HEADER_LEN + payload.len()).ok()?;
    let mut socket = udp::Socket::new(udp_buffer(0, 0), udp_buffer(1, payload.len()));
    socket.bind(from.port()).ok()?;
    let metadata = udp::UdpMetadata {
        local_address: Some(from.ip().into()),
        ..to.into()
    };
    socket.send_slice(payload, metadata).ok()?;
    let mut sockets = SocketSet::new(Vec::new());
    sockets.add(socket);
    Some(sockets)
}

/// The socket of a [`Reply`] that sends `payload` over IPv6, in fragments
/// with `ident`, made here because smoltcp can't. `None` if it is more than
/// a datagram holds, or to no port or address, as smoltcp refuses to send.
fn fragmented_ipv6(
    from: SocketAddrV6,
    to: SocketAddrV6,
    payload: &[u8],
    ident: u32,
) -> Option<SocketSet<'static>> {
    if to.port() == 0 || to.ip().is_unspecified() {
        return None;
    }
    let mut datagram = vec![0; UDP_HEADER_LEN + payload.len()];
    u16::try_from(datagram.len()).ok()?;
    let udp = UdpRepr {
        src_port: from.port(),
        dst_port: to.port(),
    };
    udp.emit(
        &mut UdpPacket::new_unchecked(&mut datagram[..]),
        &(*from.ip()).into(),
        &(*to.ip()).into(),
        payload.len(),
        |bytes| bytes.copy_from_slice(payload),
        &ChecksumCapabilities::default(),
    );
    let fragments = datagram.chunks(IPV6_FRAGMENT);
    let headers = IPV6_HEADER_LEN + IPV6_FRAGMENT_HEADER_LEN;
    let last = fragments.len() - 1;
    let buffer = |packets, bytes| {
        raw::PacketBuffer::new(vec![raw::PacketMetadata::EMPTY; packets], vec![0; bytes])
    };
    let mut socket = raw::Socket::new(
        Some(IpVersion::Ipv6),
        Some(IpProtocol::Ipv6Frag),
        buffer(0, 0),
        buffer(fragments.len(), fragments.len() * headers + datagram.len()),
    );
    for (at, fragment) in fragments.enumerate() {
        let packet = socket.send(headers + fragment.len()).ok()?;
        let ip = Ipv6Repr {
            src_addr: *from.ip(),
            dst_addr: *to.ip(),
            next_header: IpProtocol::Ipv6Frag,
            payload_len: IPV6_FRAGMENT_HEADER_LEN + fragment.len(),
            hop_limit: 64,
        };
        ip.emit(&mut Ipv6Packet::new_unchecked(&mut *packet));
        let header = &mut packet[IPV6_HEADER_LEN..headers];
        // The next header, and a reserved byte.
        header[..2].copy_from_slice(&[IpProtocol::Udp.into(), 0]);
        let place = Ipv6FragmentRepr {
            frag_offset: u16::try_from(at * IPV6_FRAGMENT / 8).ok()?,
            more_frags: at < last,
            ident,
        };
        place.emit(&mut Ipv6FragmentHeader::new_unchecked(&mut header[2..]));
        packet[headers..].copy_from_slice(fragment);
    }
    let mut sockets = SocketSet::new(Vec::new());
    sockets.add(socket);
    Some(sockets)
}

/// The protocol behind the hop-by-hop header that starts `payload`, and its
/// bytes, as smoltcp reads them. `None` if smoltcp would discard the packet,
/// because the header is malformed, or holds an option it must not skip.
fn behind_hop_by_hop(payload: &[u8]) -> Option<(IpProtocol, &[u8])> {
    let header = Ipv6ExtHeader::new_checked(payload).ok()?;
    let repr = Ipv6ExtHeaderRepr::parse(&header).ok()?;
    let options = Ipv6HopByHopHeader::new_checked(repr.data).ok()?;
    let options = Ipv6HopByHopRepr::parse(&options).ok()?;
    let discarded = options.options.iter().any(|option| {
        matches!(option, Ipv6OptionRepr::Unknown { type_, .. }
            if Ipv6OptionFailureType::from(*type_) != Ipv6OptionFailureType::Skip)
    });
    if discarded {
        return None;
    }
    let rest = payload.get(repr.header_len() + repr.data.len()..)?;
    Some((repr.next_header, rest))
}

/// What a frame from the guest is to the stack.
enum Seen {
    /// It opens a flow, for the caller to take or refuse.
    Flow(Flow),
    /// It opens none, and goes to smoltcp.
    Other,
    /// It goes nowhere.
    Drop,
}

/// The stack's side of the link: frames from the guest, and frames for it.
#[derive(Default)]
struct Link {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
    /// When the stack last asked for each address, for as long as it doesn't
    /// ask again. Empty only once smoltcp may ask for any.
    asked: BTreeMap<IpAddress, SmolInstant>,
    /// Whether a socket had a packet that smoltcp made no frame of. Either
    /// it asked for some address too lately to ask for this one, or this one
    /// is off the stack's subnets.
    waits: bool,
    /// The connection whose SYN the caller refused, until smoltcp makes a
    /// frame to answer it: a reset, or a request for the guest's address.
    refused: Option<Flow>,
}

impl Link {
    /// Asks for the address of `to`, which a packet from `from` waits for,
    /// unless the stack just did. smoltcp asks for one address a second,
    /// whichever it is, so one that never answers could take each turn. A
    /// new interface has asked for none yet.
    fn ask(&mut self, config: &Config, at: SmolInstant, from: SocketAddr, to: SocketAddr) {
        let address = to.ip().into();
        let near = subnets(config)
            .iter()
            .any(|net| net.contains_addr(&address));
        if !near || self.asked.contains_key(&address) || self.asked.len() >= ASKS {
            return;
        }
        if let Some(mut sockets) = whole(from, to, &[]) {
            interface(config, self).poll_egress(at, self, &mut sockets);
        }
    }
}

struct RxToken(Vec<u8>);

/// Room for one frame to the guest.
struct TxToken<'a> {
    link: &'a mut Link,
    at: SmolInstant,
    /// Whether it is for a socket's packet, which waits if no frame comes,
    /// and not for the answer to a frame.
    waits: bool,
}

impl phy::RxToken for RxToken {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl phy::TxToken for TxToken<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(mut self, len: usize, f: F) -> R {
        if !std::mem::take(&mut self.waits) {
            self.link.refused = None;
        }
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        // smoltcp doesn't know what [`Link::ask`] asked for, so this drops a
        // request that repeats one. smoltcp still counts it as sent, and so
        // does the time here.
        let again = asks_for(&frame)
            .is_some_and(|address| self.link.asked.insert(address, self.at).is_some());
        if !again {
            self.link.tx.push_back(frame);
        }
        result
    }
}

impl Drop for TxToken<'_> {
    fn drop(&mut self) {
        self.link.waits |= self.waits;
    }
}

impl Device for Link {
    type RxToken<'a> = RxToken;
    type TxToken<'a> = TxToken<'a>;

    fn receive(&mut self, at: SmolInstant) -> Option<(RxToken, TxToken<'_>)> {
        let frame = self.rx.pop_front()?;
        let answer = TxToken {
            link: self,
            at,
            waits: false,
        };
        Some((RxToken(frame), answer))
    }

    fn transmit(&mut self, at: SmolInstant) -> Option<TxToken<'_>> {
        Some(TxToken {
            link: self,
            at,
            waits: true,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = MAX_FRAME;
        caps
    }
}
