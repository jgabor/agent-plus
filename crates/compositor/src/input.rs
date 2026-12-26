//! The guest's keyboard and pointer, read from their evdev devices as
//! `struct input_event`s, and the keyboard's Caps Lock LED, written the same
//! way.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
pub const EV_LED: u16 = 0x11;
pub const SYN_REPORT: u16 = 0;
pub const ABS_X: u16 = 0;
pub const ABS_Y: u16 = 1;
pub const REL_HWHEEL: u16 = 6;
pub const REL_WHEEL: u16 = 8;
pub const LED_CAPSL: u16 = 1;
/// Key codes in this range are buttons, and the rest are keys.
pub const BUTTONS: std::ops::Range<u16> = 0x100..0x160;

/// `struct input_event` on a 64-bit kernel: a time of two longs, then the
/// type, the code, and the value.
pub const EVENT: usize = 24;

/// One event that a device reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
    /// When, in milliseconds, from a start that only the kernel knows.
    pub time: u32,
}

impl Event {
    /// The events in `bytes`, which holds whole `struct input_event`s.
    pub fn parse(bytes: &[u8]) -> impl Iterator<Item = Self> + '_ {
        bytes.as_chunks::<EVENT>().0.iter().map(|event| {
            let number =
                |at: usize| i64::from_le_bytes(event[at..at + 8].try_into().unwrap_or_default());
            let millis = number(0).wrapping_mul(1000).wrapping_add(number(8) / 1000);
            Self {
                kind: u16::from_le_bytes([event[16], event[17]]),
                code: u16::from_le_bytes([event[18], event[19]]),
                value: i32::from_le_bytes([event[20], event[21], event[22], event[23]]),
                // Clients get the low 32 bits, as Wayland's times wrap.
                time: millis as u32,
            }
        })
    }
}

/// Opens each event device in `directory`, so that a read never waits, and
/// [`light_caps_lock`] can write, and gives each with the events that say
/// where its axes are. The kernel reports an axis only when it changes, so no
/// read says where one was before.
pub fn open(directory: &Path) -> io::Result<Vec<(File, Vec<Event>)>> {
    let mut devices = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        let is_event = (path.file_name().and_then(|name| name.to_str()))
            .is_some_and(|name| name.starts_with("event"));
        if is_event {
            let device = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)?;
            let axes = axes(&device)?;
            devices.push((device, axes));
        }
    }
    Ok(devices)
}

/// Where `device`'s axes are, as the events that would say so, or none if it
/// has no axes, as a keyboard has none.
fn axes(device: &File) -> io::Result<Vec<Event>> {
    let mut axes = Vec::new();
    for code in [ABS_X, ABS_Y] {
        // `struct input_absinfo`, whose first number is the axis's value.
        let mut info = [0_i32; 6];
        // `EVIOCGABS(code)`, which is `_IOR('E', 0x40 + code, info)`.
        let request =
            2 << 30 | (mem::size_of_val(&info) as u64) << 16 | 0x45 << 8 | u64::from(0x40 + code);
        // SAFETY: the request writes at most the size its number gives, which
        // is `info`'s. Its type differs between C libraries, and the kernel
        // reads its bits.
        let result = unsafe { libc::ioctl(device.as_raw_fd(), request as _, info.as_mut_ptr()) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINVAL) {
                break;
            }
            return Err(error);
        }
        axes.push(Event {
            kind: EV_ABS,
            code,
            value: info[0],
            time: 0,
        });
    }
    Ok(axes)
}

/// Turns `device`'s Caps Lock LED on or off, which the kernel tells the
/// device, and each reader of its events, if that changes it. A device with
/// no such LED ignores it.
pub fn light_caps_lock(mut device: &File, on: bool) -> io::Result<()> {
    let led = to_bytes(EV_LED, LED_CAPSL, i32::from(on));
    device.write_all(&[led, to_bytes(EV_SYN, SYN_REPORT, 0)].concat())
}

/// An event as a `struct input_event` with no time, which the kernel gives
/// it.
pub fn to_bytes(kind: u16, code: u16, value: i32) -> [u8; EVENT] {
    let mut event = [0; EVENT];
    event[16..18].copy_from_slice(&kind.to_le_bytes());
    event[18..20].copy_from_slice(&code.to_le_bytes());
    event[20..].copy_from_slice(&value.to_le_bytes());
    event
}

/// Every event that `device` has waiting.
pub fn read(mut device: &File) -> io::Result<Vec<Event>> {
    let mut bytes = Vec::new();
    let mut buffer = [0; EVENT * 64];
    loop {
        match device.read(&mut buffer) {
            Ok(0) => break,
            Ok(len) => bytes.extend_from_slice(&buffer[..len]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Event::parse(&bytes).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_s_time_is_in_milliseconds_and_its_fields_follow_it() {
        let mut bytes = Vec::new();
        bytes.extend(3_i64.to_le_bytes());
        bytes.extend(250_999_i64.to_le_bytes());
        bytes.extend(EV_ABS.to_le_bytes());
        bytes.extend(ABS_Y.to_le_bytes());
        bytes.extend((-7_i32).to_le_bytes());
        bytes.extend([1; 5]);
        assert_eq!(
            Event::parse(&bytes).collect::<Vec<_>>(),
            [Event {
                kind: EV_ABS,
                code: ABS_Y,
                value: -7,
                time: 3250,
            }]
        );
    }
}
