//! A connection the stack holds at its SYN until the caller has connected
//! to the real destination, and then forwards to it, over an in-memory link
//! from a second `smoltcp` interface that plays the guest. The destination
//! is a listener on this host's loopback, or a Unix socket when a test needs
//! its stream to stay full.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use netstack::{Config, ConnectionId, Flow, Pipe, Stack, Verdict};
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr};

const GUEST_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x15];
const STACK_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x02];
const GUEST_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const STACK_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
/// Where the guest connects. The caller decides where that really goes.
const TO: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 443);
/// How long a test waits for something to happen.
const WAIT: Duration = Duration::from_secs(5);
/// More bytes than a pipe holds, and fewer than it and the stack hold
/// together.
const UPLOAD: usize = 64 * 1024;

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

/// The guest, the stack, and what the caller holds: the flows the stack
/// held, and the pipe of the one connection.
struct Net {
    start: Instant,
    /// How far the clock of the guest and the stack is ahead of the host's.
    ahead: Duration,
    iface: Interface,
    sockets: SocketSet<'static>,
    link: Link,
    stack: Stack,
    held: Vec<Flow>,
    asked: usize,
    /// The caller's connection to the destination, and the connection the
    /// stack accepted for it, until the pipe takes both.
    upstream: Option<TcpStream>,
    pending: Option<ConnectionId>,
    pipe: Option<Pipe>,
    /// Whether the pipe has said the connection ended.
    ended: bool,
}

impl Net {
    fn new() -> Net {
        let mut link = Link::default();
        let config = IfaceConfig::new(HardwareAddress::Ethernet(EthernetAddress(GUEST_MAC)));
        let mut iface = Interface::new(config, &mut link, SmolInstant::from_millis(0));
        iface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::new(IpAddress::Ipv4(GUEST_V4), 24))
                .unwrap();
        });
        iface.routes_mut().add_default_ipv4_route(STACK_V4).unwrap();
        let stack = Stack::new(Config {
            mac: STACK_MAC,
            ipv4: (STACK_V4, 24),
            ipv6: ("fd00::2".parse().unwrap(), 64),
            seed: 7,
        });
        Net {
            start: Instant::now(),
            ahead: Duration::ZERO,
            iface,
            sockets: SocketSet::new(Vec::new()),
            link,
            stack,
            held: Vec::new(),
            asked: 0,
            upstream: None,
            pending: None,
            pipe: None,
            ended: false,
        }
    }

    fn connect(&mut self) -> SocketHandle {
        let buffer = || tcp::SocketBuffer::new(vec![0; 4096]);
        let mut socket = tcp::Socket::new(buffer(), buffer());
        socket.connect(self.iface.context(), TO, 49152).unwrap();
        self.sockets.add(socket)
    }

    fn guest(&mut self, handle: SocketHandle) -> &mut tcp::Socket<'static> {
        self.sockets.get_mut::<tcp::Socket>(handle)
    }

    /// Moves frames both ways, and pumps the pipe, once. Each new flow is
    /// held.
    fn step(&mut self) {
        let now = Instant::now() + self.ahead;
        let millis = i64::try_from(now.duration_since(self.start).as_millis()).unwrap();
        self.iface.poll(
            SmolInstant::from_millis(millis),
            &mut self.link,
            &mut self.sockets,
        );
        while let Some(frame) = self.link.from_guest.pop_front() {
            let (held, asked) = (&mut self.held, &mut self.asked);
            self.stack.receive_holding(&frame, now, |flow| {
                *asked += 1;
                held.push(*flow);
                Verdict::Hold
            });
        }
        if let Some(connection) = self.stack.accept() {
            assert!(self.pipe.is_none(), "one connection");
            assert_eq!(connection.destination, TO);
            self.pending = Some(connection.id);
        }
        if let Some(id) = self.pending.take_if(|_| self.upstream.is_some()) {
            self.pipe = Some(Pipe::new(id, self.upstream.take().unwrap()));
        }
        if let Some(pipe) = &mut self.pipe
            && !pipe.pump(&mut self.stack)
        {
            self.pipe = None;
            self.ended = true;
        }
        self.stack.poll(now);
        while let Some(frame) = self.stack.transmit() {
            self.link.to_guest.push_back(frame);
        }
    }

    /// Steps until `done` holds, or fails after a while.
    #[track_caller]
    fn until(&mut self, what: &str, mut done: impl FnMut(&mut Net) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(self) {
            assert!(Instant::now() < deadline, "never {what}");
            self.step();
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(1));
        }
    }
}

