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
//! - `x11 window <id>`, once the probe has killed every compositor and seen
//!   it end, and seen the init bind X11's socket again, and `/x11-client`,
//!   before any other program connects, names its window, which it does
//!   once X has answered it.
//! - `second shown <width> <height>`, once the probe has killed every
//!   compositor again, and a second `/window-client`, asking for 640 by
//!   200, shows its window.
//! - `second button ...`, twice, as that client says, once the probe has
//!   clicked at [`AT`], where the pointer was before the compositors ended.
//!
//! Then `screenshot <length>`, and the PNG that the host took of the screen
//! while the first window showed, of that length. The second client keeps
//! its window until the machine powers off.
//!
//! With `alone` as its first argument, it starts `/x11-client`, and prints
//! `x11 <status>` once the client has ended. Then it starts
//! `/window-client`, and prints `client <status>` once that has ended.
//!
//! With `window`, it opens the input devices, and waits for the compositor,
//! which nothing in the guest starts, so a window on the host must. It
//! prints `compositor started`, and then the line that says
//! `/window-client` shows its window. It prints each line the devices give
//! as `input <line>`, as `t1::devices` reads them, until a key and the left
//! button are released, and then `read`. It prints the lines that follow
//! until the left button is released again, and ends.
//!
//! With `layout`, it starts `/window-client`, which starts the compositor,
//! and prints each line the client prints, until the client is done. With
//! `window-layout`, it waits for the compositor first, as `window` does,
//! which a window on the host starts once it has sent your keymap.
//!
//! With `computer-layout`, it waits for the compositor, as `window-layout`
//! does, and starts `/window-client`. Once the client shows its window, it
//! types `yz`, presses `ctrl+z`, types `@`, and presses `odiaeresis`,
//! `asciicircum`, and `Escape`, with the pixel-level tools, and prints
//! `refused <reason>` for each tool the host refuses. It prints each line the
//! client prints, until the client says `Escape`'s key is released, and then
//! clicks the window at [`AT`], and prints the client's lines until it is
//! done.
//!
//! With `noisy`, it connects to the desktop's Wayland socket, which starts
//! the compositor, and prints `compositor <line>` with the first line the
//! compositor says on that connection.
//!
//! With `no-thread-as-x11-ends`, it starts `/x11-client`, keeps the
//! compositor from starting a thread, kills XWayland, and waits until the
//! client has ended. With `no-thread-as-x11-starts`, it starts
//! `/window-client`, whose connection starts the compositor, keeps the
//! compositor from starting a thread before it lets XWayland start, and
//! prints `x11 <status>` once `/x11-client` has ended. Both then start a
//! `/window-client`, still with no thread for the compositor, and print
//! `client <what it says as it shows its window>`, and then `same
//! compositor`, or `another compositor`, as the one that serves it is the
//! one that had no thread, or not.
//!
//! Run as `Xwayland`, it waits until something opens [`GATE`] to write,
//! and then runs [`XWAYLAND`].
//!
//! Run as the compositor, by the path that the kernel command line names, it
//! writes [`NOISE`] bytes to the standard error the init gave it. Then it
//! says `wrote <count>` on the connection that started it, which is its
//! standard output, and ends.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, unused_imports, reason = "only the Linux guest runs this")
)]

use guest::agent::{self, x11_socket_path};
use guest::mcp;
use guest::protocol::{Button, Computer, Point};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Duration;
use t1::devices::Devices;

/// Where a command beside the harness writes its variables, and the
/// harness reads them.
const FIFO: &str = "/tmp/variables";

/// What the probe opens to let XWayland start, when it runs in its place.
const GATE: &str = "/tmp/xwayland";

/// Where XWayland is when the probe runs in its place.
const XWAYLAND: &str = "/usr/bin/Xwayland-behind-the-gate";

/// Where the probe moves the pointer, and clicks. Neither coordinate is 0,
/// where a new pointer is.
const AT: Point = Point { x: 100, y: 50 };

/// What the probe writes to its standard error as the compositor: many
/// times the page that the console's terminal holds.
const NOISE: usize = 64 << 10;

/// The desktop's variables, as `name=value` words.
fn variables() -> String {
    let value = |name| std::env::var(name).unwrap_or_default();
    let names = ["WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DISPLAY"];
    names
        .map(|name| format!("{name}={}", value(name)))
        .join(" ")
}

fn say(line: &str) {
    // The host reads whole lines, so each goes out in one write.
    io::stdout()
        .write_all(format!("{line}\n").as_bytes())
        .unwrap();
}

fn state() -> String {
    let count = t1::compositors().len();
    format!("compositors={count} {}", t1::memory().unwrap())
}

