//! A second `smoltcp` interface plays the guest. It sends Ethernet frames over
//! an in-memory link to the stack under test, which must end its connections
//! and take its datagrams to any address and port, unless the caller refuses
//! them.

use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use netstack::{Config, Connection, Flow, Stack, Verdict};
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, ChecksumCapabilities, Device, DeviceCapabilities, Medium};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, EthernetRepr, HardwareAddress, Icmpv4Packet,
    Icmpv4Repr, Icmpv6Packet, Icmpv6Repr, IpAddress, IpCidr, IpProtocol, Ipv4Packet, Ipv4Repr,
    Ipv6Packet, Ipv6Repr, TcpPacket, TcpSeqNumber, UdpPacket,
};

const GUEST_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x15];
const STACK_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x02];
const GUEST_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const STACK_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const GUEST_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 0x15);
const STACK_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 0x2);

/// One side of the link: frames the guest receives, and frames it sent.
#[derive(Default)]
struct Link {
    to_guest: VecDeque<Vec<u8>>,
    from_guest: VecDeque<Vec<u8>>,
}

struct RxToken(Vec<u8>);
struct TxToken<'a>(&'a mut VecDeque<Vec<u8>>);

impl phy::RxToken for RxToken {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl phy::TxToken for TxToken<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        self.0.push_back(frame);
        result
    }
}

impl Device for Link {
    type RxToken<'a> = RxToken;
    type TxToken<'a> = TxToken<'a>;

    fn receive(&mut self, _: SmolInstant) -> Option<(RxToken, TxToken<'_>)> {
        let frame = self.to_guest.pop_front()?;
        Some((RxToken(frame), TxToken(&mut self.from_guest)))
    }

    fn transmit(&mut self, _: SmolInstant) -> Option<TxToken<'_>> {
        Some(TxToken(&mut self.from_guest))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps
    }
}

struct Guest {
    iface: Interface,
    sockets: SocketSet<'static>,
    link: Link,
}

impl Guest {
    fn new() -> Guest {
        let mut link = Link::default();
        let config = IfaceConfig::new(HardwareAddress::Ethernet(EthernetAddress(GUEST_MAC)));
        let mut iface = Interface::new(config, &mut link, SmolInstant::from_millis(0));
        iface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::new(IpAddress::Ipv4(GUEST_V4), 24))
                .unwrap();
            addrs
                .push(IpCidr::new(IpAddress::Ipv6(GUEST_V6), 64))
                .unwrap();
        });
        iface.routes_mut().add_default_ipv4_route(STACK_V4).unwrap();
        iface.routes_mut().add_default_ipv6_route(STACK_V6).unwrap();
        Guest {
            iface,
            sockets: SocketSet::new(Vec::new()),
            link,
        }
    }

    fn connect(&mut self, to: SocketAddr, from_port: u16) -> SocketHandle {
        let buffer = || tcp::SocketBuffer::new(vec![0; 4096]);
        let mut socket = tcp::Socket::new(buffer(), buffer());
        socket.connect(self.iface.context(), to, from_port).unwrap();
        self.sockets.add(socket)
    }

    fn udp(&mut self, port: u16) -> SocketHandle {
        let buffer = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 4096]);
        let mut socket = udp::Socket::new(buffer(), buffer());
        socket.bind(port).unwrap();
        self.sockets.add(socket)
    }
}

fn stack() -> Stack {
    Stack::new(Config {
        mac: STACK_MAC,
        ipv4: (STACK_V4, 24),
        ipv6: (STACK_V6, 64),
        seed: 7,
    })
}

/// Takes every flow.
fn allow(_: &Flow) -> bool {
    true
}

/// Moves frames both ways until the link is quiet, with every flow taken.
fn exchange(guest: &mut Guest, stack: &mut Stack, start: Instant) {
    exchange_deciding(guest, stack, start, allow);
}

/// Whether `frame` is an ICMP or ICMPv6 destination unreachable message.
fn unreachable(frame: &[u8]) -> bool {
    match frame[12..14] {
        [0x08, 0x00] => {
            let header = usize::from(frame[14] & 0xf) * 4;
            frame[14 + 9] == 1 && frame[14 + header] == 3
        }
        [0x86, 0xdd] => frame[14 + 6] == 58 && frame[14 + 40] == 1,
        _ => false,
    }
}

/// Moves frames both ways until the link is quiet, and returns the frames
/// the stack sent. `decide` takes or refuses each new flow.
fn exchange_deciding(
    guest: &mut Guest,
    stack: &mut Stack,
    start: Instant,
    decide: impl FnMut(&Flow) -> bool,
) -> Vec<Vec<u8>> {
    exchange_rewriting(guest, stack, start, decide, |frame| frame)
}

/// Moves frames both ways until the link is quiet, as [`exchange_deciding`]
/// does, with each frame the guest sends turned into what `rewrite` makes
/// of it.
fn exchange_rewriting(
    guest: &mut Guest,
    stack: &mut Stack,
    start: Instant,
    decide: impl FnMut(&Flow) -> bool,
    rewrite: impl Fn(Vec<u8>) -> Vec<u8>,
) -> Vec<Vec<u8>> {
    exchange_by(guest, stack, start, Instant::now, decide, rewrite)
}

/// Moves frames both ways until the link is quiet, as [`exchange_rewriting`]
/// does, at the times `clock` gives.
fn exchange_by(
    guest: &mut Guest,
    stack: &mut Stack,
    start: Instant,
    clock: impl Fn() -> Instant,
    mut decide: impl FnMut(&Flow) -> bool,
    rewrite: impl Fn(Vec<u8>) -> Vec<u8>,
) -> Vec<Vec<u8>> {
    let mut sent = Vec::new();
    for _ in 0..64 {
        let now = clock();
        let millis = i64::try_from(now.duration_since(start).as_millis()).unwrap();
        guest.iface.poll(
            SmolInstant::from_millis(millis),
            &mut guest.link,
            &mut guest.sockets,
        );
        let mut moved = false;
        while let Some(frame) = guest.link.from_guest.pop_front() {
            stack.receive(&rewrite(frame), now, &mut decide);
            moved = true;
        }
        stack.poll(now);
        while let Some(frame) = stack.transmit() {
            sent.push(frame.clone());
            guest.link.to_guest.push_back(frame);
            moved = true;
        }
        if !moved {
            return sent;
        }
    }
    panic!("the link never went quiet");
}

/// Connects to `to`, sends `bytes`, and returns what the stack accepted and read.
fn connect_and_send(to: SocketAddr, bytes: &[u8]) -> (SocketAddr, SocketAddr, Vec<u8>) {
    let start = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    let handle = guest.connect(to, 49152);
    exchange(&mut guest, &mut stack, start);
    assert_eq!(
        guest.sockets.get::<tcp::Socket>(handle).state(),
        tcp::State::Established
    );
    guest
        .sockets
        .get_mut::<tcp::Socket>(handle)
        .send_slice(bytes)
        .unwrap();
    exchange(&mut guest, &mut stack, start);

    let connection = stack.accept().expect("the stack accepted the connection");
    assert!(stack.accept().is_none(), "one connection, accepted once");
    let mut read = vec![0; 1024];
    let n = stack.recv(connection.id, &mut read);
    read.truncate(n);
    (connection.source, connection.destination, read)
}

#[test]
fn accepts_a_tcp_connection_to_any_ipv4_address() {
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    let (source, destination, read) = connect_and_send(to, b"hello over v4");
    assert_eq!(destination, to);
    assert_eq!(source, SocketAddr::new(IpAddr::V4(GUEST_V4), 49152));
    assert_eq!(read, b"hello over v4");
}

#[test]
fn accepts_a_tcp_connection_to_any_ipv6_address() {
    let to = SocketAddr::new(IpAddr::V6("2001:db8::1".parse().unwrap()), 80);
    let (source, destination, read) = connect_and_send(to, b"hello over v6");
    assert_eq!(destination, to);
    assert_eq!(source, SocketAddr::new(IpAddr::V6(GUEST_V6), 49152));
    assert_eq!(read, b"hello over v6");
}

#[test]
fn accepts_two_connections_to_one_destination() {
    let start = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    let first = guest.connect(to, 49152);
    let second = guest.connect(to, 49153);
    exchange(&mut guest, &mut stack, start);
    for handle in [first, second] {
        assert_eq!(
            guest.sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::Established
        );
    }
    let mut ports = [
        stack.accept().unwrap().source.port(),
        stack.accept().unwrap().source.port(),
    ];
    ports.sort_unstable();
    assert_eq!(ports, [49152, 49153]);
}

#[test]
fn the_stack_can_answer_a_connection() {
    let start = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    let handle = guest.connect(to, 49152);
    exchange(&mut guest, &mut stack, start);
    let connection = stack.accept().unwrap();
    assert_eq!(stack.send(connection.id, b"reply"), 5);
    exchange(&mut guest, &mut stack, start);
    let mut read = [0; 16];
    let n = guest
        .sockets
        .get_mut::<tcp::Socket>(handle)
        .recv_slice(&mut read)
        .unwrap();
    assert_eq!(&read[..n], b"reply");
}

#[test]
fn takes_a_udp_datagram_to_any_address() {
    let start = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    let handle = guest.udp(40000);
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9)), 53);
    guest
        .sockets
        .get_mut::<udp::Socket>(handle)
        .send_slice(b"query", to)
        .unwrap();
    exchange(&mut guest, &mut stack, start);

    let datagram = stack.recv_datagram().expect("the stack took the datagram");
    assert_eq!(datagram.destination, to);
    assert_eq!(
        datagram.source,
        SocketAddr::new(IpAddr::V4(GUEST_V4), 40000)
    );
    assert_eq!(datagram.payload, b"query");
    assert!(stack.recv_datagram().is_none());
}

