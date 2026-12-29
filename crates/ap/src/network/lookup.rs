//! The lookups that `ap run` makes for the network process, which can't
//! read your host's resolver configuration once it is confined. `ap run`
//! looks each name up through the host's own resolver at the time it is
//! asked, so a run follows the host when it changes networks. On Linux,
//! `ap run` is linked with musl, whose resolver reads `/etc/hosts` and asks
//! the servers in `/etc/resolv.conf`. It can't load the modules that
//! `/etc/nsswitch.conf` names, such as mDNS's. On a Mac, the C library asks
//! the system's resolver, `mDNSResponder`, which has mDNS's names too.
//!
//! Each question is one message: `?`, an id of four bytes, then the name.
//! Each answer is one message: the question's id, then each address, as a
//! byte for its family, 4 or 6, plus [`YOURS`] for one of your host's own
//! addresses, and its bytes. `ap run` lists your host's addresses as it
//! answers, since the network process can't. A name that doesn't resolve
//! gets no addresses. The same socket carries the network process's
//! reports of what it blocked, which [`super::blocked`] reads.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixDatagram;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::blocked::{Reports, TAG};
use super::decisions::Keeper;

/// The longest name a question holds.
const LONGEST_NAME: usize = 253;
/// The threads that answer at once.
const WORKERS: usize = 4;
/// The questions that wait for a thread to answer them, far more than the
/// network process has waiting at once.
const WAITING: usize = 1024;
/// The most addresses an answer holds.
const MOST_ADDRESSES: usize = 16;
/// The longest answer.
pub(super) const LONGEST: usize = 4 + MOST_ADDRESSES * 17;
/// The longest message the network process sends: a question, or a
/// report.
const LONGEST_SENT: usize = 512;
/// The first byte of a question.
const QUESTION: u8 = b'?';
/// What an address's family byte adds for one of your host's own
/// addresses, as [`net::of_your_host`] says.
const YOURS: u8 = 0x80;

/// Answers the network process's questions on `socket`, the
/// [`super::Started::lookups`] of its start, until the network process
/// ends, and keeps its reports: its decisions in `keeper`, if there is one,
/// and the hosts it blocked. It answers none unless `answers`, for a
/// network process whose rules can reach nothing, which never asks. One
/// thread reads, so reports never wait for a lookup. A few threads answer
/// at once, each one question at a time, so a slow name doesn't hold up the
/// others, and the network process can't make `ap run` start more. The rest
/// wait their turn, up to [`WAITING`] of them. A question past those goes
/// unanswered.
pub fn answer_lookups(socket: OwnedFd, answers: bool, mut keeper: Option<Keeper>) -> Lookups {
    let socket = Arc::new(UnixDatagram::from(socket));
    let reports = Arc::new(Mutex::new(Reports::default()));
    let (running, ended) = mpsc::channel::<()>();
    let (questions, asked) = mpsc::sync_channel::<(u32, String)>(WAITING);
    let asked = Arc::new(Mutex::new(asked));
    for _ in 0..WORKERS {
        let socket = Arc::clone(&socket);
        let asked = Arc::clone(&asked);
        let started = thread::Builder::new().spawn(move || {
            loop {
                let next = asked.lock().map(|asked| asked.recv());
                let Ok(Ok((id, name))) = next else { break };
                let found = look_up(&name);
                let yours = match found.is_empty() {
                    true => Ok(Vec::new()),
                    false => yours(),
                };
                let _ = socket.send(&write_answer(id, &found, &yours));
            }
        });
        // With no thread to answer, a connection to a name fails, as it
        // would with no resolver.
        drop(started);
    }
    let read = Arc::clone(&reports);
    let started = thread::Builder::new().spawn(move || {
        let mut buffer = [0; LONGEST_SENT + 1];
        loop {
            let len = match socket.recv(&mut buffer) {
                Ok(0) => break,
                Ok(len) => len,
                // The network process ended with an answer unread. The
                // reports it sent before it are still to read.
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => continue,
                Err(_) => break,
            };
            let message = &buffer[..len];
            if message.first() == Some(&TAG) {
                let decision = keeper.as_mut().is_some_and(|keeper| keeper.take(message));
                if decision {
                    continue;
                }
                if let Ok(mut reports) = read.lock() {
                    reports.take(message);
                }
            } else if let (true, Some(question)) = (answers, read_question(message)) {
                let _ = questions.try_send(question);
            }
        }
        drop(running);
    });
    drop(started);
    Lookups { reports, ended }
}

