//! `ap acp`, from SPEC.md's `ap acp` section, with no VM: what it does
//! before it reads a message, and what it answers that starts no run. The
//! ACP project's own client drives it, as an editor would, so a client that
//! we didn't write reads what `ap acp` writes, and writes what it reads. The
//! sessions are in `t1`.

#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::thread::{self, JoinHandle};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    InitializeRequest, ListSessionsRequest, McpServer, McpServerStdio, NewSessionRequest,
};
use agent_client_protocol::{Agent, Client, ErrorCode, Lines, UntypedMessage};
use common::Started;
use common::starts::Starts;
use futures::StreamExt;
use serde_json::{Value, json};

/// The seconds that `ap acp` may run in a test: a guard against a hang, far
/// past the slowest run seen.
const TIMEOUT: &str = "60";

/// An agent that a test builds, and never starts.
const AGENTFILE: &str = "AGENT claude:2.1.0\nOS minimal\nNETWORK -\nPOLICY -\n";

/// A test's own home, with the stand-in OS layer in its store.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("acp")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let store = home.join(".local/share/ap");
        fs::create_dir_all(&store).unwrap();
        common::seed_os(&store);
        Scratch { root, home }
    }

    /// `ap` with `args`, under a timeout, with only `HOME` in its
    /// environment.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("timeout");
        command
            .args(["-k", "10", TIMEOUT, env!("CARGO_BIN_EXE_ap")])
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.home);
        command
    }

    /// Builds the agent `name` from [`AGENTFILE`] and `secrets`, its `SECRET`
    /// lines, approving what it asks.
    fn build(&self, name: &str, secrets: &str) {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Agentfile"), format!("{AGENTFILE}{secrets}")).unwrap();
        common::pin_harness(&self.home, &dir);
        let grants = self.root.join("approved-grants");
        let asked = format!("AGENT claude\nNETWORK -\nPOLICY -\n{secrets}");
        fs::write(&grants, asked).unwrap();
        let approve = format!("--approve={}", grants.display());
        let built = (self.command(&["build", &approve, dir.to_str().unwrap()]))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(built.status.code(), Some(0), "{built:?}");
    }
}

// spec(Commands): A command fails when the agent or the run that it acts on doesn't exist.
// spec(Commands): One that fails says why on standard error, and exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`, `ap boot`, or `ap inspect --network`, and with status 1 if it is any other.
// spec(Commands): `ap acp` and `ap mcp` do so before they read a message.
#[test]
fn ap_acp_with_no_such_agent_says_so_and_fails_before_it_reads_a_message() {
    let scratch = Scratch::new("missing");
    scratch.build("coder", "");
    for missing in ["writer", "../coder"] {
        // Its input holds a message, and stays open.
        let (mut editor, input) = UnixStream::pair().unwrap();
        let initialize = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n";
        editor.write_all(initialize).unwrap();
        let failed = scratch
            .command(&["acp", missing])
            .stdin(OwnedFd::from(input.try_clone().unwrap()))
            .output()
            .unwrap();
        assert_eq!(failed.status.code(), Some(125), "{failed:?}");
        assert!(failed.stdout.is_empty(), "{failed:?}");
        assert_eq!(
            String::from_utf8(failed.stderr).unwrap(),
            format!("ap: no agent named {missing}\n")
        );
        // The message is still there, unread.
        input.set_nonblocking(true).unwrap();
        let mut unread = vec![0; initialize.len() + 1];
        let read = (&input).read(&mut unread).unwrap();
        assert_eq!(&unread[..read], initialize);
    }
}

// spec(Commands): One that fails says why on standard error, and exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`, `ap boot`, or `ap inspect --network`, and with status 1 if it is any other.
#[test]
fn an_ap_acp_that_can_t_serve_says_why_and_fails_with_status_125() {
    let scratch = Scratch::new("no-store");
    // A relative `HOME` gives the store no place.
    let failed = scratch
        .command(&["acp", "coder"])
        .env("HOME", "home")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(125), "{failed:?}");
    assert!(failed.stdout.is_empty(), "{failed:?}");
    assert_eq!(
        String::from_utf8(failed.stderr).unwrap(),
        "ap: HOME isn't an absolute path, so there's no place for the store\n"
    );
}

