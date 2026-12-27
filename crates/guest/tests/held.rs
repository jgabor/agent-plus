//! What ends a harness's wait for MCP servers that never answer, against a
//! shell or this process in place of the harness.

#![cfg(target_os = "linux")]

use guest::antigravity::Transcripts;
use guest::held::{HELD_WITHIN, Held};
use guest::protocol::Servers;
use std::fs::{self, Permissions};
use std::io::{self, Read};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// How long a server that never starts lasts, and more than a check takes.
const NEVER: Duration = Duration::from_secs(60);

/// A run with a configuration, a project, and a home of its own in a new
/// directory.
struct Run(PathBuf);

impl Run {
    fn new(name: &str) -> Run {
        let name = format!("ap-held-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("config")).unwrap();
        fs::create_dir_all(dir.join("project/.agents")).unwrap();
        Run(dir)
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn has(&self, path: &str) -> bool {
        self.0.join(path).exists()
    }

    /// Writes the first step of the run's turn, as Antigravity does once it
    /// waits no longer.
    fn begin_a_turn(&self) {
        self.write(TRANSCRIPT, "{}\n");
    }

    fn held(&self) -> Held {
        let path = |path: &str| self.0.join(path).to_str().unwrap().to_owned();
        Held {
            servers: Servers {
                config: path("config"),
                started: path("started"),
            },
            directories: vec![self.0.join("project")],
            transcripts: Transcripts::before_run(&self.0.join("brain")),
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.0.join("brain"), Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A configuration with one server.
const STUCK: &str = r#"{"mcpServers": {"stuck": {"command": "./server.sh", "args": ["stuck"]}}}"#;

const TRANSCRIPT: &str = "brain/run/.system_generated/logs/transcript_full.jsonl";

/// A harness that starts the script `server.sh` in `dir` as four servers, and
/// waits for three. It tries each of those twice, one after the other, and
/// reads its output to the end, as Antigravity does. Then it says whether
/// `notes` still runs, and begins its turn.
fn harness(dir: &Path) -> Command {
    let mut command = Command::new("sh");
    let script = format!(
        r#"sh ./server.sh notes & notes=$!
        for name in stuck stuck jot jot proj proj; do NAME=$name sh ./server.sh $name | cat; done
        kill -0 $notes && touch alive
        kill $notes
        mkdir -p "$(dirname {TRANSCRIPT})" && echo '{{}}' > {TRANSCRIPT}"#
    );
    command.arg("-c").arg(script).current_dir(dir);
    command
}

// spec(MCP under Antigravity): When Antigravity still holds that prompt 30 seconds after it starts, `ap` ends the start of each MCP server that hasn't started, and the run goes on without it.
// spec(MCP under Antigravity): This covers the servers of plugins and of the project too.
#[test]
fn a_server_that_hasnt_started_is_killed_with_what_it_started_at_the_limit() {
    assert_eq!(HELD_WITHIN, Duration::from_secs(30));
    let run = Run::new("stdio");
    // The `sleep` holds the server's output open after the shell's end.
    let never = NEVER.as_secs();
    run.write(
        "server.sh",
        &format!("[ $1 = notes ] && exec sleep {never}\nsleep {never}\ntrue\n"),
    );
    run.write(
        "config/mcp_config.json",
        r#"{"mcpServers": {
            "notes": {"command": "./server.sh", "args": ["notes"]},
            "stuck": {"command": "./server.sh", "args": ["stuck"], "env": {"NAME": "stuck"}}
        }}"#,
    );
    run.write(
        "config/plugins/my.tools/mcp_config.json",
        r#"{"mcpServers": {"jot": {"command": "${PLUGIN_ROOT}/server.sh", "args": ["jot"]}}}"#,
    );
    run.write(
        "project/.agents/mcp_config.json",
        r#"{"mcpServers": {"proj": {"command": "/elsewhere/server.sh", "args": ["proj"]}}}"#,
    );
    fs::create_dir_all(run.0.join("started/notes")).unwrap();
    let held = run.held();
    let (ended, running) = io::pipe().unwrap();
    let within = Duration::from_millis(300);
    let start = Instant::now();
    let mut harness = harness(&run.0).spawn().unwrap();
    held.end_after(within, harness.id(), ended);
    let took = start.elapsed();
    drop(running);
    harness.wait().unwrap();
    assert!(took >= within && took < NEVER, "{took:?}");
    assert!(run.has("alive"), "the server that started was killed");
}

// spec(MCP under Antigravity): `ap` kills the processes of a stdio server, and closes Antigravity's connections to the host and port of an HTTP server.
#[test]
fn a_connection_to_a_server_that_hasnt_started_is_shut_down_at_the_limit() {
    let run = Run::new("http");
    // Neither ever answers. This process is the harness.
    let listen = || TcpListener::bind("127.0.0.1:0").unwrap();
    let (stuck, notes) = (listen(), listen());
    let address = |listener: &TcpListener| listener.local_addr().unwrap();
    run.write(
        "config/mcp_config.json",
        &format!(
            r#"{{"mcpServers": {{
                "notes": {{"serverUrl": "http://{}/mcp"}},
                "stuck": {{"serverUrl": "http://{}/mcp"}}
            }}}}"#,
            address(&notes),
            address(&stuck)
        ),
    );
    fs::create_dir_all(run.0.join("started/notes")).unwrap();
    let held = run.held();
    let connect = |listener: &TcpListener| {
        let stream = TcpStream::connect(address(listener)).unwrap();
        stream.set_read_timeout(Some(NEVER)).unwrap();
        stream
    };
    let mut to_notes = connect(&notes);
    let (ended, running) = io::pipe().unwrap();
    let within = Duration::from_millis(300);
    let start = Instant::now();
    thread::scope(|scope| {
        let ending = scope.spawn(|| held.end_after(within, std::process::id(), ended));
        for attempt in ["first", "second"] {
            let read = connect(&stuck).read(&mut [0]);
            assert_eq!(read.unwrap(), 0, "the {attempt} try");
            assert!(start.elapsed() >= within, "{:?}", start.elapsed());
        }
        run.begin_a_turn();
        ending.join().unwrap();
    });
    drop(running);
    to_notes.set_nonblocking(true).unwrap();
    let read = to_notes.read(&mut [0]).unwrap_err();
    assert_eq!(read.kind(), io::ErrorKind::WouldBlock);
}