/// The guest's SYN to `to`, as the frame it puts on the link once ARP has
/// resolved the stack's address.
fn syn_frame(to: SocketAddr) -> Vec<u8> {
    let now = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    guest.connect(to, 49152);
    guest.iface.poll(
        SmolInstant::from_millis(0),
        &mut guest.link,
        &mut guest.sockets,
    );
    let arp = guest
        .link
        .from_guest
        .pop_front()
        .expect("the guest asks for the gateway");
    stack.receive(&arp, now, allow);
    stack.poll(now);
    guest
        .link
        .to_guest
        .push_back(stack.transmit().expect("the stack answers ARP"));
    guest.iface.poll(
        SmolInstant::from_millis(1),
        &mut guest.link,
        &mut guest.sockets,
    );
    guest
        .link
        .from_guest
        .pop_front()
        .expect("the guest sends its SYN")
}

#[test]
fn answers_only_on_its_own_link() {
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    let syn = syn_frame(to);
    assert_eq!(&syn[..6], &STACK_MAC, "the SYN is addressed to the stack");

    // Addressed to the stack, the SYN gets an answer.
    let now = Instant::now();
    let mut ours = stack();
    ours.receive(&syn, now, allow);
    ours.poll(now);
    assert!(ours.transmit().is_some());

    // Addressed to another station on the link, it gets nothing.
    let mut elsewhere = syn.clone();
    elsewhere[..6].copy_from_slice(&[0x02, 0, 0, 0, 0, 0x99]);
    let mut theirs = stack();
    theirs.receive(&elsewhere, now, allow);
    theirs.poll(now);
    assert!(theirs.transmit().is_none());
    assert!(theirs.accept().is_none());
}

/// Connects to `to` with every flow refused, and returns the flows the
/// stack asked about, and the guest's socket's state.
fn connect_refused(to: SocketAddr) -> (Vec<String>, tcp::State) {
    let start = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    let handle = guest.connect(to, 49152);
    let mut asked = Vec::new();
    exchange_deciding(&mut guest, &mut stack, start, |flow| {
        asked.push(format!("{flow:?}"));
        false
    });
    assert!(
        stack.accept().is_none(),
        "a refused connection isn't accepted"
    );
    (asked, guest.sockets.get::<tcp::Socket>(handle).state())
}

#[test]
fn a_refused_tcp_connection_to_ipv4_is_reset() {
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    let (asked, state) = connect_refused(to);
    assert_eq!(
        asked,
        [format!(
            "Tcp {{ source: {}:49152, destination: {to} }}",
            GUEST_V4
        )]
    );
    // smoltcp closes a connecting socket that gets a reset.
    assert_eq!(state, tcp::State::Closed);
}

#[test]
fn a_refused_tcp_connection_to_ipv6_is_reset() {
    let to = SocketAddr::new(IpAddr::V6("2001:db8::1".parse().unwrap()), 80);
    let (asked, state) = connect_refused(to);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].starts_with("Tcp "), "{asked:?}");
    assert_eq!(state, tcp::State::Closed);
}

#[test]
fn a_refused_udp_datagram_is_dropped_without_an_answer() {
    for to in [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9)), 53),
        SocketAddr::new(IpAddr::V6("2001:db8::9".parse().unwrap()), 443),
    ] {
        let start = Instant::now();
        let mut guest = Guest::new();
        let mut stack = stack();
        let handle = guest.udp(40000);
        // Resolves the stack's address first, so that every frame it sends
        // after that would be an answer to the datagram.
        exchange(&mut guest, &mut stack, start);
        guest
            .sockets
            .get_mut::<udp::Socket>(handle)
            .send_slice(b"query", to)
            .unwrap();
        let mut asked = Vec::new();
        let sent = exchange_deciding(&mut guest, &mut stack, start, |flow| {
            asked.push(format!("{flow:?}"));
            false
        });
        assert!(
            !sent.iter().any(|frame| unreachable(frame)),
            "the stack answered a refused datagram"
        );
        assert!(stack.recv_datagram().is_none());
        assert!(
            asked.iter().any(|flow| flow.starts_with("Udp ")),
            "{asked:?}"
        );
        assert!(guest.sockets.get_mut::<udp::Socket>(handle).recv().is_err());
    }
}

/// The flags of the TCP segment in a frame the stack sent, as `(syn, ack,
/// rst)`, or `None` if it isn't TCP.
fn tcp_flags(frame: &[u8]) -> Option<(bool, bool, bool)> {
    let segment = match (&frame[12..14], frame[20], frame[23]) {
        ([0x08, 0x00], _, 6) => &frame[14 + 20..],
        ([0x86, 0xdd], 6, _) => &frame[14 + 40..],
        _ => return None,
    };
    let tcp = TcpPacket::new_checked(segment).ok()?;
    Some((tcp.syn(), tcp.ack(), tcp.rst()))
}

/// A stack that knows the guest's MAC address, from the guest's ARP request
/// for the stack's address, as a real link starts.
fn introduced() -> Stack {
    let mut arp = vec![0xff; 6];
    arp.extend(GUEST_MAC);
    arp.extend([0x08, 0x06, 0, 1, 8, 0, 6, 4, 0, 1]);
    arp.extend(GUEST_MAC);
    arp.extend(GUEST_V4.octets());
    arp.extend([0; 6]);
    arp.extend(STACK_V4.octets());
    let mut stack = stack();
    stack.receive(&arp, Instant::now(), |flow| panic!("ARP opened {flow:?}"));
    assert!(stack.transmit().is_some(), "the stack answers ARP");
    stack
}

/// `syn` turned into the guest's reset of the connection it opens.
fn reset_of(syn: &[u8]) -> Vec<u8> {
    let mut frame = syn.to_vec();
    let mut ethernet = EthernetFrame::new_unchecked(&mut frame[..]);
    let mut ip = Ipv4Packet::new_unchecked(ethernet.payload_mut());
    let (source, destination) = (ip.src_addr(), ip.dst_addr());
    let mut tcp = TcpPacket::new_unchecked(ip.payload_mut());
    tcp.set_seq_number(tcp.seq_number() + 1);
    tcp.set_syn(false);
    tcp.set_rst(true);
    tcp.fill_checksum(&source.into(), &destination.into());
    frame
}

#[test]
fn a_refused_syn_is_reset_after_an_earlier_one_to_its_destination_was_taken() {
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    let syn = syn_frame(to);
    let now = Instant::now();
    let mut stack = introduced();
    stack.receive(&syn, now, allow);
    let answer = stack.transmit().expect("the stack answers the SYN");
    assert_eq!(tcp_flags(&answer), Some((true, true, false)));
    // The guest gives up on that connection before it opens.
    stack.receive(&reset_of(&syn), now, allow);
    while stack.transmit().is_some() {}

    let mut asked = 0;
    stack.receive(&syn, now, |_| {
        asked += 1;
        false
    });
    assert_eq!(asked, 1);
    let answer = stack.transmit().expect("the stack answers the SYN");
    assert_eq!(tcp_flags(&answer), Some((false, true, true)), "not a reset");
    assert!(stack.accept().is_none());
}

#[test]
fn a_retransmitted_syn_of_a_taken_connection_is_not_asked_about_again() {
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    let syn = syn_frame(to);
    let now = Instant::now();
    let mut stack = introduced();
    stack.receive(&syn, now, allow);
    while stack.transmit().is_some() {}
    stack.receive(&syn, now, |flow| panic!("asked again about {flow:?}"));
    // The connection it opened goes on.
    while let Some(frame) = stack.transmit() {
        assert_ne!(tcp_flags(&frame).map(|flags| flags.2), Some(true), "reset");
    }
}

#[test]
fn a_retransmitted_syn_of_a_held_connection_is_not_asked_about_again() {
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    let syn = syn_frame(to);
    let now = Instant::now();
    let mut stack = introduced();
    stack.receive_holding(&syn, now, |_| Verdict::Hold);
    stack.receive_holding(&syn, now, |flow| panic!("asked again about {flow:?}"));
    assert_eq!(stack.held(), 1);
    assert!(stack.transmit().is_none(), "answered a held SYN");
}

/// The guest's UDP datagram to `to`, as the frame it sends once the stack's
/// address is resolved.
fn datagram_frame(to: SocketAddr) -> Vec<u8> {
    let start = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    let handle = guest.udp(40000);
    guest
        .sockets
        .get_mut::<udp::Socket>(handle)
        .send_slice(b"query", to)
        .unwrap();
    // Resolves the stack's address, and refuses the datagram.
    exchange_deciding(&mut guest, &mut stack, start, |_| false);
    guest
        .sockets
        .get_mut::<udp::Socket>(handle)
        .send_slice(b"query", to)
        .unwrap();
    let millis = i64::try_from(start.elapsed().as_millis()).unwrap() + 1;
    guest.iface.poll(
        SmolInstant::from_millis(millis),
        &mut guest.link,
        &mut guest.sockets,
    );
    let frame = guest.link.from_guest.pop_front().expect("the guest sends");
    assert_eq!(&frame[..6], &STACK_MAC, "{frame:?}");
    frame
}

/// `frame`, an IPv6 packet, with an empty hop-by-hop header before its TCP
/// or UDP header. The checksum covers neither, so it still holds.
fn with_hop_by_hop(frame: &[u8]) -> Vec<u8> {
    // Padding.
    with_hop_by_hop_option(frame, 1)
}

/// `frame`, an IPv6 packet, with a hop-by-hop header that holds one option
/// of type `option`, and four bytes of data.
fn with_hop_by_hop_option(frame: &[u8], option: u8) -> Vec<u8> {
    let mut out = frame[..14 + 40].to_vec();
    let next = out[14 + 6];
    out[14 + 6] = 0;
    let length = u16::from_be_bytes([out[14 + 4], out[14 + 5]]) + 8;
    out[14 + 4..14 + 6].copy_from_slice(&length.to_be_bytes());
    out.extend([next, 0, option, 4, 0, 0, 0, 0]);
    out.extend(&frame[14 + 40..]);
    out
}

