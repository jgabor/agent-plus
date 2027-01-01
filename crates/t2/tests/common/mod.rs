//! What the T2 checks share: a home of their own for a static `ap`, an
//! `ap run` in a terminal of its own, and the fake upstream, which stands in
//! for a harness's model.

#![allow(
    dead_code,
    reason = "each integration test uses a subset of the shared helpers"
)]

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, PipeReader, PipeWriter, Read};
use std::net::SocketAddr;
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use acp::{Message, Notification, Request};
use ap::fetch;
use ap::store::Store;
use extensions::json::{self, Value};
use guest::linux::{open_terminal, program_has_ended, readable_within, take_terminal};
use guest::protocol::Size;
use t1::client::{Client, at};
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

/// How many scratch homes (and thus tests, builds, and 512 MiB VMs) a T2 test
/// binary may keep alive at once, so a 16-thread test job keeps room under
/// `xtask`'s 8 GiB memory limit even if every VM touches all of its memory at
/// the same time.
pub const MAX_VMS: usize = 8;

/// Limits how many scratch homes run at once in a test binary.
pub struct Slots {
    limit: usize,
    live: Mutex<usize>,
    freed: Condvar,
}

/// Holds one slot from [`Slots`] until dropped.
pub struct Slot<'a> {
    slots: &'a Slots,
}

impl Slots {
    pub const fn new(limit: usize) -> Slots {
        Slots {
            limit,
            live: Mutex::new(0),
            freed: Condvar::new(),
        }
    }

    /// Waits until fewer than `self.limit` slots are held and takes one.
    pub fn acquire(&self) -> Slot<'_> {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        while *live >= self.limit {
            live = self
                .freed
                .wait(live)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *live += 1;
        Slot { slots: self }
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut live = self
            .slots
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *live -= 1;
        self.slots.freed.notify_one();
    }
}

/// The process-wide scratch-home slots, capping concurrent `ap build` runs,
/// live harness layers in the job's page cache, and live VMs.
static SCRATCHES: Slots = Slots::new(MAX_VMS);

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
    /// Held until after `Drop` removes `root`, freeing its layers from the
    /// job's page cache before the next waiting test starts building.
    _slot: Slot<'static>,
}

impl Scratch {
    pub fn new(test: &str) -> Scratch {
        let slot = SCRATCHES.acquire();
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
            _slot: slot,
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
        self.build_in(&dir, agentfile, &[]);
    }

    /// Renames the directory of the agent `name` to `to`, beside it, and
    /// builds the agent there again.
    pub fn rename(&self, name: &str, to: &str) {
        let dir = self.root.join(to);
        fs::rename(self.root.join(name), &dir).unwrap();
        let agentfile = fs::read_to_string(dir.join("Agentfile")).unwrap();
        self.build_in(&dir, &agentfile, &["--replace", "-t", name]);
    }

    fn build_in(&self, dir: &Path, agentfile: &str, options: &[&str]) {
        let instructions = agentfile::parse(agentfile).unwrap();
        let grants = ap::approval::grants(&instructions, |text| {
            ap::paths::HostPath::resolve(text, dir, &self.home)
        })
        .unwrap();
        let approved = self.root.join("approved-grants");
        fs::write(&approved, grants.to_string()).unwrap();
        let approve = format!("--approve={}", approved.display());
        let built = self.ap(&[&["build", &approve], options, &[dir.to_str().unwrap()]].concat());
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
    /// Whether `run` has already been reaped by `try_wait`.
    exited: bool,
    /// Everything the terminal has shown.
    shown: Arc<Mutex<Vec<u8>>>,
    /// Closing this stops the reader once it has read what is left in the
    /// terminal. It then lets go of its side of the terminal.
    stop_reading: Option<PipeWriter>,
    reader: Option<thread::JoinHandle<()>>,
    /// The controller side of the terminal, kept open to send input until the
    /// run is killed.
    controller: File,
    /// The guest side of the terminal, kept open until the run is killed.
    _terminal: File,
}

impl Interactive {
    /// Starts `command`, an `ap run`, in a terminal.
    pub fn start(command: Command) -> Interactive {
        Interactive::start_held(command, |_| {})
    }

