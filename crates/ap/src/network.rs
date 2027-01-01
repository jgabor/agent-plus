//! The network process: a process of its own for each run, which runs the
//! guest's network.
//!
//! The process that runs the guest can't make a socket, so it passes the
//! guest's Ethernet frames here, over a socket that `ap run` makes before
//! either process is confined. This process runs the stack from
//! [`netstack`] as the guest's gateway and resolver, and ends each of the
//! guest's TCP connections and UDP flows there. It answers the guest's DNS
//! queries itself, from the run's `NETWORK` rules and its harness's hosts.
//!
//! Every other flow is decided by [`net::proxied`]. A refused connection
//! gets a reset, and a refused datagram is dropped. An allowed one gets a
//! connection of its own to its real destination: the address the guest
//! named, the addresses that `ap run` looks up for a name from the pool,
//! or your host's loopback for [`net::YOUR_HOST`]. The guest's SYN waits
//! until that connection opens, so a destination that refuses looks refused
//! to the guest. The bytes then pass both ways unchanged.
//!
//! A TCP connection that a name decided gets the name check of
//! [`net::NameCheck`] instead. The stack takes it first, and the proxy
//! connects only once the guest's first bytes agree with the name, or the
//! guest has sent nothing for a while. Every later plain HTTP request on it
//! is checked too, and one that disagrees resets the connection.
//!
//! A TCP connection to a host with URL rules gets neither. The proxy
//! connects first, and then reads every request on it, as [`decrypt`]
//! says, decrypting TLS with the run's certificate authority.
//!
//! Before it confines itself, it makes the run's certificate authority, as
//! [`Authority`] says, and sends `ap run` the authority's certificate, in
//! PEM, as the first message on its standard output. The key stays here.
//! It reads the roots in the file that `SSL_CERT_FILE` names then too.
//! `ap run` then sends it the run's hidden secrets on that socket, as
//! [`Injection`] says, and it decrypts TLS to their bound hosts too.
//!
//! Each flow holds a socket of its own, so it raises its limit on open
//! files first, since it can't once confined.
//!
//! It confines itself, and then tells `ap run` that it is ready, before it
//! reads a frame. So no guest starts on a network process that failed while
//! it started. Once confined, it can make IPv4 and IPv6 sockets, unless its
//! rules can reach nothing, but it can't start a process or open a host
//! file. So it can't read your host's resolver configuration either, and
//! asks `ap run` for each lookup instead, over a socket on its standard
//! output. It reports each host it blocks on that socket too, as [`blocked`]
//! says, for `ap run` to print when the run ends, and each decision it
//! makes, as [`decisions`] says, for `ap run` to keep in the run's log. It
//! ends when the other end of its link closes.

mod authority;
pub mod blocked;
mod decisions;
mod decrypt;
mod lookup;
mod proxy;
mod secrets;

pub use authority::{Authority, Leaf};
pub use blocked::{Reports, report};
pub use decisions::{Answer, Asked, Keeper, answer};
pub use decrypt::{Decryption, roots};
pub use lookup::{Lookups, answer_lookups};
pub use proxy::{NoUdp, Proxy};
pub use secrets::{Hidden, Injection, same_host};

use std::collections::hash_map::RandomState;
use std::ffi::{OsString, c_int};
use std::fs::File;
use std::hash::BuildHasher;
use std::io;
use std::net::IpAddr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use agentfile::{Destination, Error, Instruction, Network, Sign};
use guest::net;
use netstack::{Config, Pool, Resolver, Stack};

use blocked::Reporter;

use crate::output;

/// The `argv[0]` that `ap` starts the network process with.
pub const PROGRAM: &str = "ap-network";
const STDIN: c_int = 0;
const STDOUT: c_int = 1;
/// How long a read waits for a frame before the stack's timers run.
const RECEIVE_WAIT: Duration = Duration::from_millis(50);
/// How long a frame for the guest waits for room, before it is dropped,
/// as on a real link.
const SEND_WAIT: Duration = Duration::from_millis(10);

