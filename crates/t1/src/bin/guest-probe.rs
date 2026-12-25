//! A static `/init` for `floor_guest_host`. It runs as root in a real guest,
//! and does what the files beside it say, so that every attack is written
//! down in the test.
//!
//! - `/before` holds raw bytes to send as soon as the channel is up.
//! - `/await-run`, if present, waits for the host's request after that.
//! - `/draw`, if present, holds a screen of XRGB8888 pixels, row by row, which
//!   the probe draws into a DRM dumb buffer on the display's one scanout, and
//!   flushes. If it can't, it reports why on stderr, with the kernel's log,
//!   and ends its command with status 1 in place of `/after`.
//! - `/input`, if present, holds a count of reports in decimal, a newline,
//!   and raw bytes to send once the probe has opened every input device.
//!   The probe then reads events until the devices have made that many
//!   reports, and sends each as a line of stdout: the device's name, and
//!   the event's type, code, and value. If it can't, it fails as for
//!   `/draw`.
//! - `/open`, if present, holds frames that ask to open a URL. Each goes on
//!   a connection of its own, which the probe holds until the host ends it,
//!   so that the host has taken each before the next.
//! - `/computer`, if present, holds frames that ask the host to carry out a
//!   computer-use tool. Each goes on a connection of its own, and the probe
//!   reads the answer before it sends the next. With `/input`, that starts
//!   once every input device is open, beside the reading of events. The
//!   probe sends each answer as stdout, after any events: `Agent+ done `,
//!   the length of the PNG in decimal, a newline, and the PNG, or `Agent+
//!   refused `, the reason, and a newline, with `no key` as the reason for
//!   text that the host has no keys for, or `Agent+ ended` and a newline
//!   for a connection that ended with no answer.
//! - `/call`, if present, holds frames that ask the host to call an agent.
//!   Each goes on a connection of its own, as for `/computer`, and the
//!   probe sends the answers as stdout, as `/computer` has them, before
//!   anything else it reads. An answer can be `Agent+ agent `, an agent's
//!   name, and a newline for each agent before its done, and a turn is
//!   `Agent+ turn `, the run, the stop reason or `-`, the length of the
//!   turn's text in decimal, a newline, and the text.
//! - `/after` holds raw bytes to send next.
//! - `/scan`, if present, sends everything the guest can see of its world, so
//!   that the host can search it. The guest never learns what is searched for.
//! - `/stop-early`, if present, powers off once the host has taken what was
//!   sent, without waiting for it to hang up, for a frame the host is still
//!   waiting to see the end of.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, unused_imports, reason = "only the Linux guest runs this")
)]

use guest::linux::{Linux, connect_to_host};
use guest::protocol::{CALL_PORT, COMPUTER_PORT, MAX_OUTPUT, OPEN_PORT, PORT, ToGuest, ToHost};
use guest::{Channel, Event};
use std::env;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::thread;
use std::time::Duration;
use t1::devices::{Devices, draw, draw_with_hints};

const O_NONBLOCK: i32 = 0o4000;
/// What the walk of the root skips, because `/proc` is read on purpose and
/// the rest is the kernel's own.
const NOT_WALKED: [&str; 3] = ["/proc", "/sys", "/dev"];

struct Probe;

impl Channel for Probe {
    fn next_event(&mut self) -> io::Result<Event> {
        let mut host = connect_to_host(PORT)?;
        // Any write can fail once the host has refused what came before. That
        // is a result the host reports, so the probe carries on to the end.
        let _ = host.write_all(&fs::read("/before").unwrap_or_default());
        if Path::new("/await-run").exists() {
            let _ = ToGuest::read(&mut host);
        }
        ask_to_open(&fs::read("/open").unwrap_or_default());
        if let Ok(frames) = fs::read("/call") {
            let _ = send_stdout(&mut host, &ask(CALL_PORT, &frames));
        }
        let drawn = match (fs::read("/draw"), fs::read("/hints")) {
            (Ok(screen), Ok(hints)) => draw_with_hints(&screen, &hints),
            (Ok(screen), Err(_)) => draw(&screen),
            (Err(_), _) => Ok(()),
        };
        let computer = fs::read("/computer").ok();
        let read = drawn.and_then(|()| match (fs::read("/input"), computer) {
            (Ok(input), computer) => read_input(&mut host, &input, computer),
            (Err(_), Some(requests)) => send_stdout(&mut host, &ask(COMPUTER_PORT, &requests)),
            (Err(_), None) => Ok(()),
        });
        let _ = match read {
            Ok(()) => host.write_all(&fs::read("/after").unwrap_or_default()),
            Err(reason) => {
                let mut log = Vec::new();
                append_kernel_log(&mut log);
                fail(
                    &mut host,
                    &format!("{reason}\n{}", String::from_utf8_lossy(&log)),
                )
            }
        };
        if Path::new("/scan").exists() {
            let _ = send_scan(&mut host);
        }
        if Path::new("/stop-early").exists() {
            wait_until_taken(&host);
        } else {
            drain(&mut host);
        }
        Ok(Event::PowerOff)
    }
}

