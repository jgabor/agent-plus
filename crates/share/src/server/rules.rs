//! SPEC.md's `PERMISSIONS`, for one share: each request the rules deny is
//! refused with `EACCES` before the share sees it, so it changes nothing. In an
//! `ro` or `rw` share, the server answers with the share's own error if `SHARE`
//! refuses it too.
//!
//! A rule names a path, and a request names a node, so this keeps the path
//! of each node the guest holds, from the entries the share answers with,
//! and forgets it as the guest does. The guest resolves symlinks itself, so
//! a path here is always a file's real one. A node this doesn't know is
//! refused, because the guest can only name one it was given.
//!
//! Of each path, this keeps only as many names as the longest rule's path
//! has, except in an overlay's share. Every rule treats what is beneath
//! those as it treats them, and the guest can nest directories without end.
//! So a path here says what the rules decide, and not where the file is.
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
//! a node can keep the path it was given. The guest looks each name up
//! again before it uses it, so one that its init moved while no rule bound
//! it gets its new path then.
//!
//! In a [`Mode::Overlay`](crate::Mode::Overlay) share, the guest's overlayfs
//! makes what it adds to its upper layer in a directory of its own, and
//! renames it into place. No rule covers that directory, so such a rename is
//! judged by what it changes at its new path alone, as
//! [`Rules::refuse_placed`] says, and a node takes the path it moved to.
//! Both need whole paths, so this keeps them whole there.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::io;
use std::ops::ControlFlow;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use super::cow::{Cow, Layer, take};
use super::{
    Answer, BATCH_FORGET, CREATE, FORGET, LINK, LOOKUP, MKDIR, MKNOD, OPEN, OPENDIR, READLINK,
    REMOVEXATTR, RENAME, RENAME2, RMDIR, ROOT, Request, SETATTR, SETXATTR, SYMLINK, UNLINK,
    aliased, beneath, entry_name, fold_bytes, forgets, is, join, two_names, u32_at, u64_at,
    visit_entries, writes,
};
use crate::{Rule, sys};

/// `FS_IOC_GETFLAGS` (`_IOR('f', 1, long)`) and `FS_CASEFOLD_FL`, from
/// `<linux/fs.h>`.
const FS_IOC_GETFLAGS: libc::c_long = 0x8008_6601;
const FS_CASEFOLD_FL: libc::c_int = 0x4000_0000;

/// Filesystem magic numbers from `<linux/magic.h>` that are case-insensitive
/// across the whole mount, used when a directory has no entries to probe.
const CASE_INSENSITIVE_FS: [u32; 6] = [
    super::MSDOS_SUPER_MAGIC,
    0x2011_bab0, // EXFAT_SUPER_MAGIC
    0x517b,      // SMB_SUPER_MAGIC
    0xff53_4d42, // CIFS_SUPER_MAGIC
    0xfe53_4d42, // SMB2_SUPER_MAGIC
    0x4244,      // HFS_SUPER_MAGIC
];

/// The attribute overlayfs sets on a directory of its upper layer before it
/// puts a copy of a lower file in it, as its name is in a request. The copy
/// fails without it. The guest sees nothing of it, and a rule can allow
/// changing a file in a directory that it doesn't let the agent change.
const IMPURE: &[u8] = b"trusted.overlay.impure\0";

/// One component of a path as a share with case-insensitive directories
/// compares it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    /// Exact bytes in a case-sensitive directory.
    Exact(Vec<u8>),
    /// An existing, unaliased entry in a case-insensitive directory,
    /// identified by the host filesystem's `(st_dev, st_ino)`.
    Inode(u64, u64),
    /// A missing or hard-linked entry in a case-insensitive directory, folded.
    Folded(Vec<u8>),
}

/// A path as this share's rules compare it: raw bytes when every rule's
/// directory is case-sensitive, or resolved components otherwise.
enum Canonical<'a> {
    Raw(&'a [u8]),
    Parts(Vec<Part>),
}

