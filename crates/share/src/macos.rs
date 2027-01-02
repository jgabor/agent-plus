//! What the share server doesn't do on macOS yet. There, it answers a guest's
//! requests for `ro` and `rw` shares, but no process runs it, because nothing
//! confines one. Each module stands in for the Linux one of the same name, and
//! each call that has no macOS equivalent yet fails here, and says so.

use std::io;

pub fn missing() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "the share server doesn't run on macOS yet",
    )
}

pub mod landlock {
    use std::ffi::c_long;

    /// No version of macOS is too old, because a server starts on none.
    pub const LEAST: c_long = 0;

    pub fn version() -> c_long {
        LEAST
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

    /// The server can't read past the modes of the user's own files, as it
    /// can't on Linux outside its namespace.
    pub fn past_modes<T>(_open: impl FnOnce() -> T) -> Option<T> {
        None
    }
}

/// Copy-on-write shares, and shares of kept state.
pub mod cow {
    use std::convert::Infallible;
    use std::ffi::CString;
    use std::io;
    use std::os::fd::{BorrowedFd, OwnedFd};

    use crate::server::{Answer, Owner, Request};

    /// A server can't be made for one, so none exists.
    pub struct Cow(Infallible);

    /// What the agent's changes have at a path.
    #[derive(Clone, Copy)]
    #[expect(dead_code, reason = "no share has changes")]
    pub enum Layer {
        Nothing,
        Whiteout,
        EmptyDirectory,
        File,
    }

    impl Cow {
        pub fn new(
            _root: OwnedFd,
            _file: Option<CString>,
            _pending: OwnedFd,
            _owner: Owner,
        ) -> io::Result<Self> {
            Err(crate::macos::missing())
        }

        pub fn state(
            _directory: OwnedFd,
            _names: Option<(Vec<CString>, OwnedFd)>,
            _owner: Owner,
        ) -> io::Result<Self> {
            Err(crate::macos::missing())
        }

        pub fn kept(&self) -> bool {
            match self.0 {}
        }

        pub fn layer(&self, _path: &[u8]) -> Layer {
            match self.0 {}
        }

        pub fn sync_records(&mut self) -> Result<(), i32> {
            match self.0 {}
        }
    }

    pub fn dispatch(share: &mut Cow, _request: &Request) -> Option<Answer> {
        match share.0 {}
    }

    /// No server lists a `.git`, so `hook` never runs.
    #[doc(hidden)]
    pub fn when_git_is_listed(_hook: Option<Box<dyn FnMut()>>) {}

    /// No server moves a copy, so `hook` never runs.
    #[doc(hidden)]
    pub fn when_a_copy_moves(_hook: Option<Box<dyn FnMut() -> Result<(), i32>>>) {}

    /// No server opens a copy for writing, so `hook` never runs.
    #[doc(hidden)]
    pub fn when_a_write_opens(_hook: Option<Box<dyn FnMut()>>) {}

    type Syncing = Box<dyn FnMut(BorrowedFd)>;

    /// No server syncs a copy, so `hook` never runs.
    #[doc(hidden)]
    pub fn when_a_descriptor_syncs(_hook: Option<Syncing>) {}

    /// No server renames a copy, so `hook` never runs.
    #[doc(hidden)]
    pub fn when_a_move_steps(_hook: Option<Box<dyn FnMut()>>) {}
}
