//! The share server's stand-ins on macOS, where it doesn't run yet. On
//! Linux it confines itself with Landlock, runs `rw` shares in a user
//! namespace, and reaches files with calls that only Linux has. Each module
//! stands in for the Linux one of the same name, and each call that has no
//! macOS equivalent yet fails here, and says so.

use std::io;

fn missing() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "the share server doesn't run on macOS yet",
    )
}

pub mod landlock {
    use std::ffi::c_long;
    use std::io;
    use std::os::fd::BorrowedFd;

    /// No version of macOS is too old, because the server fails on each.
    pub const LEAST: c_long = 0;

    pub fn version() -> c_long {
        LEAST
    }

    /// No share can be confined, so there is no access to grant.
    pub enum Access {}

    pub fn restrict(_roots: &[(BorrowedFd, Access)]) -> io::Result<()> {
        Err(super::missing())
    }
}

pub mod namespace {
    use std::io;
    use std::process::{Child, Command};

    pub fn spawn(_command: &mut Command) -> io::Result<Child> {
        Err(super::missing())
    }

    pub fn lower() -> io::Result<()> {
        Err(super::missing())
    }
}

pub mod server {
    use std::convert::Infallible;
    use std::io;
    use std::os::fd::{BorrowedFd, RawFd};

    use vmm::confine::Changes;

    use super::landlock::Access;
    use crate::Root;

    /// A server can't start, so none exists.
    pub struct Server(Infallible);

    impl Server {
        pub fn new(_roots: Vec<Root>) -> io::Result<Self> {
            Err(super::missing())
        }

        pub(crate) fn access(&self) -> Vec<(BorrowedFd<'_>, Access)> {
            match self.0 {}
        }

        pub(crate) fn changes(&self) -> Changes {
            match self.0 {}
        }

        pub(crate) fn times(&self) -> Vec<RawFd> {
            match self.0 {}
        }

        pub(crate) fn sync_records(&mut self) -> io::Result<()> {
            match self.0 {}
        }

        pub fn answer(&mut self, _share: u32, _request: &[u8]) -> Vec<u8> {
            match self.0 {}
        }
    }

    /// No directory counts as vfat, because neither of macOS's `msdos` drivers
    /// opens a new entry by a name of git's that it wasn't given. FSKit's, which
    /// attached images use, opens an entry with a long name by no short one,
    /// and takes no character for a letter in ASCII but that letter in its
    /// other case. That was checked on macOS 27.3.1 with FAT12, FAT16, and
    /// FAT32 images, with names such as `.gıt`, `.gİt`, and `H EAD`.
    /// `msdosfs.kext` was only read, in Apple's source (`msdosfs-788.100.31`).
    /// It opens an entry by its short name too, but that name has a `~` and a
    /// number if a character of the long one was dropped or replaced.
    pub fn on_vfat(_directory: BorrowedFd) -> bool {
        false
    }

    pub fn vfat_name(_name: &[u8]) -> Option<&'static str> {
        None
    }

    /// No server makes an entry, so `magic` changes nothing.
    #[doc(hidden)]
    pub fn serve_as(_magic: impl Fn(u64) -> Option<u32> + 'static) {}

    /// No server lists a `.git`, so `hook` never runs.
    #[doc(hidden)]
    pub fn when_git_is_listed(_hook: Option<Box<dyn FnMut()>>) {}

    /// No server moves a copy, so `hook` never runs.
    #[doc(hidden)]
    pub fn when_a_copy_moves(_hook: Option<Box<dyn FnMut() -> Result<(), i32>>>) {}

    /// No server opens a file for writing, so `hook` never runs.
    #[doc(hidden)]
    pub fn when_a_write_opens(_hook: Option<Box<dyn FnMut()>>) {}

    type Syncing = Box<dyn FnMut(BorrowedFd)>;

    /// No server syncs a file, so `hook` never runs.
    #[doc(hidden)]
    pub fn when_a_descriptor_syncs(_hook: Option<Syncing>) {}

    /// No server renames a file, so `hook` never runs.
    #[doc(hidden)]
    pub fn when_a_move_steps(_hook: Option<Box<dyn FnMut()>>) {}

    /// No server compares a name with a rule's, so `hook` never runs.
    #[doc(hidden)]
    pub fn when_a_rule_compares(_hook: Option<Box<dyn FnMut()>>) {}

    /// No server walks up a tree, so `hook` never runs.
    #[doc(hidden)]
    pub fn when_a_walk_goes_up(_hook: Option<Box<dyn FnMut()>>) {}
}

pub mod sys {
    use std::ffi::CStr;
    use std::fs::File;
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, BorrowedFd};

    pub fn memory_file(_name: &CStr, _flags: libc::c_uint, _len: usize) -> io::Result<File> {
        Err(super::missing())
    }

    pub fn fstat(fd: BorrowedFd) -> io::Result<libc::stat> {
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fstat` fills `stat`, which outlives the call.
        if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so it wrote the whole struct.
        Ok(unsafe { stat.assume_init() })
    }
}