/// A network process that has started, the VMM's end of its link, the end
/// that its lookups come in on, for [`answer_lookups`], and the run's
/// certificate authority, in PEM.
pub struct Started {
    pub process: Child,
    pub link: OwnedFd,
    pub lookups: OwnedFd,
    pub authority: Vec<u8>,
}

/// How long `ap run` and the network process each wait for a message from
/// the other while the network process starts.
const START_WAIT: Duration = Duration::from_secs(10);
/// The longest authority certificate, in PEM, that `ap run` takes.
pub const LONGEST_AUTHORITY: usize = 4096;
/// What the network process sends once it is confined, before it serves the
/// guest.
const READY: &[u8] = b"ready";

/// Divides the harness's hosts from the `NETWORK` rules in the network
/// process's arguments.
const RULES: &str = "--";

/// The network process's arguments for a run of an agent whose harness has
/// `harness` as its hosts, and whose `instructions` have its `NETWORK`
/// lines.
pub fn arguments(harness: &[&str], instructions: &[Instruction]) -> Vec<OsString> {
    let rules = instructions
        .iter()
        .filter(|instruction| instruction.name == "NETWORK")
        .flat_map(|instruction| &instruction.arguments);
    (harness.iter().map(OsString::from))
        .chain([OsString::from(RULES)])
        .chain(rules.map(OsString::from))
        .collect()
}

/// Starts `program`, a build of `ap`, as a run's network process, with the
/// `args` that [`arguments`] made. The link it returns is a socket that
/// keeps message boundaries, for [`crate::boot::boot_linked`]. It returns
/// once the process has sent its authority, been sent `injection`, and said
/// that it is ready. The process starts without a hidden secret's variable,
/// or one that asks Rust for a backtrace, which the process's filter kills
/// it for. Its standard error is a copy of `stderr`. It ends once every copy
/// of the link is closed.
pub fn start(
    program: &Path,
    args: &[OsString],
    injection: &Injection,
    stderr: BorrowedFd,
) -> io::Result<Started> {
    let (mine, theirs) = link()?;
    let (answers, asks) = link()?;
    let mut command = Command::new(program);
    for secret in &injection.secrets {
        command.env_remove(&secret.name);
    }
    command.env_remove("RUST_BACKTRACE");
    command
        .arg0(PROGRAM)
        .args(args)
        .stdin(theirs)
        .stdout(asks)
        .stderr(stderr.try_clone_to_owned()?);
    let process = crate::runs::spawn_past_stops(&mut command)?;
    // The command holds this process's copies of the network process's ends
    // of both sockets, which must close so that its exit reads as an end.
    drop(command);
    set_timeout(answers.as_fd(), libc::SO_RCVTIMEO, START_WAIT)?;
    let authority = receive_authority(answers.as_fd())?;
    injection.send(answers.as_fd())?;
    receive_ready(answers.as_fd())?;
    // The lookups that follow can wait as long as they need.
    set_timeout(answers.as_fd(), libc::SO_RCVTIMEO, Duration::ZERO)?;
    Ok(Started {
        process,
        link: mine,
        lookups: answers,
        authority,
    })
}

/// The first message on `lookups`: the authority's certificate.
fn receive_authority(lookups: BorrowedFd) -> io::Result<Vec<u8>> {
    let mut buffer = vec![0; LONGEST_AUTHORITY + 1];
    let read = secrets::receive(lookups, &mut buffer)?;
    buffer.truncate(read);
    let pem = buffer.starts_with(b"-----BEGIN CERTIFICATE-----")
        && read <= LONGEST_AUTHORITY
        && !buffer.contains(&0);
    match pem {
        true => Ok(buffer),
        false => Err(io::Error::other(
            "the network process sent no certificate authority",
        )),
    }
}

