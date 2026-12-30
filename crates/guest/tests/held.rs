//! What ends a harness's wait for MCP servers that never answer, against a
//! shell or this process in place of the harness.

#![cfg(target_os = "linux")]

use guest::antigravity::Transcripts;
use guest::held::{HELD_WITHIN, Held};
use guest::protocol::Servers;
use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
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
        fs::create_dir_all(dir.join(TRANSCRIPT).parent().unwrap()).unwrap();
        Run(dir)
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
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

    /// Runs [`harness`] to its end, with the limits `within` and `each`. Each
    /// of `held` has to end for that, and none of `kept` can.
    fn ends_only(&self, [within, each]: [Duration; 2], kept: &[&str], held: &[&str]) {
        self.write("server.sh", SERVER);
        let wait = self.held();
        let (ended, running) = io::pipe().unwrap();
        let start = Instant::now();
        let mut harness = harness(&self.0, kept, held).spawn().unwrap();
        let id = harness.id();
        thread::scope(|scope| {
            scope.spawn(|| wait.end_after(within, each, id, ended));
            harness.wait().unwrap();
            drop(running);
        });
        let took = start.elapsed();
        assert!(took >= within.max(each) && took < NEVER, "{took:?}");
        let alive = fs::read_to_string(self.0.join("alive")).unwrap();
        assert_eq!(alive, "yes\n", "a server that started was killed");
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.0.join("brain"), Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

const TRANSCRIPT: &str = "brain/run/.system_generated/logs/transcript_full.jsonl";

/// A server's script, which stays the parent of what it runs, so its command
/// line stays too. What it runs holds its output open after the script's end.
const SERVER: &str = "trap 'kill $!' TERM\nsleep 60 &\nwait\n";

/// The limits of a wait that no server moves, and of one whose limit passes
/// before any server starts, so that each server moves it.
const LIMITS: [[Duration; 2]; 2] = [
    [Duration::from_millis(300), Duration::ZERO],
    [Duration::ZERO, Duration::from_millis(300)],
];

/// What a script that replaced itself with another program looks like.
const REPLACED: &str = "sleep 60";

/// A harness that starts each of `kept`, and then tries each of `held` twice,
/// one after the other, and reads its output to the end, as Antigravity does.
/// Then it says whether each of `kept` still runs, and begins its turn.
fn harness(dir: &Path, kept: &[&str], held: &[&str]) -> Command {
    let mut script = String::new();
    for server in kept {
        script += &format!("{server} & kept=\"$kept $!\"\n");
    }
    for server in held {
        script += &format!(": \"$({server})\"\n").repeat(2);
    }
    // Any other program here would be a child that the wait can end.
    script += &format!(
        "alive=yes
        for pid in $kept; do kill -0 $pid || alive=; kill $pid; done
        echo $alive > alive
        echo '{{}}' > {TRANSCRIPT}"
    );
    let mut command = Command::new("sh");
    command.arg("-c").arg(script).current_dir(dir);
    command
}

// spec(MCP under Antigravity): When Antigravity still holds that prompt 30 seconds after it starts, `ap` ends the start of each MCP server that hasn't started, and the run goes on without it.
// spec(MCP under Antigravity): This covers the servers of plugins, of the project, and of any other `SHARE` or `REPO` directory too.
#[test]
fn a_server_that_hasnt_started_is_killed_with_what_it_started_at_the_limit() {
    assert_eq!(HELD_WITHIN, Duration::from_secs(30));
    let run = Run::new("stdio");
    run.write(
        "config/mcp_config.json",
        r#"{"mcpServers": {
            "notes": {"command": "./server.sh", "args": ["notes"]},
            "stuck": {"command": "./server.sh", "args": ["stuck"], "env": {"NAME": "stuck"}},
            "replaced": {"command": "./replaced.sh"}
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
    for limits in LIMITS {
        let _ = fs::remove_file(run.0.join(TRANSCRIPT));
        run.ends_only(
            limits,
            &["sh ./server.sh notes"],
            &[
                "NAME=stuck sh ./server.sh stuck",
                "sh ./server.sh jot",
                "sh ./server.sh proj",
                REPLACED,
            ],
        );
    }
}

// spec(MCP under Antigravity): Antigravity reads `.agent`, `_agent`, and `_agents` as it reads `.agents`, and so does `ap`.
#[test]
fn a_server_in_any_directory_that_antigravity_reads_is_ended_at_the_limit() {
    // One alone in each run, because the wait ends any process that it doesn't
    // know while another server that is listed hasn't started.
    for directory in [".agent", ".agents", "_agent", "_agents"] {
        let run = Run::new(&format!("directory-{directory}"));
        run.write(
            &format!("project/{directory}/mcp_config.json"),
            r#"{"mcpServers": {"stuck": {"command": "./server.sh", "args": ["stuck"]}}}"#,
        );
        run.ends_only(LIMITS[0], &[], &["sh ./server.sh stuck"]);
    }
}

// A session's wait leaves such a server out, but a headless Antigravity 1.5.30
// holds its own turn for it.
#[test]
fn a_server_that_is_off_is_ended_at_the_limit_too() {
    let run = Run::new("off");
    run.write(
        "config/mcp_config.json",
        r#"{"mcpServers": {
            "notes": {"command": "./server.sh", "args": ["notes"]},
            "off": {"command": "./server.sh", "args": ["off"], "disabled": true}
        }}"#,
    );
    fs::create_dir_all(run.0.join("started/notes")).unwrap();
    run.ends_only(
        LIMITS[0],
        &["sh ./server.sh notes"],
        &["sh ./server.sh off"],
    );
}

