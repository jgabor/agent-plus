//! The `desktop` tier in real runs, and the toolchains it shares with
//! `standard`: a static `ap` builds an agent, whose harness is the fake one,
//! on the OS layers that `guest/os/pin.toml` pins, and runs it. `t1::os`
//! fetches the layers from their releases once, and each test's store starts
//! with them.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead, BufReader, Lines, Read, Write};
use std::net::TcpListener;
use std::ops::Range;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agentfile::Os;
use ap::fetch;
use compositor::input::{ABS_X, ABS_Y, EV_ABS, EV_KEY, EV_SYN, Event, SYN_REPORT};
use compositor::{Headless, Socket};
use guest::linux::{open_terminal, take_terminal};
use guest::protocol::{Size, Window};
use t1::client::runs_of;
use t1::scratch::Scratch;
use t1::started::Started;
use t1::{first_difference, guest_binary, os, screen_with_window, sha256};
use vmm::gpu::{HEIGHT, WIDTH};

/// How long one command may take before `timeout` stops it, and any VM it
/// holds with it. A guard against a hang, far past the seconds a run takes
/// to start.
const TIMEOUT: Duration = Duration::from_secs(180);
/// A guard against a hang, as [`TIMEOUT`] is, for what the test waits for.
const WAIT: Duration = Duration::from_secs(120);
/// The agent, with no `OS` line, so its tier is `desktop`.
const AGENTFILE: &str = "AGENT claude:0.0.0\nNETWORK -\nENV FAKE_HARNESS_SLEEP 300\n";
/// The agent, whose harness exits once its prompt's steps are done, and
/// waits for a file as long as [`WAIT`].
const STEPPED: &str = "AGENT claude:0.0.0\nNETWORK -\nENV FAKE_HARNESS_WAIT 120\n";
const COMPOSITOR: &str = "/usr/lib/ap/compositor";
/// Where a run of an agent that [`build_with_client`] built finds the
/// window client.
const WINDOW_CLIENT: &str = "/home/agent/client/window-client";
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const KEY_A: u16 = 30;
/// The key that types `y` in a US layout, and `z` in a German one.
const KEY_Y: u16 = 21;
/// The directories of the toolchains Debian doesn't ship, before the rest
/// of `PATH`.
const TOOLCHAINS: &str = "/home/agent/.cargo/bin:/home/agent/.local/bin:\
                          /home/agent/.local/share/vite-plus/bin:/usr/local/go/bin";

/// A scratch home for the test `test`.
fn scratch(test: &str) -> Scratch {
    let name = format!("desktop-tier-{test}");
    Scratch::new(env!("CARGO_TARGET_TMPDIR"), &name, os::put_desktop, TIMEOUT)
}

/// How these checks run the agents a [`Scratch`] builds.
trait Runs {
    /// The lockfile of the agent `name`.
    fn lock(&self, name: &str) -> String;

    /// Starts `command`, a headless `ap run`, and returns it, the run's
    /// name, and the harness's report, once the harness has reported.
    fn start(&self, command: Command) -> (Started, String, String);

    /// Runs `script` with `sh` in the run `name`, as `agent`, and returns
    /// what it printed, once it has exited 0.
    fn sh(&self, name: &str, script: &str) -> String;
}

