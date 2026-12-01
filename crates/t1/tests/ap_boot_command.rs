//! `ap boot` itself: a static `ap`, run as a program on the host, boots the
//! pinned kernel with itself as the guest's init.

#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ap::fetch;
use ap::store::Store;
use t1::started::Started;
use t1::{guest_binary, kernel};

/// The status `ap` exits with when its guest outlives the timeout.
const TIMED_OUT: i32 = 124;
/// The status `ap` exits with on a usage error.
const USAGE: i32 = 2;

/// Where one test keeps its files, named per process, because another
/// run of this suite may share the target directory.
fn scratch(test: &str) -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ap-boot-{test}-{}", process::id()))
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
    let output = Command::new(guest_binary::ap())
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
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap()
        .trim()
        .to_owned()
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

    let stopped = ap_boot("stopped", &["--timeout", "0"]);
    assert_eq!(stopped.status.code(), Some(TIMED_OUT), "{stopped:?}");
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
    let host = Command::new(guest_binary::ap())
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

    // The host has /dev/kvm, and the machine doesn't, so this ran inside it.
    let nested = ap_boot("nested", &["--timeout", "30", "--", "ap", "boot"]);
    assert!(
        text(&nested.stderr).contains("can't open /dev/kvm"),
        "{nested:?}"
    );
}

// spec(ap boot): Time while job control suspends `ap boot` doesn't count toward its timeout.
#[test]
fn time_ap_boot_spends_suspended_doesn_t_count_toward_its_timeout() {
    let mut booted = Started(
        Command::new(guest_binary::ap())
            .args(["boot", "--timeout", "10"])
            .env_clear()
            .env("HOME", home("suspended"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pid = booted.0.id();
    // `ap boot` confines itself just before the guest's first instruction,
    // so its timeout has begun by then.
    soon(|| (field(pid, "Seccomp").as_deref() == Some("2")).then_some(()));
    signal(pid, libc::SIGSTOP);
    soon(|| stopped(pid).then_some(()));
    // Longer than the timeout, which is what this test is about.
    thread::sleep(Duration::from_secs(12));
    signal(pid, libc::SIGCONT);

    let status = soon(|| booted.0.try_wait().unwrap());
    let (mut stdout, mut stderr) = (String::new(), String::new());
    let child = &mut booted.0;
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    fs::remove_dir_all(scratch("suspended")).unwrap();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(stdout, format!("{}\n", kernel::release()), "{stderr}");
}

/// What `found` finds, once it finds something. A guard against a hang
/// fails the test after a minute.
#[track_caller]
fn soon<T>(mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(value) = found() {
            return value;
        }
        assert!(Instant::now() < deadline, "still waiting");
        thread::sleep(Duration::from_millis(1));
    }
}

/// The value of `name` in the status of process `pid`.
fn field(pid: u32, name: &str) -> Option<String> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status.lines().find_map(|line| {
        let value = line.strip_prefix(name)?.strip_prefix(':')?;
        Some(value.trim().to_owned())
    })
}

/// Whether every thread of process `pid` is stopped.
fn stopped(pid: u32) -> bool {
    let tasks = fs::read_dir(format!("/proc/{pid}/task")).unwrap();
    tasks.flatten().all(|task| {
        let status = fs::read_to_string(task.path().join("status")).unwrap_or_default();
        status.lines().any(|line| line.starts_with("State:\tT"))
    })
}

fn signal(pid: u32, signal: i32) {
    // SAFETY: `kill` takes and returns plain integers. The child is unreaped,
    // so its id is still its own.
    assert_eq!(unsafe { libc::kill(pid as i32, signal) }, 0);
}
