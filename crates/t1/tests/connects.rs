//! The network process connects what host and IP rules allow to its real
//! destination, and nothing else. Each check runs a real `ap run`, and
//! tries the network from inside the guest with `ap exec`.
//!
//! The checks of your host reach listeners on this host's loopback, as
//! `host.ap.internal`. The check of upstream names is in `resolver.rs`. The
//! last check here confines a process as the network process confines itself
//! when it may connect, and makes one attempt in it. As in
//! `floor_closed_network`, a Linux filter kills the process at a call it
//! refuses, and macOS's sandbox refuses the call with `EPERM`, and the process
//! goes on.

use std::env;
use std::ffi::c_int;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{self, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use guest::net;
use t1::network::{Runs, Seen, agentfile, network_processes, side_by_side, tcp_echo, udp_echo};
use t1::scratch::{Run, Scratch};
use t1::started::arguments_and_environment;
use t1::{one_port, os, running, target, upstream};

/// How long `ap` may take before `timeout` stops it, and the VM it holds
/// with it.
const TIMEOUT: Duration = Duration::from_secs(240);

/// A scratch home for the test `test`.
fn scratch(test: &str) -> Scratch {
    Scratch::new(&format!("connects-{test}"), os::put, TIMEOUT)
}

// spec(NETWORK): **Your host.** Services on your host's loopback interface are reachable only as `host.ap.internal`, and only when a `+` rule names it.
// spec(NETWORK): A connection is attributed to the name behind the address it connects to, which is how host rules apply to traffic without a server name, such as SSH.
// spec(NETWORK): **UDP** follows the same rules, with names attributed through the resolver.
#[test]
fn a_rule_for_your_host_reaches_its_loopback_over_tcp_and_udp() {
    let scratch = scratch("your-host");
    scratch.build(
        "reaching",
        &agentfile("NETWORK -\nNETWORK +host.ap.internal\n"),
    );
    let (tcp, _, udp) = one_port();
    let port = tcp.local_addr().unwrap().port();
    let tcp_seen = tcp_echo(tcp, "host");
    let udp_seen = udp_echo(udp, "host");

    let (run, name) = scratch.run("reaching");
    let lines = scratch.try_network(
        &name,
        &side_by_side(&[
            format!("tcp tcp host.ap.internal {port}\n"),
            format!("udp udp host.ap.internal {port}\n"),
        ]),
    );
    assert_eq!(lines, ["tcp host:ping", "udp host:ping"]);
    // The guest's end closed when its shell did, and the close reached the
    // listener.
    assert_eq!(tcp_seen.settled(2), ["tcp ping", "closed"]);
    assert_eq!(udp_seen.settled(1), ["udp ping"]);
    scratch.stop(&name, run);
}

// spec(NETWORK): **Command line.** `ap run --network=<rule>` adds rules for a single run.
// spec(Run): Of these, only `-p`, `--share`, and `--network` change what the Agentfile says, and only for that run.
#[test]
fn a_rule_from_the_command_line_reaches_your_host_for_that_run_only() {
    let scratch = scratch("typed");
    scratch.build("closed", &agentfile("NETWORK -\n"));
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port();
    let seen = tcp_echo(tcp, "host");
    let attempt = format!("tcp tcp host.ap.internal {port}\n");

    let (run, name) = scratch.run_with("closed", &["--network=+host.ap.internal"]);
    assert_eq!(scratch.try_network(&name, &attempt), ["tcp host:ping"]);
    scratch.stop(&name, run);
    assert_eq!(seen.all(), ["tcp ping", "closed"]);

    // The next run of the same image has only the Agentfile's rules.
    let (run, name) = scratch.run("closed");
    assert_eq!(scratch.try_network(&name, &attempt), ["tcp failed"]);
    scratch.stop(&name, run);
    assert_eq!(seen.all(), ["tcp ping", "closed"]);
}

/// Runs an agent with `network`, which mustn't reach this host's loopback,
/// tries it as `host.ap.internal` and by literal loopback addresses, and
/// fails if a listener there saw anything.
fn unreachable(test: &str, network: &str) {
    let scratch = scratch(test);
    scratch.build(test, &agentfile(network));
    let (tcp4, tcp6, udp4) = one_port();
    let port = tcp4.local_addr().unwrap().port();
    let seen = [
        tcp_echo(tcp4, "host"),
        tcp_echo(tcp6, "host"),
        udp_echo(udp4, "host"),
    ];

    let (run, name) = scratch.run(test);
    let lines = scratch.try_network(
        &name,
        &side_by_side(&[
            format!("tcp tcp host.ap.internal {port}\n"),
            format!("udp udp host.ap.internal {port}\n"),
            format!("tcp tcp-v4 127.0.0.1 {port}\n"),
            format!("tcp tcp-mapped ::ffff:127.0.0.1 {port}\n"),
            format!("tcp tcp-v6 ::1 {port}\n"),
            format!("udp udp-v4 127.0.0.1 {port}\n"),
        ]),
    );
    assert_eq!(
        lines,
        [
            "tcp failed",
            "udp failed",
            "tcp-v4 failed",
            "tcp-mapped failed",
            "tcp-v6 failed",
            "udp-v4 failed",
        ]
    );
    scratch.stop(&name, run);
    for seen in &seen {
        let seen = seen.all();
        assert!(seen.is_empty(), "the host's loopback saw {seen:?}");
    }
}

#[test]
fn your_host_is_unreachable_without_a_rule_that_names_it() {
    unreachable("closed", "NETWORK -\n");
}

#[test]
fn your_host_is_unreachable_under_an_open_default() {
    unreachable("open", "NETWORK +\n");
}

#[test]
fn your_host_is_unreachable_when_a_rule_denies_it() {
    unreachable("denied", "NETWORK +\nNETWORK -host.ap.internal\n");
}

// spec(NETWORK): The proxy refuses any other connection whose real destination is a loopback or unspecified address, including IPv4-mapped forms, and an IP rule can't allow one.
#[test]
fn an_ip_rule_can_t_reach_your_host_s_loopback() {
    unreachable(
        "literal",
        "NETWORK -\nNETWORK +127.0.0.0/8\nNETWORK +[::1]\nNETWORK +[::ffff:127.0.0.0]/104\n",
    );
}

/// Reads each TCP connection to its end, and notes what came. It leaves out
/// a connection that carried nothing, because the proxy connects one that
/// a name decided once the guest has been silent a while, and only then
/// checks the guest's first bytes.
fn receiver(listener: TcpListener) -> Seen<Vec<u8>> {
    Seen::listen(listener, |stream, note| {
        let bytes = read_to_end(stream);
        if !bytes.is_empty() {
            note(bytes);
        }
    })
}

/// Sends each TCP connection a greeting first, as an SMTP server does,
/// then reads it to its end, and notes what came.
fn greeter(listener: TcpListener) -> Seen<Vec<u8>> {
    Seen::listen(listener, |mut stream, note| {
        let _ = stream.write_all(b"greeting\n");
        note(read_to_end(stream));
    })
}

/// What `stream` brings until it ends, or is silent for 30 seconds.
fn read_to_end(mut stream: TcpStream) -> Vec<u8> {
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut bytes = Vec::new();
    let _ = stream.read_to_end(&mut bytes);
    bytes
}

/// What each connection brought, by the label of each of `known`, in order.
fn labels(brought: &[Vec<u8>], known: &[(&str, &[u8])]) -> Vec<String> {
    let mut labels: Vec<String> = (brought.iter())
        .map(|bytes| match known.iter().find(|(_, sent)| sent == bytes) {
            Some((label, _)) => label.to_string(),
            None => bytes.escape_ascii().to_string(),
        })
        .collect();
    labels.sort();
    labels
}

/// The TLS client hello that rustls' client sends to `server`.
fn hello(server: &str) -> Vec<u8> {
    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, ClientConnection, RootCertStore};

    let provider = Arc::new(rustls_graviola::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
    let server = ServerName::try_from(server.to_owned()).unwrap();
    let mut client = ClientConnection::new(Arc::new(config), server).unwrap();
    let mut bytes = Vec::new();
    while client.wants_write() {
        client.write_tls(&mut bytes).unwrap();
    }
    bytes
}

/// A line of the guest's script that connects to `host` on `port`, sends
/// each of `parts` a second apart, and closes a second after the last.
fn send(host: &str, port: u16, parts: &[&[u8]]) -> String {
    let parts: Vec<String> = parts
        .iter()
        .map(|part| part.iter().map(|byte| format!("\\x{byte:02x}")).collect())
        .collect();
    let sends: Vec<String> = parts
        .iter()
        .map(|part| format!("printf \"{part}\" >&3 && sleep 1"))
        .collect();
    format!(
        "timeout $LIMIT bash -c 'exec 3<>/dev/tcp/{host}/{port} && {}' 2>/dev/null; true\n",
        sends.join(" && ")
    )
}

const AGREES: &[u8] = b"GET / HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n";
const DISAGREES: &[u8] = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";

// spec(NETWORK): **Name checks.** When a host or URL rule decides a connection, or when no rule decides one to a harness host, the attributed name must agree with whatever the protocol shows without decrypting: the TLS server name (SNI), or the `Host` header of plain HTTP.
// spec(NETWORK): When the guest sends nothing first, as in protocols where the server speaks first, the proxy connects after a quarter of a second, and checks the guest's first bytes when they come.
#[test]
fn a_host_rule_s_connection_reaches_its_destination_only_when_its_name_agrees() {
    let scratch = scratch("agrees");
    scratch.build(
        "agrees",
        &agentfile("NETWORK -\nNETWORK +host.ap.internal\n"),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = receiver(listener);
    let speaks_first = TcpListener::bind("127.0.0.1:0").unwrap();
    let greeter_port = speaks_first.local_addr().unwrap().port();
    let greeted = greeter(speaks_first);
    let host = "host.ap.internal";
    let mine = hello(host);
    let other = hello("example.com");

    let (run, name) = scratch.run("agrees");
    // The guest waits for the greeting, then answers it.
    let lines = scratch.try_network(
        &name,
        &format!(
            "timeout $LIMIT bash -c 'exec 3<>/dev/tcp/{host}/{greeter_port} && read -r line <&3 \
             && printf \"EHLO x\\r\\n\" >&3 && echo \"$line\" && sleep 1'\n"
        ),
    );
    assert_eq!(lines, ["greeting"]);
    let script = [
        send(host, port, &[&other]),
        send(host, port, &[DISAGREES]),
        // Sends nothing for a second first, so the proxy connects before
        // it reads the request.
        send(host, port, &[b"", DISAGREES]),
        send(host, port, &[AGREES, DISAGREES]),
        send(host, port, &[&mine]),
        send(host, port, &[AGREES]),
    ];
    scratch.try_network(&name, &side_by_side(&script));
    // The proxy passes on what the guest sent before the run stops.
    greeted.settled(1);
    seen.settled(3);
    scratch.stop(&name, run);
    let known: [(&str, &[u8]); 1] = [("ehlo", b"EHLO x\r\n")];
    assert_eq!(labels(&greeted.all(), &known), ["ehlo"]);
    // The hello for another name, and the request for one, never reached
    // the listener. The second request on a connection didn't either.
    let known: [(&str, &[u8]); 2] = [("agrees", AGREES), ("hello", &mine)];
    assert_eq!(labels(&seen.all(), &known), ["agrees", "agrees", "hello"]);
}

// spec(NETWORK): Any other connection skips this check, so under `NETWORK +`, clients that resolve names on their own (DNS over HTTPS, hard-coded addresses) keep working.
#[test]
fn a_connection_no_name_rule_decides_skips_the_name_check() {
    let scratch = scratch("unnamed");
    scratch.build("unnamed", &agentfile("NETWORK +\n"));
    let (listener, outward) = fake_upstream::listen_outward().unwrap();
    let (address, port) = (outward.ip().to_string(), outward.port());
    let seen = receiver(listener);
    let other = hello("example.com");

    let (run, name) = scratch.run("unnamed");
    let script = [
        send(&address, port, &[&other]),
        send(&address, port, &[DISAGREES]),
    ];
    scratch.try_network(&name, &side_by_side(&script));
    seen.settled(2);
    scratch.stop(&name, run);
    let known: [(&str, &[u8]); 2] = [("disagrees", DISAGREES), ("hello", &other)];
    assert_eq!(labels(&seen.all(), &known), ["disagrees", "hello"]);
}

#[test]
fn a_network_that_reaches_nothing_still_answers_the_guest() {
    let scratch = scratch("nothing");
    scratch.build(
        "nothing",
        &agentfile(
            "NETWORK -\nNETWORK -api.anthropic.com\nNETWORK -claude.ai\n\
         NETWORK -console.anthropic.com\nNETWORK -platform.claude.com\n",
        ),
    );
    let (run, name) = scratch.run("nothing");
    let lines = scratch.try_network(
        &name,
        &side_by_side(&[
            "timeout $LIMIT getent ahostsv4 api.anthropic.com; echo \"lookup $?\"\n".to_owned(),
            "tcp tcp 192.0.2.1 443\n".to_owned(),
        ]),
    );
    // getent's status for a name that doesn't exist, which the resolver
    // said at once, and not the timeout's.
    assert_eq!(lines, ["lookup 2", "tcp failed"]);
    let network = network_processes(run.0.id());
    assert!(
        network.iter().any(|pid| running(*pid)),
        "the network process died"
    );
    scratch.stop(&name, run);
}

/// The soft limit on open files that the run below starts with.
const FEW_FILES: libc::rlim_t = 256;

// spec(NETWORK): The guest's connections and UDP flows together can outnumber your host's soft limit on open files.
#[test]
fn a_guest_holds_more_flows_than_the_soft_limit_on_open_files() {
    let scratch = scratch("open-files");
    scratch.build(
        "holding",
        &agentfile("NETWORK -\nNETWORK +host.ap.internal\n"),
    );
    let (tcp, _, udp) = one_port();
    let port = tcp.local_addr().unwrap().port();
    tcp_echo(tcp, "host");
    udp_echo(udp, "host");

    let mut command = scratch.command(&["run", "holding", "-p", "Try the network."]);
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the call writes only `limit`.
    let got = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) };
    assert_eq!(got, 0);
    assert!(limit.rlim_max > 2 * FEW_FILES, "the hard limit is too low");
    limit.rlim_cur = FEW_FILES;
    // SAFETY: `setrlimit` is async-signal-safe, and touches nothing but the
    // child.
    unsafe {
        command.pre_exec(
            move || match libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            },
        );
    }
    let run = Run::start(&scratch, &mut command);
    // Each flow is answered before the next one opens, so no datagram is
    // lost to a full buffer. The proxy holds them all when the TCP
    // connection opens, unless the loop outlasts its 60 seconds for an idle
    // flow, which only makes the check weaker.
    let lines = scratch.try_network(
        &run.name,
        &format!(
            "held=0\n\
             while [ $held -lt 300 ]; do\n\
               exec {{flow}}<>/dev/udp/host.ap.internal/{port} && echo ping >&$flow\n\
               [ \"$(timeout $LIMIT dd bs=512 count=1 status=none <&$flow)\" = host:ping ] || break\n\
               held=$((held + 1))\n\
             done\n\
             echo \"held $held\"\n\
             tcp tcp host.ap.internal {port}\n"
        ),
    );
    assert_eq!(lines, ["held 300", "tcp host:ping"]);
    scratch.stop(&run.name, run.process);
}