/// The network process's lookups, which [`answer_lookups`] answers.
pub struct Lookups {
    reports: Arc<Mutex<Reports>>,
    /// Disconnects once the thread that reads has ended.
    ended: mpsc::Receiver<()>,
}

impl Lookups {
    /// What the network process reported, once it has ended, or `wait`
    /// has passed.
    pub fn reports(self, wait: Duration) -> Reports {
        // Nothing is ever sent, so this returns once the thread that reads
        // drops its sender, or the wait ends.
        let _ = self.ended.recv_timeout(wait);
        std::mem::take(
            &mut *self
                .reports
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }
}

/// The addresses your host's resolver has for `name`, as [`keep`] chooses
/// them.
fn look_up(name: &str) -> Vec<IpAddr> {
    let found = (name, 0).to_socket_addrs().into_iter().flatten();
    keep(found.map(|address| address.ip()))
}

/// The addresses of `found` that an answer holds, in its order, each once.
/// Neither family takes the half of an answer that the other can fill, so
/// one that doesn't answer can't hide the other.
fn keep(found: impl Iterator<Item = IpAddr>) -> Vec<IpAddr> {
    let mut kept: Vec<IpAddr> = Vec::new();
    for address in found {
        if !kept.contains(&address) {
            kept.push(address);
        }
    }
    let ipv6 = kept.iter().filter(|address| address.is_ipv6()).count();
    let ipv4 = kept.len() - ipv6;
    let beside = |other: usize| MOST_ADDRESSES - other.min(MOST_ADDRESSES / 2);
    let (mut ipv6_left, mut ipv4_left) = (beside(ipv4), beside(ipv6));
    kept.retain(|address| {
        let left = match address {
            IpAddr::V6(_) => &mut ipv6_left,
            IpAddr::V4(_) => &mut ipv4_left,
        };
        let fits = *left > 0;
        *left = left.saturating_sub(1);
        fits
    });
    kept
}

/// Your host's own addresses: each address on one of its interfaces, as
/// they are now.
fn yours() -> io::Result<Vec<IpAddr>> {
    let mut first: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: the call writes the list it makes to `first`.
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut found = Vec::new();
    let mut at = first;
    while !at.is_null() {
        // SAFETY: each entry of the list lives until `freeifaddrs`.
        let entry = unsafe { &*at };
        let address = entry.ifa_addr;
        // SAFETY: a socket address that isn't null starts with its family.
        let family = (!address.is_null()).then(|| i32::from(unsafe { (*address).sa_family }));
        match family {
            Some(libc::AF_INET) => {
                // SAFETY: a socket address of family `AF_INET` is a
                // `sockaddr_in`.
                let v4 = unsafe { address.cast::<libc::sockaddr_in>().read_unaligned() };
                found.push(Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr)).into());
            }
            Some(libc::AF_INET6) => {
                // SAFETY: a socket address of family `AF_INET6` is a
                // `sockaddr_in6`.
                let v6 = unsafe { address.cast::<libc::sockaddr_in6>().read_unaligned() };
                found.push(Ipv6Addr::from(v6.sin6_addr.s6_addr).into());
            }
            _ => {}
        }
        at = entry.ifa_next;
    }
    // SAFETY: `first` is the list the call made, freed once.
    unsafe { libc::freeifaddrs(first) };
    Ok(found)
}