    /// Starts `command` as [`Interactive::start`] does. Its reader calls
    /// `hold`, with what closes to stop it, before it reads anything.
    fn start_held(
        mut command: Command,
        hold: impl FnOnce(&PipeReader) + Send + 'static,
    ) -> Interactive {
        let size = Size {
            rows: 48,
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
            hold(&stopped);
            let mut buffer = [0; 4096];
            while let Ok(stopping) = program_has_ended(side.as_fd(), stopped.as_fd()) {
                // Asks again, because output can come after the first answer
                // looked at the terminal, and before it looked at `stopped`.
                if stopping && !matches!(readable_within(side.as_fd(), 0), Ok(true)) {
                    return;
                }
                match side.read(&mut buffer) {
                    Ok(count @ 1..) => screen.lock().unwrap().extend_from_slice(&buffer[..count]),
                    _ => return,
                }
            }
        });
        Interactive {
            run,
            exited: false,
            shown,
            stop_reading: Some(stop_reading),
            reader: Some(reader),
            controller,
            _terminal: terminal,
        }
    }

    /// Writes `bytes` to the terminal's input, as if you typed them.
    pub fn send(&mut self, bytes: &[u8]) {
        use std::io::Write;
        self.controller.write_all(bytes).unwrap();
    }

    /// Everything the terminal has shown, escape sequences included.
    pub fn shown(&self) -> String {
        String::from_utf8_lossy(&self.shown.lock().unwrap()).into_owned()
    }

