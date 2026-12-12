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

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use super::{
    Answer, BATCH_FORGET, CREATE, FORGET, LINK, LOOKUP, MKDIR, MKNOD, OPEN, OPENDIR, READLINK,
    REMOVEXATTR, RENAME, RENAME2, RMDIR, ROOT, Request, SETATTR, SETXATTR, SYMLINK, UNLINK,
    beneath, descriptors, entry_name, fold_bytes, forgets, is, join, two_names, u32_at, u64_at,
    writes,
};
use crate::{Rule, sys};

/// `FS_IOC_GETFLAGS` (`_IOR('f', 1, long)`) and `FS_CASEFOLD_FL`, from
/// `<linux/fs.h>`.
const FS_IOC_GETFLAGS: libc::c_long = 0x8008_6601;
const FS_CASEFOLD_FL: libc::c_int = 0x4000_0000;

/// Filesystem magic numbers from `<linux/magic.h>` that are case-insensitive
/// across the whole mount, used when a directory has no entries to probe.
const CASE_INSENSITIVE_FS: [u32; 6] = [
    0x4d44,      // MSDOS_SUPER_MAGIC (vfat, msdos)
    0x2011_bab0, // EXFAT_SUPER_MAGIC
    0x517b,      // SMB_SUPER_MAGIC
    0xff53_4d42, // CIFS_SUPER_MAGIC
    0xfe53_4d42, // SMB2_SUPER_MAGIC
    0x4244,      // HFS_SUPER_MAGIC
];

/// The share's root and `/proc/self/fd`, held only when a directory in the
/// share matches names case-insensitively, so existing paths resolve through
/// the host filesystem.
struct Host {
    root: OwnedFd,
    descriptors: OwnedFd,
}

