//! The guest's keyboard and pointer, read from their evdev devices as
//! `struct input_event`s.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
pub const SYN_REPORT: u16 = 0;
pub const ABS_X: u16 = 0;
pub const ABS_Y: u16 = 1;
pub const REL_HWHEEL: u16 = 6;
pub const REL_WHEEL: u16 = 8;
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

/// Opens each event device in `directory`, so that a read never waits.
pub fn open(directory: &Path) -> io::Result<Vec<File>> {
    let mut devices = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        let is_event = (path.file_name().and_then(|name| name.to_str()))
            .is_some_and(|name| name.starts_with("event"));
        if is_event {
            let device = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)?;
            devices.push(device);
        }
    }
    Ok(devices)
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
