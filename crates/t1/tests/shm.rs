//! POSIX shared memory and named semaphores in the guest, running as `agent`,
//! and sharing the 256 MiB writable memory limit with `/tmp` and the root.
//!
//! Its tests build guest programs with cargo, which reads the workspace.
//! Reads the whole tree.

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use t1::scratch::{Run, Scratch};
use t1::{guest_binary, os};

/// A guard against a hang, far past the seconds a minimal `ap run` takes.
const TIMEOUT: Duration = Duration::from_secs(120);

// spec(Run): The guest mounts `/dev/shm` for POSIX shared memory and named semaphores, sharing that 256 MiB limit.
#[test]
fn agent_uses_posix_shared_memory_and_named_semaphores_within_the_shared_limit() {
    let scratch = Scratch::new(env!("CARGO_TARGET_TMPDIR"), "shm", os::put, TIMEOUT);
    let probe_dir = scratch.root.join("probe");
    fs::create_dir_all(&probe_dir).unwrap();
    let probe = probe_dir.join("shm-probe");
    fs::copy(guest_binary::build("shm-probe"), &probe).unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o755)).unwrap();

    scratch.build(
        "shm",
        &format!(
            "AGENT claude:0.0.0\nOS minimal\nNETWORK -\n\
             ENV FAKE_HARNESS_SLEEP 300\nSHARE {} /probe ro\n",
            probe_dir.display()
        ),
    );

    let mut command = scratch.command(&["run", "shm", "-p", "Check shared memory."]);
    let Run {
        process: mut run,
        name,
        ..
    } = Run::start(&scratch, &mut command);

    let user = scratch.ap(&["exec", &name, "id", "-un"]);
    assert_eq!(user.status.code(), Some(0), "{user:?}");
    assert_eq!(String::from_utf8_lossy(&user.stdout), "agent\n");

    let output = scratch.ap(&["exec", &name, "/probe/shm-probe"]);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let _ = run.0.wait();

    let seen: BTreeMap<String, String> = stdout
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();

    let euid: u32 = seen["euid"].parse().unwrap();
    assert_ne!(euid, 0, "probe ran as root: {seen:?}");
    assert_eq!(seen["shm_fstype"], "tmpfs", "{seen:?}");
    assert_eq!(seen["shm_mode"], "1777", "{seen:?}");
    assert_eq!(seen["shm_mounts"], "1", "{seen:?}");
    assert_eq!(seen["shm_mount_fstype"], "tmpfs", "{seen:?}");
    let options: Vec<&str> = seen["shm_options"].split(',').collect();
    assert!(options.contains(&"nosuid"), "{seen:?}");
    assert!(options.contains(&"nodev"), "{seen:?}");
    assert_eq!(seen["shm"], "ok", "{seen:?}");
    assert_eq!(seen["sem"], "ok", "{seen:?}");

    assert_eq!(seen["shm_fill"], "96", "{seen:?}");
    assert_eq!(seen["shm_fill_error"], "none", "{seen:?}");
    assert_eq!(seen["tmp_fill"], "96", "{seen:?}");
    assert_eq!(seen["tmp_fill_error"], "none", "{seen:?}");
    let home: usize = seen["home_fill"].parse().unwrap();
    assert!((58..=64).contains(&home), "{seen:?}");
    assert_eq!(
        seen["home_fill_error"], "No space left on device (os error 28)",
        "{seen:?}"
    );
    assert_eq!(seen["shm_after"], "0", "{seen:?}");
    assert_eq!(
        seen["shm_after_error"], "No space left on device (os error 28)",
        "{seen:?}"
    );
    assert_eq!(seen["tmp_after"], "0", "{seen:?}");
    assert_eq!(
        seen["tmp_after_error"], "No space left on device (os error 28)",
        "{seen:?}"
    );
}
