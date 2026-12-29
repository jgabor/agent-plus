//! Boots the pinned kernel to a static init in an in-memory initramfs.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use t1::{guest_binary, kernel};
use vmm::initramfs::{self, Entry};
use vmm::serial::Serial;
use vmm::{GuestMemory, Stop, Vm, boot};

const MEMORY: usize = 256 << 20;
const TIMEOUT: Duration = Duration::from_secs(30);
/// What the init logs before its clock's milliseconds since 1970.
const MARKER: &str = "test-init reached at ";
/// The end of the VM alone could be a crash. The kernel prints this first.
const CLEAN_RESTART: &str = "reboot: Restarting system";

/// Boots `test-init` until it powers off, and returns what the guest printed.
fn boot_test_init() -> String {
    let _vm = t1::one_vm();
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::build("test-init")).unwrap();
    let initramfs = initramfs::build(&[Entry::File {
        path: "init",
        mode: 0o755,
        contents: &init,
    }])
    .unwrap();

    let vm = Vm::new(GuestMemory::new(MEMORY).unwrap()).unwrap();
    vm.add_interrupt_controllers().unwrap();
    let entry = boot::load(vm.memory(), &image, "", &[]).unwrap();
    boot::load_initramfs(vm.memory(), &entry, &initramfs).unwrap();
    let mut vcpu = vm.create_vcpu().unwrap();
    vm.expose_cpu_features(&vcpu).unwrap();
    boot::enter(&vcpu, &entry).unwrap();

    let mut serial = Serial::new();
    let stop = vcpu.run(TIMEOUT, &mut serial, &mut ()).unwrap();

    let output = String::from_utf8_lossy(serial.output()).into_owned();
    assert!(
        output.contains(MARKER),
        "stopped with {stop:?} and printed:\n{output}"
    );
    assert_eq!(stop, Stop::Shutdown, "printed:\n{output}");
    output
}

#[test]
fn the_kernel_runs_init_from_the_initramfs_and_powers_off() {
    let output = boot_test_init();
    assert!(output.contains(CLEAN_RESTART), "printed:\n{output}");
}

#[test]
fn a_guest_starts_with_the_host_s_time() {
    // The guest reads its clock between these two reads of the host's, so a
    // slow machine only widens the window.
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let before = now();
    let output = boot_test_init();
    let after = now();
    let (_, shown) = output.split_once(MARKER).unwrap();
    let millis = shown.split_whitespace().next().unwrap().parse().unwrap();
    let guest = Duration::from_millis(millis);
    let second = Duration::from_secs(1);
    assert!(
        before - second <= guest && guest <= after + second,
        "the guest's clock showed {guest:?} since 1970, and the host's {before:?} to {after:?}"
    );
}