#[test]
fn a_flow_behind_an_ipv6_extension_header_is_never_taken_unasked() {
    let to = SocketAddr::new(IpAddr::V6("2001:db8::9".parse().unwrap()), 53);
    let plain = datagram_frame(to);
    // smoltcp reads past one hop-by-hop header, and no further.
    let hidden = with_hop_by_hop(&with_hop_by_hop(&plain));
    let now = Instant::now();
    let mut stack = stack();
    // An earlier datagram to the port was taken, so a socket holds it.
    stack.receive(&plain, now, allow);
    assert!(stack.recv_datagram().is_some());
    stack.receive(&hidden, now, |_| false);
    assert!(
        stack.recv_datagram().is_none(),
        "a refused datagram was taken"
    );
    assert!(!std::iter::from_fn(|| stack.transmit()).any(|frame| unreachable(&frame)));
}

/// `frame`, behind a hop-by-hop header if it is IPv6 carrying TCP or UDP.
fn behind_hop_by_hop(frame: Vec<u8>) -> Vec<u8> {
    match (&frame[12..14], frame[14 + 6]) {
        ([0x86, 0xdd], 6 | 17) => with_hop_by_hop(&frame),
        _ => frame,
    }
}

/// Opens a connection to `tcp`, and sends a datagram to `udp`, every frame
/// behind a hop-by-hop header. Returns the guest and the stack after, and
/// each flow the stack asked about, which `take` decides.
fn open_behind_hop_by_hop(
    tcp: SocketAddr,
    udp: SocketAddr,
    take: bool,
) -> (Guest, SocketHandle, Stack, Vec<Flow>) {
    let start = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    let connection = guest.connect(tcp, 49152);
    let socket = guest.udp(40000);
    guest
        .sockets
        .get_mut::<udp::Socket>(socket)
        .send_slice(b"query", udp)
        .unwrap();
    let mut asked = Vec::new();
    exchange_rewriting(
        &mut guest,
        &mut stack,
        start,
        |flow| {
            asked.push(*flow);
            take
        },
        behind_hop_by_hop,
    );
    (guest, connection, stack, asked)
}

#[test]
fn takes_a_flow_behind_a_hop_by_hop_header_when_the_caller_does() {
    let tcp_to = SocketAddr::new(IpAddr::V6("2001:db8::1".parse().unwrap()), 443);
    let udp_to = SocketAddr::new(IpAddr::V6("2001:db8::9".parse().unwrap()), 53);
    let (guest, connection, mut stack, mut asked) = open_behind_hop_by_hop(tcp_to, udp_to, true);
    asked.sort_by_key(|flow| matches!(flow, Flow::Udp { .. }));
    assert_eq!(
        asked,
        [
            Flow::Tcp {
                source: SocketAddr::new(IpAddr::V6(GUEST_V6), 49152),
                destination: tcp_to,
            },
            Flow::Udp {
                source: SocketAddr::new(IpAddr::V6(GUEST_V6), 40000),
                destination: udp_to,
            },
        ]
    );
    assert_eq!(
        guest.sockets.get::<tcp::Socket>(connection).state(),
        tcp::State::Established
    );
    let accepted = stack.accept().expect("the stack accepted the connection");
    assert_eq!(accepted.destination, tcp_to);
    let datagram = stack.recv_datagram().expect("the stack took the datagram");
    assert_eq!(datagram.destination, udp_to);
    assert_eq!(datagram.payload, b"query");
}

#[test]
fn a_flow_behind_a_hop_by_hop_header_that_the_caller_refuses_opens_no_socket() {
    let tcp_to = SocketAddr::new(IpAddr::V6("2001:db8::1".parse().unwrap()), 443);
    let udp_to = SocketAddr::new(IpAddr::V6("2001:db8::9".parse().unwrap()), 53);
    let (guest, connection, mut stack, asked) = open_behind_hop_by_hop(tcp_to, udp_to, false);
    assert!(
        asked.iter().any(|flow| matches!(flow, Flow::Tcp { .. }))
            && asked.iter().any(|flow| matches!(flow, Flow::Udp { .. })),
        "{asked:?}"
    );
    assert_eq!(stack.sockets(), 0);
    assert!(stack.accept().is_none());
    assert!(stack.recv_datagram().is_none());
    // smoltcp resets a SYN that no socket takes.
    assert_eq!(
        guest.sockets.get::<tcp::Socket>(connection).state(),
        tcp::State::Closed
    );
}

#[test]
fn a_flow_behind_an_option_smoltcp_discards_is_never_asked_about() {
    let to = SocketAddr::new(IpAddr::V6("2001:db8::9".parse().unwrap()), 53);
    // An option type smoltcp doesn't know, whose top bits say to discard
    // the packet.
    let frame = with_hop_by_hop_option(&datagram_frame(to), 0x7e);
    let mut stack = stack();
    stack.receive(&frame, Instant::now(), |flow| {
        panic!("asked about {flow:?}")
    });
    assert_eq!(stack.sockets(), 0);
}

#[test]
fn a_flow_sent_to_every_station_is_never_taken_unasked() {
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9)), 53);
    let plain = datagram_frame(to);
    let now = Instant::now();
    let mut stack = stack();
    stack.receive(&plain, now, allow);
    assert!(stack.recv_datagram().is_some());
    for station in [[0xff; 6], [0x01, 0x00, 0x5e, 0, 0, 1]] {
        let mut sent = plain.clone();
        sent[..6].copy_from_slice(&station);
        stack.receive(&sent, now, |_| false);
        assert!(stack.recv_datagram().is_none(), "{station:?}");
    }
}

#[test]
fn answers_a_udp_datagram_from_the_address_it_was_sent_to() {
    let start = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    let handle = guest.udp(40000);
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9)), 9000);
    guest
        .sockets
        .get_mut::<udp::Socket>(handle)
        .send_slice(b"ping", to)
        .unwrap();
    exchange(&mut guest, &mut stack, start);
    let datagram = stack.recv_datagram().expect("the stack took the datagram");
    assert!(stack.send_datagram(datagram.destination, datagram.source, b"pong"));
    exchange(&mut guest, &mut stack, start);
    let (payload, meta) = guest
        .sockets
        .get_mut::<udp::Socket>(handle)
        .recv()
        .expect("the guest got the answer");
    assert_eq!(payload, b"pong");
    assert_eq!(SocketAddr::from(meta.endpoint), to);
}

#[test]
fn an_abandoned_connection_is_reset_and_its_next_syn_asked_about_again() {
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    let syn = syn_frame(to);
    let now = Instant::now();
    let mut stack = introduced();
    let mut flows = Vec::new();
    stack.receive(&syn, now, |flow| {
        flows.push(*flow);
        true
    });
    let answer = stack.transmit().expect("the stack answers the SYN");
    assert_eq!(tcp_flags(&answer), Some((true, true, false)));
    // The guest never sends its ACK.
    stack.abandon(flows[0]);
    stack.poll(now);
    let reset = stack.transmit().expect("the stack resets the connection");
    assert_eq!(tcp_flags(&reset).map(|flags| flags.2), Some(true));
    let mut asked = 0;
    stack.receive(&syn, now, |_| {
        asked += 1;
        false
    });
    assert_eq!(asked, 1, "the SYN still belongs to the abandoned socket");
}

#[test]
fn an_unbound_port_takes_no_answer() {
    let start = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    let handle = guest.udp(40000);
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9)), 9000);
    guest
        .sockets
        .get_mut::<udp::Socket>(handle)
        .send_slice(b"ping", to)
        .unwrap();
    exchange(&mut guest, &mut stack, start);
    let datagram = stack.recv_datagram().unwrap();
    stack.unbind(9000);
    stack.poll(Instant::now());
    assert!(!stack.send_datagram(datagram.destination, datagram.source, b"pong"));
}

#[test]
fn a_connection_aborted_and_forgotten_still_sends_its_reset() {
    let start = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    guest.connect(to, 49152);
    exchange(&mut guest, &mut stack, start);
    let connection = stack.accept().unwrap();
    // As a pipe does when its destination resets, with nothing more from
    // the guest.
    stack.abort(connection.id);
    stack.forget(connection.id);
    stack.poll(Instant::now());
    let mut resets = 0;
    while let Some(frame) = stack.transmit() {
        resets += usize::from(tcp_flags(&frame).is_some_and(|flags| flags.2));
    }
    assert_eq!(resets, 1);
}

/// The guest's answer to the stack's ARP request for the guest's address.
fn arp_reply() -> Vec<u8> {
    let mut frame = STACK_MAC.to_vec();
    frame.extend(GUEST_MAC);
    frame.extend([0x08, 0x06, 0, 1, 8, 0, 6, 4, 0, 2]);
    frame.extend(GUEST_MAC);
    frame.extend(GUEST_V4.octets());
    frame.extend(STACK_MAC);
    frame.extend(STACK_V4.octets());
    frame
}

#[test]
fn a_forgotten_connection_sends_its_reset_once_the_guest_s_address_is_known_again() {
    let start = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    guest.connect(to, 49152);
    exchange(&mut guest, &mut stack, start);
    let connection = stack.accept().unwrap();
    // Long enough after the guest's last packet that the stack has forgotten
    // the guest's MAC address, however long the handshake took.
    let later = Instant::now() + Duration::from_secs(61);
    stack.abort(connection.id);
    stack.forget(connection.id);
    stack.poll(later);
    let asked = stack.transmit().expect("the stack asks for the guest");
    assert_eq!(&asked[12..14], &[0x08, 0x06], "an ARP request");
    while stack.transmit().is_some() {}
    stack.receive(&arp_reply(), later, |flow| panic!("ARP opened {flow:?}"));
    stack.poll(later);
    let mut resets = 0;
    while let Some(frame) = stack.transmit() {
        resets += usize::from(tcp_flags(&frame).is_some_and(|flags| flags.2));
    }
    assert_eq!(resets, 1);
}

