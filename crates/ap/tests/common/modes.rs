//! What mode a terminal is in.

use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd};

/// The local modes of the terminal that `side` is either side of, without
/// `PENDIN`. That flag is a state, which the macOS kernel sets and clears.
pub fn modes(side: BorrowedFd) -> libc::tcflag_t {
    let mut modes = MaybeUninit::uninit();
    // SAFETY: `tcgetattr` fills the whole struct when it returns 0.
    unsafe {
        assert_eq!(libc::tcgetattr(side.as_raw_fd(), modes.as_mut_ptr()), 0);
        modes.assume_init().c_lflag & !libc::PENDIN
    }
}
