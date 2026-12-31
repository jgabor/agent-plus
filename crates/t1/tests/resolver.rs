//! The guest's only resolver is `ap`'s network process, which answers from
//! the run's rules and never asks upstream. The first check runs a real
//! `ap run` under `NETWORK -`, and looks names up from inside the guest with
//! `ap exec`. The second connects to names, which `ap` looks up through the
//! host's resolver configuration, and changes that while the run goes on.
//! The third opens more UDP flows than the host has ports, and any other
//! program on the host needs one of those for a lookup.
//!
//! Each runs in a user, network, and mount namespace of its own, where the
//! host has only a loopback interface. In the first two, its resolver
//! configuration names DNS servers there that the check plays. So a name that
//! `ap` looks up through the host's resolver reaches the check on any host,
//! and no answer can come from anywhere else.
//!
//! Its tests read the whole tree, because they mount files over the host's
//! resolver configuration, which `confine` can't allow.

#![cfg(target_os = "linux")]

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind};
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use guest::net;
use t1::network::{Runs, agentfile, side_by_side, tcp_echo, udp_echo};
use t1::scratch::Scratch;
use t1::started::Started;
use t1::{guest_binary, os};

/// How long `ap` may take before `timeout` stops it, and the VM it holds
/// with it.
const TIMEOUT: Duration = Duration::from_secs(240);
/// Set in the namespace, where the check runs, to the scratch directory
/// that the agent was built in. The namespace can't fetch what a build
/// needs.
const INSIDE_VARIABLE: &str = "AP_RESOLVER_INSIDE";
const TEST: &str = "the_guest_s_only_resolver_is_ap";
const NAMES_TEST: &str = "a_run_keeps_resolving_after_the_host_s_resolver_configuration_changes";
const PORTS_TEST: &str = "a_guest_leaves_udp_ports_for_the_host_s_own_programs";
/// What the guest tries: its resolver configuration, and each name looked
/// up, as the name and the first address, or the name and `getent`'s
/// status. `getent` stops at the first nameserver, which answers, and fails
/// alike for a silent one and for a name that doesn't exist. So `ask` sends
/// an `A` query to the address that the script is given, with the ID 0x1234,
/// and prints the bytes that come back. The name is in labels, as `printf`
/// escapes.
const SCRIPT: &str = r#"
resolver=$1
grep -v '^#' /etc/resolv.conf
look() {
  if out=$(timeout 30 getent "$1" "$2"); then
    echo "$1 $2 ${out%% *}"
  else
    echo "$1 $2 $?"
  fi
}
look ahostsv4 api.anthropic.com
look ahostsv4 API.Anthropic.com.
look ahostsv4 claude.ai
look ahosts claude.ai
look ahostsv4 example.com
look ahostsv4 anthropic.com
ask() {
  exec 3<>"/dev/udp/$resolver/53"
  printf "\x12\x34\1\0\0\1\0\0\0\0\0\0$2\0\0\1\0\1" >&3
  echo "$1 $(timeout 30 dd bs=512 count=1 status=none <&3 | od -An -v -tx1 | tr -d ' \n')"
}
ask api.anthropic.com '\3api\11anthropic\3com'
ask example.com '\7example\3com'
"#;