/// One share's rules, and the path of each node the guest holds.
pub(super) struct Rules {
    rules: Vec<Rule>,
    /// Each node's path beneath the root, its names joined by `/`, and how
    /// many times the guest was given it.
    paths: BTreeMap<u64, (Vec<u8>, u64)>,
    /// Directories at or beneath the share's root whose entries match
    /// case-insensitively (`""` for the root itself).
    casefold: Vec<Vec<u8>>,
    host: Option<Host>,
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

/// Whether `dir` carries `FS_CASEFOLD_FL`, as ext4, f2fs, and tmpfs casefold
/// directories do. Runs before the server is confined.
fn casefold_flag(dir: BorrowedFd) -> bool {
    let mut flags: libc::c_int = 0;
    // SAFETY: `FS_IOC_GETFLAGS` writes a single `c_int` to `flags`.
    let ok = unsafe {
        libc::syscall(
            libc::SYS_ioctl,
            dir.as_raw_fd(),
            FS_IOC_GETFLAGS,
            &raw mut flags,
        )
    };
    ok == 0 && flags & FS_CASEFOLD_FL != 0
}

/// Probes whether `dir` resolves `name` with its ASCII case flipped to the
/// same entry. Returns `None` if `name` has no ASCII letter, is a hard link,
/// or can't be opened.
fn probe_entry(dir: BorrowedFd, name: &CStr) -> Option<bool> {
    let bytes = name.to_bytes();
    if !bytes.iter().any(u8::is_ascii_alphabetic) {
        return None;
    }
    let flipped: Vec<u8> = bytes
        .iter()
        .map(|&byte| match byte {
            b'a'..=b'z' => byte.to_ascii_uppercase(),
            b'A'..=b'Z' => byte.to_ascii_lowercase(),
            byte => byte,
        })
        .collect();
    let flipped = CString::new(flipped).ok()?;
    let flags = libc::O_PATH | libc::O_NOFOLLOW;
    let first = sys::open_beneath(dir, name, flags).ok()?;
    let first = sys::fstat(first.as_fd()).ok()?;
    if !is(first.st_mode, libc::S_IFDIR) && first.st_nlink > 1 {
        return None;
    }
    match sys::open_beneath(dir, &flipped, flags) {
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Some(false),
        Ok(second) => {
            let second = sys::fstat(second.as_fd()).ok()?;
            if (second.st_dev, second.st_ino) != (first.st_dev, first.st_ino) {
                return Some(false);
            }
            (is(second.st_mode, libc::S_IFDIR) || second.st_nlink == 1).then_some(true)
        }
        Err(_) => None,
    }
}

/// Probes `dir`'s case sensitivity using `only` (for a file share) or its
/// entries.
fn probe_dir(dir: BorrowedFd, only: Option<&CStr>) -> Option<bool> {
    if let Some(name) = only {
        return probe_entry(dir, name);
    }
    let mut raw = vec![0; 8192];
    let mut offset = 0;
    for _ in 0..4 {
        let len = sys::read_directory(dir, &mut raw, offset).ok()?;
        if len == 0 {
            return None;
        }
        let mut at = 0;
        // `struct linux_dirent64`: inode, offset, record length, type, name.
        while at + 19 < len {
            offset = u64_at(&raw, at + 8)?;
            let record = usize::from(u16::from_le_bytes([raw[at + 16], raw[at + 17]]));
            if record <= 19 || at + record > len {
                return None;
            }
            let name = CStr::from_bytes_until_nul(&raw[at + 19..at + record]).ok()?;
            if !matches!(name.to_bytes(), b"." | b"..")
                && let Some(found) = probe_entry(dir, name)
            {
                return Some(found);
            }
            at += record;
        }
    }
    None
}

fn case_insensitive_fs(dir: BorrowedFd) -> bool {
    sys::fstatfs(dir).is_ok_and(|stat| CASE_INSENSITIVE_FS.contains(&(stat.f_type as u32)))
}

/// Whether entries inside `dir` match case-insensitively on the host.
fn is_case_insensitive(dir: BorrowedFd, only: Option<&CStr>) -> bool {
    let Ok(opened) = sys::open_beneath(dir, c".", libc::O_RDONLY | libc::O_DIRECTORY) else {
        return case_insensitive_fs(dir);
    };
    if casefold_flag(opened.as_fd()) {
        return true;
    }
    if let Some(probed) = probe_dir(opened.as_fd(), only) {
        return probed;
    }
    case_insensitive_fs(opened.as_fd())
}

/// Directories at or beneath `root` whose entries match case-insensitively.
/// An empty path means `root` itself.
fn find_casefold(root: BorrowedFd, only: Option<&CStr>, rules: &[Rule]) -> Vec<Vec<u8>> {
    if is_case_insensitive(root, only) {
        return vec![Vec::new()];
    }
    if only.is_some() {
        return Vec::new();
    }
    let mut found: Vec<Vec<u8>> = Vec::new();
    for rule in rules {
        let path = rule.path.to_bytes();
        if path.is_empty() {
            continue;
        }
        let mut dir_path = Vec::new();
        let mut owned: Option<OwnedFd> = None;
        for comp in path.split(|&byte| byte == b'/') {
            if !dir_path.is_empty() {
                dir_path.push(b'/');
            }
            dir_path.extend_from_slice(comp);
            if found.iter().any(|base| covers(base, &dir_path)) {
                break;
            }
            let Ok(name) = CString::new(comp) else {
                break;
            };
            let parent = owned.as_ref().map_or(root, AsFd::as_fd);
            let flags = libc::O_RDONLY | libc::O_DIRECTORY;
            let Ok(next) = sys::open_beneath(parent, &name, flags) else {
                break;
            };
            if is_case_insensitive(next.as_fd(), None) {
                found.push(dir_path);
                break;
            }
            owned = Some(next);
        }
    }
    found
}

/// The last component of `fd`'s kernel path in `/proc/self/fd`.
fn read_name(descriptors: BorrowedFd, fd: BorrowedFd) -> Option<Vec<u8>> {
    let number = CString::new(fd.as_raw_fd().to_string()).ok()?;
    let link = sys::readlink(descriptors, &number).ok()?;
    let at = link.iter().rposition(|&byte| byte == b'/')?;
    let name = &link[at + 1..];
    (!name.is_empty()).then(|| name.to_vec())
}

impl Rules {
    /// The rules for a share, or `None` when it has none, so that it pays
    /// for nothing.
    pub(super) fn new(
        rules: Vec<Rule>,
        root: BorrowedFd,
        only: Option<&CStr>,
    ) -> io::Result<Option<Self>> {
        if rules.is_empty() {
            return Ok(None);
        }
        let casefold = find_casefold(root, only, &rules);
        let host = match casefold.is_empty() {
            true => None,
            false => Some(Host {
                root: sys::open_beneath(root, c".", libc::O_PATH | libc::O_DIRECTORY)?,
                descriptors: descriptors()?,
            }),
        };
        Ok(Some(Self {
            rules,
            paths: BTreeMap::from([(ROOT, (Vec::new(), 1))]),
            casefold,
            host,
        }))
    }

