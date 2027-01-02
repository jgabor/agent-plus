//! `ap api`, from SPEC.md's `ap api` section, with no VM: where its socket
//! is, who can use it, that only one `ap api` runs, and what it answers
//! about your store and your runs. A test speaks ACP on the socket itself, a
//! line at a time. The sessions are in `t1`.

#![cfg(target_os = "linux")]

mod common;
#[path = "common/outputs.rs"]
mod outputs;

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use extensions::json::{self, Value};
use outputs::{full, unread};
use store::{Held, Runs};

/// A second, in the nanoseconds a run's record keeps.
const SECOND: u128 = 1_000_000_000;

/// A test's own home, with the stand-in OS layer in its store, and the
/// `XDG_RUNTIME_DIR` that its `ap` gets, if any.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
    store: PathBuf,
    xdg_runtime_dir: Option<PathBuf>,
}

impl Scratch {
    fn new(name: &str, xdg_runtime_dir: bool) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("api")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let store = home.join(".local/share/ap");
        fs::create_dir_all(&store).unwrap();
        common::seed_os(&store);
        let root = root.canonicalize().unwrap();
        // A socket's path must fit in about 108 bytes, which a deep target
        // directory can pass, so `XDG_RUNTIME_DIR` is a short link to the
        // scratch's own.
        let xdg_runtime_dir = xdg_runtime_dir.then(|| {
            fs::create_dir(root.join("xdg")).unwrap();
            let link = PathBuf::from(format!("/tmp/ap-api-{name}-{}", std::process::id()));
            let _ = fs::remove_file(&link);
            std::os::unix::fs::symlink(root.join("xdg"), &link).unwrap();
            link
        });
        Scratch {
            home: root.join("home"),
            store: root.join("home/.local/share/ap"),
            root,
            xdg_runtime_dir,
        }
    }

    /// `ap` with `args`, with only `HOME` and `XDG_RUNTIME_DIR` in its
    /// environment, and no input.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ap"));
        command
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::null());
        if let Some(dir) = &self.xdg_runtime_dir {
            command.env("XDG_RUNTIME_DIR", dir);
        }
        command
    }

    fn ap(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// The directory that holds the runs' sockets.
    fn runtime(&self) -> PathBuf {
        match &self.xdg_runtime_dir {
            Some(dir) => dir.join("ap"),
            None => self.store.join("runtime"),
        }
    }

    /// Builds the agent `name` from `agentfile`, approving what it asks.
    fn build(&self, name: &str, agentfile: &str) {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        common::pin_harness(&self.home, &dir);
        let grants = self.root.join("approved-grants");
        fs::write(&grants, "NETWORK +\nPOLICY +\n").unwrap();
        let approve = format!("--approve={}", grants.display());
        let built = self.ap(&["build", &approve, dir.to_str().unwrap()]);
        assert_eq!(built.status.code(), Some(0), "{built:?}");
    }

    /// Records a run of `agent`, and gives it a socket in `dir`, as `ap ps`
    /// tests do. The run is active until the returned hold drops.
    fn run(&self, dir: &Path, agent: &str, started: u128) -> (String, Held, UnixListener) {
        let runs = Runs::new(&self.store);
        let run = runs.create(agent, started).unwrap();
        let record = runs.hold(&run.name).unwrap();
        let socket = ap::runs::bind(dir, &self.store, &run.name).unwrap();
        (run.name, record, socket)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(link) = &self.xdg_runtime_dir {
            let _ = fs::remove_file(link);
        }
    }
}

/// An `ap api`, once it printed its socket's path, killed and reaped when
/// it drops. It has no session, so it holds no VM.
struct Api {
    process: Child,
    socket: PathBuf,
}