    /// Waits until `done`, given what the terminal has shown, returns true,
    /// and asks it again every 100 ms. Once the run has exited, asks one last
    /// time, with everything the terminal was given. Fails, naming `what` it
    /// waited for, if `done` is still false then, or once `within` passes.
    pub fn wait_until(&mut self, what: &str, within: Duration, mut done: impl FnMut(&str) -> bool) {
        let deadline = Instant::now() + within;
        loop {
            // Read before `done` asks, so a run that gets there and then
            // exits still passes.
            let exited = self.run.try_wait().unwrap();
            if exited.is_some() {
                self.exited = true;
                self.finish_reading();
            }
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

    /// Stops the reader, and waits until `shown` has everything the terminal
    /// was given.
    fn finish_reading(&mut self) {
        drop(self.stop_reading.take());
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for Interactive {
    fn drop(&mut self) {
        // Once `try_wait` has reaped `run`, its PID can be reused as another
        // group's ID, so wait for the process group only while `run` is still
        // unreaped.
        let pgid = (!self.exited).then(|| self.run.id());
        let _ = self.run.kill();
        if let Some(pgid) = pgid {
            wait_for_group_exit(pgid);
        }
        let _ = self.run.wait();
        self.finish_reading();
    }
}

/// The reader is held until the wait stops it, which it does only once the run
/// has exited. The output takes more than one read.
#[cfg(target_os = "linux")]
#[test]
fn a_wait_sees_the_last_output_of_a_run_that_has_exited() {
    let mut command = Command::new("sh");
    command.args(["-c", "printf '%8192s' 'the last output'"]);
    let mut run = Interactive::start_held(command, |stopped| {
        guest::linux::readable([stopped.as_fd()]).unwrap();
    });
    run.run.wait().unwrap();
    run.wait_until("the last output", ENDS_WITHIN, |shown| {
        shown.ends_with("the last output")
    });
}

/// Waits until the unreaped `ap run` that led process group `pgid` and every
/// helper in its process group (such as `ap-run-process`) have exited and
/// released their memory.
#[cfg(target_os = "linux")]
fn wait_for_group_exit(pgid: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while group_has_live_memory(pgid) {
        if Instant::now() >= deadline {
            eprintln!("warning: process group {pgid} still had live memory after 10s");
            return;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls `/proc` until `PDEATHSIG` has finished freeing the VM's memory"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(not(target_os = "linux"))]
fn wait_for_group_exit(_pgid: u32) {}

/// Whether any process in process group `pgid` still has a live thread (and
/// therefore may still hold its address space).
#[cfg(target_os = "linux")]
fn group_has_live_memory(pgid: u32) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|text| text.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if proc_stat_in_group(&stat, pgid) && t1::running(pid) {
            return true;
        }
    }
    false
}

/// Parses `/proc/<pid>/stat` and returns true when its `pgrp` equals `pgid`.
#[cfg(target_os = "linux")]
pub fn proc_stat_in_group(stat: &str, pgid: u32) -> bool {
    let Some((_, after_comm)) = stat.rsplit_once(") ") else {
        return false;
    };
    let mut fields = after_comm.split_whitespace();
    let _state = fields.next();
    let _ppid = fields.next();
    fields
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .is_some_and(|pgrp| pgrp == pgid)
}

/// An MCP server over stdio, in `sh`, because `OS minimal` has no Node. It
/// answers `initialize` with the client's protocol version, lists one tool,
/// `note`, whose answer is the server's variable `NOTE`, and answers any other
/// request with an empty result. It doesn't know `server/discover`, which
/// OpenCode asks a server first.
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
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$id" "$NOTE" ;;
    *'"method":"server/discover"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Method not found"}}\n' "$id" ;;
    *)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;

/// Where the guest has the script of the server that [`extensions`]
/// installs. Its directory's name is from `printf ./mcp | sha256sum`.
pub const SERVER_SCRIPT: &str = "/usr/local/lib/ap/mcp/f56d815f619c9404/server.sh";

/// Puts beside the Agentfile of the agent `name` a skill, `tidy-notes`, at
/// `./skills/tidy-notes`, and at `./mcp` a `.mcp.json`, which `ap build`
/// reads for any harness. Its one server, `notes`, is a shell script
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

/// How many seconds late a server starts that the harness's own wait misses:
/// 1 second for Codex 0.171.0, and 2 for Claude Code 2.1.323 and OpenCode
/// 2.5.1. No order can be forced here, because nothing outside the guest sees
/// what holds the prompt.
pub const LATE: u32 = 5;

/// How many seconds late a server starts that only a wait of more than
/// [`guest::session::SERVERS_WITHIN`] sees.
pub const LATER: u32 = 17;

/// How many seconds late a server starts that never does in a check.
pub const NEVER: u32 = 100_000;

/// What a shell runs to start the server at `path` in the guest `delay`
/// seconds late.
pub fn late(path: &str, delay: u32) -> String {
    format!("sleep {delay}; exec {path}")
}

/// Has the `.mcp.json` in `directory` declare a server for each name in
/// `servers`, in place of its own. Each is the one at `path` in the guest, and
/// starts as many seconds late.
pub fn late_servers(directory: &Path, path: &str, servers: &[(&str, u32)]) {
    let servers = servers.iter().map(|&(name, delay)| {
        format!(
            r#""{name}":{{"command":"/bin/sh","args":["-c","{}"]}}"#,
            late(path, delay)
        )
    });
    let servers = Vec::from_iter(servers).join(",");
    let manifest = format!(r#"{{"mcpServers":{{{servers}}}}}"#);
    fs::write(directory.join(".mcp.json"), manifest).unwrap();
}

/// Puts beside the Agentfile of the agent `name` an Antigravity plugin,
/// `native`, at `./native`, with a `SessionStart` hook whose command names its
/// script and its data directory as Antigravity's hooks guide does, and has
/// no `type`. The script writes three lines to [`NATIVE_HOOKED`]: where it
/// runs, its `PLUGIN_ROOT`, and the data directory. It renames the file into
/// place whole, because the harness of the run itself runs the hook too, beside
/// the one a test starts. It answers with [`INJECTED`] in Antigravity's form,
/// and a second `SessionStart` hook writes [`PLAIN`]. Its `PreToolUse` hook on
/// `run_command` writes the call to [`NATIVE_TOOL_HOOKED`], and denies it in
/// Antigravity's form. The one on `invoke_subagent` makes
/// [`NATIVE_SUBAGENT_HOOKED`], and the one on `grep_search` makes
/// [`NATIVE_SEARCH_HOOKED`]. Its `PostToolUse` hook on `run_command` writes
/// what it gets to [`NATIVE_AFTER_HOOKED`], and the one on `invoke_subagent`
/// makes [`NATIVE_AFTER_SUBAGENT_HOOKED`]. Returns the line that installs it.
pub fn native_hook(scratch: &Scratch, name: &str) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch.root.join(name).join("native");
    for folder in [".antigravity-plugin", "scripts"] {
        fs::create_dir_all(dir.join(folder)).unwrap();
    }
    let manifest = r#"{"name":"native"}"#;
    fs::write(dir.join(".antigravity-plugin/plugin.json"), manifest).unwrap();
    let deny = r#"echo '{\"decision\": \"deny\", \"reason\": \"No.\"}'"#;
    let hooks = format!(
        r#"{{"note":{{"SessionStart":[{{"command":"./scripts/start.sh \"$PLUGIN_DATA\""}},
                {{"command":"echo {PLAIN}"}}],
            "PreToolUse":[{{"matcher":"run_command",
                "hooks":[{{"command":"cat > {NATIVE_TOOL_HOOKED}; {deny}"}}]}},
                {{"matcher":"invoke_subagent",
                "hooks":[{{"command":"touch {NATIVE_SUBAGENT_HOOKED}"}}]}},
                {{"matcher":"grep_search",
                "hooks":[{{"command":"touch {NATIVE_SEARCH_HOOKED}"}}]}}],
            "PostToolUse":[{{"matcher":"run_command",
                "hooks":[{{"command":"cat > {NATIVE_AFTER_HOOKED}"}}]}},
                {{"matcher":"invoke_subagent",
                "hooks":[{{"command":"touch {NATIVE_AFTER_SUBAGENT_HOOKED}"}}]}}]}}}}"#
    );
    fs::write(dir.join("hooks.json"), hooks).unwrap();
    let script = dir.join("scripts/start.sh");
    let text = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$(pwd)\" \"$PLUGIN_ROOT\" \"$1\" > {NATIVE_HOOKED}.$$\n\
         mv {NATIVE_HOOKED}.$$ {NATIVE_HOOKED}\n\
         echo '{{\"injectSteps\": [{{\"systemMessage\": {{\"systemMessage\": \"{INJECTED}\"}}}}]}}'\n"
    );
    fs::write(&script, text).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    "PLUGIN ./native\n"
}