/// Runs the test named `test` again in the namespace, on the agent that
/// `scratch` built.
fn in_namespace(test: &str, scratch: &Scratch) {
    // The namespace can't build `ap`, so it runs this copy.
    fs::copy(guest_binary::ap(), scratch.root.join("ap")).unwrap();
    let output = Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--mount"])
        .arg(env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(INSIDE_VARIABLE, &scratch.root)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    println!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{:?}", output.status);
}

/// Puts `text` over the host's `/etc/<name>` in the namespace, and returns the
/// file that holds it.
fn configure(scratch: &Scratch, name: &str, text: &str) -> PathBuf {
    let file = scratch.root.join(name);
    fs::write(&file, text).unwrap();
    let over = format!("/etc/{name}");
    run_ok("mount", &["--bind", file.to_str().unwrap(), &over]);
    file
}

fn run_ok(program: &str, args: &[&str]) {
    let status = Command::new(program).args(args).status().unwrap();
    assert!(status.success(), "{program} {args:?}: {status:?}");
}

// spec(NETWORK): **DNS.** The guest's only resolver is inside `ap`.
// spec(NETWORK): For a name it doesn't answer, it says that the name doesn't exist.
#[test]
fn the_guest_s_only_resolver_is_ap() {
    if let Some(root) = env::var_os(INSIDE_VARIABLE) {
        ask_only_ap(&Scratch::open(Path::new(&root), TIMEOUT));
        return;
    }
    let scratch = Scratch::new("resolver", os::put, TIMEOUT);
    scratch.build("resolving", &agentfile("NETWORK -\n"));
    in_namespace(TEST, &scratch);
}

/// The check, in the namespace, on the agent that `scratch` built.
fn ask_only_ap(scratch: &Scratch) {
    run_ok("ip", &["link", "set", "lo", "up"]);
    configure(
        scratch,
        "resolv.conf",
        "nameserver 127.0.0.1\nnameserver ::1\n",
    );
    // The host's loopback listens for DNS, on both families and both
    // transports, as a resolver on the host would.
    let udp = [
        UdpSocket::bind("127.0.0.1:53").unwrap(),
        UdpSocket::bind("[::1]:53").unwrap(),
    ];
    let tcp = [
        TcpListener::bind("127.0.0.1:53").unwrap(),
        TcpListener::bind("[::1]:53").unwrap(),
    ];
    for socket in &udp {
        socket.set_nonblocking(true).unwrap();
    }
    for listener in &tcp {
        listener.set_nonblocking(true).unwrap();
    }

    let mut run = Started(
        scratch
            .command(&["run", "resolving", "-p", "Look names up."])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut report = String::new();
    BufReader::new(run.0.stdout.take().unwrap())
        .read_line(&mut report)
        .unwrap();
    assert!(report.starts_with("{\"arguments\":"), "{report}");
    let listed = String::from_utf8(scratch.ap(&["ps"]).stdout).unwrap();
    let row = listed.lines().nth(1).expect("ap ps lists the run");
    let name = row.split_whitespace().next().unwrap().to_owned();

    let second = net::IPV6_GATEWAY.to_string();
    let tried = scratch.ap(&["exec", &name, "bash", "-c", SCRIPT, "bash", &second]);
    let stdout = String::from_utf8_lossy(&tried.stdout).into_owned();
    println!("{stdout}{}", String::from_utf8_lossy(&tried.stderr));
    assert_eq!(tried.status.code(), Some(0), "{tried:?}");
    let lines: Vec<&str> = stdout.lines().collect();
    let resolvers = [
        format!("nameserver {}", net::IPV4_GATEWAY),
        format!("nameserver {}", net::IPV6_GATEWAY),
    ];
    assert_eq!(lines[..2], resolvers, "{stdout}");
    // Each harness host gets one address of its own from the pool, in any
    // case, and `getent ahosts` takes the empty `AAAA` answer.
    let address = |at: usize, lookup: &str| {
        let (seen, address) = lines[at].rsplit_once(' ').unwrap();
        assert_eq!(seen, lookup, "{stdout}");
        let address: Ipv4Addr = address
            .parse()
            .unwrap_or_else(|_| panic!("{lookup} didn't resolve: {stdout}"));
        assert_eq!(address.octets()[..2], [198, 18], "{stdout}");
        address
    };
    let api = address(2, "ahostsv4 api.anthropic.com");
    assert_eq!(address(3, "ahostsv4 API.Anthropic.com."), api);
    let claude = address(4, "ahostsv4 claude.ai");
    assert_ne!(claude, api);
    assert_eq!(address(5, "ahosts claude.ai"), claude);
    // Any other name doesn't exist, and `getent` says so with 2.
    assert_eq!(
        lines[6..8],
        ["ahostsv4 example.com 2", "ahostsv4 anthropic.com 2"],
        "{stdout}"
    );
    // The second nameserver gives the same answers on its own. Each is a
    // response to the query's ID, with its code and its count of records.
    let answer = |at: usize, name: &str| {
        let (seen, hex) = lines[at].split_once(' ').unwrap();
        assert_eq!(seen, name, "{stdout}");
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|byte| u8::from_str_radix(&hex[byte..byte + 2], 16).unwrap())
            .collect();
        assert!(bytes.len() > 12, "{second} didn't answer {name}: {stdout}");
        assert_eq!(bytes[..2], [0x12, 0x34], "{stdout}");
        assert_eq!(bytes[2] & 0x80, 0x80, "{stdout}");
        (bytes[3] & 0x0f, bytes[6..8].to_vec(), bytes)
    };
    let (code, records, bytes) = answer(8, "api.anthropic.com");
    assert_eq!((code, records), (0, vec![0, 1]), "{stdout}");
    // The one record ends with the length of its address, and the address.
    let [a, b, c, d] = api.octets();
    assert!(bytes.ends_with(&[0, 4, a, b, c, d]), "{stdout}");
    // NXDOMAIN is 3.
    let (code, records, _) = answer(9, "example.com");
    assert_eq!((code, records), (3, vec![0, 0]), "{stdout}");
    assert_eq!(lines.len(), 10, "{stdout}");

    // `ap run` looks names up on threads of its own, which `getent` doesn't
    // wait for, so the run ends before the check reads what they asked.
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let _ = run.0.wait();

    // Nothing asked the host's loopback.
    let mut buffer = [0; 512];
    for socket in &udp {
        let got = socket.recv_from(&mut buffer).map(|(_, from)| from);
        assert!(
            matches!(&got, Err(error) if error.kind() == ErrorKind::WouldBlock),
            "the host's resolver got a query: {got:?}"
        );
    }
    for listener in &tcp {
        let got = listener.accept().map(|(_, from)| from);
        assert!(
            matches!(&got, Err(error) if error.kind() == ErrorKind::WouldBlock),
            "the host's resolver got a connection: {got:?}"
        );
    }
}

/// The port every listener in the namespace takes.
const PORT: u16 = 8000;
/// The host's DNS servers in the namespace, before and after the change.
const FIRST_DNS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 53);
const SECOND_DNS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 54);
/// Where `svc.test` is before and after the change, and where `deny.test`
/// is.
const FIRST: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);
const SECOND: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 11);
const DENIED: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 12);
/// Where `own.test` is: a public address, on one of the namespace's own
/// interfaces.
const OWN: Ipv4Addr = Ipv4Addr::new(93, 184, 215, 14);
/// Where `pub.test` is: a public address that the namespace delivers to
/// itself, though none of its interfaces has it, as a server elsewhere
/// would be.
const PUBLIC: Ipv4Addr = Ipv4Addr::new(93, 184, 216, 34);

