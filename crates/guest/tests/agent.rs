//! The guest agent against a fake channel, running real programs.

#![cfg(target_os = "linux")]

use guest::agent::{self, Split};
use guest::linux::O_NONBLOCK;
use guest::protocol::{GuestFile, MAX_OUTPUT, ProtocolError, Servers, ToGuest, ToHost};
use guest::session;
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Tests run on threads of one process, and a running `serve` reaps any child
/// of it, so they take turns with it, and with any test that starts a child.
static TURN: Mutex<()> = Mutex::new(());

fn serve(channel: &mut impl Split) -> Result<(), ProtocolError> {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    agent::serve(channel, None, |_, _, _| None, |_| None)
}

/// Fails the test instead of the machine when a program floods the channel.
const MAX_RECORDED: usize = 16 * 1024 * 1024;

/// The host's end: what it sent, and what the guest said back.
struct FakeChannel {
    from_host: Cursor<Vec<u8>>,
    to_host: Vec<u8>,
}

impl FakeChannel {
    fn sending(requests: &[ToGuest]) -> FakeChannel {
        let mut wire = Vec::new();
        for request in requests {
            request.write(&mut wire).unwrap();
        }
        FakeChannel::with_bytes(wire)
    }

    fn with_bytes(from_host: Vec<u8>) -> FakeChannel {
        FakeChannel {
            from_host: Cursor::new(from_host),
            to_host: Vec::new(),
        }
    }

    fn reports(&self) -> Vec<ToHost> {
        let mut wire = Cursor::new(&self.to_host);
        let mut reports = Vec::new();
        while let Some(report) = ToHost::read(&mut wire).unwrap() {
            reports.push(report);
        }
        reports
    }
}

impl Read for FakeChannel {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.from_host.read(buffer)
    }
}

impl Split for FakeChannel {}