#[test]
fn every_socket_is_freed_after_connections_end_by_fin_and_by_reset() {
    let start = Instant::now();
    let mut guest = Guest::new();
    let mut stack = stack();
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    for round in 0..100u16 {
        let handle = guest.connect(to, 40000 + round);
        exchange(&mut guest, &mut stack, start);
        let connection = stack.accept().expect("the stack accepted the connection");
        let socket = guest.sockets.get_mut::<tcp::Socket>(handle);
        if round % 2 == 0 {
            socket.close();
            exchange(&mut guest, &mut stack, start);
            assert!(stack.received_all(connection.id));
            stack.close(connection.id);
        } else {
            socket.abort();
        }
        exchange(&mut guest, &mut stack, start);
        assert!(stack.ended(connection.id), "round {round}");
        stack.forget(connection.id);
        exchange(&mut guest, &mut stack, start);
        guest.sockets.remove(handle);
    }
    assert_eq!(stack.sockets(), 0);
}

/// `frame`, a TCP or UDP frame, with its segment or datagram changed by
/// `edit`, and its checksum filled, or spoiled if `bad`.
fn edited(frame: &[u8], bad: bool, edit: impl FnOnce(&mut [u8])) -> Vec<u8> {
    let ethernet = EthernetFrame::new_checked(frame).unwrap();
    let (from, to, protocol, start, end): (IpAddress, IpAddress, IpProtocol, usize, usize) =
        match ethernet.ethertype() {
            EthernetProtocol::Ipv4 => {
                let ip = Ipv4Packet::new_checked(ethernet.payload()).unwrap();
                let header = usize::from(ip.header_len());
                let total = usize::from(ip.total_len());
                (
                    ip.src_addr().into(),
                    ip.dst_addr().into(),
                    ip.next_header(),
                    header,
                    total,
                )
            }
            EthernetProtocol::Ipv6 => {
                let ip = Ipv6Packet::new_checked(ethernet.payload()).unwrap();
                let total = 40 + usize::from(ip.payload_len());
                (
                    ip.src_addr().into(),
                    ip.dst_addr().into(),
                    ip.next_header(),
                    40,
                    total,
                )
            }
            other => panic!("not IP: {other}"),
        };
    let mut frame = frame.to_vec();
    let transport = &mut frame[14 + start..14 + end];
    edit(transport);
    match protocol {
        IpProtocol::Udp => {
            let mut udp = UdpPacket::new_unchecked(transport);
            udp.fill_checksum(&from, &to);
            let spoiled = udp.checksum() ^ 0xff;
            if bad {
                udp.set_checksum(spoiled);
            }
        }
        IpProtocol::Tcp => {
            let mut tcp = TcpPacket::new_unchecked(transport);
            tcp.fill_checksum(&from, &to);
            let spoiled = tcp.checksum() ^ 0xff;
            if bad {
                tcp.set_checksum(spoiled);
            }
        }
        other => panic!("not TCP or UDP: {other}"),
    }
    frame
}

/// `frame`, a TCP or UDP frame, from another `source` port and to another
/// `destination` port.
fn with_ports(frame: &[u8], source: u16, destination: u16) -> Vec<u8> {
    edited(frame, false, |transport| {
        transport[..2].copy_from_slice(&source.to_be_bytes());
        transport[2..4].copy_from_slice(&destination.to_be_bytes());
    })
}

#[test]
fn a_flow_smoltcp_would_refuse_to_parse_is_never_asked_about() {
    let tcp_to = [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443),
        SocketAddr::new(IpAddr::V6("2001:db8::1".parse().unwrap()), 443),
    ];
    let udp_to = [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9)), 53),
        SocketAddr::new(IpAddr::V6("2001:db8::9".parse().unwrap()), 53),
    ];
    let syns = tcp_to.map(syn_frame);
    let datagrams = udp_to.map(datagram_frame);
    let mut refused = Vec::new();
    for frame in syns.iter().chain(&datagrams) {
        // A version field that says the other IP version.
        let mut wrong = frame.clone();
        wrong[14] ^= 0x20;
        if let [0x08, 0x00] = wrong[12..14] {
            Ipv4Packet::new_unchecked(&mut wrong[14..]).fill_checksum();
        }
        refused.push(("wrong version", wrong));
        refused.push(("bad checksum", edited(frame, true, |_| {})));
        if let [0x08, 0x00] = frame[12..14] {
            let mut header = frame.clone();
            // The IPv4 header checksum.
            header[24] ^= 0xff;
            refused.push(("bad IPv4 header checksum", header));
        }
    }
    for syn in &syns {
        let first_option = |length: u8| {
            edited(syn, false, |tcp| {
                let mut tcp = TcpPacket::new_unchecked(tcp);
                let options = tcp.options_mut();
                assert!(options.len() >= 2, "the SYN has options");
                // A maximum segment size.
                options[..2].copy_from_slice(&[2, length]);
            })
        };
        refused.extend([
            ("MSS of the wrong length", first_option(3)),
            ("option past the header", first_option(0xff)),
            ("SYN from port 0", with_ports(syn, 0, 443)),
            ("SYN to port 0", with_ports(syn, 49152, 0)),
            (
                "SYN with FIN",
                edited(syn, false, |tcp| {
                    TcpPacket::new_unchecked(tcp).set_fin(true)
                }),
            ),
            (
                "SYN with RST",
                edited(syn, false, |tcp| {
                    TcpPacket::new_unchecked(tcp).set_rst(true)
                }),
            ),
        ]);
    }
    for datagram in &datagrams {
        refused.push(("datagram to port 0", with_ports(datagram, 40000, 0)));
    }
    let now = Instant::now();
    // Each frame, as the guest sent it, is asked about.
    for frame in syns.iter().chain(&datagrams) {
        let mut asked = false;
        stack().receive(&edited(frame, false, |_| {}), now, |_| {
            asked = true;
            false
        });
        assert!(asked, "{frame:?}");
    }
    let mut asked = Vec::new();
    for (kind, frame) in refused {
        let mut stack = stack();
        stack.receive(&frame, now, |flow| {
            asked.push((kind, *flow));
            false
        });
        assert_eq!(stack.sockets(), 0, "{kind}");
    }
    assert!(asked.is_empty(), "asked about {asked:#?}");
}

// spec(NETWORK): **Connections at once.** The guest can have at most 64 TCP connections that it has started but not finished opening, and a SYN past that is dropped unanswered, so the guest sends it again.
#[test]
fn half_open_connections_and_held_syns_stay_within_their_limit() {
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    let syn = syn_frame(to);
    let now = Instant::now();
    for verdict in [Verdict::Take, Verdict::Hold] {
        let mut stack = introduced();
        let mut asked = Vec::new();
        for port in 0..200 {
            let frame = with_ports(&syn, 30000 + port, 443);
            stack.receive_holding(&frame, now, |flow| {
                asked.push(*flow);
                verdict
            });
            assert!(stack.sockets() <= 64, "{verdict:?}");
            assert!(stack.held() <= 64, "{verdict:?}");
        }
        assert_eq!(asked.len(), 64, "{verdict:?}");
        while stack.transmit().is_some() {}
        // A SYN past the limit isn't asked about, and gets no answer.
        let frame = with_ports(&syn, 29999, 443);
        stack.receive_holding(&frame, now, |flow| panic!("asked about {flow:?}"));
        assert!(stack.transmit().is_none(), "{verdict:?}");
        // Once one is freed, the next SYN is asked about again.
        match verdict {
            Verdict::Hold => stack.release(asked[0], false, now),
            _ => stack.abandon(asked[0]),
        }
        stack.poll(now);
        let mut again = 0;
        stack.receive_holding(&with_ports(&syn, 29998, 443), now, |_| {
            again += 1;
            Verdict::Refuse
        });
        assert_eq!(again, 1, "{verdict:?}");
    }
}

/// Opens the connection of `syn` on `stack`, which knows the guest's MAC
/// address, as a guest that finishes the handshake does.
fn open(stack: &mut Stack, syn: &[u8], now: Instant) -> Connection {
    stack.receive(syn, now, allow);
    let answer = stack.transmit().expect("the stack answers the SYN");
    let number = TcpPacket::new_checked(&answer[14 + 20..])
        .unwrap()
        .seq_number();
    let ack = edited(syn, false, |transport| {
        let mut tcp = TcpPacket::new_unchecked(transport);
        tcp.set_syn(false);
        tcp.set_ack(true);
        tcp.set_seq_number(tcp.seq_number() + 1);
        tcp.set_ack_number(number + 1);
    });
    stack.receive(&ack, now, allow);
    stack.accept().expect("the stack accepted the connection")
}

// spec(NETWORK): The guest can have at most 2,048 TCP connections at once, with those counted, and a SYN past that is dropped unanswered too until one of them closes.
#[test]
fn open_connections_stay_within_their_limit() {
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
    let syn = syn_frame(to);
    let from = |port| with_ports(&syn, port, 443);
    let now = Instant::now();
    let mut stack = stack();
    let mut guest = Guest::new();
    let earlier = guest.connect(to, 49152);
    let exchange = |guest: &mut Guest, stack: &mut Stack| {
        exchange_by(guest, stack, now, || now, allow, |frame| frame);
    };
    exchange(&mut guest, &mut stack);
    let first = stack.accept().unwrap();
    // A UDP port isn't a connection.
    stack.receive(&datagram_frame(to), now, allow);
    let last = (1..2047)
        .map(|port| open(&mut stack, &from(port), now))
        .last()
        .unwrap();
    // A connection the caller holds is one too.
    let mut held = Vec::new();
    stack.receive_holding(&from(2047), now, |flow| {
        held.push(*flow);
        Verdict::Hold
    });
    assert_eq!(held.len(), 1);
    let dropped = |stack: &mut Stack| {
        stack.receive(&from(2048), now, |flow| panic!("asked about {flow:?}"));
        assert!(stack.transmit().is_none(), "the stack answered");
    };
    dropped(&mut stack);
    stack.release(held[0], true, now);
    assert!(stack.transmit().is_some(), "the stack answers the SYN");
    dropped(&mut stack);
    // An earlier connection still carries bytes both ways.
    let socket = guest.sockets.get_mut::<tcp::Socket>(earlier);
    socket.send_slice(b"ping").unwrap();
    exchange(&mut guest, &mut stack);
    let mut read = [0; 8];
    assert_eq!(stack.recv(first.id, &mut read), 4);
    assert_eq!(&read[..4], b"ping");
    assert_eq!(stack.send(first.id, b"pong"), 4);
    exchange(&mut guest, &mut stack);
    let socket = guest.sockets.get_mut::<tcp::Socket>(earlier);
    assert_eq!(socket.recv_slice(&mut read), Ok(4));
    assert_eq!(&read[..4], b"pong");
    // Once one closes, the guest's next copy of the SYN opens its own.
    stack.abort(last.id);
    stack.forget(last.id);
    dropped(&mut stack);
    stack.poll(now);
    while stack.transmit().is_some() {}
    open(&mut stack, &from(2048), now);
}

