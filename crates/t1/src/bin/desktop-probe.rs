//! The harness for `t1`'s check of the desktop's start, run in the guest by
//! `ap`'s init, as `agent`. It prints, a line each:
//!
//! - `before compositors=<count> online=<bytes> total=<bytes>`, before any
//!   program connects to the desktop, with how many processes run the
//!   compositor that the kernel command line names, and the memory as
//!   `t1::memory` gives it.
//! - `first shown <width> <height>`, once `/window-client` shows its window.
//! - `after ...`, as `before` says.
//! - `second shown <width> <height>`, once the probe has killed every
//!   compositor and seen it end, and a second `/window-client`, asking for
//!   640 by 200, shows its window.
//!
//! Then `screenshot <length>`, and the PNG that the host took of the screen
//! while the first window showed, of that length. The second client keeps
//! its window until the machine powers off.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, unused_imports, reason = "only the Linux guest runs this")
)]

use guest::linux::connect_to_host;
use guest::protocol::{COMPUTER_PORT, Computer, ToGuest, ToHost};
use guest::root;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdout, Command, Stdio};

fn say(line: &str) {
    // The host reads whole lines, so each goes out in one write.
    io::stdout()
        .write_all(format!("{line}\n").as_bytes())
        .unwrap();
}

/// The processes that run `compositor`, by their command lines.
fn compositors(compositor: &str) -> Vec<i32> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap() {
        let entry = entry.unwrap();
        let Some(pid) = entry.file_name().to_str().and_then(|pid| pid.parse().ok()) else {
            continue;
        };
        // A process that ended meanwhile has no command line.
        let Ok(line) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if line.split(|byte| *byte == 0).next() == Some(compositor.as_bytes()) {
            found.push(pid);
        }
    }
    found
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

/// The PNG of the screen, which the host takes.
fn screenshot() -> Vec<u8> {
    let mut host = connect_to_host(COMPUTER_PORT).unwrap();
    ToHost::Computer(Computer::Screenshot)
        .write(&mut host)
        .unwrap();
    let mut png = Vec::new();
    loop {
        match ToGuest::read(&mut host) {
            Ok(Some(ToGuest::Png(part))) => png.extend(part),
            Ok(Some(ToGuest::Done)) => return png,
            answer => panic!("no screenshot: {answer:?}"),
        }
    }
}

/// Kills the process `pid`, and waits until it has ended.
fn kill(pid: i32) {
    // SAFETY: these calls take no pointer.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    assert!(pidfd >= 0, "{}", io::Error::last_os_error());
    let pidfd = pidfd as libc::c_int;
    let signal = std::ptr::null::<libc::siginfo_t>();
    // SAFETY: a null `siginfo_t` asks for what `kill` would send.
    let sent = unsafe {
        libc::syscall(libc::SYS_pidfd_send_signal, pidfd, libc::SIGKILL, signal, 0)
    };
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

/// This runs only in the Linux guest.
#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    let line = fs::read_to_string("/proc/cmdline").unwrap();
    let compositor = root::compositor(&line).expect("a desktop");
    say(&format!("before {}", state(compositor)));

    let (mut first, _first_said, shown) = show(&[]);
    say(&format!("first {shown}"));
    let png = screenshot();
    say(&format!("after {}", state(compositor)));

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