/// Takes the second message on `lookups`, [`READY`]. The socket ends without
/// it when the process exits.
fn receive_ready(lookups: BorrowedFd) -> io::Result<()> {
    let mut buffer = [0; READY.len() + 1];
    let read = secrets::receive(lookups, &mut buffer)?;
    match &buffer[..read] == READY {
        true => Ok(()),
        false => Err(io::Error::other(
            "the network process exited before it was ready",
        )),
    }
}

/// A pair of connected sockets that keep message boundaries, and that a
/// program this process starts doesn't inherit.
#[cfg(target_os = "linux")]
fn link() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors the call writes.
    let made = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    if made != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors are new, and nothing else owns them.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// How many bytes wait in a link on macOS, which refuses a message that
/// doesn't fit at once. By default, two frames fill one.
#[cfg(target_os = "macos")]
const LINK_BUFFER: c_int = 1 << 20;

/// A pair of connected sockets that keep message boundaries, and that a
/// program this process starts doesn't inherit. macOS has no
/// `SOCK_SEQPACKET`, so these are datagram sockets, whose readers ask
/// [`vmm::net::other_end_closed`] for the end.
#[cfg(target_os = "macos")]
fn link() -> io::Result<(OwnedFd, OwnedFd)> {
    let (mine, theirs) = UnixDatagram::pair()?;
    for end in [&mine, &theirs] {
        for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
            set_option(end.as_fd(), option, &LINK_BUFFER)?;
        }
    }
    Ok((mine.into(), theirs.into()))
}

/// The network process's main: its standard input is its link, its
/// standard output is where it asks for lookups, and `args` are the ones
/// [`arguments`] made. It returns the status to exit with.
pub fn main(args: &[OsString]) -> u8 {
    let usage = || {
        output::eprintln("usage: ap-network <harness host>... -- <NETWORK rule>...");
        125
    };
    let Some((network, harness)) = rules(args) else {
        return usage();
    };
    // Its standard output is the socket it reports on.
    let reporter = Rc::new(Reporter::new(STDOUT, network.clone(), harness.clone()));
    // `ap run` starts no network process under rules that `no_pool` refuses.
    let Some(mut resolver) = resolver_for(&network, &harness, Some(Rc::clone(&reporter))) else {
        return usage();
    };
    // SAFETY: standard input and output are the sockets that `start`
    // passed, and nothing else in this process owns them.
    let (link, lookups) = unsafe {
        (
            File::from(OwnedFd::from_raw_fd(STDIN)),
            UnixDatagram::from(OwnedFd::from_raw_fd(STDOUT)),
        )
    };
    // Made before the filter, which has no call for the random source.
    let authority = match Authority::generate(SystemTime::now()) {
        Ok(authority) => authority,
        Err(error) => {
            output::eprintln(format_args!(
                "ap: can't make the run's certificate authority: {error}"
            ));
            return 1;
        }
    };
    if let Err(error) = lookups.send(authority.certificate_pem().as_bytes()) {
        output::eprintln(format_args!(
            "ap: can't send the run's certificate authority: {error}"
        ));
        return 1;
    }
    let injection = (lookups.set_read_timeout(Some(START_WAIT)))
        .and_then(|()| Injection::receive(lookups.as_fd()))
        .and_then(|injection| lookups.set_read_timeout(None).map(|()| injection));
    let injection = match injection {
        Ok(injection) => injection,
        Err(error) => {
            output::eprintln(format_args!(
                "ap: can't take the run's hidden secrets: {error}"
            ));
            return 1;
        }
    };
    let extra = match std::env::var_os("SSL_CERT_FILE") {
        Some(path) if decrypts(&network, &injection) => roots(path.as_ref()),
        _ => Vec::new(),
    };
    // The key lives as long as the process serves.
    let decryption = match Decryption::new(authority, extra) {
        Ok(decryption) => decryption,
        Err(error) => {
            output::eprintln(format_args!("ap: can't set up decryption: {error}"));
            return 1;
        }
    };
    // A report or a question that doesn't fit is lost, rather than hold
    // up the guest's network.
    if let Err(error) = lookups.set_nonblocking(true) {
        output::eprintln(format_args!(
            "ap: can't set up the network process: {error}"
        ));
        return 1;
    }
    share::raise_descriptor_limit();
    let mut stack = stack();
    // macOS has no profile for a process that connects out, and the proxy
    // opens no socket there. So a run that opens only its harness's hosts
    // can't reach them yet, and one that opens more doesn't start.
    let harness_alone = cfg!(target_os = "macos") && allows_nothing(&network);
    // A proxy that can reach nothing asks for no lookups, so it needs no
    // socket but its link.
    let (mut proxy, confined) = match reaches_nothing(&network, &harness) {
        true => (
            Proxy::refusing().reporting(Rc::clone(&reporter)),
            confine(link.as_fd()),
        ),
        false => (
            (Proxy::new(network, harness, lookups))
                .decrypting(decryption)
                .injecting(injection)
                .reporting(Rc::clone(&reporter)),
            match harness_alone {
                true => {
                    output::eprintln("ap: the harness can't reach its own hosts on macOS yet");
                    confine(link.as_fd())
                }
                false => confine_connecting(link.as_fd()),
            },
        ),
    };
    let served = confined
        .and_then(|()| reporter.send(READY))
        .and_then(|()| proxy.serve(&link, &mut stack, &mut resolver));
    match served {
        Ok(()) => 0,
        Err(error) => {
            output::eprintln(format_args!("ap: the network process stopped: {error}"));
            1
        }
    }
}