// spec(MCP): In a headless run and in a session, the first prompt sees each MCP server that starts within 15 seconds of the harness starting its servers, whatever the harness, unless the harness's section under [Harnesses](#harnesses) says otherwise.
// spec(MCP under Antigravity): When Antigravity first starts a server less than 15 seconds before that limit, or after it, the limit moves to 15 seconds after that start.
#[test]
fn a_server_that_is_started_late_still_gets_its_time() {
    // Looks once, after the limit, at what the harness `id` has started. The
    // limit then moves to later than this check ends.
    let look = |run: &Run, id| {
        let (ended, _) = io::pipe().unwrap();
        run.held().end_after(Duration::ZERO, NEVER, id, ended);
    };

    let run = Run::new("late");
    let config = r#"{"mcpServers": {"notes": {"command": "./late.sh"}}}"#;
    run.write("config/mcp_config.json", config);
    run.write("late.sh", "echo\nread -r line\n");
    let mut harness = Command::new("sh")
        .args(["-c", "exec 3<&0; sh ./late.sh <&3 & wait $!"])
        .current_dir(&run.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = harness.stdout.take().unwrap();
    output.read_exact(&mut [0]).unwrap();
    look(&run, harness.id());
    // A server that was killed reads nothing, and its status says so.
    let _ = harness.stdin.take().unwrap().write_all(b"\n");
    let status = harness.wait().unwrap();
    assert!(status.success(), "the server was ended: {status}");

    // This process is the harness of an HTTP server.
    let notes = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = notes.local_addr().unwrap();
    let config = format!(r#"{{"mcpServers": {{"notes": {{"serverUrl": "http://{address}"}}}}}}"#);
    run.write("config/mcp_config.json", &config);
    let mut connection = TcpStream::connect(address).unwrap();
    look(&run, std::process::id());
    assert_open(&mut connection);
}

/// Checks that nothing has shut `connection` down.
fn assert_open(connection: &mut TcpStream) {
    connection.set_nonblocking(true).unwrap();
    let read = connection.read(&mut [0]).unwrap_err();
    assert_eq!(read.kind(), io::ErrorKind::WouldBlock);
}

// spec(MCP under Antigravity): It kills no process that can be one of a server that has started, such as when the scripts of two servers each replace themselves with another program.
#[test]
fn a_process_that_can_be_one_of_a_started_server_is_left() {
    let run = Run::new("replaced");
    run.write(
        "config/mcp_config.json",
        r#"{"mcpServers": {
            "notes": {"command": "./server.sh", "args": ["same"]},
            "same": {"command": "./server.sh", "args": ["same"], "env": {"NAME": "same"}},
            "replaced": {"command": "./replaced.sh"},
            "stuck": {"command": "./server.sh", "args": ["stuck"]}
        }}"#,
    );
    fs::create_dir_all(run.0.join("started/notes")).unwrap();
    // The end of `stuck` shows that the limit has passed.
    let stuck = &["sh ./server.sh stuck"];
    let same = "NAME=same sh ./server.sh same";
    run.ends_only([Duration::ZERO; 2], &[REPLACED, REPLACED, same], stuck);

    // One that has started, but that no configuration lists.
    fs::rename(run.0.join("started/notes"), run.0.join("started/other")).unwrap();
    fs::remove_file(run.0.join(TRANSCRIPT)).unwrap();
    run.ends_only([Duration::ZERO; 2], &[REPLACED], stuck);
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
    let connect = |listener: &TcpListener| {
        let stream = TcpStream::connect(address(listener)).unwrap();
        stream.set_read_timeout(Some(NEVER)).unwrap();
        stream
    };
    let mut to_notes = connect(&notes);
    for [within, each] in LIMITS {
        let held = run.held();
        let id = std::process::id();
        let (ended, running) = io::pipe().unwrap();
        let start = Instant::now();
        thread::scope(|scope| {
            // A check that fails here closes it, which ends the wait too.
            let _running = running;
            let ending = scope.spawn(|| held.end_after(within, each, id, ended));
            for attempt in ["first", "second"] {
                let read = connect(&stuck).read(&mut [0]);
                assert_eq!(read.unwrap(), 0, "the {attempt} try");
                assert!(start.elapsed() >= within.max(each), "{:?}", start.elapsed());
            }
            run.begin_a_turn();
            ending.join().unwrap();
        });
        fs::remove_file(run.0.join(TRANSCRIPT)).unwrap();
    }
    assert_open(&mut to_notes);
}