/// The ACP project's line transport on `ap acp`'s standard input and
/// output, and the thread that reads the output, which returns each line
/// that `ap acp` wrote, once its output ends.
fn lines(
    input: ChildStdin,
    output: impl Read + Send + 'static,
) -> (
    Lines<
        impl futures::Sink<String, Error = io::Error>,
        impl futures::Stream<Item = io::Result<String>>,
    >,
    JoinHandle<Vec<String>>,
) {
    let (lines, incoming) = futures::channel::mpsc::unbounded();
    let reader = thread::spawn(move || {
        let mut written = Vec::new();
        for line in BufReader::new(output).lines() {
            let Ok(line) = line else { break };
            // Once the client is gone, the rest is only kept.
            let _ = lines.unbounded_send(line.clone());
            written.push(line);
        }
        written
    });
    let outgoing = futures::sink::unfold(input, async |mut input: ChildStdin, line: String| {
        input.write_all(format!("{line}\n").as_bytes())?;
        Ok::<_, io::Error>(input)
    });
    (Lines::new(outgoing, incoming.map(Ok)), reader)
}

// spec(Commands): `ap acp` and `ap mcp` read and write one JSON-RPC message per line, in UTF-8, as their protocol's transport on standard input and output says, and write nothing else to standard output.
// spec(Commands): They write their own messages, such as a warning, to standard error.
// spec(ap acp): A `session/new` whose `_meta` names another agent is an error.
// spec(ap acp): After its standard input closes, `ap acp` exits 0.
#[test]
fn the_acp_project_s_client_drives_ap_acp() {
    let scratch = Scratch::new("sdk");
    scratch.build("coder", "");
    let file = scratch.root.join("file");
    fs::write(&file, "not a directory\n").unwrap();
    let mut acp = scratch
        .command(&["acp", "coder"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (transport, reader) = lines(acp.stdin.take().unwrap(), acp.stdout.take().unwrap());
    let mut stderr = acp.stderr.take().unwrap();
    let editor = Client
        .v1()
        .connect_with(transport, async |connection: ConnectionTo<Agent>| {
            let initialized = connection
                .send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            assert_eq!(initialized.protocol_version, ProtocolVersion::V1);
            let offered = initialized.agent_capabilities;
            assert!(!offered.load_session);
            assert!(offered.session_capabilities.list.is_some());
            assert!(offered.session_capabilities.close.is_some());

            let agents = connection
                .send_request(UntypedMessage::new("_ap/agents", json!({}))?)
                .block_task()
                .await?;
            assert_eq!(
                agents,
                json!({"agents": [{"name": "coder", "harness": "claude"}]})
            );

            let mut meta = serde_json::Map::new();
            meta.insert("ap/agent".into(), json!("writer"));
            let other = NewSessionRequest::new(scratch.root.clone()).meta(meta);
            let refused = connection.send_request(other).block_task().await;
            let refused = refused.expect_err("a session of another agent");
            assert_eq!(refused.code, ErrorCode::INVALID_PARAMS);
            assert_eq!(
                refused.message,
                "this server runs only coder, and ap/agent names writer"
            );

            // A session that `ap run` would refuse starts nothing either,
            // and the MCP servers that the editor sent are only warned of.
            let server = McpServerStdio::new("editor's", "/bin/true");
            let unshared =
                NewSessionRequest::new(file.clone()).mcp_servers(vec![McpServer::Stdio(server)]);
            let refused = connection.send_request(unshared).block_task().await;
            let refused = refused.expect_err("a session in a file");
            assert_eq!(refused.code, ErrorCode::INVALID_PARAMS);
            assert!(
                refused.message.ends_with(": it isn't a directory"),
                "{}",
                refused.message
            );

            let listed = connection
                .send_request(ListSessionsRequest::new())
                .block_task()
                .await?;
            assert!(listed.sessions.is_empty(), "{listed:?}");
            Ok(())
        });
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(editor)
        .unwrap();

    // The client is gone, so `ap acp`'s input has ended, and so has it.
    let status = acp.wait().unwrap();
    assert_eq!(status.code(), Some(0), "{status:?}");
    let written = reader.join().unwrap();
    assert_eq!(written.len(), 5, "{written:?}");
    for line in written.iter() {
        let message: Value = serde_json::from_str(line).unwrap();
        assert_eq!(message["jsonrpc"], "2.0", "{line}");
    }
    let mut warned = String::new();
    stderr.read_to_string(&mut warned).unwrap();
    assert_eq!(
        warned,
        "ap: ap starts none of the 1 MCP servers that the client sent, because an agent's MCP servers come from its Agentfile\n"
    );
}

/// `ap acp` blocks the signals that end it, and its sessions' processes
/// inherit the block. A command that one of them starts doesn't, so it ends
/// as it would in your shell.
// spec(ap acp): A signal that reaches a `SECRET`'s command in a session acts on it as it would in your shell.
#[test]
fn a_signal_ends_the_secret_s_command_that_a_session_waits_for() {
    let scratch = Scratch::new("secret-signal");
    scratch.build("coder", "SECRET TOKEN visible\n");
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    // It says which process it is, and then waits. The wait is a guard
    // against a hang: if the signal doesn't end it, it prints nothing, and
    // the session says that instead.
    let waits = "echo $$ >&2; exec sleep 30";
    let set = scratch
        .command(&["secret", "set", "TOKEN", "--command", waits])
        .output()
        .unwrap();
    assert_eq!(set.status.code(), Some(0), "{set:?}");

    for signal in [libc::SIGINT, libc::SIGTERM] {
        let mut acp = scratch
            .command(&["acp", "coder"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut editor = acp.stdin.take().unwrap();
        for (id, method, params) in [
            (1, "initialize", json!({"protocolVersion": 1})),
            (2, "session/new", json!({"cwd": project, "mcpServers": []})),
        ] {
            let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            writeln!(editor, "{request}").unwrap();
        }
        let mut said = String::new();
        let mut stderr = BufReader::new(acp.stderr.take().unwrap());
        stderr.read_line(&mut said).unwrap();
        let command: libc::pid_t = said.trim_end().parse().expect(&said);
        // SAFETY: a plain call. The command is still waiting, so the id is
        // its own.
        assert_eq!(unsafe { libc::kill(command, signal) }, 0);

        let answers = BufReader::new(acp.stdout.take().unwrap()).lines();
        let refused = answers
            .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
            .find(|answer| answer["id"] == 2)
            .expect("no answer to session/new");
        let why = refused["error"]["message"].as_str().unwrap_or_default();
        let ended = format!("was killed by signal {signal}");
        assert!(why.ends_with(&ended), "{refused}");
        drop(editor);
        let status = acp.wait().unwrap();
        assert_eq!(status.code(), Some(0), "{status:?}");
    }
}

// Were `ap acp` to start a session's process by a `vfork`, it would sleep
// until the new one begins its program. A stop that took effect there first
// would leave `ap acp` neither stopped nor running.
#[test]
fn an_ap_acp_suspended_as_it_starts_a_session_stops_and_goes_on() {
    let scratch = Scratch::new("suspended-in-a-start");
    scratch.build("coder", "");
    let (input, mut editor) = io::pipe().unwrap();
    for (id, method, params) in [
        (1, "initialize", json!({"protocolVersion": 1})),
        (
            2,
            "session/new",
            json!({"cwd": scratch.root, "mcpServers": []}),
        ),
    ] {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(editor, "{request}").unwrap();
    }
    let written = scratch.root.join("written");
    let output = fs::File::create(&written).unwrap();
    let (starts, mut acp) = Starts::of(|| {
        let child = Command::new(env!("CARGO_BIN_EXE_ap"))
            .args(["acp", "coder"])
            .env_clear()
            .env("HOME", &scratch.home)
            .stdin(input)
            .stdout(output)
            .stderr(Stdio::piped())
            // As a shell starts a job.
            .process_group(0)
            .spawn();
        Started(Some(child.unwrap()))
    });

    let answer = || {
        let written = fs::read_to_string(&written).unwrap();
        let mut answers = (written.lines()).filter_map(|line| serde_json::from_str(line).ok());
        answers.find(|answer: &Value| answer["id"] == 2)
    };
    let held = starts.suspend_in_each(&mut acp, || answer().is_some());

    // The session's process is the first.
    assert_eq!(held.first(), Some(&libc::SYS_execve));
    // It may still be starting others, which then fail.
    drop(starts);
    drop(editor);
    let acp = acp.output();
    assert_eq!(acp.status.code(), Some(0), "{acp:?}");
    let answer = answer().expect("no answer to session/new");
    assert!(answer["result"]["sessionId"].is_string(), "{answer}");
}
