//! Boots the pinned kernel, and checks in the guest that it has what a run
//! mounts and drives, what a harness needs to start and to sandbox its
//! commands, and the transport for shares.
//!
//! Its tests build guest programs with cargo, which reads the workspace.
//! Reads the whole tree.

#![cfg(target_os = "linux")]

use std::fs;
use std::time::Duration;
use t1::scratch::{Run, Scratch};
use t1::{guest_binary, kernel, os};
use vmm::initramfs::{self, Entry};
use vmm::serial::Serial;
use vmm::{GuestMemory, Stop, Vm, boot};

const MEMORY: usize = 256 << 20;
const TIMEOUT: Duration = Duration::from_secs(30);
/// A guard against a hang, far past the seconds a minimal `ap run` takes.
const RUN_TIMEOUT: Duration = Duration::from_secs(120);
const COMMAND_LINE: &str = "console=ttyS0 reboot=t";
const NEEDED: [&str; 13] = [
    "erofs",
    "overlay",
    "tmpfs",
    "devpts",
    "virtio_blk",
    "unix",
    "fuse",
    "virtiofs",
    "user_ns",
    "pid_ns",
    "ipc_ns",
    "net_ns",
    "seccomp_filter",
];

// spec(MODE under Codex): Every Codex mode except `full` relies on Codex's own sandbox, so the guest kernel has to support that sandbox.
#[test]
fn the_guest_kernel_has_what_runs_shares_and_harnesses_need() {
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::build("features-init")).unwrap();
    let initramfs = initramfs::build(&[Entry::File {
        path: "init",
        mode: 0o755,
        contents: &init,
    }])
    .unwrap();

    let vm = Vm::new(GuestMemory::new(MEMORY).unwrap()).unwrap();
    vm.add_interrupt_controllers().unwrap();
    let entry = boot::load(vm.memory(), &image, COMMAND_LINE).unwrap();
    boot::load_initramfs(vm.memory(), &entry, &initramfs).unwrap();
    let mut vcpu = vm.create_vcpu().unwrap();
    vm.expose_cpu_features(&vcpu).unwrap();
    boot::enter(&vcpu, &entry).unwrap();

    let mut serial = Serial::new();
    let stop = vcpu.run_ports(TIMEOUT, &mut serial).unwrap();

    let output = String::from_utf8_lossy(serial.output());
    assert_eq!(stop, Stop::Shutdown, "printed:\n{output}");
    let report = output
        .lines()
        .find_map(|line| line.split_once("features: ").map(|(_, report)| report))
        .unwrap_or_else(|| panic!("no report, printed:\n{output}"));
    let offered: Vec<&str> = report.split(' ').collect();
    assert_eq!(offered.last(), Some(&"end"), "printed:\n{output}");
    let missing: Vec<&str> = NEEDED
        .into_iter()
        .filter(|name| !offered.contains(name))
        .collect();
    assert!(missing.is_empty(), "missing {missing:?} from: {report}");
}

#[test]
fn agent_can_unshare_user_and_uts_namespaces() {
    let scratch = Scratch::new(env!("CARGO_TARGET_TMPDIR"), "uts-ns", os::put, RUN_TIMEOUT);
    scratch.build(
        "uts",
        "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_SLEEP 300\n",
    );

    let mut command = scratch.command(&["run", "uts", "-p", "Check UTS namespace."]);
    let Run {
        process: mut run,
        name,
        ..
    } = Run::start(&scratch, &mut command);

    let user = scratch.ap(&["exec", &name, "id", "-un"]);
    let unshare = scratch.ap(&["exec", &name, "unshare", "--user", "--uts", "true"]);

    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let _ = run.0.wait();

    assert_eq!(user.status.code(), Some(0), "{user:?}");
    assert_eq!(String::from_utf8_lossy(&user.stdout), "agent\n");
    assert_eq!(
        unshare.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&unshare.stdout),
        String::from_utf8_lossy(&unshare.stderr)
    );
}