/// Whether a network process with the `args` that [`arguments`] made asks
/// for lookups, because its rules can reach something.
pub fn asks(args: &[OsString]) -> bool {
    rules(args).is_some_and(|(network, harness)| !reaches_nothing(&network, &harness))
}

/// Whether `network`, with `harness` as the harness's hosts, can allow no
/// connection at all.
fn reaches_nothing(network: &Network, harness: &[String]) -> bool {
    let hosts: Vec<&str> = harness.iter().map(String::as_str).collect();
    allows_nothing(network)
        && hosts
            .iter()
            .all(|host| !::net::could_allow(network, &hosts, host))
}

/// Whether `network` allows no connection, except to the harness's hosts.
fn allows_nothing(network: &Network) -> bool {
    network.default == Sign::Deny && network.rules.iter().all(|rule| rule.sign == Sign::Deny)
}

/// Whether the proxy may decrypt TLS under `network`, with the hidden
/// secrets of `injection`: to a host with URL rules, a hidden secret's bound
/// host, or a host under a `+` rule with a narrower `-` rule beneath it,
/// which needs a `+` host rule and a `-` host rule.
fn decrypts(network: &Network, injection: &Injection) -> bool {
    let has = |sign| {
        (network.rules.iter())
            .any(|rule| rule.sign == sign && matches!(rule.destination, Destination::Host { .. }))
    };
    let url =
        (network.rules.iter()).any(|rule| matches!(rule.destination, Destination::Url { .. }));
    !injection.secrets.is_empty() || url || has(Sign::Allow) && has(Sign::Deny)
}

/// The guest's gateway, with a seed from the system's random source, which
/// it must draw before the filter.
pub fn stack() -> Stack {
    Stack::new(config(RandomState::new().hash_one(0)))
}

/// The guest's gateway, at the addresses the guest's init gives it, with
/// `seed`.
pub fn config(seed: u64) -> Config {
    Config {
        mac: net::GATEWAY_MAC,
        ipv4: (net::IPV4_GATEWAY, net::IPV4_PREFIX),
        ipv6: (net::IPV6_GATEWAY, net::IPV6_PREFIX),
        seed,
    }
}

