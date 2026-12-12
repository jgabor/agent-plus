//! Answers the guest's FUSE requests for each share, from `<linux/fuse.h>`.
//!
//! Every request comes from the guest, so nothing in it is trusted: a node or
//! a handle it names must be one this server gave it, and a name must be one
//! entry of a directory. Each file is reached from a descriptor the server
//! holds, one name at a time, beneath it and without following a symlink, so
//! nothing a guest sends can reach a host file outside the share's root. A
//! symlink reaches the guest as itself, and the guest resolves it. A
//! directory's descriptor follows it wherever the host moves it, so the
//! server checks that it is still beneath the root before each use.
//!
//! An `ro` share refuses every write. An `rw` share refuses the writes that
//! SPEC.md's `SHARE` protects, by the place each name has, which [`Place`]
//! works out from the names above it. A copy-on-write share writes none of
//! the host's files, and [`cow`] says where its changes go.
//!
//! File locks pass through: `flock` as `flock` on the guest's open file, and
//! a POSIX lock as an open file description lock on a file the server opens
//! for each lock owner, so the guest's processes don't share one owner on the
//! host. The guest's one vCPU waits for each answer, so a lock never waits:
//! one that would is refused with `EOPNOTSUPP`, as C virtiofsd does.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, PathBuf};
use std::rc::Rc;

use vmm::confine::Changes;

use crate::landlock::Access;
use crate::namespace;
use crate::sys;
use crate::{Mode, Root};

mod cow;
mod rules;

#[doc(hidden)]
pub use cow::{
    when_a_copy_moves, when_a_descriptor_syncs, when_a_move_steps, when_a_write_opens,
    when_git_is_listed,
};

thread_local! {
    /// What runs each time a walk up the tree on this thread has read the
    /// identity of a directory above the one it started from.
    static GOING_UP: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `hook` each time a walk up the tree on this thread has read the
/// identity of a directory above the one it started from, until it is set
/// again. A test moves a directory during a walk with it.
#[doc(hidden)]
pub fn when_a_walk_goes_up(hook: Option<Box<dyn FnMut()>>) {
    GOING_UP.with(|going_up| *going_up.borrow_mut() = hook);
}

const IN_HEADER: usize = 40;
const OUT_HEADER: usize = 16;
const ROOT: u64 = 1;
/// The most one read, one write, or one directory listing holds.
const MAX_READ: usize = 128 << 10;
const MAX_WRITE: u32 = MAX_READ as u32;
const MAJOR: u32 = 7;
const MINOR: u32 = 31;
const NAME_MAX: usize = 255;

// Opcodes.
const LOOKUP: u32 = 1;
const FORGET: u32 = 2;
const GETATTR: u32 = 3;
const SETATTR: u32 = 4;
const READLINK: u32 = 5;
const SYMLINK: u32 = 6;
const MKNOD: u32 = 8;
const MKDIR: u32 = 9;
const UNLINK: u32 = 10;
const RMDIR: u32 = 11;
const RENAME: u32 = 12;
const LINK: u32 = 13;
const OPEN: u32 = 14;
const READ: u32 = 15;
const WRITE: u32 = 16;
const STATFS: u32 = 17;
const RELEASE: u32 = 18;
const FSYNC: u32 = 20;
const SETXATTR: u32 = 21;
const GETXATTR: u32 = 22;
const LISTXATTR: u32 = 23;
const REMOVEXATTR: u32 = 24;
const FLUSH: u32 = 25;
const INIT: u32 = 26;
const OPENDIR: u32 = 27;
const READDIR: u32 = 28;
const RELEASEDIR: u32 = 29;
const FSYNCDIR: u32 = 30;
const GETLK: u32 = 31;
const SETLK: u32 = 32;
const SETLKW: u32 = 33;
const CREATE: u32 = 35;
const INTERRUPT: u32 = 36;
const DESTROY: u32 = 38;
const BATCH_FORGET: u32 = 42;
const FALLOCATE: u32 = 43;
const RENAME2: u32 = 45;
/// Every request that would change a file or a directory.
const WRITES: [u32; 17] = [
    SETATTR,
    SYMLINK,
    MKNOD,
    MKDIR,
    UNLINK,
    RMDIR,
    RENAME,
    LINK,
    WRITE,
    SETXATTR,
    REMOVEXATTR,
    CREATE,
    FALLOCATE,
    RENAME2,
    47, // COPY_FILE_RANGE
    51, // TMPFILE
    48, // SETUPMAPPING
];

/// `FUSE_AUTO_INVAL_DATA`: the guest drops a file's cached pages when its
/// time changes, so a file changed on the host reads as it is now.
const AUTO_INVAL_DATA: u32 = 1 << 12;
/// The guest passes its POSIX locks and its `flock`s here.
const POSIX_LOCKS: u32 = 1 << 1;
const FLOCK_LOCKS: u32 = 1 << 10;
/// A lock request that is a `flock`.
const LK_FLOCK: u32 = 1;

// `SETATTR`'s fields, from `struct fuse_setattr_in`.
const FATTR_MODE: u32 = 1 << 0;
const FATTR_UID: u32 = 1 << 1;
const FATTR_GID: u32 = 1 << 2;
const FATTR_SIZE: u32 = 1 << 3;
const FATTR_ATIME: u32 = 1 << 4;
const FATTR_MTIME: u32 = 1 << 5;
const FATTR_FH: u32 = 1 << 6;
const FATTR_ATIME_NOW: u32 = 1 << 7;
const FATTR_MTIME_NOW: u32 = 1 << 8;

/// The entries of a git directory that git reads to run hooks and
/// configured commands, folded.
const GIT_FILES: [&str; 5] = ["config", "config.worktree", "commondir", "gitdir", "hooks"];
const AGENTFILES: [&str; 2] = ["agentfile", "agentfile.lock"];
const DOT_GIT: &str = ".git";
/// The entries git finds a bare repository by, folded.
const BARE: [&str; 4] = ["head", "objects", "refs", "commondir"];

/// Where a file sits, for what an `rw` share protects. It follows from the
/// place of the directory above, and the file's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Plain,
    /// A git directory. A `nested` one is beneath `modules` or `worktrees`,
    /// where git keeps other git directories, possibly under names with
    /// several parts, so every directory beneath it counts as one too.
    Git {
        nested: bool,
    },
    /// A git directory by what it holds, as git finds a bare repository.
    Bare,
    /// `modules` or `worktrees` in a git directory.
    Holder,
    /// Read-only, with everything beneath it.
    Fixed,
}

impl Place {
    /// The place of `name` in a directory at this place.
    fn of(self, name: &[u8]) -> Place {
        let folded = fold(name);
        match (self, folded.as_deref()) {
            (Place::Fixed, _) => Place::Fixed,
            (_, Some(name)) if AGENTFILES.contains(&name) => Place::Fixed,
            (_, Some(DOT_GIT)) => Place::Git { nested: false },
            (Place::Git { .. } | Place::Bare, Some(name)) if GIT_FILES.contains(&name) => {
                Place::Fixed
            }
            (Place::Git { .. } | Place::Bare, Some("modules" | "worktrees")) => Place::Holder,
            (Place::Holder | Place::Git { nested: true }, _) => Place::Git { nested: true },
            _ => Place::Plain,
        }
    }

    /// The place of the file `name` is, with the file's own mode: a `.git`
    /// that isn't a directory can't be changed.
    fn of_file(self, name: &[u8], mode: u32) -> Place {
        let dot_git = fold(name).as_deref() == Some(DOT_GIT);
        match self.of(name) {
            Place::Git { .. } if dot_git && !is(mode, libc::S_IFDIR) => Place::Fixed,
            place => place,
        }
    }

    /// Whether the entry `name` in a directory at this place can't be made,
    /// removed, or renamed.
    fn fixes(self, name: &[u8]) -> bool {
        self.of(name) == Place::Fixed || fold(name).as_deref() == Some(DOT_GIT)
    }

    /// Whether the entry `name` in a directory at this place can't be
    /// removed, or moved out of it. A bare repository keeps what git finds
    /// it by.
    fn keeps(self, name: &[u8]) -> bool {
        self.fixes(name)
            || self == Place::Bare && fold(name).is_some_and(|name| BARE.contains(&name.as_str()))
    }

    /// Whether making the entry `name` in `directory`, at this place, makes
    /// it a bare repository, as git finds one. Its entries match folded, and
    /// a directory that can't be listed counts as one that would be.
    fn completes(self, directory: BorrowedFd, name: &[u8]) -> bool {
        let Some(made) = fold(name).filter(|name| BARE.contains(&name.as_str())) else {
            return false;
        };
        if !matches!(self, Place::Plain | Place::Holder) {
            return false;
        }
        let Some(held) = folded_entries(directory) else {
            return true;
        };
        bare(|entry| {
            let entry = fold(entry.to_bytes()).unwrap_or_default();
            entry == made || held.contains(&entry)
        })
    }

