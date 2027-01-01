//! A terminal for a command to run on.

use std::ffi::CStr;
use std::fs::{self, File};
use std::os::fd::FromRawFd;
use std::sync::Mutex;

/// Opens a new pseudo-terminal, and returns both of its ends.
pub fn terminal() -> (File, File) {
    // `ptsname` returns a static buffer on some hosts, so one test at a time
    // calls it.
    static PTSNAME: Mutex<()> = Mutex::new(());
    // SAFETY: each call is checked, and the descriptor is owned by the
    // returned `File` alone. The name is copied out under the lock.
    unsafe {
        let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(fd >= 0, "posix_openpt failed");
        let master = File::from_raw_fd(fd);
        // No command inherits it, or closing it wouldn't hang up.
        assert_eq!(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
        assert_eq!(libc::grantpt(fd), 0, "grantpt failed");
        assert_eq!(libc::unlockpt(fd), 0, "unlockpt failed");
        let name = {
            let _lock = PTSNAME.lock().unwrap();
            let name = libc::ptsname(fd);
            assert!(!name.is_null(), "ptsname failed");
            CStr::from_ptr(name).to_str().unwrap().to_string()
        };
        let slave = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
            .unwrap();
        (master, slave)
    }
}
