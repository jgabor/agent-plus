//! SPEC.md's `PERMISSIONS`, for one share: each request the rules deny is
//! refused with `EACCES` before the share sees it, so it changes nothing. A
//! write to an `ro` share skips the rules, and fails with the share's
//! `EROFS`.
//!
//! A rule names a path, and a request names a node, so this keeps the path
//! of each node the guest holds, from the entries the share answers with,
//! and forgets it as the guest does. The guest resolves symlinks itself, so
//! a path here is always a file's real one. A node this doesn't know is
//! refused, because the guest can only name one it was given.
//!
//! `read` covers opening a file to read or run it, reading a symlink, and
//! listing a directory. `write` covers opening a file to change it, and
//! creating, changing, renaming, and removing an entry. Looking a file up,
//! and reading its attributes, are neither.
//!
//! Renaming, hard-linking, and making a symlink are refused, too, when the
//! rules deny reading or changing anything at or beneath the path of the
//! file renamed or linked, or the path made. So a file can't leave its rule
//! behind, and no other file can take its place. Whatever a rename moves,
//! then, the rules allow everything at its old path and at its new one, so
//! a node can keep the path it was given.

use std::collections::BTreeMap;

use super::{
    Answer, BATCH_FORGET, CREATE, FORGET, LINK, LOOKUP, MKDIR, MKNOD, OPEN, OPENDIR, READLINK,
    REMOVEXATTR, RENAME, RENAME2, RMDIR, ROOT, Request, SETATTR, SETXATTR, SYMLINK, UNLINK,
    beneath, entry_name, forgets, join, two_names, u32_at, u64_at, writes,
};
use crate::Rule;

/// One share's rules, and the path of each node the guest holds.
pub(super) struct Rules {
    rules: Vec<Rule>,
    /// Each node's path beneath the root, its names joined by `/`, and how
    /// many times the guest was given it.
    paths: BTreeMap<u64, (Vec<u8>, u64)>,
}

/// The new name a request makes or removes in the directory it names, and
/// where that name starts in its body.
fn named_at(opcode: u32) -> Option<usize> {
    match opcode {
        LOOKUP | SYMLINK | UNLINK | RMDIR => Some(0),
        MKDIR | LINK => Some(8),
        CREATE | MKNOD => Some(16),
        _ => None,
    }
}

/// Whether `path` is `dir` or beneath it.
fn covers(dir: &[u8], path: &[u8]) -> bool {
    path == dir || beneath(path, dir)
}

impl Rules {
    /// The rules for a share, or `None` when it has none, so that it pays
    /// for nothing.
    pub(super) fn new(rules: Vec<Rule>) -> Option<Self> {
        (!rules.is_empty()).then(|| Self {
            rules,
            paths: BTreeMap::from([(ROOT, (Vec::new(), 1))]),
        })
    }

    /// Whether the rules let the guest read, or with `write` change,
    /// `path`. The rule for the longest guest path that covers it wins, and
    /// a `-` wins over a `+` for the same one. No rule allows it.
    fn allow(&self, path: &[u8], write: bool) -> bool {
        let mut winner: Option<(usize, bool)> = None;
        let covering = (self.rules.iter())
            .filter(|rule| rule.write == write && covers(rule.path.to_bytes(), path));
        for rule in covering {
            winner = match winner {
                Some((rank, allow)) if rank > rule.rank => Some((rank, allow)),
                Some((rank, allow)) if rank == rule.rank => Some((rank, allow && rule.allow)),
                _ => Some((rule.rank, rule.allow)),
            };
        }
        winner.is_none_or(|(_, allow)| allow)
    }

    fn path(&self, node: u64) -> Result<&[u8], i32> {
        let (path, _) = self.paths.get(&node).ok_or(libc::EACCES)?;
        Ok(path)
    }

    /// Refuses `path` unless the rules allow reading it, if `read`, and
    /// changing it, if `write`.
    fn check(&self, path: &[u8], read: bool, write: bool) -> Result<(), i32> {
        match (!read || self.allow(path, false)) && (!write || self.allow(path, true)) {
            true => Ok(()),
            false => Err(libc::EACCES),
        }
    }

