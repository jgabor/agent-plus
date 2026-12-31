//! A static `/init` for T1, or a program that `ap`'s init runs: it logs that it
//! ran, and when by the guest's clock, and powers off.

use guest::linux::Linux;
use guest::{MOUNTS, System};
use std::fs::OpenOptions;
use std::io::Write;
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    let mut system = Linux;
    // `ap`'s init has mounted them for its programs.
    if process::id() == 1 {
        for mount in &MOUNTS {
            system.mount(mount).expect("the init should mount");
        }
    }
    let now =
        (SystemTime::now().duration_since(UNIX_EPOCH)).expect("the clock should be past 1970");
    let line = format!("test-init reached at {}\n", now.as_millis());
    // The kernel's log is polled out to the serial port, which has no
    // interrupts for a write to its own device to wait on.
    OpenOptions::new()
        .write(true)
        .open("/dev/kmsg")
        .and_then(|mut log| log.write_all(line.as_bytes()))
        .expect("the init should log");
    system.power_off().expect("the init should power off");
}