    /// Whether a file of `mode` may land at `name` in a directory at this
    /// place. A directory or a symlink lands only where git looks for no
    /// git directory, so nothing the agent wrote becomes one, or leads to
    /// one.
    fn takes(self, name: &[u8], mode: u32) -> bool {
        let leads = is(mode, libc::S_IFDIR) || is(mode, libc::S_IFLNK);
        !leads || self.of(name) == Place::Plain
    }
}

/// Whether a directory holds what git finds a bare repository by: `HEAD`,
/// and either `commondir` or both `objects` and `refs`. `holds` says
/// whether it holds an entry.
fn bare(holds: impl Fn(&CStr) -> bool) -> bool {
    holds(c"HEAD") && (holds(c"commondir") || holds(c"objects") && holds(c"refs"))
}

/// Whether `directory` holds the entry `name`, of any kind. An entry that
/// can't be looked for counts as held.
fn holds(directory: BorrowedFd, name: &CStr) -> bool {
    let found = sys::open_beneath(directory, name, libc::O_PATH | libc::O_NOFOLLOW);
    !matches!(found, Err(error) if error.raw_os_error() == Some(libc::ENOENT))
}

/// Calls `visit` for each entry name in `directory`, up to `batches`
/// `getdents64` reads of `chunk` bytes (or until EOF when `batches` is
/// `None`), stopping early on `ControlFlow::Break`. Returns `None` if
/// `directory` can't be read.
fn visit_entries<T>(
    directory: BorrowedFd,
    chunk: usize,
    batches: Option<usize>,
    mut visit: impl FnMut(&CStr) -> std::ops::ControlFlow<T>,
) -> Option<Option<T>> {
    let mut raw = vec![0; chunk];
    let mut offset = 0;
    for batch in 0.. {
        if batches.is_some_and(|limit| batch >= limit) {
            return Some(None);
        }
        let len = sys::read_directory(directory, &mut raw, offset).ok()?;
        if len == 0 {
            return Some(None);
        }
        let mut at = 0;
        // `struct linux_dirent64`: inode, offset, record length, type, name.
        while at + 19 < len {
            offset = u64_at(&raw, at + 8)?;
            let record = usize::from(u16::from_le_bytes([raw[at + 16], raw[at + 17]]));
            let name = (record > 19)
                .then(|| raw.get(at + 19..at + record))
                .flatten()?;
            let name = CStr::from_bytes_until_nul(name).ok()?;
            if let std::ops::ControlFlow::Break(found) = visit(name) {
                return Some(Some(found));
            }
            at += record;
        }
    }
    Some(None)
}

/// Which of the entries git finds a bare repository by `directory` holds,
/// folded, or `None` if it can't be listed.
fn folded_entries(directory: BorrowedFd) -> Option<BTreeSet<String>> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY;
    let fd = sys::open_beneath(directory, c".", flags).ok()?;
    let mut names = BTreeSet::new();
    visit_entries(fd.as_fd(), MAX_READ, None, |name| {
        let name = fold(name.to_bytes()).unwrap_or_default();
        if BARE.contains(&name.as_str()) {
            names.insert(name);
        }
        std::ops::ControlFlow::<()>::Continue(())
    })?;
    Some(names)
}

/// Appends `name` as a case-insensitive filesystem compares it: Unicode
/// lowercase, the characters that fold to ASCII letters or sequences of
/// them, and without Unicode `Default_Ignorable_Code_Point`s that HFS+,
/// APFS, and Linux casefold ignore.
fn fold_str(name: &str, out: &mut Vec<u8>) {
    let mut utf8 = [0; 4];
    for c in name.chars() {
        match c {
            // Unicode `Default_Ignorable_Code_Point` ranges.
            '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fff8}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}' => {}
            // The Kelvin sign, the long s, sharp s, and final sigma.
            '\u{212a}' => out.push(b'k'),
            '\u{017f}' => out.push(b's'),
            '\u{00df}' | '\u{1e9e}' => out.extend_from_slice(b"ss"),
            '\u{03c2}' => out.extend_from_slice("\u{03c3}".as_bytes()),
            // Ligatures that fold to more than one letter.
            '\u{fb00}' => out.extend_from_slice(b"ff"),
            '\u{fb01}' => out.extend_from_slice(b"fi"),
            '\u{fb02}' => out.extend_from_slice(b"fl"),
            '\u{fb03}' => out.extend_from_slice(b"ffi"),
            '\u{fb04}' => out.extend_from_slice(b"ffl"),
            '\u{fb05}' | '\u{fb06}' => out.extend_from_slice(b"st"),
            c => {
                for lower in c.to_lowercase() {
                    out.extend_from_slice(lower.encode_utf8(&mut utf8).as_bytes());
                }
            }
        }
    }
}

/// A name as a case-insensitive filesystem compares it, as far as the names
/// protected here go, without trailing dots, which vfat and exFAT ignore.
/// `None` for a name that isn't UTF-8, which is none of them.
fn fold(name: &[u8]) -> Option<String> {
    let name = std::str::from_utf8(name).ok()?;
    let mut out = Vec::with_capacity(name.len());
    fold_str(name, &mut out);
    while out.last() == Some(&b'.') {
        out.pop();
    }
    String::from_utf8(out).ok()
}

/// `name` folded for case-insensitive comparison, keeping any non-UTF-8
/// bytes as they are.
fn fold_bytes(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len());
    for chunk in name.utf8_chunks() {
        fold_str(chunk.valid(), &mut out);
        out.extend_from_slice(chunk.invalid());
    }
    out
}

/// A host file the guest has looked up.
struct Node {
    /// The file itself, opened with `O_PATH`, so it reads nothing.
    fd: Rc<OwnedFd>,
    /// The directory it was found in, and its name there, which opening it
    /// for reading starts from.
    parent: Rc<OwnedFd>,
    name: CString,
    mode: u32,
    device: u64,
    inode: u64,
    lookups: u64,
    place: Place,
    /// The file, open as it was when the agent took away a permission of
    /// its owner's that the server can't open it again without. Its mode
    /// and times change through this until the agent gives that back.
    kept: Option<OwnedFd>,
    /// The agent removed the file's last name, beneath the root. No name
    /// can lead to it again.
    unlinked: bool,
}

/// A file or a directory the guest has open.
struct Handle {
    fd: OwnedFd,
    node: u64,
}

/// One share: its root, and what the guest holds of it.
struct Share {
    root: Rc<OwnedFd>,
    owner: Owner,
    read_only: bool,
    /// For a file share, the file's name in the root, and the file, opened
    /// with `O_PATH`. The share shows that file alone, and no other the
    /// name comes to lead to.
    only: Option<(CString, OwnedFd)>,
    /// `/proc/self/fd`, opened with `O_PATH` before the process is
    /// confined, so the server can read where a file it holds is now. The
    /// root already leads there, by `..`, so it reaches nothing more.
    descriptors: OwnedFd,
    nodes: BTreeMap<u64, Node>,
    /// The node each host file has, by device and inode.
    known: BTreeMap<(u64, u64), u64>,
    handles: BTreeMap<u64, Handle>,
    /// The file that holds each guest lock owner's POSIX locks, by node and
    /// owner.
    locks: BTreeMap<(u64, u64), OwnedFd>,
    next_node: u64,
    next_handle: u64,
}

/// Answers every share's requests.
pub struct Server {
    shares: Vec<Served>,
    /// Each share's `PERMISSIONS` rules, if it has any, in share order.
    rules: Vec<Option<rules::Rules>>,
}

/// A share, as the server serves it.
enum Served {
    /// The host's own files, read-only or read-write.
    Direct(Share),
    /// A copy-on-write share, or a share of kept state.
    CopyOnWrite(cow::Cow),
}

/// The request's fields that every answer depends on.
struct Request<'a> {
    opcode: u32,
    unique: u64,
    node: u64,
    body: &'a [u8],
}

type Answer = Result<Vec<u8>, i32>;

fn errno(error: io::Error) -> i32 {
    error.raw_os_error().unwrap_or(libc::EIO)
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

/// The agent's uid and gid in the guest.
const AGENT: u32 = 1000;
/// `nobody`, the owner the guest sees for every other uid and gid.
const NOBODY: u32 = 65534;

/// Who owns a file, as the guest sees it. The guest checks each access
/// against the owner the server reports, so the server's own user and
/// group appear as the agent's. Every other owner appears as `nobody`, as
/// in a user namespace, so none of them passes for the agent.
#[derive(Clone, Copy)]
struct Owner {
    uid: u32,
    gid: u32,
}

impl Owner {
    fn of_server() -> Self {
        // SAFETY: both calls take nothing, and can't fail.
        unsafe {
            Self {
                uid: libc::geteuid(),
                gid: libc::getegid(),
            }
        }
    }

    fn guest(self, stat: &libc::stat) -> (u32, u32) {
        let one = |host: u32, mine: u32| if host == mine { AGENT } else { NOBODY };
        (one(stat.st_uid, self.uid), one(stat.st_gid, self.gid))
    }
}

/// The nodes a `BATCH_FORGET` forgets, each with how many lookups it
/// forgets.
fn forgets(body: &[u8]) -> impl Iterator<Item = (u64, u64)> + '_ {
    let count = u32_at(body, 0).unwrap_or(0) as usize;
    let forgets = body.get(8..).unwrap_or(&[]).as_chunks::<16>().0;
    (forgets.iter().take(count)).map_while(|one| Some((u64_at(one, 0)?, u64_at(one, 8)?)))
}

