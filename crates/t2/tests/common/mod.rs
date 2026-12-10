//! What the T2 checks share: a home of their own for a static `ap`, an
//! `ap run` in a terminal of its own, and the fake upstream, which stands in
//! for a harness's model.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the tests that use them need Linux")
)]

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, PipeWriter, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use acp::{AgentInfo, Error, RunInfo};
use ap::fetch;
use ap::session::Session;
use ap::store::Store;
use control::{Host, Start};
use extensions::json::{self, Value};
use guest::linux::{open_terminal, program_has_ended, take_terminal};
use guest::protocol::Size;
use t1::started::Started;
use t1::{guest_binary, kernel, os};

/// The lockfile line of each harness a proof tests, which pins it to an
/// exact version and its digests. A pin keeps a new release from changing
/// what these checks see, and a cached download needs no network.
const PINS: &str = include_str!("../../harnesses.lock");

/// A pinned harness.
pub struct Pin {
    /// Its exact version, for `AGENT`.
    pub version: &'static str,
    /// Its line in `Agentfile.lock`.
    pub lock: String,
}

/// The pin of `harness`.
pub fn pin(harness: &str) -> Pin {
    let line = PINS
        .lines()
        .find(|line| {
            line.strip_prefix("HARNESS ")
                .and_then(|rest| rest.strip_prefix(harness))
                .is_some_and(|rest| rest.starts_with(' '))
        })
        .unwrap_or_else(|| panic!("harnesses.lock pins no {harness}"));
    Pin {
        version: line.split(' ').nth(2).expect("a pin has a version"),
        lock: format!("{line}\n"),
    }
}

/// How long `ap build` may take, in seconds, downloading the harness
/// included, and how long any other `ap` command may take.
const WITHIN: &str = "600";

/// A home of its own, with the kernel and the OS layer in its store, so that
/// `ap` reads none of the owner's files. Downloads go to a cache that
/// outlasts it, so that a harness is downloaded once per tree. The gate
/// keeps each pinned file from that cache for the next tree, so it looks for
/// the cache at this path.
pub struct Scratch {
    pub root: PathBuf,
    home: PathBuf,
    cache: PathBuf,
    /// `XDG_RUNTIME_DIR`, where `ap` keeps the sockets of active runs.
    runtime: PathBuf,
    ap: PathBuf,
}