/// The rules and the harness's hosts in the `args` that [`arguments`]
/// made, or `None` if they don't read.
fn rules(args: &[OsString]) -> Option<(Network, Vec<String>)> {
    let args: Vec<&str> = (args.iter().map(|arg| arg.to_str())).collect::<Option<_>>()?;
    let at = args.iter().position(|arg| *arg == RULES)?;
    let harness: Vec<String> = args[..at].iter().map(|host| host.to_string()).collect();
    let lines: Vec<Instruction> = (1..)
        .zip(&args[at + 1..])
        .map(|(line, rule)| Instruction {
            line,
            name: "NETWORK".to_owned(),
            arguments: vec![rule.to_string()],
            text: None,
        })
        .collect();
    let network = Network::read(&lines).ok()?;
    Some((network, harness))
}

/// The error of the `+` IP rule in `instructions` that, with those before
/// it, leaves the guest's resolver no pool. A line that doesn't read is left
/// out, as its error is its own.
pub fn no_pool(instructions: &[Instruction]) -> Option<Error> {
    let (lines, allowed): (Vec<&Instruction>, Vec<_>) = (instructions.iter())
        .filter(|instruction| instruction.name == "NETWORK")
        .filter_map(|line| Some((line, Network::read(std::slice::from_ref(line)).ok()?)))
        .flat_map(|(line, read)| (blocks(&read, Sign::Allow).into_iter()).map(move |it| (line, it)))
        .unzip();
    // Another rule never frees a block, so a search finds the first count of
    // rules that leaves no pool, however many rules there are.
    let counts: Vec<usize> = (1..=allowed.len()).collect();
    let first = counts.partition_point(|&count| pool(&allowed[..count], &[]).is_some());
    let line = lines.get(first)?;
    let message = format!(
        "`{}` leaves no private `/16` for the resolver's pool, which can't overlap a `+` IP rule",
        line.arguments[0]
    );
    Some(Error::new(line.line, message))
}

/// The block of each IP rule in `network` with `sign`.
fn blocks(network: &Network, sign: Sign) -> Vec<(IpAddr, u8)> {
    (network.rules.iter())
        .filter(|rule| rule.sign == sign)
        .filter_map(|rule| match rule.destination {
            Destination::Address {
                network, prefix, ..
            } => Some((network, prefix)),
            _ => None,
        })
        .collect()
}

/// The resolver's pool, beside the guest's link, under `+` IP rules for the
/// blocks in `allowed` and `-` ones for those in `denied`.
fn pool(allowed: &[(IpAddr, u8)], denied: &[(IpAddr, u8)]) -> Option<Pool> {
    Pool::choose((net::IPV4_GATEWAY, net::IPV4_PREFIX), allowed, denied)
}

/// The guest's resolver, at the gateway's addresses, for the `args` that
/// [`arguments`] made. It answers a name that the rules, the default, or a
/// harness host could allow, from a pool that overlaps neither a `+` IP
/// rule nor the guest's link, and a `-` IP rule only when it has to. `None`
/// when `args` can't be read, or have rules that [`no_pool`] refuses.
pub fn resolver(args: &[OsString]) -> Option<Resolver> {
    let (network, harness) = rules(args)?;
    resolver_for(&network, &harness, None)
}

/// The resolver that [`resolver`] makes, which reports each name it
/// doesn't answer to `reporter`.
fn resolver_for(
    network: &Network,
    harness: &[String],
    reporter: Option<Rc<Reporter>>,
) -> Option<Resolver> {
    let pool = pool(&blocks(network, Sign::Allow), &blocks(network, Sign::Deny))?;
    let at = [net::IPV4_GATEWAY.into(), net::IPV6_GATEWAY.into()];
    let network = network.clone();
    let harness = harness.to_vec();
    Some(Resolver::new(&at, pool, move |name| {
        let harness: Vec<&str> = harness.iter().map(String::as_str).collect();
        let allows = ::net::could_allow(&network, &harness, name);
        if let (false, Some(reporter)) = (allows, &reporter) {
            reporter.report(::net::Blocked::Lookup(name.to_owned()));
        }
        allows
    }))
}