/// A path beneath a share's root, then `name` beneath it. The root's path
/// is empty.
fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    match dir.is_empty() {
        true => name.to_vec(),
        false => [dir, b"/", name].concat(),
    }
}

/// Whether `path` is beneath `dir`, where both are paths beneath a share's
/// root.
fn beneath(path: &[u8], dir: &[u8]) -> bool {
    match dir.is_empty() {
        true => !path.is_empty(),
        false => path.len() > dir.len() && path.starts_with(dir) && path[dir.len()] == b'/',
    }
}

/// `struct fuse_attr`.
fn attr(stat: &libc::stat, owner: Owner) -> Vec<u8> {
    let mut out = Vec::with_capacity(88);
    out.extend(stat.st_ino.to_le_bytes());
    out.extend((stat.st_size as u64).to_le_bytes());
    out.extend((stat.st_blocks as u64).to_le_bytes());
    out.extend((stat.st_atime as u64).to_le_bytes());
    out.extend((stat.st_mtime as u64).to_le_bytes());
    out.extend((stat.st_ctime as u64).to_le_bytes());
    out.extend((stat.st_atime_nsec as u32).to_le_bytes());
    out.extend((stat.st_mtime_nsec as u32).to_le_bytes());
    out.extend((stat.st_ctime_nsec as u32).to_le_bytes());
    out.extend(stat.st_mode.to_le_bytes());
    out.extend((stat.st_nlink as u32).to_le_bytes());
    let (uid, gid) = owner.guest(stat);
    out.extend(uid.to_le_bytes());
    out.extend(gid.to_le_bytes());
    out.extend((stat.st_rdev as u32).to_le_bytes());
    out.extend((stat.st_blksize as u32).to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out
}

/// `struct fuse_entry_out` or `struct fuse_attr_out`, with no time to
/// cache, so the guest asks again each time and sees the host's changes.
fn entry(node: u64, stat: &libc::stat, owner: Owner) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend(node.to_le_bytes());
    out.extend([0; 32]);
    out.extend(attr(stat, owner));
    out
}

fn attr_out(stat: &libc::stat, owner: Owner) -> Vec<u8> {
    let mut out = vec![0; 16];
    out.extend(attr(stat, owner));
    out
}

fn open_out(handle: u64) -> Vec<u8> {
    let mut out = handle.to_le_bytes().to_vec();
    out.extend([0; 8]);
    out
}

fn is(mode: u32, kind: u32) -> bool {
    mode & libc::S_IFMT == kind
}

/// A name the guest looks up, which must name one entry of a directory.
fn entry_name(body: &[u8]) -> Result<CString, i32> {
    let name = CStr::from_bytes_until_nul(body).map_err(|_| libc::EINVAL)?;
    let bytes = name.to_bytes();
    if bytes.is_empty() || bytes.len() > NAME_MAX || bytes.contains(&b'/') {
        return Err(libc::EINVAL);
    }
    if bytes == b"." || bytes == b".." {
        return Err(libc::ENOENT);
    }
    Ok(name.to_owned())
}

/// Two names, one after the other, as a rename sends them.
fn two_names(body: &[u8]) -> Result<(CString, CString), i32> {
    let first = entry_name(body)?;
    let rest = body.get(first.as_bytes().len() + 1..).ok_or(libc::EINVAL)?;
    Ok((first, entry_name(rest)?))
}

/// The flags of a guest's open that reach the host. The rest can't apply to
/// a file that exists, or are the server's to choose. Access mode 3 asks
/// for both permissions and grants neither, and the server's filter
/// refuses it, so the server reads and writes instead. The guest's kernel
/// still lets that file do neither.
fn open_flags(flags: i32) -> i32 {
    let access = match flags & libc::O_ACCMODE {
        libc::O_ACCMODE => libc::O_RDWR,
        access => access,
    };
    access | flags & (libc::O_APPEND | libc::O_TRUNC) | libc::O_NOFOLLOW | libc::O_NONBLOCK
}

fn writes(flags: i32) -> bool {
    flags & libc::O_ACCMODE != libc::O_RDONLY || flags & (libc::O_TRUNC | libc::O_APPEND) != 0
}

/// Whether a file can't change in place because it has another name, which
/// may be a protected one the guest hasn't looked up.
fn aliased(stat: &libc::stat) -> bool {
    !is(stat.st_mode, libc::S_IFDIR) && stat.st_nlink > 1
}

/// A time from `SETATTR`, or the one that leaves it as it is.
fn time(valid: u32, set: u32, now: u32, seconds: u64, nanoseconds: u32) -> libc::timespec {
    let nanoseconds = if valid & now != 0 {
        libc::UTIME_NOW
    } else if valid & set != 0 {
        i64::from(nanoseconds)
    } else {
        libc::UTIME_OMIT
    };
    libc::timespec {
        tv_sec: seconds as i64,
        tv_nsec: nanoseconds,
    }
}

/// The lock a `struct fuse_lk_in` asks about, from offset 16: its range,
/// where an end of `OFFSET_MAX` is the end of the file, and its kind.
fn lock_of(body: &[u8]) -> Result<libc::flock, i32> {
    let start = u64_at(body, 16).ok_or(libc::EINVAL)?;
    let end = u64_at(body, 24).ok_or(libc::EINVAL)?;
    let kind = u32_at(body, 32).ok_or(libc::EINVAL)?;
    let start = i64::try_from(start).map_err(|_| libc::EINVAL)?;
    let len = match i64::try_from(end) {
        Ok(i64::MAX) | Err(_) => 0,
        Ok(end) if end < start => return Err(libc::EINVAL),
        Ok(end) => end - start + 1,
    };
    let kind = match kind {
        0 => libc::F_RDLCK,
        1 => libc::F_WRLCK,
        2 => libc::F_UNLCK,
        _ => return Err(libc::EINVAL),
    };
    // SAFETY: `struct flock` is plain data, valid when zeroed.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = kind as i16;
    lock.l_whence = libc::SEEK_SET as i16;
    lock.l_start = start;
    lock.l_len = len;
    Ok(lock)
}

/// The error for a lock that another holds. A guest that would wait gets
/// `EOPNOTSUPP`, because the server answers one request at a time.
fn busy(error: io::Error, wait: bool) -> i32 {
    match errno(error) {
        libc::EAGAIN | libc::EACCES if wait => libc::EOPNOTSUPP,
        libc::EAGAIN | libc::EACCES => libc::EAGAIN,
        error => error,
    }
}

/// `/proc/self/fd`, opened with `O_PATH`. Open it before the process is
/// confined, because the filter refuses an open by a path from the top.
fn descriptors() -> io::Result<OwnedFd> {
    let open = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open("/proc/self/fd")?;
    Ok(open.into())
}

