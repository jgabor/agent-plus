//! Fetches the pinned guest kernel for tests, until `ap` can download it.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

const PIN: &str = include_str!("../../../guest/kernel/pin.toml");

/// The value of `key` for the kernel of this host's architecture, which is
/// the guest's too: at the top level for x86_64, and in a table for arm64.
fn pinned(key: &str) -> &'static str {
    let table = cfg!(target_arch = "aarch64").then_some("arm64");
    crate::pinned_in(PIN, table, key)
}

fn digest_matches(path: &Path) -> bool {
    crate::digest_matches(path, sha256())
}

/// The SHA-256 digest the kernel is pinned to, in hex.
pub fn sha256() -> &'static str {
    pinned("sha256")
}

/// The release the pinned kernel reports.
pub fn release() -> &'static str {
    pinned("version")
}

/// Returns the path of the pinned kernel, downloading it if it's missing. It
/// is named `vmlinux` on arm64 too, where it is a flat image and not an ELF
/// file.
pub fn vmlinux() -> PathBuf {
    vmlinux_in(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/guest"))
}

/// Returns the path of the pinned kernel in `directory`, downloading it if
/// it's missing. Callers check and download it under a lock, so concurrent
/// ones, in one process or many, fetch it once and never share a part file.
pub fn vmlinux_in(directory: &Path) -> PathBuf {
    let path = directory.join("vmlinux");
    if path.exists() && digest_matches(&path) {
        return path;
    }

    fs::create_dir_all(directory).expect("the kernel's directory should be writable");
    let lock = File::create(directory.join("vmlinux.lock")).unwrap();
    lock.lock().unwrap();
    if path.exists() && digest_matches(&path) {
        return path;
    }
    // Only the lock's holder writes this, and curl replaces what a killed
    // one left.
    let partial = directory.join("vmlinux.part");
    assert!(
        crate::download(curl(), pinned("url"), &partial),
        "curl couldn't fetch the kernel"
    );
    assert!(
        digest_matches(&partial),
        "the downloaded kernel doesn't match pin.toml"
    );
    fs::rename(&partial, &path).expect("the kernel should move into place");
    path
}

/// The `curl` command the kernel downloads with, which `t1::download`
/// gives the rest.
pub fn curl() -> Command {
    Command::new("curl")
}
