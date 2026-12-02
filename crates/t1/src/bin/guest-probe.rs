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
use std::env;
use std::ffi::{c_int, c_ulong, c_void};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::thread;
use std::time::Duration;
use std::{mem, ptr, slice};

const O_NONBLOCK: i32 = 0o4000;
const FLUSH: Duration = Duration::from_secs(1);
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
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 800;
const PROT_READ: c_int = 1;
const PROT_WRITE: c_int = 2;
const MAP_SHARED: c_int = 1;
const MODE_TYPE_PREFERRED: u32 = 1 << 3;
const CONNECTED: u32 = 1;

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn poll(fds: *mut PollFd, count: c_ulong, timeout: c_int) -> c_int;
    fn mmap(
        address: *mut c_void,
        length: usize,
        protection: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
}

/// `struct drm_mode_card_res`
#[repr(C)]
#[derive(Default)]
struct CardResources {
    framebuffers: u64,
    crtcs: u64,
    connectors: u64,
    encoders: u64,
    count_framebuffers: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    limits: [u32; 4],
}

/// `struct drm_mode_modeinfo`
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct ModeInfo {
    clock: u32,
    horizontal: [u16; 5],
    vertical: [u16; 5],
    refresh: u32,
    flags: u32,
    kind: u32,
    name: [u8; 32],
}

/// `struct drm_mode_get_connector`
#[repr(C)]
#[derive(Default)]
struct Connector {
    encoders: u64,
    modes: u64,
    properties: u64,
    values: u64,
    count_modes: u32,
    count_properties: u32,
    count_encoders: u32,
    encoder: u32,
    id: u32,
    kind: u32,
    kind_id: u32,
    connection: u32,
    size: [u32; 2],
    subpixel: u32,
    pad: u32,
}

/// `struct drm_mode_create_dumb`
#[repr(C)]
#[derive(Default)]
struct CreateDumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}

/// `struct drm_mode_fb_cmd`
#[repr(C)]
#[derive(Default)]
struct Framebuffer {
    id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    depth: u32,
    handle: u32,
}

/// `struct drm_mode_map_dumb`
#[repr(C)]
#[derive(Default)]
struct MapDumb {
    handle: u32,
    pad: u32,
    offset: u64,
}

/// `struct drm_mode_crtc`
#[repr(C)]
#[derive(Default)]
struct Crtc {
    connectors: u64,
    count_connectors: u32,
    id: u32,
    framebuffer: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: ModeInfo,
}

/// `struct drm_mode_fb_dirty_cmd`
#[repr(C)]
#[derive(Default)]
struct DirtyFramebuffer {
    framebuffer: u32,
    flags: u32,
    color: u32,
    count_clips: u32,
    clips: u64,
}

/// DRM's `_IOWR('d', number, T)`.
const fn read_write<T>(number: u32) -> c_ulong {
    3 << 30 | (mem::size_of::<T>() as c_ulong) << 16 | 0x64 << 8 | number as c_ulong
}

/// Runs a DRM request that reads and writes `argument`.
fn request<T>(card: &File, number: u32, name: &str, argument: &mut T) -> Result<(), String> {
    // SAFETY: each request's number names `T`'s layout, and its size is in
    // the number, so the kernel touches only `argument`, and the arrays its
    // pointers name, which the caller sized from the counts.
    let result = unsafe {
        ioctl(
            card.as_raw_fd(),
            read_write::<T>(number),
            ptr::from_mut(argument),
        )
    };
    match result {
        0 => Ok(()),
        _ => Err(format!("{name}: {}", io::Error::last_os_error())),
    }
}