impl Share {
    fn new(
        root: OwnedFd,
        file: Option<CString>,
        read_only: bool,
        place: Place,
        owner: Owner,
    ) -> io::Result<Self> {
        let stat = sys::fstat(root.as_fd())?;
        if !is(stat.st_mode, libc::S_IFDIR) {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        let only = match file {
            None => None,
            Some(name) => {
                let flags = libc::O_PATH | libc::O_NOFOLLOW;
                let fd = sys::open_beneath(root.as_fd(), &name, flags)?;
                let mode = sys::fstat(fd.as_fd())?.st_mode;
                if is(mode, libc::S_IFDIR) || is(mode, libc::S_IFLNK) {
                    return Err(io::Error::other("a file share's file isn't a file"));
                }
                Some((name, fd))
            }
        };
        let descriptors = descriptors()?;
        let root = Rc::new(root);
        let node = Node {
            fd: Rc::clone(&root),
            parent: Rc::clone(&root),
            name: c".".to_owned(),
            mode: stat.st_mode,
            device: stat.st_dev,
            inode: stat.st_ino,
            lookups: 1,
            place,
            kept: None,
            unlinked: false,
        };
        Ok(Self {
            root,
            owner,
            read_only,
            only,
            descriptors,
            nodes: BTreeMap::from([(ROOT, node)]),
            known: BTreeMap::from([((stat.st_dev, stat.st_ino), ROOT)]),
            handles: BTreeMap::new(),
            locks: BTreeMap::new(),
            next_node: ROOT + 1,
            next_handle: 1,
        })
    }

    /// Whether this is an `ro` share and `request` would change it, which
    /// fails with `EROFS` before anything else.
    fn refuses_as_read_only(&self, request: &Request) -> bool {
        let opened = |flags: u32| request.opcode == OPEN && writes(flags as i32);
        self.read_only
            && (WRITES.contains(&request.opcode) || u32_at(request.body, 0).is_some_and(opened))
    }

    fn node(&self, node: u64) -> Result<&Node, i32> {
        self.nodes.get(&node).ok_or(libc::ESTALE)
    }

    /// A directory node's descriptor and place, while it is beneath the
    /// root. In a share that can change, a plain directory that holds what
    /// git finds a bare repository by is a git directory, from the moment
    /// it does.
    fn directory(&self, node: u64) -> Result<(Rc<OwnedFd>, Place), i32> {
        let found = self.node(node)?;
        if !is(found.mode, libc::S_IFDIR) {
            return Err(libc::ENOTDIR);
        }
        self.served(&found.fd)?;
        let place = match found.place {
            Place::Plain if !self.read_only && bare(|entry| holds(found.fd.as_fd(), entry)) => {
                Place::Bare
            }
            place => place,
        };
        Ok((Rc::clone(&found.fd), place))
    }

    /// Refuses a directory that the host has moved out from under the
    /// root, as if it were gone. The identity of each directory above it is
    /// read in turn, by a path of `..` names, until the root, or the top of
    /// the host's tree. Every so many directories, the walk opens the one it
    /// reached, with `O_PATH`, and goes on from there. While the host moves
    /// a directory the walk has passed, a path can lead past the root, so a
    /// walk that fails is made again, opening each directory it reaches. A
    /// directory with no search permission can't be walked up from, so for
    /// one the guest knows, its name shows where it is, once in each walk.
    fn served(&self, directory: &OwnedFd) -> Result<(), i32> {
        if directory.as_raw_fd() == self.root.as_raw_fd() {
            return Ok(());
        }
        self.walk_up(directory, sys::MOST_LEVELS)
            .or_else(|_| self.walk_up(directory, 1))
    }

    /// The walk that `served` makes from `directory`, which opens the
    /// directory it reached every `most` directories.
    fn walk_up(&self, directory: &OwnedFd, most: usize) -> Result<(), i32> {
        let root = self.node(ROOT)?;
        let root = (root.device, root.inode);
        let mut here = file_id(directory.as_fd())?;
        // What the walk goes up from, if not `directory`, and how far above
        // it `here` is.
        let mut above: Option<Rc<OwnedFd>> = None;
        let mut levels = 0;
        let mut named = Vec::new();
        while here != root {
            let from = above.as_deref().map_or(directory.as_fd(), AsFd::as_fd);
            if levels == most {
                let up = Rc::new(sys::above(from, levels).map_err(errno)?);
                (here, above, levels) = (file_id(up.as_fd())?, Some(up), 0);
                continue;
            }
            let next = match sys::stat_above(from, levels + 1).map_err(errno) {
                Ok(up) => {
                    levels += 1;
                    GOING_UP.with(|going_up| going_up.borrow_mut().as_mut().map(|hook| hook()));
                    (up.st_dev, up.st_ino)
                }
                Err(libc::EACCES) if !named.contains(&here) => {
                    named.push(here);
                    let found = self.known.get(&here).and_then(|node| self.nodes.get(node));
                    let found = found.ok_or(libc::EACCES)?;
                    let flags = libc::O_PATH | libc::O_NOFOLLOW;
                    let fd = sys::open_beneath(found.parent.as_fd(), &found.name, flags);
                    if file_id(fd.map_err(errno)?.as_fd())? != here {
                        return Err(libc::ENOENT);
                    }
                    (above, levels) = (Some(Rc::clone(&found.parent)), 0);
                    file_id(found.parent.as_fd())?
                }
                Err(error) => return Err(error),
            };
            if next == here {
                return Err(libc::ENOENT);
            }
            here = next;
        }
        Ok(())
    }

    /// A node's attributes, while it is beneath the root.
    fn getattr(&self, node: u64) -> Answer {
        let found = self.node(node)?;
        match is(found.mode, libc::S_IFDIR) {
            true => self.served(&found.fd)?,
            false => self.still_beneath(found)?,
        }
        let stat = sys::fstat(found.fd.as_fd()).map_err(errno)?;
        Ok(attr_out(&stat, self.owner))
    }

    /// Refuses a file node that the host has moved out from under the
    /// root. It is beneath it while the name it was found by leads to it,
    /// and once the host renames it, while the path it has now does. A path
    /// can name a place beneath the root that isn't, past the top of a bind
    /// mount, so it counts once it leads to the file. In a directory with
    /// no search permission, where neither can be checked, the path must be
    /// the directory's and the name. A file with no name left counts only
    /// if the agent removed its last name, because once the host removes
    /// it, its last path can name a place beneath the root it wasn't in. A
    /// file share's file is the one at its name, as for `LOOKUP`.
    fn still_beneath(&self, found: &Node) -> Result<(), i32> {
        let served = self.served(&found.parent);
        let named = served.and_then(|()| still_the_file(&found.fd, &found.parent, &found.name));
        if named.is_ok() || self.only.is_some() {
            return named.map(drop);
        }
        if found.unlinked {
            return Ok(());
        }
        let path = |fd: BorrowedFd| {
            let number = CString::new(fd.as_raw_fd().to_string()).map_err(|_| libc::EIO)?;
            sys::readlink(self.descriptors.as_fd(), &number).map_err(errno)
        };
        let file = path(found.fd.as_fd())?;
        if served.is_ok() && matches!(named, Err(libc::EACCES)) {
            let parent = path(found.parent.as_fd())?;
            let parent = parent.strip_suffix(b"/").unwrap_or(&parent);
            let there = [parent, b"/", found.name.to_bytes()].concat();
            if file == there {
                return Ok(());
            }
        }
        let root = path(self.root.as_fd())?;
        let root = root.strip_suffix(b"/").unwrap_or(&root);
        let rest = file
            .strip_prefix(root)
            .and_then(|rest| rest.strip_prefix(b"/"));
        let rest = rest.ok_or(libc::ENOENT)?;
        let rest = CString::new(rest).map_err(|_| libc::ENOENT)?;
        still_the_file(&found.fd, &self.root, &rest).map(drop)
    }

    fn handle(&self, body: &[u8]) -> Result<&Handle, i32> {
        let handle = u64_at(body, 0).ok_or(libc::EINVAL)?;
        self.handles.get(&handle).ok_or(libc::EBADF)
    }

    fn add_handle(&mut self, fd: OwnedFd, node: u64) -> u64 {
        let handle = self.next_handle;
        self.next_handle += 1;
        self.handles.insert(handle, Handle { fd, node });
        handle
    }

    /// Opens the file a node is, by the name it was last found by, and
    /// checks that the name still leads to it.
    fn reopen(&self, found: &Node, flags: i32) -> Result<OwnedFd, i32> {
        // Landlock refuses any other file, so this one is told apart first.
        if let Some((_, file)) = &self.only {
            still_the_file(file, &found.parent, &found.name)?;
        }
        self.served(&found.parent)?;
        let fd = sys::open_beneath(found.parent.as_fd(), &found.name, flags).map_err(errno)?;
        if file_id(fd.as_fd())? != (found.device, found.inode) {
            return Err(libc::ESTALE);
        }
        Ok(fd)
    }

    /// Gives the guest a node for `name` in `directory`, and answers with
    /// its entry. `fd` is the file, with `O_PATH`, and `place` is the
    /// directory's. A file the server knows keeps its node, and a fixed one
    /// stays fixed, whichever name it is found by.
    fn remember(
        &mut self,
        directory: Rc<OwnedFd>,
        place: Place,
        name: CString,
        fd: OwnedFd,
    ) -> Answer {
        let stat = sys::fstat(fd.as_fd()).map_err(errno)?;
        let place = place.of_file(name.as_bytes(), stat.st_mode);
        let key = (stat.st_dev, stat.st_ino);
        if let Some(&found) = self.known.get(&key) {
            let node = self.nodes.get_mut(&found).ok_or(libc::EIO)?;
            node.lookups = node.lookups.saturating_add(1);
            if found != ROOT {
                // A file opens from the name it was last found by, and its
                // descriptor shows where that name is. A directory has one
                // name, and its children hold its descriptor.
                if !is(node.mode, libc::S_IFDIR) {
                    node.fd = Rc::new(fd);
                }
                node.parent = directory;
                node.name = name;
                if node.place != Place::Fixed {
                    node.place = place;
                }
            }
            return Ok(entry(found, &stat, self.owner));
        }
        let id = self.next_node;
        self.next_node += 1;
        self.known.insert(key, id);
        self.nodes.insert(
            id,
            Node {
                fd: Rc::new(fd),
                parent: directory,
                name,
                mode: stat.st_mode,
                device: stat.st_dev,
                inode: stat.st_ino,
                lookups: 1,
                place,
                kept: None,
                unlinked: false,
            },
        );
        Ok(entry(id, &stat, self.owner))
    }

    /// Answers with the entry for `name` in the directory `parent`.
    fn lookup(&mut self, parent: u64, body: &[u8]) -> Answer {
        let name = entry_name(body)?;
        if let Some((only, file)) = &self.only
            && parent == ROOT
        {
            if name != *only {
                return Err(libc::ENOENT);
            }
            // The file that was checked is the one the guest gets.
            let fd = still_the_file(file, &self.root, &name)?;
            let (root, place) = (Rc::clone(&self.root), self.node(ROOT)?.place);
            return self.remember(root, place, name, fd);
        }
        let (directory, place) = self.directory(parent)?;
        self.found(directory, place, name)
    }

    /// Answers with the entry for `name` in `directory`, whose place is
    /// `place`.
    fn found(&mut self, directory: Rc<OwnedFd>, place: Place, name: CString) -> Answer {
        let flags = libc::O_PATH | libc::O_NOFOLLOW;
        let fd = sys::open_beneath(directory.as_fd(), &name, flags).map_err(errno)?;
        self.remember(directory, place, name, fd)
    }

    fn forget(&mut self, node: u64, count: u64) {
        if node == ROOT {
            return;
        }
        let Some(found) = self.nodes.get_mut(&node) else {
            return;
        };
        found.lookups = found.lookups.saturating_sub(count);
        if found.lookups == 0 {
            let key = (found.device, found.inode);
            self.nodes.remove(&node);
            self.known.remove(&key);
            self.locks.retain(|(locked, _), _| *locked != node);
        }
    }

    fn open(&mut self, node: u64, body: &[u8]) -> Answer {
        let flags = u32_at(body, 0).ok_or(libc::EINVAL)? as i32;
        let found = self.node(node)?;
        if !is(found.mode, libc::S_IFREG) {
            return Err(libc::EINVAL);
        }
        if writes(flags) && found.place == Place::Fixed {
            return Err(libc::EPERM);
        }
        // The name may have moved on to another file since the lookup, so
        // the file is truncated only once it is known to be this one.
        let fd = self.reopen(found, open_flags(flags) & !libc::O_TRUNC)?;
        if writes(flags) && aliased(&sys::fstat(fd.as_fd()).map_err(errno)?) {
            return Err(libc::EPERM);
        }
        if flags & libc::O_TRUNC != 0 {
            sys::ftruncate(fd.as_fd(), 0).map_err(errno)?;
        }
        Ok(open_out(self.add_handle(fd, node)))
    }

    fn opendir(&mut self, node: u64) -> Answer {
        let found = self.node(node)?;
        if !is(found.mode, libc::S_IFDIR) {
            return Err(libc::ENOTDIR);
        }
        self.served(&found.fd)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY;
        let fd = sys::open_beneath(found.fd.as_fd(), c".", flags).map_err(errno)?;
        Ok(open_out(self.add_handle(fd, node)))
    }

    fn read(&self, body: &[u8]) -> Answer {
        let fd = self.handle(body)?.fd.as_fd();
        let offset = u64_at(body, 8).ok_or(libc::EINVAL)?;
        let size = u32_at(body, 16).ok_or(libc::EINVAL)? as usize;
        let mut data = vec![0; size.min(MAX_READ)];
        let len = sys::pread(fd, &mut data, offset).map_err(errno)?;
        data.truncate(len);
        Ok(data)
    }

    /// Lists a directory as `struct fuse_dirent`s, from the offset the last
    /// listing ended at, as many as fit in the size the guest asks for.
    fn readdir(&self, body: &[u8]) -> Answer {
        let handle = self.handle(body)?;
        self.served(&self.node(handle.node)?.fd)?;
        let fd = handle.fd.as_fd();
        let offset = u64_at(body, 8).ok_or(libc::EINVAL)?;
        let size = (u32_at(body, 16).ok_or(libc::EINVAL)? as usize).min(MAX_READ);
        let mut raw = vec![0; size];
        let len = sys::read_directory(fd, &mut raw, offset).map_err(errno)?;
        let mut out = Vec::new();
        let mut at = 0;
        // `struct linux_dirent64`: inode, offset, record length, type, name.
        while at + 19 < len {
            let record = usize::from(u16::from_le_bytes([raw[at + 16], raw[at + 17]]));
            let Some(name) = (record > 19)
                .then(|| raw.get(at + 19..at + record))
                .flatten()
                .and_then(|bytes| CStr::from_bytes_until_nul(bytes).ok())
            else {
                break;
            };
            let name = name.to_bytes();
            let dirent = (24 + name.len()).next_multiple_of(8);
            if out.len() + dirent > size {
                break;
            }
            out.extend(&raw[at..at + 16]);
            out.extend((name.len() as u32).to_le_bytes());
            out.extend(u32::from(raw[at + 18]).to_le_bytes());
            out.extend(name);
            out.resize(out.len().next_multiple_of(8), 0);
            at += record;
        }
        Ok(out)
    }

    fn readlink(&self, node: u64) -> Answer {
        let found = self.node(node)?;
        if !is(found.mode, libc::S_IFLNK) {
            return Err(libc::EINVAL);
        }
        sys::readlink(found.fd.as_fd(), c"").map_err(errno)
    }

    fn statfs(&self) -> Answer {
        statfs(self.root.as_fd())
    }

    /// `struct fuse_create_in`, then the name. Answers with the entry and
    /// the open file.
    fn create(&mut self, parent: u64, body: &[u8]) -> Answer {
        let flags = u32_at(body, 0).ok_or(libc::EINVAL)? as i32;
        let mode = u32_at(body, 4).ok_or(libc::EINVAL)?;
        let umask = u32_at(body, 8).ok_or(libc::EINVAL)?;
        let name = entry_name(body.get(16..).ok_or(libc::EINVAL)?)?;
        let (directory, place) = self.directory(parent)?;
        if place.fixes(name.as_bytes()) || place.completes(directory.as_fd(), name.as_bytes()) {
            return Err(libc::EPERM);
        }
        // A file that was there is truncated only once it is known not to be
        // a fixed one.
        let truncate = flags & libc::O_TRUNC != 0;
        let flags = open_flags(flags) & !libc::O_TRUNC | flags & libc::O_EXCL;
        let fd = sys::create_beneath(directory.as_fd(), &name, flags, mode & !umask & 0o7777)
            .map_err(errno)?;
        let stat = sys::fstat(fd.as_fd()).map_err(errno)?;
        // A file that was there may be a fixed one, by another name.
        let fixed = self
            .known
            .get(&(stat.st_dev, stat.st_ino))
            .and_then(|node| self.nodes.get(node))
            .is_some_and(|node| node.place == Place::Fixed);
        if fixed || aliased(&stat) {
            return Err(libc::EPERM);
        }
        let mut out = self.found(directory, place, name)?;
        let node = u64_at(&out, 0).ok_or(libc::EIO)?;
        if self.node(node)?.inode != stat.st_ino {
            return Err(libc::ESTALE);
        }
        if truncate {
            sys::ftruncate(fd.as_fd(), 0).map_err(errno)?;
        }
        out.extend(open_out(self.add_handle(fd, node)));
        Ok(out)
    }

    /// Refuses a change through an open file that is fixed, or has gained
    /// another name since it was opened.
    fn changes(&self, handle: &Handle) -> Result<(), i32> {
        let fixed = self.node(handle.node)?.place == Place::Fixed;
        if fixed || aliased(&sys::fstat(handle.fd.as_fd()).map_err(errno)?) {
            return Err(libc::EPERM);
        }
        Ok(())
    }

    /// `struct fuse_write_in`, then the data.
    fn write(&self, body: &[u8]) -> Answer {
        let handle = self.handle(body)?;
        let offset = u64_at(body, 8).ok_or(libc::EINVAL)?;
        let size = u32_at(body, 16).ok_or(libc::EINVAL)? as usize;
        let data = body.get(40..40 + size).ok_or(libc::EINVAL)?;
        self.changes(handle)?;
        let len = sys::pwrite(handle.fd.as_fd(), data, offset).map_err(errno)?;
        let mut out = (len as u32).to_le_bytes().to_vec();
        out.extend([0; 4]);
        Ok(out)
    }

    /// `struct fuse_setattr_in`. Owners don't change, because the agent's
    /// aren't the host's.
    fn setattr(&mut self, node: u64, body: &[u8]) -> Answer {
        let field = |at| u64_at(body, at).ok_or(libc::EINVAL);
        let word = |at| u32_at(body, at).ok_or(libc::EINVAL);
        let valid = word(0)?;
        let found = self.node(node)?;
        if found.place == Place::Fixed || valid & (FATTR_UID | FATTR_GID) != 0 {
            return Err(libc::EPERM);
        }
        let directory = is(found.mode, libc::S_IFDIR);
        let mut own = None;
        let fd = if valid & FATTR_FH != 0 {
            let handle = self.handle(body.get(8..).ok_or(libc::EINVAL)?)?;
            if handle.node != node {
                return Err(libc::EBADF);
            }
            handle.fd.as_fd()
        } else {
            let open = || {
                if directory {
                    let flags = libc::O_RDONLY | libc::O_DIRECTORY;
                    self.served(&found.fd).and_then(|()| {
                        sys::open_beneath(found.fd.as_fd(), c".", flags).map_err(errno)
                    })
                } else {
                    let access = match valid & FATTR_SIZE {
                        0 => libc::O_RDONLY,
                        _ => libc::O_WRONLY,
                    };
                    self.reopen(found, access | libc::O_NOFOLLOW | libc::O_NONBLOCK)
                }
            };
            let mut opened = open();
            // A mode or times change only reads, so a file of the user's
            // that has lost a permission the host's user could give back
            // opens past its mode, still beneath the roots.
            if matches!(opened, Err(libc::EACCES))
                && found.kept.is_none()
                && valid & FATTR_SIZE == 0
            {
                opened = namespace::past_modes(open).unwrap_or(opened);
            }
            match (opened, &found.kept) {
                // Only the file the node is, still at its name beneath the
                // root, changes through what was kept. A directory with no
                // search permission can't be walked up from, so its name
                // shows where it is.
                (Err(libc::EACCES), Some(kept)) if valid & FATTR_SIZE == 0 => {
                    if node != ROOT {
                        self.reopen(found, libc::O_PATH | libc::O_NOFOLLOW)?;
                    }
                    kept.as_fd()
                }
                (opened, _) => OwnedFd::as_fd(own.insert(opened?)),
            }
        };
        if aliased(&sys::fstat(fd).map_err(errno)?) {
            return Err(libc::EPERM);
        }
        if valid & FATTR_SIZE != 0 {
            sys::ftruncate(fd, field(16)?).map_err(errno)?;
        }
        let times = FATTR_ATIME | FATTR_MTIME | FATTR_ATIME_NOW | FATTR_MTIME_NOW;
        if valid & times != 0 {
            let access = time(valid, FATTR_ATIME, FATTR_ATIME_NOW, field(32)?, word(56)?);
            let modify = time(valid, FATTR_MTIME, FATTR_MTIME_NOW, field(40)?, word(60)?);
            sys::futimens(fd, &[access, modify]).map_err(errno)?;
        }
        // The mode changes after the times, so times that fail leave no
        // permission taken away without the file kept.
        let mode = match valid & FATTR_MODE {
            0 => None,
            _ => Some(word(68)? & 0o7777),
        };
        if let Some(mode) = mode {
            sys::fchmod(fd, mode).map_err(errno)?;
        }
        let answer = attr_out(&sys::fstat(fd).map_err(errno)?, self.owner);
        if let Some(mode) = mode {
            // Opening a directory again takes searching it too.
            let needed = match directory {
                true => libc::S_IRUSR | libc::S_IXUSR,
                false => libc::S_IRUSR,
            };
            let found = self.nodes.get_mut(&node).ok_or(libc::ESTALE)?;
            found.kept = match mode & needed == needed {
                true => None,
                false => own.or(found.kept.take()),
            };
        }
        Ok(answer)
    }

    /// `struct fuse_mkdir_in`, then the name.
    fn mkdir(&mut self, parent: u64, body: &[u8]) -> Answer {
        let mode = u32_at(body, 0).ok_or(libc::EINVAL)?;
        let umask = u32_at(body, 4).ok_or(libc::EINVAL)?;
        let name = entry_name(body.get(8..).ok_or(libc::EINVAL)?)?;
        let (directory, place) = self.directory(parent)?;
        if place.fixes(name.as_bytes()) || place.completes(directory.as_fd(), name.as_bytes()) {
            return Err(libc::EPERM);
        }
        sys::mkdirat(directory.as_fd(), &name, mode & !umask & 0o7777).map_err(errno)?;
        self.found(directory, place, name)
    }

    /// The name, then the symlink's target, which only the guest resolves.
    fn symlink(&mut self, parent: u64, body: &[u8]) -> Answer {
        let name = entry_name(body)?;
        let rest = body.get(name.as_bytes().len() + 1..).ok_or(libc::EINVAL)?;
        let target = CStr::from_bytes_until_nul(rest).map_err(|_| libc::EINVAL)?;
        if target.is_empty() {
            return Err(libc::ENOENT);
        }
        let (directory, place) = self.directory(parent)?;
        if place.fixes(name.as_bytes())
            || place.completes(directory.as_fd(), name.as_bytes())
            || !place.takes(name.as_bytes(), libc::S_IFLNK)
        {
            return Err(libc::EPERM);
        }
        sys::symlinkat(target, directory.as_fd(), &name).map_err(errno)?;
        self.found(directory, place, name)
    }

    /// `struct fuse_link_in`, then the new name, in the directory `parent`.
    fn link(&mut self, parent: u64, body: &[u8]) -> Answer {
        let old = u64_at(body, 0).ok_or(libc::EINVAL)?;
        let name = entry_name(body.get(8..).ok_or(libc::EINVAL)?)?;
        let (directory, place) = self.directory(parent)?;
        let found = self.node(old)?;
        if found.place == Place::Fixed
            || is(found.mode, libc::S_IFDIR)
            || place.fixes(name.as_bytes())
            || place.completes(directory.as_fd(), name.as_bytes())
            || !place.takes(name.as_bytes(), found.mode)
        {
            return Err(libc::EPERM);
        }
        self.served(&found.parent)?;
        let inode = (found.device, found.inode);
        sys::linkat(found.parent.as_fd(), &found.name, directory.as_fd(), &name).map_err(errno)?;
        let flags = libc::O_PATH | libc::O_NOFOLLOW;
        let fd = sys::open_beneath(directory.as_fd(), &name, flags).map_err(errno)?;
        // The old name may have moved on to another file since its lookup.
        if file_id(fd.as_fd())? != inode {
            let _ = sys::unlinkat(directory.as_fd(), &name, 0);
            return Err(libc::ESTALE);
        }
        self.remember(directory, place, name, fd)
    }

    /// `UNLINK` or `RMDIR`: the name.
    fn remove(&mut self, parent: u64, body: &[u8], flags: i32) -> Answer {
        let name = entry_name(body)?;
        let (directory, place) = self.directory(parent)?;
        if place.keeps(name.as_bytes()) {
            return Err(libc::EPERM);
        }
        let file = sys::open_beneath(directory.as_fd(), &name, libc::O_PATH | libc::O_NOFOLLOW);
        sys::unlinkat(directory.as_fd(), &name, flags).map_err(errno)?;
        self.unlinked(file.ok());
        Ok(Vec::new())
    }

    /// `struct fuse_rename_in`, or with `with_flags`, `struct
    /// fuse_rename2_in`, then the old name and the new one.
    fn rename(&mut self, parent: u64, body: &[u8], with_flags: bool) -> Answer {
        let to = u64_at(body, 0).ok_or(libc::EINVAL)?;
        let (flags, names) = match with_flags {
            true => (u32_at(body, 8).ok_or(libc::EINVAL)?, body.get(16..)),
            false => (0, body.get(8..)),
        };
        if flags & !(libc::RENAME_NOREPLACE | libc::RENAME_EXCHANGE) != 0 {
            return Err(libc::EINVAL);
        }
        let (old, new) = two_names(names.ok_or(libc::EINVAL)?)?;
        let (from, from_place) = self.directory(parent)?;
        let (into, into_place) = self.directory(to)?;
        if from_place.keeps(old.as_bytes()) || into_place.fixes(new.as_bytes()) {
            return Err(libc::EPERM);
        }
        // An exchange makes no name, but it moves the entry at `new` out.
        let exchange = flags & libc::RENAME_EXCHANGE != 0;
        let refused = match exchange {
            true => into_place.keeps(new.as_bytes()),
            false => into_place.completes(into.as_fd(), new.as_bytes()),
        };
        if refused {
            return Err(libc::EPERM);
        }
        let mode = |directory: &OwnedFd, name: &CStr| {
            let flags = libc::O_PATH | libc::O_NOFOLLOW;
            let fd = sys::open_beneath(directory.as_fd(), name, flags).map_err(errno)?;
            sys::fstat(fd.as_fd())
                .map(|stat| stat.st_mode)
                .map_err(errno)
        };
        if !into_place.takes(new.as_bytes(), mode(&from, &old)?) {
            return Err(libc::EPERM);
        }
        if exchange && !from_place.takes(old.as_bytes(), mode(&into, &new)?) {
            return Err(libc::EPERM);
        }
        // A rename that replaces a file removes one of its names.
        let replaced = match exchange {
            true => None,
            false => sys::open_beneath(into.as_fd(), &new, libc::O_PATH | libc::O_NOFOLLOW).ok(),
        };
        sys::renameat2(from.as_fd(), &old, into.as_fd(), &new, flags).map_err(errno)?;
        self.unlinked(replaced);
        // The guest keeps its nodes, so each file it knows takes its new
        // name and place.
        self.moved(&into, into_place, &new);
        if exchange {
            self.moved(&from, from_place, &old);
        }
        Ok(Vec::new())
    }

    /// Marks the node of `file`, a file the agent just removed a name of
    /// beneath the root, if that was its last.
    fn unlinked(&mut self, file: Option<OwnedFd>) {
        let Some(stat) = file.and_then(|fd| sys::fstat(fd.as_fd()).ok()) else {
            return;
        };
        if stat.st_nlink != 0 {
            return;
        }
        if let Some(node) = self.known_mut(&stat) {
            node.unlinked = true;
        }
    }

    /// The node of the file `stat` is, if the guest knows it.
    fn known_mut(&mut self, stat: &libc::stat) -> Option<&mut Node> {
        let node = self.known.get(&(stat.st_dev, stat.st_ino))?;
        self.nodes.get_mut(node)
    }

    /// Gives the node of the file now at `name` in `directory` that name.
    fn moved(&mut self, directory: &Rc<OwnedFd>, place: Place, name: &CStr) {
        let flags = libc::O_PATH | libc::O_NOFOLLOW;
        let Ok(fd) = sys::open_beneath(directory.as_fd(), name, flags) else {
            return;
        };
        let Ok(stat) = sys::fstat(fd.as_fd()) else {
            return;
        };
        let Some(node) = self.known_mut(&stat) else {
            return;
        };
        if !is(node.mode, libc::S_IFDIR) {
            node.fd = Rc::new(fd);
        }
        node.parent = Rc::clone(directory);
        node.name = name.to_owned();
        if node.place != Place::Fixed {
            node.place = place.of_file(name.to_bytes(), stat.st_mode);
        }
    }

    /// `struct fuse_fallocate_in`.
    fn fallocate(&self, body: &[u8]) -> Answer {
        let handle = self.handle(body)?;
        let offset = u64_at(body, 8).ok_or(libc::EINVAL)?;
        let len = u64_at(body, 16).ok_or(libc::EINVAL)?;
        let mode = u32_at(body, 24).ok_or(libc::EINVAL)? as i32;
        self.changes(handle)?;
        sys::fallocate(handle.fd.as_fd(), mode, offset, len).map_err(errno)?;
        Ok(Vec::new())
    }

    /// `struct fuse_fsync_in`. An `ro` share has nothing to write back.
    fn fsync(&self, body: &[u8]) -> Answer {
        if self.read_only {
            return Ok(Vec::new());
        }
        let handle = self.handle(body)?;
        let data_only = u32_at(body, 8).ok_or(libc::EINVAL)? & 1 != 0;
        sys::fsync(handle.fd.as_fd(), data_only).map_err(errno)?;
        Ok(Vec::new())
    }

    /// The file that holds `owner`'s POSIX locks on `node`, opened the first
    /// time the owner locks it. It is open for writing where the share
    /// allows that, so a write lock can be taken.
    fn lock_file(&mut self, node: u64, owner: u64) -> Result<BorrowedFd<'_>, i32> {
        if !self.locks.contains_key(&(node, owner)) {
            let found = self.node(node)?;
            if !is(found.mode, libc::S_IFREG) {
                return Err(libc::EINVAL);
            }
            let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
            let read = || self.reopen(found, libc::O_RDONLY | flags);
            let fd = match !self.read_only && found.place != Place::Fixed {
                true => self
                    .reopen(found, libc::O_RDWR | flags)
                    .or_else(|_| read())?,
                false => read()?,
            };
            self.locks.insert((node, owner), fd);
        }
        self.locks
            .get(&(node, owner))
            .map(AsFd::as_fd)
            .ok_or(libc::EIO)
    }