// spec(NETWORK): The guest can send UDP to at most 32 destination ports at once, and a datagram to another port is dropped.
#[test]
fn udp_ports_stay_within_their_limit() {
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9)), 53);
    let datagram = datagram_frame(to);
    let now = Instant::now();
    let mut stack = stack();
    let mut asked = 0;
    for port in 0..100 {
        let frame = with_ports(&datagram, 40000, 1000 + port);
        stack.receive(&frame, now, |_| {
            asked += 1;
            true
        });
        assert!(stack.sockets() <= 32);
    }
    assert_eq!(asked, 32);
    assert_eq!(stack.sockets(), 32);
    // A port already open still takes datagrams.
    while stack.recv_datagram().is_some() {}
    stack.receive(&with_ports(&datagram, 40000, 1000), now, |_| true);
    assert!(stack.recv_datagram().is_some());
    // Once one is freed, a datagram to a new port is asked about again.
    stack.unbind(1001);
    let mut again = 0;
    stack.receive(&with_ports(&datagram, 40000, 2000), now, |_| {
        again += 1;
        true
    });
    assert_eq!(again, 1);
    assert!(stack.recv_datagram().is_some());
}

/// The guest's ICMP or ICMPv6 echo request to `to`, as `ping` sends it.
fn echo_request(to: IpAddr) -> Vec<u8> {
    let data = b"ping";
    let checksums = ChecksumCapabilities::default();
    let (ethertype, ip) = match to {
        IpAddr::V4(to) => {
            let icmp = Icmpv4Repr::EchoRequest {
                ident: 7,
                seq_no: 1,
                data,
            };
            let ip = Ipv4Repr {
                src_addr: GUEST_V4,
                dst_addr: to,
                next_header: IpProtocol::Icmp,
                payload_len: icmp.buffer_len(),
                hop_limit: 64,
            };
            let mut packet = vec![0; ip.buffer_len() + icmp.buffer_len()];
            let mut ipv4 = Ipv4Packet::new_unchecked(&mut packet[..]);
            ip.emit(&mut ipv4, &checksums);
            icmp.emit(
                &mut Icmpv4Packet::new_unchecked(ipv4.payload_mut()),
                &checksums,
            );
            (EthernetProtocol::Ipv4, packet)
        }
        IpAddr::V6(to) => {
            let icmp = Icmpv6Repr::EchoRequest {
                ident: 7,
                seq_no: 1,
                data,
            };
            let ip = Ipv6Repr {
                src_addr: GUEST_V6,
                dst_addr: to,
                next_header: IpProtocol::Icmpv6,
                payload_len: icmp.buffer_len(),
                hop_limit: 64,
            };
            let mut packet = vec![0; ip.buffer_len() + icmp.buffer_len()];
            let mut ipv6 = Ipv6Packet::new_unchecked(&mut packet[..]);
            ip.emit(&mut ipv6);
            let mut echo = Icmpv6Packet::new_unchecked(ipv6.payload_mut());
            icmp.emit(&GUEST_V6, &to, &mut echo, &checksums);
            (EthernetProtocol::Ipv6, packet)
        }
    };
    let ethernet = EthernetRepr {
        src_addr: EthernetAddress(GUEST_MAC),
        dst_addr: EthernetAddress(STACK_MAC),
        ethertype,
    };
    let mut frame = vec![0; ethernet.buffer_len()];
    ethernet.emit(&mut EthernetFrame::new_unchecked(&mut frame[..]));
    frame.extend(ip);
    frame
}

/// Whether `frame` is an ICMP or ICMPv6 echo reply.
fn echo_reply(frame: &[u8]) -> bool {
    match frame[12..14] {
        [0x08, 0x00] => {
            let header = usize::from(frame[14] & 0xf) * 4;
            frame[14 + 9] == 1 && frame[14 + header] == 0
        }
        [0x86, 0xdd] => frame[14 + 6] == 58 && frame[14 + 40] == 129,
        _ => false,
    }
}

// spec(NETWORK): **ICMP** isn't carried, so `ping` gets no reply.
#[test]
fn a_ping_gets_no_reply_from_anywhere() {
    let start = Instant::now();
    let mut stack = stack();
    // A datagram over each protocol first, so that each side knows the
    // other's link address, and the stack could send a reply. A guest
    // waits a second between lookups, so each protocol gets its own.
    for to in ["198.51.100.9:53", "[2001:db8::9]:53"] {
        let to: SocketAddr = to.parse().unwrap();
        let mut guest = Guest::new();
        let handle = guest.udp(40000);
        let socket = guest.sockets.get_mut::<udp::Socket>(handle);
        socket.send_slice(b"query", to).unwrap();
        exchange(&mut guest, &mut stack, start);
        assert!(stack.recv_datagram().is_some(), "{to}");
    }
    // To a destination past the stack, and to the stack itself.
    for to in [
        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
        IpAddr::V4(STACK_V4),
        IpAddr::V6("2606:4700::1111".parse().unwrap()),
        IpAddr::V6(STACK_V6),
    ] {
        let now = Instant::now();
        stack.receive(&echo_request(to), now, |flow| {
            panic!("a ping to {to} opened {flow:?}")
        });
        stack.poll(now);
        while let Some(frame) = stack.transmit() {
            assert!(!echo_reply(&frame), "a ping to {to} got a reply");
        }
    }
}

/// `frame`, a TCP or UDP frame, from `source` and to `destination` where
/// either is given, with its checksums filled.
fn readdressed(frame: &[u8], source: Option<IpAddr>, destination: Option<IpAddr>) -> Vec<u8> {
    let mut frame = frame.to_vec();
    match (source, destination) {
        (Some(IpAddr::V4(_)), _) | (_, Some(IpAddr::V4(_))) => {
            let mut ip = Ipv4Packet::new_checked(&mut frame[14..]).unwrap();
            if let Some(IpAddr::V4(source)) = source {
                ip.set_src_addr(source);
            }
            if let Some(IpAddr::V4(destination)) = destination {
                ip.set_dst_addr(destination);
            }
            ip.fill_checksum();
        }
        _ => {
            let mut ip = Ipv6Packet::new_checked(&mut frame[14..]).unwrap();
            if let Some(IpAddr::V6(source)) = source {
                ip.set_src_addr(source);
            }
            if let Some(IpAddr::V6(destination)) = destination {
                ip.set_dst_addr(destination);
            }
        }
    }
    edited(&frame, false, |_| {})
}

fn ip(address: &str) -> IpAddr {
    address.parse().unwrap()
}

/// The guest's SYNs and datagrams to an IPv4 and an IPv6 address.
fn flows() -> ([Vec<u8>; 2], [Vec<u8>; 2]) {
    let syns = [
        syn_frame(SocketAddr::new(ip("203.0.113.7"), 443)),
        syn_frame(SocketAddr::new(ip("2001:db8::1"), 443)),
    ];
    let datagrams = [
        datagram_frame(SocketAddr::new(ip("198.51.100.9"), 53)),
        datagram_frame(SocketAddr::new(ip("2001:db8::9"), 53)),
    ];
    (syns, datagrams)
}

/// IPv4 and IPv6 addresses that aren't unicast. The third IPv4 one is the
/// broadcast address of the stack's subnet.
fn not_unicast() -> [Vec<IpAddr>; 2] {
    [
        vec![
            ip("224.0.0.1"),
            ip("255.255.255.255"),
            ip("10.0.2.255"),
            ip("0.0.0.0"),
        ],
        vec![ip("ff02::1"), ip("ff05::2"), ip("::")],
    ]
}

#[test]
fn a_flow_from_an_address_smoltcp_drops_is_never_asked_about() {
    let (syns, datagrams) = flows();
    // smoltcp drops a packet from an address that isn't unicast, except an
    // IPv4 packet from no address. It drops a TCP segment from no address,
    // though it takes a datagram from no IPv4 address.
    let none = ip("0.0.0.0");
    let mut refused = Vec::new();
    for (frames, kind) in [(&syns, "SYN"), (&datagrams, "datagram")] {
        for (frame, sources) in frames.iter().zip(not_unicast()) {
            for source in sources {
                if kind == "datagram" && source == none {
                    continue;
                }
                refused.push((kind, source, readdressed(frame, Some(source), None)));
            }
        }
    }
    let now = Instant::now();
    // Each frame, from another unicast address, is asked about, and so is
    // a datagram from no IPv4 address.
    let sources = [ip("10.0.2.16"), ip("fd00::16")];
    for (frame, other) in syns
        .iter()
        .chain(&datagrams)
        .zip(sources.repeat(2))
        .chain([(&datagrams[0], none)])
    {
        let mut asked = false;
        stack().receive(&readdressed(frame, Some(other), None), now, |_| {
            asked = true;
            false
        });
        assert!(asked, "{other}");
    }
    let mut asked = Vec::new();
    for (kind, address, frame) in refused {
        let mut stack = stack();
        stack.receive_holding(&frame, now, |flow| {
            asked.push((kind, address, *flow));
            Verdict::Hold
        });
        assert_eq!(stack.sockets(), 0, "{kind} from {address}");
        assert!(stack.transmit().is_none(), "{kind} from {address}");
    }
    assert!(asked.is_empty(), "asked about {asked:#?}");
}

