//! The virtual machine monitor: KVM through hand-declared ioctls, with no
//! dependencies.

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

pub use kvm::{Dtable, Interrupt, Ports, Regs, Segment, Sregs, Stop, Vcpu, Vm, Waker};
pub use memory::{GuestMemory, OutOfBounds};