impl Canonical<'_> {
    /// Whether `path` is `self` or beneath it. Both come from the same
    /// [`Rules`], so both have the same variant.
    fn covers(&self, path: &Self) -> bool {
        match (self, path) {
            (Self::Raw(dir), Self::Raw(path)) => covers(dir, path),
            (Self::Parts(dir), Self::Parts(path)) => {
                path.len() >= dir.len() && path[..dir.len()] == dir[..]
            }
            _ => false,
        }
    }

    /// Whether `self` is strictly beneath `dir`. Both come from the same
    /// [`Rules`], so both have the same variant.
    fn beneath(&self, dir: &Self) -> bool {
        match (self, dir) {
            (Self::Raw(path), Self::Raw(dir)) => beneath(path, dir),
            (Self::Parts(path), Self::Parts(dir)) => {
                path.len() > dir.len() && path[..dir.len()] == dir[..]
            }
            _ => false,
        }
    }
}

/// One share's rules, and the path of each node the guest holds.
pub(super) struct Rules {
    rules: Vec<Rule>,
    /// How many names, from the root down, `paths` keeps of a path: all of
    /// them in a share that holds an overlay's upper layer.
    depth: usize,
    /// Each node's path beneath the root, its names joined by `/`, up to
    /// `depth` of them, and how many times the guest was given it.
    paths: BTreeMap<u64, (Vec<u8>, u64)>,
    /// The nodes at each path, in a share that holds an overlay's upper
    /// layer, so that a rename visits only those it moves. A path has more
    /// than one while the guest holds a node whose file is gone.
    nodes: BTreeMap<Vec<u8>, BTreeSet<u64>>,
    /// Directories at or beneath the share's root whose entries match
    /// case-insensitively (`""` for the root itself).
    casefold: Vec<Vec<u8>>,
    /// The share's root, opened with `O_PATH` only when `casefold` is
    /// non-empty, so existing paths resolve through the host filesystem.
    root: Option<OwnedFd>,
    /// The directory that the guest's overlayfs works in, in a share that
    /// holds an overlay's upper layer.
    work: Option<Vec<u8>>,
}

/// The new name a request makes or removes in the directory it names, and
/// where that name starts in its body.
pub(super) fn named_at(opcode: u32) -> Option<usize> {
    match opcode {
        LOOKUP | SYMLINK | UNLINK | RMDIR => Some(0),
        MKDIR | LINK => Some(8),
        CREATE | MKNOD => Some(16),
        _ => None,
    }
}

/// Whether a rename trades its two names.
fn exchanges(request: &Request) -> bool {
    let flags = u32_at(request.body, 8).filter(|_| request.opcode == RENAME2);
    flags.is_some_and(|flags| flags & libc::RENAME_EXCHANGE != 0)
}

/// Whether `path` is `dir` or beneath it.
fn covers(dir: &[u8], path: &[u8]) -> bool {
    path == dir || beneath(path, dir)
}

/// How many names `path` has. The root's path has none.
fn names(path: &[u8]) -> usize {
    match path.is_empty() {
        true => 0,
        false => path.split(|&byte| byte == b'/').count(),
    }
}