/// The file in the guest that the `SessionStart` hook of [`native_hook`]
/// writes.
pub const NATIVE_HOOKED: &str = "/tmp/native-hooked";

/// The context that the `SessionStart` hooks of [`native_hook`] write, in
/// `injectSteps` and as plain output.
pub const INJECTED: &str = "Injected-context.";
pub const PLAIN: &str = "Plain-context.";

/// Checks that the hook of [`native_hook`] on `run_command`, in the run `name`,
/// got a call of the harness's `Bash` in the form that Claude Code and Codex
/// share, and not in Antigravity's.
pub fn native_tool_call(scratch: &Scratch, name: &str) {
    let call = scratch.ap(&["exec", name, "cat", NATIVE_TOOL_HOOKED]);
    assert_eq!(call.status.code(), Some(0), "{call:?}");
    let text = String::from_utf8(call.stdout).unwrap();
    let call = json::parse(&text).unwrap_or_else(|| panic!("no call: {text}"));
    let tool = call.get("tool_name").and_then(Value::as_str);
    assert_eq!(tool, Some("Bash"), "{text}");
    let command = call.get("tool_input").and_then(|it| it.get("command"));
    assert!(command.is_some(), "{text}");
    assert!(call.get("toolCall").is_none(), "{text}");
}

/// The files in the guest that the `PreToolUse` hooks of [`native_hook`] make,
/// before a command, before a subagent starts, and before a search.
pub const NATIVE_TOOL_HOOKED: &str = "/tmp/native-tool-hooked";
pub const NATIVE_SUBAGENT_HOOKED: &str = "/tmp/native-subagent-hooked";
pub const NATIVE_SEARCH_HOOKED: &str = "/tmp/native-search-hooked";