/// `syn`, a SYN frame, as the guest's ACK of a connection the stack never
/// opened.
fn ack_of(syn: &[u8]) -> Vec<u8> {
    edited(syn, false, |transport| {
        let mut tcp = TcpPacket::new_unchecked(transport);
        tcp.set_syn(false);
        tcp.set_ack(true);
        tcp.set_ack_number(TcpSeqNumber(1));
    })
}

// spec(NETWORK): **Addresses that aren't unicast.** A TCP segment or UDP datagram that the guest sends to a broadcast, multicast, or unspecified address is dropped unanswered.
#[test]
fn a_flow_to_an_address_that_is_not_unicast_is_dropped_unanswered() {
    let (syns, datagrams) = flows();
    let acks = syns.clone().map(|syn| ack_of(&syn));
    let now = Instant::now();
    // To a unicast address, the stack takes each SYN and datagram, and
    // resets each ACK.
    for frame in syns.iter().chain(&datagrams) {
        let mut taken = false;
        stack().receive(frame, now, |_| {
            taken = true;
            true
        });
        assert!(taken);
    }
    let mut v4 = introduced();
    v4.receive(&acks[0], now, allow);
    let reply = v4.transmit().expect("the stack answers the ACK");
    assert_eq!(tcp_flags(&reply), Some((false, false, true)));
    let mut v6 = stack();
    v6.receive(&acks[1], now, allow);
    assert!(v6.transmit().is_some(), "the stack answers the ACK");
    let mut asked = Vec::new();
    for (frames, kind) in [(&syns, "SYN"), (&acks, "ACK"), (&datagrams, "datagram")] {
        for (frame, destinations) in frames.iter().zip(not_unicast()) {
            for destination in destinations {
                let mut stack = stack();
                stack.receive(&readdressed(frame, None, Some(destination)), now, |flow| {
                    asked.push((kind, destination, *flow));
                    true
                });
                assert_eq!(stack.sockets(), 0, "{kind} to {destination}");
                assert!(stack.transmit().is_none(), "{kind} to {destination}");
                assert!(stack.recv_datagram().is_none(), "{kind} to {destination}");
            }
        }
    }
    assert!(asked.is_empty(), "asked about {asked:#?}");
}

/// What one frame carries of a UDP datagram: all of it, or a fragment.
struct Piece {
    source: IpAddr,
    destination: IpAddr,
    id: u32,
    offset: usize,
    more: bool,
    data: Vec<u8>,
}

/// The piece of a UDP datagram in `frame`, read by hand as RFC 791 and
/// RFC 8200 lay it out, or `None` if it carries none.
fn piece(frame: &[u8]) -> Option<Piece> {
    assert!(frame.len() <= 1514, "a frame of {} bytes", frame.len());
    let word = |at: usize| u16::from_be_bytes([frame[at], frame[at + 1]]);
    match (word(12), frame[14 + 9], frame[14 + 6]) {
        (0x0800, 17, _) => {
            let ip = Ipv4Packet::new_checked(&frame[14..]).unwrap();
            assert!(ip.verify_checksum());
            let fragment = word(14 + 6);
            Some(Piece {
                source: IpAddr::V4(ip.src_addr()),
                destination: IpAddr::V4(ip.dst_addr()),
                id: u32::from(word(14 + 4)),
                offset: usize::from(fragment & 0x1fff) * 8,
                more: fragment & 0x2000 != 0,
                data: frame[14 + 20..14 + usize::from(word(14 + 2))].to_vec(),
            })
        }
        (0x86dd, _, next @ (17 | 44)) => {
            let ip = Ipv6Packet::new_checked(&frame[14..]).unwrap();
            let payload = &frame[54..54 + usize::from(word(14 + 4))];
            let (id, fragment, data) = if next == 17 {
                (0, 0, payload)
            } else {
                assert_eq!(payload[..2], [17, 0], "UDP, and a reserved byte");
                let id = u32::from_be_bytes(payload[4..8].try_into().unwrap());
                (id, word(54 + 2), &payload[8..])
            };
            assert_eq!(fragment & 6, 0, "the reserved bits");
            Some(Piece {
                source: IpAddr::V6(ip.src_addr()),
                destination: IpAddr::V6(ip.dst_addr()),
                id,
                offset: usize::from(fragment & !7),
                more: fragment & 1 != 0,
                data: data.to_vec(),
            })
        }
        _ => None,
    }
}

/// The UDP datagrams in `frames`, put together from their fragments: where
/// each is from and to, and its payload. Panics if any lacks a piece.
fn reassembled(frames: &[Vec<u8>]) -> Vec<(SocketAddr, SocketAddr, Vec<u8>)> {
    let mut datagrams: Vec<Vec<Piece>> = Vec::new();
    for piece in frames.iter().filter_map(|frame| piece(frame)) {
        let whole = piece.offset == 0 && !piece.more;
        let of = |piece: &Piece| (piece.source, piece.destination, piece.id);
        let started = datagrams
            .iter_mut()
            .find(|pieces| !whole && pieces[0].more && of(&pieces[0]) == of(&piece));
        match started {
            Some(pieces) => pieces.push(piece),
            None => datagrams.push(vec![piece]),
        }
    }
    let datagram = |pieces: Vec<Piece>| {
        let (source, destination) = (pieces[0].source, pieces[0].destination);
        let last = pieces.len() - 1;
        let mut bytes = Vec::new();
        for (at, piece) in pieces.iter().enumerate() {
            assert_eq!(piece.offset, bytes.len(), "piece {at} of {last}");
            assert_eq!(piece.more, at < last, "piece {at} of {last}");
            bytes.extend(&piece.data);
        }
        let udp = UdpPacket::new_checked(&bytes[..]).unwrap();
        assert_eq!(usize::from(udp.len()), bytes.len());
        assert!(udp.verify_checksum(&source.into(), &destination.into()));
        (
            SocketAddr::new(source, udp.src_port()),
            SocketAddr::new(destination, udp.dst_port()),
            udp.payload().to_vec(),
        )
    };
    datagrams.into_iter().map(datagram).collect()
}

/// A stack that took a datagram from the guest to each of `to`, and knows
/// the guest's MAC address, when it did, and where each datagram came from.
/// It forgets the address after a minute, so a test polls it at that time.
fn asked(to: &[SocketAddr]) -> (Stack, Instant, Vec<SocketAddr>) {
    let mut stack = stack();
    let now = Instant::now();
    let mut sources = Vec::new();
    for &to in to {
        // smoltcp asks for one neighbor a second, so each guest asks for one.
        let mut guest = Guest::new();
        let handle = guest.udp(40000);
        guest
            .sockets
            .get_mut::<udp::Socket>(handle)
            .send_slice(b"query", to)
            .unwrap();
        exchange_by(&mut guest, &mut stack, now, || now, allow, |frame| frame);
        let datagram = stack.recv_datagram().expect("the stack took the datagram");
        assert_eq!(datagram.destination, to);
        sources.push(datagram.source);
    }
    (stack, now, sources)
}

/// The frames the stack has for the guest.
fn transmitted(stack: &mut Stack) -> Vec<Vec<u8>> {
    std::iter::from_fn(|| stack.transmit()).collect()
}

/// `len` bytes that differ from fragment to fragment.
fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|at| (at % 251) as u8).collect()
}

// spec(NETWORK): A reply larger than one frame reaches the guest in IP fragments.
#[test]
fn a_udp_reply_larger_than_one_frame_reaches_the_guest_in_fragments() {
    // No bytes, around the most that one frame takes, and the most that a
    // UDP datagram does, with the frames that each size needs.
    for (to, sizes) in [
        (
            "1.1.1.1:53",
            [(0, 1), (1472, 1), (1473, 2), (2000, 2), (65507, 45)],
        ),
        (
            "[2606:4700::1111]:53",
            [(0, 1), (1452, 1), (1453, 2), (2000, 2), (65527, 46)],
        ),
    ] {
        let to: SocketAddr = to.parse().unwrap();
        let (mut stack, now, guest) = asked(&[to]);
        for (size, frames) in sizes {
            let reply = payload(size);
            assert!(stack.send_datagram(to, guest[0], &reply), "{size} to {to}");
            stack.poll(now);
            let sent = transmitted(&mut stack);
            assert_eq!(sent.len(), frames, "{size} bytes from {to}");
            assert!(reassembled(&sent) == [(to, guest[0], reply)], "{size}");
            assert_eq!(stack.delay(now), None, "nothing is left to send");
        }
    }
}

#[test]
fn large_udp_replies_sent_together_each_reach_the_guest_whole() {
    let to = [
        "1.1.1.1:53",
        "1.1.1.1:54",
        "[2606:4700::1111]:53",
        "[2606:4700::1111]:54",
    ]
    .map(|to| to.parse().unwrap());
    let (mut stack, now, guest) = asked(&to);
    let mut replies = Vec::new();
    for size in [3000, 100, 20000] {
        for (&to, &guest) in to.iter().zip(&guest) {
            // No two are as long.
            let reply = payload(size + replies.len());
            assert!(stack.send_datagram(to, guest, &reply));
            replies.push((to, guest, reply));
        }
    }
    stack.poll(now);
    let mut got = reassembled(&transmitted(&mut stack));
    got.sort();
    replies.sort();
    assert!(got == replies);
}

/// A stack that took a datagram to `to` from the guest and one from
/// `silent`, whose MAC address it doesn't know, with the time, and where
/// each came from.
fn asked_by_silent(to: SocketAddr, silent: IpAddr) -> (Stack, Instant, SocketAddr, SocketAddr) {
    let (mut stack, now, guest) = asked(&[to]);
    let query = readdressed(&datagram_frame(to), Some(silent), None);
    stack.receive(&query, now, allow);
    let unknown = stack.recv_datagram().expect("the stack took the datagram");
    assert_eq!(unknown.source.ip(), silent);
    (stack, now, guest[0], unknown.source)
}