    /// `struct fuse_lk_in`: the handle, the owner, the lock, and its flags.
    fn setlk(&mut self, body: &[u8], wait: bool) -> Answer {
        let handle = self.handle(body)?;
        let owner = u64_at(body, 8).ok_or(libc::EINVAL)?;
        let flags = u32_at(body, 40).ok_or(libc::EINVAL)?;
        let mut lock = lock_of(body)?;
        if flags & LK_FLOCK != 0 {
            let operation = match i32::from(lock.l_type) {
                libc::F_RDLCK => libc::LOCK_SH,
                libc::F_WRLCK => libc::LOCK_EX,
                _ => libc::LOCK_UN,
            };
            sys::flock(handle.fd.as_fd(), operation | libc::LOCK_NB)
                .map_err(|error| busy(error, wait))?;
            return Ok(Vec::new());
        }
        let node = handle.node;
        let fd = self.lock_file(node, owner)?;
        sys::ofd_lock(fd, libc::F_OFD_SETLK, &mut lock).map_err(|error| busy(error, wait))?;
        Ok(Vec::new())
    }

    /// Answers with `struct fuse_lk_out`: a lock that stands in the way, or
    /// none.
    fn getlk(&mut self, body: &[u8]) -> Answer {
        let node = self.handle(body)?.node;
        let owner = u64_at(body, 8).ok_or(libc::EINVAL)?;
        let mut lock = lock_of(body)?;
        let fd = self.lock_file(node, owner)?;
        sys::ofd_lock(fd, libc::F_OFD_GETLK, &mut lock).map_err(errno)?;
        let end = match lock.l_len {
            0 => i64::MAX,
            len => lock.l_start + len - 1,
        };
        let mut out = (lock.l_start as u64).to_le_bytes().to_vec();
        out.extend((end as u64).to_le_bytes());
        out.extend(u32::from(lock.l_type as u16).to_le_bytes());
        out.extend(0u32.to_le_bytes());
        Ok(out)
    }