impl Scratch {
    pub fn new(test: &str) -> Scratch {
        let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let root = tmp.join(format!("t2-{test}-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let store = Store::new(home.join(".local/share/ap"));
        store
            .put(
                fetch::kernel().sha256,
                File::open(kernel::vmlinux()).unwrap(),
            )
            .unwrap();
        os::put(&home.join(".local/share/ap"));
        let cache = tmp.join("t2-cache");
        let runtime = root.join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        Scratch {
            root,
            home,
            cache,
            runtime,
            ap: guest_binary::ap(),
        }
    }

    /// The static `ap` as `program` starts it, with only `HOME`,
    /// `XDG_CACHE_HOME`, and `XDG_RUNTIME_DIR` in its environment.
    pub fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CACHE_HOME", &self.cache)
            .env("XDG_RUNTIME_DIR", &self.runtime);
        command
    }

    /// `ap run` of the agent `name`. It has no `timeout`, because that would
    /// take it out of its terminal's foreground.
    pub fn run(&self, name: &str) -> Command {
        let mut command = self.command(&self.ap);
        command.args(["run", name]);
        command
    }

    /// `ap` with `args`, under a timeout, with no input.
    pub fn ap(&self, args: &[&str]) -> Output {
        (self.ap_command(args).stdin(Stdio::null()).output()).unwrap()
    }

    /// `ap` with `args`, under a timeout.
    pub fn ap_command(&self, args: &[&str]) -> Command {
        let mut command = self.command(Path::new("timeout"));
        command.args(["-k", "10", WITHIN]).arg(&self.ap).args(args);
        command
    }

    /// Builds the agent `name` from this Agentfile and lockfile, approving
    /// what it asks, and downloading the harness unless the cache has it.
    pub fn build(&self, name: &str, agentfile: &str, lock: &str) {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        fs::write(dir.join("Agentfile.lock"), lock).unwrap();
        let instructions = agentfile::parse(agentfile).unwrap();
        let grants = ap::approval::grants(&instructions, |text| {
            ap::paths::HostPath::resolve(text, &dir, &self.home)
        })
        .unwrap();
        let approved = self.root.join("approved-grants");
        fs::write(&approved, grants.to_string()).unwrap();
        let approve = format!("--approve={}", approved.display());
        let built = self.ap(&["build", &approve, dir.to_str().unwrap()]);
        assert_eq!(built.status.code(), Some(0), "{built:?}");
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// `ap run` in a terminal of its own. Dropping it kills `ap run`, which
/// stops the VM, so a failed check leaves none behind.
pub struct Interactive {
    run: Child,
    /// Everything the terminal has shown.
    shown: Arc<Mutex<Vec<u8>>>,
    /// Closing this stops the reader, which lets go of its side of the
    /// terminal.
    stop_reading: Option<PipeWriter>,
    reader: Option<thread::JoinHandle<()>>,
    /// Both sides, kept open until the run is killed.
    _terminal: (File, File),
}

impl Interactive {
    /// Starts `command`, an `ap run`, in a terminal.
    pub fn start(mut command: Command) -> Interactive {
        let size = Size {
            rows: 40,
            columns: 120,
        };
        let (controller, terminal) = open_terminal(size).unwrap();
        command
            .stdin(terminal.try_clone().unwrap())
            .stdout(terminal.try_clone().unwrap())
            .stderr(terminal.try_clone().unwrap());
        // SAFETY: `take_terminal` only makes system calls.
        unsafe { command.pre_exec(take_terminal) };
        let shown = Arc::new(Mutex::new(Vec::new()));
        let mut side = controller.try_clone().unwrap();
        let screen = Arc::clone(&shown);
        let (stopped, stop_reading) = io::pipe().unwrap();
        // Nothing between here and the guard below can panic.
        let run = command.spawn().unwrap();
        drop(command);
        let reader = thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(false) = program_has_ended(side.as_fd(), stopped.as_fd()) {
                match side.read(&mut buffer) {
                    Ok(count @ 1..) => screen.lock().unwrap().extend_from_slice(&buffer[..count]),
                    _ => return,
                }
            }
        });
        Interactive {
            run,
            shown,
            stop_reading: Some(stop_reading),
            reader: Some(reader),
            _terminal: (controller, terminal),
        }
    }

    /// Everything the terminal has shown, escape sequences included.
    pub fn shown(&self) -> String {
        String::from_utf8_lossy(&self.shown.lock().unwrap()).into_owned()
    }

    /// Waits until `done`, given what the terminal has shown, returns true,
    /// and asks it again every 100 ms. Fails, naming `what` it waited for,
    /// if the run exits first, or `within` passes.
    pub fn wait_until(&mut self, what: &str, within: Duration, mut done: impl FnMut(&str) -> bool) {
        let deadline = Instant::now() + within;
        loop {
            // Read before `done` asks, so a run that gets there and then
            // exits still passes.
            let exited = self.run.try_wait().unwrap();
            let shown = self.shown();
            if done(&shown) {
                return;
            }
            assert!(
                exited.is_none(),
                "exited {exited:?} while waiting for {what}: {shown}"
            );
            assert!(
                Instant::now() < deadline,
                "waited {within:?} for {what}: {shown}"
            );
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Interactive {
    fn drop(&mut self) {
        let _ = self.run.kill();
        let _ = self.run.wait();
        drop(self.stop_reading.take());
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// An MCP server over stdio, in `sh`, because `OS minimal` has no Node. It
/// answers `initialize` with the client's protocol version, lists one tool,
/// `note`, and answers any other request with an empty result.
pub const MCP_SERVER: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -nE 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  [ -n "$id" ] || continue
  case $line in
    *'"method":"initialize"'*)
      version=$(printf '%s' "$line" | sed -nE 's/.*"protocolVersion":"([^"]*)".*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"notes","version":"0"}}}\n' "$id" "$version" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"note","description":"Takes a note.","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;

/// Puts beside the Agentfile of the agent `name` a skill, `tidy-notes`, at
/// `./skills/tidy-notes`, and at `./mcp` a `.mcp.json`, which `ap build`
/// reads for either harness. Its one server, `notes`, is a shell script
/// beside it. Returns the lines that install them.
pub fn extensions(scratch: &Scratch, name: &str) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch.root.join(name);
    let skill = dir.join("skills/tidy-notes");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: tidy-notes\ndescription: Tidies notes.\n---\nTidy the notes.\n",
    )
    .unwrap();
    let mcp = dir.join("mcp");
    fs::create_dir_all(&mcp).unwrap();
    let servers = r#"{"mcpServers":{"notes":{"command":"./server.sh"}}}"#;
    fs::write(mcp.join(".mcp.json"), servers).unwrap();
    fs::write(mcp.join("server.sh"), MCP_SERVER).unwrap();
    fs::set_permissions(mcp.join("server.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    "SKILL ./skills/tidy-notes\nMCP ./mcp\n"
}

/// Puts beside the Agentfile of the agent `name` a plugin, `tools`, at
/// `./plugin`, written for `written_for`, `claude` or `codex`, in that
/// harness's own format: the skill `tidy-plugin`, the MCP server `jot`, a
/// copy of [`MCP_SERVER`] in the plugin, and for Claude Code the command
/// `hello`. Returns the line that installs it.
pub fn plugin(scratch: &Scratch, name: &str, written_for: &str) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch.root.join(name).join("plugin");
    let skill = dir.join("skills/tidy-plugin");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: tidy-plugin\ndescription: Tidies plugins.\n---\nTidy the plugins.\n",
    )
    .unwrap();
    fs::write(dir.join("server.sh"), MCP_SERVER).unwrap();
    fs::set_permissions(dir.join("server.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    match written_for {
        "claude" => {
            fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
            fs::create_dir_all(dir.join("commands")).unwrap();
            fs::write(
                dir.join(".claude-plugin/plugin.json"),
                r#"{"name":"tools"}"#,
            )
            .unwrap();
            fs::write(dir.join("commands/hello.md"), "Say hello.\n").unwrap();
            let servers = r#"{"mcpServers":{"jot":{"command":"${CLAUDE_PLUGIN_ROOT}/server.sh"}}}"#;
            fs::write(dir.join(".mcp.json"), servers).unwrap();
        }
        _ => {
            let manifest = r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"tools"}"#;
            fs::write(dir.join("plugin.json"), manifest).unwrap();
            let servers = r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json","mcpServers":{"jot":{"type":"stdio","command":"./server.sh"}}}"#;
            fs::write(dir.join("mcp.json"), servers).unwrap();
        }
    }
    "PLUGIN ./plugin\n"
}

/// Waits until `ap ps` lists the run that `run` started, and returns its
/// name. Fails if `ap run` exits first, or the run never starts.
pub fn listed(scratch: &Scratch, run: &mut Interactive) -> String {
    let mut name = None;
    run.wait_until("`ap ps` to list the run", STARTS_WITHIN, |_| {
        let listed = String::from_utf8(scratch.ap(&["ps"]).stdout).unwrap();
        let row = listed.lines().nth(1);
        name = row.map(|row| row.split_whitespace().next().unwrap().to_owned());
        name.is_some()
    });
    name.unwrap()
}

/// How long the VM may take to start.
const STARTS_WITHIN: Duration = Duration::from_secs(600);

/// How long the fake upstream may run, in seconds.
const UPSTREAM_TIMEOUT: &str = "1200";

/// Starts the fake upstream in `directory`, and returns it with the port
/// its HTTPS listener took.
pub fn start_upstream(directory: &Path) -> (Started, u16) {
    fs::create_dir_all(directory).unwrap();
    let mut upstream = Started(
        Command::new("timeout")
            .args(["-k", "5", UPSTREAM_TIMEOUT])
            .arg(guest_binary::fake_upstream())
            .arg(directory)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(upstream.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let words: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(words.get(2), Some(&"tls"), "{line}");
    (upstream, words[3].parse().unwrap())
}

/// The lines that let an agent reach the fake upstream, and nothing else,
/// at `host.ap.internal`. The hidden secret makes the proxy decrypt TLS to
/// it, with the run's authority, which the guest trusts.
pub const UPSTREAM_LINES: &str =
    "NETWORK -\nNETWORK +host.ap.internal\nSECRET UPSTREAM @host.ap.internal\n";

/// Starts the agent `name`, whose Agentfile has [`UPSTREAM_LINES`], with
/// `ap run` in a terminal, and the fake upstream in `upstream` reachable.
/// The proxy trusts the upstream's authority. Returns the run, and its
/// name, once `ap ps` lists it.
pub fn run_with_upstream(scratch: &Scratch, name: &str, upstream: &Path) -> (Interactive, String) {
    let mut command = scratch.run(name);
    command
        .env("SSL_CERT_FILE", upstream.join("ca.pem"))
        .env("UPSTREAM", "unused");
    let mut run = Interactive::start(command);
    let name = listed(scratch, &mut run);
    (run, name)
}

/// The requests that the fake upstream in `upstream` kept.
pub fn requests(upstream: &Path) -> Vec<String> {
    let requests = fs::read_dir(upstream.join("requests")).unwrap();
    (requests.flatten())
        .filter_map(|request| fs::read_to_string(request.path()).ok())
        .collect()
}

/// How long a session may take to send its next message, its harness's
/// start in a guest included. Claude Code took 38 to 132 seconds to start
/// on a loaded machine in journey step 8.
const NEXT_WITHIN: Duration = Duration::from_secs(600);

/// What the control API needs of your host, to start one session, whose
/// run this command starts with the static `ap`.
struct OneSession(Mutex<Option<Command>>);

impl Host for OneSession {
    type Run = Session;

    fn agents(&self) -> Vec<AgentInfo> {
        Vec::new()
    }

    fn runs(&self) -> Vec<RunInfo> {
        Vec::new()
    }

    fn start(&self, start: &Start) -> Result<control::Started<Session>, Error> {
        let command = self.0.lock().unwrap().take().ok_or_else(|| Error {
            code: Error::INTERNAL,
            message: "this host starts one session".to_owned(),
            data: None,
        })?;
        ap::session::start(command, start)
    }

    fn warn(&self, warning: &str) {
        eprintln!("{warning}");
    }
}

/// A client of the control API, served on a thread of its own, which
/// answers each question with `allow_once`.
pub struct Client {
    to_server: Option<PipeWriter>,
    lines: Receiver<String>,
    server: Option<JoinHandle<()>>,
    sent: i64,
}

impl Client {
    /// A client that has sent `initialize`, and read its answer, whose
    /// session's run `command` starts.
    pub fn start(command: Command) -> Client {
        let (from_client, to_server) = io::pipe().unwrap();
        let (from_server, to_client) = io::pipe().unwrap();
        let host = OneSession(Mutex::new(Some(command)));
        let server = thread::spawn(move || control::serve(&host, None, from_client, to_client));
        let (lines, received) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(from_server).lines() {
                if lines.send(line.unwrap()).is_err() {
                    return;
                }
            }
        });
        let mut client = Client {
            to_server: Some(to_server),
            lines: received,
            server: Some(server),
            sent: 0,
        };
        let initialize = client.request("initialize", r#"{"protocolVersion":1}"#);
        client.answer(initialize);
        client
    }

    fn send(&mut self, line: &str) {
        writeln!(self.to_server.as_mut().unwrap(), "{line}").unwrap();
    }

    /// Sends a request for `method` with `params`, and returns its ID.
    pub fn request(&mut self, method: &str, params: &str) -> i64 {
        self.sent += 1;
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":{},"method":"{method}","params":{params}}}"#,
            self.sent
        );
        self.send(&line);
        self.sent
    }

    /// The messages from the server before the answer to the request `id`,
    /// with each question answered, and the answer.
    pub fn answer(&mut self, id: i64) -> (Vec<Value>, Value) {
        let mut before = Vec::new();
        loop {
            let line = self.lines.recv_timeout(NEXT_WITHIN);
            let line = line.expect("the server's next line");
            let message = json::parse(&line).unwrap_or_else(|| panic!("not JSON: {line}"));
            let method = message.get("method").and_then(Value::as_str);
            match (message.get("id"), method) {
                (Some(Value::Number(answered)), None) if *answered == id.to_string() => {
                    return (before, message);
                }
                (Some(asked), Some("session/request_permission")) => {
                    let asked = json::line(asked).unwrap();
                    self.send(&format!(
                        r#"{{"jsonrpc":"2.0","id":{asked},"result":{{"outcome":{{"outcome":"selected","optionId":"allow_once"}}}}}}"#
                    ));
                }
                _ => {}
            }
            before.push(message);
        }
    }

    /// Takes a turn of `session` with `text`, and returns its updates and
    /// questions, and its stop reason.
    pub fn turn(&mut self, session: &str, text: &str) -> (Vec<Value>, String) {
        let params = format!(
            r#"{{"sessionId":{},"prompt":[{{"type":"text","text":{}}}]}}"#,
            json::string(session),
            json::string(text),
        );
        let id = self.request("session/prompt", &params);
        let (before, answer) = self.answer(id);
        let reason = at(&answer, &["result", "stopReason"]);
        (before, reason.unwrap_or_else(|| panic!("{answer:?}")))
    }
}

impl Drop for Client {
    /// Hangs up, which stops the session's run, and waits for the server,
    /// which returns once the run has ended.
    fn drop(&mut self) {
        drop(self.to_server.take());
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// The string at `path` in `value`.
pub fn at(value: &Value, path: &[&str]) -> Option<String> {
    let found = path.iter().try_fold(value, |value, name| value.get(name))?;
    found.as_str().map(str::to_owned)
}

/// The kind of each update of `messages`, and the method of each other one.
pub fn kinds(messages: &[Value]) -> Vec<String> {
    (messages.iter())
        .map(|message| {
            (at(message, &["params", "update", "sessionUpdate"]))
                .or_else(|| at(message, &["method"]))
                .unwrap_or_default()
        })
        .collect()
}