pub(super) fn write_question(id: u32, name: &str) -> Option<Vec<u8>> {
    (name.len() <= LONGEST_NAME)
        .then(|| [&[QUESTION][..], &id.to_be_bytes(), name.as_bytes()].concat())
}

fn read_question(message: &[u8]) -> Option<(u32, String)> {
    let (id, name) = message.strip_prefix(&[QUESTION])?.split_at_checked(4)?;
    let name = std::str::from_utf8(name).ok()?;
    (name.len() <= LONGEST_NAME && !name.is_empty())
        .then(|| (u32::from_be_bytes(id.try_into().unwrap()), name.to_owned()))
}

/// The answer `id` with `addresses`, each marked as your host's if it is
/// one of `yours`, or if listing `yours` failed.
fn write_answer(id: u32, addresses: &[IpAddr], yours: &io::Result<Vec<IpAddr>>) -> Vec<u8> {
    let mut message = id.to_be_bytes().to_vec();
    for &address in addresses.iter().take(MOST_ADDRESSES) {
        // An address that may be your host's counts as one.
        let mark = match yours {
            Ok(yours) if !net::of_your_host(address, yours) => 0,
            _ => YOURS,
        };
        match address {
            IpAddr::V4(v4) => {
                message.push(4 | mark);
                message.extend(v4.octets());
            }
            IpAddr::V6(v6) => {
                message.push(6 | mark);
                message.extend(v6.octets());
            }
        }
    }
    message
}

/// The id and the addresses of an answer, each with whether it is one of
/// your host's own.
pub(super) type Answer = (u32, Vec<(IpAddr, bool)>);

pub(super) fn read_answer(message: &[u8]) -> Option<Answer> {
    let (id, mut rest) = message.split_at_checked(4)?;
    let mut addresses = Vec::new();
    while let Some((&family, after)) = rest.split_first() {
        let (address, after) = match family & !YOURS {
            4 => {
                let (bytes, after) = after.split_at_checked(4)?;
                let bytes: [u8; 4] = bytes.try_into().ok()?;
                (IpAddr::V4(Ipv4Addr::from(bytes)), after)
            }
            6 => {
                let (bytes, after) = after.split_at_checked(16)?;
                let bytes: [u8; 16] = bytes.try_into().ok()?;
                (IpAddr::V6(Ipv6Addr::from(bytes)), after)
            }
            _ => return None,
        };
        addresses.push((address, family & YOURS != 0));
        rest = after;
    }
    Some((u32::from_be_bytes(id.try_into().unwrap()), addresses))
}

/// The network process's side: it asks, and takes answers as they come.
pub(super) struct Asker {
    socket: UnixDatagram,
    next: u32,
}

impl Asker {
    pub(super) fn new(socket: UnixDatagram) -> Asker {
        Asker { socket, next: 0 }
    }

    pub(super) fn fd(&self) -> i32 {
        self.socket.as_raw_fd()
    }