    /// `path` as this share's rules compare it: beneath any case-insensitive
    /// directory in `self.casefold`, each existing component resolves through
    /// the host filesystem to its on-disk name and every component is folded.
    fn canonical<'a>(&self, path: &'a [u8]) -> Cow<'a, [u8]> {
        let Some(base) = self.casefold.iter().find(|dir| beneath(path, dir)) else {
            return Cow::Borrowed(path);
        };
        let rest = match base.is_empty() {
            true => path,
            false => &path[base.len() + 1..],
        };
        let mut out = Vec::with_capacity(path.len());
        out.extend_from_slice(base);
        let mut owned: Option<OwnedFd> = match (&self.host, base.is_empty()) {
            (Some(_), true) | (None, _) => None,
            (Some(host), false) => CString::new(base.as_slice()).ok().and_then(|base| {
                sys::open_beneath(host.root.as_fd(), &base, libc::O_PATH | libc::O_DIRECTORY).ok()
            }),
        };
        let mut at_root = self.host.is_some() && base.is_empty();
        for comp in rest.split(|&byte| byte == b'/') {
            if !out.is_empty() {
                out.push(b'/');
            }
            let prev = owned.take();
            let dir = match (at_root, prev.as_ref()) {
                (true, _) => {
                    at_root = false;
                    self.host.as_ref().map(|host| host.root.as_fd())
                }
                (false, Some(fd)) => Some(fd.as_fd()),
                (false, None) => None,
            };
            let resolved = dir.and_then(|dir| {
                let name = CString::new(comp).ok()?;
                let fd = sys::open_beneath(dir, &name, libc::O_PATH | libc::O_NOFOLLOW).ok()?;
                let host = self.host.as_ref()?;
                let disk = read_name(host.descriptors.as_fd(), fd.as_fd());
                let stat = sys::fstat(fd.as_fd()).ok()?;
                if is(stat.st_mode, libc::S_IFDIR) {
                    owned = Some(fd);
                }
                (stat.st_nlink > 0).then_some(disk).flatten()
            });
            let name = resolved.as_deref().unwrap_or(comp);
            out.extend_from_slice(&fold_bytes(name));
        }
        Cow::Owned(out)
    }

    /// Whether the rules let the guest read, or with `write` change, the
    /// canonical `path`. The rule for the longest guest path that covers it
    /// wins, and a `-` wins over a `+` for the same one. No rule allows it.
    fn allow(&self, path: &[u8], write: bool) -> bool {
        let mut winner: Option<(usize, bool)> = None;
        let covering = (self.rules.iter()).filter(|rule| {
            rule.write == write && covers(&self.canonical(rule.path.to_bytes()), path)
        });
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
        let path = self.canonical(path);
        match (!read || self.allow(&path, false)) && (!write || self.allow(&path, true)) {
            true => Ok(()),
            false => Err(libc::EACCES),
        }
    }

    /// Refuses `path` unless the rules allow reading and changing it, and
    /// everything beneath it. A rule that denies anywhere denies at its own
    /// path, so beneath `path`, only the rules' paths need checking.
    fn check_tree(&self, path: &[u8]) -> Result<(), i32> {
        let path = self.canonical(path);
        let denied = |rule: &Rule| {
            let at = self.canonical(rule.path.to_bytes());
            beneath(&at, &path) && !self.allow(&at, rule.write)
        };
        match self.rules.iter().any(denied) {
            true => Err(libc::EACCES),
            false => match self.allow(&path, false) && self.allow(&path, true) {
                true => Ok(()),
                false => Err(libc::EACCES),
            },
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
