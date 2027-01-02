//! The C library calls the VMM needs, declared by hand.

use std::ffi::{c_int, c_ulong, c_void};
use std::io;
#[cfg(target_os = "macos")]
use std::os::fd::RawFd;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr;
use std::time::Duration;

const PROT_READ: c_int = 1;
const PROT_WRITE: c_int = 2;
const MAP_SHARED: c_int = 1;
const MAP_PRIVATE: c_int = 2;
#[cfg(target_os = "linux")]
const MAP_ANONYMOUS: c_int = 0x20;
/// So that the device tests, which need only memory, run on macOS too.
#[cfg(target_os = "macos")]
const MAP_ANONYMOUS: c_int = 0x1000;

#[cfg(target_os = "linux")]
const SOL_SOCKET: c_int = 1;
#[cfg(target_os = "linux")]
pub const SO_RCVTIMEO: c_int = 20;
#[cfg(target_os = "linux")]
pub const SO_SNDTIMEO: c_int = 21;
#[cfg(all(test, target_os = "linux"))]
pub const SO_SNDBUF: c_int = 7;
/// So that the device tests that need only a socket run on macOS too.
#[cfg(target_os = "macos")]
const SOL_SOCKET: c_int = 0xffff;
#[cfg(target_os = "macos")]
pub const SO_RCVTIMEO: c_int = 0x1006;
#[cfg(target_os = "macos")]
pub const SO_SNDTIMEO: c_int = 0x1005;
#[cfg(all(test, target_os = "macos"))]
pub const SO_SNDBUF: c_int = 0x1001;

/// `sigset_t`, which is 128 bytes on both glibc and musl.
#[cfg(target_os = "linux")]
pub type SignalSet = [u64; 16];
#[cfg(target_os = "linux")]
pub const EMPTY_SIGNAL_SET: SignalSet = [0; 16];
#[cfg(target_os = "linux")]
pub const SIG_UNBLOCK: c_int = 1;
#[cfg(target_os = "linux")]
pub const SIG_SETMASK: c_int = 2;

// The requests that a running guest needs of KVM, which `confine` allows.
/// _IOW(0xAE, 0x61, struct kvm_irq_level)
pub const KVM_IRQ_LINE: c_ulong = 0x4008_AE61;
/// _IO(0xAE, 0x80)
pub const KVM_RUN: c_ulong = 0xAE80;

/// The value of `SIG_ERR`.
#[cfg(target_os = "linux")]
pub const SIGNAL_FAILED: usize = usize::MAX;
/// The value of `SIG_IGN`.
pub const SIG_IGN: usize = 1;
pub const SIGPIPE: c_int = 13;

unsafe extern "C" {
    fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, length: usize) -> c_int;
    /// Takes a handler's address, or `SIG_IGN`.
    pub fn signal(signum: c_int, handler: usize) -> usize;
    pub fn _exit(status: c_int) -> !;
    fn setsockopt(fd: c_int, level: c_int, name: c_int, value: *const c_void, len: u32) -> c_int;
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn getpeername(fd: c_int, address: *mut c_void, len: *mut u32) -> c_int;
}

/// Whether `socket` is connected, so that its other end is still open.
#[cfg(target_os = "macos")]
pub fn connected(socket: RawFd) -> bool {
    // Room for the longest address, a `struct sockaddr_storage`.
    let mut address = [0_u64; 16];
    let mut len = size_of_val(&address) as u32;
    // SAFETY: the call writes at most `len` bytes to `address`.
    unsafe { getpeername(socket, address.as_mut_ptr().cast(), &raw mut len) == 0 }
}

// What only KVM needs.
#[cfg(target_os = "linux")]
unsafe extern "C" {
    pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    pub fn pthread_sigmask(how: c_int, set: *const SignalSet, old: *mut SignalSet) -> c_int;
    pub fn pthread_self() -> usize;
    pub fn pthread_kill(thread: usize, signum: c_int) -> c_int;
}

// What only an arm64 guest's device tree needs.
#[cfg(any(target_os = "macos", test))]
unsafe extern "C" {
    fn getentropy(buffer: *mut c_void, length: usize) -> c_int;
}

/// Bytes from the host's random source.
#[cfg(any(target_os = "macos", test))]
pub fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    // SAFETY: the call writes at most the `N` bytes it is given.
    match unsafe { getentropy(bytes.as_mut_ptr().cast(), N) } {
        0 => Ok(bytes),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Sets the socket-level option `option` of `socket` to `value`.
pub fn set_option<T>(socket: BorrowedFd<'_>, option: c_int, value: &T) -> io::Result<()> {
    // SAFETY: `value` is a `T`, which outlives the call, and the kernel
    // reads no more than its size.
    let set = unsafe {
        setsockopt(
            socket.as_raw_fd(),
            SOL_SOCKET,
            option,
            (&raw const *value).cast(),
            size_of::<T>() as u32,
        )
    };
    match set {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Sets how long a call on `socket` waits, for `option`, which is
/// [`SO_RCVTIMEO`] or [`SO_SNDTIMEO`].
pub fn set_timeout(socket: BorrowedFd<'_>, option: c_int, wait: Duration) -> io::Result<()> {
    // A `struct timeval`. On macOS its microseconds are an `int` followed by
    // padding, which this little-endian layout fills with zeroes.
    let timeout = [wait.as_secs() as i64, i64::from(wait.subsec_micros())];
    set_option(socket, option, &timeout)
}

/// A readable and writable memory mapping, unmapped on drop.
pub struct Mapping {
    start: *mut u8,
    len: usize,
}

impl Mapping {
    /// Maps `len` bytes of zeroed private memory.
    pub fn anonymous(len: usize) -> io::Result<Self> {
        Self::map(len, MAP_PRIVATE | MAP_ANONYMOUS, -1)
    }

    /// Maps the first `len` bytes of `fd`, shared with the kernel.
    pub fn shared(fd: BorrowedFd<'_>, len: usize) -> io::Result<Self> {
        Self::map(len, MAP_SHARED, fd.as_raw_fd())
    }

    fn map(len: usize, flags: c_int, fd: c_int) -> io::Result<Self> {
        // SAFETY: a null hint lets the kernel pick an unused range, so this
        // can't replace an existing mapping.
        let start = unsafe { mmap(ptr::null_mut(), len, PROT_READ | PROT_WRITE, flags, fd, 0) };
        // MAP_FAILED is -1.
        if start as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            start: start.cast(),
            len,
        })
    }

    pub fn start(&self) -> *mut u8 {
        self.start
    }

    pub fn len(&self) -> usize {
        self.len
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `start` and `len` are the range `mmap` returned, and this
        // value owns it. Unmapping a valid range can't fail.
        unsafe { munmap(self.start.cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_mapping_is_an_error() {
        assert!(Mapping::anonymous(0).is_err());
    }
}
