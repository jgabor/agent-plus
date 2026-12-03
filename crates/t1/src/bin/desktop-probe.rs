//! The harness for `t1`'s check of the desktop's start, run in the guest by
//! `ap`'s init, as `agent`. It prints, a line each:
//!
//! - `harness <variables>`, with `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, and
//!   `DISPLAY` as `name=value` words.
//! - `exec <variables>`, as a command beside the harness has them, once
//!   `desktop-probe variables` runs there, which writes them to [`FIFO`].
//! - `before compositors=<count> online=<bytes> total=<bytes>`, before any
//!   program connects to the desktop, with how many processes run the
//!   compositor that the kernel command line names, and the memory as
//!   `t1::memory` gives it.
//! - `first shown <width> <height>`, once `/window-client` shows its window.
//! - `after ...`, as `before` says.
//! - `moved settled`, or `moved unsettled`, as the result of the pointer
//!   moved onto the first window, which draws nothing new for it, says.
//! - `second shown <width> <height>`, once the probe has killed every
//!   compositor and seen it end, and a second `/window-client`, asking for
//!   640 by 200, shows its window.
//!
//! Then `screenshot <length>`, and the PNG that the host took of the screen
//! while the first window showed, of that length. The second client keeps
//! its window until the machine powers off.
//!
//! With `alone` as its first argument, it only starts `/window-client`, and
//! prints `client <status>` once the client has ended.
//!
//! With `x11`, it starts `/x11-client`, and prints `early <status>` once
//! the client has ended. Then it asks the windows tool for the windows,
//! which starts the compositor, and XWayland with it, and prints `before
//! <count>` with how many it lists. Then it starts `/x11-client` through the launch tool,
//! and prints `opened <id>` with the ID of the window that the tool says
//! the client opened. Last, it prints `window <id> <title> <app ID> <x>
//! <y> <width> <height>` for each window that the windows tool lists.
//!
//! With `window`, it opens the input devices, and waits for the compositor,
//! which nothing in the guest starts, so a window on the host must. It
//! prints `compositor started`, and then the line that says
//! `/window-client` shows its window. It prints each line the devices give
//! as `input <line>`, as `t1::devices` reads them, until a key and the left
//! button are released, and then `read`. It prints the lines that follow
//! until the left button is released again, and ends.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, unused_imports, reason = "only the Linux guest runs this")
)]

use guest::linux;
use guest::mcp;
use guest::protocol::{Computer, Point, ToCompositor};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Duration;
use t1::devices::Devices;

/// Where a command beside the harness writes its variables, and the
/// harness reads them.
const FIFO: &str = "/tmp/variables";

/// The desktop's variables, as `name=value` words.
fn variables() -> String {
    let value = |name| std::env::var(name).unwrap_or_default();
    let names = ["WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DISPLAY"];
    names
        .map(|name| format!("{name}={}", value(name)))
        .join(" ")
}

/// Makes [`FIFO`], unless the other side made it first.
fn make_fifo() {
    let path = std::ffi::CString::new(FIFO).unwrap();
    // SAFETY: the path is a C string that outlives the call.
    if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } != 0 {
        let error = io::Error::last_os_error();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    }
}

fn say(line: &str) {
    // The host reads whole lines, so each goes out in one write.
    io::stdout()
        .write_all(format!("{line}\n").as_bytes())
        .unwrap();
}

/// The processes that run `compositor`, by their command lines.
fn compositors(compositor: &str) -> Vec<i32> {
    t1::processes(|line| line.split(|byte| *byte == 0).next() == Some(compositor.as_bytes()))
}

fn state(compositor: &str) -> String {
    let count = compositors(compositor).len();
    format!("compositors={count} {}", t1::memory().unwrap())
}

/// Starts `/window-client` with `args`, and returns it, its stdout, and the
/// line that says it shows its window.
fn show(args: &[&str]) -> (Child, BufReader<ChildStdout>, String) {
    let mut client = Command::new("/window-client")
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(client.stdout.take().unwrap());
    let mut line = String::new();
    said.read_line(&mut line).unwrap();
    (client, said, line.trim_end().to_owned())
}

/// Kills the process `pid`, and waits until it has ended.
#[cfg(target_os = "linux")]
fn kill(pid: i32) {
    // SAFETY: these calls take no pointer.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    assert!(pidfd >= 0, "{}", io::Error::last_os_error());
    let pidfd = pidfd as libc::c_int;
    let signal = std::ptr::null::<libc::siginfo_t>();
    // SAFETY: a null `siginfo_t` asks for what `kill` would send.
    let sent =
        unsafe { libc::syscall(libc::SYS_pidfd_send_signal, pidfd, libc::SIGKILL, signal, 0) };
    assert_eq!(sent, 0, "{}", io::Error::last_os_error());
    // A pidfd reads as ready once its process has ended.
    let mut ended = libc::pollfd {
        fd: pidfd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the pointer and count describe `ended`, which outlives the call.
    while unsafe { libc::poll(&raw mut ended, 1, -1) } != 1 {
        let error = io::Error::last_os_error();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}");
    }
}

