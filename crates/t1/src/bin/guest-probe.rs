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
//!   refused `, the reason, and a newline, or `Agent+ ended` and a newline
//!   for a connection that ended with no answer.
//! - `/after` holds raw bytes to send next.
//! - `/scan`, if present, sends everything the guest can see of its world, so
//!   that the host can search it. The guest never learns what is searched for.
//! - `/stop-early`, if present, powers off without waiting for the host, for
//!   a frame the host is still waiting to see the end of.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, unused_imports, reason = "only the Linux guest runs this")
)]

use guest::linux::{Linux, connect_to_host};
use guest::protocol::{COMPUTER_PORT, MAX_OUTPUT, OPEN_PORT, PORT, ToGuest, ToHost};
use guest::{Channel, Event};
use screen::{Rect, SIZE, Screen};
use std::env;
use std::ffi::{c_int, c_ulong};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::thread;
use std::time::Duration;

const O_NONBLOCK: i32 = 0o4000;
const FLUSH: Duration = Duration::from_secs(1);
/// What the walk of the root skips, because `/proc` is read on purpose and
/// the rest is the kernel's own.
const NOT_WALKED: [&str; 3] = ["/proc", "/sys", "/dev"];

/// The compositor's screen, which needs only `libc`.
#[path = "../../../compositor/src/screen.rs"]
mod screen;

/// The compositor's input events, which the probe only parses.
#[path = "../../../compositor/src/input.rs"]
#[expect(dead_code, reason = "the probe reads events, and doesn't handle them")]
mod input;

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
        let drawn = match fs::read("/draw") {
            Ok(screen) => draw(&screen),
            Err(_) => Ok(()),
        };
        let computer = fs::read("/computer").ok();
        let read = drawn.and_then(|()| match (fs::read("/input"), computer) {
            (Ok(input), computer) => read_input(&mut host, &input, computer),
            (Err(_), Some(requests)) => send_stdout(&mut host, &ask_computer(&requests)),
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
            // The kernel sends what was written from a worker of its own.
            thread::sleep(FLUSH);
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

/// Sends each frame in `frames` on a connection of its own to
/// [`COMPUTER_PORT`], and reads its answer before the next. Returns the
/// answers, as the module says.
fn ask_computer(frames: &[u8]) -> Vec<u8> {
    let mut answers = Vec::new();
    for frame in split_frames(frames) {
        let mut png = Vec::new();
        let mut answer = |host: &mut File| loop {
            match ToGuest::read(host) {
                Ok(Some(ToGuest::Png(part))) => png.extend(part),
                Ok(Some(ToGuest::Done)) => {
                    let mut done = format!("Agent+ done {}\n", png.len()).into_bytes();
                    done.append(&mut png);
                    return done;
                }
                Ok(Some(ToGuest::Refused(reason))) => {
                    let reason = String::from_utf8_lossy(&reason);
                    return format!("Agent+ refused {reason}\n").into_bytes();
                }
                _ => return b"Agent+ ended\n".to_vec(),
            }
        };
        match connect_to_host(COMPUTER_PORT) {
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

const CARD: &str = "/dev/dri/card0";

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn poll(fds: *mut PollFd, count: c_ulong, timeout: c_int) -> c_int;
}

/// Shows `screen` on the display's scanout, through the compositor's own
/// dumb buffer, and flushes all of it.
fn draw(screen: &[u8]) -> Result<(), String> {
    let (width, height) = (
        SIZE.0.unsigned_abs() as usize,
        SIZE.1.unsigned_abs() as usize,
    );
    let row = width * 4;
    if screen.len() != row * height {
        return Err(format!("/draw holds {} bytes", screen.len()));
    }
    let mut shown = Screen::open(Path::new(CARD)).map_err(|error| format!("{CARD}: {error}"))?;
    let stride = shown.stride().unsigned_abs() as usize;
    let pixels = shown.pixels();
    for (y, line) in screen.chunks_exact(row).enumerate() {
        pixels[y * stride..y * stride + row].copy_from_slice(line);
    }
    shown
        .flush(&[Rect::SCREEN])
        .map_err(|error| format!("flush: {error}"))
}

const INPUT: &str = "/dev/input";
const POLLIN: i16 = 1;

/// `struct pollfd`
#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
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
    let mut devices = Vec::new();
    for entry in entries(INPUT) {
        let is_event = entry
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("event"));
        if is_event {
            let device = File::open(&entry).map_err(|error| format!("{entry:?}: {error}"))?;
            devices.push((name_of(&device)?, device));
        }
    }
    if devices.len() != 2 {
        return Err(format!("{INPUT} has {} event devices", devices.len()));
    }
    host.write_all(opened)
        .map_err(|error| format!("can't say the devices are open: {error}"))?;
    let asking = computer.map(|requests| thread::spawn(move || ask_computer(&requests)));
    let mut lines = String::new();
    let mut seen = 0;
    while seen < reports {
        let mut polled: Vec<PollFd> = (devices.iter())
            .map(|(_, device)| PollFd {
                fd: device.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: `polled` holds `len` entries, which the kernel writes.
        let ready = unsafe { poll(polled.as_mut_ptr(), polled.len() as c_ulong, -1) };
        if ready < 0 {
            return Err(format!("poll: {}", io::Error::last_os_error()));
        }
        for ((name, device), polled) in devices.iter().zip(&polled) {
            if polled.revents & POLLIN == 0 {
                continue;
            }
            let mut event = [0; input::EVENT];
            let mut device = device;
            device
                .read_exact(&mut event)
                .map_err(|error| format!("{name}: {error}"))?;
            for input::Event {
                kind, code, value, ..
            } in input::Event::parse(&event)
            {
                let _ = writeln!(lines, "{name} {kind} {code} {value}");
                seen += usize::from(kind == input::EV_SYN && code == input::SYN_REPORT);
            }
        }
    }
    let mut stdout = lines.into_bytes();
    if let Some(asking) = asking {
        stdout.extend(asking.join().map_err(|_| "asking the host panicked")?);
    }
    send_stdout(host, &stdout)
}

/// The name an input device gives itself.
fn name_of(device: &File) -> Result<String, String> {
    let mut name = [0_u8; 64];
    // `EVIOCGNAME(64)`, which is `_IOC(_IOC_READ, 'E', 0x06, 64)`.
    let request = 2 << 30 | (name.len() as c_ulong) << 16 | 0x45 << 8 | 0x06;
    // SAFETY: the request writes at most the 64 bytes its number gives.
    let len = unsafe { ioctl(device.as_raw_fd(), request, name.as_mut_ptr()) };
    let len = usize::try_from(len).map_err(|_| io::Error::last_os_error().to_string())?;
    let name = &name[..len.min(name.len())];
    Ok(String::from_utf8_lossy(name.strip_suffix(&[0]).unwrap_or(name)).into_owned())
}

/// Waits for the host to hang up, so that nothing sent is lost to a power-off.
fn drain(host: &mut File) {
    let mut buffer = [0; 4096];
    while matches!(host.read(&mut buffer), Ok(len) if len > 0) {}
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