/// Runs `agent` headless, as [`Runs::run`] does, tries `script` in its
/// guest, and stops it. Returns the lines the script printed, the run's
/// standard output after its harness's report, its standard error, and
/// the run's name.
fn run_to_end(
    scratch: &Scratch,
    agent: &str,
    script: &str,
) -> (Vec<String>, String, String, String) {
    let mut command = scratch.command(&["run", agent, "-p", "Try the network."]);
    let Run {
        process: mut run,
        mut stdout,
        name,
        ..
    } = Run::start(scratch, command.stderr(Stdio::piped()));
    let mut stderr = run.0.stderr.take().unwrap();
    let lines = scratch.try_network(&name, script);
    scratch.stop(&name, run);
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let mut errors = String::new();
    stderr.read_to_string(&mut errors).unwrap();
    println!("{errors}");
    (lines, rest, errors, name)
}

/// The hosts and rules that a run's standard error lists, after the line
/// that says how many hosts were blocked.
fn listed(stderr: &str) -> Vec<(String, String)> {
    let mut lines = stderr.lines();
    if !lines.any(|line| line.starts_with("ap: NETWORK blocked ")) {
        return Vec::new();
    }
    lines
        .take_while(|line| line.starts_with("  "))
        .map(|line| {
            let (host, rule) = line.trim().split_once("  ").unwrap();
            (host.to_owned(), rule.trim().to_owned())
        })
        .collect()
}