// spec(NETWORK): For an address from the pool, the proxy resolves the name itself and connects only to the addresses it gets.
// spec(NETWORK): It resolves through your host's resolver configuration as it is at each connection, which on Linux is `/etc/hosts` and the servers in `/etc/resolv.conf`, so a run follows your host to another network.
// spec(NETWORK): On Linux, a name that your host resolves only through another source, such as a `.local` name through mDNS, gets no address.
// spec(ap logs): A connection to a name that gets no address is denied, and its rule says that your host's resolver gave none.
// spec(NETWORK): **Address decision.** Among IP rules that match the real destination address, take the one with the longest prefix.
// spec(NETWORK): `NETWORK` covers only the agent's own connections.
// spec(NETWORK): So under `NETWORK -`, a name you allow reaches such an address only when an IP rule allows the address too, as `NETWORK +10.20.0.0/16` can for an internal name such as `git.corp.example`.
// spec(NETWORK): The local addresses are those that IANA's special-purpose address registries mark as not globally reachable, multicast addresses, and each address on one of your host's own interfaces at the time of the connection.
// spec(ap logs): Where a host or URL rule, or a harness host, would allow a connection to a local address that isn't cloud metadata, and the default `-` denies it, the rule is a local address.
#[test]
fn a_run_keeps_resolving_after_the_host_s_resolver_configuration_changes() {
    if let Some(root) = env::var_os(INSIDE_VARIABLE) {
        follow_the_host(&Scratch::open(Path::new(&root), TIMEOUT));
        return;
    }
    let scratch = Scratch::new("resolver-names", os::put, TIMEOUT);
    scratch.build(
        "resolving",
        &agentfile(&format!(
            "NETWORK -\nNETWORK +svc.test\nNETWORK +loop.test\nNETWORK +deny.test\n\
             NETWORK +own.test\nNETWORK +pub.test\nNETWORK +hosts.test\n\
             NETWORK +nas.local\nNETWORK -{DENIED}\nNETWORK +{FIRST}\n\
             NETWORK +{SECOND}\n"
        )),
    );
    in_namespace(NAMES_TEST, &scratch);
}

