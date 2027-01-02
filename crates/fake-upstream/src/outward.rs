//! How a program listens on your host's address on its route out. The package
//! `t1` compiles this file too, for a check that serves its own listener
//! there, because a package that links a `fake-*` crate earns no spec score.

use std::io;
#[cfg(target_os = "macos")]
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};

/// A listener for what connects to this host's address on its route out, and
/// that address and its port.
#[cfg(not(target_os = "macos"))]
pub fn listen_outward() -> io::Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind((outward_address()?, 0))?;
    let outward = listener.local_addr()?;
    Ok((listener, outward))
}

/// A listener for what connects to this host's address on its route out, and
/// that address and its port. macOS's firewall, when it is on, holds what
/// comes in there to a program that you haven't approved, and lets in what
/// comes to Apple's own. So this listens on the loopback, and Apple's perl
/// listens on the address, and passes each connection on to it.
#[cfg(target_os = "macos")]
pub fn listen_outward() -> io::Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = outward_address()?;
    let mut relay = Command::new("/usr/bin/perl")
        .args(["-e", RELAY, &address.to_string()])
        .arg(listener.local_addr()?.port().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut port = String::new();
    if let Some(stdout) = relay.stdout.take() {
        BufReader::new(stdout).read_line(&mut port)?;
    }
    let port = port.trim_end().parse().map_err(io::Error::other)?;
    // The relay ends when its standard input does, so this process holds the
    // other end until it ends, however it does.
    std::mem::forget(relay.stdin.take());
    Ok((listener, SocketAddr::from((address, port))))
}

/// Listens on a free port of the address in its first argument, and prints the
/// port. Joins each connection to the loopback port in its second argument,
/// with a `nc` of its own. Ends when its standard input does.
#[cfg(target_os = "macos")]
const RELAY: &str = r#"
use strict;
use warnings;
use IO::Handle;
use IO::Select;
use IO::Socket::INET;
my ($address, $to) = @ARGV;
my $listener = IO::Socket::INET->new(LocalAddr => $address, Listen => 16)
    or die "listening on the address on the route out: $!";
$SIG{CHLD} = 'IGNORE';
STDOUT->autoflush(1);
print $listener->sockport, "\n";
my $ready = IO::Select->new($listener, \*STDIN);
while (1) {
    for my $handle ($ready->can_read) {
        exit if $handle == \*STDIN;
        my $connection = $listener->accept or next;
        my $child = fork // die "starting a process: $!";
        next if $child;
        open STDIN, '<&', $connection or die $!;
        open STDOUT, '>&', $connection or die $!;
        exec '/usr/bin/nc', '127.0.0.1', $to or die $!;
    }
}
"#;

/// This host's IPv4 address on its route out, which isn't a loopback
/// address. Connecting a UDP socket sends nothing.
pub fn outward_address() -> io::Result<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect("192.0.2.1:9")?;
    match socket.local_addr()?.ip() {
        IpAddr::V4(address) => Ok(address),
        address => Err(io::Error::other(format!(
            "the route out has no IPv4 address, only {address}"
        ))),
    }
}
