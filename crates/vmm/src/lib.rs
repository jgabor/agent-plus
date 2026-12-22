//! The virtual machine monitor: KVM through hand-declared ioctls, with no
//! dependencies.
//!
//! The hypervisor and the guest's architecture show only in `kvm`, which runs
//! the vCPU, in [`boot`], which loads a kernel and starts the vCPU in it, in
//! how [`serial`]'s registers are reached, and in [`confine`], which allows
//! the hypervisor's calls. A host with another hypervisor gets modules of its
//! own that give the same names. The devices, and what boots a guest, are the
//! same on each.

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

mod kvm;
mod memory;
mod sys;

pub use kvm::{Interrupt, Vcpu, Vm, Waker};
pub use memory::{GuestMemory, OutOfBounds};

use std::io;

/// Fails on a host whose hypervisor and filter the VMM doesn't have yet, which
/// is every one but Linux x86_64.
pub fn supported() -> io::Result<()> {
    match cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        true => Ok(()),
        false => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ap can't run a guest on this host yet, only on Linux x86_64",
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
    /// hypervisor's own for it, such as one of KVM's `KVM_EXIT_*`.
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