/// The check, in the namespace, on the agent that `scratch` built.
fn follow_the_host(scratch: &Scratch) {
    run_ok("ip", &["link", "set", "lo", "up"]);
    for address in [FIRST_DNS, SECOND_DNS, FIRST, SECOND, DENIED, OWN] {
        run_ok(
            "ip",
            &["addr", "add", &format!("{address}/32"), "dev", "lo"],
        );
    }
    run_ok(
        "ip",
        &[
            "route",
            "add",
            "local",
            &format!("{PUBLIC}/32"),
            "dev",
            "lo",
        ],
    );
    // The host's resolver configuration is files of this check's own. Its
    // name service switch leaves out `/etc/hosts`, and a run reads that file
    // all the same, because a run never reads the switch.
    configure(scratch, "nsswitch.conf", "hosts: dns\n");
    configure(scratch, "hosts", &format!("{PUBLIC} hosts.test\n"));
    // `ap run` would give up on a lookup after 5 seconds otherwise.
    let server = |at: Ipv4Addr| format!("nameserver {at}\noptions timeout:60\n");
    let resolv = configure(scratch, "resolv.conf", &server(FIRST_DNS));
    dns(FIRST_DNS, FIRST);
    dns(SECOND_DNS, SECOND);
    let first = tcp_echo(TcpListener::bind((FIRST, PORT)).unwrap(), "first");
    let second = tcp_echo(TcpListener::bind((SECOND, PORT)).unwrap(), "second");
    let first_udp = udp_echo(UdpSocket::bind((FIRST, PORT)).unwrap(), "first");
    let denied = tcp_echo(TcpListener::bind((DENIED, PORT)).unwrap(), "denied");
    let own = tcp_echo(TcpListener::bind((OWN, PORT)).unwrap(), "own");
    let public = tcp_echo(TcpListener::bind((PUBLIC, PORT)).unwrap(), "public");
    let looped = tcp_echo(TcpListener::bind(("127.0.0.1", PORT)).unwrap(), "loop");
    // The proxy's own lookups reach the host's DNS server, though no rule
    // allows its address, and the agent's connections to it don't.
    let resolver = tcp_echo(TcpListener::bind((FIRST_DNS, 53)).unwrap(), "resolver");

    let (run, name) = scratch.run("resolving");
    let lines = scratch.try_network(
        &name,
        &side_by_side(&[
            format!("tcp svc svc.test {PORT}\n"),
            format!("udp svc-udp svc.test {PORT}\n"),
            format!("tcp loop loop.test {PORT}\n"),
            format!("tcp deny deny.test {PORT}\n"),
            format!("tcp resolver {FIRST_DNS} 53\n"),
            format!("tcp own own.test {PORT}\n"),
            format!("tcp pub pub.test {PORT}\n"),
            format!("tcp hosts hosts.test {PORT}\n"),
            format!("tcp local nas.local {PORT}\n"),
        ]),
    );
    // A name reaches a public address that isn't the namespace's own. It
    // reaches the namespace's own addresses, and the documentation network,
    // only where an IP rule allows the address. A name that neither
    // `/etc/hosts` nor the DNS server has reaches nothing.
    assert_eq!(
        lines,
        [
            "svc first:ping",
            "svc-udp first:ping",
            "loop failed",
            "deny failed",
            "resolver failed",
            "own failed",
            "pub public:ping",
            "hosts public:ping",
            "local failed"
        ]
    );
    // The host moves to another network, with another resolver.
    fs::write(&resolv, server(SECOND_DNS)).unwrap();
    let lines = scratch.try_network(&name, &format!("tcp svc svc.test {PORT}\n"));
    assert_eq!(lines, ["svc second:ping"]);

    assert_eq!(first.settled(2), ["tcp ping", "closed"]);
    assert_eq!(second.settled(2), ["tcp ping", "closed"]);
    assert_eq!(first_udp.settled(1), ["udp ping"]);
    let mut public = public.settled(4);
    public.sort();
    assert_eq!(public, ["closed", "closed", "tcp ping", "tcp ping"]);
    scratch.stop(&name, run);
    for seen in [&denied, &looped, &resolver, &own] {
        let seen = seen.all();
        assert!(seen.is_empty(), "a refused destination saw {seen:?}");
    }
    let logs = scratch.ap(&["logs", &name]);
    let stderr = String::from_utf8_lossy(&logs.stderr);
    for refused in [
        format!("deny   own.test:{PORT}  a local address, which only an IP rule reaches"),
        format!("deny   nas.local:{PORT}  no address from your host's resolver"),
    ] {
        assert!(
            stderr.lines().any(|line| line.ends_with(&refused)),
            "{stderr}"
        );
    }
}

