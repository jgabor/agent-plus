//! The `desktop` tier in real runs: a static `ap` builds an agent with no
//! `OS` line, whose harness is the fake one, on the OS layers that
//! `guest/os/pin.toml` pins, and runs it. `t1::os` fetches the layers from
//! their releases once, and each test's store starts with them.

#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ap::fetch;
use ap::store::Store;
use compositor::{Headless, Socket};
use t1::started::Started;
use t1::{guest_binary, kernel, os};

/// How long one command may take, in seconds, before `timeout` stops it,
/// and any VM it holds with it. A guard against a hang, far past the
/// seconds a run takes to start.
const TIMEOUT: &str = "180";
/// A guard against a hang, as [`TIMEOUT`] is, for what the test waits for.
const WAIT: Duration = Duration::from_secs(120);
/// The agent, with no `OS` line, so its tier is `desktop`.
const AGENTFILE: &str = "AGENT claude:0.0.0\nNETWORK -\nENV FAKE_HARNESS_SLEEP 300\n";
const COMPOSITOR: &str = "/usr/lib/ap/compositor";
/// The directories of the toolchains Debian doesn't ship, before the rest
/// of `PATH`.
const TOOLCHAINS: &str = "/home/agent/.cargo/bin:/home/agent/.local/bin:\
                          /home/agent/.local/share/vite-plus/bin:/usr/local/go/bin";

/// A home of its own, with the kernel and the desktop tier's OS layers in
/// its store and the fake harness in its download cache, so that `ap` reads
/// none of the owner's files and fetches nothing.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
    /// `XDG_RUNTIME_DIR`, where `ap` keeps the sockets of active runs, and
    /// the host's compositor its own. It is a short link, because a
    /// socket's address holds about 104 bytes, fewer than a deep checkout's
    /// target directory needs.
    runtime: PathBuf,
}

impl Scratch {
    fn new(test: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("ap-desktop-tier-{test}-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let store = Store::new(home.join(".local/share/ap"));
        store
            .put(
                fetch::kernel().sha256,
                File::open(kernel::vmlinux()).unwrap(),
            )
            .unwrap();
        os::put_desktop(&home.join(".local/share/ap"));
        let cache = home.join(".cache/ap");
        fs::create_dir_all(&cache).unwrap();
        let fake = guest_binary::fake_harness();
        fs::copy(&fake, cache.join(sha256(&fake))).unwrap();
        fs::create_dir_all(root.join("runtime")).unwrap();
        let runtime = PathBuf::from(format!("/tmp/t1-desktop-tier-{test}-{}", process::id()));
        let _ = fs::remove_file(&runtime);
        symlink(root.join("runtime"), &runtime).unwrap();
        Scratch {
            root,
            home,
            runtime,
        }
    }

    /// Builds the agent `name` from `agentfile`, with its grants approved
    /// and `lock` as its lockfile after the fake harness's line, and returns
    /// what the build printed.
    fn build(&self, name: &str, agentfile: &str, lock: &str) -> String {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        let harness = sha256(&guest_binary::fake_harness());
        fs::write(
            dir.join("Agentfile.lock"),
            format!("HARNESS claude 0.0.0 {harness}\n{lock}"),
        )
        .unwrap();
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
        String::from_utf8(built.stdout).unwrap()
    }

    /// The lockfile of the agent `name`.
    fn lock(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name).join("Agentfile.lock")).unwrap()
    }

    /// `ap` with these arguments and only `HOME` and `XDG_RUNTIME_DIR` in its
    /// environment, under a timeout.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("timeout");
        command
            .args(["-k", "10", TIMEOUT])
            .arg(guest_binary::ap())
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .stdin(Stdio::null());
        command
    }

    fn ap(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Starts `command`, a headless `ap run`, and returns it, the run's
    /// name, and the harness's report, once the harness has reported.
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

    /// Runs `script` with `sh` in the run `name`, as `agent`, and returns
    /// what it printed, once it has exited 0.
    fn sh(&self, name: &str, script: &str) -> String {
        let output = self.ap(&["exec", name, "sh", "-c", script]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.runtime);
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn sha256(path: &Path) -> String {
    let output = Command::new("sha256sum").arg(path).output().unwrap();
    assert!(output.status.success(), "sha256sum failed on {path:?}");
    String::from_utf8(output.stdout).unwrap()[..64].to_owned()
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
    let scratch = Scratch::new("default");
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
    let built = scratch.build("desktop", AGENTFILE, &older);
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
    let scratch = Scratch::new("lazy");
    let agentfile = "AGENT claude:0.0.0\nOS desktop\nNETWORK -\nENV FAKE_HARNESS_SLEEP 300\n";
    scratch.build("lazy", agentfile, "");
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
    let scratch = Scratch::new("gui");
    scratch.build("watched", AGENTFILE, "");
    // Our compositor, headless on the host, is the session's display.
    let socket = scratch.runtime.join("wayland-0");
    let display = Headless::serve(Socket::bind(&socket).unwrap());
    let mut command = scratch.command(&["run", "watched", "--gui", "-p", "go"]);
    command.env("WAYLAND_DISPLAY", "wayland-0");
    let (mut run, name, _) = scratch.start(command);

    let deadline = Instant::now() + WAIT;
    let windows = loop {
        let windows = display.windows();
        if !windows.is_empty() {
            break windows;
        }
        assert!(Instant::now() < deadline, "no window opened");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(windows.len(), 1, "{windows:?}");
    assert_eq!(windows[0].title, format!("watched {name}"));
    // Opening the window started the desktop, though nothing in the guest
    // opened the display.
    let deadline = Instant::now() + WAIT;
    while scratch.sh(&name, COMPOSITORS).trim() != "1" {
        assert!(
            Instant::now() < deadline,
            "the window didn't start the desktop"
        );
        thread::sleep(Duration::from_millis(100));
    }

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
    let scratch = Scratch::new("no-window");
    scratch.build("unwatched", AGENTFILE, "");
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

// spec(SHARE): `SHARE` gives the agent a live view of a host file or directory while it runs.
// spec(SHARE): `ap run --share <directory>` adds a copy-on-write share for a single run.
#[test]
fn a_desktop_run_takes_shares_beside_its_os_layers() {
    let scratch = Scratch::new("shares");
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
    scratch.build("shared", &agentfile, "");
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
    let scratch = Scratch::new("machine-id");
    scratch.build("bus", AGENTFILE, "");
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