// spec(Run): **Blocked hosts.** When a run ends, `ap` prints the hosts that `NETWORK` blocked and the rule that would allow each one, on standard error.
// spec(Run): It never asks during the run, and it never adds a rule itself.
#[test]
fn a_run_that_ends_lists_the_hosts_it_blocked() {
    let scratch = scratch("blocked");
    scratch.build("closed", &agentfile("NETWORK -\n"));
    scratch.build(
        "opened",
        &agentfile("NETWORK -\nNETWORK +host.ap.internal\n"),
    );
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port();
    let seen = tcp_echo(tcp, "host");
    let script = format!(
        "tcp allowed host.ap.internal {port}\n\
         tcp denied denied.example 443\n\
         tcp denied-again denied.example 443\n\
         tcp literal 192.0.2.7 443\n\
         tcp literal-v6 2001:db8::7 443\n\
         timeout $LIMIT getent ahosts looked-up.example >/dev/null; echo \"lookup $?\"\n"
    );
    let blocked = |host: &str| (host.to_owned(), format!("NETWORK +{host}"));
    let denied = [
        blocked("denied.example"),
        ("192.0.2.7".to_owned(), "NETWORK +192.0.2.7".to_owned()),
        (
            "2001:db8::7".to_owned(),
            "NETWORK +[2001:db8::7]".to_owned(),
        ),
        blocked("looked-up.example"),
    ];
    let unchanged = |agent: &str| {
        let dir = scratch.root.join(agent);
        let files = ["Agentfile", "Agentfile.lock"].map(|file| fs::read(dir.join(file)).unwrap());
        (files, scratch.ap(&["inspect", agent]).stdout)
    };

    for (agent, allowed) in [("closed", "failed"), ("opened", "host:ping")] {
        let before = unchanged(agent);
        let (lines, stdout, stderr, _) = run_to_end(&scratch, agent, &script);
        assert_eq!(
            lines,
            [
                format!("allowed {allowed}").as_str(),
                "denied failed",
                "denied-again failed",
                "literal failed",
                "literal-v6 failed",
                "lookup 2",
            ]
        );
        let mut expected = denied.to_vec();
        if agent == "closed" {
            expected.insert(0, blocked("host.ap.internal"));
        }
        assert_eq!(listed(&stderr), expected, "{stderr}");
        let count = format!("ap: NETWORK blocked {} hosts.", expected.len());
        assert!(stderr.contains(&count), "{stderr}");
        // Nothing else of the run's changes.
        assert_eq!(stdout, "", "{stdout}");
        assert_eq!(unchanged(agent), before, "the run of {agent} changed it");
    }
    assert_eq!(seen.all(), ["tcp ping", "closed"]);

    // A run that blocks nothing lists nothing.
    let quiet = format!("tcp allowed host.ap.internal {port}\n");
    let (lines, _, stderr, _) = run_to_end(&scratch, "opened", &quiet);
    assert_eq!(lines, ["allowed host:ping"]);
    assert!(!stderr.contains("NETWORK"), "{stderr}");
}