// spec(NETWORK): The guest can have at most 2,048 UDP flows at once, and one more closes the flow that has gone longest without a datagram either way.
#[test]
fn a_guest_leaves_udp_ports_for_the_host_s_own_programs() {
    if let Some(root) = env::var_os(INSIDE_VARIABLE) {
        open_more_flows_than_ports(&Scratch::open(Path::new(&root), TIMEOUT));
        return;
    }
    let scratch = Scratch::new("resolver-ports", os::put, TIMEOUT);
    scratch.build(
        "flowing",
        &agentfile("NETWORK -\nNETWORK +host.ap.internal\n"),
    );
    in_namespace(PORTS_TEST, &scratch);
}

/// The check, in the namespace, on the agent that `scratch` built.
fn open_more_flows_than_ports(scratch: &Scratch) {
    run_ok("ip", &["link", "set", "lo", "up"]);
    // 2,100 ports.
    fs::write("/proc/sys/net/ipv4/ip_local_port_range", "30000 32099").unwrap();
    // It answers each datagram with whether a new socket of the host's
    // connects, as one does for a lookup.
    let server = UdpSocket::bind(("127.0.0.1", PORT)).unwrap();
    thread::spawn(move || {
        let mut buffer = [0; 512];
        while let Ok((_, from)) = server.recv_from(&mut buffer) {
            let connected = UdpSocket::bind(("127.0.0.1", 0))
                .and_then(|socket| socket.connect(("127.0.0.1", PORT)));
            let answer = match connected {
                Ok(()) => "y",
                Err(error) => {
                    println!("a new socket on the host: {error}");
                    "n"
                }
            };
            server.send_to(answer.as_bytes(), from).unwrap();
        }
    });

    let (run, name) = scratch.run("flowing");
    // The guest holds each socket, so that no two flows leave from one port.
    // A loop that outlasts the 60 seconds after which an idle flow closes
    // only makes the check weaker. `read` has no limit of its own, because
    // its `-t` can't wait on a descriptor past 1,023.
    let lines = scratch.try_network(
        &name,
        &format!(
            "timeout $LIMIT bash -c '\n\
             ulimit -n 4096\n\
             host=$(getent ahostsv4 host.ap.internal)\n\
             held=0\n\
             while [ $held -lt 2200 ]; do\n\
               exec {{flow}}<>/dev/udp/${{host%% *}}/{PORT} && echo ping >&$flow &&\n\
                 read -r -n 1 -u $flow answer && [ $answer = y ] || break\n\
               held=$((held + 1))\n\
             done\n\
             echo \"held $held\"'\n"
        ),
    );
    assert_eq!(lines, ["held 2200"]);
    scratch.stop(&name, run);
}

/// A DNS server at `at`, which answers `svc.test` with `svc`, `loop.test`
/// with the loopback, `deny.test` with [`DENIED`], `own.test` with [`OWN`],
/// and `pub.test` with [`PUBLIC`]. Every other name doesn't exist, and every
/// other type of record has no answer.
fn dns(at: Ipv4Addr, svc: Ipv4Addr) {
    let socket = UdpSocket::bind((at, 53)).unwrap();
    thread::spawn(move || {
        let mut buffer = [0; 512];
        while let Ok((len, from)) = socket.recv_from(&mut buffer) {
            if let Some(answer) = dns_answer(&buffer[..len], svc) {
                let _ = socket.send_to(&answer, from);
            }
        }
    });
}

fn dns_answer(query: &[u8], svc: Ipv4Addr) -> Option<Vec<u8>> {
    let mut at = 12;
    let mut labels = Vec::new();
    loop {
        let length = usize::from(*query.get(at)?);
        if length == 0 {
            break;
        }
        let label = query.get(at + 1..at + 1 + length)?;
        labels.push(String::from_utf8_lossy(label).to_lowercase());
        at += 1 + length;
    }
    let end = at + 5;
    let kind = u16::from_be_bytes([*query.get(at + 1)?, *query.get(at + 2)?]);
    let address = match labels.join(".").as_str() {
        "svc.test" => Some(svc),
        "loop.test" => Some(Ipv4Addr::LOCALHOST),
        "deny.test" => Some(DENIED),
        "own.test" => Some(OWN),
        "pub.test" => Some(PUBLIC),
        _ => None,
    };
    let mut answer = query.get(..end)?.to_vec();
    // A response, recursion desired and available, and the name's error.
    answer[2] = 0x81;
    answer[3] = if address.is_some() { 0x80 } else { 0x83 };
    answer[6..12].copy_from_slice(&[0; 6]);
    if let (Some(address), 1) = (address, kind) {
        answer[7] = 1;
        answer.extend([0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 0, 0, 4]);
        answer.extend(address.octets());
    }
    Some(answer)
}