/// Shows `screen` on the display's scanout, through a dumb buffer, as a
/// program with no libdrm would: the connector's preferred mode, which
/// must be the screen's, then the buffer, then the pixels, then a flush.
fn draw(screen: &[u8]) -> Result<(), String> {
    if screen.len() != (WIDTH * HEIGHT * 4) as usize {
        return Err(format!("/draw holds {} bytes", screen.len()));
    }
    let card = OpenOptions::new()
        .read(true)
        .write(true)
        .open(CARD)
        .map_err(|error| format!("{CARD}: {error}"))?;

    let mut resources = CardResources::default();
    request(&card, 0xa0, "resources", &mut resources)?;
    let mut crtcs = vec![0_u32; resources.count_crtcs as usize];
    let mut connectors = vec![0_u32; resources.count_connectors as usize];
    let mut resources = CardResources {
        crtcs: crtcs.as_mut_ptr() as u64,
        connectors: connectors.as_mut_ptr() as u64,
        count_crtcs: crtcs.len() as u32,
        count_connectors: connectors.len() as u32,
        ..CardResources::default()
    };
    request(&card, 0xa0, "resources", &mut resources)?;
    let (Some(&crtc), Some(&connector)) = (crtcs.first(), connectors.first()) else {
        return Err("the card has no CRTC or no connector".to_owned());
    };

    // Asking with no room for modes makes the kernel probe them.
    let mut probed = Connector {
        id: connector,
        ..Connector::default()
    };
    request(&card, 0xa7, "connector", &mut probed)?;
    let mut modes = vec![ModeInfo::default(); probed.count_modes as usize];
    let mut probed = Connector {
        id: connector,
        modes: modes.as_mut_ptr() as u64,
        count_modes: modes.len() as u32,
        ..Connector::default()
    };
    request(&card, 0xa7, "connector", &mut probed)?;
    if probed.connection != CONNECTED {
        return Err(format!("the connector's state is {}", probed.connection));
    }
    let Some(&mode) = modes
        .iter()
        .find(|mode| mode.kind & MODE_TYPE_PREFERRED != 0)
    else {
        return Err("the connector prefers no mode".to_owned());
    };
    let preferred = (mode.horizontal[0], mode.vertical[0]);
    if preferred != (WIDTH as u16, HEIGHT as u16) {
        return Err(format!("the preferred mode is {preferred:?}"));
    }

    let mut dumb = CreateDumb {
        width: WIDTH,
        height: HEIGHT,
        bpp: 32,
        ..CreateDumb::default()
    };
    request(&card, 0xb2, "dumb buffer", &mut dumb)?;
    let mut framebuffer = Framebuffer {
        width: WIDTH,
        height: HEIGHT,
        pitch: dumb.pitch,
        bpp: 32,
        depth: 24,
        handle: dumb.handle,
        ..Framebuffer::default()
    };
    request(&card, 0xae, "framebuffer", &mut framebuffer)?;
    let mut map = MapDumb {
        handle: dumb.handle,
        ..MapDumb::default()
    };
    request(&card, 0xb3, "map", &mut map)?;
    let size = dumb.size as usize;
    let row = (WIDTH * 4) as usize;
    if (dumb.pitch as usize) < row || size < dumb.pitch as usize * HEIGHT as usize {
        return Err(format!(
            "the buffer's pitch is {}, and its size {size}",
            dumb.pitch
        ));
    }
    // SAFETY: a new shared mapping of the buffer, which replaces nothing.
    let pixels = unsafe {
        mmap(
            ptr::null_mut(),
            size,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            card.as_raw_fd(),
            map.offset as i64,
        )
    };
    if pixels as isize == -1 {
        return Err(format!("mmap: {}", io::Error::last_os_error()));
    }
    // SAFETY: the mapping is `size` bytes, readable and writable, and lives
    // until the probe powers off.
    let pixels = unsafe { slice::from_raw_parts_mut(pixels.cast::<u8>(), size) };

    // The buffer is on the scanout before it holds anything, so only the
    // flush below can show the screen.
    let mut set = Crtc {
        connectors: ptr::from_ref(&connector) as u64,
        count_connectors: 1,
        id: crtc,
        framebuffer: framebuffer.id,
        mode_valid: 1,
        mode,
        ..Crtc::default()
    };
    request(&card, 0xa2, "mode", &mut set)?;
    for (y, line) in screen.chunks_exact(row).enumerate() {
        let at = y * dumb.pitch as usize;
        pixels[at..at + row].copy_from_slice(line);
    }
    let mut dirty = DirtyFramebuffer {
        framebuffer: framebuffer.id,
        ..DirtyFramebuffer::default()
    };
    request(&card, 0xb1, "flush", &mut dirty)
}

const INPUT: &str = "/dev/input";
/// `struct input_event` on a 64-bit kernel: a time of two longs, then the
/// type, the code, and the value.
const INPUT_EVENT: usize = 24;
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
            let mut event = [0; INPUT_EVENT];
            let mut device = device;
            device
                .read_exact(&mut event)
                .map_err(|error| format!("{name}: {error}"))?;
            let kind = u16::from_le_bytes([event[16], event[17]]);
            let code = u16::from_le_bytes([event[18], event[19]]);
            let value = i32::from_le_bytes([event[20], event[21], event[22], event[23]]);
            let _ = writeln!(lines, "{name} {kind} {code} {value}");
            seen += usize::from(kind == 0 && code == 0);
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