/// A destination on this host's loopback, and the caller's connection to
/// it, which the pipe takes.
fn destination() -> (TcpListener, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    upstream.set_nonblocking(true).unwrap();
    (listener, upstream)
}

/// The guest's connection to `TO`, held, then released and taken, with its
/// pipe to `upstream`.
fn forwarded_to(upstream: TcpStream) -> (Net, SocketHandle) {
    let mut net = Net::new();
    let handle = net.connect();
    net.until("held the SYN", |net| !net.held.is_empty());
    // While the caller connects, the guest sends its SYN again, and the
    // stack neither asks again nor answers.
    for _ in 0..5 {
        net.step();
    }
    assert_eq!(net.asked, 1);
    assert_eq!(net.guest(handle).state(), tcp::State::SynSent);
    net.upstream = Some(upstream);
    let flow = net.held[0];
    net.stack.release(flow, true, Instant::now());
    net.until("established", |net| {
        net.guest(handle).state() == tcp::State::Established && net.pipe.is_some()
    });
    (net, handle)
}

/// A connection that [`forwarded_to`] a destination, and the destination's
/// end of it.
fn forwarded() -> (Net, SocketHandle, TcpStream) {
    let (listener, upstream) = destination();
    let (server, _) = listener.accept().unwrap();
    server.set_read_timeout(Some(WAIT)).unwrap();
    let (net, handle) = forwarded_to(upstream);
    (net, handle, server)
}

fn read_guest(net: &mut Net, handle: SocketHandle, want: usize) -> Vec<u8> {
    let mut got = Vec::new();
    net.until("read the guest's bytes", |net| {
        let socket = net.guest(handle);
        if socket.can_recv() {
            let mut buffer = [0; 4096];
            let n = socket.recv_slice(&mut buffer).unwrap();
            got.extend_from_slice(&buffer[..n]);
        }
        got.len() >= want
    });
    got
}

fn read_server(net: &mut Net, server: &mut TcpStream, want: usize) -> Vec<u8> {
    server.set_nonblocking(true).unwrap();
    let mut got = Vec::new();
    net.until("read the server's bytes", |_| {
        let mut buffer = [0; 4096];
        match server.read(&mut buffer) {
            Ok(n) => got.extend_from_slice(&buffer[..n]),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => panic!("{error}"),
        }
        got.len() >= want
    });
    got
}

/// How a connection closes.
#[derive(PartialEq)]
enum Closes {
    DestinationFirst,
    GuestFirst,
    GuestResets,
}

/// A connection that closed after the guest sent an upload while the
/// destination's stream was full.
struct Unread {
    net: Net,
    server: UnixStream,
    /// The bytes that filled the stream, before the upload.
    filled: usize,
    upload: Vec<u8>,
}

fn closed_unread(closes: Closes) -> Unread {
    // A Unix socket makes room only when its other end reads. TCP's makes
    // some whenever an acknowledgement comes.
    let (mut upstream, server) = UnixStream::pair().unwrap();
    upstream.set_nonblocking(true).unwrap();
    server.set_nonblocking(true).unwrap();
    let mut filled = 0;
    while let Ok(n) = upstream.write(&[0; 4096]) {
        filled += n;
    }
    let (mut net, handle) = forwarded_to(OwnedFd::from(upstream).into());
    if closes == Closes::DestinationFirst {
        server.shutdown(Shutdown::Write).unwrap();
        net.until("closed the guest's receive half", |net| {
            !net.guest(handle).may_recv()
        });
    }
    let upload: Vec<u8> = (0..UPLOAD).map(|i| (i % 251) as u8).collect();
    let mut sent = 0;
    net.until("took the upload", |net| {
        let socket = net.guest(handle);
        sent += socket.send_slice(&upload[sent..]).unwrap();
        sent == upload.len() && socket.send_queue() == 0
    });
    if closes == Closes::GuestResets {
        net.guest(handle).abort();
        net.step();
    } else {
        net.guest(handle).close();
    }
    if closes == Closes::GuestFirst {
        net.until("took the guest's close", |net| {
            net.guest(handle).state() == tcp::State::FinWait2
        });
        server.shutdown(Shutdown::Write).unwrap();
    }
    net.until("closed both sides", |net| {
        let state = net.guest(handle).state();
        matches!(state, tcp::State::Closed | tcp::State::TimeWait)
    });
    Unread {
        net,
        server,
        filled,
        upload,
    }
}