// spec(NETWORK): A reply to a guest address that answers no ARP request or neighbor solicitation is dropped after at most 10 seconds.
#[test]
fn a_udp_reply_to_a_silent_address_holds_up_no_other_and_is_dropped() {
    // On the stack's subnet, where it asks for the address, and off it,
    // where it doesn't, as when the guest routes a container's packets.
    for (to, silent) in [
        ("1.1.1.1:53", "10.0.2.99"),
        ("1.1.1.1:53", "172.17.0.2"),
        ("[2606:4700::1111]:53", "fd00::99"),
        ("[2606:4700::1111]:53", "2001:db8::2"),
    ] {
        for size in [30, 3000] {
            let to: SocketAddr = to.parse().unwrap();
            let (mut stack, start, guest, unknown) = asked_by_silent(to, ip(silent));
            assert!(stack.send_datagram(to, unknown, &payload(size)));
            assert!(stack.send_datagram(to, guest, &payload(size + 1)));
            stack.poll(start);
            let sent = reassembled(&transmitted(&mut stack));
            assert!(
                sent == [(to, guest, payload(size + 1))],
                "{size} to {silent}"
            );

            let mut now = start;
            while let Some(wait) = stack.delay(now) {
                assert!(!wait.is_zero(), "the stack would spin");
                now += wait;
                assert!(now <= start + Duration::from_secs(10), "{size} to {silent}");
                stack.poll(now);
                let sent = reassembled(&transmitted(&mut stack));
                assert!(sent.is_empty(), "{size} to {silent}");
            }
            assert_eq!(now, start + Duration::from_secs(10), "{size} to {silent}");
        }
    }
}

/// The address that `frame` asks the MAC address of, read by hand as RFC 826
/// and RFC 4861 lay it out, or `None` if it asks for none.
fn asks_for(frame: &[u8]) -> Option<IpAddr> {
    match (&frame[12..14], frame[20], frame[21]) {
        ([0x08, 0x06], 0, 1) => {
            let target: [u8; 4] = frame[38..42].try_into().unwrap();
            Some(target.into())
        }
        ([0x86, 0xdd], 58, _) if frame[54] == 135 => {
            let target: [u8; 16] = frame[62..78].try_into().unwrap();
            Some(target.into())
        }
        _ => None,
    }
}

#[test]
fn a_silent_address_keeps_the_stack_from_asking_for_no_other() {
    let networks = [
        ("1.1.1.1:53", "10.0.2.99"),
        ("[2606:4700::1111]:53", "fd00::99"),
    ];
    // What waits for the silent address, and what for the guest's: a TCP
    // connection, or UDP replies.
    let waits = [(false, false), (false, true), (true, false), (true, true)];
    for ((to, silent), (silent_tcp, guest_tcp)) in networks
        .into_iter()
        .flat_map(|network| waits.map(|wait| (network, wait)))
    {
        let case = format!("{silent}, TCP {silent_tcp}, and the guest, TCP {guest_tcp}");
        let (to, silent): (SocketAddr, _) = (to.parse().unwrap(), ip(silent));
        let mut stack = stack();
        let start = Instant::now();
        let mut guest = Guest::new();
        let tcp = guest.connect(to, 49152);
        let udp = guest.udp(40000);
        guest
            .sockets
            .get_mut::<udp::Socket>(udp)
            .send_slice(b"query", to)
            .unwrap();
        exchange_by(
            &mut guest,
            &mut stack,
            start,
            || start,
            allow,
            |frame| frame,
        );
        let connection = stack.accept().expect("the stack accepted the connection");
        let query = stack.recv_datagram().expect("the stack took the datagram");

        // The stack has now forgotten the guest's address.
        let forgotten = start + Duration::from_secs(61);
        if silent_tcp {
            let syn = readdressed(&syn_frame(to), Some(silent), None);
            stack.receive(&syn, forgotten, allow);
        }
        let mut asked: BTreeMap<IpAddr, Vec<u64>> = BTreeMap::new();
        let mut answered = None;
        for at in (0..10_000).step_by(50) {
            let now = forgotten + Duration::from_millis(at);
            if !silent_tcp && at % 2000 == 0 {
                let silent = SocketAddr::new(silent, 40000);
                assert!(stack.send_datagram(to, silent, b"reply"), "{case}");
            }
            if at == 500 {
                if guest_tcp {
                    assert_eq!(stack.send(connection.id, b"reply"), 5, "{case}");
                } else {
                    assert!(stack.send_datagram(to, query.source, b"reply"), "{case}");
                }
            }
            let sent = exchange_by(&mut guest, &mut stack, start, || now, allow, |frame| frame);
            for address in sent.iter().filter_map(|frame| asks_for(frame)) {
                asked.entry(address).or_default().push(at);
            }
            let mut read = [0; 16];
            let got = if guest_tcp {
                let socket = guest.sockets.get_mut::<tcp::Socket>(tcp);
                socket.recv_slice(&mut read).unwrap()
            } else {
                let socket = guest.sockets.get_mut::<udp::Socket>(udp);
                socket.recv_slice(&mut read).map_or(0, |(len, _)| len)
            };
            if got > 0 {
                assert_eq!(&read[..got], b"reply", "{case}");
                assert_eq!(answered.replace(at), None, "{case}");
            }
        }
        let at = answered.unwrap_or_else(|| panic!("{case}: no reply, asked for {asked:?}"));
        assert!(at <= 3500, "{case}: queued at 500 ms, and sent at {at} ms");
        // It asks for each no more often than smoltcp asks for one.
        for (address, times) in &asked {
            let often = times.windows(2).any(|pair| pair[1] - pair[0] < 1000);
            assert!(!often, "{case}: asked for {address} at {times:?} ms");
        }
        assert_eq!(asked[&silent].len(), 10, "{case}: {asked:?}");
        assert!(asked.contains_key(&query.source.ip()), "{case}: {asked:?}");
    }
}

/// The addresses that the stack asks for in the frames it has for the guest.
fn asks_of(stack: &mut Stack) -> Vec<IpAddr> {
    let sent = transmitted(stack);
    sent.iter().filter_map(|frame| asks_for(frame)).collect()
}

#[test]
fn an_address_just_asked_for_is_not_asked_for_again() {
    for (hosts, silent, other, third) in [
        (
            ["1.1.1.1:53", "1.1.1.1:54"],
            "10.0.2.99",
            "10.0.2.98",
            "10.0.2.97",
        ),
        (
            ["[2606:4700::1111]:53", "[2606:4700::1111]:54"],
            "fd00::99",
            "fd00::98",
            "fd00::97",
        ),
    ] {
        let to: [SocketAddr; 2] = hosts.map(|to| to.parse().unwrap());
        let [silent, other, third] = [silent, other, third].map(ip);
        let (mut stack, start, _, unknown) = asked_by_silent(to[0], silent);
        let syns = to.map(|to| readdressed(&syn_frame(to), Some(other), None));
        assert!(stack.send_datagram(to[0], unknown, b"reply"));
        stack.poll(start);
        assert_eq!(asks_of(&mut stack), [silent]);
        stack.unbind(53);
        // smoltcp may not ask for another address yet, so the stack does.
        stack.receive(&syns[0], start + Duration::from_millis(950), allow);
        assert_eq!(asks_of(&mut stack), [other]);
        // Now smoltcp may, and asks for the same one.
        stack.receive(&syns[1], start + Duration::from_millis(1000), allow);
        assert_eq!(asks_of(&mut stack), [] as [IpAddr; 0]);
        // That took its turn, but keeps the stack from asking for no other.
        let syn = readdressed(&syns[0], Some(third), None);
        stack.receive(&syn, start + Duration::from_millis(1960), allow);
        assert_eq!(asks_of(&mut stack), [third]);
    }
}

/// Has `stack` refuse the connection that `syn` opens, once it held the SYN
/// if `held`, and returns the frames it sends.
fn refused(stack: &mut Stack, syn: &[u8], now: Instant, held: bool) -> Vec<Vec<u8>> {
    if held {
        let mut opened = None;
        stack.receive_holding(syn, now, |flow| {
            opened = Some(*flow);
            Verdict::Hold
        });
        assert_eq!(
            transmitted(stack),
            [] as [Vec<u8>; 0],
            "answered a held SYN"
        );
        stack.release(opened.expect("the SYN opens a flow"), false, now);
    } else {
        stack.receive(syn, now, |_| false);
    }
    transmitted(stack)
}

#[test]
fn a_silent_address_keeps_no_refused_connection_from_its_reset() {
    let networks = [
        ("1.1.1.1:443", "10.0.2.99"),
        ("[2606:4700::1111]:443", "fd00::99"),
    ];
    for ((to, silent), held) in networks
        .into_iter()
        .flat_map(|network| [(network, false), (network, true)])
    {
        let case = format!("{silent}, held {held}");
        let (to, silent): (SocketAddr, _) = (to.parse().unwrap(), ip(silent));
        let syn = syn_frame(to);
        let (mut stack, start, guest) = asked(&[to]);
        let is_reset = |sent: &[Vec<u8>]| {
            let flags: Vec<_> = sent.iter().map(|frame| tcp_flags(frame)).collect();
            flags == [Some((false, true, true))]
        };
        // The silent address takes smoltcp's turn, which a guest that the
        // stack knows doesn't need.
        let from_silent = readdressed(&syn, Some(silent), None);
        let sent = refused(&mut stack, &from_silent, start, held);
        assert_eq!(sent.len(), 1, "{case}: {sent:x?}");
        assert_eq!(asks_for(&sent[0]), Some(silent), "{case}");
        let sent = refused(&mut stack, &syn, start, held);
        assert!(is_reset(&sent), "{case}: {sent:x?}");

        // smoltcp knows 8 addresses, so these make it forget the guest's. A
        // minute wouldn't, because the guest's SYN renews what expired.
        let later = start + Duration::from_secs(1);
        for host in 100..108 {
            let mut other = arp_reply();
            other[28..32].copy_from_slice(&[10, 0, 2, host]);
            stack.receive(&other, later, allow);
        }
        // The silent address takes the next turn too.
        let sent = refused(&mut stack, &from_silent, later, held);
        assert_eq!(sent.len(), 1, "{case}: {sent:x?}");
        assert_eq!(asks_for(&sent[0]), Some(silent), "{case}");

        let later = later + Duration::from_millis(500);
        let sent = refused(&mut stack, &syn, later, held);
        assert_eq!(sent.len(), 1, "{case}: {sent:x?}");
        assert_eq!(asks_for(&sent[0]), Some(guest[0].ip()), "{case}");

        let mut answering = Guest::new();
        answering.link.to_guest.extend(sent);
        answering.iface.poll(
            SmolInstant::from_millis(0),
            &mut answering.link,
            &mut answering.sockets,
        );
        let answer = answering.link.from_guest.pop_front();
        stack.receive(&answer.expect("the guest answers"), later, allow);
        // The stack may ask for the guest again by now, and doesn't need to.
        let later = later + Duration::from_secs(1);
        let sent = refused(&mut stack, &syn, later, held);
        assert!(is_reset(&sent), "{case}: {sent:x?}");
    }
}