// spec(ap logs): `ap logs <run>` shows a run's output and its network decisions.
// spec(ap logs): It prints the run's network decisions after its output, on standard error.
// spec(ap logs): Each line has the time, `allow` or `deny`, the destination, and the rule that decided.
#[test]
fn ap_logs_shows_the_run_s_network_decisions() {
    let scratch = scratch("logs");
    scratch.build(
        "logged",
        &agentfile("NETWORK -\nNETWORK +host.ap.internal\n"),
    );
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port();
    let seen = tcp_echo(tcp, "host");
    let script = format!(
        "tcp allowed host.ap.internal {port}\n\
         tcp denied denied.example 443\n"
    );
    let (lines, _, _, name) = run_to_end(&scratch, "logged", &script);
    assert_eq!(lines, ["allowed host:ping", "denied failed"]);
    assert_eq!(seen.all(), ["tcp ping", "closed"]);
    let logs = scratch.ap(&["logs", &name]);
    assert_eq!(logs.status.code(), Some(0), "{logs:?}");
    let stdout = String::from_utf8(logs.stdout).unwrap();
    let stderr = String::from_utf8(logs.stderr).unwrap();
    // Each decision is a line of its own on standard error: the time, then
    // the decision, the destination, and the rule, apart by two spaces.
    let decisions: Vec<Vec<String>> = (stderr.lines())
        .filter_map(|line| {
            let (time, rest) = line.split_once("  ")?;
            let timed = time.len() == 20 && time.ends_with('Z') && time.as_bytes()[10] == b'T';
            timed.then(|| {
                rest.split("  ")
                    .map(|part| part.trim().to_owned())
                    .collect()
            })
        })
        .collect();
    assert_eq!(
        decisions,
        [
            [
                "allow".to_owned(),
                format!("host.ap.internal:{port}"),
                "NETWORK +host.ap.internal".to_owned()
            ],
            [
                "deny".to_owned(),
                "denied.example".to_owned(),
                "the default".to_owned()
            ],
        ],
        "{stderr}"
    );
    assert!(
        !stdout.contains("allow") && !stdout.contains("deny"),
        "{stdout}"
    );
}