impl Write for FakeChannel {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.to_host.len() + bytes.len() > MAX_RECORDED {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        self.to_host.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn request(argv: &[&str]) -> ToGuest {
    ToGuest::Run {
        argv: argv.iter().map(|arg| arg.as_bytes().to_vec()).collect(),
    }
}

fn run(argv: &[&str]) -> Vec<ToHost> {
    let mut channel = FakeChannel::sending(&[request(argv)]);
    serve(&mut channel).unwrap();
    channel.reports()
}

fn shell(script: &str) -> Vec<ToHost> {
    run(&["sh", "-c", script])
}

fn stdout(reports: &[ToHost]) -> Vec<u8> {
    let chunks = reports.iter().filter_map(|report| match report {
        ToHost::Stdout(bytes) => Some(bytes.as_slice()),
        _ => None,
    });
    chunks.flatten().copied().collect()
}

fn stderr(reports: &[ToHost]) -> Vec<u8> {
    let chunks = reports.iter().filter_map(|report| match report {
        ToHost::Stderr(bytes) => Some(bytes.as_slice()),
        _ => None,
    });
    chunks.flatten().copied().collect()
}

/// The status, which must be the last report and the only one of its kind.
fn status(reports: &[ToHost]) -> u8 {
    let exits = reports
        .iter()
        .filter(|report| matches!(report, ToHost::Exited(_)))
        .count();
    assert_eq!(exits, 1, "{reports:?}");
    match reports.last() {
        Some(ToHost::Exited(status)) => *status,
        other => panic!("the last report was {other:?}"),
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("agent");
    fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

#[test]
fn stdout_and_stderr_stay_separate() {
    let reports = shell("printf out; printf err >&2; printf more; printf again >&2");
    assert_eq!(stdout(&reports), b"outmore");
    assert_eq!(stderr(&reports), b"erragain");
    assert_eq!(status(&reports), 0);
}

#[test]
fn a_program_that_succeeds_reports_0() {
    assert_eq!(status(&shell("exit 0")), 0);
}

#[test]
fn a_program_that_fails_reports_its_status() {
    assert_eq!(status(&shell("exit 2")), 2);
    assert_eq!(status(&shell("exit 255")), 255);
}

#[test]
fn a_file_that_cannot_be_executed_reports_126() {
    let file = scratch("not-executable");
    fs::write(&file, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(run(&[file.to_str().unwrap()]), [ToHost::Exited(126)]);
}

#[test]
fn a_directory_reports_126() {
    let dir = scratch("a-directory");
    fs::create_dir_all(&dir).unwrap();
    assert_eq!(run(&[dir.to_str().unwrap()]), [ToHost::Exited(126)]);
}

#[test]
fn a_missing_program_reports_127() {
    assert_eq!(run(&["/no/such/program"]), [ToHost::Exited(127)]);
    assert_eq!(run(&["no-such-program-on-path"]), [ToHost::Exited(127)]);
    assert_eq!(run(&[""]), [ToHost::Exited(127)]);
}

#[test]
fn a_signal_reports_128_plus_its_number() {
    assert_eq!(status(&shell("kill -TERM $$")), 128 + 15);
    assert_eq!(status(&shell("kill -KILL $$")), 128 + 9);
}

#[test]
fn arguments_arrive_as_exact_bytes() {
    let mut channel = FakeChannel::sending(&[ToGuest::Run {
        argv: vec![
            b"sh".to_vec(),
            b"-c".to_vec(),
            b"printf %s \"$1\"".to_vec(),
            b"name".to_vec(),
            b"a \xff b".to_vec(),
        ],
    }]);
    serve(&mut channel).unwrap();
    assert_eq!(stdout(&channel.reports()), b"a \xff b");
}

#[test]
fn large_output_arrives_whole_in_chunks_that_fit() {
    let reports = shell("head -c 1000000 /dev/zero; head -c 1000000 /dev/zero >&2");
    assert_eq!(stdout(&reports).len(), 1_000_000);
    assert_eq!(stderr(&reports).len(), 1_000_000);
    assert_eq!(status(&reports), 0);
    for report in &reports {
        if let ToHost::Stdout(bytes) | ToHost::Stderr(bytes) = report {
            assert!(bytes.len() <= MAX_OUTPUT);
            assert!(!bytes.is_empty());
        }
    }
}

#[test]
fn the_guest_gives_the_program_no_input() {
    let reports = shell("cat; echo done");
    assert_eq!(stdout(&reports), b"done\n");
}

/// A background job can hold the pipes open for as long as it likes, and the
/// program may be quiet for a while before it ends.
#[test]
fn a_background_job_does_not_hold_back_the_status() {
    for script in [
        "printf out; sleep 30 & exit 3",
        "printf out; sleep 30 & sleep 0.2; exit 3",
    ] {
        let started = Instant::now();
        let reports = shell(script);
        assert!(started.elapsed() < Duration::from_secs(15), "{script}");
        assert_eq!(stdout(&reports), b"out", "{script}");
        assert_eq!(status(&reports), 3, "{script}");
    }
}

/// Neither a flood nor a trickle from a background job may delay the status.
#[test]
fn a_background_job_that_keeps_writing_does_not_hold_back_the_status() {
    for script in [
        "yes &\nexit 7",
        "while echo x; do sleep 0.01; done &\nexit 7",
    ] {
        let started = Instant::now();
        let reports = shell(script);
        assert!(started.elapsed() < Duration::from_secs(15), "{script}");
        assert_eq!(status(&reports), 7, "{script}");
    }
}

/// A host that reads slowly must not cost a finished program its output.
#[test]
fn a_slow_host_still_gets_all_of_a_finished_programs_output() {
    struct SlowHost(FakeChannel);

    impl Read for SlowHost {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.read(buffer)
        }
    }

    impl Split for SlowHost {}

    impl Write for SlowHost {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            #[expect(
                clippy::disallowed_methods,
                reason = "a host that reads slowly is what this test is about"
            )]
            std::thread::sleep(Duration::from_millis(30));
            self.0.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let script = "head -c 60000 /dev/zero; head -c 60000 /dev/zero >&2";
    let mut channel = SlowHost(FakeChannel::sending(&[request(&["sh", "-c", script])]));
    serve(&mut channel).unwrap();
    let reports = channel.0.reports();
    assert_eq!(stdout(&reports).len(), 60_000);
    assert_eq!(stderr(&reports).len(), 60_000);
    assert_eq!(status(&reports), 0);
}

#[test]
fn requests_run_one_after_another() {
    let mut channel = FakeChannel::sending(&[request(&["sh", "-c", "exit 4"]), request(&["true"])]);
    serve(&mut channel).unwrap();
    assert_eq!(channel.reports(), [ToHost::Exited(4), ToHost::Exited(0)]);
}

#[test]
fn a_host_that_hangs_up_ends_the_agent_cleanly() {
    let mut channel = FakeChannel::sending(&[]);
    serve(&mut channel).unwrap();
    assert!(channel.reports().is_empty());
}

#[test]
fn an_unknown_frame_is_refused_and_runs_nothing_after_it() {
    let marker = scratch("after-unknown");
    let _ = fs::remove_file(&marker);
    let mut wire = vec![1, 0, 0, 0, 0x7F];
    request(&["touch", marker.to_str().unwrap()])
        .write(&mut wire)
        .unwrap();
    let mut channel = FakeChannel::with_bytes(wire);
    assert!(matches!(
        serve(&mut channel),
        Err(ProtocolError::UnknownTag(0x7F))
    ));
    assert!(channel.reports().is_empty());
    assert!(!marker.exists());
}

#[test]
fn an_oversized_frame_is_refused() {
    let mut channel = FakeChannel::with_bytes(u32::MAX.to_le_bytes().to_vec());
    assert!(matches!(
        serve(&mut channel),
        Err(ProtocolError::TooLarge(_))
    ));
    assert!(channel.reports().is_empty());
}

/// Writes fail from the first byte, as they do once the host has gone.
struct DeadHost(Cursor<Vec<u8>>);

impl Read for DeadHost {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Split for DeadHost {}

impl Write for DeadHost {
    fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_host_that_stops_listening_is_an_error() {
    let mut wire = Vec::new();
    request(&["sh", "-c", "exit 0"]).write(&mut wire).unwrap();
    let mut channel = DeadHost(Cursor::new(wire));
    assert!(matches!(serve(&mut channel), Err(ProtocolError::Io(_))));
}

const AUTHORITY: &[u8] = b"-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";

fn fresh_root(name: &str) -> PathBuf {
    let root = scratch(name);
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn trust_adds_the_authority_after_the_roots_in_the_bundle() {
    let root = fresh_root("trust-appends");
    let certs = root.join("etc/ssl/certs");
    fs::create_dir_all(&certs).unwrap();
    // A bundle whose last line has no newline still gets the authority on a
    // line of its own.
    fs::write(certs.join("ca-certificates.crt"), b"roots").unwrap();
    agent::trust(&root, AUTHORITY).unwrap();
    let bundle = fs::read(certs.join("ca-certificates.crt")).unwrap();
    assert_eq!(bundle, [&b"roots\n"[..], AUTHORITY].concat());
}

#[test]
fn trust_makes_a_bundle_when_the_root_has_none() {
    let root = fresh_root("trust-makes");
    agent::trust(&root, AUTHORITY).unwrap();
    let bundle = root.join("etc/ssl/certs/ca-certificates.crt");
    assert_eq!(fs::read(&bundle).unwrap(), AUTHORITY);
    let mode = fs::metadata(&bundle).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644);
}

#[test]
fn trust_refuses_a_bundle_that_is_a_symlink() {
    let root = fresh_root("trust-symlink");
    let certs = root.join("etc/ssl/certs");
    fs::create_dir_all(&certs).unwrap();
    let target = root.join("elsewhere");
    fs::write(&target, b"kept").unwrap();
    std::os::unix::fs::symlink(&target, certs.join("ca-certificates.crt")).unwrap();
    assert!(agent::trust(&root, AUTHORITY).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"kept");
}

#[test]
fn trust_gives_chromium_the_authority_in_its_policy_when_the_root_has_chromium() {
    let root = fresh_root("trust-chromium");
    let policy = root.join(agent::POLICY.trim_start_matches('/'));
    agent::trust(&root, AUTHORITY).unwrap();
    assert!(!root.join("etc/chromium").exists());

    fs::create_dir_all(root.join("etc/chromium")).unwrap();
    // A run replaces what the policy held, so only its own authority is
    // trusted.
    fs::create_dir_all(policy.parent().unwrap()).unwrap();
    fs::write(&policy, br#"{"CACertificates":["old","older"]}"#).unwrap();
    fs::set_permissions(&policy, fs::Permissions::from_mode(0o644)).unwrap();
    let authority = b"-----BEGIN CERTIFICATE-----\nMIIB\r\nAbC+/=\n-----END CERTIFICATE-----\n";
    agent::trust(&root, authority).unwrap();
    assert_eq!(
        fs::read_to_string(&policy).unwrap(),
        "{\"CACertificates\":[\"MIIBAbC+/=\"]}\n"
    );
    let mode = fs::metadata(&policy).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644);
}

#[test]
fn trust_refuses_a_policy_that_is_a_symlink() {
    let root = fresh_root("trust-policy-symlink");
    let policy = root.join(agent::POLICY.trim_start_matches('/'));
    fs::create_dir_all(policy.parent().unwrap()).unwrap();
    let target = root.join("elsewhere");
    fs::write(&target, b"kept").unwrap();
    std::os::unix::fs::symlink(&target, &policy).unwrap();
    assert!(agent::trust(&root, AUTHORITY).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"kept");
}

#[test]
fn the_bundle_variables_name_the_bundle_and_win_over_env() {
    let mut env = vec![
        (b"SSL_CERT_FILE".to_vec(), b"/mine.pem".to_vec()),
        (b"KEPT".to_vec(), b"yes".to_vec()),
    ];
    agent::name_bundle(&mut env);
    let mut names: Vec<&[u8]> = env.iter().map(|(key, _)| key.as_slice()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            &b"CURL_CA_BUNDLE"[..],
            b"GIT_SSL_CAINFO",
            b"KEPT",
            b"NODE_EXTRA_CA_CERTS",
            b"REQUESTS_CA_BUNDLE",
            b"SSL_CERT_FILE",
        ]
    );
    for (key, value) in &env {
        match key.as_slice() {
            b"KEPT" => assert_eq!(value, b"yes"),
            _ => assert_eq!(value, agent::BUNDLE.as_bytes()),
        }
    }
}

#[test]
fn the_display_variables_name_the_desktop_s_socket_and_win_over_env() {
    let mut env = vec![
        (b"WAYLAND_DISPLAY".to_vec(), b"wayland-9".to_vec()),
        (b"KEPT".to_vec(), b"yes".to_vec()),
    ];
    agent::name_display(&mut env);
    env.sort();
    assert_eq!(
        env,
        [
            (b"DISPLAY".to_vec(), b":0".to_vec()),
            (b"KEPT".to_vec(), b"yes".to_vec()),
            (b"WAYLAND_DISPLAY".to_vec(), b"wayland-0".to_vec()),
            (b"XDG_RUNTIME_DIR".to_vec(), b"/run/user/1000".to_vec()),
        ]
    );
}

fn guest_file(path: &str, contents: &[u8]) -> GuestFile {
    GuestFile {
        path: path.as_bytes().to_vec(),
        contents: contents.to_vec(),
    }
}

#[test]
fn a_file_the_host_gives_is_written_in_the_root() {
    let root = fresh_root("place-new");
    fs::create_dir_all(root.join("home/agent")).unwrap();
    agent::place(&root, &guest_file("/home/agent/.claude.json", b"{}\n")).unwrap();
    let path = root.join("home/agent/.claude.json");
    assert_eq!(fs::read(&path).unwrap(), b"{}\n");
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644);
}

#[test]
fn a_file_the_host_gives_gets_the_directories_above_it() {
    let root = fresh_root("place-directories");
    agent::place(&root, &guest_file("/etc/codex/config.toml", b"in")).unwrap();
    assert_eq!(fs::read(root.join("etc/codex/config.toml")).unwrap(), b"in");
}

#[test]
fn a_file_the_host_gives_replaces_what_the_root_held() {
    let root = fresh_root("place-replaces");
    fs::create_dir_all(root.join("home/agent")).unwrap();
    let path = root.join("home/agent/.claude.json");
    fs::write(&path, b"a longer file that the new one replaces").unwrap();
    agent::place(&root, &guest_file("/home/agent/.claude.json", b"{}\n")).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"{}\n");
}

#[test]
fn a_file_the_host_gives_stays_in_the_root_whatever_its_slashes() {
    let root = fresh_root("place-slashes");
    fs::create_dir_all(root.join("etc")).unwrap();
    agent::place(&root, &guest_file("//etc/placed", b"in")).unwrap();
    assert_eq!(fs::read(root.join("etc/placed")).unwrap(), b"in");
}

#[test]
fn a_file_the_host_gives_isnt_written_through_a_symlink() {
    let root = fresh_root("place-symlink");
    fs::create_dir_all(root.join("home/agent")).unwrap();
    let target = root.join("elsewhere");
    fs::write(&target, b"kept").unwrap();
    std::os::unix::fs::symlink(&target, root.join("home/agent/.claude.json")).unwrap();
    assert!(agent::place(&root, &guest_file("/home/agent/.claude.json", b"{}\n")).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"kept");
}

/// A harness's configuration in `dir/config`, whose `mcp_config.json` names
/// `notes` and `ap`, and the servers to wait for, with their directories in
/// `dir/mcp`.
fn servers_in(dir: &Path) -> Servers {
    let config = dir.join("config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("mcp_config.json"),
        br#"{"mcpServers": {"notes": {}, "ap": {}}}"#,
    )
    .unwrap();
    Servers {
        config: config.to_str().unwrap().to_owned(),
        started: dir.join("mcp").to_str().unwrap().to_owned(),
    }
}

// spec(MCP under Antigravity): A server that doesn't start holds the first prompt until those 15 seconds have passed.
#[test]
fn the_wait_for_servers_lasts_the_limit_when_one_never_starts() {
    assert_eq!(session::SERVERS_WITHIN, Duration::from_secs(15));
    let dir = fresh_root("servers-stuck");
    let servers = servers_in(&dir);
    fs::create_dir_all(dir.join("mcp/ap")).unwrap();
    let within = Duration::from_millis(300);
    let start = Instant::now();
    agent::wait_for_servers(&servers, within);
    assert!(start.elapsed() >= within, "{:?}", start.elapsed());
}

// spec(MCP under Antigravity): In an Antigravity session, the first prompt sees every server in that file that starts within 15 seconds of Antigravity opening its session, because `ap` holds the prompt until Antigravity lists each server's tools in `~/.gemini/antigravity-cli/mcp`.
#[test]
fn the_wait_for_servers_ends_once_each_has_its_directory() {
    let dir = fresh_root("servers-started");
    let servers = servers_in(&dir);
    fs::create_dir_all(dir.join("mcp/ap")).unwrap();
    // The limit only guards against a hang: the directory ends the wait.
    let within = Duration::from_secs(60);
    let waiting = std::thread::spawn({
        let servers = servers.clone();
        move || {
            let start = Instant::now();
            agent::wait_for_servers(&servers, within);
            start.elapsed()
        }
    });
    fs::create_dir_all(dir.join("mcp/notes")).unwrap();
    let waited = waiting.join().unwrap();
    assert!(waited < within, "{waited:?}");
}

// spec(MCP under Antigravity): In an Antigravity session, `ap` holds the first prompt too for each server in the `mcp_config.json` of a plugin in `~/.gemini/config/plugins`, so the prompt sees each one that starts within those 15 seconds.
// spec(MCP under Antigravity): A plugin that is turned off, as `agy plugin disable` does, doesn't hold the prompt, because Antigravity starts none of its servers.
#[test]
fn the_wait_for_servers_counts_those_of_each_plugin_that_is_on() {
    let dir = fresh_root("servers-plugins");
    let servers = servers_in(&dir);
    let config = Path::new(&servers.config);
    for plugin in ["my.tools", "spare"] {
        let plugin = config.join("plugins").join(plugin);
        fs::create_dir_all(&plugin).unwrap();
        fs::write(
            plugin.join("mcp_config.json"),
            br#"{"mcpServers": {"jot": {}}}"#,
        )
        .unwrap();
    }
    for started in ["notes", "ap", "my_tools_jot"] {
        fs::create_dir_all(dir.join("mcp").join(started)).unwrap();
    }
    // `spare`'s server never starts, and holds the wait until it is off.
    let short = Duration::from_millis(300);
    let start = Instant::now();
    agent::wait_for_servers(&servers, short);
    assert!(start.elapsed() >= short, "{:?}", start.elapsed());
    fs::write(
        config.join("config.json"),
        br#"{"plugins": {"my.tools": {"enabled": true}, "spare": {"enabled": false}}}"#,
    )
    .unwrap();
    let long = Duration::from_secs(60);
    let start = Instant::now();
    agent::wait_for_servers(&servers, long);
    assert!(start.elapsed() < long, "{:?}", start.elapsed());
    // The other plugin's server still counts.
    fs::remove_dir(dir.join("mcp/my_tools_jot")).unwrap();
    let start = Instant::now();
    agent::wait_for_servers(&servers, short);
    assert!(start.elapsed() >= short, "{:?}", start.elapsed());
}

// spec(MCP under Antigravity): In an Antigravity session, a server whose `disabled` is true in each file that names it, as `agy mcp disable` sets it, doesn't hold the first prompt, because Antigravity starts that server but offers the model none of its tools.
#[test]
fn the_wait_for_servers_leaves_out_one_that_is_off() {
    let dir = fresh_root("servers-off");
    let servers = servers_in(&dir);
    let config = Path::new(&servers.config);
    for started in ["notes", "tools_notes"] {
        fs::create_dir_all(dir.join("mcp").join(started)).unwrap();
    }
    let short = Duration::from_millis(300);
    let long = Duration::from_secs(60);
    // `spare` never starts. Antigravity 1.5.30 starts no server whose
    // `disabled` has the wrong type, and takes a `null` as no value.
    for (disabled, holds) in [
        ("true", false),
        (r#""true""#, false),
        ("1", false),
        ("false", true),
        ("null", true),
    ] {
        let both =
            format!(r#"{{"mcpServers": {{"notes": {{}}, "spare": {{"disabled": {disabled}}}}}}}"#);
        let one = r#"{"mcpServers": {"notes": {}}}"#;
        for (user, plugin) in [(both.as_str(), one), (one, both.as_str())] {
            write_at(config.join("mcp_config.json"), user);
            write_at(config.join("plugins/tools/mcp_config.json"), plugin);
            let within = if holds { short } else { long };
            let start = Instant::now();
            agent::wait_for_servers(&servers, within);
            assert_eq!(start.elapsed() >= within, holds, "{user} {plugin}");
        }
    }
}

/// Asserts that `command` starts the server `name` that the project at `sub`
/// lists, and whether it, which never starts here, `holds` the first prompt.
fn assert_project_server(servers: &Servers, sub: &Path, name: &str, command: &str, holds: bool) {
    let added = agent::add_project_servers(servers, &[sub.to_owned()])
        .unwrap()
        .unwrap();
    let file = fs::read(Path::new(&servers.config).join("mcp_config.json")).unwrap();
    let listed = session::named_servers(&file, None);
    let (_, server) = listed.iter().find(|(listed, _)| listed == name).unwrap();
    let started = server.get("command").and_then(|command| command.as_str());
    assert_eq!(started, Some(command));
    let within = match holds {
        true => Duration::from_millis(300),
        // The limit only guards against a hang.
        false => Duration::from_secs(60),
    };
    let start = Instant::now();
    agent::wait_for_servers(servers, within);
    assert_eq!(start.elapsed() >= within, holds, "{server:?}");
    added.take_out().unwrap();
}

/// An entry of an `mcp_config.json` that is on, and one that is off. `@` is for
/// its command.
const ON: &str = r#"{"command": "@"}"#;
const OFF: &str = r#"{"command": "@", "disabled": true}"#;

/// An `mcp_config.json` with `entry`, which `command` starts, as `jot`.
fn jot(command: &str, entry: &str) -> String {
    let entry = entry.replace('@', command);
    format!(r#"{{"mcpServers": {{"jot": {entry}}}}}"#)
}

// spec(MCP under Antigravity): Where several of the project's files have a server of the same name, the `disabled` of the last in that order says whether the first prompt waits for it, because that one decides whether Antigravity offers the model its tools.
// spec(MCP under Antigravity): There, an entry that isn't an object, or whose `disabled` is neither a boolean nor `null`, doesn't count, because Antigravity doesn't read it.
#[test]
fn the_last_of_a_project_s_files_turns_a_server_on_or_off() {
    let dir = fresh_root("servers-last");
    let servers = servers_in(&dir);
    for started in ["notes", "ap"] {
        fs::create_dir_all(dir.join("mcp").join(started)).unwrap();
    }
    let top = dir.join("top");
    let sub = top.join("mid/sub");
    write_at(top.join(".git"), "gitdir: elsewhere");
    let set_on = r#"{"command": "@", "disabled": false}"#;
    let null = r#"{"command": "@", "disabled": null}"#;
    let text = r#"{"command": "@", "disabled": "true"}"#;
    for (entries, command, holds) in [
        ([ON, ON, OFF], "top", false),
        ([OFF, ON, OFF], "top", false),
        ([ON, ON, r#"{"disabled": true}"#], "top", false),
        ([OFF, OFF, ON], "top", true),
        ([OFF, OFF, set_on], "top", true),
        ([OFF, OFF, null], "top", true),
        // Antigravity 1.5.30 passes over the last or the first of these.
        ([ON, ON, text], "top", true),
        ([ON, OFF, text], "top", false),
        ([ON, OFF, "null"], "top", false),
        ([text, OFF, ON], "mid", true),
        (["5", OFF, ON], "mid", true),
        ([r#"{"command": 5}"#, ON, ON], "mid", true),
    ] {
        for (above, entry) in ["top", "top/mid", "top/mid/sub"].into_iter().zip(entries) {
            let command = above.rsplit('/').next().unwrap();
            let file = dir.join(above).join(".agents/mcp_config.json");
            write_at(file, &jot(command, entry));
        }
        assert_project_server(&servers, &sub, "jot", command, holds);
    }
}

// spec(MCP under Antigravity): Of the project's plugins whose manifests give the same name, Antigravity loads only the first in that order, so `ap` lists no server of the others.
#[test]
fn a_project_s_plugin_that_an_earlier_one_hides_turns_no_server_off() {
    let dir = fresh_root("servers-hidden");
    let servers = servers_in(&dir);
    for started in ["notes", "ap"] {
        fs::create_dir_all(dir.join("mcp").join(started)).unwrap();
    }
    let top = dir.join("top");
    let sub = top.join("sub");
    write_at(top.join(".git"), "gitdir: elsewhere");
    let plugin = |above: &Path| above.join(".agents/plugins/kit");
    write_at(plugin(&top).join("plugin.json"), r#"{"name": "kit"}"#);
    write_at(plugin(&top).join("mcp_config.json"), &jot("top", ON));
    write_at(plugin(&sub).join("mcp_config.json"), &jot("sub", OFF));
    // By another name, Antigravity loads the later one too, so it counts.
    for (name, holds) in [("kit", true), ("other", false)] {
        let manifest = format!(r#"{{"name": "{name}"}}"#);
        write_at(plugin(&sub).join("plugin.json"), &manifest);
        assert_project_server(&servers, &sub, "kit_jot", "top", holds);
    }
}

// spec(MCP under Antigravity): In an Antigravity session, `ap` lists the servers of an Agent Plugins 1.0.0 plugin from the `mcp.json` at its root, which can be a symlink to any file that the agent can read.
// spec(MCP under Antigravity): A server's `disabled` counts for nothing there, because Antigravity doesn't read it.
#[test]
fn a_project_s_agent_plugins_plugin_has_its_servers_in_its_mcp_json() {
    let dir = fresh_root("servers-agent-plugins");
    let servers = servers_in(&dir);
    for started in ["notes", "ap"] {
        fs::create_dir_all(dir.join("mcp").join(started)).unwrap();
    }
    let project = dir.join("project");
    write_at(project.join(".git/HEAD"), "");
    let agents = project.join(".agents");
    let kit = agents.join("plugins/kit");
    let manifest = format!(r#"{{"$schema": "{}"}}"#, extensions::plugin::SCHEMA);
    write_at(kit.join(extensions::plugin::GEMINI), &manifest);
    write_at(kit.join("mcp_config.json"), &jot("wrong", ON));
    let kept = dir.join("kept.json");
    std::os::unix::fs::symlink(&kept, kit.join("mcp.json")).unwrap();
    let typed = r#"{"type": "stdio", "command": "@", "disabled": true}"#;
    write_at(kept.clone(), &jot("right", typed));
    assert_project_server(&servers, &project, "kit_jot", "right", true);

    // The plugin comes last, so its server turns the first one on, unless
    // Antigravity doesn't start it.
    let first = jot("first", OFF).replace("jot", "kit_jot");
    write_at(agents.join("mcp_config.json"), &first);
    assert_project_server(&servers, &project, "kit_jot", "first", true);
    write_at(kept, &jot("right", ON));
    assert_project_server(&servers, &project, "kit_jot", "first", false);
}

#[test]
fn a_servers_file_that_cant_be_read_at_once_names_no_server() {
    let within = Duration::from_secs(60);
    let dir = fresh_root("servers-unread");
    let servers = servers_in(&dir);
    let file = Path::new(&servers.config).join("mcp_config.json");
    // A symlink to the file isn't followed, and a FIFO isn't waited on.
    let kept = dir.join("kept.json");
    fs::rename(&file, &kept).unwrap();
    let link = dir.join("link.json");
    std::os::unix::fs::symlink(&kept, &link).unwrap();
    let fifo = dir.join("fifo.json");
    make_fifo(&fifo);
    // First the file is missing, and then it is each of them.
    for unread in [None, Some(link), Some(fifo)] {
        if let Some(unread) = &unread {
            fs::rename(unread, &file).unwrap();
        }
        let start = Instant::now();
        agent::wait_for_servers(&servers, within);
        assert!(start.elapsed() < within, "{unread:?}");
    }
}

/// Makes a FIFO at `path`.
fn make_fifo(path: &Path) {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let made = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .unwrap();
    assert!(made.success());
}

/// Writes `contents` at `path`, and makes the directories above it.
fn write_at(path: PathBuf, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// An `mcp_config.json` with a server of each of `names`, which `command`
/// starts.
fn naming(command: &str, names: &[&str]) -> String {
    let servers: Vec<String> = (names.iter())
        .map(|name| format!(r#""{name}": {{"command": "{command}"}}"#))
        .collect();
    format!(r#"{{"mcpServers": {{{}}}}}"#, servers.join(", "))
}

/// Each server in the `mcp_config.json` at `file`, and `command` in it, as
/// `<name>=<command>`, or `<name>` where it has none.
fn listed(file: &Path) -> Vec<String> {
    let config = extensions::json::parse(&fs::read_to_string(file).unwrap()).unwrap();
    (config
        .get("mcpServers")
        .unwrap()
        .as_object()
        .unwrap()
        .iter())
    .map(
        |(name, server)| match server.get("command").and_then(|c| c.as_str()) {
            Some(command) => format!("{name}={command}"),
            None => name.clone(),
        },
    )
    .collect()
}

// spec(MCP under Antigravity): In an Antigravity session, the first prompt sees the project's servers in the same way: those in `.agents/mcp_config.json`, and those of each plugin in `.agents/plugins`, in each directory of the harness's workspace (see [MODE](#mode)), and in each directory above one of those up to the one that holds `.git`, if one does.
// spec(MCP under Antigravity): Antigravity starts these only once it takes a prompt, so `ap` lists them in `~/.gemini/config/mcp_config.json` while Antigravity starts, and takes them out before the first prompt.
// spec(MCP under Antigravity): In an Antigravity session, where several of these have a server of the same name, the one in `~/.gemini/config` runs.
// spec(MCP under Antigravity): Without one there, an `.agents/mcp_config.json` comes before a plugin, and then the `.agents` whose path sorts first comes first.
#[test]
fn a_project_s_servers_are_in_the_harness_s_file_until_they_are_taken_out() {
    let dir = fresh_root("servers-project");
    let servers = servers_in(&dir);
    let file = Path::new(&servers.config).join("mcp_config.json");
    let before = fs::read(&file).unwrap();
    // `repo` has the `.git`, so nothing above it is the project's, even if
    // the agent shares it.
    let repo = dir.join("outside/repo");
    let sub = repo.join("a/sub");
    write_at(repo.join(".git"), "gitdir: elsewhere");
    write_at(
        dir.join("outside/.agents/mcp_config.json"),
        &naming("outside", &["outside", "top"]),
    );
    write_at(
        repo.join(".agents/mcp_config.json"),
        &naming("top", &["top", "both", "notes"]),
    );
    write_at(
        sub.join(".agents/mcp_config.json"),
        &naming("sub", &["sub", "both", "kit_jot"]),
    );
    let plugins = repo.join(".agents/plugins");
    for plugin in ["kit", "off", "bare"] {
        let config = naming("plugin", &["jot", "more"]);
        write_at(plugins.join(plugin).join("mcp_config.json"), &config);
    }
    for plugin in ["kit", "off"] {
        write_at(
            plugins.join(plugin).join(".gemini-plugin/plugin.json"),
            "{}",
        );
    }
    write_at(
        Path::new(&servers.config).join("config.json"),
        r#"{"plugins": {"off": {"enabled": false}}}"#,
    );

    let added = agent::add_project_servers(&servers, slice::from_ref(&sub))
        .unwrap()
        .unwrap();
    assert_eq!(
        listed(&file),
        [
            "notes",
            "ap",
            "top=top",
            "both=top",
            "sub=sub",
            "kit_jot=sub",
            "kit_more=plugin",
        ]
    );
    added.take_out().unwrap();
    assert_eq!(fs::read(&file).unwrap(), before);

    // A plugin of the user's has the name too, so its server runs.
    let plugin = Path::new(&servers.config).join("plugins/kit");
    write_at(plugin.join("mcp_config.json"), &naming("user", &["more"]));
    let added = agent::add_project_servers(&servers, slice::from_ref(&sub))
        .unwrap()
        .unwrap();
    let names = session::server_names(&fs::read(&file).unwrap(), None);
    assert_eq!(names, ["notes", "ap", "top", "both", "sub", "kit_jot"]);
    added.take_out().unwrap();

    write_at(dir.join("bare/.git/HEAD"), "");
    assert!(
        agent::add_project_servers(&servers, &[dir.join("bare")])
            .unwrap()
            .is_none(),
        "a project with no server changes nothing"
    );
}

// spec(MCP under Antigravity): In an Antigravity session, the first prompt sees the project's servers in the same way: those in `.agents/mcp_config.json`, and those of each plugin in `.agents/plugins`, in each directory of the harness's workspace (see [MODE](#mode)), and in each directory above one of those up to the one that holds `.git`, if one does.
// spec(MCP under Antigravity): Antigravity reads `.agent`, `_agent`, and `_agents` as it reads `.agents`, and so does `ap`.
// spec(MCP under Antigravity): Without one there, an `.agents/mcp_config.json` comes before a plugin, and then the `.agents` whose path sorts first comes first.
// spec(MCP under Antigravity): Antigravity sorts these paths as a `file` URL has them, with `%20` for a space, so `/srv/a b/.agents` comes before `/srv/a-b/.agents`, which comes before `/srv/a/.agents`.
// spec(MCP under Antigravity): Of the project's plugins whose manifests give the same name, Antigravity loads only the first in that order, so `ap` lists no server of the others.
#[test]
fn a_project_s_servers_come_from_each_directory_of_the_workspace() {
    let dir = fresh_root("servers-workspace");
    let servers = servers_in(&dir);
    let file = Path::new(&servers.config).join("mcp_config.json");
    for repo in ["a", "a-b", "a b", "a$b", "repo"] {
        write_at(dir.join(repo).join(".git/HEAD"), "");
    }
    for (directory, names) in [
        (".agents", ["outside", "all"]),
        ("a/.agents", ["own", "all"]),
        ("a/_agent", ["own", "under"]),
        ("a-b/.agents", ["dash", "all"]),
        ("a b/_agents", ["space", "all"]),
        // As text, `$` comes after a space, but not in a `file` URL.
        ("a$b/.agents", ["dollar", "all"]),
        ("repo/.agent", ["top", "all"]),
    ] {
        let config = dir.join(directory).join("mcp_config.json");
        write_at(config, &naming(directory, &names));
    }
    // `one` and `two` are both `kit`, so only the first loads. The one that
    // is disabled hides neither, and `kit` is another plugin's directory.
    for (plugin, manifest, server) in [
        (
            "a b/.agents/plugins/zero",
            r#"{"name": "kit", "disabled": true}"#,
            "no",
        ),
        ("a-b/.agents/plugins/one", r#"{"name": "kit"}"#, "jot"),
        ("a/.agents/plugins/two", r#"{"name": "kit"}"#, "late"),
        ("repo/.agents/plugins/kit", r#"{"name": "other"}"#, "jot"),
    ] {
        write_at(dir.join(plugin).join("plugin.json"), manifest);
        let config = dir.join(plugin).join("mcp_config.json");
        write_at(config, &naming("plugin", &[server]));
    }
    // The working directory is a share here too, as it often is.
    let directories = ["a", "a", "repo/sub", "a-b", "a b", "a$b"].map(|name| dir.join(name));
    let added = agent::add_project_servers(&servers, &directories);
    let _added = added.unwrap().unwrap();
    assert_eq!(
        listed(&file),
        [
            "notes",
            "ap",
            "dollar=a$b/.agents",
            "all=a$b/.agents",
            "space=a b/_agents",
            "dash=a-b/.agents",
            "own=a/.agents",
            "under=a/_agent",
            "top=repo/.agent",
            "one_jot=plugin",
            "kit_jot=plugin",
        ]
    );
}

// spec(MCP under Antigravity): In an Antigravity session, `ap` follows a symlink to a project's `.agents`, to its `mcp_config.json`, to its `plugins`, to a plugin, or to a plugin's manifest only when the file that it reads there is in a directory of the workspace, or in the repository that holds one, because Antigravity follows no other.
// spec(MCP under Antigravity): A plugin's own `mcp_config.json` can be a symlink to any file that the agent can read, because Antigravity follows that one anywhere.
#[test]
fn a_symlink_in_a_project_lists_a_server_only_from_a_file_in_the_workspace() {
    let dir = fresh_root("servers-symlinks");
    let servers = servers_in(&dir);
    let file = Path::new(&servers.config).join("mcp_config.json");
    let before = fs::read(&file).unwrap();
    let agents = dir.join("repo/sub/.agents");
    // The second one is a symlink to `share`, which no repository holds. The
    // third is below one to `passed`, which is neither in the workspace nor
    // the top of a repository.
    let workspace = ["repo/sub", "repo/shared", "repo/way/below"].map(|name| dir.join(name));
    fs::create_dir_all(dir.join("passed/below")).unwrap();
    let passed = dir.join("passed/.agents/mcp_config.json");
    write_at(passed, &naming("x", &["passed"]));
    write_at(dir.join("repo/.git/HEAD"), "");
    // `repo-2` only starts with the repository's name.
    for place in ["repo/sub", "repo", "share", "outside", "repo-2"] {
        let kept = dir.join(place).join("kept");
        write_at(kept.join("mcp_config.json"), &naming("x", &["file"]));
        write_at(kept.join("plugins/kit/plugin.json"), "{}");
        let config = kept.join("plugins/kit/mcp_config.json");
        write_at(config, &naming("x", &["jot"]));
    }
    // Only where a symlink leads in the end counts.
    for (link, target) in [
        ("repo/shared", "share"),
        ("repo/way", "passed"),
        ("back/kept", "repo/sub/kept"),
        ("repo/away/kept", "outside/kept"),
    ] {
        let link = dir.join(link);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(dir.join(target), link).unwrap();
    }

    let plugin = "plugins/kit/plugin.json";
    let config = "plugins/kit/mcp_config.json";
    for (link, beside, names) in [
        ("", None, &["file", "kit_jot"][..]),
        ("mcp_config.json", None, &["file"]),
        ("plugins", None, &["kit_jot"]),
        ("plugins/kit", None, &["kit_jot"]),
        (plugin, Some(config), &["kit_jot"]),
        (config, Some(plugin), &["kit_jot"]),
    ] {
        for (place, inside) in [
            ("repo/sub", true),
            ("repo", true),
            ("share", true),
            ("back", true),
            ("outside", false),
            ("repo-2", false),
            ("repo/away", false),
        ] {
            let kept = dir.join(place).join("kept");
            let at = match link {
                "" => agents.clone(),
                link => agents.join(link),
            };
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            if let Some(beside) = beside {
                fs::copy(kept.join(beside), agents.join(beside)).unwrap();
            }
            std::os::unix::fs::symlink(kept.join(link), &at).unwrap();
            let added = agent::add_project_servers(&servers, &workspace).unwrap();
            let listed = session::server_names(&fs::read(&file).unwrap(), None);
            let names = if inside || link == config { names } else { &[] };
            assert_eq!(listed[2..], *names, "{link} in {place}");
            if let Some(added) = added {
                added.take_out().unwrap();
            }
            assert_eq!(fs::read(&file).unwrap(), before);
            match link {
                "" => fs::remove_file(&agents).unwrap(),
                _ => fs::remove_dir_all(&agents).unwrap(),
            }
        }
    }
}

// spec(MCP under Antigravity): In an Antigravity session, a `.git` directory that has no `HEAD`, and a `.git` symlink that leads nowhere, count as no `.git`, as they do for Antigravity.
#[test]
fn only_a_git_that_antigravity_counts_ends_the_search_for_a_project_s_servers() {
    for (form, ends) in [
        ("file", true),
        ("head", true),
        ("link", true),
        ("empty", false),
        ("headless", false),
        ("dangling", false),
        ("nowhere", false),
    ] {
        let dir = fresh_root(&format!("servers-git-{form}"));
        let servers = servers_in(&dir);
        let project = dir.join("outer/project");
        write_at(dir.join("outer/.git/HEAD"), "");
        for (place, name) in [("outer", "outer"), ("outer/project", "own")] {
            let config = dir.join(place).join(".agents/mcp_config.json");
            write_at(config, &naming("x", &[name]));
        }
        let git = project.join(".git");
        match form {
            "file" => write_at(git, "gitdir: elsewhere"),
            "head" => write_at(git.join("HEAD"), ""),
            "link" => std::os::unix::fs::symlink("../.git", git).unwrap(),
            "empty" => fs::create_dir(git).unwrap(),
            "headless" => write_at(git.join("config"), ""),
            "dangling" => {
                fs::create_dir(&git).unwrap();
                std::os::unix::fs::symlink("nowhere", git.join("HEAD")).unwrap();
            }
            _ => std::os::unix::fs::symlink("nowhere", git).unwrap(),
        }
        let added = agent::add_project_servers(&servers, slice::from_ref(&project)).unwrap();
        assert!(added.is_some());
        let file = fs::read(Path::new(&servers.config).join("mcp_config.json")).unwrap();
        let names: &[&str] = if ends { &["own"] } else { &["outer", "own"] };
        assert_eq!(session::server_names(&file, None)[2..], *names, "{form}");
    }
}

// spec(MCP under Antigravity): Of the project's plugins whose manifests give the same name, Antigravity loads only the first in that order, so `ap` lists no server of the others.
// spec(MCP under Antigravity): In an Antigravity session, the manifest of a project's plugin is the first that is there of `.antigravity-plugin/plugin.json`, `.gemini-plugin/plugin.json`, and `plugin.json`.
// spec(MCP under Antigravity): When Antigravity can't read that one, it loads no other, so `ap` lists none of the plugin's servers.
// spec(MCP under Antigravity): The same goes for one with the `$schema` of an Agent Plugins version other than 1.0.0, and a `$schema` of any other kind changes nothing.
// spec(MCP under Antigravity): A plugin with the `$schema` of Agent Plugins 1.0.0 loads, but Antigravity takes its servers from another file, so `ap` lists none from its `mcp_config.json`.
#[test]
fn a_project_s_plugin_hides_a_later_one_only_when_antigravity_loads_it() {
    use extensions::plugin::{ANTIGRAVITY, GEMINI, ROOT, SCHEMA};
    const NOWHERE: &str = "nowhere";
    let dir = fresh_root("servers-hidden-plugin");
    let servers = servers_in(&dir);
    let project = dir.join("project");
    let plugins = project.join(".agents/plugins");
    write_at(project.join(".git/HEAD"), "");
    write_at(plugins.join("late/plugin.json"), r#"{"name": "kit"}"#);
    let config = plugins.join("late/mcp_config.json");
    write_at(config, &naming("x", &["jot"]));
    let schema = |schema: &str| format!(r#"{{"$schema": "{schema}", "name": "kit"}}"#);
    let newer = SCHEMA.replace("1.0.0", "2.0.0");
    let (agent_plugins, newer) = (schema(SCHEMA), schema(&newer));
    let unknown = schema("https://example.com/plugin.json");
    for (manifests, names) in [
        // An Agent Plugins plugin has its servers in another file.
        (&[(ROOT, &*agent_plugins)][..], &[][..]),
        (&[(GEMINI, &*agent_plugins)], &[]),
        (&[(ROOT, &*newer)], &["late_jot"]),
        (&[(ROOT, &*unknown)], &["early_jot"]),
        // The first manifest that is there decides, even one that is no JSON,
        // or a symlink that leads nowhere.
        (&[(ANTIGRAVITY, "{"), (GEMINI, &*unknown)], &["late_jot"]),
        (&[(GEMINI, NOWHERE), (ROOT, &*unknown)], &["late_jot"]),
    ] {
        let early = plugins.join("early");
        write_at(early.join("mcp_config.json"), &naming("x", &["jot"]));
        for (manifest, contents) in manifests {
            write_at(early.join(manifest), contents);
            if *contents == NOWHERE {
                fs::remove_file(early.join(manifest)).unwrap();
                std::os::unix::fs::symlink(NOWHERE, early.join(manifest)).unwrap();
            }
        }
        let added = agent::add_project_servers(&servers, slice::from_ref(&project)).unwrap();
        let file = fs::read(Path::new(&servers.config).join("mcp_config.json")).unwrap();
        let listed = session::server_names(&file, None);
        assert_eq!(listed[2..], *names, "{manifests:?}");
        if let Some(added) = added {
            added.take_out().unwrap();
        }
        fs::remove_dir_all(&early).unwrap();
    }
}

// spec(MCP under Antigravity): In an Antigravity session, `ap` reads no more than 64 KiB of each of the project's files, and lists none of the project's servers if they would make `mcp_config.json` larger than that, so the first prompt may not see them.
#[test]
fn a_project_s_servers_never_make_the_harness_s_file_too_long_to_read() {
    const LIMIT: usize = 64 * 1024;
    let dir = fresh_root("servers-project-long");
    let servers = servers_in(&dir);
    let file = Path::new(&servers.config).join("mcp_config.json");
    let before = fs::read(&file).unwrap();
    let project = dir.join("project");
    write_at(project.join(".git/HEAD"), "");
    // The first fits with the user's servers. The second is read, but
    // doesn't fit with them. The third would fit, but isn't read whole.
    for (command, length, listed) in [
        (LIMIT / 2, LIMIT, true),
        (LIMIT - 50, LIMIT, false),
        (1, LIMIT + 1, false),
    ] {
        let command = "x".repeat(command);
        let server = format!(r#"{{"mcpServers": {{"long": {{"command": "{command}"}}}}"#);
        let config = format!("{server}{}}}", " ".repeat(length - server.len() - 1));
        assert_eq!(config.len(), length);
        write_at(project.join(".agents/mcp_config.json"), &config);
        let added = agent::add_project_servers(&servers, slice::from_ref(&project)).unwrap();
        assert_eq!(added.is_some(), listed, "{} {length}", command.len());
        if let Some(added) = added {
            added.take_out().unwrap();
        }
        assert_eq!(fs::read(&file).unwrap(), before);
    }
}

#[test]
fn a_harness_s_file_that_only_a_project_s_servers_make_is_gone_once_they_are_taken_out() {
    let dir = fresh_root("servers-project-only");
    let servers = Servers {
        config: dir.join("new/config").to_str().unwrap().to_owned(),
        started: dir.join("mcp").to_str().unwrap().to_owned(),
    };
    let file = Path::new(&servers.config).join("mcp_config.json");
    write_at(dir.join("project/.git/HEAD"), "");
    write_at(
        dir.join("project/.agents/mcp_config.json"),
        r#"{"mcpServers": {"proj": {"command": "x"}}}"#,
    );
    let added = agent::add_project_servers(&servers, &[dir.join("project")]);
    let added = added.unwrap().unwrap();
    assert_eq!(
        session::server_names(&fs::read(&file).unwrap(), None),
        ["proj"]
    );
    added.take_out().unwrap();
    assert!(!file.exists());
}

// spec(MCP under Antigravity): It lists none from a file that isn't a regular one, such as a FIFO.
#[test]
fn a_project_s_file_that_isn_t_a_regular_one_lists_no_server() {
    let dir = fresh_root("servers-project-fifo");
    let servers = servers_in(&dir);
    let file = Path::new(&servers.config).join("mcp_config.json");
    let before = fs::read(&file).unwrap();
    let agents = dir.join("project/.agents");
    fs::create_dir_all(&agents).unwrap();
    write_at(dir.join("project/.git/HEAD"), "");
    let fifo = dir.join("project/fifo.json");
    make_fifo(&fifo);
    std::os::unix::fs::symlink(&fifo, agents.join("mcp_config.json")).unwrap();
    // A FIFO that a reader holds keeps what a writer that has gone left in
    // it, so whoever reads it next gets a whole file, and then its end.
    let _held = File::options()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(&fifo)
        .unwrap();
    fs::write(&fifo, r#"{"mcpServers": {"piped": {"command": "x"}}}"#).unwrap();
    let added = agent::add_project_servers(&servers, &[dir.join("project")]).unwrap();
    assert!(added.is_none(), "{}", fs::read_to_string(&file).unwrap());
    assert_eq!(fs::read(&file).unwrap(), before);
}