    /// Asks for `name`, and returns the id its answer will carry.
    pub(super) fn ask(&mut self, name: &str) -> io::Result<u32> {
        let id = self.next;
        self.next = self.next.wrapping_add(1);
        let question = write_question(id, name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "name too long"))?;
        super::proxy::send(self.socket.as_raw_fd(), &question)?;
        Ok(id)
    }

    /// The next answer, if one has come. Once `ap run` has ended, it is an
    /// error of the kind [`io::ErrorKind::UnexpectedEof`].
    pub(super) fn answer(&mut self) -> io::Result<Option<Answer>> {
        let mut buffer = [0; LONGEST];
        match super::proxy::recv(self.socket.as_raw_fd(), &mut buffer)? {
            None => Ok(None),
            Some(0) => Err(io::ErrorKind::UnexpectedEof.into()),
            Some(len) => Ok(read_answer(&buffer[..len])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_and_an_answer_read_back() {
        let question = write_question(7, "api.anthropic.com").unwrap();
        assert_eq!(
            read_question(&question),
            Some((7, "api.anthropic.com".to_owned()))
        );
        assert_eq!(write_question(1, &"a".repeat(254)), None);
        assert_eq!(read_question(b"?\0\0\0\x01"), None);
        assert_eq!(read_question(b"\0\0\0\x01example.com"), None);
        let addresses: Vec<IpAddr> =
            vec!["192.0.2.1".parse().unwrap(), "2001:db8::1".parse().unwrap()];
        // Each address says whether it is your host's own.
        assert_eq!(
            read_answer(&write_answer(9, &addresses, &Ok(addresses[1..].to_vec()))),
            Some((9, vec![(addresses[0], false), (addresses[1], true)]))
        );
        assert_eq!(
            read_answer(&write_answer(8, &addresses, &Ok(Vec::new()))),
            Some((8, vec![(addresses[0], false), (addresses[1], false)]))
        );
        assert_eq!(
            read_answer(&write_answer(3, &[], &Ok(Vec::new()))),
            Some((3, vec![]))
        );
        assert_eq!(read_answer(&[0, 0, 0, 1, 4, 1, 2]), None);
        assert_eq!(read_answer(&[0, 0, 0, 1, 5]), None);
    }

    // spec(NETWORK): When `ap` can't list your host's addresses, it counts each address that a name resolves to as one of them.
    #[test]
    fn where_your_host_s_addresses_can_t_be_listed_each_answered_one_is_yours() {
        let addresses: Vec<IpAddr> = vec![
            "93.184.215.14".parse().unwrap(),
            "2606:4700::1111".parse().unwrap(),
        ];
        let failed = Err(io::Error::other("no list"));
        assert_eq!(
            read_answer(&write_answer(7, &addresses, &failed)),
            Some((7, vec![(addresses[0], true), (addresses[1], true)]))
        );
    }

    // spec(NETWORK): The local addresses are those that IANA's special-purpose address registries mark as not globally reachable, multicast addresses, and each address on one of your host's own interfaces at the time of the connection.
    #[test]
    fn your_host_s_addresses_include_its_loopback() {
        let yours = yours().unwrap();
        let loopback = Ipv4Addr::LOCALHOST.into();
        assert!(yours.contains(&loopback), "{yours:?}");
        // Where IPv6 is on, its loopback is listed too.
        if std::net::UdpSocket::bind("[::1]:0").is_ok() {
            assert!(yours.contains(&Ipv6Addr::LOCALHOST.into()), "{yours:?}");
        }
    }

    /// Asks `localhost` on a link to [`answer_lookups`], reports a host,
    /// and returns whether an answer came, and the reports.
    #[cfg(target_os = "linux")]
    fn ask_and_report(answers: bool) -> (bool, Reports) {
        let (mine, theirs) = super::super::link().unwrap();
        let lookups = answer_lookups(theirs, answers, None);
        let mine = UnixDatagram::from(mine);
        mine.send(&write_question(1, "localhost").unwrap()).unwrap();
        mine.send(b"!lookup example.com").unwrap();
        mine.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buffer = [0; LONGEST];
        let answered = mine.recv(&mut buffer).is_ok();
        drop(mine);
        (answered, lookups.reports(Duration::from_secs(5)))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_network_that_reaches_nothing_gets_no_lookups() {
        let (answered, reports) = ask_and_report(true);
        assert!(answered);
        assert_eq!(reports.blocked.len(), 1, "{reports:?}");
        // A network process that can reach nothing never asks, so a
        // question from it can't carry anything out through your resolver.
        let (answered, reports) = ask_and_report(false);
        assert!(!answered);
        assert_eq!(reports.blocked.len(), 1, "{reports:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_decision_the_network_process_reports_reaches_the_run_s_log() {
        let args: Vec<std::ffi::OsString> =
            ["--", "-", "+host.ap.internal"].map(Into::into).to_vec();
        let (network, harness) = super::super::rules(&args).unwrap();
        let (mine, theirs) = super::super::link().unwrap();
        let reporter = super::super::blocked::Reporter::new(mine.as_raw_fd(), network, harness);
        let path = std::env::temp_dir().join(format!("ap-lookup-log-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let log = std::fs::File::options()
            .create_new(true)
            .read(true)
            .append(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        let keeper = Keeper::new(
            &args,
            crate::runs::Log::new(log.try_clone().unwrap()).unwrap(),
        );
        let lookups = answer_lookups(theirs, true, Some(keeper));
        let loopback = net::Connection {
            name: Some("host.ap.internal"),
            address: "127.0.0.1".parse().unwrap(),
            port: 8080,
            request: None,
            on_your_host: false,
        };
        reporter.decided(true, &loopback);
        reporter.report(net::Blocked::Lookup("denied.example".to_owned()));
        // A lookup of the name's other records is the same decision.
        reporter.report(net::Blocked::Lookup("denied.example".to_owned()));
        // Once another decision comes between, it is a new one.
        reporter.decided(true, &loopback);
        reporter.report(net::Blocked::Lookup("denied.example".to_owned()));
        drop((reporter, mine));
        let reports = lookups.reports(Duration::from_secs(5));
        // The host it blocked is still reported.
        assert_eq!(reports.blocked.len(), 1, "{reports:?}");
        assert_eq!(
            super::super::decisions::tests::lines(log),
            [
                "allow  host.ap.internal:8080  NETWORK +host.ap.internal",
                "deny   denied.example  the default",
                "allow  host.ap.internal:8080  NETWORK +host.ap.internal",
                "deny   denied.example  the default",
            ]
        );
    }

    // spec(NETWORK): When a name has more than 16 addresses, the proxy uses only the first 16, but with the first 8 of each family among them, or all that a family with fewer has.
    #[test]
    fn an_answer_has_room_for_both_families() {
        type Runs<'a> = &'a [(u8, std::ops::RangeInclusive<u8>)];
        // Each run is a family, 6 or 4, and the last parts of its addresses.
        let addresses = |runs: Runs| -> Vec<IpAddr> {
            let run = |(family, parts): &(u8, std::ops::RangeInclusive<u8>)| {
                let prefix = if *family == 6 {
                    "2001:db8::"
                } else {
                    "192.0.2."
                };
                (parts.clone()).map(move |part| format!("{prefix}{part}").parse().unwrap())
            };
            runs.iter().flat_map(run).collect()
        };
        // What the network process reads when the resolver gives `found`.
        let answered = |found: Runs, expected: Runs| {
            let kept = keep(addresses(found).into_iter());
            let message = write_answer(1, &kept, &Ok(Vec::new()));
            assert!(message.len() <= LONGEST, "{found:?}");
            let (_, answer) = read_answer(&message).unwrap();
            let answer: Vec<IpAddr> = answer.into_iter().map(|(address, _)| address).collect();
            assert_eq!(answer, addresses(expected), "{found:?}");
        };
        answered(&[(6, 1..=16), (4, 1..=1)], &[(6, 1..=15), (4, 1..=1)]);
        answered(&[(4, 1..=20), (6, 1..=3)], &[(4, 1..=13), (6, 1..=3)]);
        answered(&[(6, 1..=20), (4, 1..=20)], &[(6, 1..=8), (4, 1..=8)]);
        // A family that has no other, or leaves it enough, loses nothing.
        answered(&[(6, 1..=20)], &[(6, 1..=16)]);
        answered(&[(6, 1..=12), (4, 1..=4)], &[(6, 1..=12), (4, 1..=4)]);
        // The resolver's order stays, also where the families are mixed.
        answered(
            &[(6, 1..=2), (4, 1..=1), (6, 3..=16), (4, 2..=2)],
            &[(6, 1..=2), (4, 1..=1), (6, 3..=14), (4, 2..=2)],
        );
        // An address that the resolver gives twice counts once.
        answered(&[(6, 1..=1), (6, 1..=16)], &[(6, 1..=16)]);
    }

    #[test]
    fn a_lookup_goes_through_the_host_s_resolver() {
        let found = look_up("localhost");
        assert!(
            found.iter().all(|address| address.is_loopback()) && !found.is_empty(),
            "{found:?}"
        );
        assert_eq!(
            look_up("name.that.does.not.exist.invalid"),
            Vec::<IpAddr>::new()
        );
    }

    /// A name that macOS's resolver has one address for while this lives.
    /// It is on no interface, so no other machine sees it. It holds the
    /// output of `dns-sd` open, since a write to a closed one ends it.
    #[cfg(target_os = "macos")]
    struct Registered {
        dns_sd: std::process::Child,
        said: io::BufReader<std::process::ChildStdout>,
    }

    #[cfg(target_os = "macos")]
    impl Registered {
        fn new(name: &str, address: &str) -> Registered {
            use std::io::BufRead;
            let family = if address.contains(':') { "v6" } else { "v4" };
            let mut dns_sd = std::process::Command::new("/usr/bin/dns-sd")
                .args(["-lo", "-P", &format!("{family} of {name}")])
                .args(["_ap-check._tcp", "local", "9", name, address])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let said = io::BufReader::new(dns_sd.stdout.take().unwrap());
            let mut registered = Registered { dns_sd, said };
            // It keeps running after an error, so its first reply decides.
            let reply = format!("record {name}: ");
            let said = (&mut registered.said)
                .lines()
                .map(|line| line.unwrap())
                .find(|line| line.contains(&reply))
                .expect("dns-sd replies before it ends");
            assert!(said.contains("Name now registered and active"), "{said}");
            registered
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for Registered {
        fn drop(&mut self) {
            let _ = self.dns_sd.kill();
            let _ = self.dns_sd.wait();
        }
    }

    /// The addresses that `dscacheutil`, a program of macOS's own, gets for
    /// `name`, sorted.
    #[cfg(target_os = "macos")]
    fn dscacheutil(name: &str) -> Vec<IpAddr> {
        let output = std::process::Command::new("/usr/bin/dscacheutil")
            .args(["-q", "host", "-a", "name", name])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let mut found: Vec<IpAddr> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| line.split_once("_address: "))
            .flat_map(|(_, addresses)| addresses.split_whitespace())
            .map(|address| address.parse().unwrap())
            .collect();
        found.sort();
        found
    }

    // spec(NETWORK): On a Mac, `ap` asks macOS's own resolver, so a name gets the addresses that other programs there get for it, such as those in `/etc/hosts`.
    // spec(NETWORK): There, a `.local` name gets the addresses that mDNS has for it, if macOS lets `ap` use the local network.
    #[cfg(target_os = "macos")]
    #[test]
    fn on_a_mac_a_name_resolves_as_it_does_for_other_programs() {
        // The `/etc/hosts` that macOS comes with has this name.
        let broadcast: IpAddr = Ipv4Addr::BROADCAST.into();
        assert_eq!(look_up("broadcasthost"), [broadcast]);
        assert_eq!(dscacheutil("broadcasthost"), [broadcast]);
        // With an address of each family, no lookup waits for the other.
        let name = format!("ap-lookup-{}.local", std::process::id());
        let addresses = ["192.0.2.7", "2001:db8::7"];
        let _registered = addresses.map(|address| Registered::new(&name, address));
        let mut found = look_up(&name);
        found.sort();
        assert_eq!(found, addresses.map(|it| it.parse::<IpAddr>().unwrap()));
        assert_eq!(found, dscacheutil(&name));
    }
}
