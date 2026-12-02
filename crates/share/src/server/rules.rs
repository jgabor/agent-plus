//! SPEC.md's `PERMISSIONS`, for one share: each request the rules deny is
//! refused with `EACCES` before the share sees it, so it changes nothing.
//!
//! A rule names a path, and a request names a node, so this keeps the path
//! of each node the guest holds, from the entries the share answers with,
//! and forgets it as the guest does. A rename moves the paths beneath what
//! it renamed. The guest resolves symlinks itself, so a path here is always
//! a file's real one. A node this doesn't know is refused, because the
//! guest can only name one it was given.
//!
//! `read` covers opening a file to read or run it, reading a symlink, and
//! listing a directory. `write` covers opening a file to change it, and
//! creating, changing, renaming, and removing an entry. Looking a file up,
//! and reading its attributes, are neither.

use std::collections::BTreeMap;

use super::{
    Answer, BATCH_FORGET, CREATE, FORGET, LINK, LOOKUP, MKDIR, MKNOD, OPEN, OPENDIR, READLINK,
    REMOVEXATTR, RENAME, RENAME2, RMDIR, ROOT, Request, SETATTR, SETXATTR, SYMLINK, UNLINK,
    entry_name, two_names, u32_at, u64_at, writes,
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

/// `path`, then `rest` beneath it. Either one may be empty.
fn join(path: &[u8], rest: &[u8]) -> Vec<u8> {
    match (path, rest) {
        ([], rest) => rest.to_vec(),
        (path, []) => path.to_vec(),
        (path, rest) => [path, b"/", rest].concat(),
    }
}

/// What remains of `path` beneath `above`, if it is `above` or beneath it.
fn beneath<'a>(path: &'a [u8], above: &[u8]) -> Option<&'a [u8]> {
    if above.is_empty() {
        return Some(path);
    }
    match path.strip_prefix(above)? {
        [] => Some(&[]),
        [b'/', rest @ ..] => Some(rest),
        _ => None,
    }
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
            .filter(|rule| rule.write == write && beneath(path, rule.path.to_bytes()).is_some());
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
                let name = entry_name(body.get(16..).ok_or(libc::EINVAL)?)?;
                let path = join(self.path(node)?, name.to_bytes());
                self.check(&path, read, true)
            }
            MKDIR | MKNOD | SYMLINK | UNLINK | RMDIR | LINK => {
                let at = named_at(opcode).ok_or(libc::EINVAL)?;
                let name = entry_name(body.get(at..).ok_or(libc::EINVAL)?)?;
                self.check(&join(self.path(node)?, name.to_bytes()), false, true)
            }
            RENAME | RENAME2 => {
                let (old, new) = self.renamed(request)?;
                self.check(&old, false, true)?;
                self.check(&new, false, true)
            }
            _ => Ok(()),
        }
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
    /// one: the path of each node the guest is given, the nodes it forgets,
    /// and where a rename moved each path.
    pub(super) fn learn(&mut self, request: &Request, answer: Option<&Answer>) {
        let Request {
            opcode, node, body, ..
        } = *request;
        match (opcode, answer) {
            (FORGET, _) => self.forget(node, u64_at(body, 0).unwrap_or(0)),
            (BATCH_FORGET, _) => {
                let count = u32_at(body, 0).unwrap_or(0) as usize;
                let forgets = body.get(8..).unwrap_or(&[]).as_chunks::<16>().0;
                for one in forgets.iter().take(count) {
                    let (Some(node), Some(lookups)) = (u64_at(one, 0), u64_at(one, 8)) else {
                        break;
                    };
                    self.forget(node, lookups);
                }
            }
            (RENAME | RENAME2, Some(Ok(_))) => {
                let Ok((old, new)) = self.renamed(request) else {
                    return;
                };
                let exchange = opcode == RENAME2
                    && u32_at(body, 8).is_some_and(|flags| flags & libc::RENAME_EXCHANGE != 0);
                for (path, _) in self.paths.values_mut() {
                    if let Some(rest) = beneath(path, &old) {
                        *path = join(&new, rest);
                    } else if let Some(rest) = beneath(path, &new).filter(|_| exchange) {
                        *path = join(&old, rest);
                    }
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
