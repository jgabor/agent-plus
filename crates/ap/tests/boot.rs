//! The arguments and refusals of `ap boot`, and what it does on a Mac. Nothing
//! here boots on Linux, because a test binary is GNU-linked there. Those boots
//! are in the package `t1`.

use ap::boot;
#[cfg(target_os = "macos")]
use ap::fetch;
#[cfg(target_os = "macos")]
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "macos")]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Stdio;
use std::process::{Command, Output};

fn ap(args: &[&str]) -> Output {
    run(Path::new(env!("CARGO_BIN_EXE_ap")), args)
}

fn run(program: &Path, args: &[&str]) -> Output {
    command(program).args(args).output().unwrap()
}

/// `HOME` points inside the build directory, so that nothing can touch the
/// owner's store.
fn command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("HOME", Path::new(env!("CARGO_TARGET_TMPDIR")));
    command
}

#[test]
fn bad_arguments_print_usage_and_exit_2() {
    for args in [
        &["boot", "--timeout"][..],
        &["boot", "--timeout", "soon"],
        &["boot", "--timeout", "-1"],
        &["boot", "--timeout", "1", "--timeout", "2"],
        &["boot", "--nope"],
        &["boot", "--nope", "1"],
        &["boot", "extra"],
    ] {
        let output = ap(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("usage"),
            "{args:?}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_dynamically_linked_ap_refuses_to_boot_and_exits_125() {
    for args in [&["boot"][..], &["boot", "--timeout", "30"]] {
        let output = ap(args);
        assert_eq!(output.status.code(), Some(125), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(
                "this ap is dynamically linked, so it can't run as the guest's init; \
                 build it with `--target x86_64-unknown-linux-musl`"
            ),
            "{stderr}"
        );
    }
}

/// The guest is Linux, so a Mac's `ap` gives it one built for it.
#[cfg(target_os = "macos")]
const EM_AARCH64: u16 = 183;

#[cfg(target_os = "macos")]
#[test]
fn a_mac_s_ap_has_a_static_arm64_ap_inside() {
    let guest = boot::unpack_guest(boot::GUEST).unwrap_or_else(|error| panic!("{error}"));
    assert!(boot::is_static(&guest));
    assert_eq!(guest[18..20], EM_AARCH64.to_le_bytes());
}

/// `unpack_guest` accepts a raw static arm64 ELF as well as a gzipped one,
/// rejects non-static or non-arm64 ELFs, and reports a missing guest with the
/// build step that supplies it.
#[cfg(target_os = "macos")]
#[test]
fn unpack_guest_accepts_a_raw_static_arm64_elf() {
    const PT_LOAD: u32 = 1;
    const PT_INTERP: u32 = 3;
    const EM_X86_64: u16 = 62;

    let mut arm64 = elf(&[PT_LOAD]);
    arm64[18..20].copy_from_slice(&EM_AARCH64.to_le_bytes());
    assert_eq!(boot::unpack_guest(&arm64).unwrap(), arm64);

    let mut dynamic = elf(&[PT_LOAD, PT_INTERP]);
    dynamic[18..20].copy_from_slice(&EM_AARCH64.to_le_bytes());
    let error = boot::unpack_guest(&dynamic).unwrap_err();
    assert_eq!(error.exit_code(), 125);
    assert!(
        error.to_string().contains("isn't a static aarch64"),
        "{error}"
    );

    let mut x86_64 = elf(&[PT_LOAD]);
    x86_64[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
    let error = boot::unpack_guest(&x86_64).unwrap_err();
    assert_eq!(error.exit_code(), 125);
    assert!(
        error.to_string().contains("isn't a static aarch64"),
        "{error}"
    );

    let error = boot::unpack_guest(&[]).unwrap_err();
    assert_eq!(error.exit_code(), 125);
    let message = error.to_string();
    for expected in ["`AP_GUEST`", "`aarch64-unknown-linux-musl`"] {
        assert!(message.contains(expected), "{message}");
    }
}

/// The workspace's target directory, which `CARGO_TARGET_DIR` can move.
fn target_dir(root: &Path, moved: Option<&OsStr>) -> PathBuf {
    let moved = moved.filter(|moved| !moved.is_empty());
    root.join(moved.unwrap_or_else(|| OsStr::new("target")))
}

#[test]
fn target_dir_follows_cargo_target_dir() {
    let root = Path::new("/workspace");
    assert_eq!(target_dir(root, None), Path::new("/workspace/target"));
    assert_eq!(
        target_dir(root, Some(OsStr::new(""))),
        Path::new("/workspace/target")
    );
    assert_eq!(
        target_dir(root, Some(OsStr::new("other-target"))),
        Path::new("/workspace/other-target")
    );
    assert_eq!(
        target_dir(root, Some(OsStr::new("/tmp/other-target"))),
        Path::new("/tmp/other-target")
    );
}

/// An `ap` built without `AP_GUEST` fails at boot before touching
/// Hypervisor.framework or fetching the kernel, and names the missing guest
/// build step.
#[cfg(target_os = "macos")]
#[test]
fn an_ap_without_a_guest_fails_before_hypervisor_or_fetch() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    let target =
        target_dir(root, env::var_os("CARGO_TARGET_DIR").as_deref()).join("t1-guest/no-guest");
    let status = Command::new(env!("CARGO"))
        .current_dir(root)
        .env_remove("AP_GUEST")
        .args([
            "build",
            "--quiet",
            "--locked",
            "--package",
            "ap",
            "--bin",
            "ap",
        ])
        .arg("--target-dir")
        .arg(&target)
        .status()
        .unwrap();
    assert!(status.success());

    let binary = target.join("debug/ap");
    let signed = Command::new("/usr/bin/codesign")
        .args(["--display", "--entitlements", "-", "--xml"])
        .arg(&binary)
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&signed.stdout).contains("com.apple.security.hypervisor"),
        "{signed:?}"
    );

    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("no-guest-home");
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();
    let output = Command::new(&binary)
        .env_clear()
        .env("HOME", &home)
        .args(["boot", "--timeout", "30"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    for expected in ["`AP_GUEST`", "`aarch64-unknown-linux-musl`"] {
        assert!(stderr.contains(expected), "{stderr}");
    }
    assert!(
        fs::read_dir(&home).unwrap().next().is_none(),
        "no-guest boot wrote into HOME: {:?}",
        fs::read_dir(&home)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>()
    );
}

/// macOS lets only a program with the entitlement start a VM.
#[cfg(target_os = "macos")]
#[test]
fn the_ap_that_a_test_starts_is_signed_with_the_entitlement() {
    let output = Command::new("/usr/bin/codesign")
        .args(["--display", "--entitlements", "-", "--xml"])
        .arg(env!("CARGO_BIN_EXE_ap"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let entitlements = String::from_utf8_lossy(&output.stdout);
    assert!(
        entitlements.contains("com.apple.security.hypervisor"),
        "{output:?}"
    );
}

// spec(Host requirements): | macOS 15 or newer on Apple Silicon | v0.1.0 | Hypervisor.framework, and an `ap` signed with its entitlement |
#[cfg(target_os = "macos")]
#[test]
fn a_signed_ap_boots_a_guest_on_a_mac() {
    let output = ap(&["boot", "--timeout", "60"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let release = String::from_utf8(output.stdout).unwrap();
    let pinned = format!("/kernel-arm64-{}/", release.trim_end());
    let url = fetch::kernel().url;
    assert!(url.contains(&pinned), "{url} isn't of {release}");
}

// spec(Host requirements): Without it, a command that starts a VM fails, and the error names the entitlement, and `codesign` as the program that adds it.
#[cfg(target_os = "macos")]
#[test]
fn an_ap_without_the_entitlement_says_what_adds_it() {
    let copy = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ap-without-entitlement");
    // macOS kills a program whose file changed since it last ran, so each run
    // makes a new one.
    let _ = fs::remove_file(&copy);
    fs::copy(env!("CARGO_BIN_EXE_ap"), &copy).unwrap();
    let signed = Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(&copy)
        .output()
        .unwrap();
    assert!(signed.status.success(), "{signed:?}");
    let output = run(&copy, &["boot"]);
    assert_eq!(output.status.code(), Some(125), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    for name in ["`com.apple.security.hypervisor`", "`codesign`"] {
        assert!(stderr.contains(name), "{stderr}");
    }
}

/// The guest's own `ap api` waits for a client that never comes.
#[cfg(target_os = "macos")]
#[test]
fn a_guest_that_hangs_on_a_mac_is_stopped_at_the_timeout() {
    let child = command(Path::new(env!("CARGO_BIN_EXE_ap")))
        .args(["boot", "--timeout", "5", "--", "ap", "api"])
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let group = child.id() as i32;
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(124), "{output:?}");
    let socket = String::from_utf8_lossy(&output.stdout);
    assert!(socket.contains("ap-api.sock"), "{output:?}");
    // SAFETY: `kill` takes plain integers, and signal 0 only asks whether the
    // group still has a process.
    assert_eq!(unsafe { libc::kill(-group, 0) }, -1, "a process stays");
}

#[test]
fn only_pid_1_called_slash_init_is_the_init() {
    let init = OsStr::new("/init");
    assert!(boot::is_init(1, Some(init)));
    assert!(!boot::is_init(2, Some(init)));
    assert!(!boot::is_init(1, Some(OsStr::new("ap"))));
    assert!(!boot::is_init(1, Some(OsStr::new("/usr/bin/ap"))));
    assert!(!boot::is_init(1, None));
}

/// An ELF file holding these program header types.
fn elf(kinds: &[u32]) -> Vec<u8> {
    const HEADERS_AT: usize = 64;
    const HEADER_SIZE: usize = 56;
    let mut file = vec![0; HEADERS_AT + kinds.len() * HEADER_SIZE];
    file[..4].copy_from_slice(b"\x7fELF");
    file[32..40].copy_from_slice(&(HEADERS_AT as u64).to_le_bytes());
    file[54..56].copy_from_slice(&(HEADER_SIZE as u16).to_le_bytes());
    file[56..58].copy_from_slice(&(kinds.len() as u16).to_le_bytes());
    for (index, kind) in kinds.iter().enumerate() {
        let at = HEADERS_AT + index * HEADER_SIZE;
        file[at..at + 4].copy_from_slice(&kind.to_le_bytes());
    }
    file
}

#[test]
fn a_program_is_static_unless_it_names_a_loader() {
    const PT_LOAD: u32 = 1;
    const PT_INTERP: u32 = 3;
    assert!(boot::is_static(&elf(&[PT_LOAD, PT_LOAD])));
    assert!(!boot::is_static(&elf(&[PT_LOAD, PT_INTERP])));
}

#[test]
fn the_gnu_linked_test_build_is_not_static() {
    let file = std::fs::read(env!("CARGO_BIN_EXE_ap")).unwrap();
    assert!(!boot::is_static(&file));
}

#[test]
fn what_cannot_be_read_as_elf_is_not_static() {
    assert!(!boot::is_static(b""));
    assert!(!boot::is_static(b"#!/bin/sh\n"));
    let mut cut_short = elf(&[1]);
    cut_short.truncate(70);
    assert!(!boot::is_static(&cut_short));
    let mut far_away = elf(&[1]);
    far_away[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(!boot::is_static(&far_away));
    // Headers too small to hold a type and its place can't be read.
    let mut too_small = elf(&[1]);
    too_small[54..56].copy_from_slice(&8u16.to_le_bytes());
    assert!(!boot::is_static(&too_small));
}

#[test]
fn a_kvm_device_that_cannot_be_opened_is_refused_with_status_125() {
    let missing = Path::new(env!("CARGO_TARGET_TMPDIR")).join("no-such-kvm");
    let error = boot::check_kvm(&missing).unwrap_err();
    assert_eq!(error.exit_code(), 125);
    assert!(error.to_string().contains("/dev/kvm"), "{error}");
}

// spec(Host requirements): | Linux x86_64 | v0.1.0 | Read and write access to `/dev/kvm` |
#[test]
fn a_kvm_device_needs_read_and_write_access() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("kvm-access");
    fs::create_dir_all(&root).unwrap();
    // A directory opens for reading, whoever the user is, and never for
    // writing.
    fs::File::open(&root).unwrap();
    let error = boot::check_kvm(&root).unwrap_err();
    assert_eq!(error.exit_code(), 125);
    let device = root.join("device");
    let _ = fs::remove_file(&device);
    fs::write(&device, "").unwrap();
    boot::check_kvm(&device).unwrap();
    // Root can read a file that lets no one read it.
    fs::set_permissions(&device, fs::Permissions::from_mode(0o200)).unwrap();
    let readable = fs::File::open(&device).is_ok();
    assert_eq!(boot::check_kvm(&device).is_ok(), readable);
}

#[test]
fn a_timeout_exits_124_and_nothing_else_does() {
    assert_eq!(boot::Error::TimedOut.exit_code(), 124);
    assert_eq!(boot::Error::DynamicallyLinked.exit_code(), 125);
    assert_eq!(boot::Error::Failed(String::new()).exit_code(), 125);
}

#[test]
fn a_command_needs_something_after_the_separator() {
    for args in [&["boot", "--"][..], &["boot", "--timeout", "1", "--"]] {
        let output = ap(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_command_is_accepted_with_or_without_a_timeout() {
    for args in [
        &["boot", "--", "ap", "--version"][..],
        &["boot", "--timeout", "30", "--", "ap", "--timeout"],
    ] {
        let output = ap(args);
        assert_eq!(output.status.code(), Some(125), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("dynamically linked"), "{stderr}");
    }
}
