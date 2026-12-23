//! A program with an ad hoc signature and the Hypervisor entitlement starts a
//! VM, with no Apple account. This is the only test in its binary, because a
//! process can have only one VM.
//!
//! Cargo doesn't sign it with the entitlement, and without it the test skips.
//! To run it, sign the binary that `cargo test --package vmm --test hypervisor
//! --no-run` names, and start it:
//!
//! ```sh
//! codesign --force --sign - --entitlements crates/ap/ap.entitlements <binary>
//! ```

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::cell::UnsafeCell;
use std::env;
use std::io::{self, Write};
use std::process::Command;
use std::ptr;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use applevisor_sys::*;

/// Where the guest finds its interrupt controller and its memory.
const DISTRIBUTOR: hv_ipa_t = 0x0800_0000;
const REDISTRIBUTORS: hv_ipa_t = 0x1000_0000;
const MEMORY: hv_ipa_t = 0x4000_0000;

/// The distributor's peripheral ID register, whose bits 4 to 7 hold the
/// version of the interrupt controller's architecture.
const PIDR2: hv_ipa_t = hv_gic_distributor_reg_t::PIDR2 as hv_ipa_t;

/// Where the guest's number is in its memory. Its answer comes 8 bytes later.
const NUMBER: usize = 0x100;

/// Reads the register at `x0`, adds 2 to the number at `x3`, and writes the
/// sum after it.
const PROGRAM: [u32; 5] = [
    0xb940_0001, // ldr w1, [x0]
    0xf940_0062, // ldr x2, [x3]
    0x9100_0842, // add x2, x2, #2
    0xf900_0462, // str x2, [x3, #8]
    0xd400_00e2, // hvc #7
];

/// EL1 with its own stack pointer, and every interrupt masked.
const EL1H_MASKED: u64 = 0x3c5;

/// The syndrome of `hvc #7`: its exception class, a 32-bit instruction, and
/// its operand.
const HVC_7: u64 = 0x16 << 26 | 1 << 25 | 7;

/// How long the guest may take, which is far more than it needs.
const LIMIT: Duration = Duration::from_secs(10);

/// One page, which the framework maps only when it is aligned to its size.
#[repr(C, align(16384))]
struct Page(UnsafeCell<[u8; PAGE_SIZE]>);

impl Page {
    fn at(&self, offset: usize) -> *mut u64 {
        self.0.get().cast::<u8>().wrapping_add(offset).cast()
    }
}

fn ok(call: &str, result: hv_return_t) {
    assert_eq!(result, 0, "{call} failed with {result:#x}");
}

/// Whether this program's signature has the Hypervisor entitlement. It asks
/// the signature and not the framework, so that a signed program that can't
/// start a VM fails the test.
fn entitled() -> bool {
    let output = Command::new("/usr/bin/codesign")
        .args(["--display", "--entitlements", "-", "--xml"])
        .arg(env::current_exe().unwrap())
        .output()
        .unwrap();
    // Every arm64 program has some signature, so a failure isn't an answer.
    assert!(output.status.success(), "codesign failed: {output:?}");
    String::from_utf8_lossy(&output.stdout).contains("com.apple.security.hypervisor")
}

#[test]
fn an_ad_hoc_signed_program_starts_a_vm() {
    if !entitled() {
        // Written past the test harness, which hides what a passing test
        // prints.
        writeln!(
            io::stderr(),
            "skipped: this test isn't signed with crates/ap/ap.entitlements, so macOS lets it start no VM"
        )
        .unwrap();
        return;
    }

    let page = Box::new(Page(UnsafeCell::new([0; PAGE_SIZE])));
    // SAFETY: the program and the number fit in the page, are aligned, and
    // nothing else uses the page yet.
    unsafe {
        page.at(0).cast::<[u32; 5]>().write(PROGRAM);
        page.at(NUMBER).write(40);
    }

    // SAFETY: a null configuration asks for the default one.
    ok("hv_vm_create", unsafe { hv_vm_create(ptr::null_mut()) });

    // SAFETY: the VM exists and has no vCPU yet, and `config` is released once.
    unsafe {
        let config = hv_gic_config_create();
        ok(
            "hv_gic_config_set_distributor_base",
            hv_gic_config_set_distributor_base(config, DISTRIBUTOR),
        );
        ok(
            "hv_gic_config_set_redistributor_base",
            hv_gic_config_set_redistributor_base(config, REDISTRIBUTORS),
        );
        ok("hv_gic_create", hv_gic_create(config));
        os_release(config);
    }

    // SAFETY: the page is aligned, and no vCPU runs after it is freed, even
    // when the test panics.
    ok("hv_vm_map", unsafe {
        hv_vm_map(
            page.0.get().cast(),
            MEMORY,
            PAGE_SIZE,
            HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC,
        )
    });

    let mut vcpu = 0;
    let mut exit = ptr::null();
    // SAFETY: both pointers are to locals, and a null configuration asks for
    // the default one.
    ok("hv_vcpu_create", unsafe {
        hv_vcpu_create(&mut vcpu, &mut exit, ptr::null_mut())
    });
    // SAFETY: this thread made the vCPU.
    unsafe {
        // The interrupt controller finds a vCPU by its affinity.
        ok(
            "hv_vcpu_set_sys_reg",
            hv_vcpu_set_sys_reg(vcpu, hv_sys_reg_t::MPIDR_EL1, 0),
        );
        for (register, value) in [
            (hv_reg_t::X0, DISTRIBUTOR + PIDR2),
            (hv_reg_t::X3, MEMORY + NUMBER as u64),
            (hv_reg_t::PC, MEMORY),
            (hv_reg_t::CPSR, EL1H_MASKED),
        ] {
            ok("hv_vcpu_set_reg", hv_vcpu_set_reg(vcpu, register, value));
        }
    }

    let (done, waiting) = mpsc::channel::<()>();
    thread::scope(|scope| {
        scope.spawn(move || {
            if waiting.recv_timeout(LIMIT) == Err(RecvTimeoutError::Timeout) {
                // SAFETY: the vCPU lives until this thread ends.
                ok("hv_vcpus_exit", unsafe { hv_vcpus_exit(&vcpu, 1) });
            }
        });
        // SAFETY: this thread made the vCPU.
        ok("hv_vcpu_run", unsafe { hv_vcpu_run(vcpu) });
        drop(done);
    });

    // SAFETY: the vCPU stopped, so nothing writes `exit` or the page, and
    // `exit` lives as long as the vCPU.
    let (exit, answer) = unsafe { (*exit, page.at(NUMBER + 8).read_volatile()) };
    assert_eq!(exit.reason, hv_exit_reason_t::EXCEPTION, "{exit:x?}");
    assert_eq!(exit.exception.syndrome, HVC_7, "{exit:x?}");
    assert_eq!(answer, 42);

    let mut version = 0;
    // SAFETY: this thread made the vCPU, and destroys it and then its VM once.
    unsafe {
        ok(
            "hv_vcpu_get_reg",
            hv_vcpu_get_reg(vcpu, hv_reg_t::X1, &mut version),
        );
        ok("hv_vcpu_destroy", hv_vcpu_destroy(vcpu));
        ok("hv_vm_destroy", hv_vm_destroy());
    }
    assert_eq!(version >> 4 & 0xf, 3, "the guest sees no GICv3");
}
