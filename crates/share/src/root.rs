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

/// One of SPEC.md's `PERMISSIONS` rules, as a share's server takes it. It
/// covers `path`, a path beneath the share's root with its names joined by
/// `/`, and everything beneath it. An empty path is the root. `rank` is how
/// many names the rule's guest path has, so that of two rules that cover a
/// file, the one written for the longer guest path wins, even when both
/// cover the whole share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub allow: bool,
    /// `write`, or else `read`.
    pub write: bool,
    pub rank: usize,
    pub path: CString,
}

impl Rule {
    /// The rule's sign, access, and rank, as the server's argument before
    /// its path: `+read:3`, say.
    pub fn argument(&self) -> String {
        let sign = if self.allow { '+' } else { '-' };
        let access = if self.write { "write" } else { "read" };
        format!("{sign}{access}:{}", self.rank)
    }

    /// The rule that [`Rule::argument`] and `path` describe, or `None`. A
    /// path can't start or end with `/`, or hold an empty name, `.`, or
    /// `..`.
    pub fn read(argument: &str, path: CString) -> Option<Rule> {
        let (allow, rest) = match argument.split_at_checked(1)? {
            ("+", rest) => (true, rest),
            ("-", rest) => (false, rest),
            _ => return None,
        };
        let (access, rank) = rest.split_once(':')?;
        let write = match access {
            "read" => false,
            "write" => true,
            _ => return None,
        };
        let names = path.to_bytes();
        let bad = |name: &[u8]| matches!(name, b"" | b"." | b"..");
        if !names.is_empty() && names.split(|&byte| byte == b'/').any(bad) {
            return None;
        }
        Some(Rule {
            allow,
            write,
            rank: rank.parse().ok()?,
            path,
        })
    }
}

/// A share's root, as the server takes it: a directory, and what the share
/// allows. A file share shows one `file` in the directory, by its name, and
/// nothing else of it. Its `rules` are the `PERMISSIONS` rules that cover
/// any of it.
#[derive(Debug)]
pub struct Root<F = OwnedFd> {
    pub directory: F,
    pub file: Option<CString>,
    pub mode: Mode<F>,
    pub rules: Vec<Rule>,
}

impl<F> Root<F> {
    /// The share of the directory `directory`.
    pub fn new(directory: F, mode: Mode<F>) -> Self {
        Self {
            directory,
            file: None,
            mode,
            rules: Vec::new(),
        }
    }

    /// The share of the file `name` in `directory`.
    pub fn file(directory: F, name: CString, mode: Mode<F>) -> Self {
        Self {
            directory,
            file: Some(name),
            mode,
            rules: Vec::new(),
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
            rules: self.rules.clone(),
        }
    }
}