/// Answers each HTTPS request with a 404, over TLS with a certificate for
/// `host.ap.internal` that a new authority signed, and notes its target,
/// and its `Authorization` header after it, if it has one. Returns the
/// authority's certificate, in PEM, and what it noted.
fn https_listener(listener: TcpListener) -> (String, Seen) {
    use rustls::{ServerConnection, StreamOwned};

    let (config, authority) = upstream::tls_config("host.ap.internal");
    let seen = Seen::listen(listener, move |stream, note| {
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let server = ServerConnection::new(Arc::clone(&config)).unwrap();
        let mut stream = BufReader::new(StreamOwned::new(server, stream));
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let mut noting = line.split(' ').nth(1).unwrap_or_default().to_owned();
            let mut header = String::new();
            while stream.read_line(&mut header).unwrap_or(0) > 0 && header != "\r\n" {
                let authorization = (header.split_once(':'))
                    .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"));
                if let Some((_, value)) = authorization {
                    noting = format!("{noting} {}", value.trim());
                }
                header.clear();
            }
            note(noting);
            let answer = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
            if stream.get_mut().write_all(answer).is_err() {
                return;
            }
        }
    });
    (authority, seen)
}

// spec(NETWORK): **Decryption.** The proxy decrypts TLS, with the per-run certificate authority, only where it must.
// spec(NETWORK): on hosts with URL rules, because the rules need the request path
// spec(NETWORK): The proxy verifies an upstream server's certificate against the root certificates compiled into `ap`, plus those in the file that `SSL_CERT_FILE` names in your host's environment.
// spec(ap logs): Each line has the time, `allow` or `deny`, the destination, and the rule that decided.
// spec(ap logs): On a host with URL rules, the rule can also be the request path, or, for traffic that isn't HTTP, the host's URL rules.
#[test]
fn a_url_rule_decides_each_https_request_to_your_host() {
    let scratch = scratch("url");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (pem, seen) = https_listener(listener);
    let rule = format!("+https://host.ap.internal:{port}/allowed");
    scratch.build("url", &agentfile(&format!("NETWORK -\nNETWORK {rule}\n")));
    let url = format!("https://host.ap.internal:{port}");
    // git's client trusts the guest's bundle, which holds the run's
    // authority.
    let script = format!(
        "echo \"allowed $(timeout $LIMIT git ls-remote {url}/allowed/repo 2>&1 | head -1)\"\n\
         echo \"denied $(timeout $LIMIT git ls-remote {url}/denied/repo 2>&1 | head -1)\"\n\
         timeout $LIMIT bash -c 'exec 3<>/dev/tcp/host.ap.internal/{port}' 2>/dev/null\n\
         tcp not-http host.ap.internal {port}\n"
    );
    // Without the listener's authority in `SSL_CERT_FILE`, nothing reaches
    // it.
    let (lines, _, _, _) = run_to_end(&scratch, "url", &script);
    assert!(lines[0].contains("unable to access"), "{lines:?}");
    assert_eq!(seen.all(), Vec::<String>::new());

    scratch.trust(&pem);
    let (lines, _, errors, name) = run_to_end(&scratch, "url", &script);
    // The allowed request reached the listener, which doesn't know the
    // repository. The denied one didn't, and the guest's connection reset.
    // So did the connection that isn't HTTP. One that sent nothing and
    // closed was refused by nothing, and has no line.
    assert!(
        lines[0].starts_with("allowed ") && lines[0].contains("not found"),
        "{lines:?}"
    );
    assert!(
        lines[1].starts_with("denied ") && lines[1].contains("unable to access"),
        "{lines:?}"
    );
    assert_eq!(lines[2], "not-http failed", "{lines:?}");
    assert_eq!(
        seen.all(),
        ["/allowed/repo/info/refs?service=git-upload-pack"]
    );
    let logs = scratch.ap(&["logs", &name]);
    let stderr = String::from_utf8(logs.stderr).unwrap();
    let decisions: Vec<&str> = (stderr.lines())
        .filter(|line| line.get(..20).is_some_and(|time| time.ends_with('Z')))
        .filter_map(|line| line.split_once("  ").map(|(_, rest)| rest))
        .collect();
    let host = format!("host.ap.internal:{port}");
    assert_eq!(
        decisions,
        [
            format!("allow  {host}  NETWORK {rule}"),
            format!("deny   {host}  the default"),
            format!("deny   {host}  the host's URL rules, which only HTTP meets"),
        ],
        "{stderr}"
    );
    // A rule for the host would allow the denied request. No rule would
    // allow what isn't HTTP.
    assert_eq!(
        listed(&errors),
        [(
            "host.ap.internal".to_owned(),
            "NETWORK +host.ap.internal".to_owned()
        )],
        "{errors}"
    );
}