impl Api {
    fn start(scratch: &Scratch) -> Api {
        let mut process = scratch
            .command(&["api"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(process.stdout.take().unwrap());
        let mut path = String::new();
        stdout.read_line(&mut path).unwrap();
        let Some(path) = path.strip_suffix('\n') else {
            let mut errors = String::new();
            let _ = process.stderr.take().unwrap().read_to_string(&mut errors);
            let _ = process.kill();
            panic!("ap api printed no path: {path:?} {errors}");
        };
        Api {
            socket: PathBuf::from(path),
            process,
        }
    }

    /// A client that has sent `initialize`, and read its answer.
    fn connect(&self) -> Client {
        // The store's runtime directory can be deeper than a socket's path
        // holds, so the client connects through the directory, open.
        let dir = File::open(self.socket.parent().unwrap()).unwrap();
        let name = self.socket.file_name().unwrap().to_str().unwrap();
        let stream = UnixStream::connect(ap::runs::short_path(&dir, name).unwrap()).unwrap();
        let lines = BufReader::new(stream.try_clone().unwrap());
        let mut client = Client {
            stream,
            lines,
            sent: 0,
        };
        let answer = client.request("initialize", r#"{"protocolVersion":1}"#);
        assert_eq!(
            answer
                .get("result")
                .and_then(|result| result.get("protocolVersion")),
            Some(&Value::Number("1".to_owned())),
            "{answer:?}"
        );
        client
    }

    /// Lowers its limit, so that it can open no descriptor from now on.
    fn take_descriptors(&self) {
        let pid = self.process.id() as i32;
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let old = std::ptr::null_mut();
        // SAFETY: `none` is valid for the whole call, and the old limit isn't
        // asked for.
        let limited = unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, &raw const none, old) };
        assert_eq!(limited, 0, "{}", io::Error::last_os_error());
    }

    /// Sends it a SIGTERM, and waits until it ends as that signal would.
    fn terminate(&mut self) {
        guest::linux::terminate(self.process.id()).unwrap();
        let mut status = None;
        common::wait_until("ap api's end", || {
            status = self.process.try_wait().unwrap();
            status.is_some()
        });
        assert_eq!(status.unwrap().signal(), Some(libc::SIGTERM), "{status:?}");
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// A client of `ap api`, on its socket.
struct Client {
    stream: UnixStream,
    lines: BufReader<UnixStream>,
    sent: i64,
}

impl Client {
    /// Sends a request for `method` with `params`, one message on one line,
    /// and returns its answer, the next line.
    fn request(&mut self, method: &str, params: &str) -> Value {
        self.sent += 1;
        writeln!(
            self.stream,
            r#"{{"jsonrpc":"2.0","id":{},"method":"{method}","params":{params}}}"#,
            self.sent
        )
        .unwrap();
        let mut line = String::new();
        self.lines.read_line(&mut line).unwrap();
        let answer = json::parse(&line).unwrap_or_else(|| panic!("not JSON: {line:?}"));
        assert_eq!(
            answer.get("id"),
            Some(&Value::Number(self.sent.to_string())),
            "{line}"
        );
        answer
    }

    /// The `result` of the request for `method` with no params.
    fn result(&mut self, method: &str) -> Value {
        let answer = self.request(method, "{}");
        let result = answer.get("result").cloned();
        result.unwrap_or_else(|| panic!("{answer:?}"))
    }
}

/// `value` as one line of JSON.
fn line(value: &Value) -> String {
    json::line(value).unwrap()
}

// spec(ap api): `ap api` serves the control API on a local socket.
// spec(ap api): The control API is the [Agent Client Protocol](https://agentclientprotocol.com) (ACP), at its stable version 1, with methods of `ap`'s own for what ACP lacks.
// spec(ap api): Building, `ap diff`, `ap apply`, `ap discard`, and `ap secret` aren't part of it, and stay commands.
#[test]
fn ap_api_serves_acp_version_1_with_ap_s_own_methods_and_leaves_the_rest_to_commands() {
    let scratch = Scratch::new("acp", true);
    let api = Api::start(&scratch);
    // A Unix socket, which only a process on this host can connect to.
    let metadata = fs::metadata(&api.socket).unwrap();
    assert!(metadata.file_type().is_socket(), "{metadata:?}");
    // Connected, the client settled version 1 with `initialize`, as ACP has
    // it, and a later version asked for settles on 1 too.
    let mut client = api.connect();
    let answer = client.request("initialize", r#"{"protocolVersion":2}"#);
    let offered = answer.get("result").unwrap_or_else(|| panic!("{answer:?}"));
    let version = offered.get("protocolVersion");
    assert_eq!(version.map(line).as_deref(), Some("1"), "{answer:?}");
    // ACP lists neither your agents nor your runs, so `ap` names its own
    // methods for them, and answers each.
    let named = (offered.get("agentCapabilities")).and_then(|offers| offers.get("_meta"));
    assert_eq!(
        named.map(line).as_deref(),
        Some(r#"{"ap/agents":true,"ap/runs":true}"#)
    );
    assert_eq!(line(&client.result("_ap/agents")), r#"{"agents":[]}"#);
    assert_eq!(line(&client.result("_ap/runs")), r#"{"runs":[]}"#);
    for method in [
        "_ap/build",
        "_ap/update",
        "_ap/diff",
        "_ap/apply",
        "_ap/discard",
        "_ap/secret",
        "_ap/secrets",
    ] {
        let answer = client.request(method, "{}");
        let code = (answer.get("error")).and_then(|error| error.get("code"));
        assert_eq!(code.map(line).as_deref(), Some("-32601"), "{answer:?}");
    }
    // They stay commands of `ap`.
    let usage = scratch.ap(&[]);
    let usage = String::from_utf8(usage.stderr).unwrap();
    for command in ["build", "update", "diff", "apply", "discard", "secret"] {
        let listed = (usage.lines()).any(|listed| {
            let listed = listed.trim_start_matches("usage:").trim_start();
            listed
                .strip_prefix("ap ")
                .and_then(|rest| rest.split(' ').next())
                == Some(command)
        });
        assert!(listed, "{command}: {usage}");
    }
}

// spec(The socket): `ap api` binds a Unix socket, `ap-api.sock`, in the directory that holds the runs' sockets: `ap` in `$XDG_RUNTIME_DIR`, or else `runtime` in the store.
// spec(The socket): Only you can read and write the socket.
// spec(The socket): It prints the socket's path on standard output, and runs in the foreground until you end it.
// spec(The socket): When a signal ends `ap api`, it removes its socket and ends each session.
// spec(The socket): Once each session's run has ended, it ends as that signal would.
// spec(The socket): A client connects to the socket and speaks ACP on it as on the standard input and output of `ap acp`: one JSON-RPC message per line, in UTF-8.
// spec(The socket): Any process of yours can connect, as any can start `ap run`.
#[test]
fn ap_api_binds_its_socket_beside_the_runs_sockets_and_prints_its_path() {
    for xdg_runtime_dir in [true, false] {
        let scratch = Scratch::new(&format!("binds-{xdg_runtime_dir}"), xdg_runtime_dir);
        let mut api = Api::start(&scratch);
        assert_eq!(api.socket, scratch.runtime().join("ap-api.sock"));
        let metadata = fs::metadata(&api.socket).unwrap();
        assert!(metadata.file_type().is_socket(), "{metadata:?}");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        // This test's own process is one of yours.
        let mut client = api.connect();
        assert_eq!(line(&client.result("_ap/agents")), r#"{"agents":[]}"#);
        assert_eq!(api.process.try_wait().unwrap(), None);

        // It runs until you end it, and then takes its socket with it.
        api.terminate();
        assert!(!api.socket.exists());
    }
}

// spec(The socket): Once each session's run has ended, it ends as that signal would.
#[test]
fn a_client_that_stops_reading_holds_up_no_end_of_ap_api() {
    let scratch = Scratch::new("unread", true);
    let mut api = Api::start(&scratch);
    let mut client = api.connect();
    // The client sends requests that each get a longer answer, and reads
    // none, until its own writes would wait. `ap api` then has more to
    // write than its socket holds, whatever the size of the sockets'
    // buffers, which match.
    client.stream.set_nonblocking(true).unwrap();
    let request = b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"x\"}\n";
    loop {
        match client.stream.write(request) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("{error}"),
        }
    }
    api.terminate();
}

// spec(The socket): When a signal ends `ap api`, it removes its socket and ends each session.
#[test]
fn an_ap_api_out_of_descriptors_pauses_between_accepts_and_still_ends_at_a_signal() {
    let scratch = Scratch::new("descriptors", true);
    let mut api = Api::start(&scratch);
    api.take_descriptors();
    // An accept that already waits has its descriptor, so a client ends it.
    // Every later one fails at once.
    let dir = File::open(api.socket.parent().unwrap()).unwrap();
    let _client = UnixStream::connect(ap::runs::short_path(&dir, "ap-api.sock").unwrap()).unwrap();

    // The thread that accepts sleeps in each pause, and never in a spin.
    // Taking the client is at most a few sleeps, so ten more are pauses.
    let pid = api.process.id();
    let slept = sleeps(pid);
    common::wait_until("ten pauses", || sleeps(pid) >= slept + 10);

    api.terminate();
    assert!(!api.socket.exists());
}

// spec(The socket): When a signal ends `ap api`, it removes its socket and ends each session.
#[test]
fn a_signal_ends_an_ap_api_whose_accept_waits_with_no_descriptor_free() {
    let scratch = Scratch::new("waits", true);
    let mut api = Api::start(&scratch);
    // An accept takes its descriptor before it waits, so this one waits on
    // whatever the limit is.
    let syscall = format!("/proc/{}/syscall", api.process.id());
    let accept = format!("{} ", libc::SYS_accept4);
    common::wait_until("the accept's wait", || {
        fs::read_to_string(&syscall).unwrap().starts_with(&accept)
    });
    api.take_descriptors();

    api.terminate();
    assert!(!api.socket.exists());
}

/// How many times the main thread of the process `pid` has slept.
fn sleeps(pid: u32) -> u64 {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let count = status
        .lines()
        .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"));
    count.unwrap().trim().parse().unwrap()
}

// spec(The socket): While one `ap api` runs, a second one fails with status 125, and names the first one's process ID.
#[test]
fn a_second_ap_api_fails_with_status_125_and_names_the_first() {
    let scratch = Scratch::new("second", true);
    let first = Api::start(&scratch);
    let second = scratch.ap(&["api"]);
    assert_eq!(second.status.code(), Some(125), "{second:?}");
    assert!(second.stdout.is_empty(), "{second:?}");
    let stderr = String::from_utf8(second.stderr).unwrap();
    let pid = first.process.id().to_string();
    assert!(
        stderr
            .split(|c: char| !c.is_ascii_digit())
            .any(|word| word == pid),
        "{stderr}"
    );
    // The first goes on, on its own socket.
    first.connect();
}

// spec(Commands): One that fails says why on standard error, and exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`, `ap boot`, or `ap inspect --network`, and with status 1 if it is any other.
#[test]
fn an_ap_api_that_can_t_serve_says_why_and_fails_with_status_125() {
    let scratch = Scratch::new("no-store", true);
    // A relative `HOME` gives the store no place.
    let failed = scratch
        .command(&["api"])
        .env("HOME", "home")
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(125), "{failed:?}");
    assert!(failed.stdout.is_empty(), "{failed:?}");
    assert_eq!(
        String::from_utf8(failed.stderr).unwrap(),
        "ap: HOME isn't an absolute path, so there's no place for the store\n"
    );
}

// spec(The socket): If `ap api` can't write the path, it says so on standard error, removes its socket, and exits with status 125.
#[test]
fn an_ap_api_that_can_t_write_its_path_removes_its_socket_and_fails() {
    let scratch = Scratch::new("full", true);
    let output = scratch.command(&["api"]).stdout(full()).output().unwrap();
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "ap: can't write to standard output: No space left on device (os error 28)\n"
    );
    assert_eq!(output.status.code(), Some(125));
    // The directory is there, so `ap api` got as far as its socket.
    assert!(scratch.runtime().is_dir());
    assert!(!scratch.runtime().join("ap-api.sock").exists());
}

// spec(The socket): If what reads the path goes away, it says nothing about it and goes on serving.
#[test]
fn an_ap_api_whose_path_nothing_reads_serves() {
    let scratch = Scratch::new("path-unread", true);
    let mut command = scratch.command(&["api"]);
    command.stdout(unread()).stderr(Stdio::piped());
    let mut api = Api {
        process: command.spawn().unwrap(),
        socket: scratch.runtime().join("ap-api.sock"),
    };
    common::wait_until("ap api's socket", || {
        let ended = api.process.try_wait().unwrap();
        assert!(ended.is_none(), "{ended:?}");
        UnixStream::connect(&api.socket).is_ok()
    });
    // It serves a client only after it wrote the path.
    drop(api.connect());
    api.terminate();
    let mut errors = String::new();
    let mut stderr = api.process.stderr.take().unwrap();
    stderr.read_to_string(&mut errors).unwrap();
    assert_eq!(errors, "");
}

// spec(The socket): A socket that no running `ap api` holds, as after a crash, is replaced.
#[test]
fn a_socket_that_no_running_ap_api_holds_is_replaced() {
    let scratch = Scratch::new("replaced", true);
    let mut crashed = Api::start(&scratch);
    crashed.process.kill().unwrap();
    crashed.process.wait().unwrap();
    assert!(crashed.socket.exists());
    let refused = UnixStream::connect(&crashed.socket).unwrap_err();
    assert_eq!(
        refused.kind(),
        io::ErrorKind::ConnectionRefused,
        "{refused}"
    );

    let api = Api::start(&scratch);
    assert_eq!(api.socket, crashed.socket);
    api.connect();
}

// spec(The socket): `ap api` with no session starts no VM.
#[test]
fn ap_api_with_no_session_starts_no_vm() {
    let scratch = Scratch::new("no-vm", true);
    let api = Api::start(&scratch);
    let mut client = api.connect();
    client.result("_ap/agents");
    client.result("_ap/runs");
    // A VM runs in a process that `ap` starts for its run, and `ap api`
    // started none. Its store has no kernel to boot either.
    let parent = format!("PPid:\t{}", api.process.id());
    let started: Vec<PathBuf> = (fs::read_dir("/proc").unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|process| {
            // A process that ends meanwhile has no `status` to read.
            fs::read_to_string(process.join("status"))
                .is_ok_and(|status| status.lines().any(|line| line == parent))
        })
        .collect();
    assert_eq!(started, Vec::<PathBuf>::new());
}

// spec(Messages): `_ap/agents` answers with `agents`, an array with an object for each agent in your store, sorted by name, whose fields are `name` and `harness`, the harness that its `AGENT` names.
// spec(Messages): `_ap/runs` answers with `runs`, an array with an object for each active run, newest first, as `ap ps` lists them.
// spec(Messages): Its fields are `run`, the run's name, `agent`, its agent's name, `started`, the time it started in RFC 3339 format, and `caller`, the name of the run that called it, or `null`.
#[test]
fn ap_api_lists_the_agents_in_your_store_and_the_active_runs() {
    // With no `XDG_RUNTIME_DIR`, `ap api` binds its socket where `ap ps`
    // looks for the runs'.
    let scratch = Scratch::new("lists", false);
    let runtime = scratch.runtime();
    scratch.build("zeta", "AGENT codex:0.169.0\nOS minimal\n");
    scratch.build("alpha", "AGENT claude:2.1.0\nOS minimal\n");
    // This run started with an `XDG_RUNTIME_DIR`, which `ap api` has not.
    let (older, _older_record, _older_socket) = scratch.run(
        &scratch.root.join("elsewhere"),
        "zeta",
        1_794_567_729 * SECOND,
    );
    let (newer, _newer_record, _newer_socket) =
        scratch.run(&runtime, "alpha", 1_794_567_790 * SECOND + 5);
    // A run that has ended, though its socket is still here.
    let (_, ended_record, _ended_socket) = scratch.run(&runtime, "alpha", 1_794_567_800 * SECOND);
    drop(ended_record);

    let api = Api::start(&scratch);
    let mut client = api.connect();
    assert_eq!(
        line(&client.result("_ap/agents")),
        r#"{"agents":[{"name":"alpha","harness":"claude"},{"name":"zeta","harness":"codex"}]}"#
    );
    // No agent called either run.
    assert_eq!(
        line(&client.result("_ap/runs")),
        format!(
            r#"{{"runs":[{{"run":"{newer}","agent":"alpha","started":"2026-11-13T11:03:10Z","caller":null}},{{"run":"{older}","agent":"zeta","started":"2026-11-13T11:02:09Z","caller":null}}]}}"#
        )
    );
    // `ap ps` lists the runs, and not `ap api`, whose socket is beside theirs.
    assert_eq!(api.socket.parent(), Some(runtime.as_path()));
    assert!(!store::valid_run_name("ap-api"));
    let listed = scratch.ap(&["ps"]);
    assert_eq!(
        String::from_utf8(listed.stdout).unwrap(),
        format!(
            "NAME      AGENT  STARTED\n\
             {newer}  alpha  2026-11-13T11:03:10Z\n\
             {older}  zeta   2026-11-13T11:02:09Z\n"
        )
    );
}

// spec(ap ls): If a stored agent record is unreadable or uses an unsupported Agentfile edition, `ap ls` and `_ap/agents` (see [Messages](#messages)) skip it, warn on standard error, and still list the remaining readable agents.
#[test]
fn ap_api_isolates_unreadable_and_unsupported_records() {
    let scratch = Scratch::new("isolate-agents", true);
    scratch.build("alpha", "AGENT claude:2.1.0\nOS minimal\n");
    scratch.build("legacy", "AGENT claude:2.1.0\nOS minimal\n");
    scratch.build("zeta", "AGENT codex:0.169.0\nOS minimal\n");

    let agents_dir = scratch.store.join("agents");
    let legacy_path = agents_dir.join("legacy");
    let legacy_text = fs::read_to_string(&legacy_path).unwrap();
    let stripped = legacy_text
        .strip_prefix("EDITION 1\n")
        .expect("built record starts with EDITION 1");
    fs::write(&legacy_path, stripped).unwrap();

    fs::write(agents_dir.join("broken"), "DIRECTORY /work/broken\nBOGUS\n").unwrap();
    fs::write(agents_dir.join("Bad_Name"), "DIRECTORY /work/bad\n").unwrap();
    fs::write(
        agents_dir.join("future"),
        "EDITION 2\nDIRECTORY /work/future\nAGENTFILE /work/future/Agentfile\nAGENT claude\nFUTURE_LINE x\n",
    )
    .unwrap();
    // A syntactically valid edition-1 record whose declarations lack `AGENT`.
    fs::write(
        agents_dir.join("no-agent"),
        "EDITION 1\nDIRECTORY /work/no-agent\nAGENTFILE /work/no-agent/Agentfile\n",
    )
    .unwrap();

    let mut api = Api::start(&scratch);
    let mut client = api.connect();
    assert_eq!(
        line(&client.result("_ap/agents")),
        r#"{"agents":[{"name":"alpha","harness":"claude"},{"name":"legacy","harness":"claude"},{"name":"zeta","harness":"codex"}]}"#
    );
    drop(client);
    guest::linux::terminate(api.process.id()).unwrap();
    let _ = api.process.wait().unwrap();
    let mut err = String::new();
    api.process
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    let warnings: Vec<&str> = err.lines().collect();
    assert_eq!(warnings.len(), 4, "{err}");
    assert!(warnings[0].contains("Bad_Name"), "{err}");
    assert!(warnings[1].contains("broken"), "{err}");
    assert!(
        warnings[2].contains("future") && warnings[2].contains("Agentfile edition 2"),
        "{err}"
    );
    assert!(warnings[3].contains("no-agent"), "{err}");
}