    /// `struct fuse_flush_in`: the guest closed a file, so its owner's POSIX
    /// locks on it go, as POSIX says.
    fn flush(&mut self, body: &[u8]) -> Answer {
        let node = self.handle(body)?.node;
        let owner = u64_at(body, 16).ok_or(libc::EINVAL)?;
        self.locks.remove(&(node, owner));
        Ok(Vec::new())
    }
}

/// `struct fuse_statfs_out`, for the filesystem `fd` is on.
fn statfs(fd: BorrowedFd) -> Answer {
    let stat = sys::fstatfs(fd).map_err(errno)?;
    let mut out = Vec::with_capacity(80);
    for value in [
        stat.f_blocks,
        stat.f_bfree,
        stat.f_bavail,
        stat.f_files,
        stat.f_ffree,
    ] {
        out.extend(value.to_le_bytes());
    }
    out.extend((stat.f_bsize as u32).to_le_bytes());
    out.extend((stat.f_namelen as u32).to_le_bytes());
    out.extend((stat.f_frsize as u32).to_le_bytes());
    out.resize(80, 0);
    Ok(out)
}

/// `struct fuse_init_out`, for the guest's `struct fuse_init_in`.
fn init(body: &[u8]) -> Answer {
    let major = u32_at(body, 0).ok_or(libc::EINVAL)?;
    let minor = u32_at(body, 4).ok_or(libc::EINVAL)?;
    let readahead = u32_at(body, 8).ok_or(libc::EINVAL)?;
    let offered = u32_at(body, 12).ok_or(libc::EINVAL)?;
    if major < MAJOR {
        return Err(libc::EPROTO);
    }
    let mut out = Vec::with_capacity(64);
    out.extend(MAJOR.to_le_bytes());
    if major > MAJOR {
        // The guest asks again with this major.
        out.resize(8, 0);
        return Ok(out);
    }
    out.extend(minor.min(MINOR).to_le_bytes());
    out.extend(readahead.to_le_bytes());
    let taken = AUTO_INVAL_DATA | POSIX_LOCKS | FLOCK_LOCKS;
    out.extend((offered & taken).to_le_bytes());
    // `max_background` and `congestion_threshold`, then `max_write` and
    // `time_gran`.
    out.extend([0; 4]);
    out.extend(MAX_WRITE.to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out.resize(64, 0);
    Ok(out)
}

/// The place of a root, from the names along its host path, so that a root
/// in a git directory, or one that is protected, keeps its place. A
/// directory along it that holds what git finds a bare repository by is a
/// git directory.
fn root_place(root: &OwnedFd) -> Place {
    let link = format!("/proc/self/fd/{}", root.as_raw_fd());
    let Ok(path) = std::fs::read_link(link) else {
        return Place::Plain;
    };
    let mut at = PathBuf::from("/");
    path.components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .fold(Place::Plain, |place, name| {
            at.push(name);
            let holds = |entry: &CStr| {
                let entry = OsStr::from_bytes(entry.to_bytes());
                at.join(entry).symlink_metadata().is_ok()
            };
            match place.of(name.as_bytes()) {
                Place::Plain if bare(holds) => Place::Bare,
                place => place,
            }
        })
}

impl Server {
    /// A server for these roots, each one an open directory, in share order.
    /// Call it before the process is confined, because it reads where each
    /// root is.
    pub fn new(roots: Vec<Root>) -> io::Result<Self> {
        let owner = Owner::of_server();
        let mut rules = Vec::new();
        let shares = roots
            .into_iter()
            .map(
                |Root {
                     directory,
                     file,
                     mode,
                     rules: share,
                 }| {
                    rules.push(rules::Rules::new(
                        share,
                        directory.as_fd(),
                        file.as_deref(),
                    )?);
                    match mode {
                        Mode::CopyOnWrite(_) if file.is_some() => Err(io::Error::other(
                            "a copy-on-write file share is not built yet",
                        )),
                        Mode::State | Mode::Names(_) if file.is_some() => {
                            Err(io::Error::other("a share of kept state is a directory"))
                        }
                        Mode::CopyOnWrite(pending) => {
                            cow::Cow::new(directory, pending, owner).map(Served::CopyOnWrite)
                        }
                        Mode::State => {
                            cow::Cow::state(directory, None, owner).map(Served::CopyOnWrite)
                        }
                        Mode::Names(names) => {
                            let names = Some(names.into_parts());
                            cow::Cow::state(directory, names, owner).map(Served::CopyOnWrite)
                        }
                        mode => {
                            let place = root_place(&directory);
                            let read_only = matches!(mode, Mode::ReadOnly);
                            Share::new(directory, file, read_only, place, owner).map(Served::Direct)
                        }
                    }
                },
            )
            .collect::<io::Result<_>>()?;
        Ok(Self { shares, rules })
    }

    /// The directories the server reaches files beneath, and what it does
    /// there, in share order.
    pub(crate) fn access(&self) -> Vec<(BorrowedFd<'_>, Access)> {
        let mut access = Vec::new();
        for share in &self.shares {
            match share {
                Served::Direct(share) => {
                    // A file share reaches its file alone.
                    let reached = match &share.only {
                        Some((_, file)) => file.as_fd(),
                        None => share.root.as_fd(),
                    };
                    match share.read_only {
                        true => access.push((reached, Access::Read)),
                        false => access.push((reached, Access::ReadWrite)),
                    }
                }
                Served::CopyOnWrite(share) => {
                    let (root, pending) = share.directories();
                    if let Some(root) = root {
                        access.push((root, Access::Read));
                    }
                    for pending in pending {
                        access.push((pending, Access::ReadWrite));
                    }
                }
            }
        }
        access
    }

    /// What the server changes once it is confined. Only an `rw` share's
    /// server changes modes and times itself.
    pub(crate) fn changes(&self) -> Changes {
        let changes = |share: &Served| match share {
            Served::Direct(share) if share.read_only => Changes::Nothing,
            Served::Direct(_) => Changes::FilesModesAndTimes,
            Served::CopyOnWrite(_) => Changes::Files,
        };
        let all = self.shares.iter().map(changes);
        all.max().unwrap_or(Changes::Nothing)
    }

    /// The sockets of the processes that set the times of the copy-on-write
    /// shares' copies.
    pub(crate) fn times(&self) -> Vec<RawFd> {
        let cow = self.shares.iter().flat_map(|share| match share {
            Served::CopyOnWrite(share) => share.times(),
            Served::Direct(_) => Vec::new(),
        });
        cow.collect()
    }

    /// The answer to one request for share `share`, or nothing for a request
    /// that gets no answer.
    pub fn answer(&mut self, share: u32, request: &[u8]) -> Vec<u8> {
        let Some(request) = parse(request) else {
            return Vec::new();
        };
        let share = share as usize;
        let rules = self.rules.get_mut(share).and_then(Option::as_mut);
        let result = match (self.shares.get_mut(share), rules) {
            (Some(found), rules) => {
                // A write to an `ro` share fails with a read-only error, as
                // SPEC.md's SHARE says, whatever a rule says.
                let read_only =
                    matches!(found, Served::Direct(found) if found.refuses_as_read_only(&request));
                let refused = match rules.as_ref() {
                    Some(rules) if !read_only => rules.refuse(&request),
                    _ => Ok(()),
                };
                let result = match (refused, found) {
                    (Err(error), _) => Some(Err(error)),
                    (Ok(()), Served::Direct(found)) => dispatch(found, &request),
                    (Ok(()), Served::CopyOnWrite(found)) => cow::dispatch(found, &request),
                };
                if let Some(rules) = rules {
                    rules.learn(&request, result.as_ref());
                }
                match result {
                    Some(result) => result,
                    None => return Vec::new(),
                }
            }
            (None, _) => Err(libc::ENODEV),
        };
        let (error, payload) = match result {
            Ok(payload) => (0, payload),
            Err(error) => (-error, Vec::new()),
        };
        let mut out = Vec::with_capacity(OUT_HEADER + payload.len());
        out.extend(((OUT_HEADER + payload.len()) as u32).to_le_bytes());
        out.extend(error.to_le_bytes());
        out.extend(request.unique.to_le_bytes());
        out.extend(payload);
        out
    }
}

/// The request's header, if it holds a whole one and no more than it says.
fn parse(bytes: &[u8]) -> Option<Request<'_>> {
    let len = u32_at(bytes, 0)? as usize;
    if len < IN_HEADER || len > bytes.len() {
        return None;
    }
    Some(Request {
        opcode: u32_at(bytes, 4)?,
        unique: u64_at(bytes, 8)?,
        node: u64_at(bytes, 16)?,
        body: &bytes[IN_HEADER..len],
    })
}