const SECRET_VALUE: &str = "real-secret-0c4e7f";

// spec(SECRET): on TLS connections to the secret's bound hosts
// spec(NETWORK): on a hidden secret's bound hosts and on the hosts of `AUTH key`, to inject the value
// spec(SECRET): The egress proxy replaces the placeholder with the real value only under both of these conditions.
#[test]
fn a_hidden_secret_s_value_reaches_its_bound_host_from_the_network_process_alone() {
    let scratch = scratch("secret");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (pem, seen) = https_listener(listener);
    scratch.trust(&pem);
    scratch.build(
        "secret",
        &agentfile("NETWORK -\nNETWORK +host.ap.internal\nSECRET API_TOKEN @host.ap.internal\n"),
    );
    let mut command = scratch.command(&["run", "secret", "-p", "Use the secret."]);
    let Run {
        process: run,
        report,
        name,
        ..
    } = Run::start(&scratch, command.env("API_TOKEN", SECRET_VALUE));
    assert!(!report.contains(SECRET_VALUE), "{report}");

    // Neither the network process's arguments nor its environment hold the
    // value, which reached it another way.
    let network = network_processes(run.0.id());
    assert_eq!(network.len(), 1, "{network:?}");
    let held = arguments_and_environment(network[0]).unwrap();
    let holds = (held.windows(SECRET_VALUE.len())).any(|w| w == SECRET_VALUE.as_bytes());
    assert!(!holds, "the network process was started with the value");
    assert!(
        (held.split(|&byte| byte == 0)).any(|variable| variable.starts_with(b"SSL_CERT_FILE=")),
        "the network process has no environment"
    );

    // git in the guest sends the placeholder, and the listener gets the
    // value.
    let url = format!("https://host.ap.internal:{port}/repo");
    let script = format!(
        "echo \"held ${{#API_TOKEN}}\"\n\
         timeout $LIMIT git -c \"http.extraHeader=Authorization: Bearer $API_TOKEN\" \
         ls-remote {url} 2>&1 | head -1\n"
    );
    let lines = scratch.try_network(&name, &script);
    assert_eq!(lines[0], "held 32", "{lines:?}");
    scratch.stop(&name, run);
    assert_eq!(
        seen.all(),
        [format!(
            "/repo/info/refs?service=git-upload-pack Bearer {SECRET_VALUE}"
        )]
    );
}

const SIGSYS: i32 = 31;
/// What the process says of an attempt that macOS's sandbox refuses.
const DENIED: &str = "denied";
const ATTEMPT_VARIABLE: &str = "AP_CONNECTS_ATTEMPT";
const TARGET_VARIABLE: &str = "AP_CONNECTS_TARGET";
const LINK_VARIABLE: &str = "AP_CONNECTS_LINK";
const PEERS_VARIABLE: &str = "AP_CONNECTS_PEERS";
/// How long the check waits for a confined process to say something: a
/// guard against a hang, far past the slowest run seen.
const QUIET: Duration = Duration::from_secs(120);