/// A stack that accepted the connection that [`syn_frame`] opens to `to`,
/// and knows the guest's MAC address, when it did, and the connection.
fn connected(to: SocketAddr) -> (Stack, Instant, Connection) {
    let mut stack = stack();
    let now = Instant::now();
    let mut guest = Guest::new();
    guest.connect(to, 49152);
    exchange_by(&mut guest, &mut stack, now, || now, allow, |frame| frame);
    let connection = stack.accept().expect("the stack accepted the connection");
    (stack, now, connection)
}

#[test]
fn a_refused_syn_that_an_open_connection_takes_has_the_stack_ask_for_no_address() {
    let to: SocketAddr = "1.1.1.1:443".parse().unwrap();
    let (mut stack, now, _) = connected(to);
    // Longer than the stack keeps what it asked for.
    let now = now + Duration::from_secs(2);
    for held in [false, true] {
        let sent = refused(&mut stack, &syn_frame(to), now, held);
        assert_eq!(sent, [] as [Vec<u8>; 0], "held {held}");
    }
}

#[test]
fn an_open_connection_s_data_keeps_no_refused_one_from_its_reset() {
    let to: SocketAddr = "1.1.1.1:443".parse().unwrap();
    let (mut stack, start, open) = connected(to);
    let [silent, other] = ["10.0.2.99", "10.0.2.98"].map(ip);
    let [from_silent, from_other] =
        [silent, other].map(|source| readdressed(&syn_frame(to), Some(source), None));
    stack.receive(&from_silent, start, |_| false);
    assert_eq!(asks_of(&mut stack), [silent]);
    // The data goes out in the poll that refuses the other connection.
    assert_eq!(stack.send(open.id, b"data"), 4);
    stack.receive(&from_other, start, |_| false);
    let sent = transmitted(&mut stack);
    assert!(sent.iter().any(|frame| frame.ends_with(b"data")));
    assert!(sent.iter().any(|frame| asks_for(frame) == Some(other)));
}

#[test]
fn a_connection_from_off_the_link_has_the_stack_ask_for_no_address() {
    for (to, off) in [
        ("1.1.1.1:443", "172.17.0.2"),
        ("[2606:4700::1111]:443", "2001:db8::2"),
    ] {
        let to: SocketAddr = to.parse().unwrap();
        let (mut stack, mut now, _) = connected(to);
        stack.receive(
            &readdressed(&syn_frame(to), Some(ip(off)), None),
            now,
            allow,
        );
        for _ in 0..5 {
            assert_eq!(asks_of(&mut stack), [] as [IpAddr; 0], "{off}");
            now += Duration::from_secs(1);
            stack.poll(now);
        }
    }
}

#[test]
fn the_addresses_asked_for_in_a_second_stay_within_their_limit() {
    let to: SocketAddr = "[2606:4700::1111]:53".parse().unwrap();
    let (mut stack, now, _) = asked(&[to]);
    let query = datagram_frame(to);
    let mut asks = 0;
    for host in 0..1100u16 {
        let silent = Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 1, host);
        stack.receive(&readdressed(&query, Some(silent.into()), None), now, allow);
        let unknown = stack.recv_datagram().expect("the stack took the datagram");
        assert!(stack.send_datagram(to, unknown.source, b"reply"));
        stack.poll(now);
        asks += asks_of(&mut stack).len();
    }
    // As many replies as wait at once, on 32 ports with 32 each.
    assert_eq!(asks, 1024);
}

#[test]
fn a_udp_reply_goes_out_once_its_address_answers() {
    let silent = Ipv4Addr::new(10, 0, 2, 99);
    let to: SocketAddr = "1.1.1.1:53".parse().unwrap();
    for size in [30, 3000] {
        let (mut stack, now, _, unknown) = asked_by_silent(to, IpAddr::V4(silent));
        let asks = |frame: &Vec<u8>| asks_for(frame) == Some(silent.into());
        assert!(stack.send_datagram(to, unknown, &payload(size)));
        stack.poll(now);
        let sent = transmitted(&mut stack);
        assert_eq!(sent.iter().filter(|frame| asks(frame)).count(), 1);

        // The stack asks for the address again when it says it will.
        let now = now + stack.delay(now).expect("the stack asks again");
        stack.poll(now);
        assert!(transmitted(&mut stack).iter().any(asks));

        let mut answer = arp_reply();
        answer[28..32].copy_from_slice(&silent.octets());
        stack.receive(&answer, now, allow);
        let sent = transmitted(&mut stack);
        assert!(reassembled(&sent) == [(to, unknown, payload(size))]);
        assert_eq!(stack.delay(now), None);
    }
}

#[test]
fn udp_replies_to_a_silent_address_leave_room_for_others() {
    // As many as a port holds, by their number and by their bytes.
    for (count, size) in [(32, 30), (2, 32768)] {
        let to: SocketAddr = "1.1.1.1:53".parse().unwrap();
        let (mut stack, now, guest, unknown) = asked_by_silent(to, ip("10.0.2.99"));
        for _ in 0..count {
            assert!(stack.send_datagram(to, unknown, &payload(size)));
        }
        // The stack hasn't tried to send any yet, so none makes room.
        assert!(!stack.send_datagram(to, guest, b"reply"));
        stack.poll(now);
        assert!(stack.send_datagram(to, guest, b"reply"));
        stack.poll(now);
        let sent = reassembled(&transmitted(&mut stack));
        assert!(sent == [(to, guest, b"reply".to_vec())], "{count}");
    }
}

#[test]
fn an_unbound_port_sends_none_of_its_large_replies() {
    let to = ["1.1.1.1:53", "[2606:4700::1111]:54"].map(|to| to.parse().unwrap());
    let (mut stack, now, guest) = asked(&to);
    for (&to, &guest) in to.iter().zip(&guest) {
        assert!(stack.send_datagram(to, guest, &payload(3000)));
    }
    stack.unbind(53);
    stack.poll(now);
    let sent = reassembled(&transmitted(&mut stack));
    assert!(sent == [(to[1], guest[1], payload(3000))]);
}

#[test]
fn a_udp_reply_that_no_datagram_or_buffer_holds_is_refused() {
    for (to, most) in [("1.1.1.1:53", 65507), ("[2606:4700::1111]:53", 65527)] {
        let to: SocketAddr = to.parse().unwrap();
        let (mut stack, now, guest) = asked(&[to]);
        assert!(!stack.send_datagram(to, guest[0], &payload(most + 1)));
        // smoltcp sends nothing to port 0.
        let nowhere = SocketAddr::new(guest[0].ip(), 0);
        for size in [100, 3000] {
            assert!(!stack.send_datagram(to, nowhere, &payload(size)));
        }
        // A port holds 64 KiB of them, until they go out.
        assert!(stack.send_datagram(to, guest[0], &payload(40000)));
        assert!(stack.send_datagram(to, guest[0], &payload(25536)));
        assert!(!stack.send_datagram(to, guest[0], &payload(2000)));
        stack.poll(now);
        let sent = reassembled(&transmitted(&mut stack));
        assert_eq!(sent.len(), 2, "{to}");
        assert!(stack.send_datagram(to, guest[0], &payload(2000)));
    }
}

#[test]
fn a_large_udp_reply_over_ipv6_is_fragmented_as_linux_does() {
    // What Linux 7.3 sent on a TAP device with an MTU of 1500, and flow
    // labels off, for the same datagrams: the UDP header, and from each
    // frame, the IPv6 payload's length, and the fragment header up to the
    // identification, which Linux picks at random. The second datagram
    // fills its last fragment.
    let linux = [
        (
            3000,
            "00359c400bc05253",
            vec![
                ("05b0", "11000001"),
                ("05b0", "110005a9"),
                ("0078", "11000b50"),
            ],
        ),
        (
            2888,
            "00359c400b504b63",
            vec![("05b0", "11000001"), ("05b0", "110005a8")],
        ),
    ];
    let hex = |bytes: &[u8]| -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() };
    let to: SocketAddr = "[2606:4700::1111]:53".parse().unwrap();
    let (mut stack, now, guest) = asked(&[to]);
    for (size, udp, fragments) in linux {
        assert!(stack.send_datagram(to, guest[0], &payload(size)));
        stack.poll(now);
        let sent = transmitted(&mut stack);
        assert_eq!(sent.len(), fragments.len());
        let mut datagram = Vec::new();
        for (frame, (length, place)) in sent.iter().zip(&fragments) {
            let expected = format!(
                "02000000001502000000000286dd60000000{length}2c40\
                 26064700000000000000000000001111fd000000000000000000000000000015{place}"
            );
            assert_eq!(hex(&frame[..58]), expected);
            assert_eq!(frame[58..62], sent[0][58..62], "one identification");
            datagram.extend(&frame[62..]);
        }
        assert_eq!(hex(&datagram[..8]), udp);
        assert!(datagram[8..] == payload(size));
    }
}