/// A `-read` rule in `PERMISSIONS` can deny the transcripts.
#[test]
fn a_wait_ends_when_the_transcripts_cant_be_read() {
    let run = Run::new("denied");
    run.write("server.sh", &format!("exec sleep {}\n", NEVER.as_secs()));
    run.write("config/mcp_config.json", STUCK);
    fs::create_dir(run.0.join("brain")).unwrap();
    fs::set_permissions(run.0.join("brain"), Permissions::from_mode(0o300)).unwrap();
    let held = run.held();
    let (ended, running) = io::pipe().unwrap();
    let start = Instant::now();
    let mut harness = Command::new("sh")
        .args(["-c", "sh ./server.sh stuck | cat"])
        .current_dir(&run.0)
        .spawn()
        .unwrap();
    let id = harness.id();
    thread::scope(|scope| {
        scope.spawn(|| held.end_after(Duration::ZERO, id, ended));
        harness.wait().unwrap();
        drop(running);
    });
    assert!(start.elapsed() < NEVER, "{:?}", start.elapsed());
}

#[test]
fn a_wait_that_is_over_ends_nothing() {
    let run = Run::new("over");
    run.write("server.sh", &format!("exec sleep {}\n", NEVER.as_secs()));
    run.write("config/mcp_config.json", STUCK);
    // The turn of an earlier run, which this one resumes.
    run.begin_a_turn();
    let mut harness = Command::new("sh")
        .args(["-c", "sh ./server.sh stuck & echo; wait $!; exit 7"])
        .current_dir(&run.0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    harness.stdout.take().unwrap().read_exact(&mut [0]).unwrap();
    let (ended, _open) = io::pipe().unwrap();
    let held = run.held();
    run.write(TRANSCRIPT, "{}\n{}\n");
    let start = Instant::now();
    held.end_after(Duration::ZERO, harness.id(), ended);

    // Nor does one whose harness has ended last to its limit.
    let (ended, ending) = io::pipe().unwrap();
    drop(ending);
    run.held().end_after(NEVER, harness.id(), ended);
    // Nor one with no server.
    run.write("config/mcp_config.json", "{}");
    let held = run.held();
    let (ended, _running) = io::pipe().unwrap();
    held.end_after(NEVER, harness.id(), ended);
    assert!(start.elapsed() < NEVER, "{:?}", start.elapsed());

    assert_eq!(harness.try_wait().unwrap(), None);
    guest::linux::kill_tree(harness.id());
    harness.wait().unwrap();
}
