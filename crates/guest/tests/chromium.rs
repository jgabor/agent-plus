//! Debian's `chromium` sources the file that the init writes for Chromium's
//! accessibility. A test binary of its own, because it waits for its own
//! child, and the init's reaper in `agent.rs`'s tests would take it.

#![cfg(target_os = "linux")]

use guest::agent;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// An empty root of its own.
fn fresh_root(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("chromium")
        .join(name);
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

/// The flags that Debian's `chromium` passes, after it sources the root's
/// [`agent::CHROMIUM_ACCESSIBILITY`] under `set -e`, as it does, with
/// `bus` as `AT_SPI_BUS_ADDRESS`.
fn chromium_flags(root: &Path, bus: &str) -> String {
    let file = root.join(agent::CHROMIUM_ACCESSIBILITY.trim_start_matches('/'));
    let out = Command::new("sh")
        .args([
            "-ec",
            r#"CHROMIUM_FLAGS="--a"; . "$1"; printf %s "$CHROMIUM_FLAGS""#,
        ])
        .arg("sh")
        .arg(file)
        .env("AT_SPI_BUS_ADDRESS", bus)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn chromium_serves_its_pages_accessibility_when_it_has_an_accessibility_bus() {
    let root = fresh_root("accessibility");
    let file = root.join(agent::CHROMIUM_ACCESSIBILITY.trim_start_matches('/'));
    agent::accessible_chromium(&root).unwrap();
    assert!(!file.exists());

    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, b"exit 1\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    agent::accessible_chromium(&root).unwrap();
    assert_eq!(
        chromium_flags(&root, "unix:path=/run/user/1000/at-spi-bus"),
        "--a --force-renderer-accessibility"
    );
    assert_eq!(chromium_flags(&root, ""), "--a");
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644);
}
