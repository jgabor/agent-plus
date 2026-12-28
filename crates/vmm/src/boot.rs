//! Loads the guest's kernel, tells it of its machine, and starts the vCPU in
//! it. What a kernel is, and how it learns of its machine, depend on the
//! guest's architecture, so each has a module, and the VMM has the one of the
//! guests that its hypervisor runs.

#[cfg(any(target_os = "macos", test))]
mod arm64;
#[cfg(target_os = "linux")]
mod x86_64;

#[cfg(target_os = "macos")]
pub use arm64::*;
#[cfg(target_os = "linux")]
pub use x86_64::*;

use crate::{GuestMemory, OutOfBounds};
use std::fmt;

/// How many interrupt lines the kernel has. On x86_64 they are the ones the
/// MP table routes, which are the pins of KVM's IOAPIC. Without the table, a
/// kernel without ACPI uses the legacy PIC, whose lines end at 15. An arm64
/// guest could have more, and has as many, so that a run takes as many
/// devices on every host.
pub const LINES: u8 = 24;

/// `COMMAND_LINE_SIZE` on x86 and on arm64, which counts the final NUL.
const COMMAND_LINE_SIZE: usize = 2048;
const PAGE_SIZE: u64 = 4096;

/// Why a kernel can't be loaded.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The file isn't a well-formed kernel that this VMM can enter.
    Malformed(&'static str),
    /// The command line is too long, or holds a NUL.
    CommandLine,
    /// Part of the kernel or its boot data doesn't fit in guest memory.
    Memory(OutOfBounds),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(reason) => write!(f, "not a bootable kernel: {reason}"),
            Self::CommandLine => write!(f, "the kernel command line is not valid"),
            Self::Memory(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<OutOfBounds> for Error {
    fn from(error: OutOfBounds) -> Self {
        Self::Memory(error)
    }
}

/// A virtio device on the bus, for the kernel to probe: the address of its
/// 4 KiB of registers, and the interrupt line it raises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device {
    pub address: u64,
    pub line: u32,
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    let mut value = [0; 4];
    value.copy_from_slice(&bytes[offset..offset + 4]);
    u32::from_le_bytes(value)
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    let mut value = [0; 8];
    value.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(value)
}

/// Refuses a command line that the kernel would cut short.
fn check_command_line(line: &str) -> Result<(), Error> {
    match line.len() < COMMAND_LINE_SIZE && !line.contains('\0') {
        true => Ok(()),
        false => Err(Error::CommandLine),
    }
}

/// Puts an initramfs at the top of the memory the guest boots with, clear of
/// the kernel, which ends at `kernel_end`, and returns its address.
fn write_initramfs(memory: &GuestMemory, kernel_end: u64, image: &[u8]) -> Result<u64, Error> {
    let too_large = OutOfBounds {
        address: kernel_end,
        len: image.len(),
    };
    let address = (memory.boot_size() as u64)
        .checked_sub(image.len() as u64)
        .map(|start| start & !(PAGE_SIZE - 1))
        .filter(|start| *start >= kernel_end)
        .ok_or(too_large)?;
    memory.write(address, image)?;
    Ok(address)
}