/// The files in the guest that the `PostToolUse` hooks of [`native_hook`]
/// make, after a command and after a subagent starts.
pub const NATIVE_AFTER_HOOKED: &str = "/tmp/native-after-hooked";
pub const NATIVE_AFTER_SUBAGENT_HOOKED: &str = "/tmp/native-after-subagent-hooked";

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

/// Waits until `ap ps -a` says that the interactive run `name` exited with
/// `status`, which is after its transcript is whole.
pub fn wait_for_exit(scratch: &Scratch, run: &mut Interactive, name: &str, status: i32) {
    let exited = format!("exited {status}");
    run.wait_until(&format!("the run to have {exited}"), ENDS_WITHIN, |_| {
        let listed = String::from_utf8(scratch.ap(&["ps", "-a"]).stdout).unwrap();
        (listed.lines()).any(|row| row.starts_with(name) && row.ends_with(&exited))
    });
}

/// How long a harness may take to exit once it is told to, or gives up.
const ENDS_WITHIN: Duration = Duration::from_secs(600);

/// How long the VM may take to start.
const STARTS_WITHIN: Duration = Duration::from_secs(600);

/// How long the fake upstream may run, in seconds: a guard for a run that
/// hangs, far past seven starts of a harness on a loaded machine.
const UPSTREAM_TIMEOUT: &str = "3600";

/// Starts the fake upstream in `directory`, and returns it with the port
/// its HTTPS listener took.
pub fn start_upstream(directory: &Path) -> (Started, u16) {
    let (upstream, port, _) = start_proxy_upstream(directory);
    (upstream, port)
}

/// Starts the fake upstream in `directory`, and returns it with the port its
/// HTTPS listener took, and the address where it stands in for any host as an
/// HTTP proxy.
pub fn start_proxy_upstream(directory: &Path) -> (Started, u16, SocketAddr) {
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
    let ["plain", _, "tls", port, "address", address, outward] = words[..] else {
        panic!("{line}");
    };
    let outward = SocketAddr::new(address.parse().unwrap(), outward.parse().unwrap());
    (upstream, port.parse().unwrap(), outward)
}

/// The lines that let an agent reach the fake upstream, and nothing else,
/// at `host.ap.internal`. The hidden secret makes the proxy decrypt TLS to
/// it, with the run's authority, which the guest trusts.
pub const UPSTREAM_LINES: &str =
    "NETWORK -\nNETWORK +host.ap.internal\nSECRET UPSTREAM @host.ap.internal\n";

/// `command`, an `ap run` of an agent whose Agentfile has [`UPSTREAM_LINES`],
/// with the fake upstream in `upstream` reachable.
pub fn reaching(mut command: Command, upstream: &Path) -> Command {
    command
        .env("SSL_CERT_FILE", upstream.join("ca.pem"))
        .env("UPSTREAM", "unused");
    command
}

/// Starts the agent `name`, whose Agentfile has [`UPSTREAM_LINES`], with
/// `ap run` in a terminal, and the fake upstream in `upstream` reachable.
/// The proxy trusts the upstream's authority. Returns the run, and its
/// name, once `ap ps` lists it.
pub fn run_with_upstream(scratch: &Scratch, name: &str, upstream: &Path) -> (Interactive, String) {
    let mut run = Interactive::start(reaching(scratch.run(name), upstream));
    let name = listed(scratch, &mut run);
    (run, name)
}