/// Confines this process for the rest of its life, as the network process
/// on `link`, which can't make a socket. It sets the link's timeouts first,
/// which it can't once confined.
pub fn confine(link: BorrowedFd) -> io::Result<()> {
    set_timeouts(link)?;
    vmm::confine::confine_network(link.as_raw_fd())
}

/// Confines this process as [`confine`] does, except that it can make IPv4
/// and IPv6 sockets, and connect out on them.
pub fn confine_connecting(link: BorrowedFd) -> io::Result<()> {
    set_timeouts(link)?;
    vmm::confine::confine_network_connecting(link.as_raw_fd())
}

/// Passes frames between `link` and `stack` until the link's other end
/// closes. `resolver` answers the guest's queries, and every other flow the
/// guest opens is refused.
pub fn serve(link: &File, stack: &mut Stack, resolver: &mut Resolver) -> io::Result<()> {
    Proxy::refusing().serve(link, stack, resolver)
}

fn set_timeouts(link: BorrowedFd) -> io::Result<()> {
    set_timeout(link, libc::SO_RCVTIMEO, RECEIVE_WAIT)?;
    set_timeout(link, libc::SO_SNDTIMEO, SEND_WAIT)
}

fn set_timeout(socket: BorrowedFd, option: c_int, wait: Duration) -> io::Result<()> {
    let timeout = libc::timeval {
        tv_sec: wait.as_secs() as _,
        tv_usec: wait.subsec_micros() as _,
    };
    set_option(socket, option, &timeout)
}