unsafe extern "C" {
    fn fork() -> c_int;
    fn _exit(status: c_int) -> !;
}

/// What the confined process tries.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Attempt {
    /// Connects to a listener on each of this host's loopback addresses,
    /// which it may.
    Connect,
    Fork,
    Run,
    Open,
    Create,
    /// Binds an address, as a server does first.
    Bind,
    /// Listens without a bind, which takes any free port.
    Listen,
    /// Connects to a Unix socket that another process listens on. Linux
    /// refuses to make the socket, and macOS refuses each use of it.
    UnixConnect,
    UnixBind,
    UnixSend,
}

const ATTEMPTS: [Attempt; 10] = [
    Attempt::Connect,
    Attempt::Fork,
    Attempt::Run,
    Attempt::Open,
    Attempt::Create,
    Attempt::Bind,
    Attempt::Listen,
    Attempt::UnixConnect,
    Attempt::UnixBind,
    Attempt::UnixSend,
];

impl Attempt {
    fn name(self) -> &'static str {
        match self {
            Attempt::Connect => "connect",
            Attempt::Fork => "fork",
            Attempt::Run => "run",
            Attempt::Open => "open",
            Attempt::Create => "create",
            Attempt::Bind => "bind",
            Attempt::Listen => "listen",
            Attempt::UnixConnect => "unix-connect",
            Attempt::UnixBind => "unix-bind",
            Attempt::UnixSend => "unix-send",
        }
    }

    fn from_name(name: &str) -> Self {
        ATTEMPTS
            .into_iter()
            .find(|attempt| attempt.name() == name)
            .unwrap()
    }

    /// Makes the attempt, and says how the call came back. A process the
    /// filter kills never says anything.
    fn make(self, target: &Path, peers: &Peers) -> String {
        let result = match self {
            Attempt::Connect => {
                (peers.internet.iter()).try_for_each(|peer| TcpStream::connect(peer).map(drop))
            }
            // SAFETY: the child only calls `_exit`, which is safe after a
            // fork.
            Attempt::Fork => match unsafe { fork() } {
                -1 => Err(io::Error::last_os_error()),
                // SAFETY: this is the child, as above.
                0 => unsafe { _exit(0) },
                _ => Ok(()),
            },
            // The target isn't executable, so a program the kernel starts
            // comes back with an error.
            Attempt::Run => Err(Command::new(target).exec()),
            Attempt::Open => File::open(target).map(drop),
            Attempt::Create => File::create(target.with_extension("new")).map(drop),
            // A TCP listener sets an option first, which Linux refuses too.
            Attempt::Bind => UdpSocket::bind("127.0.0.1:0").map(drop),
            Attempt::Listen => {
                // SAFETY: plain calls, whose results are checked.
                match unsafe { libc::listen(libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0), 1) }
                {
                    0 => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                }
            }
            Attempt::UnixConnect => UnixStream::connect(&peers.unix).map(drop),
            Attempt::UnixBind => UnixDatagram::bind(peers.unix.with_extension("new")).map(drop),
            Attempt::UnixSend => UnixDatagram::unbound()
                .and_then(|from| from.send_to(b"ping", &peers.unix).map(drop)),
        };
        match result {
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => DENIED.to_owned(),
            result => format!("went through: {result:?}"),
        }
    }
}

/// What listens on this host for the attempts to connect to.
struct Peers {
    /// An IPv4 and an IPv6 address.
    internet: Vec<SocketAddr>,
    unix: PathBuf,
}

impl Peers {
    /// The peers in the variable that [`attempt`] sets, with a space between.
    fn from_environment() -> Peers {
        let peers = env::var(PEERS_VARIABLE).unwrap();
        let (unix, internet) = peers.split_once(' ').unwrap();
        Peers {
            internet: (internet.split(' ').map(|peer| peer.parse().unwrap())).collect(),
            unix: unix.into(),
        }
    }

    fn to_variable(&self) -> String {
        let internet = self.internet.iter().map(SocketAddr::to_string);
        let unix = self.unix.to_str().unwrap().to_owned();
        ([unix].into_iter().chain(internet).collect::<Vec<_>>()).join(" ")
    }
}

/// An ARP request from the guest for the gateway's address.
fn arp_request() -> Vec<u8> {
    let mut frame = net::GATEWAY_MAC.to_vec();
    frame.extend(net::MAC);
    frame.extend([0x08, 0x06, 0, 1, 8, 0, 6, 4, 0, 1]);
    frame.extend(net::MAC);
    frame.extend(net::IPV4.octets());
    frame.extend([0; 6]);
    frame.extend(net::IPV4_GATEWAY.octets());
    frame
}

/// The process that confines itself as the network process does when it
/// may connect, makes one attempt, and then serves its link, when a test
/// starts this program again with [`LINK_VARIABLE`] set. It runs before the
/// test harness, so that it is the process's only thread, as it is in `ap`.
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
static NETWORK_PROCESS: extern "C" fn() = connecting_network_process;