impl Runs for Scratch {
    fn lock(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name).join("Agentfile.lock")).unwrap()
    }

    fn start(&self, mut command: Command) -> (Started, String, String) {
        let mut run = Started(command.stdout(Stdio::piped()).spawn().unwrap());
        let mut report = String::new();
        BufReader::new(run.0.stdout.take().unwrap())
            .read_line(&mut report)
            .unwrap();
        assert!(report.starts_with("{\"arguments\":"), "{report}");
        let ps = self.ap(&["ps"]);
        let ps = String::from_utf8(ps.stdout).unwrap();
        let rows: Vec<&str> = ps.lines().skip(1).collect();
        assert_eq!(rows.len(), 1, "{ps}");
        let name = rows[0].split_whitespace().next().unwrap().to_owned();
        (run, name, report)
    }

    fn sh(&self, name: &str, script: &str) -> String {
        let output = self.ap(&["exec", name, "sh", "-c", script]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
}

/// Prints how many processes in the guest run the compositor. The pattern
/// can't match its own `grep`.
const COMPOSITORS: &str = "grep -ls '/usr/lib/ap/composito[r]' /proc/[0-9]*/cmdline | wc -l";

/// A Wayland client, in the standard tier's Python, that asks the display
/// for its registry and waits for the answer to a sync, which needs a
/// compositor that runs.
const CLIENT: &str = r#"
import os, socket, struct
s = socket.socket(socket.AF_UNIX)
s.settimeout(60)
s.connect(os.path.join(os.environ["XDG_RUNTIME_DIR"], os.environ["WAYLAND_DISPLAY"]))
def send(target, opcode, *args):
    body = b"".join(struct.pack("<I", arg) for arg in args)
    s.sendall(struct.pack("<IHH", target, opcode, 8 + len(body)) + body)
send(1, 1, 2)
send(1, 0, 3)
data = b""
while True:
    while len(data) < 8:
        data += s.recv(4096)
    target, opcode, size = struct.unpack("<IHH", data[:8])
    while len(data) < size:
        data += s.recv(4096)
    data = data[size:]
    if (target, opcode) == (3, 0):
        print("synced")
        break
"#;

// spec(OS): `OS` chooses one of three curated operating system images.
// spec(OS): The default is `desktop`.
// spec(OS): | `standard` | `minimal`, plus curated toolchains |
// spec(OS): | `desktop` | `standard`, plus our Wayland compositor, Chromium, and computer-use tools |
// spec(OS): Images are read-only, versioned with `ap` releases, pinned by the lockfile, and updated with `ap update`.
// spec(OS): In the `standard` and `desktop` tiers, each toolchain's directory comes first on the `PATH` of the harness and of each command that `ap exec` runs.
#[test]
fn an_agent_with_no_os_line_runs_on_the_desktop_tier_s_layers() {
    let scratch = scratch("default");
    let names = os::DESKTOP;
    let pinned: Vec<String> = (ap::lock::pinned(Os::Desktop).iter())
        .map(|image| format!("{image}\n"))
        .collect();

    // A lock that records other versions of the layers keeps them, and the
    // store has them, since only their versions differ.
    let older: String = (pinned.iter())
        .map(|line| line.replace("13-ap.", "13-ap.9"))
        .collect();
    let built = scratch.build_locked("desktop", AGENTFILE, &older);
    let hits: String = names
        .iter()
        .map(|name| format!("hit OS {name}\n"))
        .collect();
    assert!(built.starts_with(&hits), "{built}");
    assert!(scratch.lock("desktop").ends_with(&older));
    // `ap update` locks the layers `ap` pins.
    let dir = scratch.root.join("desktop");
    let updated = scratch.ap(&["update", dir.to_str().unwrap()]);
    assert_eq!(updated.status.code(), Some(0), "{updated:?}");
    assert!(scratch.lock("desktop").ends_with(&pinned.concat()));

    let (mut run, name, report) = scratch.start(scratch.command(&["run", "desktop", "-p", "go"]));
    assert!(report.contains("\"WAYLAND_DISPLAY\":"), "{report}");
    assert!(
        report.contains(&format!("\"PATH\":\"{TOOLCHAINS}:")),
        "{report}"
    );

    // Nothing has opened the display, so no compositor runs.
    assert_eq!(scratch.sh(&name, COMPOSITORS).trim(), "0");
    // Each toolchain runs from where `PATH` finds it, and so do Chromium and
    // the compositor's file.
    let found = scratch.sh(
        &name,
        "for tool in git bash curl rg gcc make pkg-config cargo rustc go uv python3 node npm; \
         do command -v $tool; done; test -x /usr/bin/chromium; test -x /usr/lib/ap/compositor; \
         cargo --version >&2; go version >&2; python3 --version >&2; gcc --version >&2",
    );
    let home = "/home/agent";
    assert_eq!(
        found.lines().collect::<Vec<_>>(),
        [
            "/usr/bin/git".to_owned(),
            "/usr/bin/bash".to_owned(),
            "/usr/bin/curl".to_owned(),
            "/usr/bin/rg".to_owned(),
            "/usr/bin/gcc".to_owned(),
            "/usr/bin/make".to_owned(),
            "/usr/bin/pkg-config".to_owned(),
            format!("{home}/.cargo/bin/cargo"),
            format!("{home}/.cargo/bin/rustc"),
            "/usr/local/go/bin/go".to_owned(),
            format!("{home}/.local/bin/uv"),
            format!("{home}/.local/bin/python3"),
            format!("{home}/.local/share/vite-plus/bin/node"),
            format!("{home}/.local/share/vite-plus/bin/npm"),
        ]
    );

    // The first program to open the display starts the compositor from its
    // layer, which no run can change.
    let synced = scratch.sh(&name, &format!("python3 -c '{CLIENT}'"));
    assert_eq!(synced, "synced\n");
    assert_eq!(scratch.sh(&name, COMPOSITORS).trim(), "1");
    let writable = format!("test -w {COMPOSITOR} && echo yes || echo no");
    assert_eq!(scratch.sh(&name, &writable), "no\n");

    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    run.0.wait().unwrap();
    // The run changed no layer: each one's copy still has its digest.
    for name in names {
        let digest = fetch::os(name).sha256;
        let copy = (scratch.home)
            .join(".local/share/ap/plain-layers")
            .join(digest);
        assert_eq!(sha256(&copy), digest, "{name}");
    }
}

/// A package registry on your host that has no package. It notes each
/// request's target.
fn registry() -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let noted = Arc::clone(&seen);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let noted = Arc::clone(&noted);
            thread::spawn(move || {
                stream.set_read_timeout(Some(WAIT)).unwrap();
                let mut lines = BufReader::new(&stream).lines().map_while(Result::ok);
                let Some(request) = lines.next() else { return };
                let target = request.split(' ').nth(1).unwrap_or_default();
                noted.lock().unwrap().push(target.to_owned());
                let _ = lines.find(String::is_empty);
                let _ = (&stream).write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            });
        }
    });
    (port, seen)
}