/// `name` in `directory`, opened with `O_PATH`, or `ESTALE` unless it is
/// still `file`, such as a file share's, which a file the host put in its
/// place isn't.
fn still_the_file(file: &OwnedFd, directory: &OwnedFd, name: &CStr) -> Result<OwnedFd, i32> {
    let flags = libc::O_PATH | libc::O_NOFOLLOW;
    let found = sys::open_beneath(directory.as_fd(), name, flags).map_err(errno)?;
    match file_id(found.as_fd())? == file_id(file.as_fd())? {
        true => Ok(found),
        false => Err(libc::ESTALE),
    }
}

/// The device and inode of the file `fd` has open.
fn file_id(fd: BorrowedFd) -> Result<(u64, u64), i32> {
    let found = sys::fstat(fd).map_err(errno)?;
    Ok((found.st_dev, found.st_ino))
}

/// Whether a file share answers `request`. Its root is the directory that
/// holds the file, so the guest may look the file up in it and nothing
/// more, and no entry in it can be made, removed, or renamed.
fn file_share_allows(request: &Request) -> bool {
    let names = [
        SYMLINK, MKNOD, MKDIR, UNLINK, RMDIR, RENAME, RENAME2, LINK, CREATE,
    ];
    let at_root = [
        INIT,
        LOOKUP,
        GETATTR,
        STATFS,
        DESTROY,
        FORGET,
        BATCH_FORGET,
        INTERRUPT,
    ];
    !names.contains(&request.opcode) && (request.node != ROOT || at_root.contains(&request.opcode))
}