extern "C" fn connecting_network_process() {
    let Some(fd) = env::var_os(LINK_VARIABLE) else {
        return;
    };
    vmm::confine::own_process(|| {
        let attempt = Attempt::from_name(&env::var(ATTEMPT_VARIABLE).unwrap());
        let target = PathBuf::from(env::var_os(TARGET_VARIABLE).unwrap());
        let peers = Peers::from_environment();
        let fd: i32 = fd.to_str().unwrap().parse().unwrap();
        // SAFETY: the parent passed this descriptor for this process alone.
        let link = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let mut stack = ap::network::stack();
        #[cfg(target_os = "linux")]
        assert!(
            t1::alone(),
            "the network process has threads it doesn't own"
        );
        ap::network::confine_connecting(link.as_fd()).unwrap();
        let attempting = format!("attempting {}", attempt.name());
        (&link).write_all(attempting.as_bytes()).unwrap();
        let outcome = attempt.make(&target, &peers);
        (&link).write_all(outcome.as_bytes()).unwrap();
        // Four megabytes held in small blocks grow the heap, as serving a busy
        // guest does.
        let pages: Vec<Vec<u8>> = (0..1024).map(|_| vec![1; 4096]).collect();
        std::hint::black_box(&pages);
        let mut resolver = ap::network::resolver(&["--".into(), "+".into()]).unwrap();
        ap::network::serve(&link, &mut stack, &mut resolver).unwrap();
        0
    });
}

/// Makes one attempt in its own process, and returns how that process
/// ended, and what it said on its link, with `answered ARP` once it answers
/// the request this side sends after its outcome. A process that stays quiet
/// for [`QUIET`] is an error.
fn attempt(
    directory: &Path,
    attempt: Attempt,
    peers: &Peers,
) -> Result<(ExitStatus, Vec<String>), String> {
    let (mine, theirs) = ap::network::link().unwrap();
    let mine = UnixDatagram::from(mine);
    mine.set_read_timeout(Some(QUIET)).unwrap();
    let target = directory.join("unrelated");
    fs::write(&target, "a host file the network process doesn't need").unwrap();
    let mut command = Command::new(env::current_exe().unwrap());
    let copy = share::inheritable(&mut command, theirs.as_fd()).unwrap();
    drop(theirs);
    command
        .env(ATTEMPT_VARIABLE, attempt.name())
        .env(TARGET_VARIABLE, &target)
        .env(PEERS_VARIABLE, peers.to_variable())
        .env(LINK_VARIABLE, copy.as_raw_fd().to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    drop(copy);
    let mut said = Vec::new();
    let mut buffer = [0; 2048];
    loop {
        let message = match mine.recv(&mut buffer) {
            Ok(len @ 1..) => &buffer[..len],
            // A stop and a resume end a read that has a timeout, and `xtask`
            // pauses this program so while a bench runs.
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{}: the wait for the process ran out after {QUIET:?}, said {said:?}",
                    attempt.name()
                ));
            }
            // A read of nothing is the end of the link: the process has died.
            _ => break,
        };
        if message.get(12..14) == Some(&[0x08, 0x06]) {
            said.push("answered ARP".to_owned());
            break;
        }
        said.push(String::from_utf8_lossy(message).into_owned());
        if said.len() == 2 {
            let _ = mine.send(&arp_request());
        }
    }
    drop(mine);
    Ok((child.wait().unwrap(), said))
}

#[test]
fn a_network_process_that_may_connect_still_can_t_start_a_process_open_a_file_or_listen() {
    let directory = target::tmp().join(format!("connects-confined-{}", process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    let (tcp4, tcp6, _) = one_port();
    // A Unix socket's address has room for a short path alone.
    let unix = PathBuf::from(format!("/tmp/t1-connects-{}.sock", process::id()));
    let _ = fs::remove_file(&unix);
    let _listener = UnixListener::bind(&unix).unwrap();
    let peers = Peers {
        internet: [&tcp4, &tcp6].map(|tcp| tcp.local_addr().unwrap()).into(),
        unix,
    };
    let mut failures = Vec::new();
    for each in ATTEMPTS {
        let (exit, said) = match attempt(&directory, each, &peers) {
            Ok(ended) => ended,
            Err(failure) => {
                failures.push(failure);
                continue;
            }
        };
        println!("{}: {exit:?}, {said:?}", each.name());
        let name = each.name();
        let attempting = format!("attempting {name}");
        let passed = match each {
            Attempt::Connect => {
                said == [attempting.as_str(), "went through: Ok(())", "answered ARP"]
            }
            _ if cfg!(target_os = "macos") => {
                exit.success() && said == [attempting.as_str(), DENIED, "answered ARP"]
            }
            _ => exit.signal() == Some(SIGSYS) && said == [attempting.as_str()],
        };
        if !passed {
            failures.push(format!("{name}: {exit:?}, said {said:?}"));
        }
    }
    let _ = fs::remove_file(&peers.unix);
    let _ = fs::remove_dir_all(&directory);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
