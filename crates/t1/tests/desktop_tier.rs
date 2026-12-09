//! The `desktop` tier in real runs: a static `ap` builds an agent with no
//! `OS` line, whose harness is the fake one, on the OS layers that
//! `guest/os/pin.toml` pins, and runs it. `t1::os` fetches the layers from
//! their releases once, and each test's store starts with them.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead, BufReader, Lines, Read};
use std::os::unix::net::UnixListener;
use std::process::{ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ap::fetch;
use compositor::input::{ABS_X, ABS_Y, EV_ABS, EV_KEY, EV_SYN, Event, SYN_REPORT};
use compositor::{Headless, Socket};
use guest::protocol::Window;
use t1::scratch::Scratch;
use t1::started::Started;
use t1::{first_difference, guest_binary, os, screen_with_window, sha256};

/// How long one command may take before `timeout` stops it, and any VM it
/// holds with it. A guard against a hang, far past the seconds a run takes
/// to start.
const TIMEOUT: Duration = Duration::from_secs(180);
/// A guard against a hang, as [`TIMEOUT`] is, for what the test waits for.
const WAIT: Duration = Duration::from_secs(120);
/// The agent, with no `OS` line, so its tier is `desktop`.
const AGENTFILE: &str = "AGENT claude:0.0.0\nNETWORK -\nENV FAKE_HARNESS_SLEEP 300\n";
const COMPOSITOR: &str = "/usr/lib/ap/compositor";
/// Where a run of an agent that [`build_with_client`] built finds the
/// window client.
const WINDOW_CLIENT: &str = "/home/agent/client/window-client";
const BTN_LEFT: u16 = 0x110;
const KEY_A: u16 = 30;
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
    let pinned: Vec<String> = (names.iter())
        .map(|name| {
            let version = fetch::os_version(name);
            format!("OS {name} {version} {}\n", fetch::os(name).sha256)
        })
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

/// Prints how many bytes of the guest's memory are online, from its memory
/// blocks, as `t1::memory` reads them.
const ONLINE: &str = "blocks=$(grep -lx 1 /sys/devices/system/memory/memory*/online | wc -l); \
                      echo $((blocks * 0x$(cat /sys/devices/system/memory/block_size_bytes)))";
/// What SPEC.md's Run section gives every run's VM at boot.
const BOOT_MEMORY: &str = "536870912";

// spec(OS): Until then it costs disk space, not memory.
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

// spec(Host requirements): On Linux, `ap run --gui` and `ap attach --gui` need a Wayland session (see [Run](#run)).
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

/// Builds the agent `name` of [`AGENTFILE`], with a share that holds the
/// window client, which its runs find at [`WINDOW_CLIENT`].
fn build_with_client(scratch: &Scratch, name: &str) {
    let share = scratch.root.join(name).join("client");
    fs::create_dir_all(&share).unwrap();
    let client = guest_binary::build("window-client");
    fs::copy(client, share.join("window-client")).unwrap();
    scratch.build(name, &format!("{AGENTFILE}SHARE ./client ro\n"));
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

/// Clicks in the client's window on `display`, and types `a`, and checks
/// that the client `said` it got both.
fn click_and_type(display: &Headless, said: &mut Lines<BufReader<ChildStdout>>) {
    let event = |kind, code, value| Event {
        kind,
        code,
        value,
        time: 0,
    };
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