// spec(MCP under Antigravity): It ends nothing when a `-read` rule covers Antigravity's transcripts (see [PERMISSIONS](#permissions)), because it can't tell when Antigravity sends the prompt.
#[test]
fn a_wait_that_is_over_ends_nothing() {
    let run = Run::new("over");
    run.write("server.sh", SERVER);
    run.write(
        "config/mcp_config.json",
        r#"{"mcpServers": {"stuck": {"command": "./server.sh", "args": ["stuck"]}}}"#,
    );
    // The turn of an earlier run, which this one resumes.
    run.begin_a_turn();
    let mut harness = Command::new("sh")
        .args(["-c", "sh ./server.sh stuck & echo; wait $!; exit 7"])
        .current_dir(&run.0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    harness.stdout.take().unwrap().read_exact(&mut [0]).unwrap();
    let start = Instant::now();
    let end_after = |held: Held, within| {
        let (ended, _running) = io::pipe().unwrap();
        held.end_after(within, Duration::ZERO, harness.id(), ended);
    };
    let held = run.held();
    run.write(TRANSCRIPT, "{}\n{}\n");
    end_after(held, Duration::ZERO);
    // Nor does one that can't be told.
    let brain = |mode| fs::set_permissions(run.0.join("brain"), Permissions::from_mode(mode));
    brain(0o300).unwrap();
    end_after(run.held(), Duration::ZERO);
    brain(0o700).unwrap();

    // Nor does one whose harness has ended last to its limit.
    let (ended, ending) = io::pipe().unwrap();
    drop(ending);
    (run.held()).end_after(NEVER, Duration::ZERO, harness.id(), ended);
    // Nor one whose servers have all started.
    fs::create_dir_all(run.0.join("started/stuck")).unwrap();
    end_after(run.held(), NEVER);
    // Nor one with no server.
    run.write("config/mcp_config.json", "{}");
    end_after(run.held(), NEVER);
    assert!(start.elapsed() < NEVER, "{:?}", start.elapsed());

    assert_eq!(harness.try_wait().unwrap(), None);
    guest::linux::kill_tree(harness.id());
    harness.wait().unwrap();
}
