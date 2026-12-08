//! Boots the pinned kernel on real KVM.

#![cfg(target_os = "linux")]

use std::fs;
use std::mem;
use std::time::Duration;
use vmm::serial::Serial;
use vmm::{GuestMemory, Vm, boot};

const MEMORY: usize = 256 << 20;
const TIMEOUT: Duration = Duration::from_secs(30);
/// With no init to run the kernel panics, and `panic=-1` ends the VM at once
/// instead of leaving it to the timeout.
const COMMAND_LINE: &str = "console=ttyS0 panic=-1 reboot=t";

/// Boots the kernel until it panics, and returns what it printed.
fn boot() -> String {
    let image = fs::read(t1::kernel::vmlinux()).unwrap();

    let vm = Vm::new(GuestMemory::new(MEMORY).unwrap()).unwrap();
    vm.add_interrupt_controllers().unwrap();
    let entry = boot::load(vm.memory(), &image, COMMAND_LINE).unwrap();
    let mut vcpu = vm.create_vcpu().unwrap();
    vm.expose_cpu_features(&vcpu).unwrap();
    boot::enter(&vcpu, &entry).unwrap();

    let mut serial = Serial::new();
    let stop = vcpu.run_ports(TIMEOUT, &mut serial).unwrap();
    let output = String::from_utf8_lossy(serial.output());
    format!("stopped with {stop:?} and printed:\n{output}")
}

/// Moves this thread to the last CPU it may run on. KVM reads the CPUID of
/// the host CPU that asks, and CPU 0's APIC ID is 0, the same as the vCPU's.
fn leave_cpu_0() {
    // SAFETY: a `cpu_set_t` of zeros is an empty set.
    let mut set: libc::cpu_set_t = unsafe { mem::zeroed() };
    let size = mem::size_of::<libc::cpu_set_t>();
    // SAFETY: `set` is `size` bytes long.
    assert_eq!(unsafe { libc::sched_getaffinity(0, size, &mut set) }, 0);
    let last = (0..libc::CPU_SETSIZE as usize)
        .rev()
        // SAFETY: every index is below `CPU_SETSIZE`.
        .find(|&cpu| unsafe { libc::CPU_ISSET(cpu, &set) })
        .unwrap();
    assert_ne!(last, 0, "this check needs a CPU other than CPU 0");
    // SAFETY: `last` is below `CPU_SETSIZE`.
    unsafe {
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(last, &mut set);
    }
    // SAFETY: `set` is `size` bytes long.
    assert_eq!(unsafe { libc::sched_setaffinity(0, size, &set) }, 0);
}

#[test]
fn the_pinned_kernel_prints_its_banner_on_the_serial_port() {
    let output = boot();
    let banner = format!("Linux version {}", t1::kernel::release());
    assert!(output.contains(&banner), "{output}");
}

#[test]
fn the_guest_finds_its_own_apic_id_in_cpuid() {
    leave_cpu_0();
    let output = boot();
    assert!(output.contains("Linux version"), "{output}");
    assert!(!output.contains("APIC ID mismatch"), "{output}");
}