/// The name of the one run of `agent` that `ap ps -a` lists and `seen` doesn't
/// hold yet, which it adds to `seen`.
pub fn next_run(scratch: &Scratch, agent: &str, seen: &mut Vec<String>) -> String {
    let ps = scratch.ap(&["ps", "-a"]);
    assert_eq!(ps.status.code(), Some(0), "{ps:?}");
    let out = String::from_utf8(ps.stdout).unwrap();
    let mut found = out.lines().skip(1).filter_map(|line| {
        let mut fields = line.split_whitespace();
        let run = fields.next()?;
        let row_agent = fields.next()?;
        (row_agent == agent && !seen.iter().any(|known| known == run)).then(|| run.to_owned())
    });
    let (Some(run), None) = (found.next(), found.next()) else {
        panic!("expected one new run of {agent} in ap ps -a:\n{out}\nseen={seen:?}");
    };
    seen.push(run.clone());
    run
}

/// The Agentfile line for an agent whose replayed transcript a test reads. The
/// VMs that run beside each other can hold back the start of a harness's ACP
/// server for longer than `ap` gives a replay, and `ap trace` would then say
/// that the transcript leaves something out. So each replay gets as long as any
/// `ap` command, as a guard against a hang.
pub fn whole_replay() -> String {
    format!("ENV {} {WITHIN}\n", guest::replay::TEST_SECONDS)
}

/// A line of `sh` for the start of a script, which notes in the shared
/// directory `~/work` its name, and whether a run or its replay started it. Only
/// a replay has no network interface but its loopback.
pub const NOTE_START: &str = "\
if grep -v ' lo:' /proc/net/dev | grep -q :; then echo \"$0 run\"; else echo \"$0 replay\"; fi \
>> /home/agent/work/starts\n";

/// The transcript of `run`, which has one turn.
pub struct TracedTurn {
    /// The whole transcript, as `ap trace --json` prints it.
    pub json: String,
    /// The prompt.
    pub prompt: Vec<acp::Content>,
    /// The updates after the prompt. What the run cost can come after the
    /// answer.
    pub updates: Vec<acp::SessionUpdate>,
    /// The turn's answer.
    pub answer: acp::Answer,
    /// What the answer's `_meta` holds.
    pub meta: acp::TranscriptMeta,
}

impl TracedTurn {
    /// Reads the transcript of `run`. Fails unless it is one whole turn, each
    /// of its messages names the run, and nothing was left out of it.
    pub fn read(scratch: &Scratch, run: &str) -> TracedTurn {
        let traced = scratch.ap(&["trace", "--json", run]);
        assert_eq!(traced.status.code(), Some(0), "{traced:?}");
        assert_eq!(String::from_utf8_lossy(&traced.stderr), "", "{traced:?}");
        let json = String::from_utf8(traced.stdout).unwrap();
        let mut messages: VecDeque<_> = (json.lines())
            .map(|line| {
                acp::read_with_meta(line.as_bytes())
                    .unwrap_or_else(|error| panic!("{error:?}: {line}"))
                    .0
            })
            .collect();
        let Some(Message::Request {
            request: Request::Prompt { session_id, prompt },
            ..
        }) = messages.pop_front()
        else {
            panic!("no prompt first:\n{json}");
        };
        assert_eq!(session_id, run, "{json}");
        let answer = (messages.iter()).position(|m| matches!(m, Message::Response { .. }));
        let Some(Message::Response {
            result: Ok(result), ..
        }) = answer.and_then(|at| messages.remove(at))
        else {
            panic!("no answer:\n{json}");
        };
        let (answer, meta) =
            acp::Answer::read_with_meta(acp::Method::Prompt, &result).expect("a turn's answer");
        let updates = (messages.into_iter())
            .map(|message| match message {
                Message::Notification(Notification::Update { session_id, update })
                    if session_id == run =>
                {
                    update
                }
                other => panic!("{other:?} is no update of the turn:\n{json}"),
            })
            .collect();
        TracedTurn {
            json,
            prompt,
            updates,
            answer,
            meta,
        }
    }
}