// spec(MCP): Commands like `npx` and `uvx` use the OS toolchains.
// spec(MCP): Packages they download at run time need `NETWORK` to allow the registry, and they are not in the lockfile.
#[test]
fn an_mcp_server_s_npx_or_uvx_downloads_only_where_network_allows() {
    let scratch = scratch("mcp-npx");
    let (allowed, asked) = registry();
    let (denied, refused) = registry();
    let servers = [("allowed", allowed), ("denied", denied)].map(|(name, port)| {
        let registry = format!("http://host.ap.internal:{port}");
        format!(
            r#""npx-{name}": {{"command": "npx", "args": ["--yes", "--fetch-retries=0", "--registry={registry}/", "ap-no-package"]}},
               "uvx-{name}": {{"command": "uvx", "args": ["--default-index={registry}/simple", "ap-no-package"], "env": {{"UV_HTTP_RETRIES": "0"}}}}"#
        )
    });
    let source = scratch.root.join("tools/servers");
    fs::create_dir_all(&source).unwrap();
    let found = r#""found": {"command": "sh", "args": ["-c", "command -v npx; command -v uvx"]}"#;
    let manifest = format!(r#"{{"mcpServers": {{{found}, {}}}}}"#, servers.join(", "));
    fs::write(source.join(".mcp.json"), manifest).unwrap();
    scratch.build(
        "tools",
        &format!(
            "AGENT claude:0.0.0\nOS standard\nMCP ./servers\n\
             NETWORK -\nNETWORK +host.ap.internal:{allowed}\n"
        ),
    );
    let lock = scratch.lock("tools");
    assert!(!lock.contains("ap-no-package"), "{lock}");

    // In each run, the harness starts a server that says where `PATH` finds
    // both commands, and then one that fails, since no registry has its
    // package.
    for server in ["npx-allowed", "uvx-allowed", "npx-denied", "uvx-denied"] {
        let prompt = format!("mcp found\nmcp {server}");
        let run = scratch.ap(&["run", "tools", "-p", &prompt]);
        assert_eq!(run.status.code(), Some(1), "{server}: {run:?}");
        let stdout = String::from_utf8(run.stdout).unwrap();
        let lines: Vec<&str> = stdout.lines().skip(1).take(2).collect();
        assert_eq!(
            lines,
            [
                "/home/agent/.local/share/vite-plus/bin/npx",
                "/home/agent/.local/bin/uvx",
            ],
            "{stdout}"
        );
    }
    // `npx` may ask more than once, and for a newer npm.
    let asked = asked.lock().unwrap();
    for target in ["/ap-no-package", "/simple/ap-no-package/"] {
        assert!(asked.iter().any(|asked| asked == target), "{asked:?}");
    }
    assert_eq!(*refused.lock().unwrap(), [""; 0]);
    assert_eq!(scratch.lock("tools"), lock);
}

/// Prints how many bytes of the guest's memory are online, from its memory
/// blocks, as `t1::memory` reads them.
const ONLINE: &str = "blocks=$(grep -lx 1 /sys/devices/system/memory/memory*/online | wc -l); \
                      echo $((blocks * 0x$(cat /sys/devices/system/memory/block_size_bytes)))";
/// What SPEC.md's Run section gives every run's VM at boot.
const BOOT_MEMORY: &str = "536870912";

// spec(Run): In the `desktop` tier, the VM's memory grows when the desktop starts, and not before.
#[test]
fn an_os_desktop_run_has_no_compositor_and_no_more_memory_until_first_use() {
    let scratch = scratch("lazy");
    let agentfile = "AGENT claude:0.0.0\nOS desktop\nNETWORK -\nENV FAKE_HARNESS_SLEEP 300\n";
    scratch.build("lazy", agentfile);
    let (mut run, name, _) = scratch.start(scratch.command(&["run", "lazy", "-p", "go"]));

    // The harness has started, and nothing has opened the display, so no
    // compositor runs, and the memory is what the guest booted with. A
    // command that doesn't open the display changes neither.
    for _ in 0..2 {
        assert_eq!(scratch.sh(&name, COMPOSITORS).trim(), "0");
        assert_eq!(scratch.sh(&name, ONLINE).trim(), BOOT_MEMORY);
        assert_eq!(scratch.sh(&name, "echo here"), "here\n");
    }

    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    run.0.wait().unwrap();
}

// spec(Run): **Desktop.** With `OS desktop`, `ap run --gui <agent>` opens the agent's desktop in a native window.
// spec(Run): The window's title is the agent's name and the run's name, as in `try-context7 k3x9q2mf`, and nothing the guest chose.
#[test]
fn ap_run_gui_opens_the_desktop_of_a_desktop_run_in_a_window() {
    let scratch = scratch("gui");
    scratch.build("watched", AGENTFILE);
    // Our compositor, headless on the host, is the session's display.
    let socket = scratch.runtime.join("wayland-0");
    let display = Headless::serve(Socket::bind(&socket).unwrap());
    let mut command = scratch.command(&["run", "watched", "--gui", "-p", "go"]);
    command.env("WAYLAND_DISPLAY", "wayland-0");
    let (mut run, name, _) = scratch.start(command);

    let windows = wait_for_windows(&display, 1);
    assert_eq!(windows[0].title, format!("watched {name}"));
    // Opening the window started the desktop, though nothing in the guest
    // opened the display.
    desktop_started(&scratch, &name);

    // The run's end closes the window.
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    run.0.wait().unwrap();
    assert_eq!(display.windows(), []);
    display.stop().unwrap();
}

// spec(Run): If the window can't open, `ap` says why, and the run goes on without it.
#[test]
fn a_window_that_can_t_open_leaves_the_run_running() {
    let scratch = scratch("no-window");
    scratch.build("unwatched", AGENTFILE);
    // A socket where the session's display should be, which closes each
    // connection before it says anything.
    let listener = UnixListener::bind(scratch.runtime.join("wayland-0")).unwrap();
    thread::spawn(move || {
        for connection in listener.incoming() {
            drop(connection);
        }
    });
    let mut command = scratch.command(&["run", "unwatched", "--gui", "-p", "go"]);
    command.env("WAYLAND_DISPLAY", "wayland-0");
    command.stderr(Stdio::piped());
    let (mut run, name, report) = scratch.start(command);
    assert!(report.contains("\"WAYLAND_DISPLAY\":"), "{report}");
    // The run runs: a command in it answers.
    assert_eq!(scratch.sh(&name, "echo here"), "here\n");
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let mut stderr = String::new();
    run.0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    run.0.wait().unwrap();
    assert!(stderr.contains("ap: can't open the window: "), "{stderr}");
}

// spec(ap attach): With `--gui`, `ap attach` also opens the run's desktop in a window, as `ap run --gui` does (see [Run](#run)), and fails with status 125 where `ap run --gui` does.
#[test]
fn ap_attach_gui_opens_the_desktop_of_a_run_started_without_a_window() {
    let scratch = scratch("attach-gui");
    build_with_client(&scratch, "watched");
    let (mut run, name, _) = scratch.start(scratch.command(&["run", "watched", "-p", "go"]));
    // Our compositor, headless on the host, is the session's display.
    let display = Headless::serve(Socket::bind(&scratch.runtime.join("wayland-0")).unwrap());
    let mut attach = scratch.command(&["attach", "--gui", &name]);
    attach.env("WAYLAND_DISPLAY", "wayland-0");
    let mut attach = Started(attach.spawn().unwrap());

    let windows = wait_for_windows(&display, 1);
    assert_eq!(windows[0].title, format!("watched {name}"));
    // Opening the window started the desktop, though nothing in the guest
    // opened the display.
    desktop_started(&scratch, &name);
    // The window shows the desktop's screen, and your pointer and keys in it
    // reach the desktop.
    let (_client, mut said) = show_client(&scratch, &name, 300);
    shows_client(&display, windows[0].id, 300);
    click_and_type(&display, &mut said);

    // The run's end closes the window, and `ap attach` exits with the run's
    // status.
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let ran = run.0.wait().unwrap();
    assert_eq!(attach.0.wait().unwrap().code(), ran.code());
    assert_eq!(display.windows(), []);
    display.stop().unwrap();
}

// spec(ap attach): With `--gui`, `ap attach` also opens the run's desktop in a window, as `ap run --gui` does (see [Run](#run)), and fails with status 125 where `ap run --gui` does.
// spec(Run): On a session with no Wayland socket, `--gui` fails with status 125 before the run starts, and says that it needs one.
#[test]
fn ap_attach_gui_needs_a_wayland_socket_and_a_desktop_run() {
    let scratch = scratch("attach-gui-fails");
    let agentfile = "AGENT claude:0.0.0\nOS standard\nNETWORK -\nENV FAKE_HARNESS_SLEEP 300\n";
    scratch.build("plain", agentfile);
    let (mut run, name, _) = scratch.start(scratch.command(&["run", "plain", "-p", "go"]));
    let refused = |output: std::process::Output, says: &str| {
        assert_eq!(output.status.code(), Some(125), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr, format!("ap: {says}\n"));
    };

    // The session has no Wayland socket.
    refused(
        scratch.ap(&["attach", "--gui", &name]),
        "`ap attach --gui` needs a Wayland socket, and this session has none",
    );
    refused(
        scratch.ap(&["run", "plain", "--gui", "-p", "go"]),
        "`ap run --gui` needs a Wayland socket, and this session has none",
    );
    // It has one, and the run's tier is what fails.
    let display = UnixListener::bind(scratch.runtime.join("wayland-0")).unwrap();
    thread::spawn(move || {
        for connection in display.incoming() {
            drop(connection);
        }
    });
    let mut attach = scratch.command(&["attach", "--gui", &name]);
    refused(
        attach.env("WAYLAND_DISPLAY", "wayland-0").output().unwrap(),
        "`ap attach --gui` needs `OS desktop`, and agent plain has `OS standard`",
    );

    // The run goes on.
    assert_eq!(scratch.sh(&name, "echo here"), "here\n");
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    run.0.wait().unwrap();
}

// spec(ap attach): Closing the window leaves the run running and `ap attach` attached.
// spec(ap attach): Ending `ap attach` closes its window and leaves the run running.
// spec(ap attach): The window of `ap run --gui` and the window of each `ap attach --gui` can be open at once.
// spec(ap attach): Each shows the same screen, and your pointer and keys in each reach the desktop.
#[test]
fn the_windows_of_ap_run_and_each_ap_attach_show_one_desktop() {
    let scratch = scratch("windows");
    build_with_client(&scratch, "watched");
    let display = Headless::serve(Socket::bind(&scratch.runtime.join("wayland-0")).unwrap());
    let mut command = scratch.command(&["run", "watched", "--gui", "-p", "go"]);
    command.env("WAYLAND_DISPLAY", "wayland-0");
    let (mut run, name, _) = scratch.start(command);
    let run_window = wait_for_windows(&display, 1)[0].id;
    let attach = || {
        let mut attach = scratch.command(&["attach", "--gui", &name]);
        Started(attach.env("WAYLAND_DISPLAY", "wayland-0").spawn().unwrap())
    };
    let mut attached = attach();
    let listed = wait_for_windows(&display, 2);
    let attached_window = listed[1].id;
    assert_eq!(listed[1].title, format!("watched {name}"));

    // Both show the same screen. The newest window is on top, so the click
    // and the key reach the desktop through `ap attach`'s.
    let (_first, mut said) = show_client(&scratch, &name, 300);
    shows_client(&display, run_window, 300);
    shows_client(&display, attached_window, 300);
    click_and_type(&display, &mut said);

    // Closing `ap attach`'s window leaves it attached, which its status at
    // the run's end shows.
    display.close(attached_window);
    assert_eq!(wait_for_windows(&display, 1)[0].id, run_window);
    // Ending another `ap attach` closes its window, and the run goes on.
    let other = attach();
    wait_for_windows(&display, 2);
    drop(other);
    assert_eq!(wait_for_windows(&display, 1)[0].id, run_window);

    // A new client in the run shows in `ap run`'s window, and the click and
    // the key reach the desktop through it.
    let (_second, mut said) = show_client(&scratch, &name, 400);
    shows_client(&display, run_window, 400);
    click_and_type(&display, &mut said);

    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let ran = run.0.wait().unwrap();
    assert_eq!(attached.0.wait().unwrap().code(), ran.code());
    assert_eq!(display.windows(), []);
    display.stop().unwrap();
}

// spec(ap attach): With more than one window, the desktop uses the keyboard layout of the window that last opened, got your keyboard, was clicked, or changed its layout while it had your keyboard, even once that window closes.
#[test]
fn the_desktop_uses_the_layout_of_the_window_you_type_in() {
    let scratch = scratch("window-layouts");
    build_with_client(&scratch, "watched");
    // Two sessions, each with a window, so each keeps its keyboard there
    // while you type in the other.
    let session = |socket: &str, layout: &str| {
        let display = Headless::serve(Socket::bind(&scratch.runtime.join(socket)).unwrap());
        display.layout(layout).unwrap();
        display
    };
    let yours = session("wayland-0", "us");
    let other = session("wayland-1", "fr");
    let mut command = scratch.command(&["run", "watched", "--gui", "-p", "go"]);
    command.env("WAYLAND_DISPLAY", "wayland-0");
    let (mut run, name, _) = scratch.start(command);
    wait_for_windows(&yours, 1);
    // The window starts the desktop once it has sent it your keymap, so the
    // client, which would start it too, hears of no other.
    desktop_started(&scratch, &name);
    let (_client, said) = show_client(&scratch, &name, 300);
    let mut said = said.map(Result::unwrap);
    let mut next = || said.next().unwrap();

    let types = |next: &mut dyn FnMut() -> String, display: &Headless, code, types| {
        display.input(vec![event(EV_KEY, code, 1), event(EV_KEY, code, 0)]);
        for value in [1, 0] {
            assert_eq!(next(), format!("key {code} {value} {types}"));
        }
    };
    let attach = || {
        let mut attach = scratch.command(&["attach", "--gui", &name]);
        Started(attach.env("WAYLAND_DISPLAY", "wayland-1").spawn().unwrap())
    };
    // The window that opens last gives the desktop its layout, which it
    // keeps once that window closes.
    let mut closed = attach();
    assert_eq!(next(), "keymap French");
    types(&mut next, &other, KEY_A, "q");
    other.close(wait_for_windows(&other, 1)[0].id);
    wait_for_windows(&other, 0);
    types(&mut next, &yours, KEY_A, "q");
    // So does one whose own layout changes while it has your keyboard.
    yours.layout("de").unwrap();
    assert_eq!(next(), "keymap German");
    types(&mut next, &yours, KEY_Y, "z");
    let mut attached = attach();
    assert_eq!(next(), "keymap French");
    types(&mut next, &other, KEY_A, "q");

    // And so does one you click in, each time you go to the other. The
    // client ends once it hears a button let go, so each is held, and each
    // is another. The click and the keymap take different ways into the
    // guest, so either comes first.
    for (display, button, layout, code, keysym) in [
        (&yours, BTN_LEFT, "German", KEY_Y, "z"),
        (&other, BTN_RIGHT, "French", KEY_A, "q"),
    ] {
        display.input(vec![
            event(EV_ABS, ABS_X, 640),
            event(EV_ABS, ABS_Y, 150),
            event(EV_KEY, button, 1),
            event(EV_SYN, SYN_REPORT, 0),
        ]);
        let mut heard = [next(), next()];
        heard.sort();
        let click = format!("button {button} 1 at 640 150");
        assert_eq!(heard, [click, format!("keymap {layout}")]);
        types(&mut next, display, code, keysym);
    }

    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let ran = run.0.wait().unwrap();
    for attach in [&mut closed, &mut attached] {
        assert_eq!(attach.0.wait().unwrap().code(), ran.code());
    }
    yours.stop().unwrap();
    other.stop().unwrap();
}

/// Builds the agent `name` of [`AGENTFILE`], with a share that holds the
/// window client, which its runs find at [`WINDOW_CLIENT`].
fn build_with_client(scratch: &Scratch, name: &str) {
    build_with_client_of(scratch, name, AGENTFILE);
}

/// Builds the agent `name` of `agentfile` as [`build_with_client`] does.
fn build_with_client_of(scratch: &Scratch, name: &str, agentfile: &str) {
    let share = scratch.root.join(name).join("client");
    fs::create_dir_all(&share).unwrap();
    let client = guest_binary::build("window-client");
    fs::copy(client, share.join("window-client")).unwrap();
    scratch.build(name, &format!("{agentfile}SHARE ./client ro\n"));
}

/// Waits for `display` to have `count` windows, and returns them, as
/// [`Headless::windows`] lists them.
fn wait_for_windows(display: &Headless, count: usize) -> Vec<Window> {
    let deadline = Instant::now() + WAIT;
    loop {
        let windows = display.windows();
        if windows.len() == count {
            return windows;
        }
        assert!(Instant::now() < deadline, "{windows:?}, not {count}");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

/// Waits for the desktop of the run `name` to start.
fn desktop_started(scratch: &Scratch, name: &str) {
    let deadline = Instant::now() + WAIT;
    while scratch.sh(name, COMPOSITORS).trim() != "1" {
        assert!(Instant::now() < deadline, "the desktop didn't start");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(100));
    }
}

/// Starts the window client in the run `name`, `height` pixels high, and
/// returns it, and what it says after it has said its window is shown. It
/// is as wide as the screen. Each client in a run needs a height of its
/// own, which names the file it draws in.
fn show_client(
    scratch: &Scratch,
    name: &str,
    height: u32,
) -> (Started, Lines<BufReader<ChildStdout>>) {
    let height = height.to_string();
    let mut command = scratch.command(&["exec", name, WINDOW_CLIENT, "1600", &height]);
    let mut client = Started(command.stdout(Stdio::piped()).spawn().unwrap());
    let mut said = BufReader::new(client.0.stdout.take().unwrap()).lines();
    assert_eq!(
        said.next().unwrap().unwrap(),
        format!("shown 1280 {height}")
    );
    (client, said)
}

/// Waits for the window `id` on `display` to show the desktop with only
/// the window client's window of `height` on it, or under it the windows
/// of the clients before, which are no higher.
fn shows_client(display: &Headless, id: u32, height: u32) {
    let expected = screen_with_window(1280, height);
    let deadline = Instant::now() + WAIT;
    loop {
        let shown = display.pixels(id).expect("the window").rgb();
        let differs = first_difference(&shown, &expected);
        if differs.is_none() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "window {id} differs at {differs:?}"
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

/// An event of an input device on the host.
fn event(kind: u16, code: u16, value: i32) -> Event {
    Event {
        kind,
        code,
        value,
        time: 0,
    }
}

/// Clicks in the client's window on `display`, and types `a`, and checks
/// that the client `said` it got both.
fn click_and_type(display: &Headless, said: &mut Lines<BufReader<ChildStdout>>) {
    let report = event(EV_SYN, SYN_REPORT, 0);
    display.input(vec![
        event(EV_ABS, ABS_X, 640),
        event(EV_ABS, ABS_Y, 150),
        event(EV_KEY, BTN_LEFT, 1),
        report,
        event(EV_KEY, BTN_LEFT, 0),
        report,
        event(EV_KEY, KEY_A, 1),
        event(EV_KEY, KEY_A, 0),
    ]);
    for line in [
        "button 272 1 at 640 150",
        "button 272 0 at 640 150",
        "key 30 1 a",
        "key 30 0 a",
    ] {
        assert_eq!(said.next().unwrap().unwrap(), line);
    }
}

// spec(Run): **Recording.** With `OS desktop`, `ap run --record=<path> <agent>` records the agent's desktop to `<path>` as AV1 video in a WebM container.
// spec(Run): `ap` reads the guest's framebuffer and encodes the video on your host, outside the guest.
// spec(Run): Recording starts when the desktop starts, and not before, so `--record=<path>` alone doesn't start the desktop.
// spec(Run): If the compositor ends and starts again during the run, recording continues in the same file, and its clock runs through the gap.
// spec(Run): `--record=<path>` works on headless and interactive runs, with or without `--gui`, and needs no Wayland session on your host.
// spec(Run): Once recording has started, ending the run, including with `ap stop` or a signal, leaves a valid WebM video at `<path>` up to the last completed frame.
// spec(Run): When it stops, such a recording writes one more frame, which shows its last picture again and isn't a keyframe, so the video lasts until then, even when the screen settled long before.
#[test]
fn ap_run_record_records_the_desktop_from_when_it_starts_until_ap_stop() {
    let scratch = scratch("record");
    build_with_client(&scratch, "recorded");
    // Headless, with no Wayland session, and the path in the current
    // directory.
    let path = scratch.root.join("desktop.webm");
    let mut command = scratch.command(&["run", "recorded", "--record=desktop.webm", "-p", "go"]);
    command.current_dir(&scratch.root);
    let (mut run, name, _) = scratch.start(command);
    // Nothing has opened the display, so no desktop started, and nothing
    // recorded.
    assert_eq!(scratch.sh(&name, COMPOSITORS).trim(), "0");
    assert!(!path.exists());

    // The window client opens the display, which starts the desktop, and
    // the recording.
    let before = Instant::now();
    let first = show_client(&scratch, &name, 300);
    let started = recording(&path);
    // The compositor ends, and the next client starts it again.
    let ended = "for process in /proc/[0-9]*; do \
                   grep -qs '/usr/lib/ap/composito[r]' $process/cmdline && kill ${process#/proc/}; \
                 done; true";
    scratch.sh(&name, ended);
    let deadline = Instant::now() + WAIT;
    while scratch.sh(&name, COMPOSITORS).trim() != "0" {
        assert!(Instant::now() < deadline, "the compositor didn't end");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(100));
    }
    let gap = started.elapsed();
    drop(first);
    let _second = show_client(&scratch, &name, 400);
    // The second client's window is higher than the first's.
    recorded_until(&path, |frame| brightness(frame, 300..400) > 64);
    #[expect(
        clippy::disallowed_methods,
        reason = "the screen stays settled this long"
    )]
    thread::sleep(Duration::from_secs(1));

    let until_stop = started.elapsed();
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    run.0.wait().unwrap();
    let ran = before.elapsed();
    let frames = recorded_frames(&path, true);
    // The video lasts until the run stopped, past the screen's last change.
    let lasts = u128::from(recording_lasts(&path));
    assert!(
        (until_stop.as_millis()..=ran.as_millis()).contains(&lasts),
        "{lasts} ms, {until_stop:?} to {ran:?}: {frames:?}"
    );
    assert_eq!(frames[0], (0, true), "{frames:?}");
    // The frames after the gap are timed from the first.
    let last = frames.last().unwrap().0;
    assert!(
        last >= gap.as_millis() as u64,
        "{last} ms, {gap:?}: {frames:?}"
    );
    // The last frame shows the second client's window, higher than the
    // first's, and black under it.
    let frame = last_recorded_frame(&path, true);
    assert!(brightness(&frame, 300..400) > 64, "{frames:?}");
    assert!(brightness(&frame, 500..800) < 8, "{frames:?}");
}

// spec(Run): If the desktop never starts during the run, no file is left at `<path>`.
// spec(Run): Once recording has started, ending the run, including with `ap stop` or a signal, leaves a valid WebM video at `<path>` up to the last completed frame.
#[test]
fn a_recording_is_whole_when_the_harness_exits_and_absent_without_a_desktop() {
    let scratch = scratch("record-exit");
    build_with_client_of(&scratch, "stepped", STEPPED);
    // The harness exits at once, before anything opens the display.
    let never = scratch.root.join("never.webm");
    let mut command = scratch.command(&["run", "stepped", "--record=never.webm", "-p", "go"]);
    let ran = command.current_dir(&scratch.root).output().unwrap();
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    assert!(!never.exists());

    // The harness exits once the desktop has drawn. The file that lets it
    // comes from the host, through the share, because the run can end before a
    // command in the guest that made the file could say so.
    let path = scratch.root.join("exited.webm");
    let mut command = scratch.command(&[
        "run",
        "stepped",
        "--record=exited.webm",
        "-p",
        "await /home/agent/client/drawn",
    ]);
    command.current_dir(&scratch.root);
    let (mut run, name, _) = scratch.start(command);
    let _client = show_client(&scratch, &name, 300);
    recorded_until(&path, |frame| brightness(frame, 0..300) > 64);
    fs::write(scratch.root.join("stepped/client/drawn"), "").unwrap();
    assert_eq!(run.0.wait().unwrap().code(), Some(0));
    let frames = recorded_frames(&path, true);
    assert_eq!(frames[0], (0, true), "{frames:?}");
    let frame = last_recorded_frame(&path, true);
    assert!(brightness(&frame, 0..300) > 64, "{frames:?}");
    assert!(brightness(&frame, 400..800) < 8, "{frames:?}");
}

// spec(Run): Once recording has started, ending the run, including with `ap stop` or a signal, leaves a valid WebM video at `<path>` up to the last completed frame.
#[test]
fn a_signal_that_ends_ap_run_leaves_the_frames_it_recorded() {
    let scratch = scratch("record-signal");
    build_with_client(&scratch, "signalled");
    let path = scratch.root.join("signalled.webm");
    let mut command = scratch.command(&["run", "signalled", "--record=signalled.webm", "-p", "go"]);
    command.current_dir(&scratch.root);
    let (mut run, name, _) = scratch.start(command);
    let _client = show_client(&scratch, &name, 300);
    recorded_until(&path, |frame| brightness(frame, 0..300) > 64);
    // `timeout` passes the signal on to `ap run`, which takes none of its
    // own in a headless run.
    let killed = Command::new("kill")
        .args(["-TERM", &run.0.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    run.0.wait().unwrap();
    let frames = recorded_frames(&path, false);
    assert_eq!(frames[0], (0, true), "{frames:?}");
    let frame = last_recorded_frame(&path, false);
    assert!(brightness(&frame, 0..300) > 64, "{frames:?}");
}

// spec(Run): `--record=<path>` works on headless and interactive runs, with or without `--gui`, and needs no Wayland session on your host.
#[test]
fn an_interactive_run_with_a_window_records_its_desktop() {
    let scratch = scratch("record-gui");
    scratch.build("watched", AGENTFILE);
    let display = Headless::serve(Socket::bind(&scratch.runtime.join("wayland-0")).unwrap());
    // Interactive, in a terminal of its own, with a window.
    let size = Size {
        rows: 24,
        columns: 80,
    };
    let (mut controller, terminal) = open_terminal(size).unwrap();
    let mut command = Command::new(guest_binary::ap());
    command
        .args(["run", "watched", "--gui", "--record=watched.webm"])
        .current_dir(&scratch.root)
        .env_clear()
        .env("HOME", &scratch.home)
        .env("XDG_RUNTIME_DIR", &scratch.runtime)
        .env("WAYLAND_DISPLAY", "wayland-0")
        .stdin(terminal.try_clone().unwrap())
        .stdout(terminal.try_clone().unwrap())
        .stderr(terminal);
    // SAFETY: `take_terminal` only makes system calls.
    unsafe { command.pre_exec(take_terminal) };
    let mut run = Started(command.spawn().unwrap());
    // The terminal ends with `ap run`'s last use of it.
    drop(command);
    // Read, so that `ap run` never waits to show what the harness shows.
    thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(1..) = controller.read(&mut buffer) {}
    });

    // Opening the window starts the desktop, and the recording.
    wait_for_windows(&display, 1);
    let path = scratch.root.join("watched.webm");
    recording(&path);
    let [name] = &runs_of(&scratch, "watched")[..] else {
        panic!("not one run of watched");
    };
    let stopped = scratch.ap(&["stop", name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    run.0.wait().unwrap();
    let frames = recorded_frames(&path, true);
    assert_eq!(frames[0], (0, true), "{frames:?}");
    display.stop().unwrap();
}

/// Waits until the recording at `path` holds its first frame, and returns
/// when it did.
fn recording(path: &Path) -> Instant {
    grown(path, 0);
    Instant::now()
}

/// Waits until the file at `path` holds more than `than` bytes.
fn grown(path: &Path, than: u64) {
    let deadline = Instant::now() + WAIT;
    while fs::metadata(path).map_or(0, |file| file.len()) <= than {
        assert!(Instant::now() < deadline, "{} didn't grow", path.display());
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

/// Waits until the last frame recorded at `path` so far passes `check`.
/// `ffmpeg` decodes the file as it grows, as it would a live stream.
fn recorded_until(path: &Path, check: impl Fn(&[u8]) -> bool) {
    let deadline = Instant::now() + WAIT;
    while !decoded(path).0.is_some_and(|frame| check(&frame)) {
        assert!(
            Instant::now() < deadline,
            "{} never showed it",
            path.display()
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(100));
    }
}

/// Each video frame of the WebM file at `path`, as `ffprobe` reads it: its
/// time in milliseconds, and whether it is a keyframe. A `whole` file is
/// read with nothing to say, and without the frame that closes it, in the
/// last millisecond before its end. One a signal cut short may be read with
/// what it says about its end.
fn recorded_frames(path: &Path, whole: bool) -> Vec<(u64, bool)> {
    let probed = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "packet=pts,flags", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("ffprobe, which reads the recording");
    let stderr = String::from_utf8_lossy(&probed.stderr);
    assert!(probed.status.success(), "{stderr}");
    assert!(!whole || stderr.is_empty(), "{stderr}");
    let stdout = String::from_utf8(probed.stdout).unwrap();
    let mut frames: Vec<(u64, bool)> = (stdout.lines())
        .map(|line| {
            let (pts, flags) = line.split_once(',').unwrap();
            (pts.parse().unwrap(), flags.starts_with('K'))
        })
        .collect();
    if whole {
        assert_eq!(frames.pop(), Some((recording_lasts(path) - 1, false)));
    }
    assert!(!frames.is_empty(), "{stderr}");
    frames
}

/// How long the whole WebM file at `path` lasts, in milliseconds, as
/// `ffprobe` reads its Duration.
fn recording_lasts(path: &Path) -> u64 {
    let probed = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration"])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("ffprobe, which reads the recording");
    let seconds: f64 = (String::from_utf8_lossy(&probed.stdout).trim())
        .parse()
        .unwrap();
    (seconds * 1000.0).round() as u64
}

/// The last frame of the WebM file at `path`, as `ffmpeg` decodes it, in
/// RGB, read as [`recorded_frames`] reads it.
fn last_recorded_frame(path: &Path, whole: bool) -> Vec<u8> {
    let (frame, said) = decoded(path);
    assert!(!whole || said.is_empty(), "{said}");
    frame.unwrap_or_else(|| panic!("no frame: {said}"))
}

/// The last frame that `ffmpeg` decodes of the WebM file at `path`, in RGB,
/// if it decodes one, and what it said.
fn decoded(path: &Path) -> (Option<Vec<u8>>, String) {
    let decoded = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args([
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            "1:1000",
            "-f",
            "rawvideo",
        ])
        .args(["-pix_fmt", "rgb24", "-"])
        .output()
        .expect("ffmpeg, which decodes the recording");
    let said = String::from_utf8_lossy(&decoded.stderr).into_owned();
    let frame = (WIDTH * HEIGHT * 3) as usize;
    let last = (decoded.status.success() && decoded.stdout.len() >= frame)
        .then(|| decoded.stdout[decoded.stdout.len() - frame..].to_vec());
    (last, said)
}

/// The mean of each channel of each pixel in `rows` of `frame`, a screen in
/// RGB.
fn brightness(frame: &[u8], rows: Range<usize>) -> u64 {
    let row = WIDTH as usize * 3;
    let part = &frame[rows.start * row..rows.end * row];
    part.iter().map(|&value| u64::from(value)).sum::<u64>() / part.len() as u64
}

// spec(SHARE): `SHARE` gives the agent a live view of a host file or directory while it runs.
// spec(SHARE): `ap run --share <directory>` adds a copy-on-write share for a single run.
#[test]
fn a_desktop_run_takes_shares_beside_its_os_layers() {
    let scratch = scratch("shares");
    // After the desktop tier's six layers, five shares put the last one's
    // device past line 15, the legacy PIC's last, so its interrupts reach
    // the guest through the IOAPIC.
    let mut agentfile = AGENTFILE.to_owned();
    for share in ["one", "two", "three", "four"] {
        let dir = scratch.root.join("shared").join(share);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("file"), format!("{share}\n")).unwrap();
        agentfile.push_str(&format!("SHARE ./{share} ro\n"));
    }
    scratch.build("shared", &agentfile);
    let yours = scratch.root.join("yours");
    let project = yours.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("file"), "five\n").unwrap();

    let mut command = scratch.command(&["run", "shared", "--share", "project", "-p", "go"]);
    command.current_dir(&yours);
    let (mut run, name, _) = scratch.start(command);
    assert_eq!(
        scratch.sh(
            &name,
            "cd ~ && cat one/file two/file three/file four/file project/file"
        ),
        "one\ntwo\nthree\nfour\nfive\n"
    );
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    run.0.wait().unwrap();
}

/// Starts a session bus with `dbus-launch`, asks the bus for the machine id
/// it read, through a client that connects to it, prints that and the
/// guest's `/etc/machine-id`, and stops the bus.
const SESSION_BUS: &str = "bus=$(dbus-launch --sh-syntax) && eval \"$bus\" && \
    id=$(dbus-send --session --print-reply=literal --dest=org.freedesktop.DBus \
    /org/freedesktop/DBus org.freedesktop.DBus.Peer.GetMachineId); \
    status=$?; kill \"$DBUS_SESSION_BUS_PID\"; echo \"$id\"; cat /etc/machine-id; exit $status";

// spec(OS): In the `desktop` tier, each run has a machine id of its own in `/etc/machine-id`, so a program in it can start a D-Bus session bus.
#[test]
fn each_desktop_run_has_its_own_machine_id_and_can_start_a_session_bus() {
    let scratch = scratch("machine-id");
    scratch.build("bus", AGENTFILE);
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (mut run, name, _) = scratch.start(scratch.command(&["run", "bus", "-p", "go"]));
        let printed = scratch.sh(&name, SESSION_BUS);
        let lines: Vec<&str> = printed.lines().map(str::trim).collect();
        // The bus read the guest's id, which is 32 lowercase hex digits.
        assert_eq!(lines.len(), 2, "{printed}");
        assert_eq!(lines[0], lines[1], "{printed}");
        let id = lines[1].to_owned();
        assert_eq!(id.len(), 32, "{id}");
        assert!(
            id.bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
            "{id}"
        );
        ids.push(id);
        let stopped = scratch.ap(&["stop", &name]);
        assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
        run.0.wait().unwrap();
    }
    assert_ne!(ids[0], ids[1]);
}