    /// Refuses `path` unless the rules allow reading and changing it, and
    /// everything beneath it. A rule that denies anywhere denies at its own
    /// path, so beneath `path`, only the rules' paths need checking.
    fn check_tree(&self, path: &[u8]) -> Result<(), i32> {
        let denied = |rule: &Rule| {
            let at = rule.path.to_bytes();
            beneath(at, path) && !self.allow(at, rule.write)
        };
        match self.rules.iter().any(denied) {
            true => Err(libc::EACCES),
            false => self.check(path, true, true),
        }
    }

    /// Refuses a request the rules deny, before the share answers it.
    pub(super) fn refuse(&self, request: &Request) -> Result<(), i32> {
        let Request {
            opcode, node, body, ..
        } = *request;
        match opcode {
            OPEN => {
                let flags = u32_at(body, 0).ok_or(libc::EINVAL)? as i32;
                let read = flags & libc::O_ACCMODE != libc::O_WRONLY;
                self.check(self.path(node)?, read, writes(flags))
            }
            OPENDIR | READLINK => self.check(self.path(node)?, true, false),
            SETATTR | SETXATTR | REMOVEXATTR => self.check(self.path(node)?, false, true),
            CREATE => {
                let flags = u32_at(body, 0).ok_or(libc::EINVAL)? as i32;
                let read = flags & libc::O_ACCMODE != libc::O_WRONLY;
                self.check(&self.named(request)?, read, true)
            }
            MKDIR | MKNOD | UNLINK | RMDIR => self.check(&self.named(request)?, false, true),
            SYMLINK => self.check_tree(&self.named(request)?),
            LINK => {
                let linked = u64_at(body, 0).ok_or(libc::EINVAL)?;
                self.check_tree(self.path(linked)?)?;
                self.check_tree(&self.named(request)?)
            }
            RENAME | RENAME2 => {
                let (old, new) = self.renamed(request)?;
                self.check_tree(&old)?;
                self.check_tree(&new)
            }
            _ => Ok(()),
        }
    }

    /// The path of the name a request makes or removes.
    fn named(&self, request: &Request) -> Result<Vec<u8>, i32> {
        let at = named_at(request.opcode).ok_or(libc::EINVAL)?;
        let name = entry_name(request.body.get(at..).ok_or(libc::EINVAL)?)?;
        Ok(join(self.path(request.node)?, name.to_bytes()))
    }

    /// The old path and the new one of a rename.
    fn renamed(&self, request: &Request) -> Result<(Vec<u8>, Vec<u8>), i32> {
        let body = request.body;
        let to = u64_at(body, 0).ok_or(libc::EINVAL)?;
        let names = match request.opcode {
            RENAME2 => body.get(16..),
            _ => body.get(8..),
        };
        let (old, new) = two_names(names.ok_or(libc::EINVAL)?)?;
        let old = join(self.path(request.node)?, old.to_bytes());
        Ok((old, join(self.path(to)?, new.to_bytes())))
    }

    /// Learns from the share's answer to `request`, or from the lack of
    /// one: the path of each node the guest is given, and the nodes it
    /// forgets.
    pub(super) fn learn(&mut self, request: &Request, answer: Option<&Answer>) {
        let Request {
            opcode, node, body, ..
        } = *request;
        match (opcode, answer) {
            (FORGET, _) => self.forget(node, u64_at(body, 0).unwrap_or(0)),
            (BATCH_FORGET, _) => {
                for (node, lookups) in forgets(body) {
                    self.forget(node, lookups);
                }
            }
            (opcode, Some(Ok(entry))) => {
                let (Some(at), Some(given)) = (named_at(opcode), u64_at(entry, 0)) else {
                    return;
                };
                let name = body.get(at..).and_then(|name| entry_name(name).ok());
                let (Some(name), Ok(parent)) = (name, self.path(node)) else {
                    return;
                };
                if given == 0 {
                    return;
                }
                let path = join(parent, name.to_bytes());
                let known = self.paths.entry(given).or_insert((Vec::new(), 0));
                known.0 = path;
                known.1 = known.1.saturating_add(1);
            }
            _ => {}
        }
    }

    fn forget(&mut self, node: u64, count: u64) {
        if node == ROOT {
            return;
        }
        if let Some((_, lookups)) = self.paths.get_mut(&node) {
            *lookups = lookups.saturating_sub(count);
            if *lookups == 0 {
                self.paths.remove(&node);
            }
        }
    }
}