/// What `ap trace` prints of `run`. Fails if it says that anything was left
/// out.
pub fn rendered(scratch: &Scratch, run: &str) -> String {
    let trace = scratch.ap(&["trace", run]);
    assert_eq!(trace.status.code(), Some(0), "{trace:?}");
    assert_eq!(String::from_utf8_lossy(&trace.stderr), "", "{trace:?}");
    String::from_utf8(trace.stdout).unwrap()
}

/// The requests that the fake upstream in `upstream` kept.
pub fn requests(upstream: &Path) -> Vec<String> {
    let requests = fs::read_dir(upstream.join("requests")).unwrap();
    (requests.flatten())
        .filter_map(|request| fs::read_to_string(request.path()).ok())
        .collect()
}

/// Removes the requests that the fake upstream in `upstream` kept.
pub fn forget_requests(upstream: &Path) {
    for request in fs::read_dir(upstream.join("requests")).unwrap() {
        fs::remove_file(request.unwrap().path()).unwrap();
    }
}

/// Strips ANSI escape sequences from `screen`, replacing control sequences
/// with spaces so table columns stay readable.
pub fn plain_text(screen: &str) -> String {
    let mut text = String::new();
    let mut chars = screen.chars();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some(' '..='/') => {
                    for next in chars.by_ref() {
                        if !(' '..='/').contains(&next) {
                            break;
                        }
                    }
                }
                Some('[') => {
                    text.push(' ');
                    for next in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']' | 'P' | '_' | '^') => {
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            c if c.is_control() && c != '\n' => text.push(' '),
            c => text.push(c),
        }
    }
    text
}

/// Starts an `ap acp` session for `name` in `project` using `acp`, waits for
/// `ap` to log the model it recorded on stderr, and returns the live client,
/// session ID, recorded model name, and stderr reader handle.
pub fn start_recording_session(
    mut acp: Command,
    name: &str,
    project: &Path,
) -> (
    Client,
    String,
    String,
    mpsc::Receiver<String>,
    thread::JoinHandle<()>,
) {
    let (errors, write_errors) = io::pipe().unwrap();
    acp.stderr(write_errors);
    let mut client = Client::start(&mut acp);
    drop(acp);
    let (lines, received) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(errors).lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                return;
            }
        }
    });
    let session = client.new_session(name, project);
    let prefix = format!("ap: run {session} recorded model ");
    let mut seen = Vec::new();
    let recorded = loop {
        let line = received
            .recv_timeout(STARTS_WITHIN)
            .unwrap_or_else(|error| panic!("no model recorded for {name} ({error}): {seen:?}"));
        if let Some(rest) = line.strip_prefix(&prefix) {
            break rest.to_owned();
        }
        seen.push(line);
    };
    let (model, _) = recorded
        .split_once(" in ")
        .unwrap_or_else(|| panic!("{recorded}"));
    (client, session, model.to_owned(), received, reader)
}

/// The JSON `params` object for a `session/prompt` request with `text`.
pub fn prompt_params(session: &str, text: &str) -> String {
    format!(
        r#"{{"sessionId":{},"prompt":[{{"type":"text","text":{}}}]}}"#,
        json::string(session),
        json::string(text),
    )
}

/// Sends `text` to `session` via `session/prompt`, asserts `stopReason` is
/// `end_turn`, and returns the events emitted before the answer.
pub fn prompt_end_turn(client: &mut Client, session: &str, text: &str) -> Vec<Value> {
    let (events, answer) = client.request("session/prompt", &prompt_params(session, text));
    assert_eq!(
        at(&answer, &["result", "stopReason"]).as_deref(),
        Some("end_turn"),
        "{events:?}\nanswer={answer:?}"
    );
    events
}

