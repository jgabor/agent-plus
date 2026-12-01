//! What the share server takes: each share's root, and what it allows.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

/// What a share allows. A copy-on-write share keeps the agent's changes
/// in a directory of its own, `P`. A share of kept state shows only what
/// the guest wrote to it, kept in its directory as a copy-on-write share
/// keeps its changes, so the next run's server shows it again. A share of
/// [`Names`] is one that keeps only the names it lists.
#[derive(Debug)]
pub enum Mode<P = OwnedFd> {
    ReadOnly,
    ReadWrite,
    CopyOnWrite(P),
    State,
    Names(Names<P>),
}

/// The names at its root that a share of kept state keeps, each with
/// everything beneath it, and the run's directory, `P`, which holds every
/// other name the guest makes there, as the share's directory holds the
/// names it keeps. The run removes its directory when it ends. Both
/// directories are on one filesystem, or a rename from one to the other
/// fails with `EXDEV`.
#[derive(Debug)]
pub struct Names<P = OwnedFd> {
    names: Vec<CString>,
    run: P,
}

impl<P> Names<P> {
    /// Refuses a name that isn't one entry of a directory: an empty one,
    /// `.`, `..`, or one with a `/`.
    pub fn new(names: Vec<CString>, run: P) -> io::Result<Self> {
        for name in &names {
            if matches!(name.as_bytes(), b"" | b"." | b"..") || name.as_bytes().contains(&b'/') {
                return Err(io::Error::other(format!(
                    "{name:?} isn't a name in a directory"
                )));
            }
        }
        Ok(Self { names, run })
    }

    pub fn names(&self) -> &[CString] {
        &self.names
    }

    pub fn run(&self) -> &P {
        &self.run
    }

    /// The names, and the run's directory.
    pub fn into_parts(self) -> (Vec<CString>, P) {
        (self.names, self.run)
    }
}

/// A share's root, as the server takes it: a directory, and what the share
/// allows. A file share shows one `file` in the directory, by its name, and
/// nothing else of it.
#[derive(Debug)]
pub struct Root<F = OwnedFd> {
    pub directory: F,
    pub file: Option<CString>,
    pub mode: Mode<F>,
}

impl<F> Root<F> {
    /// The share of the directory `directory`.
    pub fn new(directory: F, mode: Mode<F>) -> Self {
        Self {
            directory,
            file: None,
            mode,
        }
    }

    /// The share of the file `name` in `directory`.
    pub fn file(directory: F, name: CString, mode: Mode<F>) -> Self {
        Self {
            directory,
            file: Some(name),
            mode,
        }
    }
}

impl<F: AsFd> Root<F> {
    /// The same root, borrowing its descriptors.
    pub fn as_fd(&self) -> Root<BorrowedFd<'_>> {
        Root {
            directory: self.directory.as_fd(),
            file: self.file.clone(),
            mode: match &self.mode {
                Mode::ReadOnly => Mode::ReadOnly,
                Mode::ReadWrite => Mode::ReadWrite,
                Mode::CopyOnWrite(pending) => Mode::CopyOnWrite(pending.as_fd()),
                Mode::State => Mode::State,
                Mode::Names(names) => Mode::Names(Names {
                    names: names.names.clone(),
                    run: names.run.as_fd(),
                }),
            },
        }
    }
}