/// Says each line the input devices give, as `input <line>`, until it has
/// said each line of `last`.
fn read_until(devices: &Devices, last: &[&str]) {
    let mut waiting = last.to_vec();
    while !waiting.is_empty() {
        for line in devices.read(1).unwrap().lines() {
            waiting.retain(|last| *last != line);
            say(&format!("input {line}"));
        }
    }
}

#[cfg(target_os = "linux")]
fn window() {
    let devices = Devices::open().unwrap();
    let compositor = linux::compositor().unwrap().expect("a desktop");
    let compositor = compositor.to_str().unwrap();
    while compositors(compositor).is_empty() {
        std::thread::sleep(Duration::from_millis(10));
    }
    say("compositor started");
    let (_client, _said, shown) = show(&[]);
    say(&shown);
    let released = ["Agent+ keyboard 1 30 0", "Agent+ pointer 1 272 0"];
    read_until(&devices, &released);
    say("read");
    read_until(&devices, &released[1..]);
}

/// Starts `command` in a process group of its own, as the launch tool
/// does, and returns the group's ID.
#[cfg(target_os = "linux")]
fn launch(command: &[String]) -> io::Result<u32> {
    use std::os::unix::process::CommandExt;
    let child = Command::new(&command[0]).process_group(0).spawn()?;
    Ok(child.id())
}

#[cfg(target_os = "linux")]
fn x11() {
    let windows = || match mcp::carry_out(&mcp::Tool::Compositor(ToCompositor::Windows), &launch) {
        Ok(mcp::Carried::Windows(windows)) => windows,
        other => panic!("the windows tool came to {other:?}"),
    };
    let early = Command::new("/x11-client").status().unwrap();
    say(&format!("early {}", early.code().unwrap_or(-1)));
    say(&format!("before {}", windows().len()));
    let client = mcp::Tool::Launch(vec!["/x11-client".to_owned()]);
    match mcp::carry_out(&client, &launch) {
        Ok(mcp::Carried::Opened { window, .. }) => say(&format!("opened {window}")),
        other => panic!("the launch tool came to {other:?}"),
    }
    for window in windows() {
        let guest::protocol::Window {
            id,
            title,
            app_id,
            x,
            y,
            width,
            height,
            ..
        } = window;
        say(&format!(
            "window {id} {title} {app_id} {x} {y} {width} {height}"
        ));
    }
}

/// This runs only in the Linux guest.
#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    if std::env::args().nth(1).as_deref() == Some("alone") {
        let status = Command::new("/window-client").status().unwrap();
        say(&format!("client {}", status.code().unwrap_or(-1)));
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("window") {
        return window();
    }
    if std::env::args().nth(1).as_deref() == Some("x11") {
        return x11();
    }
    make_fifo();
    if std::env::args().nth(1).as_deref() == Some("variables") {
        // Opening blocks until the harness opens the other end.
        fs::write(FIFO, format!("{}\n", variables())).unwrap();
        return;
    }
    say(&format!("harness {}", variables()));
    let mut beside = String::new();
    BufReader::new(fs::File::open(FIFO).unwrap())
        .read_line(&mut beside)
        .unwrap();
    say(&format!("exec {}", beside.trim_end()));

    let compositor = linux::compositor().unwrap().expect("a desktop");
    let compositor = compositor.to_str().unwrap();
    say(&format!("before {}", state(compositor)));

    let (mut first, _first_said, shown) = show(&[]);
    say(&format!("first {shown}"));
    // Neither tool launches a program.
    let carry_out = |tool| mcp::carry_out(&mcp::Tool::Host(tool), &|_| unreachable!());
    let Ok(mcp::Carried::Png(png)) = carry_out(Computer::Screenshot) else {
        panic!("the screenshot has no PNG");
    };
    say(&format!("after {}", state(compositor)));
    let moved = match carry_out(Computer::PointerMove(Point { x: 10, y: 10 })) {
        Ok(mcp::Carried::Settled) => "settled",
        Ok(mcp::Carried::Unsettled) => "unsettled",
        other => panic!("the pointer moved to {other:?}"),
    };
    say(&format!("moved {moved}"));

    for pid in compositors(compositor) {
        kill(pid);
    }
    // Its window went with the compositor.
    let _ = first.wait();
    let (_second, _second_said, shown) = show(&["640", "200"]);
    say(&format!("second {shown}"));

    say(&format!("screenshot {}", png.len()));
    io::stdout().write_all(&png).unwrap();
    io::stdout().flush().unwrap();
}
