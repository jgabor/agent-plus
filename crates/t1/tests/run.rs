//! `ap run` itself: a static `ap` builds an agent whose harness is the fake
//! one, then boots it, headless or in a terminal, and reads what the harness
//! saw.

#![cfg(target_os = "linux")]

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::{OsStr, c_int, c_void};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, PipeWriter, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::num::NonZeroU16;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{self, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use extensions::json;
use guest::linux::{Watch, hung_up, open_terminal, program_has_ended, resize, take_terminal};
use guest::protocol::Size;
use t1::client::runs_of;
use t1::remote::Remote;
use t1::report::{array, seen, sessions, shown, string};
use t1::scratch::{Run, Scratch, opened_once};
use t1::started::{Started, Stop, descendants, stopped, wait_until};
use t1::{guest_binary, os, reserve, running, server, sha256, upstream};

#[path = "../../ap/tests/common/drawn.rs"]
mod drawn;
#[expect(dead_code, reason = "a push needs only some of this module")]
#[path = "../../ap/tests/common/git_server.rs"]
mod git_server;
#[path = "../../ap/tests/common/refused_call.rs"]
mod refused_call;

use git_server::{Access, GitServer};
use refused_call::refuse_call;

/// The status `ap run` exits with when it fails before the harness starts.
const FAILED: i32 = 125;
/// How long one run may take before `timeout` stops `ap run`, and the VM it
/// holds with it.
const TIMEOUT: Duration = Duration::from_secs(120);
const PROMPT: &str = "Say what you can see.";
const BUILT_PROMPT: &str = "What is here?";
/// The fake harness exits with this, so that a run's status is the harness's.
const STATUS: i32 = 3;

/// A scratch home for the test `test`.
fn scratch(test: &str) -> Scratch {
    Scratch::new(&format!("run-{test}"), os::put, TIMEOUT)
}

/// How these checks run the agents a [`Scratch`] builds.
trait Runs {
    /// Runs `ap exec` in the run `name` with these arguments, as `ap` does,
    /// with `input` as its standard input.
    fn exec(&self, name: &str, args: &[&str], input: &[u8]) -> Output;

    /// `ap exec` in the run `name` with these arguments.
    fn exec_command(&self, name: &str, args: &[&str]) -> Command;

    /// The rows `ap ps` prints after its header.
    fn ps(&self) -> Vec<String>;

    /// The rows `ap ps -a` prints after its header, split into columns.
    fn ps_all(&self) -> Vec<Vec<String>>;

    /// The status `ap ps -a` shows for the run `name`, if it lists it.
    fn status_of(&self, name: &str) -> Option<String>;

    /// Runs the agent headless, with `GREETED`, and an empty `EMPTY`, in its
    /// environment too, and returns the fake harness's one line of output,
    /// which describes what it saw.
    fn run(&self, args: &[&str]) -> String;
}

impl Runs for Scratch {
    fn exec(&self, name: &str, args: &[&str], input: &[u8]) -> Output {
        let mut child = self
            .exec_command(name, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    }

    fn exec_command(&self, name: &str, args: &[&str]) -> Command {
        let mut command = self.command(&["exec", name]);
        command.args(args);
        command
    }

    fn ps(&self) -> Vec<String> {
        let output = self.ap(&["ps"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let mut lines = stdout.lines().map(str::to_owned);
        let header = lines.next().unwrap_or_default();
        assert!(header.starts_with("NAME "), "{stdout}");
        lines.collect()
    }

    fn ps_all(&self) -> Vec<Vec<String>> {
        let output = self.ap(&["ps", "-a"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let mut lines = stdout.lines();
        let header: Vec<&str> = lines
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        assert_eq!(header, ["NAME", "AGENT", "STARTED", "STATUS"], "{stdout}");
        lines
            .map(|line| line.split_whitespace().map(str::to_owned).collect())
            .collect()
    }

    fn status_of(&self, name: &str) -> Option<String> {
        self.ps_all()
            .into_iter()
            .find(|row| row[0] == name)
            .map(|row| row[3..].join(" "))
    }

    fn run(&self, args: &[&str]) -> String {
        let mut all = vec!["run"];
        all.extend_from_slice(args);
        let mut command = self.command(&all);
        command.env("GREETED", "the host").env("EMPTY", "");
        let output = command.output().unwrap();
        let stdout = String::from_utf8(output.stdout.clone()).unwrap();
        assert_eq!(output.status.code(), Some(STATUS), "{output:?}");
        assert_eq!(stdout.lines().count(), 1, "{output:?}");
        assert!(stdout.starts_with("{\"arguments\":"), "{output:?}");
        stdout
    }
}

/// How long a failed [`ended`] watches the processes that outlived it.
const LATER: Duration = Duration::from_secs(30);

/// Fails, saying `what`, unless each process in `pids` has ended by
/// `deadline`. The failure says what each process still running waits for,
/// as [`described`] does, and then whether it ended within [`LATER`]. A
/// check that passes reads nothing more than [`running`] does.
#[track_caller]
fn ended(pids: &[u32], deadline: Instant, what: &str) {
    while pids.iter().any(|pid| running(*pid)) && Instant::now() < deadline {
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
    let left: Vec<u32> = pids.iter().copied().filter(|pid| running(*pid)).collect();
    if left.is_empty() {
        return;
    }
    let failed = Instant::now();
    let mut message = format!("{what}: {left:?}");
    for pid in &left {
        message.push_str(&described(*pid));
    }
    let mut endings: Vec<Option<Duration>> = vec![None; left.len()];
    while endings.iter().any(Option::is_none) && failed.elapsed() < LATER {
        for (pid, ending) in left.iter().zip(&mut endings) {
            if ending.is_none() && !running(*pid) {
                *ending = Some(failed.elapsed());
            }
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
    for (pid, ending) in left.iter().zip(endings) {
        match ending {
            Some(after) => message.push_str(&format!(
                "\nprocess {pid}: it ended {after:?} after the check failed"
            )),
            None => message.push_str(&format!(
                "\nprocess {pid}: it was still running {LATER:?} after the check failed"
            )),
        }
    }
    panic!("{message}");
}

/// What the process `pid` waits for, from `/proc`: its command line, each
/// thread's state, what it waits in, and its system call, and its open
/// descriptors, each socket with the processes that hold its far end.
fn described(pid: u32) -> String {
    let mut text = format!("\nprocess {pid} ({})", command_line(pid));
    match fs::read_dir(format!("/proc/{pid}/task")) {
        Ok(tasks) => {
            let mut tids: Vec<String> = tasks
                .flatten()
                .map(|task| task.file_name().to_string_lossy().into_owned())
                .collect();
            tids.sort_by_key(|tid| tid.parse::<u32>().unwrap_or(0));
            for tid in tids {
                let task = format!("/proc/{pid}/task/{tid}");
                let state = fs::read_to_string(format!("{task}/stat"))
                    .ok()
                    .and_then(|stat| Some(stat.rsplit_once(") ")?.1.chars().next()?.to_string()))
                    .unwrap_or_else(|| "unreadable".to_owned());
                text.push_str(&format!(
                    "\n  thread {tid}: state {state}, waits in {}, system call {}",
                    proc_text(&format!("{task}/wchan")),
                    proc_text(&format!("{task}/syscall")),
                ));
            }
        }
        Err(error) => text.push_str(&format!("\n  threads unreadable ({error})")),
    }
    let mut descriptors = match fs::read_dir(format!("/proc/{pid}/fd")) {
        Ok(entries) => entries
            .flatten()
            .filter_map(|entry| {
                let fd = entry.file_name().to_str()?.parse::<u32>().ok()?;
                Some((fd, fs::read_link(entry.path())))
            })
            .collect::<Vec<_>>(),
        Err(error) => {
            text.push_str(&format!("\n  descriptors unreadable ({error})"));
            Vec::new()
        }
    };
    descriptors.sort_by_key(|(fd, _)| *fd);
    for (fd, target) in descriptors {
        let target = match target {
            Ok(target) => target.to_string_lossy().into_owned(),
            Err(error) => format!("unreadable ({error})"),
        };
        text.push_str(&format!("\n  descriptor {fd}: {target}"));
        let Some(inode) = target
            .strip_prefix("socket:[")
            .and_then(|rest| rest.strip_suffix(']'))
            .and_then(|inode| inode.parse::<u32>().ok())
        else {
            continue;
        };
        match far_end(inode) {
            Ok(None | Some(0)) => text.push_str(", which has no far end"),
            Ok(Some(peer)) => {
                let holders = holding(&format!("socket:[{peer}]"));
                match holders.is_empty() {
                    true => {
                        text.push_str(&format!(", whose far end socket:[{peer}] no process holds"))
                    }
                    false => text.push_str(&format!(
                        ", whose far end socket:[{peer}] is held by {}",
                        holders.join(", ")
                    )),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                text.push_str(", which isn't a Unix socket, or has closed")
            }
            Err(error) => text.push_str(&format!(", whose far end is unknown ({error})")),
        }
    }
    text
}

/// The trimmed text of the file at `path`, or why it can't be read.
fn proc_text(path: &str) -> String {
    match fs::read_to_string(path) {
        Ok(text) => text.trim().to_owned(),
        Err(error) => format!("unreadable ({error})"),
    }
}

/// The command line of the process `pid`, its arguments divided by spaces.
fn command_line(pid: u32) -> String {
    match fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(cmdline) => cmdline
            .split(|byte| *byte == 0)
            .filter(|argument| !argument.is_empty())
            .map(String::from_utf8_lossy)
            .collect::<Vec<_>>()
            .join(" "),
        Err(error) => format!("unreadable ({error})"),
    }
}

/// Each process that has a descriptor for `target`, such as
/// `socket:[123]`, as its id and its command line.
fn holding(target: &str) -> Vec<String> {
    let mut holders = Vec::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let holds = fs::read_dir(entry.path().join("fd"))
            .into_iter()
            .flatten()
            .flatten()
            .any(|fd| fs::read_link(fd.path()).is_ok_and(|link| link.as_os_str() == target));
        if holds {
            holders.push(format!("{pid} ({})", command_line(pid)));
        }
    }
    holders
}

const AF_NETLINK: c_int = 16;
const AF_UNIX: u8 = 1;
const SOCK_DGRAM: c_int = 2;
const SOCK_CLOEXEC: c_int = 0o2_000_000;
const NETLINK_SOCK_DIAG: c_int = 4;
const SOCK_DIAG_BY_FAMILY: u16 = 20;
const NLM_F_REQUEST: u16 = 1;
const NLMSG_ERROR: u16 = 2;
const UDIAG_SHOW_PEER: u32 = 4;
const UNIX_DIAG_PEER: u16 = 2;
/// The lengths of a netlink header, and of a `unix_diag_msg` after it.
const NLMSG_HEADER: usize = 16;
const UNIX_DIAG_MSG: usize = 16;

/// The inode of the far end of the Unix socket with inode `inode`, as the
/// kernel's `sock_diag` says, or `None` if it has none. A far end that has
/// closed reads as inode 0.
fn far_end(inode: u32) -> io::Result<Option<u32>> {
    // SAFETY: `socket` takes and returns plain integers.
    let fd = unsafe { socket(AF_NETLINK, SOCK_DGRAM | SOCK_CLOEXEC, NETLINK_SOCK_DIAG) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new, and nothing else owns it.
    let netlink = unsafe { OwnedFd::from_raw_fd(fd) };
    // A `nlmsghdr`, then a `unix_diag_req` that asks for this one socket,
    // in any state, and its peer, with no cookie to match.
    let mut request = Vec::with_capacity(40);
    request.extend(40u32.to_ne_bytes());
    request.extend(SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    request.extend(NLM_F_REQUEST.to_ne_bytes());
    request.extend(1u32.to_ne_bytes());
    request.extend(0u32.to_ne_bytes());
    request.extend([AF_UNIX, 0, 0, 0]);
    request.extend(u32::MAX.to_ne_bytes());
    request.extend(inode.to_ne_bytes());
    request.extend(UDIAG_SHOW_PEER.to_ne_bytes());
    request.extend([0xff; 8]);
    // SAFETY: the request is valid for its whole length.
    let sent = unsafe {
        send(
            netlink.as_raw_fd(),
            request.as_ptr().cast(),
            request.len(),
            0,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut reply = vec![0u8; 8192];
    // SAFETY: the buffer is valid for its whole length, which `recv`
    // writes no further than.
    let got = unsafe {
        recv(
            netlink.as_raw_fd(),
            reply.as_mut_ptr().cast(),
            reply.len(),
            0,
        )
    };
    let got = usize::try_from(got).map_err(|_| io::Error::last_os_error())?;
    let u16_at = |at: usize| u16::from_ne_bytes([reply[at], reply[at + 1]]);
    let u32_at = |at: usize| u32::from_ne_bytes(reply[at..at + 4].try_into().unwrap());
    if got < NLMSG_HEADER + 4 {
        return Err(io::Error::other(format!("a reply of {got} bytes")));
    }
    if u16_at(4) == NLMSG_ERROR {
        let error = u32_at(NLMSG_HEADER) as i32;
        return Err(io::Error::from_raw_os_error(-error));
    }
    let end = (u32_at(0) as usize).min(got);
    let mut at = NLMSG_HEADER + UNIX_DIAG_MSG;
    while at + 4 <= end {
        let (length, kind) = (u16_at(at) as usize, u16_at(at + 2));
        if length < 4 {
            break;
        }
        if kind == UNIX_DIAG_PEER && length >= 8 && at + 8 <= end {
            return Ok(Some(u32_at(at + 4)));
        }
        at += length.div_ceil(4) * 4;
    }
    Ok(None)
}

/// A process that outlives its check says what it waits for. Here, a
/// reader waits for the end of a socket whose far end another process
/// holds, so the failure names that process, and says when the reader
/// ended once the holder had.
#[test]
fn a_process_that_outlives_its_check_names_what_holds_its_socket() {
    let (reading, held) = UnixStream::pair().unwrap();
    let holder = Started(
        Command::new("sleep")
            .arg("10")
            .stdin(OwnedFd::from(held))
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let reader = Started(
        Command::new("cat")
            .stdin(OwnedFd::from(reading))
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let (holder_pid, reader_pid) = (holder.0.id(), reader.0.id());
    // The reader sleeps once it waits to read.
    let asleep = || stat(reader_pid, 0).as_deref() == Some("S");
    let deadline = Instant::now() + Duration::from_secs(3);
    while !asleep() && Instant::now() < deadline {
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
    assert!(asleep(), "the reader didn't wait");
    let failure = std::panic::catch_unwind(|| {
        ended(
            &[reader_pid],
            Instant::now(),
            "the reader outlived its check",
        )
    })
    .unwrap_err();
    let message = failure.downcast_ref::<String>().unwrap();
    assert!(
        message.starts_with("the reader outlived its check"),
        "{message}"
    );
    assert!(
        message.contains(&format!("thread {reader_pid}: ")),
        "{message}"
    );
    assert!(message.contains(": state S, waits in "), "{message}");
    assert!(message.contains("system call "), "{message}");
    assert!(message.contains("descriptor 0: socket:["), "{message}");
    assert!(
        message.contains(&format!("held by {holder_pid} (sleep 10)")),
        "{message}"
    );
    assert!(message.contains("it ended "), "{message}");
}

fn fake(more: &str) -> String {
    format!(
        "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_WRITE ran\nENV FAKE_HARNESS_STATUS {STATUS}\n{more}"
    )
}

/// An Agentfile whose harness is the fake one, as Codex, with `more` lines.
fn fake_codex(more: &str) -> String {
    format!("AGENT codex:0.172.0\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_STATUS {STATUS}\n{more}")
}

/// Whether the fake harness saw `name` in its environment.
fn has_env(report: &str, name: &str) -> bool {
    let line = report.lines().next().unwrap();
    json::parse(line)
        .unwrap()
        .get("environment")
        .and_then(|env| env.get(name))
        .is_some()
}

// spec(Run): `ap run <agent> [-p <prompt>]` starts an agent in a new Linux microVM.
// spec(Run): **Headless or interactive.** A run is headless when it has a non-empty prompt, either `PROMPT` or `-p`/`--prompt` on the command line.
// spec(Run): A headless `ap run` streams the harness's output and exits with the harness's status.
// spec(Run): `/home/agent`
// spec(Run): **Ephemeral.** Every run starts from the image with an empty writable overlay, and the overlay is discarded when the run ends.
// spec(Run): **User.** The agent runs as the non-root user `agent`, with `HOME=/home/agent`.
// spec(Guest environment): Every run has `HOME`, `USER`, `LOGNAME`, `PATH`, `BROWSER`, and the certificate variables that [SECRET](#secret) names, and a run in the `desktop` tier also has `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, and `DISPLAY`.
// spec(Run): The harness asks through `xdg-open`, which `ap` puts first on its `PATH` and names in `BROWSER`.
// spec(Agentfile reference): `ap run` starts that image in an isolated Linux microVM.
// spec(ENV): `ENV` sets an environment variable inside the guest.
// spec(Variables): `${NAME:-default}` uses `default` when `NAME` is unset or empty.
// spec(PROMPT): `PROMPT` embeds your instructions in the agent, so the same task can run on a schedule or be repeated without retyping it.
// spec(PROMPT): `-p` replaces `PROMPT` for that run.
#[test]
fn a_headless_run_starts_the_harness_as_agent_and_exits_with_its_status() {
    let scratch = scratch("headless");
    scratch.build(
        "fake",
        &fake(&format!(
            "ENV GREETING \"hello, $GREETED\"\nENV SET ${{GREETED:-default}}\n\
             ENV UNSET ${{NO_SUCH:-default}}\nENV EMPTIED ${{EMPTY:-default}}\n\
             PROMPT {BUILT_PROMPT}\n"
        )),
    );

    // The fake harness is Claude Code 0.0.0, older than `auto`, so the
    // default mode starts it in Claude Code's manual mode.
    let first = scratch.run(&["fake", "-p", PROMPT]);
    assert_eq!(
        array(&first, &["arguments"]),
        ["-p", "--permission-mode", "default", "--", PROMPT],
        "{first}"
    );
    assert_eq!(string(&first, &["user"]), "agent", "{first}");
    assert_eq!(string(&first, &["directory"]), "/home/agent", "{first}");
    for (name, value) in [
        ("HOME", "/home/agent"),
        ("USER", "agent"),
        ("LOGNAME", "agent"),
        ("PATH", "/usr/local/bin:/usr/bin:/bin"),
        ("BROWSER", "/usr/local/bin/xdg-open"),
        ("FAKE_HARNESS_WRITE", "ran"),
        ("GREETING", "hello, the host"),
        ("SET", "the host"),
        ("UNSET", "default"),
        ("EMPTIED", "default"),
    ] {
        assert_eq!(seen(&first, name), value, "{first}");
    }
    for name in [
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "DISPLAY",
        "CLAUDE_CONFIG_DIR",
    ] {
        assert!(!has_env(&first, name), "unexpected {name}: {first}");
    }
    // Every run has a network, whose only resolver is `ap`.
    assert_eq!(
        array(&first, &["network", "interfaces"]),
        ["eth0", "lo"],
        "{first}"
    );
    assert_eq!(
        array(&first, &["network", "resolvers"]),
        ["10.0.2.2", "fd61:7000::2"],
        "{first}"
    );

    // Without `-p`, the prompt is the one the agent was built with, each
    // time and with its Agentfile gone, and the file the run before wrote is
    // gone with its overlay.
    fs::remove_dir_all(scratch.root.join("fake")).unwrap();
    for _ in 0..2 {
        let again = scratch.run(&["fake"]);
        assert_eq!(
            array(&again, &["arguments"]),
            ["-p", "--permission-mode", "default", "--", BUILT_PROMPT],
            "{again}"
        );
        assert!(
            !array(&again, &["files"]).iter().any(|file| file == "ran"),
            "a file the run before wrote outlasted it: {again}"
        );
    }
}

// spec(MODE across harnesses): Except under OpenCode, the adapter sets the mode on the harness's command line, with flags, Codex's `-c` overrides, or a settings file it writes, or with `session/set_mode` in an Antigravity session, every time it starts the harness, including on `--resume`, so a project's settings or an earlier session can't pick a different one.
// spec(MODEL): `<model>` is passed to the harness unchanged, so it accepts whatever names or aliases the harness accepts.
// spec(AGENT): It prepares the harness's first-run state, so a new VM doesn't repeat the harness's setup.
// spec(Run under Claude Code): The adapter also sets `CLAUDE_CODE_SANDBOXED`, so an interactive run whose working directory goes through a symlink doesn't ask whether to trust it.
// spec(Guest environment under Claude Code): | `CLAUDE_CODE_EFFORT_LEVEL` | A run of `claude` 2.0.46 to 2.1.37 with `EFFORT` |
// spec(AGENT): `AGENT` sets the harness, the coding agent that runs inside the VM, and its version.
// spec(Run): **Headless or interactive.** A run is headless when it has a non-empty prompt, either `PROMPT` or `-p`/`--prompt` on the command line.
// spec(MODEL): `MODEL` sets the model the harness uses.
// spec(EFFORT): `EFFORT` sets how much the model reasons before it answers.
// spec(Guest environment under Claude Code): | `~/.claude.json` | Claude Code's first-launch state, generated by the adapter |
#[test]
fn claude_code_starts_with_its_adapters_configuration() {
    let scratch = scratch("adapter");
    scratch.build(
        "configured",
        &format!(
            "AGENT claude:2.1.323\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_STATUS {STATUS}\nSYSTEM Be careful.\nMODEL claude-opus-5-5\nEFFORT xhigh\nMODE full\n"
        ),
    );
    let report = scratch.run(&["configured", "-p", PROMPT]);
    assert_eq!(
        array(&report, &["arguments"]),
        [
            "-p",
            "--model",
            "claude-opus-5-5",
            "--effort",
            "xhigh",
            "--permission-mode",
            "bypassPermissions",
            "--",
            PROMPT,
        ],
        "{report}"
    );
    assert_eq!(seen(&report, "CLAUDE_CODE_SANDBOXED"), "1", "{report}");
    assert!(
        !has_env(&report, "CLAUDE_CODE_EFFORT_LEVEL"),
        "unexpected CLAUDE_CODE_EFFORT_LEVEL on 2.1.323: {report}"
    );
    let files = array(&report, &["files"]);
    for file in [".claude.json", ".claude/CLAUDE.md", ".claude/settings.json"] {
        assert!(
            files.iter().any(|found| found == file),
            "the harness can't see {file}: {report}"
        );
    }

    // A version older than `--effort` gets the effort from its variable.
    scratch.build(
        "older",
        &format!(
            "AGENT claude:2.1.37\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_STATUS {STATUS}\nEFFORT max\n"
        ),
    );
    let report = scratch.run(&["older", "-p", PROMPT]);
    assert_eq!(
        array(&report, &["arguments"]),
        ["-p", "--permission-mode", "default", "--", PROMPT,],
        "{report}"
    );
    assert_eq!(seen(&report, "CLAUDE_CODE_SANDBOXED"), "1", "{report}");
    assert_eq!(seen(&report, "CLAUDE_CODE_EFFORT_LEVEL"), "max", "{report}");
}

// spec(Guest environment under Codex): | `CODEX_HOME` | Every run of `codex` |
#[test]
fn codex_starts_with_the_codex_home_its_adapter_sets() {
    let scratch = scratch("codex-home");
    scratch.build("codex", &fake_codex(""));
    let report = scratch.run(&["codex", "-p", PROMPT]);
    assert_eq!(
        seen(&report, "CODEX_HOME"),
        "/home/agent/.codex",
        "{report}"
    );
    assert!(
        !has_env(&report, "CODEX_SQLITE_HOME"),
        "unexpected CODEX_SQLITE_HOME without PERSIST sessions: {report}"
    );
}

// spec(ENV): An `ENV` or a `SECRET` line can set `PATH` or `BROWSER`, in place of `ap`'s value.
#[test]
fn env_and_a_secret_replace_the_path_and_the_browser_that_ap_sets() {
    let scratch = scratch("own-path");
    let path = "/opt/bin:/usr/local/bin:/usr/bin:/bin";
    scratch.build(
        "own",
        &fake(&format!("ENV PATH {path}\nSECRET BROWSER visible\n")),
    );
    let mut command = scratch.command(&["run", "own", "-p", PROMPT]);
    let output = command.env("BROWSER", "/opt/browser").output().unwrap();
    assert_eq!(output.status.code(), Some(STATUS), "{output:?}");
    let report = String::from_utf8(output.stdout).unwrap();
    assert_eq!(seen(&report, "PATH"), path, "{report}");
    assert_eq!(seen(&report, "BROWSER"), "/opt/browser", "{report}");
}

// The adapter's directories in the home are in a layer, which root owns. The
// harness keeps its own state beside its configuration, so it needs to write
// there.
#[test]
fn the_agent_can_write_in_the_directories_its_adapter_makes() {
    let scratch = scratch("adapter-directories");
    scratch.build(
        "writes",
        &format!(
            "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_WRITE /home/agent/.claude/written\nENV FAKE_HARNESS_STATUS {STATUS}\n"
        ),
    );
    let report = scratch.run(&["writes", "-p", PROMPT]);
    assert!(
        array(&report, &["files"])
            .iter()
            .any(|file| file == ".claude/settings.json"),
        "{report}"
    );
}

// spec(SHARE): A directory that `ap` makes in the agent's home to hold a share or persisted state belongs to the agent, so the agent can write beside it.
#[test]
fn the_agent_can_write_beside_a_share_and_persisted_state_in_its_home() {
    let scratch = scratch("beside-mounts");
    fs::create_dir_all(scratch.root.join("writes/notes")).unwrap();
    // OpenCode's state is two directories below the home, and so is the share.
    scratch.build(
        "writes",
        &fake_opencode("AUTH login\nSHARE ./notes ~/work/deep/notes\nWORKDIR ~\n"),
    );
    let beside = [
        ".local/state/written",
        ".local/share/written",
        "work/written",
        "work/deep/written",
    ];
    let prompt = beside.map(|path| format!("put {path} text")).join("\n");
    let report = scratch.run(&["writes", "-p", &prompt]);
    assert_eq!(string(&report, &["directory"]), "/home/agent");
}

/// Puts `./src` beside the Agentfile of agent `name`: a directory and a file
/// that only their owner can read, as a checkout often has.
fn private_source(scratch: &Scratch, name: &str) {
    let src = scratch.root.join(name).join("src");
    fs::create_dir_all(src.join("deep")).unwrap();
    fs::write(src.join("private.txt"), "private").unwrap();
    fs::write(src.join("deep/added.txt"), "added").unwrap();
    for (path, mode) in [
        ("", 0o700),
        ("deep", 0o700),
        ("private.txt", 0o600),
        ("deep/added.txt", 0o644),
    ] {
        fs::set_permissions(src.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
}

// spec(Run): Everything the image puts in `/home/agent` belongs to `agent`.
// spec(ADD): In the guest, what `ADD` copies belongs to the user `agent`, with its read, write, and execute bits from the host.
// spec(Run): **Ephemeral.** Every run starts from the image with an empty writable overlay, and the overlay is discarded when the run ends.
// spec(Paths): When `ADD` or `SHARE` has no destination, the guest path follows one **mirror rule**.
#[test]
fn the_harness_changes_what_add_and_its_adapter_put_in_the_home() {
    let scratch = scratch("owned");
    let add = "ADD ./src\nWORKDIR ~/src\n";
    private_source(&scratch, "edits");
    scratch.build(
        "edits",
        &format!(
            "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_STATUS {STATUS}\n{add}\
             ENV FAKE_HARNESS_WRITE deep/new.txt:private.txt:/home/agent/.claude/settings.json\n"
        ),
    );
    // The run exits with the harness's status only if every write worked. The
    // next run finds what `ADD` copied, and none of the writes.
    for _ in 0..2 {
        let report = scratch.run(&["edits", "-p", PROMPT]);
        assert_eq!(
            string(&report, &["directory"]),
            "/home/agent/src",
            "{report}"
        );
        assert_eq!(
            array(&report, &["files"]),
            ["deep/added.txt", "private.txt"],
            "{report}"
        );
    }
    assert_eq!(
        fs::read_to_string(scratch.root.join("edits/src/private.txt")).unwrap(),
        "private"
    );

    private_source(&scratch, "owners");
    scratch.build(
        "owners",
        &fake(&format!(
            "{add}ENV FAKE_HARNESS_SLEEP 300\nPROMPT {BUILT_PROMPT}\n"
        )),
    );
    let (_run, name) = start_headless(&scratch, "owners");
    let paths = [
        "/home/agent/src",
        "/home/agent/src/deep/added.txt",
        "/home/agent/src/private.txt",
        "/home/agent/.claude/settings.json",
        "/home/agent/.claude.json",
        "/etc/ap/prompt",
        "/usr/local/bin/claude",
        "/usr/bin/env",
    ];
    let mut args = vec!["stat", "-c", "%U:%G %a %n"];
    args.extend(paths);
    printed(
        &scratch.exec(&name, &args, b""),
        "agent:agent 700 /home/agent/src\n\
         agent:agent 644 /home/agent/src/deep/added.txt\n\
         agent:agent 600 /home/agent/src/private.txt\n\
         agent:agent 644 /home/agent/.claude/settings.json\n\
         agent:agent 644 /home/agent/.claude.json\n\
         root:root 644 /etc/ap/prompt\n\
         root:root 755 /usr/local/bin/claude\n\
         root:root 755 /usr/bin/env\n",
    );
}

// spec(Run): **Headless or interactive.** A run is headless when it has a non-empty prompt, either `PROMPT` or `-p`/`--prompt` on the command line.
// spec(WORKDIR): A path that isn't a directory when the run starts fails the run, and the error names it.
// spec(WORKDIR): `ap` doesn't create it.
#[test]
fn the_harness_starts_in_the_workdir_which_must_be_a_directory() {
    let scratch = scratch("workdir");
    scratch.build("tmp", &fake("WORKDIR /tmp\n"));
    // A prompt that looks like a flag is still the prompt.
    let report = scratch.run(&["tmp", "--prompt", "--help"]);
    assert_eq!(string(&report, &["directory"]), "/tmp", "{report}");
    assert_eq!(
        array(&report, &["arguments"]),
        ["-p", "--permission-mode", "default", "--", "--help"],
        "{report}"
    );

    // Nothing is there, in the home or in a share the agent can write, or a
    // file is.
    let work = scratch.root.join("nowhere/work");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("file"), "").unwrap();
    for path in ["nowhere", "work/missing", "work/file"] {
        let lines = format!("SHARE ./work rw\nWORKDIR ~/{path}\n");
        scratch.build("nowhere", &fake(&lines));
        let output = scratch.ap(&["run", "nowhere", "-p", PROMPT]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let says = format!("the working directory /home/agent/{path} isn't a directory");
        assert!(stderr.contains(&says), "{stderr}");
    }
    assert_eq!(names_in(&work), ["file"]);
}

/// An MCP server that prints the variable `GREETING` from its environment.
const GREETING_SERVER: &str = "#!/bin/sh\necho \"the server has $GREETING\"\n";

// spec(ENV): Every `ENV` value is visible to the agent and to every process in the VM.
#[test]
fn every_process_in_the_vm_can_read_an_env_value() {
    let scratch = scratch("env-visible");
    let source = scratch.root.join("greeted/mcp");
    fs::create_dir_all(&source).unwrap();
    let servers = r#"{"mcpServers":{"greeting":{"command":"./server.sh"}}}"#;
    fs::write(source.join(".mcp.json"), servers).unwrap();
    fs::write(source.join("server.sh"), GREETING_SERVER).unwrap();
    fs::set_permissions(source.join("server.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let value = "hello-from-env-4c1f";
    scratch.build(
        "greeted",
        &fake(&format!(
            "MCP ./mcp\nENV GREETING {value}\nENV FAKE_HARNESS_SLEEP 300\n"
        )),
    );

    // The harness has it, and so does what the harness starts.
    let mut command = run_command(&scratch, "greeted", "mcp greeting", &[]);
    let mut run = Run::start(&scratch, &mut command);
    assert_eq!(seen(&run.report, "GREETING"), value, "{}", run.report);
    let mut said = String::new();
    run.stdout.read_line(&mut said).unwrap();
    assert_eq!(said, format!("the server has {value}\n"));

    // So does a command beside it, and one with no environment of its own
    // reads it from theirs.
    printed(
        &scratch.exec(&run.name, &["printenv", "GREETING"], b""),
        &format!("{value}\n"),
    );
    let read = "cat /proc/[0-9]*/environ 2>/dev/null | tr '\\0' '\\n' | grep ^GREETING= | sort -u";
    let path = "PATH=/usr/bin:/bin";
    printed(
        &scratch.exec(&run.name, &["env", "-i", path, "sh", "-c", read], b""),
        &format!("GREETING={value}\n"),
    );
}

#[test]
fn what_the_network_process_says_shows_before_ap_run_s_own_message() {
    let scratch = scratch("unconfined");
    scratch.build("closed", &fake(""));
    let mut command = run_command(&scratch, "closed", PROMPT, &[]);
    // The network process can't confine itself without `seccomp`.
    let refuse = || refuse_call(libc::SYS_seccomp, libc::EPERM);
    // SAFETY: `refuse_call` only makes system calls.
    unsafe { command.pre_exec(refuse) };
    let output = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(FAILED), "{stderr}");
    let said = "ap: the network process stopped: ";
    let own = "ap: can't start the network process: ";
    let at = |text| stderr.find(text).unwrap_or_else(|| panic!("{stderr}"));
    assert!(at(said) < at(own), "{stderr}");
}

/// How long an interactive run may take to show what a check waits for.
const SHOWN_WITHIN: Duration = Duration::from_secs(60);

/// `ap run`, or `ap attach`, in a terminal of its own, which this test uses
/// as you would.
struct Interactive {
    run: Started,
    controller: File,
    /// Everything the terminal has shown.
    shown: Arc<Mutex<Vec<u8>>>,
    /// What reads the terminal, until [`Interactive::stop_reading`]. Closing
    /// the pipe stops it, and it lets go of its side of the terminal.
    reader: Option<(PipeWriter, thread::JoinHandle<()>)>,
    /// The other side, kept open so the terminal outlasts `ap run`.
    terminal: File,
}

impl Interactive {
    fn start(scratch: &Scratch, args: &[&str], size: Size) -> Interactive {
        Interactive::start_with(scratch, args, size, &[])
    }

    /// Starts `ap run` as [`Interactive::start`] does, with the variables
    /// in `env` too.
    fn start_with(
        scratch: &Scratch,
        args: &[&str],
        size: Size,
        env: &[(&str, &OsStr)],
    ) -> Interactive {
        Interactive::spawn(scratch, &[&["run"], args].concat(), size, env)
    }

    /// Starts `ap attach` to the run `name`, in a terminal of its own, and
    /// waits until it has attached, which it shows by putting the terminal
    /// in raw mode.
    fn attach(scratch: &Scratch, name: &str, size: Size) -> Interactive {
        let attached = Interactive::spawn(scratch, &["attach", name], size, &[]);
        let deadline = Instant::now() + SHOWN_WITHIN;
        while !attached.raw() {
            assert!(Instant::now() < deadline, "{:?}", attached.screen());
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(10));
        }
        attached
    }

    /// Starts `ap` with `args` as [`Interactive::start_with`] starts `ap
    /// run`.
    fn spawn(scratch: &Scratch, args: &[&str], size: Size, env: &[(&str, &OsStr)]) -> Interactive {
        let (controller, terminal) = open_terminal(size).unwrap();
        let mut command = Command::new(guest_binary::ap());
        command
            .args(args)
            .env_clear()
            .env("HOME", &scratch.home)
            .env("XDG_RUNTIME_DIR", &scratch.runtime)
            .envs(env.iter().copied())
            .stdin(terminal.try_clone().unwrap())
            .stdout(terminal.try_clone().unwrap())
            .stderr(terminal.try_clone().unwrap());
        // SAFETY: `take_terminal` only makes system calls.
        unsafe { command.pre_exec(take_terminal) };
        let run = Started(command.spawn().unwrap());
        // The terminal must end with `ap run`'s last use of it.
        drop(command);
        let shown = Arc::new(Mutex::new(Vec::new()));
        let mut side = controller.try_clone().unwrap();
        let screen = Arc::clone(&shown);
        let (stopped, stop_reading) = io::pipe().unwrap();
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
            controller,
            shown,
            reader: Some((stop_reading, reader)),
            terminal,
        }
    }

    /// Closes the terminal, as closing its window would.
    fn close(mut self) -> Started {
        self.stop_reading();
        drop(self.controller);
        self.run
    }

    /// Stops reading the terminal, which then takes only the output that
    /// fits in it, as one whose window hangs does.
    fn stop_reading(&mut self) {
        if let Some((stop, reader)) = self.reader.take() {
            drop(stop);
            reader.join().unwrap();
        }
    }

    /// Whether `ap` is blocked in a write to the terminal. Once nothing reads
    /// the terminal, it stays so, because only a read wakes it.
    fn write_blocked(&self) -> bool {
        blocked_in_write(self.run.0.id(), libc::STDOUT_FILENO)
    }

    /// Waits until `ap` is blocked in a write to the terminal, which nothing
    /// reads, and calls `more` until then, to have more written.
    #[track_caller]
    fn wait_blocked(&self, more: impl Fn()) {
        let deadline = Instant::now() + SHOWN_WITHIN;
        while !self.write_blocked() {
            assert!(Instant::now() < deadline, "the terminal never filled up");
            more();
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Sends `ap` this signal while it is blocked in a write to the
    /// terminal, and fails unless it ends by the signal, and puts the
    /// terminal's modes back.
    #[track_caller]
    fn ends_blocked(mut self, sent: &str, number: c_int) {
        assert!(self.raw() && self.write_blocked());
        signal(sent, self.run.0.id());
        let status = self.exit_status();
        assert_eq!(status.signal(), Some(number), "{status:?}");
        assert!(!self.raw());
    }

    /// Waits for `ap run` to exit, for as long as it may take to show
    /// something.
    fn exit_status(&mut self) -> ExitStatus {
        wait_within(&mut self.run, SHOWN_WITHIN)
    }

    fn screen(&self) -> String {
        String::from_utf8_lossy(&self.shown.lock().unwrap()).into_owned()
    }

    /// Whether the terminal is in raw mode, as `ap` puts it while every key
    /// goes to the run.
    fn raw(&self) -> bool {
        let mut modes = std::mem::MaybeUninit::uninit();
        // SAFETY: `tcgetattr` fills the whole struct when it returns 0.
        let modes = unsafe {
            assert_eq!(
                libc::tcgetattr(self.terminal.as_raw_fd(), modes.as_mut_ptr()),
                0,
                "{}",
                io::Error::last_os_error()
            );
            modes.assume_init()
        };
        modes.c_lflag & libc::ICANON == 0
    }

    /// Waits until the terminal has shown `text`, and returns all it showed.
    fn wait_for(&self, text: &str) -> String {
        self.wait_until(text, |screen| screen.contains(text))
    }

    /// Waits until the terminal has shown the harness's whole report, a
    /// line that starts with `{"arguments":`, and returns all it showed.
    fn wait_for_report(&self) -> String {
        self.wait_until("the report", shown)
    }

    /// Waits until what the terminal has shown is `done`, and returns it.
    fn wait_until(&self, what: &str, done: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + SHOWN_WITHIN;
        loop {
            let screen = self.screen();
            if done(&screen) {
                return screen;
            }
            assert!(
                Instant::now() < deadline,
                "the terminal never showed {what:?}: {screen:?}"
            );
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn type_line(&self, line: &str) {
        (&self.controller)
            .write_all(format!("{line}\r").as_bytes())
            .unwrap();
    }
}

/// Whether a thread of the process `pid` sleeps in a `write` to what its
/// descriptor `to` is open on, through any descriptor.
fn blocked_in_write(pid: u32, to: c_int) -> bool {
    let target = |fd: c_int| fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok();
    let Some(open) = target(to) else {
        return false;
    };
    threads(pid).iter().any(|task| {
        // It names the call only of a thread that sleeps in one.
        let call = proc_text(&format!("{task}/syscall"));
        let fd = call
            .strip_prefix(&format!("{} 0x", libc::SYS_write))
            .and_then(|rest| c_int::from_str_radix(rest.split(' ').next()?, 16).ok());
        fd.and_then(target).as_ref() == Some(&open)
    })
}

/// The status of `run`, once it exits within `limit`.
#[track_caller]
fn wait_within(run: &mut Started, limit: Duration) -> ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = run.0.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "it didn't exit within {limit:?}");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

fn size(rows: u16, columns: u16) -> Size {
    Size { rows, columns }
}

/// A terminal of `size` that has drawn all of `shown`.
fn terminal(shown: &str, size: Size) -> vt100::Parser {
    let rows = NonZeroU16::new(size.rows).unwrap();
    let columns = NonZeroU16::new(size.columns).unwrap();
    let mut terminal = vt100::Parser::new(rows, columns, 0);
    terminal.process(shown.as_bytes());
    terminal
}

/// The screen a terminal of `size` shows once it has drawn all of `shown`:
/// the text and how each cell is drawn, and the cursor, as the escape
/// sequences that draw it again.
fn drawn(shown: &str, size: Size) -> String {
    terminal(shown, size).screen().contents_formatted()
}

// spec(Run): A run without a prompt opens the harness's interactive interface in your terminal.
// spec(Run): **Terminal output.** Bytes from the guest are filtered before they reach your terminal.
// spec(Run): Escape sequences that write or read your clipboard (OSC 52), or that make your terminal reply with text the guest chose, such as a window title report, are removed.
#[test]
fn a_run_without_a_prompt_opens_the_harness_in_a_terminal_that_follows_yours() {
    let scratch = scratch("interactive");
    scratch.build("open", &fake(""));
    let mut run = Interactive::start(&scratch, &["open"], size(30, 100));

    let screen = run.wait_for_report();
    assert_eq!(string(&screen, &["user"]), "agent", "{screen:?}");
    assert_eq!(string(&screen, &["terminal"]), "30x100", "{screen:?}");
    // Interactive, with nothing to submit.
    assert_eq!(
        array(&screen, &["arguments"]),
        ["--permission-mode", "default", "--"],
        "{screen:?}"
    );

    // A resize of your terminal reaches the harness's. It travels apart
    // from the keys, so the question is asked until the answer changes.
    resize(run.controller.as_fd(), size(40, 120)).unwrap();
    let deadline = Instant::now() + SHOWN_WITHIN;
    while !run.screen().contains("size 40x120") {
        assert!(Instant::now() < deadline, "{:?}", run.screen());
        run.type_line("size");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(100));
    }

    // The harness repeats this line unescaped, and the clipboard write in
    // it never reaches the terminal.
    run.type_line("\x1b]52;c;aGk=\x07clipped");
    let screen = run.wait_for("typed clipped");
    assert!(!screen.contains("\x1b]52"), "{screen:?}");

    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
}

// spec(Run): **Terminal output.** Bytes from the guest are filtered before they reach your terminal.
#[test]
fn no_process_of_an_interactive_run_but_ap_run_holds_your_terminal() {
    let scratch = scratch("unheld");
    for share in ["out", "src"] {
        fs::create_dir_all(scratch.root.join("unheld").join(share)).unwrap();
    }
    scratch.build("unheld", &fake("SHARE ./out /out rw\nSHARE ./src /src\n"));
    let mut run = Interactive::start(&scratch, &["unheld"], size(24, 80));
    run.wait_for_report();
    let terminal = format!("/proc/self/fd/{}", run.terminal.as_raw_fd());
    let terminal = fs::read_link(terminal).unwrap();
    // Each process that reads what the guest sends could write what it
    // chose to a descriptor it holds.
    let started = descendants(run.run.0.id());
    let programs: Vec<String> = (started.iter())
        .map(|pid| command_line(*pid))
        .filter_map(|line| Some(line.split(' ').next()?.to_owned()))
        .collect();
    for (program, count) in [
        ("ap-run-process", 1),
        ("ap-network", 1),
        ("ap-share-server", 2),
    ] {
        let found = programs.iter().filter(|name| *name == program).count();
        assert_eq!(found, count, "{program} in {programs:?}");
    }
    let mut holders = Vec::new();
    for pid in &started {
        let held = fs::read_dir(format!("/proc/{pid}/fd")).unwrap();
        let mut held: Vec<(String, PathBuf)> = (held.flatten())
            .filter_map(|fd| {
                Some((
                    fd.file_name().into_string().ok()?,
                    fs::read_link(fd.path()).ok()?,
                ))
            })
            .collect();
        held.sort();
        // Standard error is held, and readable, so the rest are too.
        assert!(held.iter().any(|(fd, _)| fd == "2"), "{held:?}");
        let holds = held.iter().filter(|(_, target)| *target == terminal);
        holders.extend(holds.map(|(fd, _)| format!("{} holds {fd}", command_line(*pid))));
    }
    assert_eq!(holders, Vec::<String>::new());

    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
}

#[test]
fn a_signal_that_ends_an_interactive_run_puts_the_terminal_back() {
    let scratch = scratch("terminated");
    scratch.build("open", &fake(""));
    let mut run = Interactive::start(&scratch, &["open"], size(24, 80));
    run.wait_for_report();
    signal("-TERM", run.run.0.id());
    let status = run.exit_status();
    assert_eq!(status.signal(), Some(15), "{status:?}");
    // Raw mode echoes nothing. Put back, the terminal echoes what is typed.
    run.type_line("echoed");
    run.wait_for("echoed");
}

// spec(Run): **Signals.** `SIGTERM`, `SIGINT`, `SIGQUIT`, or `SIGHUP` ends an interactive `ap run`, or an `ap attach` or `ap exec` that has put your terminal in raw mode, even while the terminal takes no output, and the terminal's modes are put back.
// spec(ap attach): If a signal ends `ap attach` and its terminal takes no output for a second, what the harness turned on there stays on.
#[test]
fn a_signal_ends_ap_while_its_terminal_takes_no_output() {
    let scratch = scratch("unread");
    scratch.build("open", &fake(""));
    let screen = size(24, 80);
    let mut run = Interactive::start(&scratch, &["open"], screen);
    run.wait_for_report();
    let name = only_run(&scratch);

    // The harness repeats each line, and so writes more than a terminal
    // holds, after it has turned bracketed paste on.
    let long = "x".repeat(1000);
    let mut attached = Interactive::attach(&scratch, &name, screen);
    run.type_line("\x1b[?2004h");
    attached.wait_for("typed \x1b[?2004h");
    attached.stop_reading();
    attached.wait_blocked(|| run.type_line(&long));
    let mut left = attached.controller.try_clone().unwrap();
    let signaled = Instant::now();
    attached.ends_blocked("-TERM", libc::SIGTERM);
    assert!(signaled.elapsed() >= Duration::from_secs(1));
    // The other side has closed, so this ends with what the terminal held.
    let mut held = Vec::new();
    let _ = left.read_to_end(&mut held);
    let held = String::from_utf8_lossy(&held);
    assert!(held.contains("typed "), "{held:?}");
    assert!(!held.contains("2004l"), "{held:?}");

    for (sent, number) in [("-INT", libc::SIGINT), ("-QUIT", libc::SIGQUIT)] {
        let mut exec = Interactive::spawn(&scratch, &["exec", &name, "yes"], screen, &[]);
        exec.wait_for("y\r\ny\r\n");
        exec.stop_reading();
        exec.wait_blocked(|| ());
        exec.ends_blocked(sent, number);
    }

    // None of them ended the run.
    assert_eq!(only_run(&scratch), name);
    run.stop_reading();
    run.wait_blocked(|| run.type_line(&long));
    run.ends_blocked("-HUP", libc::SIGHUP);
}

/// The name of the one active run, as `ap ps` lists it.
fn only_run(scratch: &Scratch) -> String {
    only_run_since(scratch, &[])
}

/// The name of the one active run that `earlier`, the rows of an earlier
/// `ap ps`, doesn't list.
fn only_run_since(scratch: &Scratch, earlier: &[String]) -> String {
    let name = |row: &str| row.split_whitespace().next().unwrap().to_owned();
    let earlier: Vec<String> = earlier.iter().map(|row| name(row)).collect();
    let mut rows = scratch.ps();
    rows.retain(|row| !earlier.contains(&name(row)));
    assert_eq!(rows.len(), 1, "{rows:?}, after {earlier:?}");
    name(&rows[0])
}

// spec(ap attach): `ap attach <run>` connects your terminal to an active run.
// spec(ap attach): For an interactive run, both terminals show the same screen, and keys from either reach the harness.
// spec(ap attach): Ending `ap attach`, for example by closing its terminal, leaves the run running.
// spec(ap attach): When the run ends, `ap attach` exits with the run's exit status.
// spec(ap attach): The harness's terminal keeps the size of `ap run`'s terminal, whatever the size of yours.
// spec(ap attach): For an interactive run, `Ctrl-]` typed in `ap attach`'s terminal ends `ap attach` with status 0, and the run goes on.
// spec(ap attach): Typed in `ap run`'s terminal, `Ctrl-]` reaches the harness, as any other key does.
#[test]
fn ap_attach_shares_an_interactive_run_with_a_second_terminal() {
    let scratch = scratch("attach");
    scratch.build("open", &fake(""));
    let mut run = Interactive::start(&scratch, &["open"], size(24, 80));
    run.wait_for_report();
    let name = only_run(&scratch);

    // Keys from either terminal reach the harness, and both show what it
    // draws.
    // The harness's terminal keeps `ap run`'s size.
    let attached = Interactive::attach(&scratch, &name, size(30, 100));
    attached.type_line("size");
    run.wait_for("size 24x80");
    attached.wait_for("size 24x80");
    attached.type_line("from attach");
    run.wait_for("typed from attach");
    attached.wait_for("typed from attach");
    run.type_line("from run");
    run.wait_for("typed from run");
    attached.wait_for("typed from run");

    // Closing its terminal ends `ap attach`, and the run goes on.
    let mut closed = attached.close();
    wait_within(&mut closed, SHOWN_WITHIN);
    run.type_line("still here");
    run.wait_for("typed still here");
    assert_eq!(only_run(&scratch), name);

    // `Ctrl-]` leaves `ap attach`, which puts its terminal back, and the run
    // goes on. In `ap run`'s terminal, the harness gets it.
    let mut left = Interactive::attach(&scratch, &name, size(24, 80));
    left.controller.write_all(b"\x1d").unwrap();
    assert_eq!(left.exit_status().code(), Some(0));
    assert!(!left.raw(), "{:?}", left.screen());
    run.type_line("\x1dpassed");
    run.wait_for("typed \x1dpassed");
    assert_eq!(only_run(&scratch), name);

    // It still does once the harness has turned on the kitty keyboard
    // protocol, in which the terminal sends it as a sequence.
    run.type_line("\x1b[>1u");
    run.wait_for("typed \x1b[>1u");
    let mut left = Interactive::attach(&scratch, &name, size(24, 80));
    left.wait_for("\x1b[>1u");
    left.controller.write_all(b"\x1b[93;5u").unwrap();
    assert_eq!(left.exit_status().code(), Some(0));
    assert_eq!(only_run(&scratch), name);

    // The run's end ends `ap attach`, with the run's status.
    let mut last = Interactive::attach(&scratch, &name, size(24, 80));
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
    assert_eq!(last.exit_status().code(), Some(STATUS));
}

// spec(ap attach): When `ap attach` attaches to an interactive run, its terminal shows the harness's whole screen at once, as `ap run`'s terminal shows it.
#[test]
fn ap_attach_shows_an_interactive_run_s_whole_screen_at_once() {
    let scratch = scratch("attach-screen");
    scratch.build("open", &fake(""));
    let screen = size(24, 80);
    let mut run = Interactive::start(&scratch, &["open"], screen);
    run.wait_for_report();
    let name = only_run(&scratch);
    // The harness repeats this line unescaped, as a full-screen interface
    // draws: it clears the screen, draws in places, in color and in reverse
    // video, and moves the cursor.
    run.type_line(
        "\x1b[2J\x1b[3;5Hdrawn \x1b[31mred\x1b[0m\x1b[24;70H\x1b[7mlast row\x1b[0m\x1b[12;40H",
    );
    run.wait_for("\x1b[12;40H");

    // The harness draws nothing more, so whatever `ap attach`'s terminal
    // shows came with the attach.
    let mut attached = Interactive::attach(&scratch, &name, screen);
    attached.wait_until("the run's screen", |shown| {
        drawn(shown, screen) == drawn(&run.screen(), screen)
    });

    // A full-screen interface draws on the alternate screen, and an attach
    // that comes then shows it, and the normal screen once the harness
    // leaves it.
    run.type_line("\x1b[?1049h\x1b[5;5Hon the alternate screen");
    run.wait_for("\x1b[5;5Hon the alternate screen");
    let mut later = Interactive::attach(&scratch, &name, screen);
    later.wait_until("the alternate screen", |shown| {
        drawn(shown, screen) == drawn(&run.screen(), screen)
    });
    run.type_line("\x1b[?1049l");
    run.wait_for("\x1b[?1049l");
    for attach in [&attached, &later] {
        attach.wait_until("the normal screen", |shown| {
            drawn(shown, screen) == drawn(&run.screen(), screen)
        });
    }

    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
    assert_eq!(attached.exit_status().code(), Some(STATUS));
    assert_eq!(later.exit_status().code(), Some(STATUS));
}

/// What a terminal of `size` is like once it has read all of `shown`, as
/// `avt` says: both of its screens, its cursors, and its modes.
fn terminal_after(shown: &str, size: Size) -> String {
    let mut terminal = avt::Terminal::new(size.columns.into(), size.rows.into()).unwrap();
    terminal.feed(shown);
    terminal.dump()
}

// spec(ap attach): Its terminal also takes the scroll region, origin mode, G0 and G1 character sets, and saved cursor that the harness has set, so that later output draws there as it does in `ap run`'s terminal.
#[test]
fn ap_attach_draws_later_output_in_the_harness_s_scroll_region() {
    let scratch = scratch("attach-region");
    scratch.build("open", &fake(""));
    let screen = size(24, 80);
    let mut run = Interactive::start(&scratch, &["open"], screen);
    run.wait_for_report();
    let name = only_run(&scratch);
    // Mode 1047 is one that the model of the harness's screen ignores.
    run.type_line("\x1b[?1047h\x1b[2J\x1b[24;1Hstatus\x1b[5;10r\x1b)0\x0e\x1b[10;1Hlqk");
    run.wait_for("\x1b[10;1Hlqk");

    let mut attached = Interactive::attach(&scratch, &name, screen);
    let same = |run: &Interactive, shown: &str| {
        terminal_after(shown, screen) == terminal_after(&run.screen(), screen)
    };
    attached.wait_until("the run's terminal", |shown| same(&run, shown));
    // The region scrolls, and the line below it stays. The letters are still
    // lines, until the harness leaves the set and the screen.
    for line in ["mqj", "\x0fletters", "\x1b[r\x1b[?1047l"] {
        run.type_line(line);
        let typed = format!("typed {line}");
        run.wait_for(&typed);
        attached.wait_until("what the harness drew later", |shown| {
            shown.contains(&typed) && same(&run, shown)
        });
    }

    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
    assert_eq!(attached.exit_status().code(), Some(STATUS));
}

/// What a full-screen harness turns on: the alternate screen, the application
/// cursor keys and keypad, mouse and focus reports, and bracketed paste. It
/// hides the cursor too.
const FULL_SCREEN: &str = "\x1b[?1049h\x1b[?1h\x1b=\x1b[?25l\x1b[?1000h\x1b[?1002h\x1b[?1003h\
                           \x1b[?1006h\x1b[?1004h\x1b[?2004h";

/// How a harness sets the keyboard and how later text is drawn: the kitty
/// keyboard protocol, modifyOtherKeys, a scroll region, left and right
/// margins, origin mode, both character sets, no autowrap, red reverse video,
/// and a bar as the cursor.
const KEYBOARD_AND_DRAWING: &str = "\x1b[>1u\x1b[>4;2m\x1b[5;10r\x1b[?69h\x1b[1;40s\x1b[?6h\
                                    \x1b(0\x1b)0\x0e\x1b[?7l\x1b[31;7m\x1b[5 q";

/// Whether a terminal that has shown `shown`, by an `ap attach` that has
/// ended, takes keys and draws as a new one does. `vt100` says so for the
/// text's style, the scroll region, and origin mode. It ignores the others,
/// so they must be in what `ap attach` added, which starts by ending a string.
fn types_and_draws_as_new(shown: &str) -> bool {
    let shell = "\x1b[2J\x1b[Htop\x1b[24;1Hprompt\r\nnext";
    let Some((_, added)) = shown.rsplit_once("\x1b\\") else {
        return false;
    };
    let resets = [
        "\x1b[<9999u",
        "\x1b[>4m",
        "\x1b(B",
        "\x1b)B",
        "\x0f",
        "\x1b[0 q",
    ];
    resets.iter().all(|reset| added.contains(reset))
        && drawn(&format!("{shown}{shell}"), size(24, 80)) == drawn(shell, size(24, 80))
}

/// The private modes that are on in a terminal that has shown `shown`, and
/// whether its keypad is the application's. A new terminal has only autowrap,
/// 7, and its cursor, 25.
fn modes(shown: &str) -> (BTreeSet<u16>, bool) {
    let mut on = BTreeSet::from([7, 25]);
    for sequence in shown.split("\x1b[?").skip(1) {
        let end = sequence.find(|c: char| !c.is_ascii_digit() && c != ';');
        let (modes, rest) = sequence.split_at(end.unwrap_or(sequence.len()));
        for mode in modes.split(';').filter_map(|mode| mode.parse().ok()) {
            match rest.chars().next() {
                Some('h') => drop(on.insert(mode)),
                Some('l') => drop(on.remove(&mode)),
                _ => {}
            }
        }
    }
    let mut terminal = vt100::Parser::default();
    terminal.process(shown.as_bytes());
    (on, terminal.screen().application_keypad())
}

// spec(ap attach): When `ap attach` to an interactive run ends, your terminal leaves the alternate screen, shows its cursor, and turns off mouse and focus reports, bracketed paste, and the application cursor keys and keypad.
// spec(ap attach): It also turns off the kitty keyboard protocol, modifyOtherKeys, and origin mode, turns on autowrap, and resets the text's color and style, the character sets, the scroll region, and the cursor's shape.
// spec(ap attach): It turns left and right margins off too.
// spec(ap attach): This leaves its cursor in place, except that it can move to the last row if the harness turned on origin mode.
#[test]
fn leaving_ap_attach_turns_off_what_the_harness_turned_on_in_your_terminal() {
    let scratch = scratch("attach-modes");
    scratch.build("open", &fake(""));
    let screen = size(24, 80);
    let mut run = Interactive::start(&scratch, &["open"], screen);
    run.wait_for_report();
    let name = only_run(&scratch);
    let new = modes("");

    // The harness turns them on while one terminal is attached, and before
    // the other attaches.
    let mut left = Interactive::attach(&scratch, &name, screen);
    let set = format!("{FULL_SCREEN}{KEYBOARD_AND_DRAWING}");
    run.type_line(&set);
    left.wait_for(&set);
    let mut ended = Interactive::attach(&scratch, &name, screen);
    ended.wait_until("the harness's modes", |shown| {
        let (on, keypad) = modes(shown);
        keypad && on.is_superset(&BTreeSet::from([1, 1003, 1006, 1049, 2004])) && !on.contains(&25)
    });

    left.controller.write_all(b"\x1d").unwrap();
    assert_eq!(left.exit_status().code(), Some(0));
    let put_back = |shown: &str| modes(shown) == new && types_and_draws_as_new(shown);
    left.wait_until("a new terminal's state", put_back);
    signal("-TERM", ended.run.0.id());
    let status = ended.exit_status();
    assert_eq!(status.signal(), Some(15), "{status:?}");
    ended.wait_until("a new terminal's state", put_back);
    assert!(!ended.raw(), "{:?}", ended.screen());

    // The run goes on, and its own terminal keeps them.
    assert_eq!(only_run(&scratch), name);
    assert!(modes(&run.screen()).0.contains(&1049));

    // On the normal screen there is nothing to leave, and asking to would
    // move the cursor.
    run.type_line("\x1b[?1049l");
    run.wait_for("\x1b[?1049l");
    let mut normal = Interactive::attach(&scratch, &name, screen);
    normal.wait_until("the run's screen", |shown| {
        drawn(shown, screen) == drawn(&run.screen(), screen)
    });
    // It leaves the screen of the older mode 1047 all the same, and ends a
    // title that the harness hasn't, which a terminal would add the rest to.
    // Turning origin mode off there moves the cursor, so it goes to the last
    // row, below what the harness drew.
    let unfinished = "\x1b[?1047h\x1b[5;10r\x1b[?6h\x1b]0;half a title";
    run.type_line(unfinished);
    normal.wait_for(unfinished);
    normal.controller.write_all(b"\x1d").unwrap();
    assert_eq!(normal.exit_status().code(), Some(0));
    let shown = normal.wait_until("a new terminal's state", put_back);
    let mut terminal = vt100::Parser::default();
    terminal.process(shown.as_bytes());
    assert_eq!(terminal.screen().cursor_position(), (23, 0), "{shown:?}");
    let (_, after) = shown.rsplit_once("half a title").unwrap();
    assert!(!after.contains("\x1b[?1049l"), "{shown:?}");
    assert!(after.trim_start().starts_with("\x1b\\"), "{shown:?}");

    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
}

// spec(ap attach): Only `ap run`'s terminal asks you about a URL that the guest asks to open, and keys from `ap attach` reach the harness while it does.
#[test]
fn only_ap_run_s_terminal_asks_about_a_url_and_an_attach_s_keys_reach_the_harness() {
    let scratch = scratch("attach-url");
    scratch.build("open", &fake(""));
    let (_, path) = scratch.fake_opener();
    let mut run = Interactive::start_with(&scratch, &["open"], size(24, 80), &[("PATH", &path)]);
    run.wait_for_report();
    let name = only_run(&scratch);
    let mut attached = Interactive::attach(&scratch, &name, size(24, 80));

    printed(
        &scratch.exec(&name, &["xdg-open", "https://example.com/"], b""),
        "",
    );
    let question = "ap: open in your browser? [y/N] ";
    run.wait_for(question);
    // The question holds back `ap run`'s output, not the attached
    // terminal's, and only `ap run`'s terminal shows it.
    attached.type_line("meanwhile");
    attached.wait_for("typed meanwhile");
    assert!(
        !attached.screen().contains(question),
        "{:?}",
        attached.screen()
    );
    run.controller.write_all(b"n").unwrap();
    run.wait_for("typed meanwhile");

    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
    assert_eq!(attached.exit_status().code(), Some(STATUS));
}

/// How often [`ap_attach_streams_a_headless_run_s_output_from_then_on`]
/// asks the harness for output, and how many times the harness answers.
const ASK_EVERY: Duration = Duration::from_millis(100);
const ANSWERS: u32 = (SHOWN_WITHIN.as_millis() / ASK_EVERY.as_millis()) as u32 + 10;

/// Sends a request to `port` on the host's loopback, and reads the answer,
/// if there is one. Nothing may listen in the guest yet, so a failure is
/// passed over.
fn request(port: u16) {
    let ask = || -> io::Result<()> {
        let mut connection = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
        connection.set_read_timeout(Some(SHOWN_WITHIN))?;
        connection.write_all(b"GET / HTTP/1.0\r\n\r\n")?;
        io::copy(&mut connection, &mut io::sink()).map(drop)
    };
    let _ = ask();
}

// spec(ap attach): For a headless run, it streams the output from then on, and sends no input.
#[test]
fn ap_attach_streams_a_headless_run_s_output_from_then_on() {
    let scratch = scratch("attach-headless");
    // Held until the run ends, so that nothing else takes it.
    let (held, port) = reserve(0, true).unwrap();
    scratch.build("web", &fake(&format!("PORT {port}\n")));
    // The harness answers one request for each line, and prints a line for
    // each. Nothing says when `ap attach` has attached, so the test asks
    // until it shows an answer, for longer than a check waits.
    let prompt = format!("serve {port} hi\n").repeat(ANSWERS as usize);
    let (mut run, name, _) = start_run(&scratch, run_command(&scratch, "web", &prompt, &[]));

    let mut attach = Started(
        Command::new(guest_binary::ap())
            .args(["attach", &name])
            .env_clear()
            .env("HOME", &scratch.home)
            .env("XDG_RUNTIME_DIR", &scratch.runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let shown = Arc::new(Mutex::new(Vec::new()));
    let mut stdout = attach.0.stdout.take().unwrap();
    let reading = Arc::clone(&shown);
    let reader = thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(count @ 1..) = stdout.read(&mut buffer) {
            reading.lock().unwrap().extend_from_slice(&buffer[..count]);
        }
    });
    let output = || String::from_utf8_lossy(&shown.lock().unwrap()).into_owned();
    let deadline = Instant::now() + SHOWN_WITHIN;
    while !output().contains(&format!("answered http://127.0.0.1:{port}/")) {
        assert!(Instant::now() < deadline, "{:?}", output());
        request(port);
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(ASK_EVERY);
    }
    // The report came before `ap attach` did.
    assert!(!output().contains("{\"arguments\":"), "{:?}", output());

    printed(&scratch.ap(&["stop", &name]), "");
    let status = wait_within(&mut run, SHOWN_WITHIN);
    assert_eq!(status.code(), Some(128 + 15), "{status:?}");
    assert_eq!(wait_within(&mut attach, SHOWN_WITHIN).code(), status.code());
    reader.join().unwrap();
    drop(held);
}

/// What `ap run` writes before the text of a question, on the bottom row of
/// a terminal of 24 rows. It ends a string sequence and a synchronized update
/// first.
const BOTTOM: &str = "\x1b\\\x1b[?2026l\x1b7\x1b[?6l\x1b[0;10m\x1b(B\x0f\x1b[24;1H\x1b[2K\
    \x1b[38;2;255;255;255;48;2;0;0;0m";

// spec(Run): **Sign-in.** When the guest asks to open a URL, `ap run` asks you first.
// spec(Run): The harness asks through `xdg-open`, which `ap` puts first on its `PATH` and names in `BROWSER`.
// spec(Run): On yes, `ap` starts your host's opener, `xdg-open` on Linux, with the URL as its one argument and no shell.
// spec(Run): The first key you type answers it, and reaches nothing else.
#[test]
fn ap_run_asks_you_before_it_opens_a_url_that_the_guest_asks_it_to() {
    let scratch = scratch("open-url");
    scratch.build("open", &fake(""));
    let (opened, path) = scratch.fake_opener();
    let mut run = Interactive::start_with(&scratch, &["open"], size(24, 80), &[("PATH", &path)]);
    run.wait_for_report();
    let rows = scratch.ps();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let name = rows[0].split_whitespace().next().unwrap().to_owned();

    // The harness runs `xdg-open` by its name, which waits until `ap run`
    // has the request. A URL a shell would expand stays as it is.
    let url = "https://example.com/sign-in?a=1&b=$(touch$IFS'x');c";
    printed(&scratch.exec(&name, &["xdg-open", url], b""), "");
    // On one line, which stops before the last column.
    let question = format!("ap: open in your browser? [y/N] {url}");
    let shown = &question[..79];
    let screen = run.wait_for(shown);
    let line = format!("{BOTTOM}{shown}\x1b8");
    assert!(screen.contains(&line), "{screen:?}");
    assert!(!opened.exists());
    // Your terminal's reply to a query, and its reports of the focus and the
    // mouse, answer nothing.
    for report in ["\x1b[?1;2$y", "\x1b[I", "\x1b[<0;10;5M"] {
        run.controller.write_all(report.as_bytes()).unwrap();
    }
    run.controller.write_all(b"y").unwrap();
    // The opener blocks no signal, though `ap run` blocks some of its own.
    let unblocked = "SigBlk:\t0000000000000000\n";
    assert_eq!(
        opened_once(&opened, 3, SHOWN_WITHIN),
        format!("1\n{url}\n{unblocked}")
    );

    // A URL that isn't `https://` and a host asks nothing. Through
    // `BROWSER`, a no opens nothing, and the key that said it reaches only
    // the question.
    let refused = "http://example.com/plain";
    printed(&scratch.exec(&name, &["xdg-open", refused], b""), "");
    let declined = "https://example.com/declined";
    let browser = ["sh", "-c", "exec \"$BROWSER\" \"$0\"", declined];
    printed(&scratch.exec(&name, &browser, b""), "");
    run.wait_for(declined);
    run.controller.write_all(b"n").unwrap();
    // The next request comes once the answer has cleared the line, or it
    // would be dropped.
    let cleared = format!("{BOTTOM}\x1b8");
    run.wait_until("the second answer", |screen| {
        screen.matches(&cleared).count() == 2
    });
    // So does Esc alone, though it also starts a reply.
    ask(&scratch, &mut run, &name, declined, 3, 0x1b);
    let last = "https://example.com/last";
    printed(&scratch.exec(&name, &["xdg-open", last], b""), "");
    run.wait_for(last);
    // The terminal sends this `Y` as a sequence, as a harness can ask it to,
    // and so the key's repeat and release come after the answer.
    run.controller.write_all(b"\x1b[121;2:1u").unwrap();
    assert_eq!(
        opened_once(&opened, 6, SHOWN_WITHIN),
        format!("1\n{url}\n{unblocked}1\n{last}\n{unblocked}")
    );
    let screen = run.screen();
    assert!(!screen.contains(refused), "{screen:?}");
    run.controller
        .write_all(b"\x1b[121;2:2u\x1b[121;1:3u")
        .unwrap();
    // The harness echoes the line it reads, which would start with any key
    // that reached it: the `n` above, or the repeat or release of the `Y`.
    run.type_line("after");
    let screen = run.wait_until("the line", |screen| {
        screen
            .split_once("typed ")
            .is_some_and(|(_, line)| line.contains("after"))
    });
    assert!(screen.contains("typed after"), "{screen:?}");

    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
}

/// What `start_agent` of `helper` with `prompt`, from inside the run `run`,
/// gave once the called run's first turn ended: the called run, and its
/// stop reason.
fn start_helper(scratch: &Scratch, run: &str, prompt: &str) -> (String, Option<String>) {
    let arguments = format!(r#"{{"agent":"helper","prompt":{}}}"#, json::string(prompt));
    let (text, failed) = server::call(scratch, run, "start_agent", &arguments);
    assert!(!failed, "{text}");
    let (called, stop, _) = server::turn(&text);
    (called, stop)
}

// spec(Agents calling agents): When the first run is an interactive `ap run`, a called run's questions are asked on the bottom line of its terminal, as the question to open a URL is (see [Run](#run)).
// spec(Agents calling agents): One question is open at a time, and a called run's question that arrives while one is open is denied.
#[test]
fn an_interactive_run_asks_a_called_run_s_question_on_its_bottom_line() {
    let scratch = scratch("called-question");
    scratch.build("boss", &fake("POLICY +helper\n"));
    scratch.build("helper", &fake("MODE ask\n"));
    let mut run = Interactive::start(&scratch, &["boss"], size(24, 80));
    run.wait_for_report();
    let boss = only_run(&scratch);

    thread::scope(|scope| {
        // `helper`'s harness asks before it takes a step, as `MODE ask` has
        // it ask, and the question names `helper` and its run.
        let first = scope.spawn(|| start_helper(&scratch, &boss, "ask may I?"));
        let asked = "ap: approve for agent helper, run ";
        let screen = run.wait_for(asked);
        let helpers = runs_of(&scratch, "helper");
        let [helper] = helpers.as_slice() else {
            panic!("{helpers:?}")
        };
        let line = format!("{BOTTOM}{asked}{helper}? [y/N] ask may I?\x1b8");
        assert!(screen.contains(&line), "{screen:?}");

        // While it is open, another called run's question is denied, so
        // that run's turn goes on without an answer from you.
        let (second, stop) = start_helper(&scratch, &boss, "ask again?");
        assert_ne!(&second, helper);
        assert_eq!(stop.as_deref(), Some("end_turn"));
        assert!(!first.is_finished());
        assert_eq!(run.screen().matches(asked).count(), 1);

        // Your key answers it, which clears the line, and the turn ends.
        run.controller.write_all(b"y").unwrap();
        let ended = (helper.clone(), Some("end_turn".to_owned()));
        assert_eq!(first.join().unwrap(), ended);
        run.wait_for(&format!("{BOTTOM}\x1b8"));
    });

    // The harness echoes each line it reads: the `y` above went nowhere,
    // and the line after it did.
    run.type_line("after");
    let screen = run.wait_for("typed after");
    assert!(!screen.contains("typed y"), "{screen:?}");
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
}

/// Every character that a terminal of `size` shows once it has drawn
/// `shown`, but for its last column, row after row.
fn cells(shown: &str, size: Size) -> String {
    let terminal = terminal(shown, size);
    let screen = terminal.screen();
    (0..size.rows)
        .flat_map(|row| (0..size.columns - 1).map(move |column| (row, column)))
        .map(|(row, column)| match screen.cell(row, column) {
            Some(cell) if cell.has_contents() => cell.contents().to_owned(),
            _ => " ".to_owned(),
        })
        .collect()
}

// spec(Agents calling agents): A called run's question that is longer than that line also takes the lines above it, as many as it needs, so that all of it shows.
// spec(Agents calling agents): One that needs more lines than the terminal has is denied, and `ap` warns how to approve it.
#[test]
fn an_interactive_run_shows_all_of_the_grant_that_a_called_run_asks_for() {
    let scratch = scratch("called-grant");
    scratch.build("boss", &fake("POLICY +helper\n"));
    let context = scratch.root.join("helper");
    fs::create_dir_all(context.join("data")).unwrap();
    scratch.build("helper", &fake("SHARE data /data\n"));
    // Once `helper` is built, `data` becomes a link to a directory outside
    // its build context, which you haven't approved. Its path alone is wider
    // than the terminal.
    let elsewhere = scratch.root.join(format!("elsewhere-{}", "e".repeat(80)));
    fs::create_dir(&elsewhere).unwrap();
    fs::remove_dir(context.join("data")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, context.join("data")).unwrap();
    let start = |boss: &str| {
        let arguments = r#"{"agent":"helper","prompt":"put made.txt x"}"#;
        server::call(&scratch, boss, "start_agent", arguments)
    };

    // On two lines, the question doesn't fit, so it is denied. Once the run
    // has ended, `ap` says how to approve it.
    let mut run = Interactive::start(&scratch, &["boss"], size(2, 80));
    run.wait_for_report();
    let (why, failed) = start(&only_run(&scratch));
    assert!(failed, "{why}");
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
    let screen = run.wait_for("or start the agent yourself with `ap run helper`");
    assert!(!screen.contains("[y/N]"), "{screen:?}");
    let denied = "ap: denied what agent helper asked in run ";
    let denied = format!("\n{}{denied}", drawn::LINE);
    assert!(screen.contains(&denied), "{screen:?}");

    // On 24 lines, the screen shows the whole grant, and a yes approves it.
    let mut run = Interactive::start(&scratch, &["boss"], size(24, 80));
    run.wait_for_report();
    let boss = only_run(&scratch);
    thread::scope(|scope| {
        let started = scope.spawn(|| start(&boss));
        let grant = format!("PATH {}", elsewhere.display());
        let asked = format!(r"more than you approved:\u{{a}}  {grant}\u{{a}}Approve them?");
        run.wait_until(&asked, |screen| {
            cells(screen, size(24, 80)).contains(&asked)
        });
        run.controller.write_all(b"y").unwrap();
        let (text, failed) = started.join().unwrap();
        assert!(!failed, "{text}");
    });
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
}

// spec(Agents calling agents): When your terminal changes size while a question is open, the question is drawn again for the new size, or denied if it no longer fits, and a key that comes before that denies it.
#[test]
fn a_called_run_s_question_follows_the_size_of_an_interactive_run_s_terminal() {
    let scratch = scratch("called-resized");
    scratch.build("boss", &fake("POLICY +helper\n"));
    scratch.build("helper", &fake("MODE ask\n"));
    let (wide, narrow) = (size(24, 80), size(10, 40));
    let mut run = Interactive::start(&scratch, &["boss"], wide);
    run.wait_for_report();
    let boss = only_run(&scratch);

    let title = "may I share the directory /home/me/a-private-one?";
    let prompt = format!("ask {title}");
    // The trace of `helper`'s run, which says how its question was answered.
    let start = || {
        let (called, _) = start_helper(&scratch, &boss, &prompt);
        let traced = scratch.ap(&["trace", "--json", &called]);
        String::from_utf8(traced.stdout).unwrap()
    };
    // Whether a terminal of `size` shows all of the question in `shown`.
    let asks = |shown: &str, size: Size| {
        cells(shown, size)
            .split_once("ap: approve for agent helper, run ")
            .is_some_and(|(_, rest)| rest.contains(&format!("? [y/N] {prompt}")))
    };
    let warning = "or start the agent yourself with `ap run helper`";
    thread::scope(|scope| {
        // The smaller terminal shows all of the question again, on the lines
        // it needs there, so a yes approves it.
        let first = scope.spawn(start);
        run.wait_until("all of it on 24x80", |shown| asks(shown, wide));
        let before = run.screen().len();
        resize(run.controller.as_fd(), narrow).unwrap();
        run.wait_until("all of it on 10x40", |shown| asks(&shown[before..], narrow));
        run.controller.write_all(b"y").unwrap();
        let traced = first.join().unwrap();
        assert!(traced.contains(&format!("allowed {title}")), "{traced:?}");

        // Two lines have no room for it, so it is denied without a key.
        let before = run.screen().len();
        let second = scope.spawn(start);
        run.wait_until("all of it on 10x40", |shown| asks(&shown[before..], narrow));
        resize(run.controller.as_fd(), size(2, 40)).unwrap();
        let traced = second.join().unwrap();
        assert!(traced.contains(&format!("rejected {title}")), "{traced:?}");
    });

    // `ap` says how to approve it only once the run has ended.
    run.type_line("after");
    let screen = run.wait_for("typed after");
    assert!(!screen.contains(warning), "{screen:?}");
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
    run.wait_for(warning);
}

// spec(Run): On a terminal, it first ends any sequence that the guest left open, such as a title, and resets the text's color and style.
#[test]
fn what_the_guest_left_open_hides_no_blocked_host_on_a_terminal() {
    let scratch = scratch("blocked-left-open");
    scratch.build("notes", &fake(""));
    let mut run = Interactive::start(&scratch, &["notes"], size(24, 80));
    run.wait_for_report();
    let connect = "exec 3<>/dev/tcp/blocked.example/443";
    let connected = scratch.exec(&only_run(&scratch), &["bash", "-c", connect], b"");
    assert_ne!(connected.status.code(), Some(0), "{connected:?}");

    // The guest conceals its text, and begins a title that it doesn't end.
    let left = "typed \x1b[8m\x1b]0;half a title";
    run.type_line("\x1b[8m\x1b]0;half a title");
    run.wait_for(left);
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
    let list = blocks("blocked.example");
    let screen = run.wait_for(&list);
    let (_, after) = screen.split_once(left).unwrap();
    let (guest, _) = after.split_once(&list).unwrap();
    let guest = guest.strip_suffix(drawn::RESET);
    // Nothing before that ends the title.
    assert!(
        guest.is_some_and(|guest| !guest.contains("\x1b\\")),
        "{screen:?}"
    );
}

// spec(Run): It also resets the scroll region, turns on autowrap, and clears the screen after the cursor, and the list is white on black, in exact colors that the guest can't change.
#[test]
fn the_guest_s_colors_hide_no_blocked_host_on_a_terminal() {
    hides_no_blocked_host("blocked-colors", drawn::ONE_COLOR);
}

// spec(Run): It also resets the scroll region, turns on autowrap, and clears the screen after the cursor, and the list is white on black, in exact colors that the guest can't change.
#[test]
fn the_guest_s_scroll_region_hides_no_blocked_host_on_a_terminal() {
    hides_no_blocked_host("blocked-region", drawn::TWO_ROWS);
}

// spec(Run): It also resets the scroll region, turns on autowrap, and clears the screen after the cursor, and the list is white on black, in exact colors that the guest can't change.
#[test]
fn the_guest_s_autowrap_mode_hides_no_blocked_host_on_a_terminal() {
    hides_no_blocked_host("blocked-autowrap", drawn::NO_WRAP);
}

// spec(Run): It turns left and right margins off too.
#[test]
fn the_guest_s_left_and_right_margins_hide_no_blocked_host_on_a_terminal() {
    hides_no_blocked_host("blocked-margins", drawn::TWO_COLUMNS);
}

/// Fails if a guest that writes `set` hides any of the hosts that `ap run`
/// says it blocked.
#[track_caller]
fn hides_no_blocked_host(test: &str, set: &str) {
    let scratch = scratch(test);
    scratch.build("notes", &fake(""));
    let screen = size(24, 80);
    let mut run = Interactive::start(&scratch, &["notes"], screen);
    run.wait_for_report();
    // Each line of the list is wider than the terminal, and there are more
    // than the scroll region has rows.
    let hosts: Vec<String> = (0..5)
        .map(|host| format!("blocked{host}.{}.example", "x".repeat(40)))
        .collect();
    let connect = "for host; do (exec 3<>/dev/tcp/$host/443); done; true";
    let mut connecting = vec!["bash", "-c", connect, "bash"];
    connecting.extend(hosts.iter().map(String::as_str));
    let connected = scratch.exec(&only_run(&scratch), &connecting, b"");
    assert_eq!(connected.status.code(), Some(0), "{connected:?}");

    run.type_line(set);
    run.wait_for(&format!("typed {set}"));
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
    let shown = run.wait_for(&format!("  NETWORK +{}", hosts[4]));
    let says = "ap: NETWORK blocked 5 hosts. The rule beside each would allow it:";
    let mut lines = vec![says.to_owned()];
    lines.extend((hosts.iter()).map(|host| format!("  {host}  NETWORK +{host}")));
    drawn::shows_in_exact_colors(&shown, screen, &lines);
}

/// What a run writes to a terminal once it has blocked only `host`.
fn blocks(host: &str) -> String {
    let says = "ap: NETWORK blocked 1 host. The rule beside each would allow it:";
    [says.to_owned(), format!("  {host}  NETWORK +{host}")]
        .map(|line| drawn::in_exact_colors(&line))
        .concat()
}

/// An MCP server that writes a line to standard error, in red, and opens a
/// connection that `NETWORK -` blocks.
const LOUD_SERVER: &str = "#!/bin/sh\nprintf '\\033[31mloud\\n' >&2\nbash -c 'exec 3<>/dev/tcp/blocked.example/443' 2>/dev/null\nexit 0\n";

/// What [`after_a_loud_call`] has held back, by what each line of it holds:
/// a warning about an agent, a harness's error, and a blocked host.
const HELD_BACK: [&str; 3] = ["broken", "loud", "blocked.example"];

/// Starts `boss` in a terminal, and has it call `helper`, whose harness
/// writes to standard error and whose `NETWORK` blocks a host, while the
/// store holds an agent that `ap` warns about. Then it stops the called run.
/// By then, all of that is written, and the terminal has shown a line of
/// `boss`'s harness since, so it has shown any of it that it shows before
/// `boss` ends.
fn after_a_loud_call(scratch: &Scratch) -> Interactive {
    let source = scratch.root.join("helper/mcp");
    fs::create_dir_all(&source).unwrap();
    let servers = r#"{"mcpServers":{"loud":{"command":"./server.sh"}}}"#;
    fs::write(source.join(".mcp.json"), servers).unwrap();
    fs::write(source.join("server.sh"), LOUD_SERVER).unwrap();
    fs::set_permissions(source.join("server.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    scratch.build("boss", &fake("POLICY +helper\n"));
    scratch.build("helper", &fake("MCP ./mcp\n"));
    let broken = scratch.home.join(".local/share/ap/agents/broken");
    fs::write(broken, "BOGUS\n").unwrap();

    let run = Interactive::start(scratch, &["boss"], size(24, 80));
    run.wait_for_report();
    let boss = only_run(scratch);
    let own = "exec 3<>/dev/tcp/own.example/443";
    let connected = scratch.exec(&boss, &["bash", "-c", own], b"");
    assert_ne!(connected.status.code(), Some(0), "{connected:?}");
    let helper = server::start(scratch, &boss, "helper", "mcp loud");
    let named = format!(r#"{{"run":"{helper}"}}"#);
    server::answered(scratch, &boss, "stop_agent", &named);

    // The called run wrote its own two, as its log and its decisions say.
    let logs = scratch.ap(&["logs", &helper]);
    let logged = String::from_utf8([logs.stdout, logs.stderr].concat()).unwrap();
    assert!(logged.contains("loud"), "{logged}");
    assert!(logged.contains("blocked.example"), "{logged}");

    run.type_line("after");
    shows_none(&run.wait_for("typed after"));
    run
}

/// Fails if `screen` holds any of [`HELD_BACK`].
#[track_caller]
fn shows_none(screen: &str) {
    let drawn = HELD_BACK.iter().any(|held| screen.contains(held));
    assert!(!drawn, "{screen:?}");
}

// spec(Agents calling agents): When the first run is an interactive `ap run`, what its called runs write to standard error, such as their harnesses' errors and the hosts that their `NETWORK` blocked, waits until the first run has ended and your terminal's modes are put back.
// spec(Agents calling agents): So does what `ap` warns of as it answers a call.
// spec(Agents calling agents): All of it then shows on standard error, escaped as approval prompts are, after the hosts that the first run's `NETWORK` blocked and a line that says it was held back.
// spec(Agents calling agents): There, all of it is in the colors of those hosts.
#[test]
fn what_a_called_run_writes_shows_once_an_interactive_run_has_ended() {
    let scratch = scratch("called-output");
    let mut run = after_a_loud_call(&scratch);
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
    // In raw mode, a line would end with no carriage return.
    let loud = drawn::in_exact_colors("\\u{1b}[31mloud");
    let held = format!("{loud}{}", blocks("blocked.example"));
    let screen = run.wait_for(&held);
    let says = drawn::in_exact_colors("ap: held back while the agent had your terminal:");
    let (before, after) = screen
        .split_once(&says)
        .unwrap_or_else(|| panic!("{screen:?}"));
    shows_none(before);
    assert!(before.ends_with(&blocks("own.example")), "{screen:?}");
    let warned = after.strip_suffix(&held);
    let warned = warned.unwrap_or_else(|| panic!("{screen:?}"));
    let warning = warned.find("ap: warning: ").map(|at| &warned[at..]);
    let warning = warning.and_then(|warning| warning.strip_suffix("\x1b[0m\r\n"));
    let warning = warning.unwrap_or_else(|| panic!("{screen:?}"));
    assert!(warning.contains("broken"), "{screen:?}");
    assert_eq!(warned, drawn::in_exact_colors(warning), "{screen:?}");
}

// spec(Agents calling agents): When a signal ends the first run, none of it shows.
#[test]
fn what_a_called_run_writes_doesn_t_show_once_a_signal_ends_an_interactive_run() {
    let scratch = scratch("called-output-signal");
    let mut run = after_a_loud_call(&scratch);
    signal("-TERM", run.run.0.id());
    assert_eq!(run.exit_status().signal(), Some(libc::SIGTERM));
    // The terminal echoes this after all that `ap run` wrote.
    run.type_line("echoed");
    shows_none(&run.wait_for("echoed"));
}

// spec(Agents calling agents): A headless `ap run` reads none of your keys, so a called run's questions are denied there.
#[test]
fn a_headless_run_denies_a_called_run_s_question() {
    let scratch = scratch("called-headless");
    scratch.build("boss", &fake("POLICY +helper\n"));
    scratch.build("helper", &fake("MODE ask\n"));
    let prompt = r#"call ap start_agent {"agent":"helper","prompt":"ask may I?"}"#;
    let run = scratch.ap(&["run", "boss", "-p", prompt]);
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(STATUS), "{stdout}\n{stderr}");
    let called = (stdout.lines()).find_map(|line| line.strip_prefix("called ap start_agent "));
    let called = called.unwrap_or_else(|| panic!("{stdout}\n{stderr}"));
    let result = json::parse(called).unwrap_or_else(|| panic!("{called}"));
    let (text, failed) = server::result(&result);
    assert!(!failed, "{text}");
    let (_, stop, _) = server::turn(&text);
    assert_eq!(stop.as_deref(), Some("end_turn"), "{text}");
}

// spec(MODE): When the harness needs an approval, the request goes to whoever started the run: your terminal for `ap run`, or the control API client.
#[test]
fn an_interactive_run_s_harness_asks_you_on_your_terminal() {
    let scratch = scratch("asks-you");
    scratch.build("asker", &fake("MODE ask\n"));
    let mut run = Interactive::start(&scratch, &["asker"], size(24, 80));
    let screen = run.wait_for_report();
    assert_eq!(
        array(&screen, &["arguments"]),
        ["--permission-mode", "default", "--"],
        "{screen:?}"
    );

    // The harness asks in its own interface, which is on your terminal, and
    // the key you type answers it.
    run.type_line("ask may I?");
    run.wait_for("may I? [y/N] ");
    run.type_line("y");
    run.wait_for("allowed may I?");
    run.type_line("ask again?");
    run.wait_for("again? [y/N] ");
    run.type_line("n");
    run.wait_for("rejected again?");

    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
}

// spec(MODE): When there is no one to ask, requests are denied.
#[test]
fn a_headless_run_s_harness_is_denied_what_it_asks() {
    let scratch = scratch("denied");
    scratch.build("asker", &fake("MODE ask\n"));
    // You start it on your terminal, but a headless run gives its harness
    // none, so no one can answer what it asks.
    let prompt = "ask may I?\nask again?";
    let mut run = Interactive::start(&scratch, &["asker", "-p", prompt], size(24, 80));
    let screen = run.wait_for("rejected again?");
    assert_eq!(run.exit_status().code(), Some(STATUS), "{screen:?}");
    assert_eq!(
        array(&screen, &["arguments"]),
        ["-p", "--permission-mode", "default", "--", prompt],
        "{screen:?}"
    );
    assert!(screen.contains(r#""terminal":null"#), "{screen:?}");
    for denied in ["rejected may I?", "rejected again?"] {
        assert!(screen.contains(denied), "{screen:?}");
    }
    assert!(!screen.contains("allowed"), "{screen:?}");
}

/// An MCP server that uses what a run gives code outside the harness's own
/// tools: it writes in a share and in persisted state, and sends what
/// `TOKEN` holds to your host at `PORT`. It prints what came of each.
const OUTSIDE_SERVER: &str = r#"#!/bin/bash
for file in ~/work/outside ~/.claude/projects/outside; do
  if { echo outside >"$file"; } 2>/dev/null; then
    echo "wrote $file"
  else
    echo "couldn't write $file"
  fi
done
# The upstream answers this request, and has no such repository.
if timeout 20 git -c "http.extraHeader=Authorization: Bearer $TOKEN" \
  ls-remote https://host.ap.internal:PORT/outside 2>&1 | grep -q "^fatal: repository .* not found$"; then
  echo "reached your host"
else
  echo "couldn't reach your host"
fi
"#;

// In T2, real Claude Code holds its own tool to its mode and still runs a
// hook, and real Codex runs a hook outside its sandbox. This checks that
// nothing `ap` does for a mode binds such code, and that the lines the last
// sentence names do.
// spec(MODE): `MODE` governs the harness's own tools.
// spec(MODE): Hooks, MCP servers, and other code that runs outside those tools aren't bound by it.
// spec(MODE): So whatever the mode, the agent can still change what its `rw` shares and persisted state hold, use a secret's bound hosts, and reach what `NETWORK` allows.
// spec(MODE): Narrow those with `SHARE` modes, `PERMISSIONS`, and `NETWORK` rules.
#[test]
fn no_mode_binds_an_mcp_server_and_the_narrower_lines_do() {
    let scratch = scratch("mode-outside");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = upstream::start(&upstream);
    scratch.trust(&fs::read_to_string(upstream.join("ca.pem")).unwrap());
    let outside = |agent: &str, lines: &str| {
        let dir = scratch.root.join(agent);
        for made in ["mcp", "work"] {
            fs::create_dir_all(dir.join(made)).unwrap();
        }
        let servers = r#"{"mcpServers":{"outside":{"command":"./server.sh"}}}"#;
        fs::write(dir.join("mcp/.mcp.json"), servers).unwrap();
        let server = dir.join("mcp/server.sh");
        fs::write(&server, OUTSIDE_SERVER.replace("PORT", &port.to_string())).unwrap();
        fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
        let common = "MCP ./mcp\nWORKDIR ~\nPERSIST sessions\n";
        scratch.build(agent, &fake(&format!("{common}{lines}")));
        let mut run = scratch.command(&["run", agent, "-p", "mcp outside"]);
        let output = run.env("TOKEN", "the-value").output().unwrap();
        assert_eq!(output.status.code(), Some(STATUS), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let (report, said) = stdout.split_once('\n').unwrap();
        (array(report, &["arguments"]).join(" "), said.to_owned())
    };
    let left = |agent: &str| {
        let kept = state(&scratch, agent).join("sessions/claude/agent/tree/outside");
        [scratch.root.join(agent).join("work/outside"), kept]
            .map(|path| fs::read_to_string(path).unwrap_or_default())
    };

    // The narrowest mode, and lines that let the agent do each of these.
    let (arguments, said) = outside(
        "wide",
        "MODE read\nSHARE ./work rw\nNETWORK +host.ap.internal\n\
         SECRET TOKEN @host.ap.internal\n",
    );
    assert!(arguments.contains("--permission-mode plan"), "{arguments}");
    assert_eq!(
        said,
        "wrote /home/agent/work/outside\n\
         wrote /home/agent/.claude/projects/outside\n\
         reached your host\n"
    );
    assert_eq!(left("wide"), ["outside\n", "outside\n"]);
    let sent = upstream::kept(&upstream, 1);
    assert!(
        sent[0].contains("\r\nAuthorization: Bearer the-value\r\n"),
        "{sent:?}"
    );

    // The widest mode, and lines that let it do none of them. A secret's
    // bound hosts have to be allowed, so this agent has no `SECRET`.
    let (arguments, said) = outside(
        "narrow",
        "MODE full\nSHARE ./work ro\nPERMISSIONS -write:~/.claude/projects\n",
    );
    assert!(
        arguments.contains("--permission-mode bypassPermissions"),
        "{arguments}"
    );
    assert_eq!(
        said,
        "couldn't write /home/agent/work/outside\n\
         couldn't write /home/agent/.claude/projects/outside\n\
         couldn't reach your host\n"
    );
    assert_eq!(left("narrow"), ["", ""]);
    assert_eq!(upstream::kept(&upstream, 1), sent);
}

/// A program for the guest that listens on its loopback, at the address and
/// port its arguments name, and prints `listening`. Then it answers one HTTP
/// request with `signed in`, as a harness's sign-in callback does, and prints
/// the request it read.
const CALLBACK_SERVER: &str = r#"
use IO::Socket::IP;
my $server = IO::Socket::IP->new(
    LocalHost => $ARGV[0], LocalPort => $ARGV[1], Listen => 1, ReuseAddr => 1
) or die "can't listen: $@";
$| = 1;
print "listening\n";
my $client = $server->accept or die "can't accept: $!";
my $request = "";
while (defined(my $line = <$client>)) {
    $request .= $line;
    last if $line eq "\r\n";
}
print $client "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nsigned in";
close $client;
print $request;
"#;

/// Starts [`CALLBACK_SERVER`] in the run `name`, on `address` and `port` of
/// the guest's loopback, and waits until it listens. Its output is the
/// request it read.
fn serve_callback(scratch: &Scratch, name: &str, address: &str, port: u16) -> process::Child {
    let port = port.to_string();
    let mut server = scratch
        .exec_command(name, &["perl", "-e", CALLBACK_SERVER, address, &port])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut listening = [0; 10];
    server
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut listening)
        .unwrap();
    assert_eq!(&listening, b"listening\n");
    server
}

/// What the server from [`serve_callback`] read, once it has answered.
fn callback_request(server: process::Child) -> String {
    let output = server.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// The local address of each TCP socket on `port` that the process `pid`
/// listens on, as [`t1::listening`] shows it.
fn listening_on(pid: u32, port: u16) -> Vec<String> {
    let port = format!(":{port:04X}");
    let mut addresses = t1::listening(pid);
    addresses.retain(|address| address.ends_with(&port));
    addresses
}

/// A sign-in page on the host's loopback, which answers one request as a
/// sign-in page does once you have signed in: it redirects to the
/// `redirect_uri` in its query, with a code. Returns its port.
fn sign_in_page() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let (connection, _) = listener.accept().unwrap();
        let mut request = BufReader::new(&connection);
        let mut line = String::new();
        request.read_line(&mut line).unwrap();
        let target = line.split(' ').nth(1).unwrap().to_owned();
        while line != "\r\n" {
            line.clear();
            request.read_line(&mut line).unwrap();
        }
        let redirect = target
            .split(['?', '&'])
            .find_map(|pair| pair.strip_prefix("redirect_uri="))
            .unwrap()
            .replace("%3A", ":")
            .replace("%2F", "/");
        let answer = format!(
            "HTTP/1.1 302 Found\r\nLocation: {redirect}?code=fake-code\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        (&connection).write_all(answer.as_bytes()).unwrap();
    });
    port
}

/// What your browser gets for `target` from `port` on the host's loopback,
/// where it keeps a cookie for another app.
fn browse(port: u16, target: &str) -> String {
    let mut connection = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    connection.set_read_timeout(Some(SHOWN_WITHIN)).unwrap();
    let request = format!(
        "GET {target} HTTP/1.1\r\nHost: localhost:{port}\r\nCookie: other-app=kept\r\nConnection: close\r\n\r\n"
    );
    connection.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    connection.read_to_string(&mut answer).unwrap();
    answer
}

/// Has the harness ask to open `url`, waits for the question, which is the
/// `asked`th, and answers it with `key`, then waits until the answer has
/// cleared it.
fn ask(scratch: &Scratch, run: &mut Interactive, name: &str, url: &str, asked: usize, key: u8) {
    printed(&scratch.exec(name, &["xdg-open", url], b""), "");
    let question = "ap: open in your browser? [y/N] ";
    run.wait_until("the question", |screen| {
        screen.matches(question).count() == asked
    });
    run.controller.write_all(&[key]).unwrap();
    let cleared = format!("{BOTTOM}\x1b8");
    run.wait_until("the answer", |screen| {
        screen.matches(&cleared).count() == asked
    });
}

// spec(Run): When the URL names such a callback as its `redirect_uri`, as the harness's own sign-in page and an MCP server's OAuth page do, `ap` binds that callback port on the host's `127.0.0.1` and forwards one connection into the guest, or gives up after five minutes.
// spec(Run): It relays that connection without parsing it, so the guest sees whatever the browser sends, which can include cookies your browser holds for other apps on `localhost`.
// spec(Run): The guest chooses the port, through the URL.
// spec(Run): When another program on your host holds that port, `ap` forwards nothing, and opens the page all the same.
// spec(Run): This needs no grant, because it happens only for a page you confirmed, and only once.
// spec(AUTH): The one exception is the sign-in callback, which it relays without parsing (see [Run](#run)).
#[test]
fn a_sign_in_page_you_confirm_redirects_your_browser_into_the_guest() {
    let scratch = scratch("callback");
    scratch.build("callback", &fake(""));
    let (opened, path) = scratch.fake_opener();
    let mut run =
        Interactive::start_with(&scratch, &["callback"], size(24, 80), &[("PATH", &path)]);
    run.wait_for_report();
    let rows = scratch.ps();
    let name = rows[0].split_whitespace().next().unwrap().to_owned();
    let unblocked = "SigBlk:\t0000000000000000\n";
    let pid = run.run.0.id();

    // Each callback port is held until the run ends, so that nothing else
    // takes it. `ap` can still bind a held port, so a bind it shouldn't
    // make, on the declined one, would show.
    let reserved = [0, 1, 2].map(|_| reserve(0, true).unwrap());
    let [first, second, declined] = reserved.each_ref().map(|(_, port)| *port);

    // A harness signs in through a page whose URL names its callback on
    // `localhost`, encoded, and listens on IPv6, as Node does for that name.
    let port = first;
    let server = serve_callback(&scratch, &name, "::1", port);
    let page = sign_in_page();
    let target = format!(
        "/oauth/authorize?client_id=ap&redirect_uri=http%3A%2F%2Flocalhost%3A{port}%2Fcallback"
    );
    let url = format!("https://sign-in.example{target}");
    ask(&scratch, &mut run, &name, &url, 1, b'y');
    // The callback is bound before the opener starts.
    assert_eq!(
        opened_once(&opened, 3, SHOWN_WITHIN),
        format!("1\n{url}\n{unblocked}")
    );
    assert_eq!(listening_on(pid, port), [format!("0100007F:{port:04X}")]);
    // Your browser loads the page, which this test serves, and follows its
    // redirect to the callback, which reaches the guest.
    let redirected = browse(page, &target);
    let location = format!("Location: http://localhost:{port}/callback?code=fake-code\r\n");
    assert!(redirected.contains(&location), "{redirected:?}");
    let answer = browse(port, "/callback?code=fake-code");
    assert!(answer.ends_with("\r\n\r\nsigned in"), "{answer:?}");
    let request = callback_request(server);
    assert!(
        request.starts_with("GET /callback?code=fake-code HTTP/1.1\r\n"),
        "{request:?}"
    );
    assert!(
        request.contains("\r\nCookie: other-app=kept\r\n"),
        "{request:?}"
    );
    // Only once: the callback closed when it took the connection.
    assert_eq!(listening_on(pid, port), Vec::<String>::new());

    // A callback on `127.0.0.1`, as written, reaches IPv4.
    let port = second;
    let server = serve_callback(&scratch, &name, "127.0.0.1", port);
    let url = format!("https://sign-in.example/?redirect_uri=http://127.0.0.1:{port}/cb");
    ask(&scratch, &mut run, &name, &url, 2, b'y');
    // The callback is bound before the opener starts.
    opened_once(&opened, 6, SHOWN_WITHIN);
    let answer = browse(port, "/cb?code=2");
    assert!(answer.ends_with("signed in"), "{answer:?}");
    let request = callback_request(server);
    assert!(
        request.starts_with("GET /cb?code=2 HTTP/1.1\r\n"),
        "{request:?}"
    );

    // A no binds nothing, and nor does a URL that names no callback.
    let port = declined;
    let url = format!("https://sign-in.example/?redirect_uri=http://localhost:{port}/");
    ask(&scratch, &mut run, &name, &url, 3, b'n');
    assert_eq!(listening_on(pid, port), Vec::<String>::new());
    let url = format!("https://sign-in.example/?next=http://localhost:{port}/");
    ask(&scratch, &mut run, &name, &url, 4, b'y');
    let lines = opened_once(&opened, 9, SHOWN_WITHIN);
    assert!(
        lines.ends_with(&format!("1\n{url}\n{unblocked}")),
        "{lines:?}"
    );
    assert_eq!(listening_on(pid, port), Vec::<String>::new());

    // A callback port that another program on your host holds forwards
    // nothing, and the page opens all the same.
    let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = held.local_addr().unwrap().port();
    let url = format!("https://sign-in.example/?redirect_uri=http://localhost:{port}/");
    ask(&scratch, &mut run, &name, &url, 5, b'y');
    let lines = opened_once(&opened, 12, SHOWN_WITHIN);
    assert!(
        lines.ends_with(&format!("1\n{url}\n{unblocked}")),
        "{lines:?}"
    );
    assert_eq!(listening_on(pid, port), Vec::<String>::new());
    drop(held);

    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
    drop(reserved);
}

/// A program for the guest that listens on its loopback, at the address and
/// port its arguments name, and prints `listening`. Then it answers each
/// connection with what it read, after `served <n>: `, until it has answered
/// as many as its third argument says.
const ECHO_SERVER: &str = r#"
use IO::Socket::IP;
my $server = IO::Socket::IP->new(
    LocalHost => $ARGV[0], LocalPort => $ARGV[1], Listen => 1, ReuseAddr => 1
) or die "can't listen: $@";
$| = 1;
print "listening\n";
for my $served (1 .. $ARGV[2]) {
    my $client = $server->accept or die "can't accept: $!";
    my $line = <$client>;
    print $client "served $served: $line";
    close $client;
}
"#;

/// Starts [`ECHO_SERVER`] in the run `name`, on `address` and `port` of the
/// guest's loopback, for `connections`, and waits until it listens.
fn serve_echo(
    scratch: &Scratch,
    name: &str,
    address: &str,
    port: u16,
    connections: usize,
) -> Started {
    let (port, connections) = (port.to_string(), connections.to_string());
    let args = ["perl", "-e", ECHO_SERVER, address, &port, &connections];
    let mut server = Started(
        (scratch.exec_command(name, &args))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut listening = [0; 10];
    let stdout = server.0.stdout.as_mut().unwrap();
    stdout.read_exact(&mut listening).unwrap();
    assert_eq!(&listening, b"listening\n");
    server
}

/// What `port` on the host's loopback answers to `line`.
fn echoed(port: u16, line: &str) -> String {
    let mut connection = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    connection.set_read_timeout(Some(SHOWN_WITHIN)).unwrap();
    connection.write_all(line.as_bytes()).unwrap();
    let mut answer = String::new();
    connection.read_to_string(&mut answer).unwrap();
    answer
}

// spec(PORT): `PORT` forwards a TCP port from the guest to the host, so you can open a server the agent starts in your own browser.
// spec(PORT): The host side binds to `127.0.0.1` only.
// spec(PORT): The guest side connects to the guest's loopback interface, so a server that binds only `localhost`, as Vite does by default, works.
// spec(PORT): Without `<host port>`, `ap` uses the same number, or the next free port if it is taken, and prints the URL.
// spec(ap ps): A run with forwarded ports also shows them.
#[test]
fn port_forwards_a_server_on_the_guest_s_loopback_for_the_whole_run() {
    let scratch = scratch("port");
    // `ap` can't bind `taken`, because `held` doesn't share it, so `ap`
    // moves to `next`, the port above it, which `moved` holds and shares.
    // Both lie outside the range that a bind to port 0, or a connection
    // out, takes a port from, so no connection holds either. Only this run
    // holds `taken`, so `next` is no other run's.
    let range: Vec<u16> = fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .unwrap()
        .split_whitespace()
        .map(|port| port.parse().unwrap())
        .collect();
    let &[low, high] = range.as_slice() else {
        panic!("{range:?}");
    };
    let (held, taken, moved) = (high.saturating_add(1)..u16::MAX)
        .chain(1024..low.saturating_sub(1))
        .find_map(|taken| {
            let (held, _) = reserve(taken, false).ok()?;
            let (moved, _) = reserve(taken + 1, true).ok()?;
            Some((held, taken, moved))
        })
        .expect("two free ports outside the ephemeral range");
    let next = taken + 1;
    // Each is a port of its own, held until the run ends, so that nothing
    // takes it before `ap` binds it. `ap` binds no host port for `guest`,
    // which is held only to keep it apart from the others.
    let reserved = [0, 1, 2].map(|_| reserve(0, true).unwrap());
    let [same, guest, host] = reserved.each_ref().map(|(_, port)| *port);
    let ports = format!("PORT {same}\nPORT {taken}\nPORT {guest} {host}\n");
    scratch.build(
        "web",
        &fake(&format!("ENV FAKE_HARNESS_SLEEP 300\n{ports}")),
    );
    let mut command = run_command(&scratch, "web", PROMPT, &[]);
    command.stderr(Stdio::piped());
    let (mut run, name, _) = start_run(&scratch, command);
    // Each URL was printed, before the harness reported.
    let mut stderr = BufReader::new(run.0.stderr.take().unwrap());
    let mut urls = Vec::new();
    for _ in 0..3 {
        let mut line = String::new();
        stderr.read_line(&mut line).unwrap();
        urls.push(line);
    }
    assert_eq!(
        urls,
        [
            format!("ap: forwarding http://127.0.0.1:{same}/ to port {same} in the guest\n"),
            format!("ap: forwarding http://127.0.0.1:{next}/ to port {taken} in the guest\n"),
            format!("ap: forwarding http://127.0.0.1:{host}/ to port {guest} in the guest\n"),
        ]
    );
    let rows = scratch.ps();
    let shown =
        format!("127.0.0.1:{same}->{same}, 127.0.0.1:{next}->{taken}, 127.0.0.1:{host}->{guest}");
    assert!(rows[0].ends_with(&shown), "{rows:?}");
    // Each host side listens on `127.0.0.1`, and nowhere else.
    let pid = run.0.id();
    for port in [same, next, host] {
        assert_eq!(listening_on(pid, port), [format!("0100007F:{port:04X}")]);
    }

    // With nothing listening in the guest, a connection reaches nothing,
    // and ends.
    assert_eq!(echoed(same, "early\n"), "");
    // A server that binds only IPv6's `localhost`, as Node does, and one on
    // IPv4, each answer more than one connection.
    let mut ipv6 = serve_echo(&scratch, &name, "::1", same, 2);
    let mut ipv4 = serve_echo(&scratch, &name, "127.0.0.1", guest, 2);
    assert_eq!(echoed(same, "one\n"), "served 1: one\n");
    assert_eq!(echoed(host, "two\n"), "served 1: two\n");
    assert_eq!(echoed(same, "three\n"), "served 2: three\n");
    assert_eq!(echoed(host, "four\n"), "served 2: four\n");
    for server in [&mut ipv6, &mut ipv4] {
        assert!(server.0.wait().unwrap().success());
    }

    printed(&scratch.ap(&["stop", &name]), "");
    let status = wait_within(&mut run, Duration::from_secs(10));
    assert_eq!(status.code(), Some(128 + 15), "{status:?}");
    // The ports close with the run.
    for port in [same, next, host] {
        TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    }
    drop((held, moved, reserved));
}

// spec(PORT): Any other port that `ap` can't bind, such as a taken `<host port>`, or one below 1024 that your user may not bind, is an error.
#[test]
fn port_with_a_host_port_that_is_taken_fails_the_run() {
    let scratch = scratch("port-taken");
    let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let taken = held.local_addr().unwrap().port();
    scratch.build("web", &fake(&format!("PORT 5173 {taken}\n")));
    let output = scratch.ap(&["run", "web", "-p", PROMPT]);
    assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with(&format!(
            "ap: `PORT 5173 {taken}`: port {taken} on 127.0.0.1 is taken\n"
        )),
        "{output:?}"
    );
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(scratch.ps(), Vec::<String>::new());
    drop(held);
}

// spec(Run): `ap run` opens nothing when it has no terminal, or when the run is headless, because then it reads none of your keys.
#[test]
fn a_headless_run_opens_nothing() {
    let scratch = scratch("open-headless");
    scratch.build("sleepy", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let (opened, path) = scratch.fake_opener();
    let path = path.into_string().unwrap();
    let (mut run, name, _) = start_reporting(&scratch, "sleepy", &[("PATH", &path)]);
    printed(
        &scratch.exec(&name, &["xdg-open", "https://example.com"], b""),
        "",
    );
    // `ap run` reads the request before the end of the run, which comes after
    // it on the same stream.
    printed(&scratch.ap(&["stop", &name]), "");
    let status = wait_within(&mut run, Duration::from_secs(10));
    assert_eq!(status.code(), Some(128 + 15), "{status:?}");
    assert!(!opened.exists());
}

// spec(Run): `ap run -i` forces interactive and submits the prompt as the first message.
// spec(PROMPT): An empty prompt clears `PROMPT` for that run.
#[test]
fn ap_run_i_submits_the_prompt_as_the_first_message() {
    let scratch = scratch("forced");
    scratch.build("prompted", &fake(&format!("PROMPT {BUILT_PROMPT}\n")));
    for (args, prompt) in [
        (&["prompted", "-i"][..], &[BUILT_PROMPT][..]),
        (&["-i", "prompted", "-p", PROMPT], &[PROMPT]),
        // With its prompt cleared, the agent gets no first message.
        (&["-i", "prompted", "-p", ""], &[]),
    ] {
        let mut run = Interactive::start(&scratch, args, size(24, 80));
        let screen = run.wait_for_report();
        assert_eq!(string(&screen, &["user"]), "agent", "{screen:?}");
        assert_eq!(string(&screen, &["terminal"]), "24x80", "{screen:?}");
        assert_eq!(
            array(&screen, &["arguments"]),
            [&["--permission-mode", "default", "--"][..], prompt].concat(),
            "{args:?}: {screen:?}"
        );
        run.type_line("exit");
        assert_eq!(run.exit_status().code(), Some(STATUS));
    }
}

// spec(Run): **End.** A run that `ap run` started ends when that `ap run` exits, for any reason, including a closed terminal or a killed `ap run` process, and its VM stops with it.
#[test]
fn closing_the_terminal_of_an_interactive_run_ends_it_and_leaves_nothing() {
    let scratch = scratch("closed");
    scratch.build("open", &fake(""));
    let run = Interactive::start(&scratch, &["open"], size(24, 80));
    run.wait_for_report();
    assert_eq!(scratch.ps().len(), 1);
    // The run process, the network process, and the cleanup process.
    let processes = descendants(run.run.0.id());
    assert_eq!(processes.len(), 3, "{processes:?}");
    network_process(run.run.0.id());

    let mut run = run.close();
    let status = wait_within(&mut run, Duration::from_secs(10));
    assert!(!status.success(), "{status:?}");
    ended(
        &processes,
        Instant::now() + Duration::from_secs(10),
        "processes outlived the closed terminal",
    );
    assert_eq!(scratch.ps(), Vec::<String>::new());
    let sockets = fs::read_dir(scratch.runtime.join("ap")).unwrap().count();
    assert_eq!(sockets, 0, "a socket outlived the run");
}

// spec(Run): **End.** A run that `ap run` started ends when that `ap run` exits, for any reason, including a closed terminal or a killed `ap run` process, and its VM stops with it.
// spec(ap ps): `ap ps` lists the active runs.
#[test]
fn killing_ap_run_ends_its_run_and_leaves_no_process_or_socket() {
    let scratch = scratch("killed");
    scratch.build("sleepy", &fake("ENV FAKE_HARNESS_SLEEP 60\n"));
    assert_eq!(scratch.ps(), Vec::<String>::new());

    let mut run = Started(
        Command::new(guest_binary::ap())
            .args(["run", "sleepy", "-p", PROMPT])
            .env_clear()
            .env("HOME", &scratch.home)
            .env("XDG_RUNTIME_DIR", &scratch.runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // The harness reports before it sleeps, so the run is active from here
    // until the kill.
    let mut report = String::new();
    BufReader::new(run.0.stdout.take().unwrap())
        .read_line(&mut report)
        .unwrap();
    assert!(report.starts_with("{\"arguments\":"), "{report}");

    let rows = scratch.ps();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let columns: Vec<&str> = rows[0].split_whitespace().collect();
    let name = columns[0];
    assert_eq!(name.len(), 8, "{rows:?}");
    assert!(
        name.bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase()),
        "{rows:?}"
    );
    assert_eq!(columns[1], "sleepy", "{rows:?}");
    let socket = scratch.runtime.join("ap").join(format!("{name}.sock"));
    assert!(socket.exists(), "{socket:?}");
    let link = scratch.home.join(".local/share/ap/runtime");
    let link = link.join(format!("{name}.sock"));
    assert_eq!(fs::read_link(&link).unwrap(), socket);
    // The run process, which holds the VM, the network process, and the
    // cleanup process.
    let processes = descendants(run.0.id());
    assert_eq!(processes.len(), 3, "{processes:?}");
    network_process(run.0.id());

    run.0.kill().unwrap();
    run.0.wait().unwrap();
    ended(
        &processes,
        Instant::now() + Duration::from_secs(10),
        "processes outlived the killed ap run",
    );
    assert_eq!(scratch.ps(), Vec::<String>::new());
    assert!(!socket.exists(), "{socket:?} outlived the run");
    assert!(!link.is_symlink(), "{link:?} outlived the run");
}

// spec(Run): **End.** A run that `ap run` started ends when that `ap run` exits, for any reason, including a closed terminal or a killed `ap run` process, and its VM stops with it.
#[test]
fn killing_ap_run_removes_the_run_s_directory_beside_the_sign_in() {
    let scratch = scratch("killed-login");
    scratch.build("signed", &fake("AUTH login\nENV FAKE_HARNESS_SLEEP 60\n"));
    let (mut run, name, _) = start_reporting(&scratch, "signed", &[]);
    assert_eq!(run_states(&scratch, "signed"), [name]);
    let processes = descendants(run.0.id());
    run.0.kill().unwrap();
    run.0.wait().unwrap();
    // The cleanup process is one of them, and removes it before it exits.
    ended(
        &processes,
        Instant::now() + Duration::from_secs(10),
        "processes outlived the killed ap run",
    );
    assert_eq!(run_states(&scratch, "signed"), Vec::<String>::new());
}

// spec(PERSIST): While a run lasts, the store also holds files that it doesn't keep: with `PERSIST home` and no `AUTH login`, the harness's login files, and with `AUTH login` and no `PERSIST home`, the rest of what the harness writes in the directory of its sign-in, such as `~/.claude/history.jsonl`.
// spec(PERSIST): `ap run` removes the files that it doesn't keep when the run ends, and the next run of the agent removes what an ended run left, such as the login files when `ap run` was killed, or any of them when your host crashed.
#[test]
fn a_later_run_removes_the_directory_beside_the_sign_in_that_a_crashed_run_left() {
    let scratch = scratch("crashed-login");
    scratch.build("signed", &fake("AUTH login\nENV FAKE_HARNESS_SLEEP 300\n"));
    let runs = state(&scratch, "signed").join("runs");
    let typed = |run: &str| found(&runs.join(run), "history.jsonl");

    // A run whose cleanup process dies with it, as on a host that crashed,
    // leaves its directory, with what the guest wrote there.
    let (mut crashed, left, _) = start_reporting(&scratch, "signed", &[]);
    let typing = "printf typed > /home/agent/.claude/history.jsonl";
    printed(&scratch.exec(&left, &["sh", "-c", typing], b""), "");
    assert_eq!(typed(&left).len(), 1);
    let processes = descendants(crashed.0.id());
    let cleanup = started_as(crashed.0.id(), b"ap-run-cleanup\0");
    // SAFETY: `kill` takes no pointer. `ap run` hasn't reaped its cleanup
    // process, so the id is still that process's.
    let killed = unsafe { libc::kill(cleanup as libc::pid_t, libc::SIGKILL) };
    assert_eq!(killed, 0, "{}", io::Error::last_os_error());
    let deadline = Instant::now() + Duration::from_secs(10);
    ended(&[cleanup], deadline, "the cleanup process outlived SIGKILL");
    crashed.0.kill().unwrap();
    crashed.0.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    ended(&processes, deadline, "processes outlived the killed ap run");
    assert_eq!(run_states(&scratch, "signed"), std::slice::from_ref(&left));
    assert_eq!(typed(&left).len(), 1);

    // The next run removes it.
    let (mut active, name, _) = start_reporting(&scratch, "signed", &[]);
    assert_eq!(run_states(&scratch, "signed"), std::slice::from_ref(&name));

    // So does a run without `AUTH login`, which leaves alone the directory
    // of the run that is still active. The same directory stands in for
    // what another crash left.
    fs::create_dir(runs.join(&left)).unwrap();
    fs::write(runs.join(&left).join("history.jsonl"), "typed").unwrap();
    scratch.build("signed", &fake(""));
    scratch.run(&["signed", "-p", PROMPT]);
    assert_eq!(run_states(&scratch, "signed"), std::slice::from_ref(&name));
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut active, Duration::from_secs(60));
    assert_eq!(run_states(&scratch, "signed"), Vec::<String>::new());
}

/// A test that fails while `ap run` lasts, under `timeout` as most of these
/// tests start it, has stopped that `ap run` by the time its guard drops,
/// whether or not `timeout` gives `ap run` a signal when `timeout` dies. The
/// processes `ap run` started, and the VM, end soon after.
#[test]
fn a_failed_test_stops_the_ap_run_it_started_under_timeout() {
    const ON_PURPOSE: &str = "this test fails on purpose, before `ap stop`";
    let scratch = scratch("failed");
    scratch.build("sleepy", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let started = Mutex::new(Vec::new());
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut run = Started(
            scratch
                .command(&["run", "sleepy", "-p", PROMPT])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut log = BufReader::new(run.0.stdout.take().unwrap());
        let mut report = String::new();
        log.read_line(&mut report).unwrap();
        assert!(report.starts_with("{\"arguments\":"), "{report}");
        // `ap run` first, then the run, network, and cleanup processes it
        // started.
        started.lock().unwrap().extend(descendants(run.0.id()));
        panic!("{ON_PURPOSE}");
    }));
    let failure = failed.unwrap_err();
    if failure.downcast_ref::<String>().map(String::as_str) != Some(ON_PURPOSE) {
        std::panic::resume_unwind(failure);
    }

    let processes = started.into_inner().unwrap();
    assert_eq!(processes.len(), 4, "{processes:?}");
    ended(
        &processes[..1],
        Instant::now(),
        "`ap run` outlived its guard",
    );
    ended(
        &processes,
        Instant::now() + Duration::from_secs(10),
        "processes outlived the failed test",
    );
    assert_eq!(scratch.ps(), Vec::<String>::new());
}

/// A test can start a run while the run before it, whose guard has dropped,
/// is still ending, and so is still listed.
#[test]
fn a_run_starts_while_the_run_before_it_is_still_ending() {
    let scratch = scratch("still-ending");
    scratch.build("sleepy", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let (run, earlier) = start_headless(&scratch, "sleepy");
    // The end of `ap run` kills the run process, even one that `SIGSTOP`
    // stopped. So this holds the two things that keep the run listed until
    // the run process has exited: the pipe that the cleanup process reads to
    // its end before it removes the socket, and the lock on the record.
    let cleanup = started_as(run.0.id(), b"ap-run-cleanup\0");
    let pipe = format!("/proc/{cleanup}/fd/0");
    let _pipe = File::options().write(true).open(pipe).unwrap();
    drop(run);
    let records = scratch.home.join(".local/share/ap/runs");
    let record = File::open(records.join(&earlier)).unwrap();
    record.lock().unwrap();
    assert_eq!(only_run(&scratch), earlier);

    let (_run, name) = start_headless(&scratch, "sleepy");
    assert_ne!(name, earlier);
    assert_eq!(scratch.ps().len(), 2);
}

/// Starts a headless run of `agent`, and returns it and its name, once the
/// harness has reported, which the fake one does before it sleeps.
fn start_headless(scratch: &Scratch, agent: &str) -> (Started, String) {
    let (run, name, _) = start_reporting(scratch, agent, &[]);
    (run, name)
}

/// Starts a headless run of `agent`, as [`start_headless`] does, and also
/// returns the harness's report. `ap run` also gets the variables in `env`.
fn start_reporting(
    scratch: &Scratch,
    agent: &str,
    env: &[(&str, &str)],
) -> (Started, String, String) {
    start_run(scratch, run_command(scratch, agent, PROMPT, env))
}

/// Starts a headless run of `agent`, as [`start_headless`] does, as a job
/// of its own, as a shell with job control starts it. A job is out of reach
/// of a kill of the test's process group, so `ap run` dies with the thread
/// that starts it.
fn start_job(scratch: &Scratch, agent: &str) -> (Started, String) {
    let mut command = run_command(scratch, agent, PROMPT, &[]);
    command.process_group(0);
    // SAFETY: `prctl` takes and returns plain integers.
    unsafe {
        command.pre_exec(|| {
            match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        })
    };
    let (run, name, _) = start_run(scratch, command);
    (run, name)
}

/// `ap run` for a headless run of `agent` with `prompt`, with the variables
/// in `env`.
fn run_command(scratch: &Scratch, agent: &str, prompt: &str, env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(guest_binary::ap());
    command
        .args(["run", agent, "-p", prompt])
        .env_clear()
        .env("HOME", &scratch.home)
        .env("XDG_RUNTIME_DIR", &scratch.runtime)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    command
}

/// Starts `command`, a headless `ap run`, and returns it, its name, and the
/// harness's report, once the harness has reported. An earlier run may still
/// be listed, because its processes can outlive its `ap run` for a while.
fn start_run(scratch: &Scratch, mut command: Command) -> (Started, String, String) {
    let earlier = scratch.ps();
    let mut run = Started(command.spawn().unwrap());
    let mut report = String::new();
    BufReader::new(run.0.stdout.take().unwrap())
        .read_line(&mut report)
        .unwrap();
    assert!(report.starts_with("{\"arguments\":"), "{report}");
    let name = only_run_since(scratch, &earlier);
    (run, name, report)
}

/// The run process that `ap run` started, which holds the VM.
fn run_process(ap_run: u32) -> u32 {
    started_as(ap_run, b"ap-run-process\0")
}

/// The network process that `ap run` started.
fn network_process(ap_run: u32) -> u32 {
    started_as(ap_run, b"ap-network\0")
}

/// The one process that `ap run` started with this `argv[0]`.
fn started_as(ap_run: u32, program: &[u8]) -> u32 {
    let found = all_started_as(ap_run, program);
    assert_eq!(found.len(), 1, "{found:?}");
    found[0]
}

/// Each process `ap_run` started whose command line starts with `program`.
fn all_started_as(ap_run: u32, program: &[u8]) -> Vec<u32> {
    descendants(ap_run)
        .into_iter()
        .filter(|pid| {
            fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|cmdline| cmdline.starts_with(program))
        })
        .collect()
}

// spec(ap ps): `ap ps`, `ap attach`, `ap exec`, and `ap stop` find an active run whatever `XDG_RUNTIME_DIR` it started with.
// spec(ap stop): `ap stop <run>` stops an active run.
// spec(ap stop): `ap stop` returns once the VM has stopped.
// spec(ap stop): On success, it prints nothing and exits 0.
// spec(ap stop): If the harness exits after `SIGTERM`, the run's `ap run` exits with the harness's status.
// spec(ap stop): On a finished run, `ap stop` does nothing and exits 0.
// spec(Commands): When the agent or the run that a command acts on doesn't exist, the command says so on standard error.
// spec(Commands): It exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap mcp`, or `ap inspect --network`, and with status 1 if it is any other.
#[test]
fn ap_stop_sends_the_harness_sigterm_and_returns_once_the_vm_has_stopped() {
    let scratch = scratch("stop");
    scratch.build("sleepy", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));

    // A headless harness. The fake one ends by `SIGTERM`, so its status is
    // 128 + 15.
    let (mut run, name) = start_headless(&scratch, "sleepy");
    let vm = run_process(run.0.id());
    let network = network_process(run.0.id());
    // An `ap stop` that can't reach the run doesn't say it stopped.
    let found = scratch.home.join(".local/share/ap/runtime");
    let hidden = found.with_file_name("hidden");
    fs::rename(&found, &hidden).unwrap();
    let unreached = scratch.ap(&["stop", &name]);
    fs::rename(&hidden, &found).unwrap();
    assert_eq!(unreached.status.code(), Some(1), "{unreached:?}");
    assert!(running(vm), "{unreached:?}");
    // One without the run's `XDG_RUNTIME_DIR` reaches it.
    let mut stop = scratch.command(&["stop", &name]);
    printed(&stop.env_remove("XDG_RUNTIME_DIR").output().unwrap(), "");
    // The VM lives in the run process, which has ended by now.
    ended(&[vm], Instant::now(), "the VM outlived ap stop");
    let status = wait_within(&mut run, Duration::from_secs(10));
    assert_eq!(status.code(), Some(128 + 15), "{status:?}");
    // It reads the end of its link as soon as the run process exits.
    let deadline = Instant::now() + Duration::from_secs(5);
    ended(&[network], deadline, "the network process outlived ap stop");
    assert_eq!(scratch.ps(), Vec::<String>::new());

    printed(&scratch.ap(&["stop", &name]), "");
    let missing = scratch.ap(&["stop", "nosuchrn"]);
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");
    assert!(missing.stdout.is_empty(), "{missing:?}");
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("no run is named nosuchrn"), "{stderr}");

    // A harness in a terminal.
    scratch.build("open", &fake(""));
    let mut open = Interactive::start(&scratch, &["open"], size(24, 80));
    open.wait_for_report();
    let rows = scratch.ps();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let name = rows[0].split_whitespace().next().unwrap().to_owned();
    printed(&scratch.ap(&["stop", &name]), "");
    assert_eq!(open.exit_status().code(), Some(128 + 15));
}

// spec(ap stop): It sends the harness `SIGTERM`, and powers the VM off if the harness hasn't exited 10 seconds later.
// spec(ap stop): If `ap stop` powers the VM off, `ap run` exits with status 137.
#[test]
fn ap_stop_powers_the_vm_off_when_the_harness_ignores_sigterm() {
    let scratch = scratch("stubborn");
    scratch.build(
        "stubborn",
        &fake("ENV FAKE_HARNESS_SLEEP 300\nENV FAKE_HARNESS_IGNORE_TERM 1\n"),
    );
    let (mut run, name) = start_headless(&scratch, "stubborn");
    let vm = run_process(run.0.id());
    let started = Instant::now();
    let stop = thread::scope(|scope| {
        let stop = scope.spawn(|| scratch.ap(&["stop", &name]));
        // The run takes commands until the VM is off.
        stop_reached(run.0.id());
        printed(&scratch.exec(&name, &["echo", "still"], b""), "still\n");
        stop.join().unwrap()
    });
    printed(&stop, "");
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(10), "{took:?}");
    assert!(took < Duration::from_secs(20), "{took:?}");
    ended(&[vm], Instant::now(), "the VM outlived ap stop");
    let status = wait_within(&mut run, Duration::from_secs(10));
    assert_eq!(status.code(), Some(137), "{status:?}");
    assert_eq!(scratch.ps(), Vec::<String>::new());
    assert_eq!(scratch.status_of(&name).as_deref(), Some("exited 137"));
}

/// Builds an agent named `endless`, whose harness ignores `SIGTERM`, and
/// writes without end once it takes the prompt `mcp endless`.
fn build_endless(scratch: &Scratch) {
    let source = scratch.root.join("endless/mcp");
    fs::create_dir_all(&source).unwrap();
    let servers = r#"{"mcpServers":{"endless":{"command":"yes"}}}"#;
    fs::write(source.join(".mcp.json"), servers).unwrap();
    let more = "MCP ./mcp\nENV FAKE_HARNESS_IGNORE_TERM 1\n";
    scratch.build("endless", &fake(more));
}

/// Runs `ap stop` on the run `name` of `ap_run`, once nothing reads what `ap
/// run` writes, and each process that passes the harness's endless output on
/// waits for the next. Fails unless the VM is off once `ap stop` returns, and
/// `ap run` exits because of it.
#[track_caller]
fn stops_unread(scratch: &Scratch, name: &str, ap_run: &mut Started) {
    let vm = run_process(ap_run.0.id());
    let deadline = Instant::now() + SHOWN_WITHIN;
    while !held_back(ap_run.0.id(), ap_run.0.id()) {
        assert!(Instant::now() < deadline, "the output never filled up");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
    stopped_unread(scratch, name, ap_run, vm, 137);
}

/// Runs `ap stop` on the run `name` of `ap_run`, whose output nothing reads.
/// Fails unless the VM, in the process `vm`, is off once `ap stop` returns,
/// and `ap run` exits with `status`.
#[track_caller]
fn stopped_unread(scratch: &Scratch, name: &str, ap_run: &mut Started, vm: u32, status: i32) {
    let mut stop = Started(scratch.command(&["stop", name]).spawn().unwrap());
    let stopped = wait_within(&mut stop, SHOWN_WITHIN);
    assert_eq!(stopped.code(), Some(0), "{stopped:?}");
    ended(&[vm], Instant::now(), "the VM outlived ap stop");
    let exited = wait_within(ap_run, SHOWN_WITHIN);
    assert_eq!(exited.code(), Some(status), "{exited:?}");
    let listed = scratch.status_of(name);
    assert_eq!(listed, Some(format!("exited {status}")));
}

/// How much [`STEPPED_SERVER`] prints at a time. Even in writes of 1 KiB, that
/// is half as many as can wait before the VM holds the harness back.
const STEP: usize = 8192;

/// Prints [`STEP`] bytes, and then makes `/out/<n>`, each time that there is
/// a file `/out/go<n>`, with `<n>` from 1. It looks seldom enough for every
/// thread on the way to sleep in between.
const STEPPED_SERVER: &str = "#!/bin/sh\nn=1\nwhile :; do\n\
    until test -e /out/go$n; do sleep 0.1; done\n\
    head -c 8192 /dev/zero | tr '\\0' x\n\
    : >/out/$n\nn=$((n + 1))\ndone\n";

// The harness writes just more than `ap run` and its sockets take, so the run
// process holds the rest when the harness exits, and the VM isn't held back.
// spec(ap stop): If the harness exits after `SIGTERM`, the run's `ap run` exits with the harness's status.
#[test]
fn ap_stop_keeps_the_harness_s_status_while_nothing_reads_its_output() {
    let scratch = scratch("stop-unread-status");
    let source = scratch.root.join("stepped/mcp");
    let out = scratch.root.join("stepped/out");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&out).unwrap();
    let servers = r#"{"mcpServers":{"stepped":{"command":"./server.sh"}}}"#;
    fs::write(source.join(".mcp.json"), servers).unwrap();
    fs::write(source.join("server.sh"), STEPPED_SERVER).unwrap();
    fs::set_permissions(source.join("server.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    scratch.build("stepped", &fake("MCP ./mcp\nSHARE ./out /out rw\n"));
    let mut command = run_command(&scratch, "stepped", "mcp stepped", &[]);
    let mut run = Run::start(&scratch, &mut command);
    let ap_run = run.process.0.id();
    let vm = run_process(ap_run);

    // Each step ends once all that it printed has got as far as it can, so
    // none prints more than the last one needed to.
    let mut step = 0;
    // The run process's standard input is its socket to `ap run`.
    while !(blocked_in_write(ap_run, libc::STDOUT_FILENO)
        && blocked_in_write(vm, libc::STDIN_FILENO))
    {
        step += 1;
        let deadline = Instant::now() + SHOWN_WITHIN;
        fs::write(out.join(format!("go{step}")), "").unwrap();
        while !out.join(step.to_string()).exists() || !settled(&on_the_way(ap_run, vm)) {
            assert!(Instant::now() < deadline, "step {step} never ended");
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(10));
        }
    }
    let name = run.name.clone();
    stopped_unread(&scratch, &name, &mut run.process, vm, 128 + 15);
    let logged = scratch.ap(&["logs", &name]).stdout.len();
    assert_eq!(logged, run.report.len() + step * STEP);
}

// spec(ap stop): `ap stop` returns once the VM has stopped.
// spec(ap stop): If a write of the run's output blocks `ap run` for a second after that, `ap run` leaves the rest out, and exits.
// spec(ap stop): `ap logs` still prints it.
#[test]
fn ap_stop_returns_while_nothing_reads_a_headless_run_s_output() {
    let scratch = scratch("stop-unread-pipe");
    build_endless(&scratch);
    let mut command = run_command(&scratch, "endless", "mcp endless", &[]);
    let mut run = Run::start(&scratch, &mut command);
    let name = run.name.clone();
    stops_unread(&scratch, &name, &mut run.process);

    let mut shown = run.report.clone();
    run.stdout.read_to_string(&mut shown).unwrap();
    let logs = scratch.ap(&["logs", &name]);
    let logged = String::from_utf8(logs.stdout).unwrap();
    assert!(logged.starts_with(&shown), "{}", run.report);
    let (logged, shown) = (logged.len(), shown.len());
    assert!(logged > shown, "logged {logged} bytes, and showed {shown}");
}

// spec(ap stop): `ap stop` returns once the VM has stopped.
// spec(ap stop): If a write of the run's output blocks `ap run` for a second after that, `ap run` leaves the rest out, and exits.
#[test]
fn ap_stop_returns_while_nothing_reads_an_interactive_run_s_terminal() {
    let scratch = scratch("stop-unread-terminal");
    build_endless(&scratch);
    let mut run = Interactive::start(&scratch, &["endless"], size(24, 80));
    run.wait_for_report();
    let name = only_run(&scratch);
    run.type_line("mcp endless");
    run.wait_for("y\r\ny\r\n");
    run.stop_reading();
    stops_unread(&scratch, &name, &mut run.run);
    assert!(!run.raw());
}

// Code that a guest got running in the VMM can write to any descriptor the
// run process holds, so it holds the run's record only to read, and the run
// still records its status.
#[test]
fn the_run_process_holds_the_run_s_record_only_to_read() {
    let scratch = scratch("record");
    scratch.build("sleepy", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let (mut run, name) = start_headless(&scratch, "sleepy");
    let vm = run_process(run.0.id());
    let record = scratch.home.join(".local/share/ap/runs").join(&name);
    let record = fs::canonicalize(record).unwrap();
    let mut held = Vec::new();
    for entry in fs::read_dir(format!("/proc/{vm}/fd")).unwrap() {
        let fd = entry.unwrap().file_name().into_string().unwrap();
        if fs::read_link(format!("/proc/{vm}/fd/{fd}")).is_ok_and(|target| target == record) {
            let info = fs::read_to_string(format!("/proc/{vm}/fdinfo/{fd}")).unwrap();
            let flags = info.lines().find_map(|line| line.strip_prefix("flags:"));
            let flags = c_int::from_str_radix(flags.unwrap().trim(), 8).unwrap();
            held.push((fd, flags & libc::O_ACCMODE));
        }
    }
    // The copy that `ap run` locked keeps the run active.
    assert!(!held.is_empty(), "{record:?}");
    for (fd, mode) in &held {
        assert_eq!(*mode, libc::O_RDONLY, "descriptor {fd}: {held:?}");
    }
    printed(&scratch.ap(&["stop", &name]), "");
    let status = wait_within(&mut run, Duration::from_secs(10));
    assert_eq!(status.code(), Some(128 + 15), "{status:?}");
    assert_eq!(scratch.status_of(&name).as_deref(), Some("exited 143"));
}

// spec(Run): **Suspended.** While job control suspends `ap run`, the whole run is paused: the harness and its VM, its shares, and its network.
#[test]
fn job_control_pauses_the_whole_run_until_ap_run_resumes() {
    let scratch = scratch("paused");
    let out = scratch.root.join("paused/out");
    fs::create_dir_all(&out).unwrap();
    scratch.build(
        "paused",
        &fake("SHARE ./out /out rw\nENV FAKE_HARNESS_SLEEP 300\n"),
    );
    let (run, name) = start_job(&scratch, "paused");
    let job = Job(run.0.id());
    let processes = the_run(run.0.id());
    for program in ["ap-run-process", "ap-network", "ap-share-server"] {
        assert!(
            (processes.iter()).any(|pid| command_line(*pid).starts_with(program)),
            "no {program} in {processes:?}"
        );
    }

    // As Ctrl-Z does.
    job.signal("-TSTP");
    paused_within(&processes, Duration::from_secs(10));

    // As `fg` does.
    job.signal("-CONT");
    let output = exec_within(
        &scratch,
        &name,
        &[
            "sh",
            "-c",
            "echo on > /out/resumed && timeout 30 getent ahostsv4 example.com; echo $?",
        ],
    );
    // `NETWORK -` allows no name, so the network process says it doesn't
    // exist.
    printed(&output, "2\n");
    assert_eq!(fs::read_to_string(out.join("resumed")).unwrap(), "on\n");
    drop(job);
}

// spec(ap stop): If the run's `ap run` is suspended, `ap stop` resumes it.
// spec(ap stop): It resumes nothing else in the job of that `ap run`.
#[test]
fn ap_stop_resumes_a_suspended_ap_run_and_stops_the_run() {
    let scratch = scratch("suspended");
    // The harness ignores `SIGTERM`, so the run takes 10 seconds to end once
    // `ap stop` reaches it, and its network and its copy-on-write share must
    // work meanwhile.
    let source = scratch.root.join("stubborn/src/dir");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("old"), "old\n").unwrap();
    scratch.build(
        "stubborn",
        &fake("SHARE ./src /src\nENV FAKE_HARNESS_SLEEP 300\nENV FAKE_HARNESS_IGNORE_TERM 1\n"),
    );
    let (mut run, name) = start_job(&scratch, "stubborn");
    let job = Job(run.0.id());
    let processes = the_run(run.0.id());
    let vm = run_process(run.0.id());
    // Another part of the job, as `less` is in `ap run ... | less`.
    let other = Started(
        Command::new("sleep")
            .arg(TIMEOUT.as_secs().to_string())
            .process_group(run.0.id() as i32)
            .spawn()
            .unwrap(),
    );

    // As Ctrl-Z does. The run's socket is served by `ap run`.
    job.signal("-TSTP");
    paused_within(
        &[&processes[..], &[other.0.id()]].concat(),
        Duration::from_secs(10),
    );
    let mut stop = Started(
        Command::new(guest_binary::ap())
            .args(["stop", &name])
            .env_clear()
            .env("HOME", &scratch.home)
            .env("XDG_RUNTIME_DIR", &scratch.runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    stop_reached(run.0.id());
    // Then `ap run` resumes the run's other processes.
    let others = &processes[1..];
    let deadline = Instant::now() + Duration::from_secs(10);
    while others.iter().any(|pid| stopped(*pid)) {
        assert!(Instant::now() < deadline, "ap run didn't resume the run");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
    // Job control suspends them again, as a thread of `ap run` that found
    // `SIGTTOU` not yet ignored, and so set out to stop its job, can.
    job.signal("-TTOU");
    let output = exec_within(
        &scratch,
        &name,
        &[
            "sh",
            "-c",
            "timeout 5 getent ahostsv4 example.com; echo $?; touch -d @0 /src/dir/old && echo touched",
        ],
    );
    printed(&output, "2\ntouched\n");
    let status = wait_within(&mut stop, Duration::from_secs(30));
    let (mut stdout, mut stderr) = (stop.0.stdout.take().unwrap(), stop.0.stderr.take().unwrap());
    let mut printed = String::new();
    stdout.read_to_string(&mut printed).unwrap();
    stderr.read_to_string(&mut printed).unwrap();
    assert_eq!(status.code(), Some(0), "{printed}");
    assert_eq!(printed, "", "{status:?}");
    ended(&[vm], Instant::now(), "the VM outlived ap stop");
    let status = wait_within(&mut run, Duration::from_secs(10));
    assert_eq!(status.code(), Some(137), "{status:?}");
    assert_eq!(scratch.ps(), Vec::<String>::new());
    // `ap stop` resumed the run, and nothing else in its job.
    assert!(
        paused(&[other.0.id()]),
        "ap stop resumed the rest of the job"
    );
    drop(job);
}

/// Ctrl-C in a headless run's terminal, and the terminal's other keys and
/// its hangup, reach each process in the job of `ap run`. They end `ap run`,
/// and the run with it, but nothing else ends by them: the run's other
/// processes go on until their part of the run is done.
#[test]
fn the_terminals_signals_end_no_process_of_the_run_but_ap_run() {
    let scratch = scratch("interrupted");
    let out = scratch.root.join("interrupted/out");
    fs::create_dir_all(&out).unwrap();
    fs::create_dir_all(scratch.root.join("interrupted/src")).unwrap();
    scratch.build(
        "interrupted",
        &fake("SHARE ./out /out rw\nSHARE ./src /src\nENV FAKE_HARNESS_SLEEP 300\n"),
    );
    let (run, name) = start_job(&scratch, "interrupted");
    // What the terminal's keys reach but `ap run` itself, which they end.
    let reached: Vec<u32> = (the_run(run.0.id()).into_iter())
        .filter(|pid| *pid != run.0.id())
        .filter(|pid| stat(*pid, 2) == Some(run.0.id().to_string()))
        .collect();
    for program in ["ap-run-process", "ap-network"] {
        let found = reached
            .iter()
            .filter(|pid| command_line(**pid).starts_with(program));
        assert_eq!(found.count(), 1, "{program} in {reached:?}");
    }
    // One for the `rw` share, and one for the copy-on-write share.
    let servers = (reached.iter()).filter(|pid| command_line(**pid).starts_with("ap-share-server"));
    assert_eq!(servers.count(), 2, "{reached:?}");

    // As Ctrl-C, Ctrl-\, and a closed terminal do.
    for name in ["-INT", "-QUIT", "-HUP"] {
        for pid in &reached {
            signal(name, pid);
        }
    }
    let output = exec_within(
        &scratch,
        &name,
        &[
            "sh",
            "-c",
            "echo on > /out/after && touch /src/after && timeout 5 getent ahostsv4 example.com; echo $?",
        ],
    );
    // `NETWORK -` allows no name, so the network process says it doesn't
    // exist.
    printed(&output, "2\n");
    assert_eq!(fs::read_to_string(out.join("after")).unwrap(), "on\n");
    let gone: Vec<String> = (reached.iter())
        .filter(|pid| !running(**pid))
        .map(|pid| command_line(*pid))
        .collect();
    assert_eq!(gone, Vec::<String>::new());
}

/// The job that `ap run` leads in a process group of its own, as a shell's
/// job control sees it. It resumes the job when it drops, so that a failed
/// test leaves no part of the run stopped.
struct Job(u32);

impl Job {
    /// Sends `signal` to every process in the job.
    fn signal(&self, name: &str) {
        signal(name, format!("-{}", self.0));
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // The job may have ended.
        let _ = Command::new("kill")
            .args(["-CONT", "--", &format!("-{}", self.0)])
            .stderr(Stdio::null())
            .status();
    }
}

/// `ap run` and the processes of the run it serves: each one it started
/// but the cleanup process, which only removes what the run leaves once it
/// has ended.
fn the_run(ap_run: u32) -> Vec<u32> {
    let started = descendants(ap_run).into_iter();
    let run = started.filter(|pid| !command_line(*pid).starts_with("ap-run-cleanup"));
    [ap_run].into_iter().chain(run).collect()
}

/// Whether each of `processes` is paused: every thread of each is stopped.
/// One that has ended, or that waits to be reaped, has stopped too.
fn paused(processes: &[u32]) -> bool {
    processes.iter().all(|pid| stopped(*pid))
}

/// Fails unless each of `processes` is [`paused`] within `limit`.
#[track_caller]
fn paused_within(processes: &[u32], limit: Duration) {
    let deadline = Instant::now() + limit;
    while !paused(processes) {
        assert!(
            Instant::now() < deadline,
            "the run didn't pause: {}",
            (processes.iter())
                .map(|pid| format!("{} {:?}", command_line(*pid), stat(*pid, 0)))
                .collect::<Vec<_>>()
                .join(", ")
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

// spec(ap stop): If the run's `ap run` is suspended, `ap stop` resumes it.
// spec(ap stop): Once `ap stop` has reached the run, its `ap run` no longer waits to be in the foreground of its terminal.
// spec(ap stop): An interactive run that `ap stop` reaches before its `ap run` has set your terminal's modes leaves them as they are.
#[test]
fn ap_stop_stops_a_run_whose_ap_run_its_terminal_suspends_again() {
    let scratch = scratch("background");
    scratch.build("open", &fake(""));
    let (_controller, terminal) = open_terminal(size(24, 80)).unwrap();
    // Raw mode can't be set from the background, so `ap run` stops on
    // `SIGTTOU`, and the whole run with it, and again each time it resumes.
    let shell = as_job(&scratch, &terminal, "", "");
    let deadline = Instant::now() + SHOWN_WITHIN;
    let (run, rows) = loop {
        let found = ap_runs(&shell);
        // `ap run` starts every process of the run before it stops, and the
        // run is listed once `ap run` locks its record.
        if let [run] = found[..]
            && paused(&the_run(run))
            && let rows = scratch.ps()
            && rows.len() == 1
        {
            break (run, rows);
        }
        assert!(Instant::now() < deadline, "the run didn't pause: {found:?}");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    };
    let vm = run_process(run);
    let name = rows[0].split_whitespace().next().unwrap().to_owned();
    // Modes of the shell's, which `ap run` mustn't change from where it is.
    stty(&terminal, &["-echo"]);
    let modes = stty(&terminal, &["-g"]);

    let mut stop = Started(
        Command::new(guest_binary::ap())
            .args(["stop", &name])
            .env_clear()
            .env("HOME", &scratch.home)
            .env("XDG_RUNTIME_DIR", &scratch.runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // `ap run` ends in the background, where job control suspended it until
    // the stop, and the harness ends on `SIGTERM`.
    let status = wait_within(&mut stop, Duration::from_secs(30));
    let (mut stdout, mut stderr) = (stop.0.stdout.take().unwrap(), stop.0.stderr.take().unwrap());
    let mut printed = String::new();
    stdout.read_to_string(&mut printed).unwrap();
    stderr.read_to_string(&mut printed).unwrap();
    assert_eq!(status.code(), Some(0), "{printed}");
    assert_eq!(printed, "", "{status:?}");
    ended(&[vm], Instant::now(), "the VM outlived ap stop");
    // `ap stop` returns when `ap run` hangs up, as it exits, and the last of
    // its threads can still be ending then.
    let deadline = Instant::now() + Duration::from_secs(5);
    ended(&[run], deadline, "ap run outlived ap stop");
    assert_eq!(scratch.ps(), Vec::<String>::new());
    assert_eq!(scratch.status_of(&name).as_deref(), Some("exited 143"));
    assert_eq!(stty(&terminal, &["-g"]), modes);
}

/// The `ap run` processes that `shell` started.
fn ap_runs(shell: &Started) -> Vec<u32> {
    let mut program = guest_binary::ap().as_os_str().as_encoded_bytes().to_vec();
    program.extend_from_slice(b"\0run\0");
    all_started_as(shell.0.id(), &program)
}

// spec(ap stop): An interactive run that `ap stop` reaches leaves your terminal's modes as they are if it ends while its `ap run` is in the background of your terminal.
#[test]
fn ap_stop_leaves_the_shells_modes_when_it_stops_a_run_from_the_background() {
    let scratch = scratch("stopped-job");
    scratch.build("open", &fake(""));
    let (_controller, terminal) = open_terminal(size(24, 80)).unwrap();
    let before = stty(&terminal, &["-g"]);
    // Once the job stops, the shell has the terminal back, and sets modes
    // of its own.
    let changed = scratch.home.join("changed");
    let shell = as_job(
        &scratch,
        &terminal,
        "",
        "fg; stty sane -echo; : > \"$HOME/changed\"",
    );
    let deadline = Instant::now() + SHOWN_WITHIN;
    let (run, rows) = loop {
        // In the foreground, `ap run` sets raw mode after the run is listed.
        if let [run] = ap_runs(&shell)[..]
            && stty(&terminal, &["-g"]) != before
            && let rows = scratch.ps()
            && rows.len() == 1
        {
            break (run, rows);
        }
        assert!(Instant::now() < deadline, "the run didn't start");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    };
    let vm = run_process(run);
    let name = rows[0].split_whitespace().next().unwrap().to_owned();
    // As Ctrl-Z would, if raw mode let it.
    let job = stat(run, 2).unwrap();
    signal("-STOP", format!("-{job}"));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !changed.exists() {
        assert!(
            Instant::now() < deadline,
            "the shell didn't change the modes"
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
    let modes = stty(&terminal, &["-g"]);
    assert_ne!(modes, before);

    printed(&scratch.ap(&["stop", &name]), "");
    ended(&[vm], Instant::now(), "the VM outlived ap stop");
    let deadline = Instant::now() + Duration::from_secs(10);
    ended(&[run], deadline, "ap run outlived ap stop");
    assert_eq!(stty(&terminal, &["-g"]), modes);
}

/// Field `index` of `/proc/<pid>/stat`, after its command, where 0 is its
/// state and 2 its process group, while the process `pid` exists.
fn stat(pid: u32, index: usize) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = stat.rsplit_once(") ")?.1;
    Some(after.split(' ').nth(index)?.to_owned())
}

/// Starts `ap run open` as a job in the background of `terminal`, as `ap run
/// open &` would from a shell with job control, as yours is, through
/// `wrapper`, a command that runs the rest. The shell runs `then` next, such
/// as `fg`, which brings the job to the foreground until it stops or ends.
/// Once the shell gets `SIGTERM`, as from its guard, or `SIGHUP`, as when the
/// terminal closes, it kills the run's process group, and waits for it.
fn as_job(scratch: &Scratch, terminal: &File, wrapper: &str, then: &str) -> Started {
    let timeout = TIMEOUT.as_secs();
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(format!(
            "set -m
            timeout -k 10 {timeout} {wrapper} \"$0\" run open &
            run=$!
            trap 'kill -KILL -$run $sleeper; wait $run; exit 0' TERM HUP
            {then}
            sleep {timeout} &
            sleeper=$!
            wait $sleeper"
        ))
        .arg(guest_binary::ap())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", &scratch.home)
        .env("XDG_RUNTIME_DIR", &scratch.runtime)
        .stdin(terminal.try_clone().unwrap())
        .stdout(terminal.try_clone().unwrap())
        .stderr(terminal.try_clone().unwrap());
    // SAFETY: `take_terminal` only makes system calls.
    unsafe { command.pre_exec(take_terminal) };
    Started(command.spawn().unwrap())
}

/// An interactive `ap run` that starts in the background of its terminal
/// with `SIGTTOU` and `SIGTTIN` ignored isn't held by job control, so it
/// goes on there, as it did before it waited for the foreground.
#[test]
fn an_interactive_run_that_ignores_job_control_goes_on_in_the_background() {
    let scratch = scratch("ignoring");
    scratch.build("open", &fake(""));
    let (controller, terminal) = open_terminal(size(24, 80)).unwrap();
    // `timeout` gives its command the default actions for both, so they
    // are ignored after it.
    let ignoring = "sh -c 'trap \"\" TTOU TTIN; exec \"$@\"' sh";
    let _shell = as_job(&scratch, &terminal, ignoring, "");
    let held = Arc::new(Mutex::new(Vec::new()));
    let screen = Arc::clone(&held);
    let (stopped, stop_reading) = io::pipe().unwrap();
    let mut side = controller;
    let reader = thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(false) = program_has_ended(side.as_fd(), stopped.as_fd()) {
            match side.read(&mut buffer) {
                Ok(count @ 1..) => screen.lock().unwrap().extend_from_slice(&buffer[..count]),
                _ => return,
            }
        }
    });
    let deadline = Instant::now() + SHOWN_WITHIN;
    while !shown(&String::from_utf8_lossy(&held.lock().unwrap())) {
        assert!(
            Instant::now() < deadline,
            "the harness never showed: {:?}",
            String::from_utf8_lossy(&held.lock().unwrap())
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
    drop(stop_reading);
    reader.join().unwrap();
}

/// Runs `stty` with `args` on `terminal`, from outside its session, and
/// returns what it printed.
fn stty(terminal: &File, args: &[&str]) -> String {
    let output = Command::new("stty")
        .args(args)
        .stdin(terminal.try_clone().unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Waits until `ap stop` has reached the run that `ap_run` serves, which
/// ignores job control from then on.
#[track_caller]
fn stop_reached(ap_run: u32) {
    let deadline = Instant::now() + SHOWN_WITHIN;
    while !ignores_job_control(ap_run) {
        assert!(Instant::now() < deadline, "the stop didn't reach ap run");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

/// Whether `pid` ignores its terminal's job control, as `ap run` does once
/// `ap stop` has reached it: both `SIGTTOU` and `SIGTTIN`.
fn ignores_job_control(pid: u32) -> bool {
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return false;
    };
    let both = 1u64 << (libc::SIGTTOU - 1) | 1u64 << (libc::SIGTTIN - 1);
    status
        .lines()
        .find_map(|line| line.strip_prefix("SigIgn:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .is_some_and(|ignored| ignored & both == both)
}

unsafe extern "C" {
    fn recv(fd: c_int, buffer: *mut c_void, length: usize, flags: c_int) -> isize;
    fn send(fd: c_int, buffer: *const c_void, length: usize, flags: c_int) -> isize;
    fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
}

/// Sends `signal` to `target`, a process this test started, or the group
/// it leads as `-<id>`.
fn signal(signal: &str, target: impl std::fmt::Display) {
    let target = target.to_string();
    let status = Command::new("kill")
        .args([signal, "--", &target])
        .status()
        .unwrap();
    assert!(status.success(), "kill {signal} -- {target}");
}

// spec(ap ps): A run that has ended shows `exited ?` until its `ap run` records the exit status.
#[test]
fn a_run_whose_run_process_ended_is_not_listed_while_ap_run_is_stopped() {
    let scratch = scratch("stopped");
    let out = scratch.root.join("brief/out");
    fs::create_dir_all(&out).unwrap();
    scratch.build("brief", &fake("SHARE ./out /out rw\n"));
    let mut run = Started(
        Command::new(guest_binary::ap())
            .args(["run", "brief", "-p", "await /out/end"])
            .env_clear()
            .env("HOME", &scratch.home)
            .env("XDG_RUNTIME_DIR", &scratch.runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stdout = BufReader::new(run.0.stdout.take().unwrap());
    let mut report = String::new();
    stdout.read_line(&mut report).unwrap();
    let name = only_run(&scratch);

    // `ap run` alone, while the harness finishes, which job control
    // wouldn't let it do.
    signal("-STOP", run.0.id());
    let processes = descendants(run.0.id());
    // The cleanup process, the run process, the network process, and the
    // share server.
    assert_eq!(processes.len(), 4, "{processes:?}");
    let vm = run_process(run.0.id());
    let network = network_process(run.0.id());
    // The harness ends once there is a file at `/out/end`. The share server
    // is a process of its own, so it answers while `ap run` is stopped.
    fs::write(out.join("end"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    ended(&[vm], deadline, "the run process didn't end");
    // A run that ends stops its network process, even while `ap run` can't.
    ended(&[network], deadline, "the network process outlived the run");
    assert_eq!(scratch.ps(), Vec::<String>::new());
    // The run has ended, and its `ap run` can't record the status yet.
    assert_eq!(scratch.status_of(&name).as_deref(), Some("exited ?"));

    signal("-CONT", run.0.id());
    assert_eq!(run.0.wait().unwrap().code(), Some(STATUS));
    let exited = format!("exited {STATUS}");
    assert_eq!(scratch.status_of(&name).as_deref(), Some(&*exited));
}

// spec(ap trace): When a run has ended and its `ap run` still has to write the end of the transcript, `ap trace` and `ap trace --json` also say nothing about a last message that isn't whole yet.
#[test]
fn trace_says_nothing_of_a_message_that_an_ended_run_s_ap_run_still_writes() {
    let scratch = scratch("trace-last-write");
    let out = scratch.root.join("brief/out");
    fs::create_dir_all(&out).unwrap();
    scratch.build("brief", &fake("SHARE ./out /out rw\n"));
    // The harness keeps the turn once it says something.
    let prompt = "await /out/end\ntext done";
    let mut command = run_command(&scratch, "brief", prompt, &[]);
    let mut run = Run::start(&scratch, &mut command);
    let ap_run = run.process.0.id();

    // The run ends before `ap run` writes its turn.
    let held = Stop::new(ap_run);
    let vm = run_process(ap_run);
    fs::write(out.join("end"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    ended(&[vm], deadline, "the run process didn't end");
    assert_eq!(scratch.ps(), Vec::<String>::new());

    // Part of a message, as a write that is still going on leaves it.
    let path = scratch.home.join(".local/share/ap/transcripts");
    let mut transcript = (File::options().append(true))
        .open(path.join(&run.name))
        .unwrap();
    transcript.write_all(br#"{"jsonrpc":"2.0","#).unwrap();
    let totals = "run: - in, - out, - total, cost -\n";
    printed(&scratch.ap(&["trace", &run.name]), totals);
    printed(&scratch.ap(&["trace", "--json", &run.name]), "");
    transcript.set_len(0).unwrap();

    drop(held);
    assert_eq!(run.process.0.wait().unwrap().code(), Some(STATUS));
    printed(
        &scratch.ap(&["trace", &run.name]),
        &format!(
            "> await /out/end\n> text done\ndone\n\
             turn: - in, - out, - total, model -\n{totals}"
        ),
    );
}

/// The kernel gives an error, and doesn't suspend, a process that sets the
/// modes of its terminal from the background once nothing in its session is
/// left to resume it. So `ap run` gives up on a run that has its log.
// spec(ap ps): It adds each run's status: `running`, or `exited` and the run's exit status.
#[test]
fn a_run_that_can_t_set_up_your_terminal_records_its_exit_status() {
    let scratch = scratch("orphaned");
    scratch.build("open", &fake(""));
    let (_controller, terminal) = open_terminal(size(24, 80)).unwrap();
    // `ap run` starts once the shell that started the job has ended.
    // `--foreground` leaves it in the job's process group.
    let timeout = TIMEOUT.as_secs();
    let job = format!(
        "while kill -0 $2 2>/dev/null; do sleep 0.01; done
        timeout --foreground -k 10 {timeout} \"$1\" run open 2>said
        echo $? >status"
    );
    fs::write(scratch.root.join("job"), job).unwrap();
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(format!(
            "sh -c 'set -m; sh job \"$0\" $$ &' \"$0\"
            exec sleep {timeout}"
        ))
        .arg(guest_binary::ap())
        .current_dir(&scratch.root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", &scratch.home)
        .env("XDG_RUNTIME_DIR", &scratch.runtime)
        .stdin(terminal.try_clone().unwrap())
        .stdout(terminal.try_clone().unwrap())
        .stderr(terminal.try_clone().unwrap());
    // SAFETY: `take_terminal` only makes system calls.
    unsafe { command.pre_exec(take_terminal) };
    // The terminal's session lasts as long as this shell.
    let _shell = Started(command.spawn().unwrap());
    let read = |name| fs::read_to_string(scratch.root.join(name)).unwrap_or_default();
    wait_until(|| read("status").ends_with('\n'), "`ap run` didn't end");
    let said = read("said");
    assert_eq!(read("status"), format!("{FAILED}\n"), "{said}");
    assert!(said.contains("can't set up your terminal"), "{said}");

    // The run is active until its run process has ended too.
    let statuses = || -> Vec<String> {
        let runs = scratch.ps_all();
        runs.iter().map(|run| run[3..].join(" ")).collect()
    };
    wait_until(|| statuses() != ["running"], "the run process didn't end");
    assert_eq!(statuses(), ["exited 125"]);
}

/// Fails unless `output` is a success that printed `stdout` and nothing on
/// standard error.
fn printed(output: &Output, stdout: &str) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        stdout,
        "{output:?}"
    );
    assert!(output.stderr.is_empty(), "{output:?}");
}

/// Runs `ap exec` in the run `name` with a terminal of this size on both
/// standard input and standard output, and returns its status and what the
/// terminal showed.
fn exec_in_terminal(scratch: &Scratch, name: &str, args: &[&str], size: Size) -> (i32, String) {
    let (mut controller, terminal) = open_terminal(size).unwrap();
    let mut command = scratch.exec_command(name, args);
    command
        .stdin(terminal.try_clone().unwrap())
        .stdout(terminal.try_clone().unwrap())
        .stderr(terminal);
    // SAFETY: `take_terminal` only makes system calls.
    unsafe { command.pre_exec(take_terminal) };
    let mut child = Started(command.spawn().unwrap());
    // The terminal ends with `ap exec`'s last use of it.
    drop(command);
    let shown = thread::spawn(move || {
        let mut shown = Vec::new();
        // Linux reports the other end closing as an error, and a read that
        // began before the last output can return it first. A second read
        // returns the rest.
        let _ = controller.read_to_end(&mut shown);
        let _ = controller.read_to_end(&mut shown);
        String::from_utf8_lossy(&shown).into_owned()
    });
    let status = child.0.wait().unwrap().code().unwrap();
    (status, shown.join().unwrap())
}

// spec(ap exec): `ap exec <run> <command> [<arg>...]` runs a command inside an active run, and exits with the command's status.
// spec(ap exec): The command runs directly, not through a shell, with the harness's user, environment, and working directory.
// spec(ap exec): Its standard input, output, and error are those of `ap exec`.
// spec(ap exec): When both standard input and standard output of `ap exec` are terminals, the command gets a terminal too.
// spec(ap exec): Its output isn't part of the run's log.
// spec(Run): **Memory.** Every run's VM boots with 512 MiB of memory.
#[test]
fn a_run_has_512_mib_of_memory() {
    let scratch = scratch("memory");
    scratch.build("roomy", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let mut run = Started(
        scratch
            .command(&["run", "roomy", "-p", PROMPT])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut log = BufReader::new(run.0.stdout.take().unwrap());
    let mut report = String::new();
    log.read_line(&mut report).unwrap();
    assert!(report.starts_with("{\"arguments\":"), "{report}");
    let rows = scratch.ps();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let name = rows[0].split_whitespace().next().unwrap().to_owned();

    let output = scratch.exec(&name, &["cat", "/proc/meminfo"], b"");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let meminfo = String::from_utf8(output.stdout).unwrap();
    let total: u64 = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.trim().strip_suffix(" kB"))
        .and_then(|kib| kib.trim().parse().ok())
        .unwrap_or_else(|| panic!("no MemTotal: {meminfo}"));
    // The kernel keeps some of the VM's memory for itself, which takes 18
    // MiB of it today.
    assert!(
        (480 * 1024..=512 * 1024).contains(&total),
        "MemTotal is {total} kB"
    );
}

// spec(Run): **Clock.** When a run starts, the guest's clock agrees with your host's, to within a second.
#[test]
fn the_guest_s_clock_agrees_with_the_host_s_when_a_run_starts() {
    let scratch = scratch("clock");
    scratch.build("timely", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let (_run, name) = start_headless(&scratch, "timely");

    // The guest reads its clock between these two reads of the host's, so a
    // slow machine only widens the window.
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let before = now();
    let output = scratch.exec(&name, &["date", "+%s.%N"], b"");
    let after = now();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let shown = String::from_utf8(output.stdout).unwrap();
    let (seconds, nanos) = shown
        .trim()
        .split_once('.')
        .unwrap_or_else(|| panic!("{shown}"));
    let guest = Duration::new(seconds.parse().unwrap(), nanos.parse().unwrap());
    let second = Duration::from_secs(1);
    assert!(
        before - second <= guest && guest <= after + second,
        "the guest's clock showed {guest:?} since 1970, and the host's {before:?} to {after:?}"
    );
}

// spec(ap exec): If the command isn't found, `ap exec` exits with status 127, and if it can't be run, with status 126.
// spec(Commands): `ap attach`, `ap exec`, and `ap mcp` do the same for a run that has finished.
// spec(ap exec): If the run ends while the command runs, `ap exec` exits with status 125.
// spec(Commands): If what reads the standard output or standard error of `ap attach` or `ap exec` goes away, the command exits with status 141 when the run, or the command that `ap exec` runs, next writes there.
// spec(ap exec): Once what reads `ap exec`'s output has gone away, `SIGPIPE` soon ends a command that goes on writing, unless it handles that.
// spec(Host requirements): The guest's CPU architecture always matches the host's.
#[test]
fn ap_exec_runs_a_command_beside_the_harness_as_the_harness_does() {
    let scratch = scratch("exec");
    scratch.build(
        "busy",
        &fake("ENV FAKE_HARNESS_SLEEP 300\nENV GREETING \"hello, $GREETED\"\nWORKDIR /tmp\n"),
    );
    let mut run = Started(
        scratch
            .command(&["run", "busy", "-p", PROMPT])
            .env("GREETED", "the host")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut log = BufReader::new(run.0.stdout.take().unwrap());
    let mut report = String::new();
    log.read_line(&mut report).unwrap();
    assert!(report.starts_with("{\"arguments\":"), "{report}");
    let rows = scratch.ps();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let name = rows[0].split_whitespace().next().unwrap().to_owned();

    // The harness's user, environment, and directory, and no shell to
    // expand what a shell would.
    printed(&scratch.exec(&name, &["id", "-un"], b""), "agent\n");
    printed(
        &scratch.exec(&name, &["uname", "-m"], b""),
        &format!("{}\n", std::env::consts::ARCH),
    );
    printed(
        &scratch.exec(&name, &["printenv", "GREETING", "HOME"], b""),
        "hello, the host\n/home/agent\n",
    );
    printed(&scratch.exec(&name, &["pwd"], b""), "/tmp\n");
    printed(
        &scratch.exec(&name, &["echo", "$GREETING", "*", "a;b"], b""),
        "$GREETING * a;b\n",
    );

    // Input, output, error, and status, with no terminal on pipes.
    let script = "cat; echo oops >&2; test -t 0 || test -t 1 || exit 3";
    let output = scratch.exec(&name, &["sh", "-c", script], b"typed\nlines");
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(output.stdout, b"typed\nlines", "{output:?}");
    assert_eq!(output.stderr, b"oops\n", "{output:?}");

    // A terminal on both ends gives the command one, of the same size.
    let script = "test -t 0 && test -t 1 && stty size";
    let (status, shown) = exec_in_terminal(&scratch, &name, &["sh", "-c", script], size(33, 101));
    assert_eq!(status, 0, "{shown:?}");
    assert!(shown.contains("33 101"), "{shown:?}");

    let missing = scratch.exec(&name, &["no-such-command"], b"");
    assert_eq!(missing.status.code(), Some(127), "{missing:?}");
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("no-such-command"), "{stderr}");
    let unrunnable = scratch.exec(&name, &["/etc/passwd"], b"");
    assert_eq!(unrunnable.status.code(), Some(126), "{unrunnable:?}");

    // An `ap exec` that goes away mid-command leaves the run as it was.
    let mut abandoned = Started(
        scratch
            .exec_command(&name, &["sh", "-c", "echo reading; cat"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut reading = String::new();
    BufReader::new(abandoned.0.stdout.take().unwrap())
        .read_line(&mut reading)
        .unwrap();
    assert_eq!(reading, "reading\n");
    // `timeout` passes the signal on to `ap exec`.
    signal("-TERM", abandoned.0.id());
    wait_within(&mut abandoned, Duration::from_secs(10));
    printed(&scratch.exec(&name, &["id", "-un"], b""), "agent\n");

    // Once the reader of `ap exec`'s output goes away, a command that goes on
    // writing ends too.
    let mut endless = Started(
        scratch
            .exec_command(&name, &["sh", "-c", "yes; echo $? >/tmp/ended"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut first = [0; 2];
    let mut reader = endless.0.stdout.take().unwrap();
    reader.read_exact(&mut first).unwrap();
    drop(reader);
    assert_eq!(&first, b"y\n");
    let status = wait_within(&mut endless, ANSWERED_WITHIN);
    assert_eq!(status.code(), Some(141), "{status:?}");
    let ended = "until test -s /tmp/ended; do sleep 0.1; done; cat /tmp/ended";
    printed(&exec_within(&scratch, &name, &["sh", "-c", ended]), "141\n");

    // So does one that waits between its writes, at the first of them after
    // `ap exec` has gone. `ap exec` goes at the second write. `tail` writes
    // nothing, and ends once nothing can read its output any more.
    let writes = "echo first; read -r _; echo second; tail -f /dev/null; echo third; exit 3";
    let script = format!("sh -c '{writes}'; echo $? >/tmp/waited");
    let mut waiting = Started(
        scratch
            .exec_command(&name, &["sh", "-c", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut first = String::new();
    let mut reader = BufReader::new(waiting.0.stdout.take().unwrap());
    reader.read_line(&mut first).unwrap();
    assert_eq!(first, "first\n");
    // A child that another test forks holds a copy of the read end until it
    // execs, and the second write would succeed while there is one. Only a
    // write end of the pipe tells when the last copy has gone.
    let pipe = format!("/proc/self/fd/{}", reader.get_ref().as_raw_fd());
    let writer = File::options().write(true).open(pipe).unwrap();
    drop(reader);
    wait_until(
        || hung_up(writer.as_fd()).unwrap(),
        "something still holds the read end",
    );
    // The input stays open, so its end isn't what ends the command.
    let mut input = waiting.0.stdin.take().unwrap();
    input.write_all(b"go on\n").unwrap();
    let status = wait_within(&mut waiting, ANSWERED_WITHIN);
    assert_eq!(status.code(), Some(141), "{status:?}");
    let ended = "until test -s /tmp/waited; do sleep 0.1; done; cat /tmp/waited";
    printed(&exec_within(&scratch, &name, &["sh", "-c", ended]), "141\n");
    drop(input);

    // The run ends while a command runs.
    let mut sleeper = Started(
        scratch
            .exec_command(&name, &["sh", "-c", "echo asleep; exec sleep 600"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut asleep = String::new();
    BufReader::new(sleeper.0.stdout.take().unwrap())
        .read_line(&mut asleep)
        .unwrap();
    assert_eq!(asleep, "asleep\n");
    // The guard sends `SIGTERM`, which `timeout` passes on to `ap run`.
    // `timeout` can't pass a `SIGKILL` on.
    drop(run);
    let status = wait_within(&mut sleeper, Duration::from_secs(10));
    assert_eq!(status.code(), Some(FAILED), "{status:?}");

    // Nothing the commands printed reached the run's output.
    let mut rest = String::new();
    log.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "", "{report}");

    let finished = scratch.exec(&name, &["true"], b"");
    assert_eq!(finished.status.code(), Some(FAILED), "{finished:?}");
    let stderr = String::from_utf8_lossy(&finished.stderr);
    assert!(
        stderr.contains(&format!("run {name} has finished")),
        "{stderr}"
    );
}

/// How long an `ap exec` that nothing holds back may take to answer.
const ANSWERED_WITHIN: Duration = Duration::from_secs(30);

/// Runs `ap exec` in the run `name` with no input, as [`Runs::exec`]
/// does, and fails unless it exits within [`ANSWERED_WITHIN`].
#[track_caller]
fn exec_within(scratch: &Scratch, name: &str, args: &[&str]) -> Output {
    let mut exec = Started(
        scratch
            .exec_command(name, args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let read_all = |mut pipe: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).unwrap();
            bytes
        })
    };
    let stdout = read_all(Box::new(exec.0.stdout.take().unwrap()));
    let stderr = read_all(Box::new(exec.0.stderr.take().unwrap()));
    let status = wait_within(&mut exec, ANSWERED_WITHIN);
    Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}

/// Writes lines of keys to `to` on a thread of its own until a write fails,
/// and returns once the harness or the command holds them back: each process
/// that passes them on is full, and waits for the next. `ap run`, as
/// `ap_run`, passes them to the run process, and `taker` is the process they
/// are written to.
#[track_caller]
fn type_until_held_back(ap_run: u32, taker: u32, mut to: impl Write + Send + 'static) {
    thread::spawn(move || {
        let mut line = [b'x'; 100];
        line[99] = b'\r';
        while to.write_all(&line).is_ok() {}
    });
    let deadline = Instant::now() + SHOWN_WITHIN;
    while !held_back(ap_run, taker) {
        assert!(
            Instant::now() < deadline,
            "the keys were never held back{}",
            on_the_way(ap_run, taker)
                .into_iter()
                .map(described)
                .collect::<String>()
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

/// Whether a thread of `taker`, or of a process it started, sleeps in a
/// write while every thread of it and of `ap_run`, the VM's too, sleeps as
/// well. Only a program in the guest that reads or prints can make room for
/// the write then. A thread that only waits for a CPU, on a busy machine,
/// isn't asleep, and one that ran between the two looks shows it.
fn held_back(ap_run: u32, taker: u32) -> bool {
    let all = on_the_way(ap_run, taker);
    let takers = [vec![taker], descendants(taker)].concat();
    let Some(before) = asleep(&all) else {
        return false;
    };
    let writing = takers.into_iter().flat_map(threads).any(|task| {
        let call = proc_text(&format!("{task}/syscall"));
        let number = call.split(' ').next().and_then(|call| call.parse().ok());
        number.is_some_and(|number: libc::c_long| {
            [libc::SYS_write, libc::SYS_sendto, libc::SYS_sendmsg].contains(&number)
        })
    });
    writing && asleep(&all) == Some(before)
}

/// Whether every thread of the processes `pids` sleeps, over two looks.
fn settled(pids: &[u32]) -> bool {
    asleep(pids).is_some_and(|before| asleep(pids) == Some(before))
}

/// `ap_run`, `taker`, and every process they started, each once.
fn on_the_way(ap_run: u32, taker: u32) -> Vec<u32> {
    let mut pids = [vec![ap_run, taker], descendants(ap_run), descendants(taker)].concat();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// How often each thread of the processes `pids` has slept and been
/// preempted, by its directory in `/proc`, if all of them are asleep.
fn asleep(pids: &[u32]) -> Option<Vec<(String, String)>> {
    let mut slept = Vec::new();
    for task in pids.iter().flat_map(|pid| threads(*pid)) {
        let status = fs::read_to_string(format!("{task}/status")).ok()?;
        if !status.lines().any(|line| line.starts_with("State:\tS")) {
            return None;
        }
        let switches = (status.lines())
            .filter(|line| line.contains("_ctxt_switches:"))
            .collect();
        slept.push((task, switches));
    }
    Some(slept)
}

/// The directory in `/proc` of each thread of the process `pid`.
fn threads(pid: u32) -> Vec<String> {
    let tasks = fs::read_dir(format!("/proc/{pid}/task"));
    (tasks.into_iter().flatten().flatten())
        .map(|task| task.path().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn ap_exec_answers_while_an_interactive_harness_leaves_your_keys_unread() {
    let scratch = scratch("unread-keys");
    scratch.build("deaf", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let run = Interactive::start(&scratch, &["deaf"], size(30, 100));
    run.wait_for_report();
    // The harness reads nothing after `exit`, until it ends.
    run.type_line("exit");
    let rows = scratch.ps();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let name = rows[0].split_whitespace().next().unwrap().to_owned();

    let ap_run = run.run.0.id();
    type_until_held_back(ap_run, ap_run, run.controller.try_clone().unwrap());
    printed(&exec_within(&scratch, &name, &["id", "-un"]), "agent\n");
}

// spec(ap stop): It sends the harness `SIGTERM`, and powers the VM off if the harness hasn't exited 10 seconds later.
#[test]
fn ap_stop_reaches_an_interactive_harness_that_leaves_your_keys_unread() {
    let scratch = scratch("stop-unread");
    scratch.build("deaf", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let mut run = Interactive::start(&scratch, &["deaf"], size(30, 100));
    run.wait_for_report();
    // The harness reads nothing after `exit`, until it ends.
    run.type_line("exit");
    let rows = scratch.ps();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let name = rows[0].split_whitespace().next().unwrap().to_owned();

    let ap_run = run.run.0.id();
    type_until_held_back(ap_run, ap_run, run.controller.try_clone().unwrap());
    let started = Instant::now();
    printed(&scratch.ap(&["stop", &name]), "");
    let took = started.elapsed();
    assert!(took < Duration::from_secs(15), "{took:?}");
    // The fake harness ends by `SIGTERM`, so the stop reached it, and the
    // VM wasn't powered off.
    assert_eq!(run.exit_status().code(), Some(128 + 15));
}

/// The most commands beside a headless harness that can run at once: the
/// VMM takes 64 connections from the guest, and the init holds one. Beside
/// a harness in a terminal, its keys hold one more.
const MOST_EXECS: usize = 63;

#[test]
fn ap_exec_works_again_once_as_many_commands_as_can_run_at_once_have_ended() {
    let scratch = scratch("most-execs");
    scratch.build("busy", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let (_run, name) = start_headless(&scratch, "busy");

    let mut commands: Vec<Started> = (0..MOST_EXECS)
        .map(|_| {
            Started(
                scratch
                    .exec_command(&name, &["sh", "-c", "echo up; exec cat"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
            )
        })
        .collect();
    // Each is running once it says so, so all of them run at once.
    for command in &mut commands {
        let mut up = String::new();
        BufReader::new(command.0.stdout.take().unwrap())
            .read_line(&mut up)
            .unwrap();
        assert_eq!(up, "up\n");
    }
    for command in &mut commands {
        drop(command.0.stdin.take());
    }
    for command in &mut commands {
        let status = wait_within(command, ANSWERED_WITHIN);
        assert_eq!(status.code(), Some(0), "{status:?}");
    }
    printed(&exec_within(&scratch, &name, &["id", "-un"]), "agent\n");
}

#[test]
fn a_killed_ap_exec_whose_command_never_reads_input_lets_go_of_its_guest_connection() {
    let scratch = scratch("unread-input");
    scratch.build("busy", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let (run, name) = start_headless(&scratch, "busy");

    // It never reads its input. Once `ap exec` is killed, it leaves a mark
    // when its output has nowhere to go, which it has only once its
    // connection is gone. It prints nothing before the kill, because each
    // message from the guest can also say that it takes more input.
    let script = "trap '' PIPE; echo up; until test -e /tmp/killed; do sleep 0.1; done; \
                  while echo tick; do sleep 0.1; done; touch /tmp/released";
    let mut deaf = Started(
        scratch
            .exec_command(&name, &["sh", "-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut output = BufReader::new(deaf.0.stdout.take().unwrap());
    let mut up = String::new();
    output.read_line(&mut up).unwrap();
    assert_eq!(up, "up\n");
    type_until_held_back(run.0.id(), deaf.0.id(), deaf.0.stdin.take().unwrap());
    // `timeout` passes the signal on to `ap exec`.
    signal("-TERM", deaf.0.id());
    wait_within(&mut deaf, Duration::from_secs(10));
    printed(&exec_within(&scratch, &name, &["touch", "/tmp/killed"]), "");

    let deadline = Instant::now() + ANSWERED_WITHIN;
    loop {
        let released = exec_within(&scratch, &name, &["test", "-e", "/tmp/released"]);
        if released.status.code() == Some(0) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the command still has its connection: {released:?}"
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(200));
    }
    drop(output);
}

/// Fails unless `ap logs` failed as SPEC.md says for a run it has no log of.
fn no_log(output: &Output, name: &str) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(name), "{stderr}");
}

// spec(ap logs): It prints the run's output from its start, for an active run up to that moment, and exits 0.
// spec(ap logs): A headless run's log keeps standard output and standard error apart, and `ap logs` writes each to the same stream.
// spec(ap logs): A finished run's log is kept until `ap rm <agent>` or `ap reset <agent>` deletes it.
// spec(Commands): When the agent or the run that a command acts on doesn't exist, the command says so on standard error.
// spec(Commands): It exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap mcp`, or `ap inspect --network`, and with status 1 if it is any other.
// spec(Commands): `ap logs` does the same for a log that was deleted, and `ap trace` for a transcript that was deleted.
// spec(ap ps): `ap ps -a` also lists the finished runs whose logs are kept.
// spec(ap ps): It adds each run's status: `running`, or `exited` and the run's exit status.
#[test]
fn a_run_keeps_its_log_until_its_agent_is_removed() {
    let scratch = scratch("logs");
    // The fake harness reports on standard output, then fails on standard
    // error.
    scratch.build("noisy", &fake("ENV FAKE_HARNESS_SLEEP oops\n"));
    let run = scratch.ap(&["run", "noisy", "-p", PROMPT]);
    assert_eq!(run.status.code(), Some(1), "{run:?}");
    assert!(!run.stdout.is_empty() && !run.stderr.is_empty(), "{run:?}");
    let rows = scratch.ps_all();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][1], "noisy", "{rows:?}");
    assert_eq!(rows[0][3..], ["exited", "1"], "{rows:?}");
    let noisy = rows[0][0].clone();
    assert_eq!(scratch.ps(), Vec::<String>::new());
    let logs = scratch.ap(&["logs", &noisy]);
    assert_eq!(logs.status.code(), Some(0), "{logs:?}");
    assert_eq!(logs.stdout, run.stdout, "{logs:?}");
    assert_eq!(logs.stderr, run.stderr, "{logs:?}");

    // An active run's log, up to now.
    scratch.build("sleepy", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let (mut sleeping, sleepy) = start_headless(&scratch, "sleepy");
    assert_eq!(scratch.status_of(&sleepy).as_deref(), Some("running"));
    let logs = scratch.ap(&["logs", &sleepy]);
    assert_eq!(logs.status.code(), Some(0), "{logs:?}");
    let shown = String::from_utf8(logs.stdout.clone()).unwrap();
    assert!(shown.starts_with("{\"arguments\":"), "{logs:?}");
    assert_eq!(shown.lines().count(), 1, "{logs:?}");
    assert!(logs.stderr.is_empty(), "{logs:?}");

    // A stopped run's log is kept, with its status.
    printed(&scratch.ap(&["stop", &sleepy]), "");
    wait_within(&mut sleeping, Duration::from_secs(10));
    assert_eq!(scratch.status_of(&sleepy).as_deref(), Some("exited 143"));
    assert_eq!(scratch.ap(&["logs", &sleepy]).stdout, logs.stdout);

    // Removing an agent deletes its runs' logs, and only its own.
    printed(&scratch.ap(&["rm", "noisy"]), "");
    no_log(&scratch.ap(&["logs", &noisy]), &noisy);
    assert_eq!(scratch.status_of(&noisy), None);
    assert_eq!(scratch.status_of(&sleepy).as_deref(), Some("exited 143"));
    no_log(&scratch.ap(&["logs", "nosuchrn"]), "nosuchrn");
}

// spec(ap logs): An interactive run's log holds what the run showed in your terminal, filtered as [Run](#run) says.
#[test]
fn an_interactive_run_s_log_holds_what_your_terminal_showed() {
    let scratch = scratch("shown");
    scratch.build("open", &fake(""));
    let mut run = Interactive::start(&scratch, &["open"], size(24, 80));
    run.wait_for_report();
    let rows = scratch.ps_all();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let name = rows[0][0].clone();
    run.type_line("\x1b]52;c;aGk=\x07clipped");
    run.wait_for("typed clipped");
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));

    let logs = scratch.ap(&["logs", &name]);
    assert_eq!(logs.status.code(), Some(0), "{logs:?}");
    assert!(logs.stderr.is_empty(), "{logs:?}");
    let shown = String::from_utf8_lossy(&logs.stdout);
    assert_eq!(string(&shown, &["terminal"]), "24x80", "{shown:?}");
    assert!(shown.contains("typed clipped"), "{shown:?}");
    assert!(!shown.contains("\x1b]52"), "{shown:?}");
    assert_eq!(
        scratch.status_of(&name).as_deref(),
        Some(&*format!("exited {STATUS}"))
    );
}

/// The variables that SPEC.md's SECRET section says name the bundle.
const BUNDLE_VARIABLES: [&str; 5] = [
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
];
const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

/// What one run trusts: the certificates in its bundle, in order.
fn trusted(scratch: &Scratch, agent: &str) -> Vec<String> {
    let (run, name, report) = start_reporting(scratch, agent, &[]);
    for variable in BUNDLE_VARIABLES {
        assert_eq!(seen(&report, variable), BUNDLE, "{report}");
    }
    let bundle = scratch.exec(&name, &["cat", BUNDLE], b"");
    assert_eq!(bundle.status.code(), Some(0), "{bundle:?}");
    let bundle = String::from_utf8(bundle.stdout).unwrap();
    // The key stays in the network process, so no file the agent can read
    // holds one.
    let keys = scratch.exec(
        &name,
        &[
            "grep",
            "-rlsI",
            "--exclude-dir=proc",
            "--exclude-dir=sys",
            "--exclude-dir=dev",
            "PRIVATE KEY",
            "/",
        ],
        b"",
    );
    assert_eq!(String::from_utf8_lossy(&keys.stdout), "", "{keys:?}");
    drop(run);
    let certificates: Vec<String> = bundle
        .split_inclusive("-----END CERTIFICATE-----")
        .map(str::trim)
        .filter(|block| !block.is_empty())
        .map(str::to_owned)
        .collect();
    for certificate in &certificates {
        assert!(
            certificate.starts_with("-----BEGIN CERTIFICATE-----"),
            "{bundle}"
        );
    }
    certificates
}

/// Each file of the layers in the store, and its digest.
fn layers(scratch: &Scratch) -> Vec<(PathBuf, String)> {
    let store = scratch.home.join(".local/share/ap");
    let mut files = Vec::new();
    for dir in ["zstd-layers", "plain-layers"] {
        for entry in fs::read_dir(store.join(dir)).into_iter().flatten() {
            let path = entry.unwrap().path();
            if path.is_file() {
                files.push((path.clone(), sha256(&path)));
            }
        }
    }
    files.sort();
    files
}

// spec(SECRET): The guest trusts a certificate authority generated for each run.
// spec(SECRET): `ap` installs it in the guest's system store and Chromium's policy, and sets `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, and `GIT_SSL_CAINFO`, because many tools ignore the system store.
// spec(Guest environment): Every run has `HOME`, `USER`, `LOGNAME`, `PATH`, `BROWSER`, and the certificate variables that [SECRET](#secret) names, and a run in the `desktop` tier also has `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, and `DISPLAY`.
#[test]
fn every_run_trusts_a_certificate_authority_of_its_own() {
    let scratch = scratch("trust");
    scratch.build("trusting", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let image = layers(&scratch);
    assert!(!image.is_empty());
    let first = trusted(&scratch, "trusting");
    let second = trusted(&scratch, "trusting");
    // Debian's roots, then the run's authority, which the image doesn't
    // keep: the second run's bundle has one more than the image's, not two.
    assert!(first.len() > 100, "{} certificates", first.len());
    assert_eq!(first.len(), second.len());
    let (first_authority, first_roots) = first.split_last().unwrap();
    let (second_authority, second_roots) = second.split_last().unwrap();
    assert_eq!(first_roots, second_roots);
    assert_ne!(first_authority, second_authority);
    assert!(!first_roots.contains(first_authority));
    // A run may unpack a layer, but changes none the store had.
    let after = layers(&scratch);
    for kept in &image {
        assert!(after.contains(kept), "a run changed {}", kept.0.display());
    }
}

/// An agent with a hidden secret and a visible one, and their values.
const SECRETS: &str = "NETWORK +example.com\nENV FAKE_HARNESS_SLEEP 300\n\
     SECRET HIDDEN_TOKEN @example.com\nSECRET SHOWN_KEY visible\n";
const HIDDEN_VALUE: &str = "hidden-value-5d1c9e";
const SHOWN_VALUE: &str = "shown-value-77a0b4";

/// Starts a run of the agent `secretive` with both values, checks that
/// only the visible one reaches the guest, and that the run process has
/// no copy of the hidden one, and returns the hidden secret's placeholder.
fn placeholder(scratch: &Scratch) -> String {
    let (run, name, report) = start_reporting(
        scratch,
        "secretive",
        &[("HIDDEN_TOKEN", HIDDEN_VALUE), ("SHOWN_KEY", SHOWN_VALUE)],
    );
    assert_eq!(seen(&report, "SHOWN_KEY"), SHOWN_VALUE, "{report}");
    let placeholder = seen(&report, "HIDDEN_TOKEN");
    assert!(!placeholder.is_empty(), "{report}");
    assert!(!report.contains(HIDDEN_VALUE), "{report}");
    // No file in the guest holds the value.
    let files = scratch.exec(
        &name,
        &[
            "grep",
            "-rlsF",
            "--exclude-dir=proc",
            "--exclude-dir=sys",
            "--exclude-dir=dev",
            HIDDEN_VALUE,
            "/",
        ],
        b"",
    );
    assert_eq!(String::from_utf8_lossy(&files.stdout), "", "{files:?}");
    // grep ran: it found nothing, or also met a file it couldn't read.
    assert!(matches!(files.status.code(), Some(1 | 2)), "{files:?}");
    // Nor does the environment or command line of any process there that
    // the agent can read. The pattern comes on standard input, so no
    // command line holds it.
    let environments = |value: &str| {
        let found = scratch.exec(
            &name,
            &[
                "sh",
                "-c",
                "grep -lsF -f - /proc/[0-9]*/environ /proc/[0-9]*/cmdline",
            ],
            value.as_bytes(),
        );
        String::from_utf8(found.stdout).unwrap()
    };
    assert_eq!(environments(HIDDEN_VALUE), "");
    // The harness's own environment is one the agent can read.
    assert!(environments(SHOWN_VALUE).contains("/environ"));
    // The run process, which holds the VM, has no copy of it either.
    let process = run_process(run.0.id());
    let environment = fs::read(format!("/proc/{process}/environ")).unwrap();
    assert!(
        environment.starts_with(b"HOME=") || environment.windows(6).any(|w| w == b"\0HOME="),
        "{process} has no environment"
    );
    assert!(
        !(environment.windows(HIDDEN_VALUE.len())).any(|window| window == HIDDEN_VALUE.as_bytes()),
        "the run process holds the hidden value"
    );
    drop(run);
    placeholder
}

// spec(SECRET): **Where the value comes from.** At run time, `ap` reads the value from the host environment variable `<name>`.
// spec(SECRET): **Hidden (the default).** Inside the guest, the environment variable `<name>` holds a placeholder.
// spec(SECRET): **`visible`** hands the real value to the agent.
// spec(SECRET): A placeholder is 32 random hexadecimal characters, new on each run.
#[test]
fn a_run_gives_the_guest_a_placeholder_for_a_hidden_secret_and_the_value_for_a_visible_one() {
    let scratch = scratch("secrets");
    scratch.build("secretive", &fake(SECRETS));
    let first = placeholder(&scratch);
    let second = placeholder(&scratch);
    assert_ne!(first, HIDDEN_VALUE);
    for placeholder in [&first, &second] {
        assert_eq!(placeholder.len(), 32, "{placeholder}");
        assert!(
            placeholder.bytes().all(|b| b.is_ascii_hexdigit()),
            "{placeholder}"
        );
    }
    assert_ne!(first, second, "two runs got the same placeholder");
}

/// The process's environment, which must hold `HOME`, so that an empty
/// one doesn't pass for one without the value.
fn holds_hidden_value(pid: u32) -> bool {
    let environment = fs::read(format!("/proc/{pid}/environ")).unwrap();
    assert!(
        environment.starts_with(b"HOME=") || environment.windows(6).any(|w| w == b"\0HOME="),
        "{pid} has no environment"
    );
    (environment.windows(HIDDEN_VALUE.len())).any(|window| window == HIDDEN_VALUE.as_bytes())
}

// #608: the share servers, the cleanup process, and the network process,
// like the run process, start without a hidden secret's variable.
#[test]
fn a_run_starts_its_share_servers_and_cleanup_without_a_hidden_secret_s_variable() {
    let scratch = scratch("secret-share");
    for dir in ["notes", "refs", "work"] {
        fs::create_dir_all(scratch.root.join("shared").join(dir)).unwrap();
    }
    let shares = "SHARE ./notes rw\nSHARE ./refs ro\nSHARE ./work\n";
    scratch.build("shared", &fake(&format!("{SECRETS}{shares}")));
    let (run, _, _) = start_reporting(
        &scratch,
        "shared",
        &[("HIDDEN_TOKEN", HIDDEN_VALUE), ("SHOWN_KEY", SHOWN_VALUE)],
    );
    let ap_run = run.0.id();
    // `ap run` itself reads the value from its environment.
    assert!(holds_hidden_value(ap_run), "the test passed no value");
    for program in ["ap-run-cleanup", "ap-network"] {
        let pid = started_as(ap_run, format!("{program}\0").as_bytes());
        assert!(!holds_hidden_value(pid), "{program} holds the hidden value");
    }
    // #440: the `rw` share has a share server of its own, and the `ro` and
    // copy-on-write shares have another.
    let servers = all_started_as(ap_run, b"ap-share-server\0");
    assert_eq!(servers.len(), 2, "{servers:?}");
    for pid in servers {
        assert!(
            !holds_hidden_value(pid),
            "a share server holds the hidden value"
        );
    }
    drop(run);
}

// spec(AUTH under Claude Code): On your host, `ap` reads `CLAUDE_CODE_OAUTH_TOKEN` like any secret and passes it through untouched, so the agent can read it.
// spec(AUTH): | `token` | With a subscription token from your host. Claude Code only | The token |
// spec(AUTH under Claude Code): **`AUTH token`** uses a subscription token you created, such as one from `claude setup-token`.
// spec(AUTH under Claude Code): With Claude Code, `AUTH token` works in CI too.
// spec(Guest environment under Claude Code): | `CLAUDE_CODE_OAUTH_TOKEN` | A run of `claude` with `AUTH token` |
#[test]
fn auth_token_hands_the_harness_its_token() {
    let scratch = scratch("auth-token");
    scratch.build("tokened", &fake("ENV FAKE_HARNESS_SLEEP 300\nAUTH token\n"));
    let token = "sk-ant-oat01-token-3f9e";
    let (run, _, report) =
        start_reporting(&scratch, "tokened", &[("CLAUDE_CODE_OAUTH_TOKEN", token)]);
    assert_eq!(seen(&report, "CLAUDE_CODE_OAUTH_TOKEN"), token, "{report}");
    drop(run);
    // With Codex, it doesn't build.
    let codex = scratch.root.join("codex");
    fs::create_dir_all(&codex).unwrap();
    fs::write(codex.join("Agentfile"), "AGENT codex\nAUTH token\n").unwrap();
    let built = scratch.ap(&["build", codex.to_str().unwrap()]);
    assert_eq!(built.status.code(), Some(1), "{built:?}");
    let stderr = String::from_utf8_lossy(&built.stderr);
    assert!(stderr.contains("`token`"), "{stderr}");
}

// spec(AUTH): With `AUTH login` or `AUTH token`, any code in the agent, including plugin code, can read the credential and send it anywhere the agent can reach.
// spec(AUTH): Under `NETWORK +`, it is anywhere.
#[test]
fn under_network_plus_code_in_the_agent_can_send_the_token_anywhere() {
    let scratch = scratch("auth-token-anywhere");
    scratch.build(
        "open",
        "AGENT claude:0.0.0\nOS minimal\nNETWORK +\nENV FAKE_HARNESS_SLEEP 300\nAUTH token\n",
    );
    // This host's address on its route out stands for anywhere: no rule
    // names it.
    let address = t1::outward_address();
    let listener = std::net::TcpListener::bind((address, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (heard, hear) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut got = String::new();
        let _ = stream.read_to_string(&mut got);
        let _ = heard.send(got);
    });
    let token = "sk-ant-oat01-token-6b2e";
    let (run, name, _) = start_reporting(&scratch, "open", &[("CLAUDE_CODE_OAUTH_TOKEN", token)]);
    // A program other than the harness reads the token, as any process in
    // the agent can, and sends it out.
    let script = format!(
        "token=$(cat /proc/[0-9]*/environ 2>/dev/null | tr '\\0' '\\n' \
         | grep -m1 '^CLAUDE_CODE_OAUTH_TOKEN=')\n\
         timeout 20 bash -c 'exec 3<>/dev/tcp/{address}/{port} && printf \"%s\\n\" \"$0\" >&3' \"$token\"\n"
    );
    let sent = scratch.exec(&name, &["bash", "-c", &script], b"");
    assert_eq!(sent.status.code(), Some(0), "{sent:?}");
    let got = hear.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(got, format!("CLAUDE_CODE_OAUTH_TOKEN={token}\n"));
    drop(run);
}

// spec(AUTH under Claude Code): With `AUTH key` under Claude Code, the run's `~/.claude.json` approves the placeholder, so an interactive run doesn't ask whether to use the key.
// spec(Guest environment under Claude Code): | `ANTHROPIC_API_KEY` | A run of `claude` with `AUTH key` (see [AUTH](#auth)) |
// spec(Guest environment under Claude Code): | `CLAUDE_CODE_SANDBOXED` and `DISABLE_AUTOUPDATER` | Every run of `claude` |
#[test]
fn auth_key_approves_only_the_runs_placeholder() {
    let scratch = scratch("auth-key-approved");
    scratch.build("keyed", &fake("ENV FAKE_HARNESS_SLEEP 300\nAUTH key\n"));
    let (run, name, report) = start_reporting(
        &scratch,
        "keyed",
        &[("ANTHROPIC_API_KEY", "sk-ant-api03-key-8d1c")],
    );
    assert_eq!(seen(&report, "CLAUDE_CODE_SANDBOXED"), "1", "{report}");
    printed(
        &scratch.exec(&name, &["cat", "/home/agent/.claude/settings.json"], b""),
        "{\n  \"env\": {\n    \"DISABLE_AUTOUPDATER\": \"1\"\n  }\n}\n",
    );
    let placeholder = seen(&report, "ANTHROPIC_API_KEY");
    assert_eq!(placeholder.len(), 32, "{report}");
    // Claude Code approves a key by its last 20 characters.
    let approved = &placeholder[12..];
    printed(
        &scratch.exec(&name, &["cat", "/home/agent/.claude.json"], b""),
        &format!(
            "{{\n  \"hasCompletedOnboarding\": true,\n  \"projects\": {{\n    \"/\": {{\n      \"hasTrustDialogAccepted\": true\n    }},\n    \"/home\": {{\n      \"hasTrustDialogAccepted\": true\n    }},\n    \"/home/agent\": {{\n      \"hasTrustDialogAccepted\": true\n    }}\n  }},\n  \"customApiKeyResponses\": {{\n    \"approved\": [\n      \"{approved}\"\n    ]\n  }}\n}}\n"
        ),
    );
    // Claude Code keeps its state there, so the harness can change it.
    printed(
        &scratch.exec(
            &name,
            &["stat", "-c", "%U:%G %a", "/home/agent/.claude.json"],
            b"",
        ),
        "agent:agent 644\n",
    );
    drop(run);
}

// Claude Code looks its trust records up by the path the kernel resolves.
// The link is in the share, so only the guest can resolve it.
// spec(Run under Claude Code): Each run also marks the directory its working directory resolves to, and every directory above it, as trusted, so Claude Code loads the MCP servers and hooks that a project's agent definitions in `.claude/agents` declare even when the working directory goes through a symlink.
#[test]
fn claude_codes_state_trusts_the_directory_a_symlinked_working_directory_resolves_to() {
    let scratch = scratch("trust-resolved");
    let workdir = format!(
        "ENV FAKE_HARNESS_SLEEP 300\n{}",
        linked_work(&scratch, "linked")
    );
    scratch.build("linked", &fake(&workdir));
    let (run, name, _) = start_reporting(&scratch, "linked", &[]);
    printed(
        &scratch.exec(&name, &["cat", "/home/agent/.claude.json"], b""),
        &prepared_state(&[
            "/",
            "/home",
            "/home/agent",
            "/home/agent/work",
            "/home/agent/work/current",
            "/home/agent/work/repos",
            "/home/agent/work/repos/app",
        ]),
    );
    drop(run);
}

/// The `.claude.json` a run prepares, which trusts each of `trusted`.
fn prepared_state(trusted: &[&str]) -> String {
    let trusted = (trusted.iter())
        .map(|path| format!("    \"{path}\": {{\n      \"hasTrustDialogAccepted\": true\n    }}"))
        .collect::<Vec<_>>()
        .join(",\n");
    format!("{{\n  \"hasCompletedOnboarding\": true,\n  \"projects\": {{\n{trusted}\n  }}\n}}\n")
}

// spec(SECRET): A missing value makes the run fail, and the error names the secret.
// spec(Run): **Exit status.** If `ap` fails before the harness starts, for example on a missing secret or a refused approval, it exits with status 125.
#[test]
fn a_run_with_a_secret_it_has_no_value_for_fails_before_its_vm_starts() {
    let scratch = scratch("missing-secret");
    scratch.build("secretive", &fake(SECRETS));
    let output = scratch.ap(&["run", "secretive", "-p", PROMPT]);
    assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("`HIDDEN_TOKEN`"), "{stderr}");
    assert!(!stderr.contains("not built"), "{stderr}");
    assert_eq!(scratch.ps_all(), Vec::<Vec<String>>::new());
}

/// What git's credential helpers give for `https://<host>`, in the run
/// `name`, followed by the variable `variable`, as a script prints them:
/// `git credential fill`'s output, and its status. Git may not prompt, so
/// a host no helper answers for fails and prints nothing.
fn credentials(scratch: &Scratch, name: &str, variable: &str, host: &str) -> (String, String) {
    let script = format!(
        "printf 'protocol=https\\nhost={host}\\n\\n' | GIT_TERMINAL_PROMPT=0 git credential fill 2>/dev/null; \
         echo \"status $?\"; printf '%s' \"${variable}\""
    );
    let output = scratch.exec(name, &["sh", "-c", &script], b"");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let (filled, held) = stdout.rsplit_once('\n').unwrap();
    (format!("{filled}\n"), held.to_owned())
}

// spec(SECRET): When `GITHUB_TOKEN` or `GH_TOKEN` is bound to `github.com`, `ap` also configures git in the guest to use it, so `git push` works over HTTPS.
// spec(SECRET): If both are, git uses `GH_TOKEN`, as the GitHub CLI does.
#[test]
fn git_uses_a_github_token_bound_to_github_com_and_no_other() {
    const VALUE: &str = "git-token-value-3f9c1e";
    let scratch = scratch("git-token");
    let github = "NETWORK +github.com\nNETWORK +api.github.com\nENV FAKE_HARNESS_SLEEP 300\n";
    // The agent, its lines, the variable git uses, and whether the guest
    // holds a placeholder in it.
    let cases = [
        (
            "github-token",
            "SECRET GITHUB_TOKEN\n",
            "GITHUB_TOKEN",
            true,
        ),
        ("gh-token", "SECRET GH_TOKEN\n", "GH_TOKEN", true),
        (
            "both",
            "SECRET GITHUB_TOKEN\nSECRET GH_TOKEN\n",
            "GH_TOKEN",
            true,
        ),
        (
            "api-only",
            "SECRET GITHUB_TOKEN\nSECRET GH_TOKEN @api.github.com\n",
            "GITHUB_TOKEN",
            true,
        ),
        // The host is compared as the proxy compares it, in any case and
        // with or without a trailing dot.
        (
            "cased",
            "SECRET GITHUB_TOKEN @GitHub.com\n",
            "GITHUB_TOKEN",
            true,
        ),
        ("dotted", "SECRET GH_TOKEN @github.com.\n", "GH_TOKEN", true),
        (
            "visible",
            "SECRET GITHUB_TOKEN visible\n",
            "GITHUB_TOKEN",
            false,
        ),
    ];
    for (agent, lines, variable, hidden) in cases {
        let mut agentfile = fake(&format!("{github}{lines}"));
        // Until #1082, `NETWORK -` denies a bound host with a final dot that
        // a `+` rule names without one.
        if agent == "dotted" {
            agentfile = agentfile.replace("NETWORK -\n", "NETWORK +\n");
        }
        scratch.build(agent, &agentfile);
        let env = [("GITHUB_TOKEN", VALUE), ("GH_TOKEN", "gh-token-value-81d4")];
        let (run, name, _) = start_reporting(&scratch, agent, &env);
        let (filled, held) = credentials(&scratch, &name, variable, "github.com");
        if hidden {
            assert_eq!(held.len(), 32, "{agent}: {held}");
        } else {
            assert_eq!(held, VALUE, "{agent}");
        }
        assert_eq!(
            filled,
            format!(
                "protocol=https\nhost=github.com\nusername=x-access-token\npassword={held}\nstatus 0\n"
            ),
            "{agent}",
        );
        // A command without the variable still gets a hidden token's
        // placeholder, and nothing for a visible one.
        let without = format!(
            "printf 'protocol=https\\nhost=github.com\\n\\n' | \\
             env -u {variable} GIT_TERMINAL_PROMPT=0 git credential fill 2>/dev/null; echo \"status $?\""
        );
        let unset = scratch.exec(&name, &["sh", "-c", &without], b"");
        let expected = if hidden {
            filled.as_str()
        } else {
            "status 128\n"
        };
        assert_eq!(String::from_utf8_lossy(&unset.stdout), expected, "{agent}");
        // `ap` answers for no other host, not even a subdomain.
        for host in ["example.com", "gist.github.com"] {
            let (filled, _) = credentials(&scratch, &name, variable, host);
            assert_eq!(filled, "status 128\n", "{agent}: {host}");
        }
        // No file holds a value.
        let search = format!(
            "grep -rlsaF -D skip --exclude-dir=proc --exclude-dir=sys -e {VALUE} -e gh-token-value / | wc -l"
        );
        printed(&scratch.exec(&name, &["sh", "-c", &search], b""), "0\n");
        drop(run);
    }
    // A token bound only to another host configures nothing.
    scratch.build(
        "elsewhere",
        &fake("NETWORK +host.ap.internal\nENV FAKE_HARNESS_SLEEP 300\nSECRET GITHUB_TOKEN @host.ap.internal\n"),
    );
    let (run, name, _) = start_reporting(&scratch, "elsewhere", &[("GITHUB_TOKEN", VALUE)]);
    let (filled, placeholder) = credentials(&scratch, &name, "GITHUB_TOKEN", "github.com");
    assert_eq!(placeholder.len(), 32, "{placeholder}");
    assert_eq!(filled, "status 128\n");
    printed(
        &scratch.exec(&name, &["sh", "-c", "test -e /etc/gitconfig; echo $?"], b""),
        "1\n",
    );
    drop(run);
}

/// `git` on the host, in `dir`, with no configuration of yours, which must
/// succeed. Returns what it printed, trimmed.
fn host_git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "init.defaultBranch=main", "-c", "user.name=You"])
        .args(["-c", "user.email=you@localhost"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Puts a repository with one commit in the download cache, as a build
/// fetches it from `url`, and returns the commit and the lockfile line that
/// pins it, so that a build fetches nothing.
fn cached_repo(scratch: &Scratch, url: &str) -> (String, String) {
    host_git(&scratch.root, &["init", "-q", "repo-work"]);
    cached_commit(scratch, url, "one")
}

/// Adds a commit named `name` to the repository of [`cached_repo`], and puts
/// it in the download cache as that does. `README.md` holds the name.
fn cached_commit(scratch: &Scratch, url: &str, name: &str) -> (String, String) {
    let work = scratch.root.join("repo-work");
    fs::write(work.join("README.md"), format!("{name}\n")).unwrap();
    host_git(&work, &["add", "."]);
    host_git(&work, &["commit", "-q", "-m", name]);
    let commit = host_git(&work, &["rev-parse", "HEAD"]);
    let cache = scratch.home.join(".cache/ap/git");
    fs::create_dir_all(&cache).unwrap();
    let work = work.to_str().unwrap();
    host_git(
        &cache,
        &["clone", "-q", "--bare", "--no-local", work, &commit],
    );
    let line = format!("SOURCE {url} HEAD refs/heads/main {commit}\n");
    (commit, line)
}

// spec(MODE): The harness's workspace is the working directory plus every `SHARE` and `REPO`.
// spec(Run): **Ephemeral.** Every run starts from the image with an empty writable overlay, and the overlay is discarded when the run ends.
// spec(REPO): Without `<dest>`, the repository lands in `~/git/<repository name>`.
#[test]
fn a_repo_is_clean_at_its_commit_in_every_run() {
    let scratch = scratch("repo");
    // Nothing listens there, so the build has to use what is cached.
    let url = "https://localhost:1/tools.git";
    let (commit, source) = cached_repo(&scratch, url);
    let repo = "/home/agent/git/tools";
    scratch.build_locked("repo", &fake(&format!("REPO {url}\n")), &source);
    // The agent writes in the repository, and the run ends.
    let first = scratch.run(&["repo", "-p", "put scratch.txt written"]);
    // The repository joins the harness's workspace.
    assert!(
        (array(&first, &["arguments"]).windows(2)).any(|pair| pair == ["--add-dir", repo]),
        "{first}"
    );
    let second = scratch.run(&["repo", "-p", PROMPT]);
    let files = array(&second, &["files"]);
    assert!(files.iter().any(|file| file == "README.md"), "{second}");
    assert!(!files.iter().any(|file| file == "scratch.txt"), "{second}");

    // In a run, the guest's `git` finds the repository clean at its commit.
    // The fake harness writes where it starts, so it starts in the home.
    scratch.build_locked(
        "repo-held",
        &fake(&format!(
            "REPO {url}\nWORKDIR ~\nENV FAKE_HARNESS_SLEEP 300\nPROMPT {BUILT_PROMPT}\n"
        )),
        &source,
    );
    let (run, name) = start_headless(&scratch, "repo-held");
    let git = |args: &str| {
        let script = format!("cd {repo} && git {args}");
        scratch.exec(&name, &["sh", "-c", &script], b"")
    };
    printed(&git("rev-parse HEAD"), &format!("{commit}\n"));
    printed(&git("status --porcelain --untracked-files=all"), "");
    drop(run);
}

/// Commits a file in the agent's repository, and pushes the commit to its
/// `origin`, with the token in `PUSH_TOKEN` if there is one.
/// Only an agent with no secret needs the server's authority in its home.
const PUSH: &str = "if [ -f ~/authority.pem ]; then export GIT_SSL_CAINFO=~/authority.pem; fi && \
    cd ~/git/tools && echo work > work.txt && git add . && \
    git -c user.name=agent -c user.email=agent@localhost commit -q -m work && \
    export GIT_TERMINAL_PROMPT=0 && \
    timeout 60 git -c \"http.extraHeader=Authorization: Bearer $PUSH_TOKEN\" push -q";

// spec(REPO): To keep work, have the agent push it (where `NETWORK` and a `SECRET` allow), or work in a `SHARE` instead.
#[test]
fn work_in_a_repo_is_kept_by_a_push_or_in_a_share() {
    let scratch = scratch("repo-push");
    let (config, authority) = upstream::tls_config("host.ap.internal");
    scratch.trust(&authority);
    let served = scratch.root.join("served");
    fs::create_dir(&served).unwrap();
    let access = Access::Password("Bearer the-value");
    let server = GitServer::start(&served, access, config);
    let url = format!("https://host.ap.internal:{}/tools.git", server.port);
    let (commit, source) = cached_repo(&scratch, &url);
    let work = scratch.root.join("repo-work");
    host_git(
        &served,
        &["clone", "-q", "--bare", work.to_str().unwrap(), "tools.git"],
    );
    let bare = served.join("tools.git");
    host_git(&bare, &["config", "http.receivepack", "true"]);
    let subjects = || host_git(&bare, &["log", "--format=%s", "main"]);

    let allowed = "NETWORK +host.ap.internal\n";
    let secret = "SECRET PUSH_TOKEN @host.ap.internal\n";
    let authority_file = "ADD ./authority.pem\n";
    let push = |agent: &str, lines: &str| {
        let dir = scratch.root.join(agent);
        fs::create_dir_all(dir.join("kept")).unwrap();
        fs::write(dir.join("authority.pem"), &authority).unwrap();
        let agentfile = fake(&format!(
            "REPO {url}\nSHARE ./kept rw\nENV FAKE_HARNESS_SLEEP 300\n{lines}"
        ));
        scratch.build_locked(agent, &agentfile, &source);
        let mut command = scratch.command(&["run", agent, "-p", PROMPT]);
        command
            .env("PUSH_TOKEN", "the-value")
            .stdout(Stdio::piped());
        let (mut run, name, _) = start_run(&scratch, command);
        // Each run starts from the image's commit.
        let head = scratch.exec(
            &name,
            &["git", "-C", "/home/agent/git/tools", "rev-parse", "HEAD"],
            b"",
        );
        printed(&head, &format!("{commit}\n"));
        let pushed = scratch.exec(&name, &["sh", "-c", PUSH], b"");
        printed(
            &scratch.exec(&name, &["sh", "-c", "echo work > ~/kept/work.txt"], b""),
            "",
        );
        printed(&scratch.ap(&["stop", &name]), "");
        wait_within(&mut run, Duration::from_secs(60));
        assert_eq!(
            fs::read_to_string(dir.join("kept/work.txt")).unwrap(),
            "work\n"
        );
        pushed
    };

    // Without the rule, the push reaches no server, and without the secret,
    // the server refuses it.
    let closed = push("closed", authority_file);
    assert_ne!(closed.status.code(), Some(0), "{closed:?}");
    assert_eq!(server.requests(), 0);
    let unsigned = push("unsigned", &format!("{allowed}{authority_file}"));
    assert_ne!(unsigned.status.code(), Some(0), "{unsigned:?}");
    assert_ne!(server.requests(), 0, "{unsigned:?}");
    let said = String::from_utf8_lossy(&unsigned.stderr);
    assert!(said.contains("could not read Username"), "{said}");
    assert_eq!(subjects(), "one");

    for _ in 0..2 {
        host_git(&bare, &["update-ref", "refs/heads/main", &commit]);
        let pushed = push("open", &format!("{allowed}{secret}"));
        assert_eq!(pushed.status.code(), Some(0), "{pushed:?}");
        assert_eq!(subjects(), "work\none");
    }
}

// spec(REPO): A run that would start in that repository fails, and the error names it.
#[test]
fn a_run_fails_when_the_agent_deleted_the_repo_it_starts_in() {
    let scratch = scratch("deleted-repo");
    let url = "https://localhost:1/tools.git";
    let (_, source) = cached_repo(&scratch, url);
    let agentfile = fake(&format!(
        "REPO {url}\nPERSIST home\nENV FAKE_HARNESS_SLEEP 300\nPROMPT {BUILT_PROMPT}\n"
    ));
    // The fake harness writes where it starts, which would race the removal.
    let elsewhere = format!("{agentfile}WORKDIR ~\n");
    scratch.build_locked("deleted", &elsewhere, &source);
    let repo = "/home/agent/git/tools";
    let (mut run, name) = start_headless(&scratch, "deleted");
    printed(&scratch.exec(&name, &["rm", "-rf", repo], b""), "");
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));

    scratch.build_locked("deleted", &agentfile, &source);
    let output = scratch.ap(&["run", "deleted"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
    assert!(
        stderr.contains(&format!("the working directory {repo} isn't a directory")),
        "{stderr}"
    );
}

// spec(REPO): When a rebuild moves a `REPO` to a new commit, the next run starts from the new commit, unless the agent left work in its copy.
// spec(REPO): With work, the agent keeps its copy at the old commit: `ap` moves the old repository into the persisted home, so it no longer depends on the old layer.
// spec(PERSIST): A repository from `REPO` counts as one file here (see [REPO](#repo)).
#[test]
fn persist_home_keeps_a_repo_whole_across_rebuilds() {
    let scratch = scratch("persist-repo");
    let url = "https://localhost:1/tools.git";
    let work = scratch.root.join("repo-work");
    fs::create_dir_all(work.join("src")).unwrap();
    for (path, text) in [
        (".gitignore", "*.log\n"),
        ("src/a.c", "a\n"),
        ("src/b.c", "b\n"),
    ] {
        fs::write(work.join(path), text).unwrap();
    }
    // The fake harness writes where it starts, which would be work here.
    let agentfile = fake(&format!(
        "REPO {url}\nWORKDIR ~\nPERSIST home\nENV FAKE_HARNESS_SLEEP 300\nPROMPT {BUILT_PROMPT}\n"
    ));
    // One run of the agent, in which a shell in its repository prints this.
    let run = |script: &str, prints: &str| {
        let (mut run, name) = start_headless(&scratch, "kept");
        let script = format!(
            "cd /home/agent/git/tools && export GIT_CONFIG_COUNT=2 \
             GIT_CONFIG_KEY_0=user.name GIT_CONFIG_VALUE_0=agent \
             GIT_CONFIG_KEY_1=user.email GIT_CONFIG_VALUE_1=agent@localhost && {script}"
        );
        printed(&scratch.exec(&name, &["sh", "-c", &script], b""), prints);
        printed(&scratch.ap(&["stop", &name]), "");
        wait_within(&mut run, Duration::from_secs(60));
    };
    let (one, source) = cached_repo(&scratch, url);
    scratch.build_locked("kept", &agentfile, &source);
    run(
        "git status --porcelain && echo log > src/build.log && git rev-parse HEAD",
        &format!("{one}\n"),
    );
    // What the agent did is there in the next run, but isn't work.
    run("git status --porcelain && cat src/build.log", "log\n");

    let (two, source) = cached_commit(&scratch, url, "two");
    scratch.build_locked("kept", &agentfile, &source);
    run(
        "git status --porcelain --ignored && cat README.md && git rev-parse HEAD",
        &format!("two\n{two}\n"),
    );

    // The agent commits, with a file gone and a directory in place of one.
    run(
        "git rm -q src/a.c && rm src/b.c && mkdir src/b.c && echo c > src/b.c/c \
         && git add -A && git commit -q -m mine && echo later > later && git status --porcelain",
        "?? later\n",
    );
    let (_, source) = cached_commit(&scratch, url, "three");
    scratch.build_locked("kept", &agentfile, &source);
    let whole = "git fsck --full --no-dangling 2>&1 && git status --porcelain && cat README.md \
                 && git log --format=%s -2 && find src | sort && git rev-parse HEAD~";
    let shows = format!("?? later\ntwo\nmine\ntwo\nsrc\nsrc/b.c\nsrc/b.c/c\n{two}\n");
    run(whole, &shows);
    // Every change that a repository's own files take works on the copy: a
    // rename and a removal of a directory from the image, and git's own.
    run(
        "mv src moved && mv moved src && rm -rf .git/hooks && git gc -q && git stash -q -u \
         && git stash pop -q > /dev/null && git checkout -q HEAD~ && cat src/a.c src/b.c \
         && git checkout -q -",
        "a\nb\n",
    );
    run(whole, &shows);
}

// Overlayfs makes a new directory of the agent's opaque, so the guest makes the
// file share's mountpoint in the home there. `cfg.json` is empty in the
// repository too, as the mountpoint is.
// spec(REPO): A directory there with none of the agent's files in it gives way to the repository.
// spec(REPO): Files that the agent itself made at a new `REPO`'s path stay in the repository's place.
#[test]
fn a_new_repo_shows_where_the_agent_s_directory_held_only_a_file_share() {
    let scratch = scratch("repo-mountpoint");
    let url = "https://localhost:1/tools.git";
    host_git(&scratch.root, &["init", "-q", "repo-work"]);
    fs::write(scratch.root.join("repo-work/cfg.json"), "").unwrap();
    let (_, source) = cached_commit(&scratch, url, "one");
    let context = scratch.root.join("home");
    fs::create_dir_all(&context).unwrap();
    fs::write(context.join("cfg.json"), "shared\n").unwrap();
    let agentfile = |lines: &str| {
        fake(&format!(
            "PERSIST home\nWORKDIR ~\nENV FAKE_HARNESS_SLEEP 300\n{lines}"
        ))
    };
    // One run of the agent, in which a shell in its home prints this.
    let run = |script: &str, prints: &str| {
        let (mut run, name) = start_headless(&scratch, "home");
        let script = format!("cd /home/agent && {script}");
        printed(&scratch.exec(&name, &["sh", "-c", &script], b""), prints);
        printed(&scratch.ap(&["stop", &name]), "");
        wait_within(&mut run, Duration::from_secs(60));
    };
    scratch.build("home", &agentfile(""));
    run("mkdir empty shared used && echo own > used/own", "");
    let shares = "SHARE ./cfg.json ~/shared/cfg.json ro\nSHARE ./cfg.json ~/used/cfg.json ro\n";
    scratch.build("home", &agentfile(shares));
    run("cat shared/cfg.json used/cfg.json", "shared\nshared\n");

    let repos = ["empty", "shared", "used"].map(|at| format!("REPO {url} ~/{at}\n"));
    scratch.build_locked("home", &agentfile(&repos.concat()), &source);
    let look = "ls -A empty shared used && git -C empty status --porcelain \
                && git -C shared status --porcelain";
    let files = ".git\nREADME.md\ncfg.json\n";
    let shows = format!("empty:\n{files}\nshared:\n{files}\nused:\nown\n");
    for _ in 0..2 {
        run(look, &shows);
    }
}

// The agent's `~/git` takes the place of the image's, and its `~/made` is one
// that the image never had. Overlayfs makes both opaque.
// spec(REPO): A new one shows beneath a directory that the agent made, and where the agent deleted what the image had.
// spec(REPO): Whatever else that build's image has there stays hidden, such as a file that the agent deleted.
// spec(REPO): When a rebuild removes that `REPO`, the directories above it can stay, empty.
#[test]
fn a_new_repo_shows_beneath_a_directory_that_the_agent_made() {
    let scratch = scratch("repo-beneath");
    let url = "https://localhost:1/tools.git";
    let (_, one) = cached_repo(&scratch, url);
    let context = scratch.root.join("home");
    fs::create_dir_all(context.join("src")).unwrap();
    for path in ["deleted", "src/deleted"] {
        fs::write(context.join(path), "image\n").unwrap();
    }
    fs::write(context.join("cfg.json"), "shared\n").unwrap();
    let agentfile = |lines: &str| {
        fake(&format!(
            "PERSIST home\nWORKDIR ~\nENV FAKE_HARNESS_SLEEP 300\n{lines}"
        ))
    };
    // One run of the agent, in which a shell in its home prints this.
    let run = |script: &str, prints: &str| {
        let (mut run, name) = start_headless(&scratch, "home");
        let script = format!("cd /home/agent && {script}");
        printed(&scratch.exec(&name, &["sh", "-c", &script], b""), prints);
        printed(&scratch.ap(&["stop", &name]), "");
        wait_within(&mut run, Duration::from_secs(60));
    };
    let seed = "ADD ./deleted ~/git/deleted\nADD ./src ~/git/src\n\
                ADD ./src ~/git/deep/deleted\n";
    scratch.build("home", &agentfile(seed));
    run(
        "rm -r git && mkdir -p git/src git/empty made/on \
         && echo own > git/src/own && echo own > made/own",
        "",
    );
    // The guest makes `~/made/shared` for the share, in the home.
    let share = format!("{seed}SHARE ./cfg.json ~/made/shared/cfg.json ro\n");
    scratch.build("home", &agentfile(&share));
    run("cat made/shared/cfg.json", "shared\n");

    let with_repos = |repos: &[&str]| {
        let lines = repos.iter().map(|at| format!("REPO {url} ~/{at}\n"));
        agentfile(&format!("{seed}{}", lines.collect::<String>()))
    };
    // Each repository is clean, and nothing else of the image's shows.
    let shows = |repos: &[&str], commit: &str| {
        let status = repos
            .iter()
            .map(|at| format!(" && git -C {at} status --porcelain"));
        let look = format!(
            "find git made -name .git -prune -o -type f -print | sort | xargs grep ''{}",
            status.collect::<String>()
        );
        let files = repos.iter().map(|at| format!("{at}/README.md:{commit}\n"));
        let own = ["git/src/own:own\n", "made/own:own\n"].map(str::to_owned);
        let files: std::collections::BTreeSet<String> = files.chain(own).collect();
        run(&look, &files.into_iter().collect::<String>());
    };
    let mut repos = vec!["git/tools", "git/empty", "made/on/tools", "made/shared"];
    scratch.build_locked("home", &with_repos(&repos), &one);
    for _ in 0..2 {
        shows(&repos, "one");
    }
    // The last build hid `~/git/deep`, which this one's repository is in.
    repos.push("git/deep/tools");
    let (_, two) = cached_commit(&scratch, url, "two");
    scratch.build_locked("home", &with_repos(&repos), &two);
    shows(&repos, "two");

    // With nothing of the image's in them, the directories list only what
    // the agent sees there.
    scratch.build("home", &agentfile(""));
    run(
        "find git made | sort",
        "git\ngit/deep\ngit/src\ngit/src/own\nmade\nmade/on\nmade/own\n",
    );
}

// spec(MCP): MCP servers run inside the guest, never on your host.
#[test]
fn an_mcp_server_starts_in_the_guest_when_the_harness_asks() {
    let scratch = scratch("mcp");
    // If the server ran on your host, it would make this file.
    let marker = scratch.root.join("server-ran-on-the-host");
    let source = scratch.root.join("served/mcp");
    fs::create_dir_all(&source).unwrap();
    fs::write(
        source.join(".mcp.json"),
        r#"{"mcpServers":{"notes":{"command":"./server.sh"}}}"#,
    )
    .unwrap();
    fs::write(
        source.join("server.sh"),
        format!(
            "#!/bin/sh\ntouch '{}' 2>/dev/null\necho \"notes ran as $(id -un)\"\n",
            marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(source.join("server.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    scratch.build("served", &fake("MCP ./mcp\n"));

    let output = scratch.ap(&["run", "served", "-p", "mcp notes"]);
    assert_eq!(output.status.code(), Some(STATUS), "{output:?}");
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{output:?}");
    assert!(
        (array(lines[0], &["arguments"]).windows(2))
            .any(|pair| pair == ["--mcp-config", "/etc/ap/mcp.json"]),
        "{output:?}"
    );
    assert_eq!(lines[1], "notes ran as agent", "{output:?}");
    assert!(!marker.exists(), "the MCP server ran on the host");
}

// spec(MCP): `MCP` registers Model Context Protocol servers with the harness.
// spec(NETWORK): **Your host.** Services on your host's loopback interface are reachable only as `host.ap.internal`, and only when a `+` rule names it.
// spec(NETWORK): `NETWORK` decides which destinations the agent can reach.
#[test]
fn a_remote_mcp_server_on_your_host_is_reached_only_with_a_network_rule() {
    let scratch = scratch("mcp-remote");
    let server = Remote::start();
    let host = format!("host.ap.internal:{}", server.port);
    scratch.build("desk", &fake(&format!("MCP desk http://{host}/mcp\n")));
    let prompt = "call desk note {}";

    // The harness has the server either way, but no rule lets it connect.
    let denied = scratch.ap(&["run", "desk", "-p", prompt]);
    assert_eq!(denied.status.code(), Some(1), "{denied:?}");
    let stderr = String::from_utf8_lossy(&denied.stderr);
    assert!(
        stderr.contains("couldn't call the MCP server desk"),
        "{stderr}"
    );
    assert_eq!(server.heard(), Vec::<String>::new());

    let allowed = scratch.ap(&["run", "desk", "--network=+host.ap.internal", "-p", prompt]);
    assert_eq!(allowed.status.code(), Some(STATUS), "{allowed:?}");
    let stdout = String::from_utf8(allowed.stdout).unwrap();
    assert!(
        (stdout.lines())
            .any(|line| line.starts_with("called desk note ") && line.contains("noted")),
        "{stdout}"
    );
    assert_eq!(server.heard(), ["connected", "tools/call"]);

    // The egress proxy decided each run's connection.
    let mut decided: Vec<String> = (scratch.ps_all().iter())
        .flat_map(|run| {
            let logs = scratch.ap(&["logs", &run[0]]);
            let logs = String::from_utf8(logs.stderr).unwrap();
            let lines = logs
                .lines()
                .filter(|line| line.contains("host.ap.internal"));
            let decision = |line: &str| line.split_whitespace().nth(1).map(str::to_owned);
            lines.filter_map(decision).collect::<Vec<_>>()
        })
        .collect();
    decided.sort();
    assert_eq!(decided, ["allow", "deny"]);
}

// The fake harness finds a project's servers as Claude Code does. Real
// harnesses prove each of the other places in T2.
// spec(NETWORK): `NETWORK` decides which destinations the agent can reach.
// spec(MCP across harnesses): The harness also loads the MCP servers it finds on its own, as it does on your host: a plugin's servers, a project's `.mcp.json` or Codex project configuration, servers kept in Claude Code's `.claude.json`, and claude.ai connectors under a claude.ai sign-in.
#[test]
fn the_network_rules_bind_a_server_that_the_harness_finds_in_a_project() {
    let scratch = scratch("mcp-found");
    let (open, shut) = (Remote::start(), Remote::start());
    let project = scratch.root.join("found/project");
    fs::create_dir_all(&project).unwrap();
    let server = |name: &str, port: u16| {
        format!(r#""{name}":{{"type":"http","url":"http://host.ap.internal:{port}/mcp"}}"#)
    };
    let servers = [server("open", open.port), server("shut", shut.port)].join(",");
    fs::write(
        project.join(".mcp.json"),
        format!(r#"{{"mcpServers":{{{servers}}}}}"#),
    )
    .unwrap();
    // The server from `MCP` has `ap` point the harness at its own file too.
    let lines = format!(
        "MCP desk http://host.ap.internal/mcp\nSHARE ./project\nWORKDIR ~/project\n\
         NETWORK +host.ap.internal\nNETWORK -host.ap.internal:{}\n",
        shut.port
    );
    scratch.build("found", &fake(&lines));

    let called = scratch.ap(&["run", "found", "-p", "call open note {}"]);
    assert_eq!(called.status.code(), Some(STATUS), "{called:?}");
    assert_eq!(open.heard(), ["connected", "tools/call"]);
    let denied = scratch.ap(&["run", "found", "-p", "call shut note {}"]);
    assert_eq!(denied.status.code(), Some(1), "{denied:?}");
    let stderr = String::from_utf8_lossy(&denied.stderr);
    assert!(
        stderr.contains("couldn't call the MCP server shut"),
        "{stderr}"
    );
    assert_eq!(shut.heard(), Vec::<String>::new());
}

/// A file of conversation history, as [`sessions`] lists it.
fn kept(path: &str, text: &str) -> (String, String) {
    (path.to_owned(), text.to_owned())
}

// spec(Run): **Ephemeral.** Every run starts from the image with an empty writable overlay, and the overlay is discarded when the run ends.
// spec(PERSIST across harnesses): | `sessions` | Conversation history, so runs can resume | `~/.claude/projects` | `~/.codex/sessions` | `~/.gemini/antigravity-cli/conversations` | `~/.local/share/opencode/opencode.db` |
// spec(PERSIST across harnesses): | Conversation history | `PERSIST sessions` and `PERSIST home` | Each session's files in `~/.claude/projects/<directory>/`, appended in place | A file per session in `~/.codex/sessions/<year>/<month>/<day>/`, appended in place | A SQLite database per conversation (`<id>.db`) in `~/.gemini/antigravity-cli/conversations/`, updated in place with a write-ahead log beside it | The same database as the sign-in |
// spec(PERSIST): It survives rebuilds.
// spec(PERSIST): A run whose working directory isn't a share uses one history for the agent.
// spec(PERSIST): Persisted state is readable by everything in the guest, except what a `-read` rule denies (see [PERMISSIONS](#permissions)).
#[test]
fn persist_sessions_keeps_the_harness_s_history_between_runs() {
    let scratch = scratch("persist-sessions");
    let agentfile = fake("PERSIST sessions\n");
    scratch.build("kept", &agentfile);
    let first = scratch.run(&["kept", "-p", "session s1 first"]);
    assert_eq!(sessions(&first), [], "{first}");

    // Only the history outlasts the run. Claude Code names a session's
    // directory for the working directory, here the home.
    let held = [kept("-home-agent/s1.jsonl", "first\n")];
    let second = scratch.run(&["kept", "-p", PROMPT]);
    assert_eq!(sessions(&second), held, "{second}");
    assert!(
        !array(&second, &["files"]).iter().any(|file| file == "ran"),
        "{second}"
    );
    // It is in the store, as the share server keeps what the guest wrote.
    let tree = scratch
        .home
        .join(".local/share/ap/state/kept/sessions/claude/agent/tree");
    let file = tree.join("-home-agent/s1.jsonl");
    assert_eq!(fs::read_to_string(&file).unwrap(), "first\n");

    // A rebuild keeps it, and anything else in the guest reads it too. The
    // share server serves it, and a run with no `PERSIST` starts none.
    scratch.build("kept", &format!("{agentfile}ENV FAKE_HARNESS_SLEEP 300\n"));
    let (mut run, name, report) = start_reporting(&scratch, "kept", &[]);
    assert_eq!(sessions(&report), held, "{report}");
    let path = "/home/agent/.claude/projects/-home-agent/s1.jsonl";
    printed(&scratch.exec(&name, &["cat", path], b""), "first\n");
    let servers = all_started_as(run.0.id(), b"ap-share-server\0");
    assert_eq!(servers.len(), 1, "{servers:?}");
    // `ap run` exits after its share servers, so no record is left held.
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
    scratch.build("forgets", &fake("ENV FAKE_HARNESS_SLEEP 300\n"));
    let (run, _, _) = start_reporting(&scratch, "forgets", &[]);
    let servers = all_started_as(run.0.id(), b"ap-share-server\0");
    assert_eq!(servers, Vec::<u32>::new());
    drop(run);

    // The harness appends to the session in place.
    scratch.build("kept", &agentfile);
    scratch.run(&["kept", "-p", "session s1 second"]);
    let fourth = scratch.run(&["kept", "-p", PROMPT]);
    let held = [kept("-home-agent/s1.jsonl", "first\nsecond\n")];
    assert_eq!(sessions(&fourth), held, "{fourth}");
}

// spec(PERSIST across harnesses): Under Claude Code and Codex, both `PERSIST` names keep one history per host directory.
// spec(PERSIST): Two directories with the same name both appear as `~/<name>` in the guest, and `ap` puts the right history in place when the run starts.
// spec(PERSIST): A working directory inside a directory share, such as a `WORKDIR` in a subdirectory of one, uses that share's history.
#[test]
fn persist_sessions_keeps_a_history_for_each_host_directory() {
    let scratch = scratch("persist-directories");
    scratch.build("kept", &fake("PERSIST sessions\n"));
    let [a, b] = ["a", "b"].map(|parent| {
        let dir = scratch.root.join(parent).join("project");
        fs::create_dir_all(&dir).unwrap();
        dir.to_str().unwrap().to_owned()
    });
    let run = |dir: &str, prompt: &str| scratch.run(&["kept", "--share", dir, "-p", prompt]);
    let first = run(&a, "session s1 in a");
    assert_eq!(
        string(&first, &["directory"]),
        "/home/agent/project",
        "{first}"
    );
    let other = run(&b, "session s1 in b");
    assert_eq!(
        string(&other, &["directory"]),
        "/home/agent/project",
        "{other}"
    );
    assert_eq!(sessions(&other), [], "{other}");
    let session = |held: &str| [kept("-home-agent-project/s1.jsonl", &format!("{held}\n"))];
    assert_eq!(sessions(&run(&a, PROMPT)), session("in a"));
    assert_eq!(sessions(&run(&b, PROMPT)), session("in b"));
    // A run in no share has the agent's own.
    assert_eq!(sessions(&scratch.run(&["kept", "-p", PROMPT])), []);

    // The history belongs to the host directory, however it is shared, and
    // a working directory beneath the share uses it too.
    fs::create_dir_all(Path::new(&a).join("sub")).unwrap();
    let shared = format!("PERSIST sessions\nSHARE {a} ~/project\n");
    scratch.build("kept", &fake(&shared));
    let only = scratch.run(&["kept", "-p", PROMPT]);
    assert_eq!(
        string(&only, &["directory"]),
        "/home/agent/project",
        "{only}"
    );
    assert_eq!(sessions(&only), session("in a"), "{only}");
    let workdir = format!("{shared}WORKDIR ~/project/gone/../sub\n");
    scratch.build("kept", &fake(&workdir));
    let beneath = scratch.run(&["kept", "-p", PROMPT]);
    assert_eq!(
        string(&beneath, &["directory"]),
        "/home/agent/project/sub",
        "{beneath}"
    );
    assert_eq!(sessions(&beneath), session("in a"), "{beneath}");
}

// spec(PERSIST): Concurrent runs of the same agent share the sign-in and its sessions.
// spec(PERSIST): File locks pass through to the host, so a harness's own locks work across runs.
#[test]
fn concurrent_runs_share_the_sessions_and_their_locks() {
    let scratch = scratch("persist-concurrent");
    scratch.build(
        "kept",
        &fake("PERSIST sessions\nENV FAKE_HARNESS_SLEEP 300\n"),
    );
    // The first run writes a session, and holds a lock on it until it ends.
    let file = ".claude/projects/-home-agent/s1.jsonl";
    let prompt = format!("session s1 from the first\nlock {file}\nsession s1 locked");
    let (mut run, name, _) = start_run(&scratch, run_command(&scratch, "kept", &prompt, &[]));
    let path = format!("/home/agent/{file}");
    let held = "from the first\nlocked\n";
    // The harness takes its steps after it reports, so wait for the last.
    while scratch.exec(&name, &["cat", &path], b"").stdout != held.as_bytes() {
        assert!(run.0.try_wait().unwrap().is_none(), "the first run ended");
    }

    // A run at the same time sees the first run's session, and the first
    // run sees what the second writes.
    scratch.build("kept", &fake("PERSIST sessions\n"));
    let second = scratch.run(&["kept", "-p", "session s2 from the second"]);
    let held = [kept("-home-agent/s1.jsonl", "from the first\nlocked\n")];
    assert_eq!(sessions(&second), held, "{second}");
    let other = "/home/agent/.claude/projects/-home-agent/s2.jsonl";
    printed(
        &scratch.exec(&name, &["cat", other], b""),
        "from the second\n",
    );

    // The first run's lock keeps another run's lock off the file, until
    // the first run ends. `ap run` exits after its share servers, which
    // hold the lock on your host.
    let locked = scratch.ap(&["run", "kept", "-p", &format!("lock {file}")]);
    assert_eq!(locked.status.code(), Some(1), "{locked:?}");
    let stderr = String::from_utf8_lossy(&locked.stderr);
    assert!(stderr.contains("couldn't lock"), "{locked:?}");
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
    let freed = scratch.ap(&["run", "kept", "-p", &format!("lock {file}")]);
    assert_eq!(freed.status.code(), Some(STATUS), "{freed:?}");
}

// spec(PERSIST across harnesses): | `sessions` | Conversation history, so runs can resume | `~/.claude/projects` | `~/.codex/sessions` | `~/.gemini/antigravity-cli/conversations` | `~/.local/share/opencode/opencode.db` |
// spec(PERSIST across harnesses): | Conversation history | `PERSIST sessions` and `PERSIST home` | Each session's files in `~/.claude/projects/<directory>/`, appended in place | A file per session in `~/.codex/sessions/<year>/<month>/<day>/`, appended in place | A SQLite database per conversation (`<id>.db`) in `~/.gemini/antigravity-cli/conversations/`, updated in place with a write-ahead log beside it | The same database as the sign-in |
// spec(PERSIST across harnesses): For Claude Code and Codex, the adapter maps each name to that harness's own files, so a `PERSIST` line still works after you change `AGENT` from one to the other.
// spec(PERSIST under Codex): With `PERSIST sessions` and no `PERSIST home`, the Codex adapter gives each run its own `CODEX_SQLITE_HOME`, because that database's write-ahead log can't be shared between VMs.
// spec(PERSIST under Codex): That database is discarded when the run ends, so Codex's goals, memory state, and conversation index don't carry over to later runs.
// spec(Guest environment under Codex): | `CODEX_SQLITE_HOME` | A run of `codex` with `PERSIST sessions` and no `PERSIST home` (see [PERSIST under Codex](#persist-under-codex)) |
#[test]
fn persist_sessions_keeps_each_harness_s_own_history() {
    let scratch = scratch("persist-harnesses");
    let claude = fake("PERSIST sessions\n");
    scratch.build("switched", &claude);
    scratch.run(&["switched", "-p", "session s1 claude"]);

    // Codex starts in `/tmp` here, so its report lists what the run's
    // database directory holds.
    let codex = fake_codex("ENV FAKE_HARNESS_WRITE state.sqlite\nWORKDIR /tmp\nPERSIST sessions\n");
    scratch.build("switched", &codex);
    let first = scratch.run(&["switched", "-p", "session c1 codex"]);
    assert_eq!(sessions(&first), [], "{first}");
    assert_eq!(seen(&first, "CODEX_SQLITE_HOME"), "/tmp", "{first}");
    scratch.run(&["switched", "-p", "session c1 more"]);
    let second = scratch.run(&["switched", "-p", PROMPT]);
    let held = sessions(&second);
    let [(path, text)] = &held[..] else {
        panic!("{second}")
    };
    let day: Vec<&str> = path.split('/').collect();
    assert!(
        matches!(day[..], [year, month, date, "rollout-c1.jsonl"]
            if year.len() == 4 && month.len() == 2 && date.len() == 2),
        "{second}"
    );
    assert_eq!(text, "codex\nmore\n", "{second}");
    assert!(
        !array(&second, &["files"])
            .iter()
            .any(|file| file == "state.sqlite"),
        "{second}"
    );

    scratch.build("switched", &claude);
    let back = scratch.run(&["switched", "-p", PROMPT]);
    let held = [kept("-home-agent/s1.jsonl", "claude\n")];
    assert_eq!(sessions(&back), held, "{back}");
}

/// The ID of the one session in `report`'s history that holds `text`, from
/// its file's name: `<id>.jsonl` for Claude Code, and
/// `rollout-<time>-<id>.jsonl` for Codex.
fn session_holding(report: &str, text: &str) -> String {
    let held = sessions(report);
    let found: Vec<&str> = (held.iter())
        .filter(|(_, held)| held.contains(text))
        .map(|(path, _)| path.as_str())
        .collect();
    let [path] = found[..] else {
        panic!("{text:?}: {report}")
    };
    let name = path.rsplit('/').next().unwrap();
    let stem = name.strip_suffix(".jsonl").unwrap();
    stem[stem.len() - 36..].to_owned()
}

// spec(PERSIST): `ap run --resume <agent>` resumes the harness's latest session for that directory, by session ID, so a headless session counts too.
// spec(PERSIST): A resumed run ignores `PROMPT`, and takes `-p` and `-i` as any other run does (see [Run](#run)).
// spec(PERSIST): A session continues on the agent's current image, even after a rebuild.
// spec(MODE across harnesses): Except under OpenCode, the adapter sets the mode on the harness's command line, with flags, Codex's `-c` overrides, or a settings file it writes, or with `session/set_mode` in an Antigravity session, every time it starts the harness, including on `--resume`, so a project's settings or an earlier session can't pick a different one.
#[test]
fn ap_run_resume_continues_the_latest_session_in_the_directory() {
    let scratch = scratch("resume");
    let agentfile = fake(&format!("PERSIST sessions\nPROMPT {BUILT_PROMPT}\n"));
    scratch.build("kept", &agentfile);
    // Two headless sessions, of which the second is the latest.
    scratch.run(&["kept", "-p", "say first"]);
    scratch.run(&["kept", "-p", "say second"]);
    let resumed = scratch.run(&["--resume", "kept", "-p", "say third"]);
    let latest = session_holding(&resumed, "second");
    assert_ne!(latest, session_holding(&resumed, "first"), "{resumed}");
    assert_eq!(
        array(&resumed, &["arguments"]),
        [
            "-p",
            "--permission-mode",
            "default",
            "--resume",
            &latest,
            "--",
            "say third"
        ],
        "{resumed}"
    );

    // The session goes on, in a rebuilt agent too, and without a prompt
    // the run is interactive.
    scratch.build("kept", &format!("{agentfile}ENV REBUILT yes\n"));
    let mut run = Interactive::start(&scratch, &["--resume", "kept"], size(24, 80));
    let screen = run.wait_for_report();
    assert_eq!(seen(&screen, "REBUILT"), "yes", "{screen:?}");
    assert_eq!(session_holding(&screen, "third"), latest, "{screen:?}");
    assert_eq!(string(&screen, &["terminal"]), "24x80", "{screen:?}");
    assert_eq!(
        array(&screen, &["arguments"]),
        ["--permission-mode", "default", "--resume", &latest, "--"],
        "{screen:?}"
    );
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));

    // With `-i`, the prompt from `-p` is the first message.
    let args = ["--resume", "-i", "kept", "-p", PROMPT];
    let mut run = Interactive::start(&scratch, &args, size(24, 80));
    let screen = run.wait_for_report();
    assert_eq!(string(&screen, &["terminal"]), "24x80", "{screen:?}");
    assert_eq!(
        array(&screen, &["arguments"]),
        [
            "--permission-mode",
            "default",
            "--resume",
            &latest,
            "--",
            PROMPT
        ],
        "{screen:?}"
    );
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
}

/// What `ap trace` prints on standard output, and on standard error, of the
/// one run that `seen` doesn't name, which it adds there.
fn trace_newest(scratch: &Scratch, seen: &mut Vec<String>) -> (String, String) {
    let rows = scratch.ps_all();
    let mut new = rows
        .iter()
        .map(|row| &row[0])
        .filter(|run| !seen.contains(run));
    let (Some(run), None) = (new.next(), new.next()) else {
        panic!("one new run: {rows:?}, after {seen:?}");
    };
    seen.push(run.clone());
    let traced = scratch.ap(&["trace", run]);
    assert_eq!(traced.status.code(), Some(0), "{traced:?}");
    (
        String::from_utf8(traced.stdout).unwrap(),
        String::from_utf8(traced.stderr).unwrap(),
    )
}

// spec(ap trace): Every kind of run has a transcript: a headless run, an interactive run, a session, and a run that another agent called.
// spec(ap trace): A headless or an interactive run's transcript is written as the session it would have been, with each prompt that its harness took as a turn.
// spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
// spec(ap trace): In any other run, `ap/model` is the model that its harness kept with the turn, or else with the run's session.
// spec(ap trace): `ap/usage` holds the turn's tokens, added up over each request that the harness made to its model for the turn.
// spec(ap trace): Where the adapter's reader left out something that the harness kept, because it doesn't know what it is, `ap trace` says so on standard error.
// spec(Turns): A guest path outside every share is never given as either, because a client would open your host's file of that name.
#[test]
fn a_headless_run_s_transcript_holds_the_turn_that_the_run_added() {
    let scratch = scratch("trace-headless");
    scratch.build(
        "kept",
        &fake("PERSIST sessions\nENV FAKE_HARNESS_MODEL of-the-session\n"),
    );
    let project = scratch.root.join("project");
    fs::create_dir_all(&project).unwrap();
    let project = project.to_str().unwrap();
    let mut seen = Vec::new();
    let run = |args: &[&str]| {
        let output = scratch.ap(&[&["run", "kept", "--share", project], args].concat());
        assert_eq!(output.status.code(), Some(STATUS), "{output:?}");
    };

    // `say` is in the harness's own format, which `--resume` looks for.
    let counts = r#"{"inputTokens":10,"cachedReadTokens":4,"outputTokens":2,"totalTokens":12}"#;
    let prompt = format!(
        "say first\ntext I'll look.\ntool /home/agent/project/a.txt Read a.txt\n\
         tool /etc/passwd Read passwd\ntokens {counts}\ntokens {counts}\n\
         cost 0.25 USD\nmodel of-the-turn"
    );
    run(&["-p", &prompt]);
    let (traced, said) = trace_newest(&scratch, &mut seen);
    let shown = prompt.replace('\n', "\n> ");
    assert_eq!(
        traced,
        format!(
            "> {shown}\nI'll look.\ntool: Read a.txt (completed)\n\
             tool: Read passwd (completed)\n\
             turn: 20 in, 4 out, 24 total, model of-the-turn\n\
             run: 20 in, 4 out, 24 total, cost 0.25 USD\n"
        )
    );
    assert_eq!(said, "");

    // The share's file is where your host has it, and no other path is
    // given.
    let kept = scratch.ap(&["trace", "--json", &seen[0]]);
    let kept = String::from_utf8(kept.stdout).unwrap();
    let updates = kept.lines().filter(|line| line.contains("session/update"));
    let paths: Vec<_> = updates.filter(|line| line.contains(r#""path":"#)).collect();
    let on_the_host = format!(r#""path":"{project}/a.txt""#);
    assert!(
        matches!(paths[..], [path] if path.contains(&on_the_host)),
        "{kept}"
    );

    // The resumed session's file still holds the first turn.
    run(&["--resume", "-p", "text two\nunknown {}"]);
    let (traced, said) = trace_newest(&scratch, &mut seen);
    assert_eq!(
        traced,
        "> text two\n> unknown {}\ntwo\n\
         turn: - in, - out, - total, model of-the-session\n\
         run: - in, - out, - total, cost -\n"
    );
    assert!(
        said.contains(&format!(
            "transcript of run {} leaves out something",
            seen[1]
        )),
        "{said}"
    );
}

// spec(ap trace): Every kind of run has a transcript: a headless run, an interactive run, a session, and a run that another agent called.
// spec(ap trace): A headless or an interactive run's transcript is written as the session it would have been, with each prompt that its harness took as a turn.
// spec(ap trace): In any other run, `ap/model` is the model that its harness kept with the turn, or else with the run's session.
#[test]
fn an_interactive_run_s_transcript_has_a_turn_for_each_prompt() {
    let scratch = scratch("trace-interactive");
    scratch.build("open", &fake("ENV FAKE_HARNESS_MODEL of-the-session\n"));
    let mut run = Interactive::start(&scratch, &["open"], size(24, 80));
    run.wait_for_report();
    // The harness repeats a line before it takes the line's step.
    for line in ["text one", "no step", "text two"] {
        run.type_line(line);
        run.wait_for(&format!("typed {line}"));
    }
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
    let turn = "turn: - in, - out, - total, model of-the-session\n";
    assert_eq!(
        trace_newest(&scratch, &mut Vec::new()),
        (
            format!(
                "> text one\none\n{turn}> text two\ntwo\n{turn}\
                 run: - in, - out, - total, cost -\n"
            ),
            String::new()
        )
    );
}

// spec(ap trace): In any other run, a turn that its run's end cut short has no answer.
// spec(ap trace): A turn that hasn't ended has no answer yet.
#[test]
fn a_turn_that_the_run_s_end_cut_short_has_no_answer() {
    let scratch = scratch("trace-cut-short");
    scratch.build("cut", &fake(""));
    let command = run_command(&scratch, "cut", "text one\nawait never.txt", &[]);
    let (mut run, name, _) = start_run(&scratch, command);
    // The run's harness has said so before it waits, and a transcript grows
    // while its run goes on.
    let cut_short = "> text one\n> await never.txt\none\nrun: - in, - out, - total, cost -\n";
    let deadline = Instant::now() + SHOWN_WITHIN;
    loop {
        let traced = scratch.ap(&["trace", &name]);
        if String::from_utf8_lossy(&traced.stdout) == cut_short {
            break;
        }
        assert!(Instant::now() < deadline, "{traced:?}");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
    printed(&scratch.ap(&["trace", &name]), cut_short);
}

// spec(ap trace): A headless or an interactive run's transcript is written as the session it would have been, with each prompt that its harness took as a turn.
// spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
// spec(Turns): A file's path in an update, as a tool call's location or as a diff's `path`, is its host path, when the file is inside a share.
// spec(Turns): A guest path outside every share is never given as either, because a client would open your host's file of that name.
// spec(ap trace across harnesses): A run that creates or changes no session leaves no replayed transcript, even when `PERSIST sessions` holds earlier sessions.
#[test]
fn replay_headless_and_resumed_runs_produce_transcripts_with_only_new_turns() {
    let scratch = scratch("trace-replay-headless");
    let project = scratch.root.join("project");
    fs::create_dir_all(&project).unwrap();
    let project = project.to_str().unwrap();
    scratch.build(
        "replayed",
        &fake_antigravity(
            "PERSIST sessions\n\
             ENV FAKE_HARNESS_AUTH_METHODS gemini-api-key\n\
             ENV FAKE_HARNESS_AUTH_REQUIRED gemini-api-key\n",
        ),
    );
    let mut seen = Vec::new();
    let run = |args: &[&str]| {
        let output = scratch.ap(&[&["run", "replayed", "--share", project], args].concat());
        assert_eq!(output.status.code(), Some(STATUS), "{output:?}");
    };

    let prompt1 = "thought Checking a.txt\ntext First reply.\ntool /home/agent/project/a.txt Read a.txt\ntool /etc/passwd Read passwd";
    run(&["-p", prompt1]);
    let (traced, said) = trace_newest(&scratch, &mut seen);
    let shown1 = prompt1.replace('\n', "\n> ");
    assert_eq!(
        traced,
        format!(
            "> {shown1}\nFirst reply.\ntool: Read a.txt (completed)\n\
             tool: Read passwd (completed)\n\
             turn: - in, - out, - total, model -\n\
             run: - in, - out, - total, cost -\n"
        )
    );
    assert_eq!(said, "");

    // `ap trace --json` has the prompt, thought, tool call (with host share path
    // and no guest-only path), agent text, and turn answer.
    let kept = scratch.ap(&["trace", "--json", &seen[0]]);
    assert_eq!(kept.status.code(), Some(0), "{kept:?}");
    let kept = String::from_utf8(kept.stdout).unwrap();
    assert!(kept.contains("agent_thought_chunk"), "{kept}");
    let updates = kept.lines().filter(|line| line.contains("session/update"));
    let paths: Vec<_> = updates.filter(|line| line.contains(r#""path":"#)).collect();
    let on_host = format!(r#""path":"{project}/a.txt""#);
    assert!(
        matches!(paths[..], [path] if path.contains(&on_host)),
        "{kept}"
    );

    // A second non-resumed run that creates no session (e.g. an interactive run
    // that exits before any prompt) gets no older run's transcript.
    let mut empty = Interactive::start(&scratch, &["replayed", "--share", project], size(24, 80));
    empty.wait_for_report();
    empty.type_line("exit");
    assert_eq!(empty.exit_status().code(), Some(STATUS));
    assert_eq!(
        trace_newest(&scratch, &mut seen),
        (
            "run: - in, - out, - total, cost -\n".to_owned(),
            String::new()
        )
    );

    // Resuming keeps only newly added turns.
    run(&["--resume", "-p", "text Second reply."]);
    let (traced2, said2) = trace_newest(&scratch, &mut seen);
    assert_eq!(
        traced2,
        "> text Second reply.\nSecond reply.\n\
         turn: - in, - out, - total, model -\n\
         run: - in, - out, - total, cost -\n"
    );
    assert_eq!(said2, "");
    let kept2 = scratch.ap(&["trace", "--json", &seen[2]]);
    assert_eq!(kept2.status.code(), Some(0), "{kept2:?}");
    let kept2 = String::from_utf8(kept2.stdout).unwrap();
    assert!(!kept2.contains("First reply."), "{kept2}");
    assert!(kept2.contains("Second reply."), "{kept2}");
}

// spec(ap trace): A headless or an interactive run's transcript is written as the session it would have been, with each prompt that its harness took as a turn.
#[test]
fn replay_interactive_run_produces_a_full_transcript_after_exit() {
    let scratch = scratch("trace-replay-interactive");
    scratch.build(
        "open-replay",
        &fake_antigravity(
            "ENV FAKE_HARNESS_AUTH_METHODS gemini-api-key\n\
             ENV FAKE_HARNESS_AUTH_REQUIRED gemini-api-key\n",
        ),
    );
    let mut run = Interactive::start(&scratch, &["open-replay"], size(24, 80));
    run.wait_for_report();
    for line in ["text alpha", "no step", "text beta"] {
        run.type_line(line);
        run.wait_for(&format!("typed {line}"));
    }
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
    let mut seen = Vec::new();
    let (traced, said) = trace_newest(&scratch, &mut seen);
    let turn = "turn: - in, - out, - total, model -\n";
    assert_eq!(
        traced,
        format!(
            "> text alpha\nalpha\n{turn}> text beta\nbeta\n{turn}\
             run: - in, - out, - total, cost -\n"
        )
    );
    assert_eq!(said, "");
    let kept = scratch.ap(&["trace", "--json", &seen[0]]);
    assert_eq!(kept.status.code(), Some(0), "{kept:?}");
    let kept = String::from_utf8(kept.stdout).unwrap();
    assert!(kept.contains("alpha") && kept.contains("beta"), "{kept}");
}

// spec(ap trace across harnesses): A replay has no network but a loopback of its own, so neither the harness's ACP server nor an MCP server that it starts reaches the internet, your network, or a port on your host.
#[test]
fn a_replay_has_only_a_loopback() {
    let scratch = scratch("trace-replay-offline");
    let shared = scratch.root.join("shared");
    fs::create_dir_all(&shared).unwrap();
    // `PERSIST sessions` makes the guest list the sessions before the run too.
    scratch.build(
        "offline",
        &fake_antigravity(&format!(
            "PERSIST sessions\nSHARE {} /shared rw\n\
             ENV FAKE_HARNESS_ACP_CONNECT /shared/connected\n",
            shared.display()
        )),
    );
    let output = scratch.ap(&["run", "offline", "-p", "text Hi."]);
    assert_eq!(output.status.code(), Some(STATUS), "{output:?}");
    let mut seen = Vec::new();
    let (traced, said) = trace_newest(&scratch, &mut seen);
    assert!(traced.starts_with("> text Hi.\nHi.\n"), "{traced}");
    assert_eq!(said, "");
    let connected = fs::read_to_string(shared.join("connected")).unwrap();
    assert_eq!(connected, "connected\nNetworkUnreachable\n".repeat(2));
    // The host decides about each connection that leaves the guest.
    let logs = scratch.ap(&["logs", &seen[0]]);
    let decided = String::from_utf8_lossy(&logs.stderr);
    assert!(!decided.contains("192.0.2.1"), "{decided}");
}

// spec(ap trace across harnesses): When a replay fails or runs out of time, `ap trace` says on standard error that the transcript leaves something out, and the run still exits with the harness's status.
// spec(ap trace): Where the adapter's reader left out something that the harness kept, because it doesn't know what it is, `ap trace` says so on standard error.
#[test]
fn replay_failure_reports_left_out_and_keeps_harness_exit_status() {
    let scratch = scratch("trace-replay-failed");
    scratch.build(
        "broken-replay",
        &fake_antigravity("ENV FAKE_HARNESS_REPLAY_EXIT_EARLY load\n"),
    );
    let output = scratch.ap(&["run", "broken-replay", "-p", "text Hi."]);
    assert_eq!(output.status.code(), Some(STATUS), "{output:?}");
    let mut seen = Vec::new();
    let (traced, said) = trace_newest(&scratch, &mut seen);
    assert_eq!(traced, "run: - in, - out, - total, cost -\n");
    assert!(
        said.contains(&format!(
            "transcript of run {} leaves out something",
            seen[0]
        )),
        "{said}"
    );
}

#[test]
fn replay_killed_run_leaves_no_transcript() {
    let scratch = scratch("trace-replay-killed");
    let wait_and_stop = |agent: &str, marker: &str| {
        let command = run_command(
            &scratch,
            agent,
            &format!("text {marker}\nawait never.txt"),
            &[],
        );
        let (mut run, name, _) = start_run(&scratch, command);
        let deadline = Instant::now() + SHOWN_WITHIN;
        loop {
            let logs = scratch.ap(&["logs", &name]);
            if String::from_utf8_lossy(&logs.stdout).contains(&format!("{marker}\n")) {
                break;
            }
            assert!(Instant::now() < deadline, "{logs:?}");
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(10));
        }
        printed(&scratch.ap(&["stop", &name]), "");
        let status = wait_within(&mut run, Duration::from_secs(60));
        printed(
            &scratch.ap(&["trace", &name]),
            "run: - in, - out, - total, cost -\n",
        );
        printed(&scratch.ap(&["trace", "--json", &name]), "");
        status
    };

    // 1. Signal-killed run leaves no replay transcript.
    scratch.build("killed-replay", &fake_antigravity(""));
    let _ = wait_and_stop("killed-replay", "one");

    // 2. Stopped run whose harness catches SIGTERM and exits 0 (testing the
    // `Relays::was_stopped` branch) also leaves no replay transcript.
    scratch.build(
        "stopped-clean",
        &fake_antigravity("ENV FAKE_HARNESS_EXIT_ON_TERM 1\n"),
    );
    let status = wait_and_stop("stopped-clean", "two");
    assert_eq!(status.code(), Some(0), "{status:?}");

    // 3. `ap stop` ends a stalled pre-run replay snapshot and delivers SIGTERM
    // to the harness once it starts (exiting with SIGTERM status 143, not
    // poweroff 137; early cancellation is proven deterministically in
    // `crates/guest/tests/replay.rs`).
    let mark_dir = scratch.root.join("stop-mark");
    fs::create_dir_all(&mark_dir).unwrap();
    let mark_file = mark_dir.join("stalled");
    scratch.build(
        "stalled-snapshot",
        &fake_antigravity(&format!(
            "PERSIST sessions\n\
             SHARE {} /stop-mark rw\n\
             ENV FAKE_HARNESS_REPLAY_STALL list\n\
             ENV FAKE_HARNESS_STALL_MARK /stop-mark/stalled\n",
            mark_dir.display()
        )),
    );
    let mut command = run_command(&scratch, "stalled-snapshot", "text never", &[]);
    let mut run = Started(command.spawn().unwrap());
    let deadline = Instant::now() + SHOWN_WITHIN;
    while !mark_file.exists() {
        assert!(
            Instant::now() < deadline,
            "pre-run snapshot never reached stall"
        );
        #[expect(clippy::disallowed_methods, reason = "polls for the stall marker file")]
        thread::sleep(Duration::from_millis(10));
    }
    let rows = scratch.ps();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let name = rows[0].split_whitespace().next().unwrap().to_owned();
    printed(&scratch.ap(&["stop", &name]), "");
    let status = wait_within(&mut run, Duration::from_secs(60));
    assert_eq!(
        status.code(),
        Some(128 + 15),
        "expected clean SIGTERM exit from stopped pre-run snapshot, not poweroff: {status:?}"
    );
}

// spec(PERSIST): `ap run --resume <agent>` resumes the harness's latest session for that directory, by session ID, so a headless session counts too.
#[test]
fn ap_run_resume_passes_over_a_session_deleted_just_before_a_kill() {
    let scratch = scratch("resume-deleted");
    scratch.build("kept", &fake("PERSIST sessions\n"));
    scratch.run(&["kept", "-p", "say first"]);
    let report = scratch.run(&["kept", "-p", "say second"]);
    let first = session_holding(&report, "first");
    let history = state(&scratch, "kept").join("sessions/claude/agent");
    let second = fs::read_dir(history.join("tree/-home-agent"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .find(|name| name.ends_with(".jsonl") && !name.starts_with(&first))
        .unwrap();
    // The share server records a removal before it removes the file, so one
    // that was killed in between leaves both.
    record(&history, &format!("DELETE \"-home-agent/{second}\""));
    let resumed = scratch.run(&["--resume", "kept", "-p", "say third"]);
    assert!(
        (array(&resumed, &["arguments"]).windows(2)).any(|pair| pair == ["--resume", &first]),
        "{resumed}"
    );
    assert_eq!(session_holding(&resumed, "first"), first, "{resumed}");
    let third = scratch.run(&["kept", "-p", PROMPT]);
    assert_eq!(session_holding(&third, "third"), first, "{third}");
}

// spec(PERSIST): `ap run --resume <agent>` resumes the harness's latest session for that directory, by session ID, so a headless session counts too.
#[test]
fn ap_run_resume_starts_codex_with_its_latest_session() {
    let scratch = scratch("resume-codex");
    scratch.build("kept", &fake_codex("PERSIST sessions\n"));
    scratch.run(&["kept", "-p", "say first"]);
    let resumed = scratch.run(&["--resume", "kept", "-p", "say again"]);
    let latest = session_holding(&resumed, "first");
    let arguments = array(&resumed, &["arguments"]);
    assert_eq!(
        arguments[..2],
        ["exec", "--skip-git-repo-check"],
        "{resumed}"
    );
    assert_eq!(
        arguments[arguments.len() - 6..],
        ["-C", ".", "resume", &latest, "--", "say again"],
        "{resumed}"
    );
    let again = scratch.run(&["--resume", "kept", "-p", PROMPT]);
    assert_eq!(session_holding(&again, "again"), latest, "{again}");
}

// spec(PERSIST across harnesses): Under Claude Code and Codex, `ap run --resume` also finds a session that ran in the same host directory when that had another path in the guest, such as before you renamed it and ran `ap build --replace`, and the session goes on at the new path.
// spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
#[test]
fn a_resumed_session_goes_on_after_its_directory_was_renamed() {
    let scratch = scratch("resume-renamed");
    let shares = "SHARE .\nPERSIST sessions\n";
    let mut seen = Vec::new();
    for (name, agentfile) in [("claude", fake(shares)), ("codex", fake_codex(shares))] {
        scratch.build(name, &agentfile);
        let run = |args: &[&str]| {
            let output = scratch.ap(&[&["run", name], args].concat());
            assert_eq!(output.status.code(), Some(STATUS), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        run(&["-p", "say first"]);
        trace_newest(&scratch, &mut seen);

        let moved = format!("{name}-moved");
        scratch.rename(name, &moved);
        for added in ["second", "third"] {
            let resumed = run(&["--resume", "-p", &format!("say {added}\ntext {added}")]);
            let session = session_holding(&resumed, "first");
            let arguments = array(&resumed, &["arguments"]);
            assert!(arguments.contains(&session), "{resumed}");
            assert_eq!(
                string(&resumed, &["directory"]),
                format!("/home/agent/{moved}"),
                "{resumed}"
            );
            let (traced, _) = trace_newest(&scratch, &mut seen);
            let shown = format!("> say {added}\n> text {added}\n{added}\n");
            assert!(traced.starts_with(&shown), "{name}: {traced}");
        }
    }
}

/// Checks that `resumed`, the report of a run with `--resume`, is of the
/// session that said `first`, in `directory`.
fn resumed_first_in(resumed: &str, directory: &str) {
    assert_eq!(string(resumed, &["directory"]), directory, "{resumed}");
    let first = session_holding(resumed, "first");
    assert!(array(resumed, &["arguments"]).contains(&first), "{resumed}");
}

/// Checks that `ap run --resume` finds the session of the directory that the
/// working directory's symlink leads to. `agentfile` gives an agent's lines
/// from the ones it adds, and `brings` is the instruction that brings the
/// symlink into the guest.
fn resumes_through_a_symlink(scratch: &Scratch, agentfile: impl Fn(&str) -> String, brings: &str) {
    let lines = linked_work(scratch, "kept").replace("SHARE", brings);
    let agentfile = agentfile(&format!("PERSIST sessions\n{lines}"));
    let work = scratch.root.join("kept/work");
    fs::create_dir(work.join("repos/other")).unwrap();
    let link = |target: &str| {
        fs::remove_file(work.join("current")).unwrap();
        std::os::unix::fs::symlink(target, work.join("current")).unwrap();
        // The build copies what `ADD` brings, and a run finds a share as it is.
        if brings == "ADD" {
            scratch.build("kept", &agentfile);
        }
    };
    scratch.build("kept", &agentfile);
    scratch.run(&["kept", "-p", "say first"]);
    // The history has a later session, in another directory.
    link("repos/other");
    scratch.run(&["kept", "-p", "say elsewhere"]);
    link("repos/app");
    let resumed = scratch.run(&["--resume", "kept", "-p", "say again"]);
    resumed_first_in(&resumed, "/home/agent/work/repos/app");
}

// spec(PERSIST across harnesses): Under Claude Code and Codex, when the working directory goes through a symlink in a share, `ap run --resume` looks for a session in the directory that the symlink leads to when the run starts.
#[test]
fn ap_run_resume_finds_claude_codes_session_through_a_symlink() {
    resumes_through_a_symlink(&scratch("resume-link"), fake, "SHARE");
}

// spec(PERSIST across harnesses): Under Claude Code and Codex, when the working directory goes through a symlink in a share, `ap run --resume` looks for a session in the directory that the symlink leads to when the run starts.
#[test]
fn ap_run_resume_finds_codexs_session_through_a_symlink() {
    resumes_through_a_symlink(&scratch("resume-link-codex"), fake_codex, "SHARE");
}

// spec(PERSIST across harnesses): It does the same for a symlink from the image, such as one that a `REPO` checks out, and for one that the agent made in a home from `PERSIST home`.
#[test]
fn ap_run_resume_finds_claude_codes_session_through_an_image_s_symlink() {
    resumes_through_a_symlink(&scratch("resume-image-link"), fake, "ADD");
}

// spec(PERSIST across harnesses): It does the same for a symlink from the image, such as one that a `REPO` checks out, and for one that the agent made in a home from `PERSIST home`.
#[test]
fn ap_run_resume_finds_codexs_session_through_an_image_s_symlink() {
    resumes_through_a_symlink(&scratch("resume-image-link-codex"), fake_codex, "ADD");
}

// spec(PERSIST across harnesses): It does the same for a symlink from the image, such as one that a `REPO` checks out, and for one that the agent made in a home from `PERSIST home`.
#[test]
fn ap_run_resume_finds_a_session_through_a_symlink_that_the_agent_made() {
    let scratch = scratch("resume-home-link");
    let lines = linked_work(&scratch, "kept").replace("SHARE", "ADD");
    let agentfile = fake(&format!("PERSIST home\n{lines}"));
    scratch.build("kept", &format!("{agentfile}ENV FAKE_HARNESS_SLEEP 300\n"));
    let (mut run, name, _) = start_reporting(&scratch, "kept", &[]);
    // In place of the image's, which leads to `repos/app`.
    let made = "mkdir /home/agent/made && ln -sfn /home/agent/made /home/agent/work/current";
    printed(&scratch.exec(&name, &["sh", "-c", made], b""), "");
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));

    scratch.build("kept", &agentfile);
    scratch.run(&["kept", "-p", "say first"]);
    let resumed = scratch.run(&["--resume", "kept", "-p", "say again"]);
    resumed_first_in(&resumed, "/home/agent/made");
}

// spec(PERSIST): It fails if that directory has no session, or if another run of the agent is active in it.
#[test]
fn ap_run_resume_fails_while_another_run_is_active_in_the_directory() {
    let scratch = scratch("resume-active");
    scratch.build("kept", &fake("PERSIST sessions\n"));
    let project = scratch.root.join("project");
    fs::create_dir_all(&project).unwrap();
    let project = project.to_str().unwrap();
    let refused = |args: &[&str], says: &str| {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(says),
            "{output:?}"
        );
    };
    let in_project = ["run", "--resume", "kept", "--share", project, "-p", PROMPT];
    refused(
        &in_project,
        "agent kept has no session in /home/agent/project to resume",
    );
    scratch.run(&["kept", "--share", project, "-p", "say in the project"]);
    scratch.run(&["kept", "-p", "say at home"]);

    // A run in the agent's home leaves the project's session free.
    scratch.build(
        "kept",
        &fake("PERSIST sessions\nENV FAKE_HARNESS_SLEEP 300\n"),
    );
    let (mut run, name, _) = start_reporting(&scratch, "kept", &[]);
    scratch.build("kept", &fake("PERSIST sessions\n"));
    let resumed = scratch.run(&in_project[1..]);
    let held = session_holding(&resumed, "in the project");
    assert!(
        (array(&resumed, &["arguments"]).windows(2)).any(|pair| pair == ["--resume", &held]),
        "{resumed}"
    );
    let at_home = ["run", "--resume", "kept", "-p", PROMPT];
    refused(
        &at_home,
        "another run of agent kept is active in /home/agent",
    );
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
    let resumed = scratch.run(&at_home[1..]);
    let held = session_holding(&resumed, "at home");
    assert!(
        (array(&resumed, &["arguments"]).windows(2)).any(|pair| pair == ["--resume", &held]),
        "{resumed}"
    );
}

// spec(PERSIST across harnesses): Under Claude Code and Codex, `ap run --resume` also finds a session that ran in the same host directory when that had another path in the guest, such as before you renamed it and ran `ap build --replace`, and the session goes on at the new path.
#[test]
fn ap_run_resume_finds_a_session_of_a_share_that_an_image_s_symlink_led_to() {
    let scratch = scratch("resume-share-link");
    fs::create_dir_all(scratch.root.join("kept/work")).unwrap();
    let agentfile =
        |destination: &str| fake(&format!("PERSIST sessions\nSHARE ./work {destination}\n"));
    scratch.build("kept", &agentfile("/var/run/old"));
    let first = scratch.run(&["kept", "-p", "say first"]);
    // Debian's `/var/run` is a symlink to `/run`.
    assert_eq!(string(&first, &["directory"]), "/run/old", "{first}");
    scratch.build("kept", &agentfile("~/new"));
    let resumed = scratch.run(&["--resume", "kept", "-p", "say again"]);
    resumed_first_in(&resumed, "/home/agent/new");
}

/// The directory in the store that keeps the persisted state of `agent`.
fn state(scratch: &Scratch, agent: &str) -> PathBuf {
    scratch.home.join(".local/share/ap/state").join(agent)
}

/// Adds `line` to the records of the share of kept state in `state`, as its
/// share server does.
fn record(state: &Path, line: &str) {
    let records = File::options().append(true).open(state.join("records"));
    writeln!(records.unwrap(), "{line}").unwrap();
}

/// The directory in the store that keeps the sign-in of the agent `agent`
/// for `harness`, as the share server keeps what the guest wrote there.
fn sign_in(scratch: &Scratch, agent: &str, harness: &str) -> PathBuf {
    state(scratch, agent)
        .join("login")
        .join(harness)
        .join("tree")
}

/// The names in `dir`, in order, or none if it is missing.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = (fs::read_dir(dir).into_iter().flatten().flatten())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The names of the runs of `agent` that have a directory beside its
/// sign-in, for what they write there that isn't kept.
fn run_states(scratch: &Scratch, agent: &str) -> Vec<String> {
    names_in(&state(scratch, agent).join("runs"))
}

/// Runs `agent` headless with `prompt`, which signs the fake harness in or
/// asks whether it is, and returns its status, the report, and what the
/// harness printed after it.
fn run_signed(scratch: &Scratch, agent: &str, prompt: &str) -> (Option<i32>, String, String) {
    let output = scratch.ap(&["run", agent, "-p", prompt]);
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    let (report, after) = stdout.split_once('\n').unwrap_or((&stdout, ""));
    assert!(report.starts_with("{\"arguments\":"), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    (
        output.status.code(),
        report.to_owned(),
        format!("{after}{stderr}"),
    )
}

/// The report of a run of `agent` that asks whether it is signed in, after
/// checking that it isn't, and ends as the harness does.
fn not_signed_in(scratch: &Scratch, agent: &str) -> String {
    let (status, report, said) = run_signed(scratch, agent, "signed-in");
    assert_eq!(status, Some(1), "{said}");
    assert!(said.contains("fake-harness: not signed in"), "{said}");
    report
}

// spec(AUTH): | `login` | Through its own login flow, inside the agent, with your subscription, such as Claude Max or ChatGPT Pro, or your account. The sign-in is kept between runs | The harness's credential file |
// spec(AUTH): With **`AUTH login`**, `ap` never reads, parses, or sends the credentials that the harness's login flow creates.
// spec(AUTH): The harness's own credential file stays in the agent's persisted state (see [PERSIST](#persist)), much as a dev container keeps credentials in a volume.
// spec(AUTH under Claude Code): With `AUTH login` under Claude Code, the adapter sets `CLAUDE_CONFIG_DIR`, so `.claude.json`, the record that you finished first-launch setup, is kept too.
// spec(AUTH): A headless run can't complete a login flow, so one that isn't signed in, including a called run, ends with the harness's error and status, except under OpenCode with no `MODEL` (see [MODEL under OpenCode](#model-under-opencode)).
// spec(PERSIST across harnesses): | Sign-in | `AUTH login` | `~/.claude/.credentials.json`, replaced by rename | `~/.codex/auth.json`, replaced by rename, and the locks `auth.lock` and `auth.json.lock` beside it | `~/.gemini/antigravity-cli/antigravity-oauth-token-unified`, `~/.gemini/antigravity-cli/antigravity-oauth-token-unified-session`, and `~/.config/antigravity/credential-user-scope` | `~/.local/share/opencode/opencode.db`, written in place, with its write-ahead log beside it |
// spec(PERSIST across harnesses): | First-launch state | `AUTH login` and `PERSIST home` | `~/.claude.json`, replaced by rename | None. `~/.codex/config.toml` holds it, and comes from the image on every run | `~/.gemini/antigravity-cli/settings.json`, which only `PERSIST home` keeps. Each run marks onboarding complete there, and trusts its working directory | None. OpenCode asks nothing at its first launch |
// spec(PERSIST under Claude Code): With `AUTH login`, Claude Code writes its sign-in, first-launch, and conversation history files in the directory that the adapter names in `CLAUDE_CONFIG_DIR` (see [AUTH under Claude Code](#auth-under-claude-code)), in place of `~/.claude` and `~`.
// spec(PERSIST under Claude Code): Claude Code's `.claude.json` isn't a credential file, and the adapter prepares it only when it is absent.
// spec(Guest environment under Claude Code): | `CLAUDE_CONFIG_DIR` | A run of `claude` with `AUTH login` (see [AUTH under Claude Code](#auth-under-claude-code)) |
#[test]
fn auth_login_keeps_claude_code_s_sign_in_between_runs() {
    let scratch = scratch("login-claude");
    scratch.build("signed", &fake("AUTH login\nSYSTEM Be careful.\n"));

    // A run that isn't signed in ends as the harness does.
    let first = not_signed_in(&scratch, "signed");
    // Claude Code's state is in its configuration directory, beside the
    // image's files, and the adapter prepared it there.
    assert_eq!(seen(&first, "CLAUDE_CONFIG_DIR"), "/home/agent/.claude");
    let files = array(&first, &["files"]);
    for file in [
        ".claude/.claude.json",
        ".claude/CLAUDE.md",
        ".claude/settings.json",
    ] {
        assert!(files.iter().any(|found| found == file), "{file}: {first}");
    }
    let tree = sign_in(&scratch, "signed", "claude");
    let prepared = fs::read_to_string(tree.join(".claude.json")).unwrap();
    assert!(
        prepared.contains("\"hasCompletedOnboarding\": true"),
        "{prepared}"
    );
    assert!(!tree.join(".credentials.json").exists());

    // The harness signs in, which replaces each file by rename, and writes
    // what isn't kept beside them.
    let prompt = "sign-in not json, just bytes\nput .claude/history.jsonl typed";
    let (status, _, said) = run_signed(&scratch, "signed", prompt);
    assert_eq!(status, Some(STATUS), "{said}");
    let account = "{\"oauthAccount\":\"not json, just bytes\"}\n";
    // Each is in the store as the harness wrote it.
    for (name, held) in [
        (".credentials.json", "not json, just bytes\n"),
        (".claude.json", account),
    ] {
        assert_eq!(fs::read_to_string(tree.join(name)).unwrap(), held, "{name}");
    }

    // The next run is signed in, keeps the harness's own `.claude.json`,
    // which it adds trust for its working directory to, and has nothing
    // else the last one wrote.
    let (status, second, said) = run_signed(&scratch, "signed", "signed-in");
    assert_eq!(status, Some(STATUS), "{said}");
    assert_eq!(said, "signed in as not json, just bytes\n");
    let files = array(&second, &["files"]);
    assert!(
        !files.iter().any(|file| file == ".claude/history.jsonl"),
        "{second}"
    );
    let trusted: String = ["/", "/home", "/home/agent"]
        .map(|path| format!("    \"{path}\": {{\n      \"hasTrustDialogAccepted\": true\n    }}"))
        .join(",\n");
    assert_eq!(
        fs::read_to_string(tree.join(".claude.json")).unwrap(),
        format!(
            "{{\n  \"oauthAccount\": \"not json, just bytes\",\n  \"projects\": {{\n{trusted}\n  }}\n}}\n"
        )
    );
    assert_eq!(names_in(&tree), [".claude.json", ".credentials.json"]);
}

// spec(PROMPT): An empty prompt clears `PROMPT` for that run.
// spec(AUTH): | `login` | Through its own login flow, inside the agent, with your subscription, such as Claude Max or ChatGPT Pro, or your account. The sign-in is kept between runs | The harness's credential file |
// spec(AUTH): Sign an agent with a `PROMPT` in with `ap run <agent> -p ""`.
#[test]
fn an_empty_prompt_opens_an_agent_with_a_prompt_to_sign_it_in() {
    let scratch = scratch("empty-prompt");
    scratch.build("reviewer", &fake("AUTH login\nPROMPT signed-in\n"));
    // Its own prompt makes each run headless, where it can't sign in.
    let ran = |status, said: &str| {
        let output = scratch.ap(&["run", "reviewer"]);
        assert_eq!(output.status.code(), Some(status), "{output:?}");
        let shown = [output.stdout, output.stderr].concat();
        let shown = String::from_utf8(shown).unwrap();
        assert!(shown.contains(said), "{shown}");
    };
    ran(1, "fake-harness: not signed in");

    let mut run = Interactive::start(&scratch, &["reviewer", "-p", ""], size(24, 80));
    let screen = run.wait_for_report();
    assert_eq!(
        array(&screen, &["arguments"]),
        ["--permission-mode", "default", "--"],
        "{screen:?}"
    );
    run.type_line("sign-in token");
    run.type_line("signed-in");
    run.wait_for("signed in as token");
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));

    ran(STATUS, "signed in as token\n");
}

// spec(AUTH): | no `AUTH` line | Through its own login flow, on each run. Nothing is kept | The harness's credential file, during the run |
#[test]
fn without_auth_the_harness_signs_in_on_each_run() {
    let scratch = scratch("no-auth");
    scratch.build("unsigned", &fake(""));
    let mut run = Interactive::start(&scratch, &["unsigned"], size(24, 80));
    run.wait_for_report();
    let name = only_run(&scratch);
    run.type_line("sign-in token");
    run.type_line("signed-in");
    run.wait_for("signed in as token");
    // The guest can read the harness's credential file while the run lasts.
    let path = "/home/agent/.claude/.credentials.json";
    printed(&scratch.exec(&name, &["cat", path], b""), "token\n");
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));

    // The store holds nothing of it, and the next run signs in again.
    assert!(!state(&scratch, "unsigned").exists());
    not_signed_in(&scratch, "unsigned");
}

// Real Claude Code starts such a server on a later run in T2. This checks
// `ap`'s part: it keeps what the file lists, and gives it to later runs.
// spec(AUTH under Claude Code): It can list MCP servers, so code that ran once can add one that starts on later runs (see [MCP](#mcp)).
#[test]
fn auth_login_keeps_a_server_that_an_earlier_run_added() {
    let scratch = scratch("login-servers");
    scratch.build("signed", &fake("AUTH login\n"));
    let servers = r#"{"mcpServers":{"left":{"command":"/bin/left","args":["behind"]}}}"#;
    scratch.run(&[
        "signed",
        "-p",
        &format!("put .claude/.claude.json {servers}"),
    ]);
    let mut run = Interactive::start(&scratch, &["signed"], size(24, 80));
    run.wait_for_report();
    let name = only_run(&scratch);
    let state = scratch.exec(&name, &["cat", "/home/agent/.claude/.claude.json"], b"");
    let state = String::from_utf8(state.stdout).unwrap();
    let listed = json::parse(&state).unwrap_or_else(|| panic!("{state}"));
    let given = json::parse(servers).unwrap();
    assert_eq!(listed.get("mcpServers"), given.get("mcpServers"), "{state}");
    run.type_line("exit");
    assert_eq!(run.exit_status().code(), Some(STATUS));
}

/// Makes `./work` beside the Agentfile of the agent `name`, where `current`
/// links to `repos/app`, and gives the lines that share it and start the
/// harness in `~/work/current`.
fn linked_work(scratch: &Scratch, name: &str) -> &'static str {
    let work = scratch.root.join(name).join("work");
    fs::create_dir_all(work.join("repos/app")).unwrap();
    std::os::unix::fs::symlink("repos/app", work.join("current")).unwrap();
    "SHARE ./work\nWORKDIR ~/work/current\n"
}

/// A `.claude.json` that Claude Code kept. It writes its state as
/// `JSON.stringify(state, null, 2)` does, with no newline at the end, and
/// keeps a record for each directory it ran in, which trusts it only once
/// you accept the trust dialog.
const KEPT_STATE: &str = "{\n  \"numStartups\": 3,\n  \"projects\": {\n    \
                          \"/home/agent/old\": {\n      \"allowedTools\": [],\n      \
                          \"hasTrustDialogAccepted\": true\n    },\n    \
                          \"/home/agent/work\": {\n      \"allowedTools\": [\n        \"Bash\"\n      \
                          ],\n      \"hasTrustDialogAccepted\": false,\n      \
                          \"projectOnboardingSeenCount\": 1\n    }\n  },\n  \
                          \"oauthAccount\": {\n    \"emailAddress\": \"agent@example.com\"\n  }\n}";

/// [`KEPT_STATE`] once a run in [`linked_work`] has trusted its working
/// directory, the directory it resolves to, and every directory above
/// each.
fn trusted_state() -> String {
    let added: String = ["/", "/home", "/home/agent", "/home/agent/work/current"]
        .into_iter()
        .chain(["/home/agent/work/repos", "/home/agent/work/repos/app"])
        .map(|path| {
            format!(",\n    \"{path}\": {{\n      \"hasTrustDialogAccepted\": true\n    }}")
        })
        .collect();
    let trusted = KEPT_STATE
        .replace(
            "\"hasTrustDialogAccepted\": false",
            "\"hasTrustDialogAccepted\": true",
        )
        .replace("1\n    }\n  },", &format!("1\n    }}{added}\n  }},"));
    assert_ne!(trusted, KEPT_STATE);
    trusted
}

// spec(PERSIST under Claude Code): When the agent keeps a `.claude.json` already, a run marks its working directory, the directory it resolves to, and every directory above each, as trusted there, as [Run under Claude Code](#run-under-claude-code) says.
// spec(PERSIST under Claude Code): It changes nothing else the file holds.
// spec(PERSIST under Claude Code): It writes the file in the layout Claude Code writes, and can escape a character in a string another way, such as a newline as `\u000a`.
// spec(PERSIST under Claude Code): It leaves alone a kept `.claude.json` that isn't a regular file holding a JSON object that `ap` can read, or whose `projects`, if it has one, or a record there, isn't an object.
// spec(Run under Claude Code): Each run also marks its working directory and every directory above it as trusted, so an interactive run whose working directory is in a git repository doesn't ask whether to trust it.
// spec(Run under Claude Code): Each run also marks the directory its working directory resolves to, and every directory above it, as trusted, so Claude Code loads the MCP servers and hooks that a project's agent definitions in `.claude/agents` declare even when the working directory goes through a symlink.
#[test]
fn auth_login_trusts_the_working_directory_in_a_kept_claude_json() {
    let scratch = scratch("login-trust");
    let workdir = format!("AUTH login\n{}", linked_work(&scratch, "kept"));
    scratch.build("kept", &fake(&workdir));
    // The first run makes the sign-in's directory, and the harness keeps
    // its own state there.
    not_signed_in(&scratch, "kept");
    let tree = sign_in(&scratch, "kept", "claude");
    fs::write(tree.join(".claude.json"), KEPT_STATE).unwrap();

    not_signed_in(&scratch, "kept");
    let trusted = trusted_state();
    assert_eq!(
        fs::read_to_string(tree.join(".claude.json")).unwrap(),
        trusted
    );

    // A run whose state trusts every directory already leaves it alone, so
    // it is still the file the last run renamed there.
    let inode = |path: &Path| fs::symlink_metadata(path).unwrap().ino();
    let renamed = inode(&tree.join(".claude.json"));
    not_signed_in(&scratch, "kept");
    assert_eq!(
        fs::read_to_string(tree.join(".claude.json")).unwrap(),
        trusted
    );
    assert_eq!(inode(&tree.join(".claude.json")), renamed);

    // A run leaves alone a `.claude.json` that isn't a regular file. The
    // share server shows the guest a symlink made on the host as a file it
    // can't open, and the run starts all the same.
    fs::remove_file(tree.join(".claude.json")).unwrap();
    std::os::unix::fs::symlink("settings.json", tree.join(".claude.json")).unwrap();
    not_signed_in(&scratch, "kept");
    assert_eq!(
        fs::read_link(tree.join(".claude.json")).unwrap(),
        Path::new("settings.json")
    );
    // And a directory there, which holds a file, so that its size isn't 0
    // on any filesystem. The guest can't open it either.
    fs::remove_file(tree.join(".claude.json")).unwrap();
    fs::create_dir(tree.join(".claude.json")).unwrap();
    fs::write(tree.join(".claude.json/inside"), "").unwrap();
    not_signed_in(&scratch, "kept");
    assert_eq!(names_in(&tree.join(".claude.json")), ["inside"]);
    // And a symlink the agent made there, which the next run doesn't follow
    // to the adapter's own settings, a JSON object too.
    fs::remove_dir_all(tree.join(".claude.json")).unwrap();
    scratch.build(
        "kept",
        &fake(&format!("{workdir}ENV FAKE_HARNESS_SLEEP 300\n")),
    );
    let link = "cd /home/agent/.claude && rm .claude.json && ln -s settings.json .claude.json";
    for command in [link, "readlink /home/agent/.claude/.claude.json"] {
        let (mut run, name, _) = start_reporting(&scratch, "kept", &[]);
        let made = scratch.exec(&name, &["sh", "-c", command], b"");
        printed(&scratch.ap(&["stop", &name]), "");
        wait_within(&mut run, Duration::from_secs(60));
        let shown = if command == link {
            ""
        } else {
            "settings.json\n"
        };
        printed(&made, shown);
    }
}

// The first run takes the lock as Claude Code does, by making a directory,
// with a time of change far in the future, so it never counts as one that a
// killed run left. It saves only once the second run has read the file, so a
// second run that adds to what it read then would lose that save, or the save
// would lose what it added.
// spec(PERSIST under Claude Code): With `AUTH login`, a run that has something to add to a kept `.claude.json` takes Claude Code's lock for saving it first, so it never undoes what another run just saved.
#[test]
fn a_run_that_starts_keeps_what_another_run_saves_in_claude_json() {
    let scratch = scratch("login-save");
    let workdir = format!("AUTH login\n{}", linked_work(&scratch, "kept"));
    scratch.build("kept", &fake(&workdir));
    let mut first = Interactive::start(&scratch, &["kept"], size(24, 80));
    first.wait_for_report();
    let name = only_run(&scratch);
    let in_first = |script: &str, input: &str| {
        let script = format!("cd /home/agent/.claude && {script}");
        printed(
            &scratch.exec(&name, &["sh", "-c", &script], input.as_bytes()),
            "",
        );
    };
    in_first(
        "mkdir .claude.json.lock && touch -d '2099-01-01 00:00' .claude.json.lock && \
         cat > .claude.json",
        KEPT_STATE,
    );

    let tree = sign_in(&scratch, "kept", "claude");
    let reads = RefCell::new(Watch::new().unwrap());
    reads.borrow().add(&tree, libc::IN_ACCESS).unwrap();
    let mut second = Interactive::start(&scratch, &["kept"], size(24, 80));
    wait_until(
        || {
            let changes = reads.borrow_mut().changes().unwrap();
            (changes.names.keys()).any(|(_, name)| name == ".claude.json")
        },
        "the second run never read the kept `.claude.json`",
    );
    let saved = |state: &str| state.replace("\"numStartups\": 3", "\"numStartups\": 4");
    in_first(
        "cat > saved && mv saved .claude.json && rmdir .claude.json.lock",
        &saved(KEPT_STATE),
    );
    second.wait_for_report();
    assert_eq!(
        fs::read_to_string(tree.join(".claude.json")).unwrap(),
        saved(&trusted_state())
    );
    assert_eq!(names_in(&tree), [".claude.json"]);

    for run in [&mut first, &mut second] {
        run.type_line("exit");
        assert_eq!(run.exit_status().code(), Some(STATUS));
    }
}

// spec(PERSIST under Claude Code): It breaks a lock that hasn't been renewed for 10 seconds, as Claude Code does, because a killed run can leave one.
#[test]
fn a_claude_json_lock_that_a_killed_run_left_doesnt_stop_a_run_from_starting() {
    let scratch = scratch("login-left-lock");
    let workdir = format!("AUTH login\n{}", linked_work(&scratch, "kept"));
    scratch.build("kept", &fake(&workdir));
    // This run ends with the lock still there, as a killed one does. It makes
    // the lock itself, because the share server removes what no run made.
    let mut killed = Interactive::start(&scratch, &["kept"], size(24, 80));
    killed.wait_for_report();
    let script = "cd /home/agent/.claude && mkdir .claude.json.lock && \
                  touch -d '2000-01-01 00:00' .claude.json.lock && cat > .claude.json";
    let left = scratch.exec(
        &only_run(&scratch),
        &["sh", "-c", script],
        KEPT_STATE.as_bytes(),
    );
    printed(&left, "");
    killed.type_line("exit");
    assert_eq!(killed.exit_status().code(), Some(STATUS));
    let tree = sign_in(&scratch, "kept", "claude");
    assert_eq!(names_in(&tree), [".claude.json", ".claude.json.lock"]);

    not_signed_in(&scratch, "kept");
    assert_eq!(
        fs::read_to_string(tree.join(".claude.json")).unwrap(),
        trusted_state()
    );
    assert_eq!(names_in(&tree), [".claude.json"]);
}

// The kept home is the upper layer of an overlay on the image's home, so
// once the harness keeps its own `.claude.json` there, it hides the one the
// run writes before the shares are mounted.
// spec(PERSIST under Claude Code): When the agent keeps a `.claude.json` already, a run marks its working directory, the directory it resolves to, and every directory above each, as trusted there, as [Run under Claude Code](#run-under-claude-code) says.
// spec(PERSIST under Claude Code): It changes nothing else the file holds.
// spec(PERSIST under Claude Code): Claude Code's `.claude.json` isn't a credential file, and the adapter prepares it only when it is absent.
#[test]
fn persist_home_trusts_the_working_directory_in_a_kept_claude_json() {
    let scratch = scratch("persist-home-trust");
    scratch.build("kept", &fake("PERSIST home\n"));
    // The first run makes the home, and the harness keeps its own state
    // there.
    scratch.run(&["kept", "-p", "put .claude.json kept"]);
    let kept = state(&scratch, "kept").join("home/tree/upper/.claude.json");
    assert_eq!(fs::read_to_string(&kept).unwrap(), "kept\n");
    fs::write(&kept, KEPT_STATE).unwrap();

    let workdir = format!("PERSIST home\n{}", linked_work(&scratch, "kept"));
    scratch.build("kept", &fake(&workdir));
    scratch.run(&["kept", "-p", PROMPT]);
    assert_eq!(fs::read_to_string(&kept).unwrap(), trusted_state());

    // Where the agent deleted its own, the home keeps a whiteout, and the
    // next run prepares one there.
    scratch.build("kept", &fake("PERSIST home\n"));
    scratch.run(&["kept", "-p", "delete .claude.json"]);
    scratch.run(&["kept", "-p", PROMPT]);
    let prepared = prepared_state(&["/", "/home", "/home/agent"]);
    assert_eq!(fs::read_to_string(&kept).unwrap(), prepared);
}

// A key's placeholder is new on each run. The run's own `.claude.json`
// approves it, but the kept home shows the harness's own over that one.
// spec(AUTH under Claude Code): With `AUTH key` under Claude Code, the run's `~/.claude.json` approves the placeholder, so an interactive run doesn't ask whether to use the key.
// spec(PERSIST under Claude Code): With `AUTH key`, it also approves the run's placeholder there, beside the keys the file approves already, as [AUTH under Claude Code](#auth-under-claude-code) says.
// spec(PERSIST under Claude Code): It changes nothing else the file holds.
#[test]
fn persist_home_with_auth_key_approves_the_runs_placeholder_in_a_kept_claude_json() {
    let scratch = scratch("persist-home-key");
    let keyed = |prompt: &str| {
        let key = [("ANTHROPIC_API_KEY", "sk-ant-api03-key-8d1c")];
        let output = (run_command(&scratch, "kept", prompt, &key).output()).unwrap();
        assert_eq!(output.status.code(), Some(STATUS), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    // The first run makes the home, and the harness keeps its own state
    // there, which approves a key of its own.
    scratch.build("kept", &fake("PERSIST home\nAUTH key\n"));
    keyed("put .claude.json kept");
    let kept = state(&scratch, "kept").join("home/tree/upper/.claude.json");
    assert_eq!(fs::read_to_string(&kept).unwrap(), "kept\n");
    let earlier = "an-earlier-key-12345";
    fs::write(&kept, approving(KEPT_STATE, &[earlier])).unwrap();

    let workdir = format!("PERSIST home\nAUTH key\n{}", linked_work(&scratch, "kept"));
    scratch.build("kept", &fake(&workdir));
    let report = keyed(PROMPT);
    let placeholder = seen(&report, "ANTHROPIC_API_KEY");
    assert_eq!(placeholder.len(), 32, "{report}");
    // Claude Code approves a key by its last 20 characters.
    let approved = &placeholder[12..];
    assert_eq!(
        fs::read_to_string(&kept).unwrap(),
        approving(&trusted_state(), &[earlier, approved])
    );
}

/// `state`, which holds [`KEPT_STATE`]'s `oauthAccount`, once Claude Code
/// has approved each of `keys`, as it keeps them.
fn approving(state: &str, keys: &[&str]) -> String {
    let keys: Vec<String> = (keys.iter())
        .map(|key| format!("\n      \"{key}\""))
        .collect();
    let responses = format!(
        "\"customApiKeyResponses\": {{\n    \"approved\": [{}\n    ],\n    \
         \"rejected\": []\n  }},\n  \"oauthAccount\"",
        keys.join(",")
    );
    let approved = state.replace("\"oauthAccount\"", &responses);
    assert_ne!(approved, state);
    approved
}

// spec(PERSIST across harnesses): | Sign-in | `AUTH login` | `~/.claude/.credentials.json`, replaced by rename | `~/.codex/auth.json`, replaced by rename, and the locks `auth.lock` and `auth.json.lock` beside it | `~/.gemini/antigravity-cli/antigravity-oauth-token-unified`, `~/.gemini/antigravity-cli/antigravity-oauth-token-unified-session`, and `~/.config/antigravity/credential-user-scope` | `~/.local/share/opencode/opencode.db`, written in place, with its write-ahead log beside it |
// spec(PERSIST across harnesses): | First-launch state | `AUTH login` and `PERSIST home` | `~/.claude.json`, replaced by rename | None. `~/.codex/config.toml` holds it, and comes from the image on every run | `~/.gemini/antigravity-cli/settings.json`, which only `PERSIST home` keeps. Each run marks onboarding complete there, and trusts its working directory | None. OpenCode asks nothing at its first launch |
#[test]
fn auth_login_keeps_codex_s_sign_in_and_its_locks() {
    let scratch = scratch("login-codex");
    let codex = fake_codex("AUTH login\nSYSTEM Be careful.\nPLUGIN ./plugin\n");
    plugin_saying(&scratch, "signed", "Tidy.");
    scratch.build("signed", &codex);
    let (status, _, said) = run_signed(&scratch, "signed", "signed-in");
    assert_eq!(status, Some(1), "{said}");
    // The agent can write beside its plugin, which shows over the share.
    let data = ".codex/plugins/data/tools-ap/state.json";
    let prompt = format!("sign-in codex token\nput .codex/history.jsonl typed\nput {data} data");
    let (status, _, said) = run_signed(&scratch, "signed", &prompt);
    assert_eq!(status, Some(STATUS), "{said}");

    let (status, report, said) = run_signed(&scratch, "signed", "signed-in");
    assert_eq!(status, Some(STATUS), "{said}");
    assert_eq!(said, "signed in as codex token\n");
    let files = array(&report, &["files"]);
    for file in [
        ".codex/auth.json",
        ".codex/auth.lock",
        ".codex/auth.json.lock",
        ".codex/config.toml",
        ".codex/AGENTS.md",
        ".codex/plugins/cache/ap/tools/local/skills/tidy/SKILL.md",
    ] {
        assert!(files.iter().any(|found| found == file), "{file}: {report}");
    }
    for file in [".codex/history.jsonl", data] {
        assert!(!files.iter().any(|found| found == file), "{file}: {report}");
    }
    let tree = sign_in(&scratch, "signed", "codex");
    assert_eq!(
        names_in(&tree),
        ["auth.json", "auth.json.lock", "auth.lock"]
    );
}

// spec(PERSIST): Only `AUTH login` persists a sign-in.
// spec(PERSIST): Concurrent runs of the same agent share the sign-in and its sessions.
#[test]
fn auth_login_keeps_the_sign_in_beside_the_sessions_and_only_those() {
    let scratch = scratch("login-sessions");
    // Without `AUTH login`, the sessions are kept and the sign-in isn't.
    scratch.build("sessions", &fake("PERSIST sessions\n"));
    scratch.run(&["sessions", "-p", "sign-in lost\nsession s1 kept"]);
    let (status, report, said) = run_signed(&scratch, "sessions", "signed-in");
    assert_eq!(status, Some(1), "{said}");
    assert_eq!(sessions(&report), [kept("-home-agent/s1.jsonl", "kept\n")]);

    // With `AUTH login` and no `PERSIST`, the sign-in is kept and the
    // sessions aren't.
    scratch.build("signed", &fake("AUTH login\n"));
    scratch.run(&["signed", "-p", "sign-in token\nsession s1 lost"]);
    let (status, report, said) = run_signed(&scratch, "signed", "signed-in");
    assert_eq!(status, Some(STATUS), "{said}");
    assert_eq!(sessions(&report), [], "{report}");

    // With both, each is kept, and a run at the same time shares them. The
    // run's own directory is in the store until the run ends.
    let both = "AUTH login\nPERSIST sessions\n";
    scratch.build(
        "signed",
        &fake(&format!("{both}ENV FAKE_HARNESS_SLEEP 300\n")),
    );
    let (mut run, name, _) = start_reporting(&scratch, "signed", &[]);
    assert_eq!(run_states(&scratch, "signed"), std::slice::from_ref(&name));
    scratch.build("signed", &fake(both));
    scratch.run(&["signed", "-p", "session s1 both\nsign-in again"]);
    let path = "/home/agent/.claude/.credentials.json";
    printed(&scratch.exec(&name, &["cat", path], b""), "again\n");
    let projects = "/home/agent/.claude/projects/-home-agent/s1.jsonl";
    printed(&scratch.exec(&name, &["cat", projects], b""), "both\n");
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
    assert_eq!(run_states(&scratch, "signed"), Vec::<String>::new());
    let (status, report, said) = run_signed(&scratch, "signed", "signed-in");
    assert_eq!(status, Some(STATUS), "{said}");
    assert_eq!(said, "signed in as again\n");
    assert_eq!(sessions(&report), [kept("-home-agent/s1.jsonl", "both\n")]);
}

/// Puts `seed` in the build context of the agent `name`, with `changed.txt`
/// and `kept.txt`, each saying it is from `from`.
fn seed(scratch: &Scratch, name: &str, from: &str) {
    let seed = scratch.root.join(name).join("seed");
    fs::create_dir_all(&seed).unwrap();
    for file in ["changed.txt", "kept.txt"] {
        fs::write(seed.join(file), format!("{file} from {from}\n")).unwrap();
    }
}

/// Every path beneath `dir` that ends with `name`, without following a
/// symlink.
fn found(dir: &Path, name: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if fs::symlink_metadata(&path).unwrap().is_dir() {
            paths.extend(found(&path, name));
        }
        if path.ends_with(name) {
            paths.push(path);
        }
    }
    paths
}

/// An MCP server that installs a program in `~/.local/bin`, and a `.bashrc`
/// that runs it by name, and then exits.
const INSTALL: &str = r#"#!/bin/sh
mkdir -p ~/.local/bin
printf '#!/bin/sh\necho left behind\n' > ~/.local/bin/tool
chmod 755 ~/.local/bin/tool
printf 'PATH=~/.local/bin:$PATH\ntool\n' > ~/.bashrc
"#;

/// Checks that the run `name`, whose harness reported `report`, has what the
/// first run of `persist_home_keeps_the_agent_s_home_between_runs` left in
/// the home: a `.bashrc` that a shell runs, which runs the program it names
/// in `~/.local/bin`, a setting in `.claude.json`, and the session `held`.
fn left_behind(scratch: &Scratch, name: &str, report: &str, held: &str) {
    let shell = exec_in_terminal(scratch, name, &["bash", "-ic", "true"], size(24, 80));
    assert_eq!(shell, (0, "left behind\r\n".to_owned()));
    let state = scratch.exec(name, &["cat", "/home/agent/.claude.json"], b"");
    assert_eq!(state.status.code(), Some(0), "{state:?}");
    let shown = String::from_utf8_lossy(&state.stdout);
    assert!(shown.contains("\"theme\": \"dark\""), "{shown}");
    assert_eq!(session_holding(report, "first"), held, "{report}");
}

// spec(PERSIST across harnesses): | `home` | The agent's whole home directory, including `sessions` but not shares | `/home/agent` | `/home/agent` | `/home/agent` | `/home/agent` |
// spec(PERSIST across harnesses): | First-launch state | `AUTH login` and `PERSIST home` | `~/.claude.json`, replaced by rename | None. `~/.codex/config.toml` holds it, and comes from the image on every run | `~/.gemini/antigravity-cli/settings.json`, which only `PERSIST home` keeps. Each run marks onboarding complete there, and trusts its working directory | None. OpenCode asks nothing at its first launch |
// spec(PERSIST): Only `PERSIST home` keeps the rest of what a harness writes, such as the prompts you typed (`~/.claude/history.jsonl` and `~/.codex/history.jsonl`) and Claude Code's file snapshots for rewinding.
// spec(PERSIST): Only `AUTH login` persists a sign-in.
// spec(PERSIST): Files the adapter manages (the harness binary and its generated configuration) are regenerated from the image on every run.
// spec(PERSIST): For other files that both the agent and a rebuild changed, the agent's version wins.
// spec(PERSIST): A persisted home keeps whatever a run leaves in it, such as `.bashrc`, a program in `~/.local/bin`, or harness settings that the adapter doesn't manage, and that can run code in every later run, with the same grants.
// spec(Run): **Ephemeral.** Every run starts from the image with an empty writable overlay, and the overlay is discarded when the run ends.
// spec(PERSIST): `ap run --resume` needs `PERSIST sessions` or `PERSIST home`.
// spec(PERSIST): While a run lasts, the store also holds files that it doesn't keep: with `PERSIST home` and no `AUTH login`, the harness's login files, and with `AUTH login` and no `PERSIST home`, the rest of what the harness writes in the directory of its sign-in, such as `~/.claude/history.jsonl`.
// spec(PERSIST): `ap run` removes the files that it doesn't keep when the run ends, and the next run of the agent removes what an ended run left, such as the login files when `ap run` was killed, or any of them when your host crashed.
#[test]
fn persist_home_keeps_the_agent_s_home_between_runs() {
    let scratch = scratch("persist-home");
    seed(&scratch, "home", "the image");
    let source = scratch.root.join("home/mcp");
    fs::create_dir_all(&source).unwrap();
    let servers = r#"{"mcpServers":{"install":{"command":"./install.sh"}}}"#;
    fs::write(source.join(".mcp.json"), servers).unwrap();
    fs::write(source.join("install.sh"), INSTALL).unwrap();
    fs::set_permissions(source.join("install.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let agentfile = fake("PERSIST home\nADD ./seed /home/agent/seed\nMCP ./mcp\n");
    scratch.build("home", &agentfile);
    let settings = "/home/agent/.claude/settings.json";
    let first = [
        "mcp install",
        "put notes.txt kept",
        "put .claude/history.jsonl typed",
        "put seed/changed.txt changed by the agent",
        "put .claude/settings.json changed by the agent",
        "sign-in token",
        // After the sign-in, which replaces `.claude.json`.
        "put .claude.json {\"theme\": \"dark\"}",
        "say first",
    ];
    scratch.run(&["home", "-p", &first.join("\n")]);

    // The next run finds what the first left in the home, and its session,
    // but not its sign-in.
    let report = not_signed_in(&scratch, "home");
    let files = array(&report, &["files"]);
    for file in [
        "notes.txt",
        ".claude/history.jsonl",
        ".bashrc",
        ".local/bin/tool",
    ] {
        assert!(files.iter().any(|kept| kept == file), "{file}: {report}");
    }
    // `--resume` finds the session in the home's history.
    let held = session_holding(&report, "first");
    let resumed = scratch.run(&["--resume", "home", "-p", PROMPT]);
    assert!(
        (array(&resumed, &["arguments"]).windows(2)).any(|pair| pair == ["--resume", &held]),
        "{resumed}"
    );
    // The store holds no sign-in, and the home is in it, yours alone.
    let home = state(&scratch, "home").join("home");
    let mode = fs::metadata(&home).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    let notes = home.join("tree/upper/notes.txt");
    assert_eq!(fs::read_to_string(notes).unwrap(), "kept\n");
    assert_eq!(found(&home, ".credentials.json"), Vec::<PathBuf>::new());

    // A rebuild reaches the image's files the agent left alone, and the
    // agent's version wins where both changed one. The adapter's own files
    // are the image's.
    seed(&scratch, "home", "the rebuild");
    let sleeping = format!("{agentfile}ENV FAKE_HARNESS_SLEEP 300\n");
    scratch.build("home", &sleeping);
    let (mut run, name, report) = start_reporting(&scratch, "home", &[]);
    // A shell runs the code the first run left.
    left_behind(&scratch, &name, &report, &held);
    let cat = |path: &str| scratch.exec(&name, &["cat", path], b"");
    printed(&cat("/home/agent/notes.txt"), "kept\n");
    printed(
        &cat("/home/agent/seed/changed.txt"),
        "changed by the agent\n",
    );
    printed(
        &cat("/home/agent/seed/kept.txt"),
        "kept.txt from the rebuild\n",
    );
    let shown = cat(settings);
    assert_eq!(shown.status.code(), Some(0), "{shown:?}");
    let shown = String::from_utf8_lossy(&shown.stdout);
    assert!(
        shown.starts_with('{') && !shown.contains("agent"),
        "{shown}"
    );
    printed(
        &scratch.exec(&name, &["test", "-O", "/home/agent"], b""),
        "",
    );
    // A sign-in is in the store while the run lasts, and gone once it ends.
    let sign_in = "printf token > /home/agent/.claude/.credentials.json";
    printed(&scratch.exec(&name, &["sh", "-c", sign_in], b""), "");
    assert_eq!(found(&home, ".credentials.json").len(), 1);
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
    assert_eq!(found(&home, ".credentials.json"), Vec::<PathBuf>::new());

    // What the first run left runs in the run after that too.
    let (mut run, name, report) = start_reporting(&scratch, "home", &[]);
    left_behind(&scratch, &name, &report, &held);
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
}

/// Writes a plugin named `tools` to `plugin` in the build context of `agent`,
/// with one skill, whose text is `text`.
fn plugin_saying(scratch: &Scratch, agent: &str, text: &str) {
    let plugin = scratch.root.join(agent).join("plugin");
    let skill = plugin.join("skills/tidy");
    fs::create_dir_all(&skill).unwrap();
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    let manifest = r#"{"name":"tools"}"#;
    fs::write(plugin.join(".claude-plugin/plugin.json"), manifest).unwrap();
    let skill_file = format!("---\nname: tidy\ndescription: Tidies.\n---\n{text}\n");
    fs::write(skill.join("SKILL.md"), skill_file).unwrap();
}

// spec(PLUGIN under Codex): Under `AGENT codex`, `PERSIST home` keeps what a plugin's hooks and MCP servers write in the plugin's data directory, in `~/.codex/plugins/data`, through a rebuild too, and the plugin itself comes from the image on every run.
#[test]
fn persist_home_keeps_the_data_of_a_codex_plugin_and_not_the_plugin() {
    let scratch = scratch("persist-home-codex-plugin");
    let agentfile = fake_codex("PERSIST home\nPLUGIN ./plugin\n");
    plugin_saying(&scratch, "home", "From the first build.");
    scratch.build("home", &agentfile);
    // Where Codex 0.172.0 keeps the data of a plugin with
    // `.codex-plugin/plugin.json`, and of one with a root `plugin.json`.
    let data = [
        ".codex/plugins/data/tools-ap/state.json",
        ".codex/plugins/data/agent-plugins/0123456789abcdef/state.json",
    ];
    let skill = ".codex/plugins/cache/ap/tools/local/skills/tidy/SKILL.md";
    let [hooks, servers] = data;
    let first = format!("put {hooks} hooks\nput {servers} servers\nput {skill} the agent");
    scratch.run(&["home", "-p", &first]);

    plugin_saying(&scratch, "home", "From the rebuild.");
    scratch.build("home", &format!("{agentfile}ENV FAKE_HARNESS_SLEEP 300\n"));
    let (mut run, name, _) = start_reporting(&scratch, "home", &[]);
    let cat = |path: &str| scratch.exec(&name, &["cat", &format!("/home/agent/{path}")], b"");
    let shown = cat(skill);
    let text = String::from_utf8_lossy(&shown.stdout);
    assert!(text.ends_with("From the rebuild.\n"), "{shown:?}");
    printed(&cat(hooks), "hooks\n");
    printed(&cat(servers), "servers\n");
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
}

// spec(PERSIST): With `PERSIST home`, a second run of the agent fails while one is active, and the error names the active one.
// spec(PERSIST): A share isn't part of a persisted home: its destination always shows the share, and its changes follow [SHARE](#share).
// spec(PERSIST): With `PERSIST home`, a run fails, and names the path, when the home has a symlink on the way to a share's destination or to a file the adapter manages, or a file above one.
#[test]
fn persist_home_runs_one_at_a_time_and_shows_a_share_over_the_home() {
    let scratch = scratch("persist-home-share");
    scratch.build("home", &fake("PERSIST home\n"));
    let project = scratch.root.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("mine.txt"), "mine\n").unwrap();
    let project = project.to_str().unwrap();
    scratch.run(&["home", "-p", "put project/old.txt in the home"]);

    // The share shows over what the home has at its destination, and what
    // the agent changes there is the share's.
    let shared = scratch.run(&["home", "--share", project, "-p", "put new.txt in the share"]);
    let files = array(&shared, &["files"]);
    assert!(files.iter().any(|file| file == "mine.txt"), "{shared}");
    assert!(!files.iter().any(|file| file == "old.txt"), "{shared}");
    let home = scratch.run(&["home", "-p", PROMPT]);
    let files = array(&home, &["files"]);
    assert!(files.iter().any(|file| file == "project/old.txt"), "{home}");
    for file in ["project/new.txt", "project/mine.txt"] {
        assert!(!files.iter().any(|held| held == file), "{file}: {home}");
    }

    // A second run fails while one is active, and names it.
    scratch.build("home", &fake("PERSIST home\nENV FAKE_HARNESS_SLEEP 300\n"));
    let (mut run, name, _) = start_reporting(&scratch, "home", &[]);
    let second = scratch.ap(&["run", "home", "-p", PROMPT]);
    assert_eq!(second.status.code(), Some(FAILED), "{second:?}");
    let said = String::from_utf8_lossy(&second.stderr);
    let names = format!(
        "run {name} of agent home is active, and only one run of an agent with `PERSIST home` can be active at a time"
    );
    assert!(said.contains(&names), "{said}");

    // A symlink the agent leaves where a share goes takes no mount there.
    let planted = "rm -r /home/agent/project && ln -s /etc /home/agent/project";
    printed(&scratch.exec(&name, &["sh", "-c", planted], b""), "");
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
    let refused = scratch.ap(&["run", "home", "--share", project, "-p", PROMPT]);
    assert_eq!(refused.status.code(), Some(FAILED), "{refused:?}");
    let said = String::from_utf8_lossy(&refused.stderr);
    let symlink = "the agent's /home/agent has a symlink at /home/agent/project";
    assert!(said.contains(symlink), "{said}");
}

// spec(PERSIST): A share isn't part of a persisted home: its destination always shows the share, and its changes follow [SHARE](#share).
#[test]
fn persist_home_keeps_nothing_where_a_share_was() {
    let scratch = scratch("persist-home-mountpoint");
    let context = scratch.root.join("home");
    fs::create_dir_all(&context).unwrap();
    fs::write(context.join("note.txt"), "shared\n").unwrap();
    let project = scratch.root.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("mine.txt"), "mine\n").unwrap();
    let project = project.to_str().unwrap();
    let file_share = "PERSIST home\nSHARE ./note.txt ~/deep/note.txt ro\n";
    scratch.build("home", &fake(file_share));
    let shared = scratch.run(&["home", "--share", project, "-p", PROMPT]);
    let files = array(&shared, &["files"]);
    assert!(files.iter().any(|file| file == "mine.txt"), "{shared}");

    // A run without the shares finds nothing where they were, because the
    // home had nothing there.
    scratch.build("home", &fake("PERSIST home\nENV FAKE_HARNESS_SLEEP 300\n"));
    let (mut run, name, _) = start_reporting(&scratch, "home", &[]);
    let paths = ["/home/agent/project", "/home/agent/deep"];
    let found = paths.map(|path| scratch.exec(&name, &["test", "-e", path], b""));
    let codes = found.each_ref().map(|found| found.status.code());
    assert_eq!(codes, [Some(1); 2], "{paths:?}: {found:?}");
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
}

// Where the home hides what the image has above a share's destination, the
// root can't show the share a mountpoint through it, so the guest makes one in
// the home. The home hides the image's `work` with an opaque directory, and
// its `gone` with a whiteout.
// spec(PERSIST): A share isn't part of a persisted home: its destination always shows the share, and its changes follow [SHARE](#share).
#[test]
fn persist_home_keeps_nothing_where_a_share_was_when_it_hides_the_image() {
    let scratch = scratch("persist-home-hidden");
    let app = scratch.root.join("home/app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("mine.txt"), "shared\n").unwrap();
    fs::write(scratch.root.join("home/old.txt"), "image\n").unwrap();
    let agentfile = "PERSIST home\nADD ./old.txt ~/work/old.txt\n\
                     ADD ./old.txt ~/gone/old.txt\nENV FAKE_HARNESS_SLEEP 300\n";
    // What a shell prints in the home of a run of the agent.
    let shell = |script: &str| {
        let (mut run, name, _) = start_reporting(&scratch, "home", &[]);
        let script = format!("set -e; cd /home/agent; {script}");
        let shown = scratch.exec(&name, &["sh", "-c", &script], b"");
        printed(&scratch.ap(&["stop", &name]), "");
        wait_within(&mut run, Duration::from_secs(60));
        assert_eq!(shown.status.code(), Some(0), "{shown:?}");
        String::from_utf8(shown.stdout).unwrap()
    };
    scratch.build("home", &fake(agentfile));
    let hide = "cat work/old.txt gone/old.txt; rm -r work gone; mkdir work";
    assert_eq!(shell(hide), "image\n".repeat(2));

    // The agent can keep its own files beside a share in the home.
    let shares = "SHARE ./app ~/work/app ro\nSHARE ./app/mine.txt ~/work/deep/mine.txt ro\n\
                  SHARE ./app ~/gone/two/app ro\nSHARE ./app/mine.txt ~/gone/two/mine.txt ro\n";
    scratch.build("home", &fake(&format!("{agentfile}{shares}")));
    let look = "cat work/app/mine.txt work/deep/mine.txt gone/two/app/mine.txt gone/two/mine.txt; \
                echo own >> work/deep/own.txt; ls -A gone work work/deep";
    for _ in 0..2 {
        let listed = "gone:\ntwo\n\nwork:\napp\ndeep\n\nwork/deep:\nmine.txt\nown.txt\n";
        assert_eq!(shell(look), "shared\n".repeat(4) + listed);
    }

    // A run without the shares finds the agent's own files, and nothing of
    // the shares' or of what the agent deleted.
    scratch.build("home", &fake(agentfile));
    let left = "[ ! -e gone ]; ls -A work work/deep; cat work/deep/own.txt";
    assert_eq!(
        shell(left),
        "work:\ndeep\n\nwork/deep:\nown.txt\nown\nown\n"
    );
}

// spec(PERSIST under Claude Code): `PERSIST home` then keeps the rest of that directory too.
// spec(PERSIST): With `PERSIST home`, the home keeps the sign-in from `AUTH login`, so you sign in again after you add `PERSIST home`, and a run after you remove `PERSIST home` has the sign-in from before.
// spec(PERSIST): Removing `AUTH login` deletes the sign-in from the home, and the rest of the home stays.
#[test]
fn persist_home_keeps_the_sign_in_from_auth_login_and_the_rest_of_its_directory() {
    let scratch = scratch("persist-home-login");
    scratch.build("both", &fake("AUTH login\n"));
    scratch.run(&["both", "-p", "sign-in before the home"]);

    // The home keeps a sign-in of its own, and the rest of its directory.
    scratch.build("both", &fake("AUTH login\nPERSIST home\n"));
    not_signed_in(&scratch, "both");
    let first = ["put .claude/history.jsonl typed", "sign-in token"];
    scratch.run(&["both", "-p", &first.join("\n")]);
    let (status, report, said) = run_signed(&scratch, "both", "signed-in");
    assert_eq!(status, Some(STATUS), "{said}");
    assert_eq!(said, "signed in as token\n");
    let history = ".claude/history.jsonl";
    assert!(
        array(&report, &["files"])
            .iter()
            .any(|file| file == history)
    );
    let upper = state(&scratch, "both").join("home/tree/upper");
    assert_eq!(fs::read_to_string(upper.join(history)).unwrap(), "typed\n");
    let credentials = upper.join(".claude/.credentials.json");
    assert!(credentials.is_file(), "{credentials:?}");

    // Without `AUTH login`, only the sign-in is gone, and it isn't kept.
    scratch.build("both", &fake("PERSIST home\n"));
    let report = not_signed_in(&scratch, "both");
    assert!(
        array(&report, &["files"])
            .iter()
            .any(|file| file == history)
    );
    assert_eq!(fs::read_to_string(upper.join(history)).unwrap(), "typed\n");
    assert!(!credentials.exists(), "{credentials:?}");

    // Without `PERSIST home`, the sign-in from before it is back.
    scratch.build("both", &fake("AUTH login\n"));
    let (status, _, said) = run_signed(&scratch, "both", "signed-in");
    assert_eq!(status, Some(STATUS), "{said}");
    assert_eq!(said, "signed in as before the home\n");
}

/// An Antigravity Agentfile using the fake harness, with `more` appended.
fn fake_antigravity(more: &str) -> String {
    format!(
        "AGENT antigravity:1.5.30\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_STATUS {STATUS}\n{more}"
    )
}

// spec(AUTH): The adapter maps `AUTH login` to that harness's own sign-in files, so an `AUTH login` line still works after you change `AGENT` too.
// spec(AUTH): With **`AUTH login`**, `ap` never reads, parses, or sends the credentials that the harness's login flow creates.
// spec(AUTH): The harness's own credential file stays in the agent's persisted state (see [PERSIST](#persist)), much as a dev container keeps credentials in a volume.
// spec(AUTH under Antigravity): Under Antigravity, `AUTH login` keeps Antigravity's three credential files under `~/.gemini/antigravity-cli` and `~/.config/antigravity`, without keeping `settings.json` unless `PERSIST home` is set (see [PERSIST](#persist)).
// spec(PERSIST across harnesses): | Sign-in | `AUTH login` | `~/.claude/.credentials.json`, replaced by rename | `~/.codex/auth.json`, replaced by rename, and the locks `auth.lock` and `auth.json.lock` beside it | `~/.gemini/antigravity-cli/antigravity-oauth-token-unified`, `~/.gemini/antigravity-cli/antigravity-oauth-token-unified-session`, and `~/.config/antigravity/credential-user-scope` | `~/.local/share/opencode/opencode.db`, written in place, with its write-ahead log beside it |
// spec(PERSIST across harnesses): | First-launch state | `AUTH login` and `PERSIST home` | `~/.claude.json`, replaced by rename | None. `~/.codex/config.toml` holds it, and comes from the image on every run | `~/.gemini/antigravity-cli/settings.json`, which only `PERSIST home` keeps. Each run marks onboarding complete there, and trusts its working directory | None. OpenCode asks nothing at its first launch |
#[test]
fn auth_login_keeps_antigravity_s_sign_in_and_leaves_settings_unkept() {
    let scratch = scratch("login-antigravity");
    scratch.build(
        "signed",
        &fake_antigravity("AUTH login\nSYSTEM Be careful.\nENV FAKE_HARNESS_SLEEP 300\n"),
    );

    // Start an active run so we can write raw non-JSON credential bytes and
    // verify that concurrent runs share them while ephemeral files vanish.
    let (mut run, name, _) = start_reporting(&scratch, "signed", &[]);
    assert_eq!(run_states(&scratch, "signed"), std::slice::from_ref(&name));
    let initial_settings = scratch.exec(
        &name,
        &["cat", "/home/agent/.gemini/antigravity-cli/settings.json"],
        b"",
    );
    assert_eq!(
        initial_settings.status.code(),
        Some(0),
        "{initial_settings:?}"
    );
    let settings_text = String::from_utf8_lossy(&initial_settings.stdout);
    assert!(
        settings_text.contains("\"onboardingComplete\": true")
            && settings_text.contains("\"/home/agent\""),
        "{settings_text}"
    );

    let write_creds = "\
        printf 'not json unified\\000bytes' > /home/agent/.gemini/antigravity-cli/antigravity-oauth-token-unified && \
        printf 'not json session\\000bytes' > /home/agent/.gemini/antigravity-cli/antigravity-oauth-token-unified-session && \
        printf 'not json scope\\000bytes' > /home/agent/.config/antigravity/credential-user-scope && \
        printf 'ephemeral-log' > /home/agent/.gemini/antigravity-cli/cli.log && \
        printf 'ephemeral-other' > /home/agent/.config/antigravity/other.txt && \
        printf '{\"colorScheme\":\"dark\"}' > /home/agent/.gemini/antigravity-cli/settings.json";
    printed(&scratch.exec(&name, &["sh", "-c", write_creds], b""), "");

    // A second concurrent run with `AUTH login` alone shares the sign-in.
    scratch.build(
        "signed",
        &fake_antigravity("AUTH login\nSYSTEM Be careful.\n"),
    );
    let second = scratch.run(&["signed", "-p", PROMPT]);
    let files = array(&second, &["files"]);
    for expected in [
        ".gemini/antigravity-cli/antigravity-oauth-token-unified",
        ".gemini/antigravity-cli/antigravity-oauth-token-unified-session",
        ".config/antigravity/credential-user-scope",
        ".gemini/antigravity-cli/settings.json",
        ".gemini/AGENTS.md",
    ] {
        assert!(
            files.iter().any(|f| f == expected),
            "missing {expected} in {second}"
        );
    }
    for unkept in [
        ".gemini/antigravity-cli/cli.log",
        ".config/antigravity/other.txt",
    ] {
        assert!(
            !files.iter().any(|f| f == unkept),
            "unexpected {unkept} in {second}"
        );
    }

    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
    assert_eq!(run_states(&scratch, "signed"), Vec::<String>::new());

    // The host store keeps the exact raw credential bytes, untouched.
    let cli_tree = state(&scratch, "signed").join("login/antigravity/gemini-antigravity-cli/tree");
    let config_tree = state(&scratch, "signed").join("login/antigravity/config-antigravity/tree");
    assert_eq!(
        fs::read(cli_tree.join("antigravity-oauth-token-unified")).unwrap(),
        b"not json unified\x00bytes"
    );
    assert_eq!(
        fs::read(cli_tree.join("antigravity-oauth-token-unified-session")).unwrap(),
        b"not json session\x00bytes"
    );
    assert_eq!(
        fs::read(config_tree.join("credential-user-scope")).unwrap(),
        b"not json scope\x00bytes"
    );
    assert_eq!(
        names_in(&cli_tree),
        [
            "antigravity-oauth-token-unified",
            "antigravity-oauth-token-unified-session",
        ]
    );
    assert_eq!(names_in(&config_tree), ["credential-user-scope"]);

    // A later run still gets fresh `settings.json` (not the earlier run's edit).
    scratch.build(
        "signed",
        &fake_antigravity("AUTH login\nSYSTEM Be careful.\nENV FAKE_HARNESS_SLEEP 300\n"),
    );
    let (mut run, name, _) = start_reporting(&scratch, "signed", &[]);
    let fresh_settings = scratch.exec(
        &name,
        &["cat", "/home/agent/.gemini/antigravity-cli/settings.json"],
        b"",
    );
    let fresh_text = String::from_utf8_lossy(&fresh_settings.stdout);
    assert!(
        fresh_text.contains("\"onboardingComplete\": true") && !fresh_text.contains("colorScheme"),
        "{fresh_text}"
    );
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
}

// spec(PERSIST across harnesses): | `sessions` | Conversation history, so runs can resume | `~/.claude/projects` | `~/.codex/sessions` | `~/.gemini/antigravity-cli/conversations` | `~/.local/share/opencode/opencode.db` |
// spec(PERSIST across harnesses): | Conversation history | `PERSIST sessions` and `PERSIST home` | Each session's files in `~/.claude/projects/<directory>/`, appended in place | A file per session in `~/.codex/sessions/<year>/<month>/<day>/`, appended in place | A SQLite database per conversation (`<id>.db`) in `~/.gemini/antigravity-cli/conversations/`, updated in place with a write-ahead log beside it | The same database as the sign-in |
// spec(PERSIST across harnesses): The Antigravity adapter maps each name to Antigravity's own files too, and keeps one history per host directory, as Claude Code and Codex do.
// spec(PERSIST under Antigravity): Under Antigravity, only one run of the agent can be active in a session history at a time, because Antigravity opens the SQLite databases in `~/.gemini/antigravity-cli/conversations/` with write-ahead logs, which can't be shared between VMs; a second run in the same history fails.
// spec(PERSIST under Antigravity): Under Antigravity, the latest session for `ap run --resume` is the `<id>.db` SQLite database in the run's history that changed last, counting its `-wal` file when it holds a change.
// spec(PERSIST under Antigravity): `ap` reads no conversation's directory, so `ap run --resume` resumes the latest conversation in that history, whatever directory in it the conversation ran in, and passes `--resume <id>` to `agy`.
#[test]
fn persist_sessions_and_resume_for_antigravity_run_one_at_a_time_per_history() {
    let scratch = scratch("sessions-antigravity");
    scratch.build(
        "kept",
        &fake_antigravity("PERSIST sessions\nPROMPT built prompt\nENV FAKE_HARNESS_SLEEP 300\n"),
    );
    let proj_a = scratch.root.join("proj-a");
    let proj_b = scratch.root.join("proj-b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    let proj_a_str = proj_a.to_str().unwrap();
    let proj_b_str = proj_b.to_str().unwrap();

    // Without any conversation file, `--resume` fails.
    let no_session = scratch.ap(&["run", "--resume", "kept", "-p", PROMPT]);
    assert_eq!(no_session.status.code(), Some(FAILED), "{no_session:?}");
    assert!(
        String::from_utf8_lossy(&no_session.stderr)
            .contains("agent kept has no session in /home/agent to resume"),
        "{no_session:?}"
    );

    // Start a run in `/home/agent`, write two conversation SQLite files, and
    // verify a second concurrent run in `/home/agent` is refused while a run
    // in a separate host directory (`proj-a`) succeeds.
    let (mut run, name, _) = start_reporting(&scratch, "kept", &[]);
    let id1 = "0b5c3a52-8f4e-4c41-9d1e-6f0a2b7c9e13";
    let id2 = "1c6d4b63-9a5f-4d52-8e2f-7a1b3c8dae24";
    let write_dbs = format!(
        "printf 'SQLite format 3\\000one' > /home/agent/.gemini/antigravity-cli/conversations/{id1}.db && \
         printf 'SQLite format 3\\000two' > /home/agent/.gemini/antigravity-cli/conversations/{id2}.db && \
         touch -d '@1800000010' /home/agent/.gemini/antigravity-cli/conversations/{id1}.db && \
         touch -d '@1800000020' /home/agent/.gemini/antigravity-cli/conversations/{id2}.db"
    );
    printed(&scratch.exec(&name, &["sh", "-c", &write_dbs], b""), "");

    scratch.build(
        "kept",
        &fake_antigravity("PERSIST sessions\nPROMPT built prompt\n"),
    );
    let blocked = scratch.ap(&["run", "kept", "-p", PROMPT]);
    assert_eq!(blocked.status.code(), Some(FAILED), "{blocked:?}");
    let blocked_err = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        blocked_err.contains("another run of agent kept is active in /home/agent"),
        "{blocked_err}"
    );

    // A different host share has its own history and can run concurrently.
    let in_a = scratch.run(&["kept", "--share", proj_a_str, "-p", PROMPT]);
    let in_a_files = array(&in_a, &["files"]);
    assert!(
        !in_a_files
            .iter()
            .any(|f| f.contains(id1) || f.contains(id2)),
        "separate share must have its own history: {in_a}"
    );

    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));

    // After the run stops, `--resume` picks `id2` (the newest `.db`), passes
    // `--resume <id2>`, and does not submit `PROMPT`.
    let resumed = scratch.run(&["--resume", "kept", "-p", "continue now"]);
    let args = array(&resumed, &["arguments"]);
    assert_eq!(
        args[args.len() - 4..],
        ["--resume", id2, "-p", "continue now"],
        "{resumed}"
    );
    // Rebuilt with a `-wal` updating `id1`, `--resume` picks `id1`.
    let history = state(&scratch, "kept").join("sessions/antigravity/agent");
    let wal = history.join(format!("tree/{id1}.db-wal"));
    // A 32-byte header, then a frame.
    fs::write(&wal, [0u8; 64]).unwrap();
    record(&history, &format!("FILE \"{id1}.db-wal\" 644"));
    fs::File::options()
        .write(true)
        .open(&wal)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_030))
        .unwrap();
    let resumed_wal = scratch.run(&["--resume", "kept", "-p", "after wal"]);
    let wal_args = array(&resumed_wal, &["arguments"]);
    assert_eq!(
        wal_args[wal_args.len() - 4..],
        ["--resume", id1, "-p", "after wal"],
        "{resumed_wal}"
    );

    // `proj-b` has no session of its own.
    let no_b = scratch.ap(&[
        "run", "--resume", "kept", "--share", proj_b_str, "-p", PROMPT,
    ]);
    assert_eq!(no_b.status.code(), Some(FAILED), "{no_b:?}");
    assert!(
        String::from_utf8_lossy(&no_b.stderr)
            .contains("agent kept has no session in /home/agent/proj-b to resume"),
        "{no_b:?}"
    );
}

// spec(PERSIST across harnesses): | `home` | The agent's whole home directory, including `sessions` but not shares | `/home/agent` | `/home/agent` | `/home/agent` | `/home/agent` |
// spec(PERSIST): Only `AUTH login` persists a sign-in.
// spec(PERSIST): Files the adapter manages (the harness binary and its generated configuration) are regenerated from the image on every run.
#[test]
fn persist_home_for_antigravity_keeps_home_regenerates_managed_and_leaves_out_login() {
    let scratch = scratch("persist-home-antigravity");
    let skill_dir = scratch.root.join("both/skills/hello");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: hello\ndescription: Greet.\n---\n\nVersion 1.\n",
    )
    .unwrap();
    let plugin_dir = scratch.root.join("both/plugins/demo");
    fs::create_dir_all(plugin_dir.join(".antigravity-plugin")).unwrap();
    fs::create_dir_all(plugin_dir.join("skills/p")).unwrap();
    fs::write(
        plugin_dir.join(".antigravity-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        plugin_dir.join("skills/p/SKILL.md"),
        "---\nname: p\ndescription: P.\n---\n\nPlugin v1.\n",
    )
    .unwrap();
    let base = "PERSIST home\nSYSTEM From v1.\nSKILL ./skills\nPLUGIN ./plugins/demo\n";
    scratch.build("both", &fake_antigravity(&format!("AUTH login\n{base}")));
    let first = [
        "put notes.txt kept",
        "put .gemini/antigravity-cli/antigravity-oauth-token-unified tok1",
        "put .gemini/antigravity-cli/antigravity-oauth-token-unified-session tok2",
        "put .config/antigravity/credential-user-scope tok3",
        "put .gemini/antigravity-cli/settings.json {\"colorScheme\":\"dark\"}",
    ];
    scratch.run(&["both", "-p", &first.join("\n")]);

    // With `AUTH login` + `PERSIST home`, the three login files and home files stay.
    let kept_report = scratch.run(&["both", "-p", PROMPT]);
    let files = array(&kept_report, &["files"]);
    for expected in [
        "notes.txt",
        ".gemini/antigravity-cli/antigravity-oauth-token-unified",
        ".gemini/antigravity-cli/antigravity-oauth-token-unified-session",
        ".config/antigravity/credential-user-scope",
    ] {
        assert!(
            files.iter().any(|f| f == expected),
            "missing {expected} in {kept_report}"
        );
    }

    // Rebuilding without `AUTH login` removes all three Antigravity login files
    // from the home while keeping the rest of the home and regenerating managed files.
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: hello\ndescription: Greet.\n---\n\nVersion 2.\n",
    )
    .unwrap();
    fs::write(
        plugin_dir.join("skills/p/SKILL.md"),
        "---\nname: p\ndescription: P.\n---\n\nPlugin v2.\n",
    )
    .unwrap();
    let v2 = "PERSIST home\nSYSTEM From v2.\nSKILL ./skills\nPLUGIN ./plugins/demo\nENV FAKE_HARNESS_SLEEP 300\n";
    scratch.build("both", &fake_antigravity(v2));
    let (mut run, name, report) = start_reporting(&scratch, "both", &[]);
    let files = array(&report, &["files"]);
    assert!(files.iter().any(|f| f == "notes.txt"), "{report}");
    for removed in [
        ".gemini/antigravity-cli/antigravity-oauth-token-unified",
        ".gemini/antigravity-cli/antigravity-oauth-token-unified-session",
        ".config/antigravity/credential-user-scope",
    ] {
        assert!(
            !files.iter().any(|f| f == removed),
            "login file {removed} must be removed without AUTH login: {report}"
        );
    }
    let cat = |path: &str| {
        let out = scratch.exec(&name, &["cat", path], b"");
        assert_eq!(out.status.code(), Some(0), "{path}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(cat("/home/agent/.gemini/AGENTS.md"), "From v2.\n");
    assert!(cat("/home/agent/.gemini/config/skills/hello/SKILL.md").contains("Version 2."));
    assert!(
        cat("/home/agent/.gemini/config/plugins/demo/skills/p/SKILL.md").contains("Plugin v2.")
    );
    let settings = cat("/home/agent/.gemini/antigravity-cli/settings.json");
    assert!(
        settings.contains("\"colorScheme\": \"dark\"")
            && settings.contains("\"onboardingComplete\": true")
            && settings.contains("\"/home/agent\""),
        "{settings}"
    );
    printed(&scratch.ap(&["stop", &name]), "");
    wait_within(&mut run, Duration::from_secs(60));
}

/// An OpenCode Agentfile using the fake harness, with `more` appended.
fn fake_opencode(more: &str) -> String {
    format!("AGENT opencode:2.5.1\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_STATUS {STATUS}\n{more}")
}

/// What inotify reports opened in a directory since it began to watch it.
struct Opened(File);

impl Opened {
    fn watch(dir: &Path) -> Opened {
        let name = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `inotify_init1` takes no pointers, and returns a new
        // descriptor that nothing else owns.
        let events = unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            File::from_raw_fd(fd)
        };
        // SAFETY: the descriptor is open, and the name is a valid C string
        // that outlives the call.
        let watch =
            unsafe { libc::inotify_add_watch(events.as_raw_fd(), name.as_ptr(), libc::IN_OPEN) };
        assert!(watch >= 0, "{}", io::Error::last_os_error());
        Opened(events)
    }

    /// Whether a file whose name starts with `name` was opened since the last
    /// call.
    fn opened(&mut self, name: &str) -> bool {
        let mut events = vec![0; 64 << 10];
        let read = match self.0.read(&mut events) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => 0,
            Err(error) => panic!("{error}"),
        };
        (events[..read].windows(name.len())).any(|bytes| bytes == name.as_bytes())
    }
}

// spec(AUTH): The adapter maps `AUTH login` to that harness's own sign-in files, so an `AUTH login` line still works after you change `AGENT` too.
// spec(AUTH): With **`AUTH login`**, `ap` never reads, parses, or sends the credentials that the harness's login flow creates.
// spec(AUTH under OpenCode): Under OpenCode, the sign-in lives in OpenCode's database, `~/.local/share/opencode/opencode.db`, which holds the conversation history too, so `AUTH login` keeps that history (see [PERSIST under OpenCode](#persist-under-opencode)).
// spec(AUTH under OpenCode): You choose the provider to sign in to inside OpenCode, and `ap` never learns it.
// spec(MODE under OpenCode): OpenCode saves a rule in its database when you answer a request with `allow_always`.
// spec(MODE under OpenCode): `AUTH login` keeps that database, so with it, the rule holds in later runs too.
// spec(PERSIST): It fails if that directory has no session, or if another run of the agent is active in it.
// spec(PERSIST under OpenCode): The OpenCode adapter maps each `PERSIST` name to OpenCode's own files.
// spec(PERSIST under OpenCode): Under OpenCode, one database holds the history of every directory, so two host directories that both appear as `~/<name>` in the guest share it.
// spec(PERSIST under OpenCode): Under OpenCode, only one run of the agent can be active at a time with `AUTH login` too, as [PERSIST](#persist) says for `PERSIST home`, because OpenCode's database keeps a write-ahead log, which can't be shared between VMs.
// spec(PERSIST across harnesses): | `sessions` | Conversation history, so runs can resume | `~/.claude/projects` | `~/.codex/sessions` | `~/.gemini/antigravity-cli/conversations` | `~/.local/share/opencode/opencode.db` |
// spec(PERSIST across harnesses): | Sign-in | `AUTH login` | `~/.claude/.credentials.json`, replaced by rename | `~/.codex/auth.json`, replaced by rename, and the locks `auth.lock` and `auth.json.lock` beside it | `~/.gemini/antigravity-cli/antigravity-oauth-token-unified`, `~/.gemini/antigravity-cli/antigravity-oauth-token-unified-session`, and `~/.config/antigravity/credential-user-scope` | `~/.local/share/opencode/opencode.db`, written in place, with its write-ahead log beside it |
// spec(PERSIST across harnesses): | Conversation history | `PERSIST sessions` and `PERSIST home` | Each session's files in `~/.claude/projects/<directory>/`, appended in place | A file per session in `~/.codex/sessions/<year>/<month>/<day>/`, appended in place | A SQLite database per conversation (`<id>.db`) in `~/.gemini/antigravity-cli/conversations/`, updated in place with a write-ahead log beside it | The same database as the sign-in |
#[test]
fn auth_login_keeps_opencode_s_one_database_and_one_run_at_a_time_has_it() {
    let scratch = scratch("login-opencode");
    let [one, two] = ["one/app", "two/app"].map(|dir| {
        let dir = scratch.root.join(dir);
        fs::create_dir_all(&dir).unwrap();
        dir.to_str().unwrap().to_owned()
    });
    let sleeping = "AUTH login\nENV FAKE_HARNESS_SLEEP 300\n";
    scratch.build("signed", &fake_opencode(sleeping));
    let start = |share: &str| {
        let mut command = run_command(&scratch, "signed", PROMPT, &[]);
        command.args(["--share", share]);
        start_run(&scratch, command)
    };
    let stop = |mut run: Started, name: &str| {
        printed(&scratch.ap(&["stop", name]), "");
        wait_within(&mut run, Duration::from_secs(60));
    };

    // None of these bytes is SQLite's, so whatever reads them as a database
    // fails. T2 has OpenCode's own sign-in, sessions, and saved rule there.
    let (run, name, _) = start(&one);
    let write = r"cd ~/.local/share/opencode && mkdir log &&
        printf 'not a database\000' > opencode.db && printf 'not a log\000' > opencode.db-wal &&
        printf 'not an index\000' > opencode.db-shm && echo typed > log/opencode.log";
    printed(&scratch.exec(&name, &["sh", "-c", write], b""), "");

    // A second run fails, even in another directory, and names the first.
    let refused = |name: &str, args: &[&str]| {
        let second = scratch.ap(&[&["run", "signed", "-p", PROMPT], args].concat());
        assert_eq!(second.status.code(), Some(FAILED), "{second:?}");
        let said = String::from_utf8_lossy(&second.stderr);
        let names = format!(
            "run {name} of agent signed is active, and only one run of an agent with `AUTH login` under OpenCode can be active at a time"
        );
        assert!(said.contains(&names), "{said}");
    };
    refused(&name, &["--share", &two]);
    stop(run, &name);

    // The store has the database, its log, and its index, as the guest wrote
    // them, and nothing else of OpenCode's data.
    let tree = sign_in(&scratch, "signed", "opencode");
    let kept = [
        ("opencode.db", &b"not a database\0"[..]),
        ("opencode.db-shm", b"not an index\0"),
        ("opencode.db-wal", b"not a log\0"),
    ];
    assert_eq!(names_in(&tree), kept.map(|(name, _)| name));
    let as_written = || {
        for (name, bytes) in kept {
            assert_eq!(fs::read(tree.join(name)).unwrap(), bytes, "{name}");
        }
    };
    as_written();

    // A run in another directory of the same name has the same ones, also with
    // `PERSIST sessions`. `ap` opens none of them by itself, and opens one for
    // the guest once the guest does.
    let sessions = format!("{sleeping}PERSIST sessions\n");
    for lines in [sleeping, &sessions] {
        scratch.build("signed", &fake_opencode(lines));
        let mut watch = Opened::watch(&tree);
        let (run, name, _) = start(&two);
        assert!(!watch.opened("opencode.db"), "{lines}");
        let database = "/home/agent/.local/share/opencode/opencode.db";
        printed(
            &scratch.exec(&name, &["cat", database], b""),
            "not a database\0",
        );
        assert!(watch.opened("opencode.db"), "{lines}");
        if lines != sleeping {
            refused(&name, &["--share", &two, "--resume"]);
        }
        stop(run, &name);
        assert!(!watch.opened("opencode.db"), "{lines}");
        as_written();
    }
}

// spec(PERSIST under OpenCode): The OpenCode adapter maps each `PERSIST` name to OpenCode's own files.
// spec(PERSIST across harnesses): | `home` | The agent's whole home directory, including `sessions` but not shares | `/home/agent` | `/home/agent` | `/home/agent` | `/home/agent` |
// spec(PERSIST across harnesses): | First-launch state | `AUTH login` and `PERSIST home` | `~/.claude.json`, replaced by rename | None. `~/.codex/config.toml` holds it, and comes from the image on every run | `~/.gemini/antigravity-cli/settings.json`, which only `PERSIST home` keeps. Each run marks onboarding complete there, and trusts its working directory | None. OpenCode asks nothing at its first launch |
#[test]
fn persist_home_keeps_opencode_s_database_in_the_home() {
    let scratch = scratch("home-opencode");
    let lines = "AUTH login\nPERSIST home\nSYSTEM Be careful.\n";
    scratch.build("home", &fake_opencode(lines));
    let files = |report: &str| -> Vec<String> {
        (array(report, &["files"]).into_iter())
            .filter(|file| file.contains("opencode") || file == "notes.txt")
            .collect()
    };
    // `ap` writes nothing that OpenCode could take for its first launch.
    let first = [
        "put notes.txt kept",
        "put .local/share/opencode/opencode.db not a database",
        "put .local/share/opencode/log/opencode.log typed",
    ];
    let report = scratch.run(&["home", "-p", &first.join("\n")]);
    assert_eq!(files(&report), [".config/opencode/AGENTS.md"]);
    let report = scratch.run(&["home", "-p", PROMPT]);
    assert_eq!(
        files(&report),
        [
            ".config/opencode/AGENTS.md",
            ".local/share/opencode/log/opencode.log",
            ".local/share/opencode/opencode.db",
            "notes.txt",
        ]
    );
    let database = "home/tree/upper/.local/share/opencode/opencode.db";
    assert_eq!(
        fs::read_to_string(state(&scratch, "home").join(database)).unwrap(),
        "not a database\n"
    );
}
