//! A static `/init` for T1's memory checks. It reports ready with how much
//! memory the guest has, and waits for the host's request, so the host can
//! look at its own memory before the guest grows. Then it grows the guest's
//! memory as the init does, and reports on stdout, a `name=value` line each,
//! how much memory the guest has, and how many MiB it filled and read back,
//! which is more than the guest boots with. Memory is given in bytes, as the
//! blocks online add up to, and as the kernel's `MemTotal`.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, unused_imports, reason = "only the Linux guest runs this")
)]

use guest::linux::{Linux, connect_to_host, grow_memory};
use guest::protocol::{PORT, ToGuest, ToHost};
use guest::{Channel, Event};
use std::fs::File;
use std::io;
use t1::memory;

const MIB: usize = 1 << 20;
/// What the probe fills once the memory has grown: more than all the memory
/// the guest boots with.
const FILLED: usize = 640 * MIB;
const PAGE: usize = 4096;

struct Probe;

impl Channel for Probe {
    fn next_event(&mut self) -> io::Result<Event> {
        let mut host = connect_to_host(PORT)?;
        // A release is printable with no spaces.
        let ready = memory()?.replace(' ', ",");
        send(&mut host, ToHost::Ready(ready.into_bytes()))?;
        ToGuest::read(&mut host).map_err(failed)?;
        match grow_memory() {
            Ok(()) => {
                let mut report = format!("grown {}\n", memory()?);
                report.push_str(&format!("filled={}\n", fill() / MIB));
                send(&mut host, ToHost::Stdout(report.into_bytes()))?;
                send(&mut host, ToHost::Exited(0))?;
            }
            Err(error) => {
                let reason = format!("memory-probe: can't grow: {error}\n");
                send(&mut host, ToHost::Stderr(reason.into_bytes()))?;
                send(&mut host, ToHost::Exited(1))?;
            }
        }
        while ToGuest::read(&mut host).map_err(failed)?.is_some() {}
        Ok(Event::PowerOff)
    }
}

fn failed(error: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("{error:?}"))
}

fn send(host: &mut File, message: ToHost) -> io::Result<()> {
    message.write(host).map_err(failed)
}

/// Fills [`FILLED`] bytes, a page at a time with a value of its own, and
/// returns how many it read back as written.
fn fill() -> usize {
    let mut memory = vec![0_u8; FILLED];
    for (index, page) in memory.chunks_mut(PAGE).enumerate() {
        page.fill(index as u8 | 1);
    }
    let read_back = memory
        .chunks(PAGE)
        .enumerate()
        .take_while(|(index, page)| page.iter().all(|byte| *byte == *index as u8 | 1))
        .count();
    read_back * PAGE
}

/// This runs only in the Linux guest.
#[cfg(target_os = "macos")]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    let _ = guest::run(&mut Linux, &mut Probe);
}