impl Unread {
    /// Reads the destination's end to its end, and checks that it got the
    /// whole upload, and that the pipe then ended.
    #[track_caller]
    fn passes_whole(mut self) {
        let mut got = Vec::new();
        self.net.until("read to the end", |_| {
            match self.server.read_to_end(&mut got) {
                Ok(_) => true,
                Err(error) if error.kind() == ErrorKind::WouldBlock => false,
                Err(error) => panic!("{error}"),
            }
        });
        assert_eq!(got.len() - self.filled, UPLOAD, "bytes were lost");
        assert!(got[self.filled..] == self.upload, "the bytes changed");
        self.net.until("ended the connection", |net| net.ended);
        assert_eq!(self.net.stack.sockets(), 0);
    }
}

/// Whether the server's end has read to the end.
fn server_ended(net: &mut Net, server: &mut TcpStream) {
    server.set_nonblocking(true).unwrap();
    net.until("closed the server's end", |_| {
        let mut buffer = [0; 64];
        match server.read(&mut buffer) {
            Ok(0) => true,
            Ok(n) => panic!("more bytes: {:?}", &buffer[..n]),
            Err(error) if error.kind() == ErrorKind::WouldBlock => false,
            Err(error) => panic!("{error}"),
        }
    });
}

#[test]
fn bytes_pass_both_ways_unchanged() {
    let (mut net, handle, mut server) = forwarded();
    // More than either side buffers at once, so that the pipe must wait for
    // room.
    let up: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let mut sent = 0;
    let mut got = Vec::new();
    net.until("sent every byte up", |net| {
        if sent < up.len() {
            sent += net.guest(handle).send_slice(&up[sent..]).unwrap();
        }
        server.set_nonblocking(true).unwrap();
        let mut buffer = [0; 8192];
        match server.read(&mut buffer) {
            Ok(n) => got.extend_from_slice(&buffer[..n]),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => panic!("{error}"),
        }
        got.len() == up.len()
    });
    assert!(got == up, "the bytes changed on the way up");

    let down: Vec<u8> = (0..150_000u32).map(|i| (i % 241) as u8).collect();
    let writer = {
        let mut server = server.try_clone().unwrap();
        server.set_nonblocking(false).unwrap();
        let down = down.clone();
        thread::spawn(move || server.write_all(&down).unwrap())
    };
    let got = read_guest(&mut net, handle, down.len());
    writer.join().unwrap();
    assert!(got == down, "the bytes changed on the way down");
}

#[test]
fn a_close_from_the_guest_reaches_the_destination() {
    let (mut net, handle, mut server) = forwarded();
    net.guest(handle).send_slice(b"last words").unwrap();
    net.guest(handle).close();
    assert_eq!(read_server(&mut net, &mut server, 10), b"last words");
    server_ended(&mut net, &mut server);
    // The destination can still answer a half-closed connection, then end
    // it, and the connection ends on both sides.
    server.write_all(b"reply").unwrap();
    assert_eq!(read_guest(&mut net, handle, 5), b"reply");
    drop(server);
    net.until("ended the connection", |net| net.ended);
    assert!(!net.guest(handle).may_recv());
}