/// Sets the socket-level option `option` of `socket` to `value`.
fn set_option<T>(socket: BorrowedFd, option: c_int, value: &T) -> io::Result<()> {
    // SAFETY: `value` is a `T`, which outlives the call, and the kernel
    // reads no more than its size.
    let set = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&raw const *value).cast(),
            size_of::<T>() as libc::socklen_t,
        )
    };
    match set {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    /// `NETWORK` rules that deny every block the resolver's pool can be in.
    pub(super) const PRIVATE_BLOCKS_DENIED: [&str; 5] = [
        "-10.0.0.0/8",
        "-172.16.0.0/12",
        "-192.168.0.0/16",
        "-100.64.0.0/10",
        "-198.18.0.0/15",
    ];

    /// The address that `resolver` answers an `A` query for `example.com`
    /// with.
    pub(super) fn example_com(resolver: &mut Resolver) -> Ipv4Addr {
        let query = b"\x12\x34\x01\0\0\x01\0\0\0\0\0\0\x07example\x03com\0\0\x01\0\x01";
        let answer = resolver.answer(query).unwrap();
        Ipv4Addr::from(*answer.last_chunk::<4>().unwrap())
    }

    fn decrypts_under(lines: &str) -> bool {
        let instructions = agentfile::parse(&format!("AGENT claude\n{lines}")).unwrap();
        let network = Network::read(&instructions).unwrap();
        decrypts(&network, &Injection::default())
    }

    #[test]
    fn the_roots_of_ssl_cert_file_are_read_where_the_proxy_decrypts() {
        assert!(decrypts_under("NETWORK -\nNETWORK +https://github.com/x\n"));
        assert!(decrypts_under(
            "NETWORK -\nNETWORK +github.com\nNETWORK -gist.github.com\n"
        ));
        assert!(!decrypts_under("NETWORK -\nNETWORK +github.com\n"));
        assert!(!decrypts_under("NETWORK +\nNETWORK -gist.github.com\n"));
    }

    #[test]
    fn a_name_gets_an_address_when_minus_rules_cover_every_private_block() {
        let args = ["--", "+"].into_iter().chain(PRIVATE_BLOCKS_DENIED);
        let args: Vec<OsString> = args.map(Into::into).collect();
        let mut resolver = resolver(&args).unwrap();
        let address = example_com(&mut resolver);
        assert_eq!(resolver.name_of(address), Some("example.com"));
    }

    /// What the network process's panic says.
    const PANIC: &str = "a confined network process panicked";

    /// The processes that [`a_network_process_panics_under_rust_backtrace`]
    /// starts. They run before the test harness, so that each is its
    /// process's only thread, as `ap run` and its network process are when
    /// one starts the other.
    #[used]
    #[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
    #[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
    static PANICKING_PROCESS: extern "C" fn() = panicking_process;

    extern "C" fn panicking_process() {
        if vmm::confine::panics_with(PANIC) {
            vmm::confine::own_process(|| match vmm::confine::started_as(PROGRAM) {
                true => panicking_network(),
                false => starting_network(),
            });
        }
    }

    /// Starts this program as `ap run` starts its network process, and
    /// returns the status that process exits with, or 128 and the signal
    /// that killed it, as a shell says.
    fn starting_network() -> c_int {
        let program = std::env::current_exe().unwrap();
        let injection = Injection::default();
        let mut started = start(&program, &[], &injection, output::stderr().as_fd()).unwrap();
        vmm::confine::shell_status(started.process.wait().unwrap())
    }

    /// Does what the network process does before it serves the guest, and
    /// panics.
    fn panicking_network() -> c_int {
        // SAFETY: standard output is the socket that `start` passed, and
        // nothing else in this process owns it.
        let lookups = unsafe { UnixDatagram::from(OwnedFd::from_raw_fd(STDOUT)) };
        let pem = b"-----BEGIN CERTIFICATE-----\n";
        lookups.send(pem).unwrap();
        Injection::receive(lookups.as_fd()).unwrap();
        let (network, harness) = rules(&[RULES.into()]).unwrap();
        let reporter = Reporter::new(STDOUT, network, harness);
        // SAFETY: standard input is the link that `start` passed.
        confine(unsafe { BorrowedFd::borrow_raw(STDIN) }).unwrap();
        reporter.send(READY).unwrap();
        vmm::confine::panic_status(PANIC)
    }

    /// A backtrace makes calls that the network process's filter kills it
    /// for, such as one that opens this program's file. This starts this
    /// program again, with `RUST_BACKTRACE` set, and that process starts a
    /// network process as `ap run` does, which confines itself and panics.
    #[test]
    fn a_network_process_panics_under_rust_backtrace() {
        vmm::confine::check_panic(PANIC, true);
    }

    /// Why `ap run` can't start `program` with `args` as its network
    /// process.
    fn refusal(program: &str, args: &[&str], injection: &Injection) -> io::Error {
        let args: Vec<_> = args.iter().map(OsString::from).collect();
        let started = start(
            Path::new(program),
            &args,
            injection,
            output::stderr().as_fd(),
        );
        started.err().expect("the network process started")
    }

    #[test]
    fn a_network_process_that_exits_before_its_authority_fails_the_start() {
        let error = refusal("/bin/sh", &["-c", "exit 1"], &Injection::default());
        assert_eq!(
            error.to_string(),
            "the network process sent no certificate authority"
        );
    }

    /// The injection is far larger than a socket's buffer, so the send waits
    /// for a process that never reads it.
    #[test]
    fn a_network_process_that_exits_before_the_secrets_fails_the_start() {
        let injection = Injection {
            headers: vec!["x".repeat(16 << 20)],
            ..Injection::default()
        };
        let sends_authority = ["-c", "echo -----BEGIN CERTIFICATE-----"];
        let error = refusal("/bin/sh", &sends_authority, &injection);
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ),
            "{error}"
        );
    }

    /// The process reads both messages of the injection: its length, then
    /// its bytes.
    #[test]
    fn a_network_process_that_exits_after_the_secrets_fails_the_start() {
        let script = "echo -----BEGIN CERTIFICATE-----; dd bs=16384 count=2 <&1 >/dev/null 2>&1";
        let error = refusal("/bin/sh", &["-c", script], &Injection::default());
        assert_eq!(
            error.to_string(),
            "the network process exited before it was ready"
        );
    }
}
