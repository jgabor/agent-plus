//! Finds or builds the host `ap` binary for T1 tests.
//!
//! On Linux, `ap` is a static musl binary that runs both on the host and as
//! the guest's `/init`, so [`t1::guest_binary::ap`] is already the host
//! program. On macOS, the host binary is a signed Mach-O with the arm64 guest
//! binary embedded via `AP_GUEST`.

use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::sync::OnceLock;
use t1::guest_binary;

/// Returns the path of an `ap` executable that runs on the host and can boot
/// a guest.
pub fn ap() -> PathBuf {
    #[cfg(not(target_os = "macos"))]
    {
        guest_binary::ap()
    }
    #[cfg(target_os = "macos")]
    {
        static HOST_AP: OnceLock<PathBuf> = OnceLock::new();
        HOST_AP.get_or_init(build_macos_ap).clone()
    }
}

#[cfg(target_os = "macos")]
fn build_macos_ap() -> PathBuf {
    use std::env;
    use std::fs;
    use std::process::{self, Command};
    use t1::target;

    let guest = env::var_os("AP_GUEST")
        .map(PathBuf::from)
        .filter(|path| fs::metadata(path).is_ok_and(|meta| meta.len() > 0))
        .unwrap_or_else(guest_binary::ap);
    let target_directory = target::directory().join("t1-host");
    let status = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .current_dir(target::workspace())
        .env("AP_GUEST", &guest)
        .args(["build", "--quiet", "--package", "ap", "--bin", "ap"])
        .arg("--target-dir")
        .arg(&target_directory)
        .status()
        .expect("cargo should run");
    assert!(status.success(), "cargo couldn't build host ap");
    let binary = target_directory.join("debug").join("ap");
    sign_macos(&binary);
    binary
}

#[cfg(target_os = "macos")]
fn sign_macos(binary: &std::path::Path) {
    use std::fs;
    use std::process::{self, Command};
    use t1::target;

    let display = Command::new("/usr/bin/codesign")
        .args(["--display", "--entitlements", "-", "--xml"])
        .arg(binary)
        .output()
        .expect("codesign should run");
    if display.status.success()
        && String::from_utf8_lossy(&display.stdout).contains("com.apple.security.hypervisor")
    {
        return;
    }
    let entitlements = target::workspace().join("crates/ap/ap.entitlements");
    let copy = binary.with_extension(format!("signing.{}", process::id()));
    fs::copy(binary, &copy).unwrap();
    let signed = Command::new("/usr/bin/codesign")
        .args([
            "--force",
            "--sign",
            "-",
            "--identifier",
            "ap",
            "--entitlements",
        ])
        .arg(&entitlements)
        .arg(&copy)
        .output()
        .expect("codesign should run");
    if !signed.status.success() {
        let _ = fs::remove_file(&copy);
        panic!(
            "couldn't sign {}: {}",
            binary.display(),
            String::from_utf8_lossy(&signed.stderr)
        );
    }
    fs::rename(&copy, binary).unwrap();
}
