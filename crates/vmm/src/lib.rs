//! The virtual machine monitor: on KVM on Linux, and on Hypervisor.framework on
//! macOS.
//!
//! The hypervisor and the guest's architecture show only in `kvm` and `hvf`,
//! which run the vCPU, in [`boot`], which loads a kernel and starts the vCPU
//! in it, in how [`serial`]'s registers are reached, and in [`confine`], which
//! uses what the host has to confine a process. A host with another hypervisor
//! gets modules of its own that give the same names. The devices, and what
//! boots a guest, are the same on each.

pub mod block;
pub mod boot;
pub mod confine;
pub mod deadline;
pub mod fs;
pub mod gpu;
pub mod initramfs;
pub mod input;
pub mod net;
pub mod serial;
pub mod virtio;
pub mod vsock;

#[cfg(target_os = "macos")]
mod hvf;
#[cfg(target_os = "linux")]
mod kvm;
mod memory;
mod run;
mod sys;

#[cfg(target_os = "macos")]
use hvf as hypervisor;
#[cfg(target_os = "linux")]
use kvm as hypervisor;

pub use hypervisor::{Interrupt, Vcpu, Vm};
pub use memory::{GuestMemory, OutOfBounds};
pub use run::Waker;

use std::io;

/// Fails on a host whose hypervisor the VMM doesn't have yet, which is every
/// one but Linux x86_64 and macOS on Apple Silicon.
pub fn supported() -> io::Result<()> {
    match cfg!(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    )) {
        true => Ok(()),
        false => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ap can't run a guest on this host yet, only on Linux x86_64 and on \
             macOS on Apple Silicon",
        )),
    }
}

/// Why a vCPU stopped running.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    /// The guest halted, with no interrupt controller to wake it.
    Halted,
    /// The guest ended its VM: it powered off, restarted, or crashed.
    Shutdown,
    /// The timeout passed first.
    TimedOut,
    /// The guest did something the VMM doesn't handle. The number is the
    /// hypervisor's own for it: one of KVM's `KVM_EXIT_*`, or on a Mac, the
    /// syndrome of the guest's exception, or the framework's exit reason.
    Unhandled(u32),
}

/// The devices at the physical addresses outside the guest's RAM. All of it
/// runs on the vCPU's thread, during the guest's exits.
pub trait Bus {
    /// The guest wrote `data` to `address`. With no device there, the write
    /// goes nowhere.
    fn mmio_write(&mut self, _address: u64, _data: &[u8]) {}
    /// The guest reads `data` from `address`. An empty bus reads as all ones,
    /// and Linux probes such addresses.
    fn mmio_read(&mut self, _address: u64, data: &mut [u8]) {
        data.fill(0xff);
    }
    /// A [`Waker`] woke the vCPU. It runs between the guest's exits, so it can
    /// do what the guest's own accesses do.
    fn woken(&mut self) {}
}

/// A bus with no devices.
impl Bus for () {}