/// Sends each frame in `frames` on a connection of its own to [`OPEN_PORT`],
/// and waits for the host to end it.
fn ask_to_open(frames: &[u8]) {
    for frame in split_frames(frames) {
        if let Ok(mut host) = connect_to_host(OPEN_PORT) {
            let _ = host.write_all(frame);
            drain(&mut host);
        }
    }
}

/// Sends each frame in `frames` on a connection of its own to `port`, and
/// reads its answer before the next. Returns the answers, as the module
/// says.
fn ask(port: u32, frames: &[u8]) -> Vec<u8> {
    let mut answers = Vec::new();
    for frame in split_frames(frames) {
        let answer = |host: &mut File| {
            let (mut said, mut png, mut text) = (Vec::new(), Vec::new(), Vec::new());
            loop {
                match ToGuest::read(host) {
                    Ok(Some(ToGuest::Png(part))) => png.extend(part),
                    Ok(Some(ToGuest::Agent(agent))) => {
                        said.extend(format!("Agent+ agent {agent}\n").into_bytes());
                    }
                    Ok(Some(ToGuest::Text(part))) => text.extend(part),
                    Ok(Some(ToGuest::Done)) => {
                        said.extend(format!("Agent+ done {}\n", png.len()).into_bytes());
                        said.append(&mut png);
                        return said;
                    }
                    Ok(Some(ToGuest::Turn { run, stop })) => {
                        let stop = stop.as_deref().unwrap_or("-");
                        let turn = format!("Agent+ turn {run} {stop} {}\n", text.len());
                        said.extend(turn.into_bytes());
                        said.append(&mut text);
                        return said;
                    }
                    Ok(Some(ToGuest::Refused(reason))) => {
                        let reason = String::from_utf8_lossy(&reason);
                        return format!("Agent+ refused {reason}\n").into_bytes();
                    }
                    Ok(Some(ToGuest::NoKey)) => return b"Agent+ refused no key\n".to_vec(),
                    _ => return b"Agent+ ended\n".to_vec(),
                }
            }
        };
        match connect_to_host(port) {
            Ok(mut host) => {
                let _ = host.write_all(frame);
                answers.extend(answer(&mut host));
                drain(&mut host);
            }
            Err(_) => answers.extend(b"Agent+ ended\n"),
        }
    }
    answers
}

/// Each frame in `frames`, as its length says. The last one takes what is
/// left, however long it says it is.
fn split_frames(mut frames: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let (header, _) = frames.split_first_chunk::<4>()?;
        let end = (4 + u32::from_le_bytes(*header) as usize).min(frames.len());
        let (frame, rest) = frames.split_at(end);
        frames = rest;
        Some(frame)
    })
}

/// Sends `bytes` as stdout, in frames as large as they can be.
fn send_stdout(host: &mut File, bytes: &[u8]) -> Result<(), String> {
    for chunk in bytes.chunks(MAX_OUTPUT) {
        ToHost::Stdout(chunk.to_vec())
            .write(host)
            .map_err(|error| format!("can't send stdout: {error:?}"))?;
    }
    Ok(())
}

/// Reports why the command failed, and ends it with status 1.
fn fail(host: &mut File, reason: &str) -> io::Result<()> {
    let failed = |error| io::Error::other(format!("{error:?}"));
    let reason = format!("guest-probe: {reason}\n").into_bytes();
    ToHost::Stderr(reason).write(host).map_err(failed)?;
    ToHost::Exited(1).write(host).map_err(failed)
}

/// Opens every input device, sends what `/input` says to once they are
/// all open, and reads events until they have made as many reports as it
/// says. Meanwhile, it asks the host for what `computer` holds, if
/// anything. Then it sends each event as a line of stdout, and the
/// answers.
fn read_input(host: &mut File, input: &[u8], computer: Option<Vec<u8>>) -> Result<(), String> {
    let (count, opened) = input
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|at| (&input[..at], &input[at + 1..]))
        .ok_or("/input has no newline")?;
    let reports: usize = String::from_utf8_lossy(count)
        .parse()
        .map_err(|error| format!("/input's count: {error}"))?;
    let devices = Devices::open()?;
    host.write_all(opened)
        .map_err(|error| format!("can't say the devices are open: {error}"))?;
    let asking = computer.map(|requests| thread::spawn(move || ask(COMPUTER_PORT, &requests)));
    let mut stdout = devices.read(reports)?.into_bytes();
    if let Some(asking) = asking {
        stdout.extend(asking.join().map_err(|_| "asking the host panicked")?);
    }
    send_stdout(host, &stdout)
}