/// Whether `covering`, the rules that cover a path for one access, allow it.
/// The rule for the longest guest path wins, and a `-` wins over a `+` for
/// the same one. No rule allows it.
fn allow_matching<'a>(covering: impl Iterator<Item = &'a Rule>) -> bool {
    let mut winner: Option<(usize, bool)> = None;
    for rule in covering {
        winner = match winner {
            Some((rank, allow)) if rank > rule.rank => Some((rank, allow)),
            Some((rank, allow)) if rank == rule.rank => Some((rank, allow && rule.allow)),
            _ => Some((rule.rank, rule.allow)),
        };
    }
    winner.is_none_or(|(_, allow)| allow)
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
    if aliased(&first) {
        return None;
    }
    match sys::open_beneath(dir, &flipped, flags) {
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Some(false),
        Ok(second) => {
            let second = sys::fstat(second.as_fd()).ok()?;
            if (second.st_dev, second.st_ino) != (first.st_dev, first.st_ino) {
                return Some(false);
            }
            (!aliased(&second)).then_some(true)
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
    visit_entries(dir, 8192, Some(4), |name| {
        if !matches!(name.to_bytes(), b"." | b"..")
            && let Some(found) = probe_entry(dir, name)
        {
            return ControlFlow::Break(found);
        }
        ControlFlow::Continue(())
    })?
}

fn case_insensitive_fs(dir: BorrowedFd) -> bool {
    sys::fstatfs(dir).is_ok_and(|stat| CASE_INSENSITIVE_FS.contains(&(stat.f_type as u32)))
}

/// Whether entries inside `dir` match case-insensitively on the host.
fn is_case_insensitive(dir: BorrowedFd, only: Option<&CStr>) -> bool {
    if let Ok(opened) = sys::open_beneath(dir, c".", libc::O_RDONLY | libc::O_DIRECTORY) {
        if casefold_flag(opened.as_fd()) {
            return true;
        }
        if let Some(probed) = probe_dir(opened.as_fd(), only) {
            return probed;
        }
        return case_insensitive_fs(opened.as_fd());
    }
    if let Some(name) = only
        && let Some(probed) = probe_entry(dir, name)
    {
        return probed;
    }
    case_insensitive_fs(dir)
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
            let flags = libc::O_PATH | libc::O_DIRECTORY;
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

impl Rules {
    /// The rules for a share, or `None` when it has none, so that it pays
    /// for nothing. `work` is the directory overlayfs works in, in a share
    /// that holds an overlay's upper layer.
    pub(super) fn new(
        rules: Vec<Rule>,
        root: BorrowedFd,
        only: Option<&CStr>,
        work: Option<Vec<u8>>,
    ) -> io::Result<Option<Self>> {
        if rules.is_empty() {
            return Ok(None);
        }
        let casefold = find_casefold(root, only, &rules);
        let root = match casefold.is_empty() {
            true => None,
            false => Some(sys::open_beneath(
                root,
                c".",
                libc::O_PATH | libc::O_DIRECTORY,
            )?),
        };
        let longest = rules.iter().map(|rule| names(rule.path.to_bytes())).max();
        let depth = match work {
            Some(_) => usize::MAX,
            None => longest.unwrap_or(0),
        };
        Ok(Some(Self {
            rules,
            depth,
            paths: BTreeMap::from([(ROOT, (Vec::new(), 1))]),
            nodes: BTreeMap::new(),
            casefold,
            root,
            work,
        }))
    }

    /// `path` as this share's rules compare it: beneath any case-insensitive
    /// directory in `self.casefold`, each existing unaliased component
    /// resolves to its host `(st_dev, st_ino)` and every missing or
    /// hard-linked component is folded.
    fn canonical<'a>(&self, path: &'a [u8]) -> Canonical<'a> {
        if self.casefold.is_empty() {
            return Canonical::Raw(path);
        }
        if path.is_empty() {
            return Canonical::Parts(Vec::new());
        }
        let Some(base) = self.casefold.iter().find(|dir| beneath(path, dir)) else {
            let parts = path
                .split(|&byte| byte == b'/')
                .map(|comp| Part::Exact(comp.to_vec()))
                .collect();
            return Canonical::Parts(parts);
        };
        let mut parts = Vec::new();
        let rest = match base.is_empty() {
            true => path,
            false => {
                for comp in base.split(|&byte| byte == b'/') {
                    parts.push(Part::Exact(comp.to_vec()));
                }
                &path[base.len() + 1..]
            }
        };
        let mut owned: Option<OwnedFd> = match (&self.root, base.is_empty()) {
            (Some(_), true) | (None, _) => None,
            (Some(root), false) => CString::new(base.as_slice()).ok().and_then(|base| {
                sys::open_beneath(root.as_fd(), &base, libc::O_PATH | libc::O_DIRECTORY).ok()
            }),
        };
        let mut at_root = self.root.is_some() && base.is_empty();
        for comp in rest.split(|&byte| byte == b'/') {
            let prev = owned.take();
            let dir = match (at_root, prev.as_ref()) {
                (true, _) => {
                    at_root = false;
                    self.root.as_ref().map(AsFd::as_fd)
                }
                (false, Some(fd)) => Some(fd.as_fd()),
                (false, None) => None,
            };
            let part = dir.and_then(|dir| {
                let name = CString::new(comp).ok()?;
                let fd = sys::open_beneath(dir, &name, libc::O_PATH | libc::O_NOFOLLOW).ok()?;
                let stat = sys::fstat(fd.as_fd()).ok()?;
                if is(stat.st_mode, libc::S_IFDIR) {
                    owned = Some(fd);
                }
                (!aliased(&stat)).then_some(Part::Inode(stat.st_dev, stat.st_ino))
            });
            parts.push(part.unwrap_or_else(|| Part::Folded(fold_bytes(comp))));
        }
        Canonical::Parts(parts)
    }

    /// Whether `rules` (each paired with its canonical path) let the guest
    /// read, or with `write` change, the canonical `path`. The rule for the
    /// longest guest path that covers it wins, and a `-` wins over a `+` for
    /// the same one. No rule allows it.
    fn allow_with(rules: &[(&Rule, Canonical<'_>)], path: &Canonical<'_>, write: bool) -> bool {
        allow_matching(
            rules
                .iter()
                .filter_map(|(rule, at)| (rule.write == write && at.covers(path)).then_some(*rule)),
        )
    }

    fn allow(&self, path: &Canonical<'_>, write: bool) -> bool {
        allow_matching(self.rules.iter().filter(|rule| {
            rule.write == write && self.canonical(rule.path.to_bytes()).covers(path)
        }))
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
        let rules: Vec<_> = (self.rules.iter())
            .map(|rule| (rule, self.canonical(rule.path.to_bytes())))
            .collect();
        let denied = (rules.iter())
            .any(|(rule, at)| at.beneath(&path) && !Self::allow_with(&rules, at, rule.write));
        match denied {
            true => Err(libc::EACCES),
            false => match Self::allow_with(&rules, &path, false)
                && Self::allow_with(&rules, &path, true)
            {
                true => Ok(()),
                false => Err(libc::EACCES),
            },
        }
    }

    /// Refuses a rename by overlayfs, from the directory it works in to
    /// `new` in its upper layer, that does what the rules deny there. The
    /// guest asked for one change to one path:
    ///
    /// - An empty directory where the layer has nothing is the copy of a
    ///   lower one. The guest sees no change, so it is always allowed, even
    ///   above a path the rules deny.
    /// - A file, or a whiteout, creates, changes, or removes the file there.
    /// - Directories with nothing in them trade places with one another, or
    ///   with a whiteout, when one is made or removed.
    ///
    /// Anything else could put a file where a rule denies it, as a rename by
    /// the agent could, and so could a symlink.
    fn refuse_placed(&self, old: &[u8], new: &[u8], trade: bool, share: &Cow) -> Result<(), i32> {
        let bare = |layer| {
            matches!(
                layer,
                Layer::Nothing | Layer::Whiteout | Layer::EmptyDirectory
            )
        };
        match (share.layer(old), share.layer(new)) {
            (Layer::EmptyDirectory, Layer::Nothing) if !trade => Ok(()),
            (Layer::File | Layer::Whiteout, _) if !trade => self.check(new, false, true),
            (from, to) if trade && bare(from) && bare(to) => self.check(new, false, true),
            _ => self.check_tree(new),
        }
    }

    /// Refuses a request the rules deny, before `share`, for a share that
    /// keeps the agent's changes, answers it.
    pub(super) fn refuse(&self, request: &Request, share: Option<&Cow>) -> Result<(), i32> {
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
            SETXATTR
                if self.work.is_some()
                    && body.get(8..).is_some_and(|name| name.starts_with(IMPURE)) =>
            {
                Ok(())
            }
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
                match (&self.work, share) {
                    (Some(work), Some(share)) if beneath(&old, work) => {
                        self.refuse_placed(&old, &new, exchanges(request), share)
                    }
                    _ => {
                        self.check_tree(&old)?;
                        self.check_tree(&new)
                    }
                }
            }
            _ => Ok(()),
        }
    }

    /// The path of the name a request makes or removes, beneath what this
    /// keeps of its directory's.
    fn named(&self, request: &Request) -> Result<Vec<u8>, i32> {
        let at = named_at(request.opcode).ok_or(libc::EINVAL)?;
        let name = entry_name(request.body.get(at..).ok_or(libc::EINVAL)?)?;
        Ok(join(self.path(request.node)?, name.to_bytes()))
    }

    /// The old path and the new one of a rename, each beneath what this
    /// keeps of its directory's.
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
    /// one: the path of each node the guest is given, where overlayfs moves
    /// it, and the nodes it forgets.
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
            (RENAME | RENAME2, Some(Ok(_))) if self.work.is_some() => {
                if let Ok((old, new)) = self.renamed(request) {
                    self.moved(&old, &new, exchanges(request));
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
                let path = match names(parent) < self.depth {
                    true => join(parent, name.to_bytes()),
                    false => parent.to_vec(),
                };
                let mut lookups = 0;
                if let Some((old, held)) = self.paths.remove(&given) {
                    self.leave(&old, given);
                    lookups = held;
                }
                if self.work.is_some() {
                    self.nodes.entry(path.clone()).or_default().insert(given);
                }
                self.paths.insert(given, (path, lookups.saturating_add(1)));
            }
            _ => {}
        }
    }

    /// Gives each node at `old`, and beneath it, the same place at `new`,
    /// and with `trade`, the other way too.
    fn moved(&mut self, old: &[u8], new: &[u8], trade: bool) {
        let there = take(&mut self.nodes, old);
        let back = match trade {
            true => take(&mut self.nodes, new),
            false => Vec::new(),
        };
        for (taken, from, to) in [(there, old, new), (back, new, old)] {
            for (path, nodes) in taken {
                let path = [to, &path[from.len()..]].concat();
                for node in &nodes {
                    if let Some(known) = self.paths.get_mut(node) {
                        known.0.clone_from(&path);
                    }
                }
                self.nodes.entry(path).or_default().extend(nodes);
            }
        }
    }

    /// Takes `node` from those at `path`.
    fn leave(&mut self, path: &[u8], node: u64) {
        if let Some(nodes) = self.nodes.get_mut(path) {
            nodes.remove(&node);
            if nodes.is_empty() {
                self.nodes.remove(path);
            }
        }
    }

    fn forget(&mut self, node: u64, count: u64) {
        if node == ROOT {
            return;
        }
        if let Some((_, lookups)) = self.paths.get_mut(&node) {
            *lookups = lookups.saturating_sub(count);
            if *lookups == 0
                && let Some((path, _)) = self.paths.remove(&node)
            {
                self.leave(&path, node);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{compared, outside};
    use super::*;
    use std::fs::File;

    /// Rules for a share, each a [`Rule::argument`] and a path beneath its
    /// root.
    fn rules(rules: &[(&str, &str)]) -> Rules {
        ruled(rules, None)
    }

    /// The same, for a share that overlayfs works in `work` of, if any.
    fn ruled(rules: &[(&str, &str)], work: Option<&[u8]>) -> Rules {
        let rules = (rules.iter())
            .map(|(argument, path)| Rule::read(argument, CString::new(*path).unwrap()).unwrap())
            .collect();
        let root = File::open(env!("CARGO_MANIFEST_DIR")).unwrap();
        Rules::new(rules, root.as_fd(), None, work.map(<[u8]>::to_vec))
            .unwrap()
            .unwrap()
    }

    /// Learns that the share answered an `MKDIR` of `name` in `parent` with
    /// the node `given`.
    fn mkdir(rules: &mut Rules, parent: u64, name: &[u8], given: u64) {
        let body = [&[0; 8], name, b"\0"].concat();
        let request = Request {
            opcode: MKDIR,
            unique: 1,
            node: parent,
            pid: 2,
            body: &body,
        };
        rules.learn(&request, Some(&Ok(given.to_le_bytes().to_vec())));
    }

    /// Learns that the share renamed `old` in the root to `new` there.
    fn rename(rules: &mut Rules, old: &[u8], new: &[u8], flags: u32) {
        let to = ROOT.to_le_bytes();
        let flags = flags.to_le_bytes();
        let body = [&to[..], &flags, &[0; 4], old, b"\0", new, b"\0"].concat();
        let request = Request {
            opcode: RENAME2,
            unique: 1,
            node: ROOT,
            pid: 2,
            body: &body,
        };
        rules.learn(&request, Some(&Ok(Vec::new())));
    }

    #[test]
    fn a_rename_compares_only_the_paths_beneath_its_two() {
        let mut rules = ruled(&[("-read:1", "c")], Some(b"work"));
        let mut parents = BTreeMap::new();
        for (name, node) in [(&b"Z"[..], 2), (b"a", 3), (b"b", 4), (b"c", 5)] {
            mkdir(&mut rules, ROOT, name, node);
            parents.insert(name[0], node);
        }
        for (path, node) in outside().zip(1 << 32..) {
            mkdir(&mut rules, parents[&path[0]], &path[2..], node);
        }
        mkdir(&mut rules, 3, b"in-a", 6);
        mkdir(&mut rules, 5, b"in-c", 7);
        // The guest can hold a node whose file is gone, and the one that
        // took its place.
        mkdir(&mut rules, 3, b"in-a", 8);
        // A node that the guest looks up at another path moves there.
        mkdir(&mut rules, 3, b"left", 9);
        mkdir(&mut rules, 5, b"found", 9);
        let paths = |rules: &Rules| {
            [3, 5, 6, 7, 8, 9].map(|node| match rules.path(node) {
                Ok(path) => String::from_utf8(path.to_vec()).unwrap(),
                Err(_) => "none".into(),
            })
        };

        let trade = compared(|| rename(&mut rules, b"a", b"c", libc::RENAME_EXCHANGE));
        assert_eq!(
            paths(&rules),
            ["c", "a", "c/in-a", "a/in-c", "c/in-a", "a/found"]
        );
        rules.forget(6, 1);
        // What was at the new path keeps it until the guest forgets it.
        let plain = compared(|| rename(&mut rules, b"a", b"c", 0));
        assert_eq!(
            paths(&rules),
            ["c", "c", "none", "c/in-c", "c/in-a", "c/found"]
        );
        let again = compared(|| rename(&mut rules, b"c", b"d", 0));
        assert_eq!(
            paths(&rules),
            ["d", "d", "none", "d/in-c", "d/in-a", "d/found"]
        );
        assert_eq!(rules.paths.len(), 100_008);
        // The index holds what `paths` does, but for the root, and no more.
        assert!(rules.nodes.values().all(|nodes| !nodes.is_empty()));
        let indexed: BTreeSet<_> = (rules.nodes.iter())
            .flat_map(|(path, nodes)| nodes.iter().map(move |node| (*node, path)))
            .collect();
        let held: BTreeSet<_> = (rules.paths.iter())
            .filter(|(node, _)| **node != ROOT)
            .map(|(node, (path, _))| (*node, path))
            .collect();
        assert!(indexed == held);
        for (what, count) in [("exchange", trade), ("rename", plain), ("next", again)] {
            assert!(count <= 36, "the {what} compared {count} paths");
        }
    }

    #[test]
    fn the_paths_of_nested_directories_take_memory_linear_in_their_number() {
        for work in [None, Some(&b"work"[..])] {
            let mut rules = ruled(&[("-read:3", ".env")], work);
            let ((), held) = counting_alloc::peak(|| {
                for depth in 0..64 {
                    mkdir(&mut rules, ROOT + depth, &[b'd'; 255], ROOT + depth + 1);
                }
            });
            assert_eq!(rules.paths.len(), 65);
            let overlay = work.is_some();
            assert!(
                held <= 64 * 2 * 1024,
                "{held} bytes, in an overlay: {overlay}"
            );
        }
    }

    #[test]
    fn a_node_s_path_decides_as_its_full_path_does_however_deep_it_is() {
        let mut rules = rules(&[
            ("-read:1", "a"),
            ("+read:3", "a/bb/a"),
            ("-write:2", "bb/a"),
            ("-write:3", "bb/bb/bb"),
        ]);
        let mut nodes = vec![(ROOT, Vec::new())];
        let mut at = 0;
        while nodes.len() < 127 {
            let (parent, path) = nodes[at].clone();
            at += 1;
            for name in [&b"a"[..], b"bb"] {
                let given = ROOT + nodes.len() as u64;
                mkdir(&mut rules, parent, name, given);
                nodes.push((given, join(&path, name)));
            }
        }
        for (node, full) in &nodes {
            let decide = |path: &[u8]| {
                let read = rules.check(path, true, false);
                let write = rules.check(path, false, true);
                (read, write, rules.check_tree(path))
            };
            let kept = rules.path(*node).unwrap();
            let name = String::from_utf8_lossy(full);
            let first: Vec<_> = full.split(|&byte| byte == b'/').take(3).collect();
            assert_eq!(kept, first.join(&b'/'), "{name}");
            assert_eq!(decide(kept), decide(full), "{name}");
            for entry in [&b"a"[..], b"bb"] {
                let (kept, full) = (join(kept, entry), join(full, entry));
                assert_eq!(decide(&kept), decide(&full), "an entry of {name}");
            }
        }
    }
}
