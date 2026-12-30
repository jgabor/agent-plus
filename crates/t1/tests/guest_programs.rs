//! A Mac builds the programs that run in its guest. The gate lints a Mac's
//! guest without this package, and no other check on a Mac starts one yet, so
//! nothing else builds them for arm64.
//!
//! Its tests read the whole tree, because they build guest programs with cargo.

#![cfg(target_os = "macos")]

use std::fs;
use t1::{guest_binary, target};

#[test]
fn a_mac_builds_every_program_for_its_guest() {
    const EM_AARCH64: u16 = 183;
    let mut built = vec![
        guest_binary::fake_harness(),
        guest_binary::fake_upstream(),
        guest_binary::fake_client(),
    ];
    let programs = target::workspace().join("crates/t1/src/bin");
    for program in fs::read_dir(programs).unwrap() {
        let program = program.unwrap().path();
        let name = program.file_stem().unwrap().to_str().unwrap();
        built.push(guest_binary::build(name));
    }
    for program in built {
        let file = fs::read(&program).unwrap();
        let shown = program.display();
        assert!(file.starts_with(b"\x7fELF"), "{shown}");
        assert_eq!(file[18..20], EM_AARCH64.to_le_bytes(), "{shown}");
    }
}