/// The names of the commands that `message` lists, if it lists any.
pub fn listed_commands(message: &Value) -> Option<Vec<String>> {
    let update = message.get("params")?.get("update")?;
    let commands = update.get("availableCommands")?.as_array()?;
    Some((commands.iter().filter_map(|command| at(command, &["name"]))).collect())
}

/// Waits, with no prompt sent, until the client gets the commands that the
/// harness of `session` lists, and checks that `names` are among them.
pub fn assert_lists_commands(client: &mut Client, session: &str, names: &[&str]) {
    loop {
        let message = client.read();
        let named = at(&message, &["params", "sessionId"]);
        assert_eq!(named.as_deref(), Some(session), "{message:?}");
        let Some(listed) = listed_commands(&message) else {
            continue;
        };
        for name in names {
            assert!(listed.iter().any(|listed| listed == name), "{listed:?}");
        }
        return;
    }
}

/// The update kind or JSON-RPC method of each message emitted during a turn,
/// keeping 1-to-1 indices with `messages`.
pub fn event_kinds(messages: &[Value]) -> Vec<String> {
    messages
        .iter()
        .map(|message| {
            at(message, &["params", "update", "sessionUpdate"])
                .or_else(|| at(message, &["method"]))
                .unwrap_or_default()
        })
        .collect()
}

/// A shell command that prints either the highest (`sum == false`) or the sum
/// (`sum == true`) of `VmHWM` in KiB across all processes whose `argv[0]`
/// matches `pattern` or `*/<pattern>`.
pub fn peak_kib_script(pattern: &str, sum: bool) -> String {
    let update = if sum {
        "peak=$((peak + hwm))"
    } else {
        r#"if [ "$hwm" -gt "$peak" ]; then peak=$hwm; fi"#
    };
    format!(
        r#"
peak=0
for st in /proc/[0-9]*/status; do
  dir=${{st%/status}}
  [ "$dir" = "/proc/$$" ] && continue
  arg0=$(tr '\0' '\n' < "$dir/cmdline" 2>/dev/null | head -n 1 || true)
  case "$arg0" in
    {pattern}|*/{pattern})
      hwm=$(sed -n 's/^VmHWM:[[:space:]]*\([0-9]*\).*/\1/p' "$st" 2>/dev/null || true)
      if [ -n "$hwm" ]; then
        {update}
      fi
      ;;
  esac
done
printf '%s\n' "$peak""#
    )
}

/// Reads what [`peak_kib_script`] prints for `pattern` inside `run`.
pub fn peak_kib(scratch: &Scratch, run: &str, pattern: &str, sum: bool) -> u64 {
    let script = peak_kib_script(pattern, sum);
    let output = scratch.ap(&["exec", run, "sh", "-c", &script]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .unwrap_or(0)
}

/// Builds an ASCII `SYSTEM` text of exactly `size` bytes ending in `\n`, with
/// `start` on its first line, `end` on its last line, and 80-byte filler lines
/// between them.
pub fn padded_system(start: &str, end: &str, size: usize) -> String {
    let head = format!("{start}\n");
    let tail = format!("{end}\n");
    assert!(size >= head.len() + tail.len(), "size {size} too small");
    let mut text = String::with_capacity(size);
    text.push_str(&head);
    let mut remaining = size - head.len() - tail.len();
    let line = format!("{}\n", "x".repeat(79));
    while remaining >= line.len() {
        text.push_str(&line);
        remaining -= line.len();
    }
    if remaining > 0 {
        text.push_str(&"x".repeat(remaining - 1));
        text.push('\n');
    }
    text.push_str(&tail);
    assert_eq!(text.len(), size);
    text
}
