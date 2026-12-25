//! A Mac builds the programs that run in its guest. The gate lints a Mac's
//! guest without this package, and no other check on a Mac starts one yet, so
//! nothing else builds them for arm64. An `ap` that was built with no guest
//! inside says so.
//!
//! Its tests read the whole tree, because they build `ap` and guest programs
//! with cargo.

#![cfg(target_os = "macos")]

use std::fs;
use std::path::Path;
use std::process::Command;
use t1::guest_binary;

#[test]
fn a_mac_builds_every_program_for_its_guest() {
    const EM_AARCH64: u16 = 183;
    let mut built = vec![
        guest_binary::fake_harness(),
        guest_binary::fake_upstream(),
        guest_binary::fake_client(),
    ];
    let programs = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/bin");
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

/// Cargo builds this `ap` as it does when `cargo xtask` didn't start it, so
/// `.cargo/config.toml` names its guest.
#[test]
fn an_ap_with_no_guest_inside_names_the_build_that_puts_it_there() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target = root.join("target/t1-guest/no-guest");
    let status = Command::new(env!("CARGO"))
        .current_dir(&root)
        .env_remove("AP_GUEST")
        .args(["build", "--quiet", "--package", "ap", "--bin", "ap"])
        .arg("--target-dir")
        .arg(&target)
        .status()
        .unwrap();
    assert!(status.success());
    let output = Command::new(target.join("debug/ap"))
        .args(["boot", "--timeout", "30"])
        .env("HOME", env!("CARGO_TARGET_TMPDIR"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "ap: this ap was built with no guest inside, so it can't start a VM; \
         build and sign it with `cargo xtask run cargo run --package ap -- boot`\n"
    );
}