/// The answer to a request, or `None` for one that gets no answer.
fn dispatch(share: &mut Share, request: &Request) -> Option<Answer> {
    let Request { node, body, .. } = *request;
    if share.refuses_as_read_only(request) {
        return Some(Err(libc::EROFS));
    }
    if share.only.is_some() && !file_share_allows(request) {
        return Some(Err(libc::EPERM));
    }
    Some(match request.opcode {
        INIT => init(body),
        LOOKUP => share.lookup(node, body),
        GETATTR => share.getattr(node),
        SETATTR => share.setattr(node, body),
        READLINK => share.readlink(node),
        SYMLINK => share.symlink(node, body),
        // A device, a FIFO, or a socket is never made on the host. The
        // guest's kernel makes a regular file with `CREATE`.
        MKNOD => Err(libc::EPERM),
        MKDIR => share.mkdir(node, body),
        UNLINK => share.remove(node, body, 0),
        RMDIR => share.remove(node, body, libc::AT_REMOVEDIR),
        RENAME => share.rename(node, body, false),
        RENAME2 => share.rename(node, body, true),
        LINK => share.link(node, body),
        OPEN => share.open(node, body),
        READ => share.read(body),
        WRITE => share.write(body),
        CREATE => share.create(node, body),
        FALLOCATE => share.fallocate(body),
        RELEASE | RELEASEDIR => {
            if let Some(handle) = u64_at(body, 0) {
                share.handles.remove(&handle);
            }
            Ok(Vec::new())
        }
        OPENDIR => share.opendir(node),
        READDIR => share.readdir(body),
        STATFS => share.statfs(),
        FSYNC | FSYNCDIR => share.fsync(body),
        FLUSH => share.flush(body),
        GETLK => share.getlk(body),
        SETLK => share.setlk(body, false),
        SETLKW => share.setlk(body, true),
        DESTROY => Ok(Vec::new()),
        FORGET => {
            share.forget(node, u64_at(body, 0).unwrap_or(0));
            return None;
        }
        BATCH_FORGET => {
            for (node, lookups) in forgets(body) {
                share.forget(node, lookups);
            }
            return None;
        }
        INTERRUPT => return None,
        _ => Err(libc::ENOSYS),
    })
}