#[test]
fn a_close_from_the_destination_reaches_the_guest() {
    let (mut net, handle, mut server) = forwarded();
    server.write_all(b"goodbye").unwrap();
    drop(server);
    assert_eq!(read_guest(&mut net, handle, 7), b"goodbye");
    net.until("closed the guest's receive half", |net| {
        !net.guest(handle).may_recv()
    });
    net.guest(handle).close();
    net.until("ended the connection", |net| net.ended);
}

#[test]
fn an_upload_passes_whole_after_the_destination_closed_first() {
    closed_unread(Closes::DestinationFirst).passes_whole();
}

#[test]
fn an_upload_passes_whole_after_the_guest_closed_first() {
    closed_unread(Closes::GuestFirst).passes_whole();
}

#[test]
fn an_upload_passes_whole_after_the_stack_s_time_wait() {
    let mut unread = closed_unread(Closes::DestinationFirst);
    // The socket leaves TIME-WAIT after 10 seconds, and drops what it holds.
    unread.net.ahead = Duration::from_secs(60);
    unread.net.step();
    unread.passes_whole();
}

#[test]
fn an_upload_passes_whole_after_the_guest_reset_and_its_reply_is_dropped() {
    let mut unread = closed_unread(Closes::GuestResets);
    // The destination reads only once its whole reply has gone, and that is
    // more than its stream and the pipe hold.
    let reply = vec![0; 2 * unread.filled + UPLOAD];
    let mut sent = 0;
    unread.net.until("dropped the reply", |net| {
        match unread.server.write(&reply[sent..]) {
            Ok(n) => sent += n,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => panic!("{error}"),
        }
        let left = net.pipe.as_ref().unwrap().upstream().peek(&mut [0]);
        sent == reply.len() && left.is_err()
    });
    unread.passes_whole();
}

#[test]
fn a_connection_ends_only_once_what_the_guest_sent_is_read() {
    let mut net = Net::new();
    let handle = net.connect();
    net.until("held the SYN", |net| !net.held.is_empty());
    let flow = net.held[0];
    net.stack.release(flow, true, Instant::now());
    net.until("accepted", |net| net.pending.is_some());
    let id = net.pending.unwrap();
    net.stack.close(id);
    net.until("closed the guest's receive half", |net| {
        !net.guest(handle).may_recv()
    });
    net.guest(handle).send_slice(b"last words").unwrap();
    net.guest(handle).close();
    net.until("closed both sides", |net| {
        net.guest(handle).state() == tcp::State::Closed
    });
    let mut buffer = [0; 5];
    for part in [b"last ", b"words"] {
        assert!(!net.stack.ended(id));
        assert_eq!(net.stack.recv(id, &mut buffer), part.len());
        assert_eq!(&buffer, part);
    }
    assert!(net.stack.ended(id));
}

#[test]
fn a_small_write_leaves_before_the_guest_acknowledges_the_last_one() {
    let mut net = Net::new();
    net.connect();
    net.until("held the SYN", |net| !net.held.is_empty());
    let flow = net.held[0];
    net.stack.release(flow, true, Instant::now());
    net.until("accepted", |net| net.pending.is_some());
    let id = net.pending.unwrap();
    // The guest takes no frame from here on, so it acknowledges nothing.
    let now = Instant::now();
    for part in [b"first ten.", b"second ten"] {
        assert_eq!(net.stack.send(id, part), part.len());
        net.stack.poll(now);
        let sent = std::iter::from_fn(|| net.stack.transmit());
        let segments = sent.filter(|frame| frame.ends_with(part)).count();
        assert_eq!(segments, 1, "{}", part.escape_ascii());
    }
}

#[test]
fn a_destination_that_refuses_gets_the_guest_a_reset() {
    let mut net = Net::new();
    let handle = net.connect();
    net.until("held the SYN", |net| !net.held.is_empty());
    // Nothing listens there any longer.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let refused = TcpStream::connect(address).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
    let flow = net.held[0];
    net.stack.release(flow, false, Instant::now());
    net.until("reset the guest", |net| {
        net.guest(handle).state() == tcp::State::Closed
    });
    assert!(net.stack.accept().is_none());
    assert_eq!(net.asked, 1);
}
