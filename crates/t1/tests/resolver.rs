//! The guest's only resolver is `ap`'s network process, which answers from
//! the run's rules and never asks upstream. The check runs a real `ap run`
//! under `NETWORK -`, and looks names up from inside the guest with
//! `ap exec`.
//!
//! It runs in a user, network, and mount namespace of its own, where the
//! host has only a loopback interface, and its resolver configuration names
//! the loopback's DNS port, where the check listens. So a name that `ap`
//! looks up through the host's resolver reaches the check on any host, and
//! no answer can come from anywhere but `ap`.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "linux")]

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind};
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use guest::net;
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
/// A Claude Code agent with a closed network, whose fake harness reports,
/// then sleeps.
const AGENTFILE: &str = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_SLEEP 300\n";

/// What the guest tries: its resolver configuration, and each name looked
/// up, as the name and the first address, or the name and `getent`'s
/// status.
const SCRIPT: &str = r#"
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
"#;

// spec(NETWORK): **DNS.** The guest's only resolver is inside `ap`.
// spec(NETWORK): For a name it doesn't answer, it says that the name doesn't exist.
#[test]
fn the_guest_s_only_resolver_is_ap() {
    if let Some(root) = env::var_os(INSIDE_VARIABLE) {
        inside(&Scratch::open(Path::new(&root), TIMEOUT));
        return;
    }
    let scratch = Scratch::new(env!("CARGO_TARGET_TMPDIR"), "resolver", os::put, TIMEOUT);
    scratch.build("resolving", AGENTFILE);
    // The namespace can't build `ap`, so it runs this copy.
    fs::copy(guest_binary::ap(), scratch.root.join("ap")).unwrap();
    let output = Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--mount"])
        .arg(env::current_exe().unwrap())
        .args([TEST, "--exact", "--nocapture", "--test-threads=1"])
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

/// The check, in the namespace, on the agent that `scratch` built.
fn inside(scratch: &Scratch) {
    let up = Command::new("ip")
        .args(["link", "set", "lo", "up"])
        .status()
        .unwrap();
    assert!(up.success(), "{up:?}");
    let resolv = scratch.root.join("resolv.conf");
    fs::write(&resolv, "nameserver 127.0.0.1\nnameserver ::1\n").unwrap();
    let mounted = Command::new("mount")
        .arg("--bind")
        .args([resolv.as_path(), Path::new("/etc/resolv.conf")])
        .status()
        .unwrap();
    assert!(mounted.success(), "{mounted:?}");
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

    let tried = scratch.ap(&["exec", &name, "bash", "-c", SCRIPT]);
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
        lines[6..],
        ["ahostsv4 example.com 2", "ahostsv4 anthropic.com 2"],
        "{stdout}"
    );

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
