//! `ap boot` itself: the host's `ap`, run as a program, boots the pinned
//! kernel. On Linux it is static, and is the guest's init too. On a Mac it has
//! the guest's inside.

use std::fs::{self, File};
use std::path::PathBuf;
use std::process::{self, Command, Output, Stdio};

use ap::fetch;
use ap::store::Store;
use t1::{guest_binary, kernel, target};

/// The status `ap` exits with when its guest outlives the timeout.
const TIMED_OUT: i32 = 124;
/// The status `ap` exits with on a usage error.
const USAGE: i32 = 2;

/// Where one test keeps its files, named per process, because another
/// run of this suite may share the target directory.
fn scratch(test: &str) -> PathBuf {
    target::tmp().join(format!("ap-boot-{test}-{}", process::id()))
}

/// A home of its own for one test, with the kernel already in its store, so
/// that `ap` reads none of the owner's files and fetches nothing.
fn home(test: &str) -> PathBuf {
    let home = scratch(test);
    let _ = fs::remove_dir_all(&home);
    let store = Store::new(home.join(".local/share/ap"));
    let kernel = File::open(kernel::vmlinux()).unwrap();
    store.put(fetch::kernel().sha256, kernel).unwrap();
    home
}

/// Runs `ap boot` with these arguments.
fn ap_boot(test: &str, args: &[&str]) -> Output {
    let output = Command::new(guest_binary::host_ap())
        .arg("boot")
        .args(args)
        .env_clear()
        .env("HOME", home(test))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    fs::remove_dir_all(scratch(test)).unwrap();
    output
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

fn host_release() -> String {
    let uname = Command::new("uname").arg("-r").output().unwrap();
    text(&uname.stdout).trim().to_owned()
}

// spec(ap boot): `ap boot [--timeout N] [-- COMMAND...]` boots a bare machine with no agent.
#[test]
fn ap_boot_boots_a_machine_that_holds_no_agent() {
    let booted = ap_boot("bare", &["--timeout", "30"]);
    assert_eq!(booted.status.code(), Some(0), "{booted:?}");
    let release = text(&booted.stdout).trim();
    assert_eq!(release, kernel::release(), "{booted:?}");
    assert_ne!(release, host_release(), "the release is the host's");

    // The machine has `ap` and nothing else, so no harness can start.
    for agent in ["claude", "codex"] {
        let missing = ap_boot(agent, &["--timeout", "30", "--", agent]);
        assert_eq!(missing.status.code(), Some(127), "{missing:?}");
    }
}

// spec(ap boot): When they run out, `ap boot` stops the machine, says so on standard error, and exits with status 124.
#[test]
fn ap_boot_stops_a_machine_that_outlives_its_timeout() {
    let stopped = ap_boot("stopped", &["--timeout", "0"]);
    assert_eq!(stopped.status.code(), Some(TIMED_OUT), "{stopped:?}");
    assert_eq!(text(&stopped.stdout), "", "{stopped:?}");
    assert_eq!(
        text(&stopped.stderr),
        "ap: the guest didn't finish before the timeout\n",
        "{stopped:?}"
    );
}

// spec(ap boot): Without a command, it prints the machine's kernel release and powers off.
#[test]
fn ap_boot_without_a_command_prints_the_release_and_powers_off() {
    let output = ap_boot("release", &["--timeout", "30"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        text(&output.stdout),
        format!("{}\n", kernel::release()),
        "{output:?}"
    );
    assert_eq!(text(&output.stderr), "", "{output:?}");
}

// spec(ap boot): With a command, it runs the command in the machine and exits with its status.
#[test]
fn ap_boot_with_a_command_runs_it_in_the_machine_and_exits_with_its_status() {
    let version = ap_boot("version", &["--timeout", "30", "--", "ap", "--version"]);
    assert_eq!(version.status.code(), Some(0), "{version:?}");
    let host = Command::new(guest_binary::host_ap())
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(version.stdout, host.stdout, "{version:?}");

    let bad_flag = ap_boot(
        "bad-flag",
        &["--timeout", "30", "--", "ap", "--no-such-flag"],
    );
    assert_eq!(bad_flag.status.code(), Some(USAGE), "{bad_flag:?}");
    assert!(text(&bad_flag.stderr).contains("usage"), "{bad_flag:?}");

    // The host can run a guest, and the machine can't, so this ran inside it.
    let reason = match cfg!(target_os = "macos") {
        true => "ap can't run a guest on this host yet",
        false => "can't open /dev/kvm",
    };
    let nested = ap_boot("nested", &["--timeout", "30", "--", "ap", "boot"]);
    assert!(text(&nested.stderr).contains(reason), "{nested:?}");
}