/// Waits for the host to hang up, so that nothing sent is lost to a power-off.
fn drain(host: &mut File) {
    let mut buffer = [0; 4096];
    while matches!(host.read(&mut buffer), Ok(len) if len > 0) {}
}

/// Waits until the host's device has taken every byte written to `host`. The
/// kernel sends them from a worker of its own, which a power-off can cut
/// short, and counts them until the device has.
fn wait_until_taken(host: &File) {
    loop {
        let mut unsent: libc::c_int = 0;
        // SAFETY: the request, which sockets call `SIOCOUTQ`, writes one
        // `int` through this pointer, which is valid for the call.
        let asked = unsafe { libc::ioctl(host.as_raw_fd(), libc::TIOCOUTQ as _, &raw mut unsent) };
        assert_eq!(asked, 0, "{}", io::Error::last_os_error());
        if unsent == 0 {
            return;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

fn send_scan(host: &mut File) -> io::Result<()> {
    send_stdout(host, &scan()).map_err(io::Error::other)?;
    let failed = |error| io::Error::other(format!("{error:?}"));
    ToHost::Exited(0).write(host).map_err(failed)
}

/// The environment, command lines, mounts, descriptors, paths, and kernel log.
fn scan() -> Vec<u8> {
    let mut seen = Vec::new();
    for (name, value) in env::vars_os() {
        seen.extend_from_slice(name.as_encoded_bytes());
        seen.push(b'=');
        seen.extend_from_slice(value.as_encoded_bytes());
        seen.push(b'\n');
    }
    if let Ok(directory) = env::current_dir() {
        seen.extend_from_slice(format!("cwd {}\n", directory.display()).as_bytes());
    }
    for file in ["/proc/cmdline", "/proc/mounts", "/proc/self/mountinfo"] {
        append_file(&mut seen, file);
    }
    for entry in entries("/proc") {
        let is_process = entry
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.bytes().all(|byte| byte.is_ascii_digit()));
        if is_process {
            append_file(&mut seen, &entry.join("cmdline").to_string_lossy());
            append_file(&mut seen, &entry.join("environ").to_string_lossy());
        }
    }
    let mut links = String::new();
    for link in entries("/proc/self/fd")
        .into_iter()
        .chain(["cwd", "exe", "root"].map(|name| Path::new("/proc/self").join(name)))
    {
        if let Ok(target) = fs::read_link(&link) {
            let _ = writeln!(links, "{} -> {}", link.display(), target.display());
        }
    }
    seen.extend_from_slice(links.as_bytes());
    walk(Path::new("/"), &mut seen);
    append_kernel_log(&mut seen);
    seen
}

fn entries(directory: &str) -> Vec<std::path::PathBuf> {
    fs::read_dir(directory)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default()
}

fn append_file(seen: &mut Vec<u8>, path: &str) {
    seen.extend_from_slice(format!("--- {path}\n").as_bytes());
    if let Ok(contents) = fs::read(path) {
        seen.extend_from_slice(&contents);
    }
    seen.push(b'\n');
}

/// Every name in the root filesystem.
fn walk(directory: &Path, seen: &mut Vec<u8>) {
    for path in entries(&directory.to_string_lossy()) {
        seen.extend_from_slice(format!("{}\n", path.display()).as_bytes());
        let walked = !NOT_WALKED.iter().any(|skip| path == Path::new(skip));
        if walked && path.is_dir() && !path.is_symlink() {
            walk(&path, seen);
        }
    }
}

/// Reading `/dev/kmsg` without blocking stops at the end of the log.
fn append_kernel_log(seen: &mut Vec<u8>) {
    let Ok(mut log) = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open("/dev/kmsg")
    else {
        return;
    };
    let mut record = [0; 8192];
    while let Ok(len) = log.read(&mut record) {
        if len == 0 {
            break;
        }
        seen.extend_from_slice(&record[..len]);
    }
}

/// This runs only in the Linux guest.
#[cfg(target_os = "macos")]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    let _ = guest::run(&mut Linux, &mut Probe);
}