/// Starts the client `program` with `args`, and returns it, its stdout, and
/// the first line it says, which says it shows its window.
fn show(program: &str, args: &[&str]) -> (Child, BufReader<ChildStdout>, String) {
    let mut client = Command::new(program)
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

/// Waits until X11's socket is another than the one with the inode `was`,
/// and the probe's, as it is once the init has bound it again after a
/// compositor ended, and given it to `agent`. The guest's root is in
/// memory, where a new file never takes the inode of one removed before it,
/// so another inode is another socket.
#[cfg(target_os = "linux")]
fn wait_for_x11_socket(was: u64) {
    // SAFETY: `getuid` takes no pointer, and can't fail.
    let agent = unsafe { libc::getuid() };
    let bound = || {
        fs::metadata(x11_socket_path())
            .is_ok_and(|socket| socket.ino() != was && socket.uid() == agent)
    };
    wait_until(bound);
}

/// Waits until a compositor runs, which nothing in the guest starts.
fn wait_for_compositor() {
    wait_until(|| !t1::compositors().is_empty());
}

/// Waits until `holds` does.
fn wait_until(holds: impl Fn() -> bool) {
    while !holds() {
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Starts `/window-client`, and says each line it says, until it is done.
fn layout() {
    let (_client, said, shown) = show("/window-client", &[]);
    say(&shown);
    for line in said.lines() {
        say(&line.unwrap());
    }
}

/// Types and presses keys on `/window-client`'s window, and clicks it, with
/// the pixel-level tools, as the module says for `computer-layout`.
fn computer_layout() {
    wait_for_compositor();
    let (_client, said, shown) = show("/window-client", &[]);
    say(&shown);
    let requests = [
        Computer::Type("yz".to_owned()),
        Computer::Key("ctrl+z".to_owned()),
        Computer::Type("@".to_owned()),
        Computer::Key("odiaeresis".to_owned()),
        Computer::Key("asciicircum".to_owned()),
        Computer::Key("Escape".to_owned()),
    ];
    for request in requests {
        if let Err(reason) = mcp::ask_host(&request) {
            say(&format!("refused {reason}"));
        }
    }
    // The keyboard's events reach the client in order, so once `Escape`'s
    // key, with code 1, is released, every key before it has reached the
    // client, and the click, on another device, comes after them.
    let mut said = said.lines().map(Result::unwrap);
    for line in said.by_ref() {
        say(&line);
        if line.starts_with("key 1 0 ") {
            break;
        }
    }
    let click = Computer::Click {
        at: AT,
        button: Button::Left,
        count: 1,
    };
    if let Err(reason) = mcp::ask_host(&click) {
        say(&format!("refused {reason}"));
    }
    for line in said {
        say(&line);
    }
}

#[cfg(target_os = "linux")]
fn window() {
    let devices = Devices::open().unwrap();
    wait_for_compositor();
    say("compositor started");
    let (_client, _said, shown) = show("/window-client", &[]);
    say(&shown);
    let released = ["Agent+ keyboard 1 30 0", "Agent+ pointer 1 272 0"];
    read_until(&devices, &released);
    say("read");
    read_until(&devices, &released[1..]);
}

/// Stands in for the compositor, as the module says.
fn noisy_compositor() {
    io::stderr().write_all(&[b'.'; NOISE]).unwrap();
    // The connection the init accepted, which started the compositor.
    say(&format!("wrote {NOISE}"));
}

/// Opens the display, and says what the compositor says first.
fn noisy() {
    let directory = std::env::var_os("XDG_RUNTIME_DIR").unwrap();
    let display = std::env::var_os("WAYLAND_DISPLAY").unwrap();
    let connection = UnixStream::connect(Path::new(&directory).join(display)).unwrap();
    let mut said = String::new();
    BufReader::new(connection).read_line(&mut said).unwrap();
    say(&format!("compositor {}", said.trim_end()));
}

/// Keeps the one compositor that runs from starting a thread from now on,
/// and returns its process ID.
#[cfg(target_os = "linux")]
fn leave_no_thread() -> i32 {
    let compositors = t1::compositors();
    let [compositor] = compositors[..] else {
        panic!("not one compositor: {compositors:?}");
    };
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the kernel reads one `rlimit` from `none`, which outlives the
    // call, and writes nothing.
    let limited = unsafe {
        libc::prlimit(
            compositor,
            libc::RLIMIT_NPROC,
            &raw const none,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(limited, 0, "{}", io::Error::last_os_error());
    compositor
}

/// Shows a window, and says whether the compositor `was` serves it. It is of
/// another size than the first, which has the file of its size.
#[cfg(target_os = "linux")]
fn still_serves(was: i32) {
    let (_client, _said, shown) = show("/window-client", &["640", "200"]);
    say(&format!("client {shown}"));
    let same = t1::compositors() == [was];
    say(&format!(
        "{} compositor",
        if same { "same" } else { "another" }
    ));
}

#[cfg(target_os = "linux")]
fn no_thread_as_x11_ends() {
    // It names its menu once the window manager has mapped its window, so
    // the window manager's thread runs by then.
    let (mut x11, mut said, _named) = show("/x11-client", &["0", "0", "10", "10"]);
    let mut menu = String::new();
    said.read_line(&mut menu).unwrap();
    assert!(menu.starts_with("menu "), "{menu:?}");
    let compositor = leave_no_thread();
    let threads = || fs::read_dir(format!("/proc/{compositor}/task")).map_or(0, Iterator::count);
    let before = threads();
    let runs_xwayland =
        |line: &[u8]| line.split(|byte| *byte == 0).next() == Some(agent::XWAYLAND.as_bytes());
    let xwaylands = t1::processes(runs_xwayland);
    let [xwayland] = xwaylands[..] else {
        panic!("not one XWayland: {xwaylands:?}");
    };
    kill(xwayland);
    let _ = x11.wait();
    // The window manager's thread tells the compositor that XWayland has
    // ended, and ends, before the next window opens.
    wait_until(|| threads() < before);
    still_serves(compositor);
}

#[cfg(target_os = "linux")]
fn no_thread_as_x11_starts() {
    t1::make_fifo(GATE);
    let (_first, _said, _shown) = show("/window-client", &[]);
    let compositor = leave_no_thread();
    // Opening blocks until the other end is open too.
    drop(fs::File::options().write(true).open(GATE).unwrap());
    let status = Command::new("/x11-client").status().unwrap();
    say(&format!("x11 {}", status.code().unwrap_or(-1)));
    still_serves(compositor);
}

/// Stands in for XWayland, as the module says.
#[cfg(target_os = "linux")]
fn gated_xwayland() {
    use std::os::unix::process::CommandExt;
    fs::read(GATE).unwrap();
    let args = std::env::args_os().skip(1);
    let error = Command::new(XWAYLAND)
        .arg0(agent::XWAYLAND)
        .args(args)
        .exec();
    panic!("can't run {XWAYLAND}: {error}");
}

/// This runs only in the Linux guest.
#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    if std::env::args_os().next().map(PathBuf::from) == guest::linux::compositor().unwrap() {
        return noisy_compositor();
    }
    if std::env::args().next().as_deref() == Some(agent::XWAYLAND) {
        return gated_xwayland();
    }
    if std::env::args().nth(1).as_deref() == Some("no-thread-as-x11-ends") {
        return no_thread_as_x11_ends();
    }
    if std::env::args().nth(1).as_deref() == Some("no-thread-as-x11-starts") {
        return no_thread_as_x11_starts();
    }
    if std::env::args().nth(1).as_deref() == Some("noisy") {
        return noisy();
    }
    if std::env::args().nth(1).as_deref() == Some("alone") {
        // First, so that its connection is the one that starts the
        // compositor.
        let status = Command::new("/x11-client").status().unwrap();
        say(&format!("x11 {}", status.code().unwrap_or(-1)));
        let status = Command::new("/window-client").status().unwrap();
        say(&format!("client {}", status.code().unwrap_or(-1)));
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("window") {
        return window();
    }
    if std::env::args().nth(1).as_deref() == Some("layout") {
        return layout();
    }
    if std::env::args().nth(1).as_deref() == Some("window-layout") {
        wait_for_compositor();
        return layout();
    }
    if std::env::args().nth(1).as_deref() == Some("computer-layout") {
        return computer_layout();
    }
    t1::make_fifo(FIFO);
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

    say(&format!("before {}", state()));

    let (mut first, _first_said, shown) = show("/window-client", &[]);
    say(&format!("first {shown}"));
    let Ok(mcp::Carried::Png(png)) = mcp::ask_host(&Computer::Screenshot) else {
        panic!("the screenshot has no PNG");
    };
    say(&format!("after {}", state()));
    let moved = match mcp::ask_host(&Computer::PointerMove(AT)) {
        Ok(mcp::Carried::Settled) => "settled",
        Ok(mcp::Carried::Unsettled) => "unsettled",
        other => panic!("the pointer moved to {other:?}"),
    };
    say(&format!("moved {moved}"));

    // XWayland's, which Smithay bound in place of the init's.
    let xwaylands = fs::metadata(x11_socket_path()).unwrap().ino();
    for pid in t1::compositors() {
        kill(pid);
    }
    // Its window went with the compositor.
    let _ = first.wait();
    wait_for_x11_socket(xwaylands);
    let (mut x11, _x11_said, named) = show("/x11-client", &[]);
    say(&format!("x11 {named}"));
    for pid in t1::compositors() {
        kill(pid);
    }
    // XWayland went with the compositor, and the window with XWayland.
    let _ = x11.wait();
    let (_second, second_said, shown) = show("/window-client", &["640", "200"]);
    say(&format!("second {shown}"));
    let click = Computer::Click {
        at: AT,
        button: Button::Left,
        count: 1,
    };
    if let Err(reason) = mcp::ask_host(&click) {
        panic!("the click was refused: {reason}");
    }
    for line in second_said.lines().take(2) {
        say(&format!("second {}", line.unwrap()));
    }

    say(&format!("screenshot {}", png.len()));
    io::stdout().write_all(&png).unwrap();
    io::stdout().flush().unwrap();
}
