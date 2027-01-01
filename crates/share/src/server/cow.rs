//! A copy-on-write share, which never writes the host's files.
//!
//! The guest sees your file wherever the agent wrote none, read live, and
//! the agent's own copy everywhere else. Its copies live in the share's
//! pending directory, which holds two things:
//!
//! - `tree`, the regular files and directories the agent changed or made,
//!   each at its path, readable only by you. A symlink or a special file the
//!   agent made has an empty regular file there, so nothing in it is a
//!   symlink or a device.
//! - `records`, a line for each change, in the Agentfile's line syntax, read
//!   in order. Each line but `BASE`, `MOVE`, and `MOVED` sets what its path
//!   is now, and `DELETE` removes a path with everything beneath it:
//!
//!   ```text
//!   BASE "src/main.rs" 1234 210 1794567729.123456789 1794567729.123456789
//!   FILE "src/main.rs" 644
//!   DIR "src/new" 755
//!   DIR "build" 755 opaque
//!   SYMLINK "latest" "build/out"
//!   FIFO "pipe" 644
//!   CHAR "null" 666 1 3
//!   DELETE "notes.txt"
//!   MOVE "src/lib.rs" 5678 2
//!   FILE "src/lib.rs" 644
//!   DELETE "src/old.rs"
//!   MOVED "src/lib.rs"
//!   ```
//!
//!   `BASE` comes once for each path, before the agent first changes it,
//!   and holds what your file was then: its inode, size, modification time,
//!   and change time, or `none`. A change on your side since then moves the
//!   change time, which no tool sets. An `opaque` directory hides what you
//!   have at its path. A path is quoted, with `\"`, `\\`, and `\xNN` for a
//!   control character or a byte that isn't UTF-8.
//!
//!   A rename or an exchange is recorded before it moves a copy in the
//!   tree, as one group: `MOVE`, with where the copy goes, its inode, and
//!   how many records follow, and then those records, which say what the
//!   move changes. `MOVED` follows once the tree shows the move. Each
//!   reader counts the group once it is all there, and one that nothing
//!   follows only once the tree holds that inode there, so a server that
//!   stopped inside a move leaves the change made or not made.
//!
//!   So does a power loss, after which a filesystem can hold a later change
//!   and not an earlier one, unless the earlier one was synced. So the
//!   server syncs what the copy holds and the group before the move, and
//!   the directory that names the copy before `MOVED`. In a share of your
//!   files, it also syncs what the records say is in the tree before it
//!   syncs them, whichever path the sync is for: the name of each copy, and
//!   what each copy of your file holds. What the agent wrote and didn't
//!   sync can still be lost, as on any disk. In a share of kept state, a
//!   group with no `MOVED` tells the next server, or another run's, that
//!   the directory may not be synced, so that one syncs it too.
//!
//!   A removal is recorded before the copy goes from the tree, so a record
//!   never names a copy that a server removed before it stopped. A sync of
//!   any file can put the removal on disk, so the share syncs the removal's
//!   record before it syncs anything else. In a share of your files, a new
//!   name waits for that too, because it is synced before the records. A
//!   regular file that replaces a removed file doesn't, and isn't synced
//!   before them, because the disk has a copy there either way. One that
//!   replaces a file just renamed there does wait, because the rename counts
//!   only while the file it moved is there. So an agent can remove or
//!   replace many files with no sync. What the share didn't sync itself can
//!   still reach the disk out of order, as when another process syncs the
//!   same filesystem.
//!
//!   Once the VMM hangs up, a share of your files syncs its records the same
//!   way, so that what the agent didn't sync is in them after a power loss.
//!
//! When the share's root holds a `.git` directory, the pending directory
//! also holds `git`, a copy of everything in it but the objects, made when
//! the run starts, and `head`, the commit `HEAD` named then, in hex, or
//! `none`. The guest sees that copy in place of your `.git`, but for the
//! objects, which it reads live. They are in `objects` and `lfs/objects`, in
//! `.git` and in each git directory in it, such as a submodule's. The copy
//! leaves those directories empty. It holds each other entry as itself, with
//! your mode, and each directory and regular file with your times. The
//! agent's changes there are recorded as anywhere else. The first sync of the
//! records syncs `head`, and `HEAD` and the refs in the copy, which `ap
//! apply` reads back.
//!
//! A file share shows one file of yours in the root, by its name. Nothing
//! else beside it is served, a `.git` directory included, and the file can't
//! be removed or renamed, so the records name it alone. While the agent has
//! written no copy, a file your host put in its place isn't served either.
//!
//! The server sets no mode and no time itself once it is confined, so no
//! code of its own can change your files' modes or times. A mode is a
//! record, and a copy's times are set by the times process, which reaches
//! the tree alone.
//!
//! A share of kept state is one of these with no root, so it shows only
//! what the guest wrote, and its directory is its pending directory. It
//! writes no `BASE`, and its next server reads its records back, so the
//! next run sees the same files. Two servers can serve it at once, as two
//! runs do. Each takes a `flock` on `records` for each request that names a
//! path, and reads first what the other recorded since, so it changes the
//! tree and records the change while the other waits. A server that starts
//! takes it too. Job control that stops a server's run stops the server
//! only once it has let the `flock` go, so the other never waits for a run
//! that stopped. A last line with no newline is one a server stopped
//! writing, so it goes, and so does whatever the tree holds with no record,
//! when the next server starts. A whiteout whose empty file isn't in the
//! tree gets one then, and any other path with a record that the tree lacks,
//! as after a power loss, gets a `DELETE`. The other server removes a copy
//! that a server left in the tree after its `DELETE`. While no server serves
//! it, `ap` adds records of its own, with [`records::forget`],
//! [`records::add`], and [`records::replace_whiteout`].
//!
//! A share of kept state can keep only the names it lists at its root,
//! each with everything beneath it. Its directory then holds those alone,
//! and a pending directory of the run's holds the root and every other
//! name, as a copy-on-write share's does. No other server reads it, and the
//! run removes it when it ends. A rename from one to the other moves the
//! copy from one tree to the other, and records it in both.
//!
//! It takes what overlayfs needs of its upper layer, which a share of your
//! files refuses: a chown to the owner a file has, `RENAME_WHITEOUT`, which
//! leaves a whiteout, a `CHAR` numbered 0 0 recorded with the old name's
//! `DELETE`, `RENAME_EXCHANGE`, and extended attributes, each one a record:
//!
//! ```text
//! XATTR "upper/build" "trusted.overlay.opaque" "y"
//! XATTR "upper/build" "trusted.overlay.opaque" none
//! ```
//!
//! The first sets the attribute, and the second removes it. A `DELETE`
//! removes the attributes of everything it removes.
//!
//! A guest's node is a path. Each request resolves it again, one layer at a
//! time, beneath the root or the tree, following no symlink. A directory
//! that has your files beneath it can't be renamed, as in overlayfs, so a
//! tool copies it, and a hard link isn't made, so a tool copies the file.
//!
//! Something on the host can put another kind of file in place of the
//! agent's copy of a file, such as a directory in a share of kept state.
//! The guest still sees the regular file that the record says, and can't
//! open it, as it can't open a symlink there.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read};

use super::paths::{Paths, Place};
use super::*;
use crate::records::{self, Words, mode, number, quote, valid_path};
use crate::times::Times;

const TREE: &CStr = c"tree";
const RECORDS: &CStr = c"records";
/// The copy of your `.git`, and the commit its `HEAD` named.
const GIT: &CStr = c"git";
const HEAD: &CStr = c"head";
/// How much of its records a server reads or writes at once.
const RECORDS_PART: usize = 32 << 10;
/// What a file and a directory in the pending directory allow.
const FILE_MODE: u32 = 0o600;
const DIR_MODE: u32 = 0o700;
const PERMISSIONS: u32 = 0o7777;
/// The longest name and value of an extended attribute, from
/// `<linux/limits.h>`.
const XATTR_NAME_MAX: usize = 255;
const XATTR_SIZE_MAX: usize = 1 << 16;
/// The longest list of a file's attributes' names, each ended with a NUL.
const XATTR_LIST_MAX: usize = 1 << 16;
/// The most entries all open directory handles may hold before another
/// `OPENDIR` fails with `EMFILE`.
const MAX_OPEN_DIR_ENTRIES: usize = 1 << 16;
/// `setxattr`'s flags: the attribute must be new, or must be there.
const XATTR_CREATE: u32 = 1;
const XATTR_REPLACE: u32 = 2;
const PATH_FLAGS: i32 = libc::O_PATH | libc::O_NOFOLLOW;
const READ_FLAGS: i32 = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
/// How a file that holds POSIX locks on the agent's copy opens.
const LOCK_FLAGS: i32 = libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK;

/// A path's extended attributes, by name.
type Xattrs = BTreeMap<Vec<u8>, Vec<u8>>;

/// The whiteout that overlayfs makes, a character device numbered 0, 0.
const WHITEOUT: Entry = Entry::Special {
    mode: libc::S_IFCHR,
    rdev: 0,
};

/// What the agent made of a path.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    File {
        mode: u32,
    },
    Dir {
        mode: u32,
        opaque: bool,
    },
    Symlink {
        target: Vec<u8>,
    },
    /// A FIFO, a socket, or a device: its mode with its kind, and the
    /// device, as the guest encodes it.
    Special {
        mode: u32,
        rdev: u32,
    },
    Deleted,
}

impl Entry {
    /// The mode the guest sees, with its kind.
    fn mode(&self) -> u32 {
        match self {
            Entry::File { mode } => libc::S_IFREG | mode,
            Entry::Dir { mode, .. } => libc::S_IFDIR | mode,
            Entry::Symlink { .. } => libc::S_IFLNK | 0o777,
            Entry::Special { mode, .. } => *mode,
            Entry::Deleted => 0,
        }
    }
}

/// What a share that holds the upper layer of an overlay has at a path, as
/// overlayfs reads the layer.
#[derive(Clone, Copy)]
pub(super) enum Layer {
    /// Nothing, so what the layer below has there shows.
    Nothing,
    /// A whiteout, which hides what the layer below has there.
    Whiteout,
    /// A directory with nothing in it but whiteouts.
    EmptyDirectory,
    Directory,
    Symlink,
    File,
}

/// A path as the guest sees it now: the agent's entry, its copy in the
/// tree, and your file, each opened with `O_PATH` where it shows.
struct View {
    entry: Option<Entry>,
    upper: Option<OwnedFd>,
    lower: Option<OwnedFd>,
}

impl View {
    /// The attributes the guest sees, but for the inode number, which
    /// is the host's.
    fn stat(&self) -> Result<libc::stat, i32> {
        let source = match (&self.entry, &self.lower, &self.upper) {
            (None, Some(lower), _) => lower,
            (_, _, Some(upper)) => upper,
            _ => return Err(libc::ENOENT),
        };
        let mut stat = sys::fstat(source.as_fd()).map_err(errno)?;
        if let Some(entry) = &self.entry {
            stat.st_mode = entry.mode();
            match entry {
                Entry::Symlink { target } => {
                    stat.st_size = target.len() as i64;
                    stat.st_blocks = 0;
                }
                Entry::Special { rdev, .. } => {
                    stat.st_rdev = u64::from(*rdev);
                    stat.st_size = 0;
                }
                _ => {}
            }
        }
        Ok(stat)
    }

    fn is_dir(&self) -> Result<bool, i32> {
        Ok(is(self.stat()?.st_mode, libc::S_IFDIR))
    }
}

/// Where a node is.
enum NodePath {
    /// Its place in [`Cow::paths`].
    Place(Place),
    /// The path it had when another node took its place. Only a node that has
    /// your file open gets this, so the guest can't make the path long.
    Replaced(Vec<u8>),
    Gone,
}

/// A node the guest holds. While the guest has your file open as the node, the
/// node is that file, so once something else is at its path, that gets a node
/// of its own, which [`Cow::paths`] leads to from then on.
struct Node {
    path: NodePath,
    lookups: u64,
    /// The inode number that a file which the guest has open keeps once
    /// another server took its path away. If that server renamed the file,
    /// the new name shows another number.
    number: Option<u64>,
    /// The type and mode of the agent's file here, once its path is gone,
    /// because a handle can still have it open and no record has its mode.
    mode: Option<u32>,
    /// What a directory was when the agent removed it, or renamed another
    /// over it, because a process can still work in it or have it open, and
    /// what the agent changed since.
    removed: Option<Box<Removed>>,
}

/// A directory that the agent removed.
struct Removed {
    /// Its attributes, as the guest sees them. Yours can still change on the
    /// host.
    stat: libc::stat,
    /// The directory, held so that the host gives its inode to no other.
    _held: View,
}

impl Removed {
    /// `SETATTR`, which changes only what the guest sees, because the
    /// directory held can be yours. For a time that is now, the guest sends
    /// its own, and the server's filter allows it no clock.
    fn set(&mut self, body: &[u8]) -> Result<(), i32> {
        let field = |at| u64_at(body, at).ok_or(libc::EINVAL);
        let word = |at| u32_at(body, at).ok_or(libc::EINVAL);
        let valid = word(0)?;
        if valid & FATTR_SIZE != 0 {
            return Err(libc::EISDIR);
        }
        if valid & FATTR_MODE != 0 {
            self.stat.st_mode = libc::S_IFDIR | word(68)? & PERMISSIONS;
        }
        if valid & FATTR_ATIME != 0 {
            self.stat.st_atime = field(32)? as i64;
            self.stat.st_atime_nsec = word(56)?.into();
        }
        if valid & FATTR_MTIME != 0 {
            self.stat.st_mtime = field(40)? as i64;
            self.stat.st_mtime_nsec = word(60)?.into();
        }
        Ok(())
    }
}

/// One entry of a directory listing.
struct Dirent {
    ino: u64,
    kind: u32,
    name: Vec<u8>,
}

enum Handle {
    /// An open file: the agent's copy, or with `lower`, yours, which is
    /// open for reading alone.
    File {
        fd: OwnedFd,
        node: u64,
        lower: bool,
        /// Your file, which this handle had open before the agent's copy
        /// was made, kept so a `flock` on it holds.
        kept: Option<OwnedFd>,
        /// The `flock` this handle holds, `LOCK_SH`, `LOCK_EX`, or none, so
        /// it can be taken again on the agent's copy.
        flock: Option<i32>,
    },
    /// An open directory, listed when it opened.
    Dir { entries: Vec<Dirent> },
}

/// What an open directory counts towards [`MAX_OPEN_DIR_ENTRIES`], which is
/// never nothing, though one that the agent removed has no entries.
fn counted(entries: &[Dirent]) -> usize {
    entries.len().max(1)
}

/// Where a share keeps the agent's changes: a pending directory, the tree
/// and the records in it, and the process that sets the times of the
/// copies in the tree.
struct Store {
    pending: OwnedFd,
    tree: OwnedFd,
    times: Times,
    records: Rc<OwnedFd>,
    /// How far `records` has been read and written, so a record that fails
    /// half-written goes. In a share of kept state, another server can
    /// append to it, so this is its length only while the share holds it.
    recorded: std::cell::Cell<u64>,
    /// What `recorded` was when `records` was last synced, or 0 if it
    /// never was, so the first sync covers what an earlier server recorded.
    synced: std::cell::Cell<u64>,
}

impl Store {
    /// A store in `pending`, which must be empty, so a run never takes
    /// over another's changes.
    fn new(pending: OwnedFd) -> io::Result<Self> {
        sys::mkdirat(pending.as_fd(), TREE, DIR_MODE)?;
        let tree = sys::open_beneath(pending.as_fd(), TREE, libc::O_PATH | libc::O_DIRECTORY)?;
        let flags = libc::O_WRONLY | libc::O_APPEND | libc::O_EXCL;
        let records = sys::create_beneath(pending.as_fd(), RECORDS, flags, FILE_MODE)?;
        Self::serving(pending, tree, records, 0)
    }

    fn serving(pending: OwnedFd, tree: OwnedFd, records: OwnedFd, len: u64) -> io::Result<Self> {
        Ok(Self {
            times: Times::start(tree.as_fd())?,
            pending,
            tree,
            records: Rc::new(records),
            recorded: std::cell::Cell::new(len),
            synced: std::cell::Cell::new(0),
        })
    }

    /// Syncs `records`, unless nothing was recorded since it last was. The
    /// first time, it then syncs the capture of your `.git`, and the pending
    /// directory, which holds the names of them all. The records go first,
    /// because those on disk may lack a removal.
    fn sync_records(&self) -> Result<(), i32> {
        let recorded = self.recorded.get();
        if self.synced.get() != recorded {
            sync(self.records.as_fd(), true)?;
            if self.synced.get() == 0 {
                self.sync_capture()?;
                sync(self.pending.as_fd(), false)?;
            }
            self.synced.set(recorded);
        }
        Ok(())
    }

    /// Syncs what a branch import reads of the capture of your `.git`, if
    /// there is one: `head`, and `HEAD` and the refs in the copy. The rest of
    /// the copy, such as the index and the logs, is only for the guest, so it
    /// isn't worth the time that each file takes.
    fn sync_capture(&self) -> Result<(), i32> {
        let mut left = vec![HEAD.to_bytes().to_vec(), GIT.to_bytes().to_vec()];
        while let Some(path) = left.pop() {
            let dir = match sync_beneath(self.pending.as_fd(), &path) {
                Ok(Some(dir)) => dir,
                // What has a mode that you can't read, an import can't
                // either.
                Ok(None) | Err(libc::EACCES) => continue,
                Err(error) => return Err(error),
            };
            for (name, _, _) in names(dir.as_fd())? {
                let inner = join(&path, &name);
                let in_git = inner.strip_prefix(b"git/").unwrap_or_default();
                if in_git == b"HEAD" || keeps_refs(in_git) {
                    left.push(inner);
                }
            }
        }
        Ok(())
    }
}

pub(super) struct Cow {
    /// Your files, or none in a share of kept state.
    root: Option<OwnedFd>,
    /// For a file share, the file of yours it shows.
    only: Option<Only>,
    owner: Owner,
    /// The copy of your `.git`, if the root held one when the run started.
    git: Option<Git>,
    /// Where the agent's changes go.
    store: Store,
    /// In a share of kept state that keeps only the names it lists at its
    /// root, those names, and the store in the share's directory that
    /// keeps them. `store` is then the run's, and holds the rest.
    listed: Option<(BTreeSet<Vec<u8>>, Store)>,
    /// What the agent made of each path it changed.
    entries: Paths<Entry>,
    /// The extended attributes of each path that has any, by name, in a
    /// share of kept state.
    xattrs: Paths<Xattrs>,
    /// The paths with a `BASE` record.
    based: Paths<()>,
    /// Each directory in the tree that the server put a name in, and each
    /// copy it made of your file, unless it was synced since. The records
    /// rely on them, and the guest can't know to sync them all. A share of
    /// kept state has only the directories that a move failed to sync, or
    /// that another server's move may not have synced, because it has no
    /// copy of your files, and its next server drops the record of a file
    /// the tree lacks.
    unsynced: Paths<()>,
    /// Each path recorded since the records were last synced, and not there
    /// before, so the server has synced no record that names its copy. A
    /// share of kept state has none, because another server can sync them.
    made: Paths<()>,
    /// Each other path whose copy left the tree since the records were last
    /// synced, and whether a regular file there replaces it, which only a
    /// share of your files needs to know. While that has any, `unsynced` is
    /// empty, so that the records can be synced before all else. A share of
    /// kept state can have both after a move that failed to sync, and its
    /// next server drops the record of a copy that left the disk first.
    removed: Paths<bool>,
    /// Where the last move put its copy, and how long the records were with
    /// its group. While they are synced no further, that group is the last
    /// on disk, and counts only while that copy is there.
    moved: Option<(Vec<u8>, u64)>,
    nodes: BTreeMap<u64, Node>,
    /// The node of each path the guest holds.
    paths: Paths<u64>,
    handles: BTreeMap<u64, Handle>,
    /// Each open file, by its node and its handle.
    open_files: BTreeSet<(u64, u64)>,
    /// What the open `Handle::Dir` handles count, as [`counted`] says.
    open_dir_entries: usize,
    /// Each guest lock owner's POSIX locks on each file.
    locks: BTreeMap<LockKey, Locks>,
    /// Lock files on your file, for nodes that have the agent's copy now,
    /// by the key of the locks that moved to it, kept so their locks hold
    /// until the guest lets them go.
    held: Vec<(LockKey, OwnedFd)>,
    /// `/proc/self/fd`, opened with `O_PATH` before the process is confined,
    /// so a lock on your file can open the file a handle reads again, and a
    /// file share the file it checked. The root already leads there, by
    /// `..`, so it reaches nothing more.
    descriptors: OwnedFd,
    /// The inode numbers that the guest sees.
    inodes: RefCell<inodes::Inodes>,
    next_node: u64,
    next_handle: u64,
}

/// The node, the guest lock owner, and the device and inode of the file
/// that a guest handle has open, so that an owner's locks on two files that
/// one node led to stay apart, as Linux keeps one record per file.
type LockKey = (u64, u64, u64, u64);

/// The files a copy opened on the agent's copy, with their locks taken,
/// for each lock owner, by its key before and after the move, and each
/// reader, by handle, that it moves there.
#[derive(Default)]
struct Moves {
    locks: Vec<(LockKey, LockKey, OwnedFd)>,
    readers: Vec<(u64, OwnedFd)>,
}

/// One guest lock owner's POSIX locks on one file.
struct Locks {
    /// The file that holds them.
    fd: OwnedFd,
    /// Each range the owner holds, by its first byte, its last, and its
    /// type, so the locks can be taken again on the agent's copy.
    ranges: Vec<(i64, i64, i16)>,
}

impl Locks {
    fn new(fd: OwnedFd) -> Self {
        Self {
            fd,
            ranges: Vec::new(),
        }
    }

    /// Records `lock`, which the owner has just taken or let go of, as the
    /// kernel applies it: it replaces what the owner held in its range, and
    /// joins a range of the same type that it touches.
    fn record(&mut self, lock: &libc::flock) {
        let (mut start, mut end) = match lock.l_len {
            0 => (lock.l_start, i64::MAX),
            len => (lock.l_start, lock.l_start + len - 1),
        };
        let mut ranges = Vec::new();
        for &(first, last, kind) in &self.ranges {
            if last < start || first > end {
                ranges.push((first, last, kind));
                continue;
            }
            if first < start {
                ranges.push((first, start - 1, kind));
            }
            if last > end {
                ranges.push((end + 1, last, kind));
            }
        }
        if i32::from(lock.l_type) != libc::F_UNLCK {
            ranges.retain(|&(first, last, kind)| {
                let joins = kind == lock.l_type
                    && (last.checked_add(1) == Some(start) || end.checked_add(1) == Some(first));
                if joins {
                    start = start.min(first);
                    end = end.max(last);
                }
                !joins
            });
            ranges.push((start, end, lock.l_type));
        }
        self.ranges = ranges;
    }

    /// Takes the owner's locks again on `fd`.
    fn take(&self, fd: BorrowedFd) -> Result<(), i32> {
        for &(first, last, kind) in &self.ranges {
            // SAFETY: `struct flock` is plain data, valid when zeroed.
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = kind;
            lock.l_whence = libc::SEEK_SET as i16;
            lock.l_start = first;
            lock.l_len = match last {
                i64::MAX => 0,
                last => last - first + 1,
            };
            sys::ofd_lock(fd, libc::F_OFD_SETLK, &mut lock).map_err(errno)?;
        }
        Ok(())
    }
}

/// A path to open from a descriptor: `.` for the root.
fn c(path: &[u8]) -> CString {
    match path.is_empty() {
        true => c".".to_owned(),
        // Names come from `entry_name`, which holds no NUL.
        false => CString::new(path).unwrap_or_default(),
    }
}

/// The directory a path is in, and its name there.
fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(at) => (&path[..at], &path[at + 1..]),
        None => (&[], path),
    }
}

/// Each directory above a path, from the root down.
fn parents(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    let ends = path.iter().enumerate().filter(|(_, byte)| **byte == b'/');
    let ends = ends.map(|(at, _)| at);
    (!path.is_empty())
        .then_some(0)
        .into_iter()
        .chain(ends)
        .map(|end| &path[..end])
}

/// Whether `path` is one of `names`, or beneath one.
fn listed(names: &BTreeSet<Vec<u8>>, path: &[u8]) -> bool {
    let first = path.split(|&byte| byte == b'/').next().unwrap_or_default();
    names.contains(first)
}

/// A device as the guest's kernel encodes it, from the host's `dev_t`.
fn encode(rdev: u64) -> u32 {
    device(libc::major(rdev), libc::minor(rdev))
}

/// A device as the guest's kernel encodes it, from its major and minor.
fn device(major: u32, minor: u32) -> u32 {
    (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
}

/// The record that sets the extended attribute `name` of `path` to
/// `value`, or removes it.
fn xattr_line(path: &[u8], name: &[u8], value: Option<&[u8]>) -> Vec<u8> {
    let mut out = b"XATTR".to_vec();
    quote(&mut out, path);
    quote(&mut out, name);
    match value {
        Some(value) => quote(&mut out, value),
        None => out.extend(b" none"),
    }
    out
}

/// The name of an extended attribute, as the guest sends it.
fn xattr_name(body: &[u8]) -> Result<&[u8], i32> {
    let name = CStr::from_bytes_until_nul(body).map_err(|_| libc::EINVAL)?;
    match name.to_bytes() {
        [] => Err(libc::EINVAL),
        name if name.len() > XATTR_NAME_MAX => Err(libc::ERANGE),
        name => Ok(name),
    }
}

/// What a guest that asks for `size` bytes gets of `value`: its length
/// alone when it asks for none, as `struct fuse_getxattr_out`.
fn sized(value: Vec<u8>, size: u32) -> Answer {
    match size {
        0 => Ok([(value.len() as u32).to_le_bytes(), [0; 4]].concat()),
        size if value.len() > size as usize => Err(libc::ERANGE),
        _ => Ok(value),
    }
}

/// What the share had at a path and beneath it, each at its path from there:
/// each entry, and the extended attributes of each path that has any.
struct Moved {
    entries: Paths<Entry>,
    xattrs: Paths<Xattrs>,
}

/// What a record changed that a server which reads it needs to know.
enum Change {
    /// A `DELETE` removed this path, with each entry it had there and beneath
    /// it, at its path from there.
    Deleted(Vec<u8>, Paths<Entry>),
    /// A move put a copy at this path.
    Moved(Vec<u8>),
}

/// What the records of a share of kept state hold, read from them, and how
/// far they have been read.
#[derive(Default)]
struct Kept {
    entries: Paths<Entry>,
    xattrs: Paths<Xattrs>,
    len: u64,
    /// Each directory in the tree that a move read with no `MOVED` gave a
    /// name, which the server that made it may not have synced.
    unsynced: Paths<()>,
    /// How many records of the move that is being read are still to come.
    left: u64,
}

/// A part of `records` that is still to read, from `at` on.
struct Rest<'a> {
    records: BorrowedFd<'a>,
    at: u64,
}

impl Read for Rest<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let len = sys::pread(self.records, buffer, self.at)?;
        self.at += len as u64;
        Ok(len)
    }
}

/// Records on their way to the end of `records`, which is open to append. It
/// writes them a part at a time, because a move can record far more than the
/// share keeps in memory.
struct Added<'a> {
    records: BorrowedFd<'a>,
    /// What is still to write.
    text: Vec<u8>,
    /// How much it has written.
    len: u64,
}

impl<'a> Added<'a> {
    fn new(records: BorrowedFd<'a>) -> Self {
        Self {
            records,
            text: Vec::new(),
            len: 0,
        }
    }

    fn line(&mut self, line: &[u8]) -> io::Result<()> {
        self.text.extend_from_slice(line);
        self.text.push(b'\n');
        match self.text.len() < RECORDS_PART {
            true => Ok(()),
            false => self.flush(),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.text.is_empty() {
            return Ok(());
        }
        // The file is open to append, so this lands at its end.
        let len = sys::pwrite(self.records, &self.text, 0)?;
        if len != self.text.len() {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        self.len += len as u64;
        self.text.clear();
        Ok(())
    }
}

impl Kept {
    /// Finds how much counts of what `records` holds past what has been read,
    /// by `tree`, with its `flock` held. The rest is what a server that
    /// stopped left, so it goes. Returns what counts, for [`Kept::next`].
    fn rest<'a>(
        &mut self,
        records: BorrowedFd<'a>,
        tree: BorrowedFd,
    ) -> io::Result<impl BufRead + use<'a>> {
        let at = self.len;
        let part = |len| {
            let rest = Rest { records, at }.take(len);
            BufReader::with_capacity(RECORDS_PART, rest)
        };
        let size = (sys::fstat(records)?.st_size as u64).saturating_sub(at);
        let len = records::counted(part(size), |path, ino| {
            let copy = sys::open_beneath(tree, &c(path), PATH_FLAGS);
            copy.and_then(|copy| sys::fstat(copy.as_fd()))
                .is_ok_and(|stat| stat.st_ino == ino)
        })?;
        if len < size {
            sys::ftruncate(records, at + len)?;
        }
        // An fsync syncs the records of the paths that aren't the share's
        // too, so it syncs what they rely on.
        records::unfinished(part(len), |path| {
            self.unsynced.insert(split(&path).0, ());
        })?;
        Ok(part(len))
    }

    /// Reads on in `rest`, in order, up to the next record that changed what
    /// a server which reads it needs to know. A record of a path that `ours`
    /// refuses is read and left out.
    fn next(
        &mut self,
        rest: &mut impl BufRead,
        ours: &dyn Fn(&[u8]) -> bool,
    ) -> io::Result<Option<Change>> {
        let mut line = Vec::new();
        while records::next_line(rest, &mut line)? {
            let change = self.read_line(&line, ours).ok_or_else(|| {
                let line = String::from_utf8_lossy(&line);
                io::Error::new(io::ErrorKind::InvalidData, format!("bad record {line:?}"))
            })?;
            self.len += line.len() as u64 + 1;
            if change.is_some() {
                return Ok(change);
            }
        }
        Ok(None)
    }

    /// Reads all that `records` holds past what has been read, for a server
    /// that starts, and adds each path that a `DELETE` removed to `removed`.
    fn read(
        &mut self,
        records: BorrowedFd,
        tree: BorrowedFd,
        ours: &dyn Fn(&[u8]) -> bool,
        removed: &mut Paths<bool>,
    ) -> io::Result<()> {
        let mut rest = self.rest(records, tree)?;
        while let Some(change) = self.next(&mut rest, ours)? {
            if let Change::Deleted(path, _) = change {
                removed.insert(&path, false);
            }
        }
        Ok(())
    }

    /// Reads one record, and returns what it changed, if a server needs to
    /// know and `ours` takes its path.
    fn read_line(&mut self, line: &[u8], ours: &dyn Fn(&[u8]) -> bool) -> Option<Option<Change>> {
        let mut words = Words::new(line);
        let word = words.bare()?;
        let path = words.quoted()?;
        // The share's root is `""`, which the guest can change but not
        // remove or replace.
        let root = path.is_empty() && matches!(word, b"DIR" | b"XATTR");
        if !root && !valid_path(&path) {
            return None;
        }
        let ours = ours(&path);
        let in_move = self.left > 0;
        self.left = self.left.saturating_sub(1);
        let entry = match word {
            b"FILE" => Entry::File {
                mode: mode(words.bare()?)?,
            },
            b"DIR" => Entry::Dir {
                mode: mode(words.bare()?)?,
                opaque: false,
            },
            b"SYMLINK" => Entry::Symlink {
                target: words.quoted()?,
            },
            b"FIFO" | b"SOCKET" | b"CHAR" | b"BLOCK" => {
                let (kind, numbered) = match word {
                    b"FIFO" => (libc::S_IFIFO, false),
                    b"SOCKET" => (libc::S_IFSOCK, false),
                    b"CHAR" => (libc::S_IFCHR, true),
                    _ => (libc::S_IFBLK, true),
                };
                let mode = kind | mode(words.bare()?)?;
                let mut rdev = 0;
                if numbered {
                    let major = u32::try_from(number(words.bare()?)?).ok()?;
                    let minor = u32::try_from(number(words.bare()?)?).ok()?;
                    rdev = device(major, minor);
                }
                Entry::Special { mode, rdev }
            }
            b"DELETE" => {
                words.end()?;
                if !ours {
                    return Some(None);
                }
                let dropped = self.entries.take(&path);
                self.xattrs.take(&path);
                self.entries.insert(&path, Entry::Deleted);
                return Some(Some(Change::Deleted(path, dropped)));
            }
            // It heads the records of a move, which say what it changed.
            b"MOVE" => {
                number(words.bare()?)?;
                self.left = number(words.bare()?)?;
                words.end()?;
                return Some(None);
            }
            // It says that the tree shows the move, and the disk too.
            b"MOVED" => {
                words.end()?;
                return Some(None);
            }
            b"XATTR" => {
                let name = words.quoted()?;
                let value = match words.bare() {
                    Some(b"none") => None,
                    Some(_) => return None,
                    None => Some(words.quoted()?),
                };
                words.end()?;
                if !ours {
                    return Some(None);
                }
                let held = (self.xattrs.entry(&path).1).get_or_insert_default();
                match value {
                    Some(value) => {
                        held.insert(name, value);
                    }
                    None => {
                        held.remove(&name);
                    }
                }
                if held.is_empty() {
                    self.xattrs.remove(&path);
                }
                return Some(None);
            }
            _ => return None,
        };
        words.end()?;
        if !ours {
            return Some(None);
        }
        self.entries.insert(&path, entry);
        Some(in_move.then_some(Change::Moved(path)))
    }

    /// Makes the tree and `records` agree, once they have been read. The tree
    /// loses what no record names, and gets the empty file of each whiteout it
    /// lacks, such as one that a server recorded with a rename, and stopped
    /// before it made. Any other path it lacks, such as one that a power loss
    /// took, gets a `DELETE`, which is still to read, so that nothing the
    /// records say of it comes back with a new file there.
    fn mend(
        &self,
        records: BorrowedFd,
        tree: BorrowedFd,
        ours: &dyn Fn(&[u8]) -> bool,
    ) -> io::Result<()> {
        let mut added = Added::new(records);
        prune(
            tree,
            &self.entries,
            ours,
            &mut |path, entry| match *entry == WHITEOUT && make_whiteout(tree, path)? {
                true => Ok(()),
                false => added.line(&line(path, &Entry::Deleted)),
            },
        )?;
        added.flush()
    }
}

/// The record that sets `path` to `entry`.
fn line(path: &[u8], entry: &Entry) -> Vec<u8> {
    let word = match entry {
        Entry::File { .. } => "FILE",
        Entry::Dir { .. } => "DIR",
        Entry::Symlink { .. } => "SYMLINK",
        Entry::Special { mode, .. } => match mode & libc::S_IFMT {
            libc::S_IFIFO => "FIFO",
            libc::S_IFSOCK => "SOCKET",
            libc::S_IFBLK => "BLOCK",
            _ => "CHAR",
        },
        Entry::Deleted => "DELETE",
    };
    let mut out = word.as_bytes().to_vec();
    quote(&mut out, path);
    match entry {
        Entry::File { mode } => out.extend(format!(" {mode:o}").bytes()),
        Entry::Dir { mode, opaque } => {
            out.extend(format!(" {mode:o}").bytes());
            if *opaque {
                out.extend(b" opaque");
            }
        }
        Entry::Symlink { target } => quote(&mut out, target),
        Entry::Special { mode, rdev } => {
            out.extend(format!(" {:o}", mode & PERMISSIONS).bytes());
            if is(*mode, libc::S_IFCHR) || is(*mode, libc::S_IFBLK) {
                let major = (rdev >> 8) & 0xfff;
                let minor = (rdev & 0xff) | ((rdev >> 12) & 0xfff00);
                out.extend(format!(" {major} {minor}").bytes());
            }
        }
        Entry::Deleted => {}
    }
    out
}

/// The `BASE` record of `path`, from your file's state, if you have one.
fn base_line(path: &[u8], stat: Option<&libc::stat>) -> Vec<u8> {
    let mut out = b"BASE".to_vec();
    quote(&mut out, path);
    match stat {
        None => out.extend(b" none"),
        Some(stat) => out.extend(
            format!(
                " {} {} {}.{:09} {}.{:09}",
                stat.st_ino,
                stat.st_size,
                stat.st_mtime,
                stat.st_mtime_nsec,
                stat.st_ctime,
                stat.st_ctime_nsec
            )
            .bytes(),
        ),
    }
    out
}

/// The entries of the directory `fd` is, but `.` and `..`: each name, its
/// kind as `getdents64` gives it, and its inode.
fn names(fd: BorrowedFd) -> Result<Vec<(Vec<u8>, u8, u64)>, i32> {
    let dir = sys::open_beneath(fd, c".", libc::O_RDONLY | libc::O_DIRECTORY).map_err(errno)?;
    let mut names = Vec::new();
    let mut raw = vec![0; MAX_READ];
    let mut offset = 0;
    loop {
        let len = sys::read_directory(dir.as_fd(), &mut raw, offset).map_err(errno)?;
        if len == 0 {
            return Ok(names);
        }
        let mut at = 0;
        // `struct linux_dirent64`: inode, offset, record length, type, name.
        while at + 19 < len {
            let record = usize::from(u16::from_le_bytes([raw[at + 16], raw[at + 17]]));
            let name = raw
                .get(at + 19..at + record)
                .and_then(|bytes| CStr::from_bytes_until_nul(bytes).ok())
                .ok_or(libc::EIO)?;
            let ino = u64_at(&raw, at).ok_or(libc::EIO)?;
            offset = u64_at(&raw, at + 8).ok_or(libc::EIO)?;
            if !matches!(name.to_bytes(), b"." | b"..") {
                names.push((name.to_bytes().to_vec(), raw[at + 18], ino));
            }
            at += record.max(1);
        }
    }
}

/// Whether `fd` is open on the file that `stat` describes.
fn is_file(fd: BorrowedFd, stat: &libc::stat) -> Result<bool, i32> {
    Ok(file_id(fd)? == (stat.st_dev, stat.st_ino))
}

/// The access and modification times that `stat` describes, as
/// `futimens` takes them.
fn times_of(stat: &libc::stat) -> [libc::timespec; 2] {
    [
        libc::timespec {
            tv_sec: stat.st_atime,
            tv_nsec: stat.st_atime_nsec,
        },
        libc::timespec {
            tv_sec: stat.st_mtime,
            tv_nsec: stat.st_mtime_nsec,
        },
    ]
}

/// Copies what `from` holds to `to`, each an open regular file.
fn copy_contents(from: BorrowedFd, to: BorrowedFd) -> io::Result<()> {
    let mut buffer = vec![0; MAX_READ];
    let mut offset = 0;
    loop {
        let len = sys::pread(from, &mut buffer, offset)?;
        if len == 0 {
            return Ok(());
        }
        let mut done = 0;
        while done < len {
            done += sys::pwrite(to, &buffer[done..len], offset + done as u64)?;
        }
        offset += len as u64;
    }
}

/// What a test runs before a copy opens a file it moves, which can fail it.
type Moving = Box<dyn FnMut() -> Result<(), i32>>;

/// What a test runs with each descriptor a sync syncs.
type Syncing = Box<dyn FnMut(BorrowedFd)>;

thread_local! {
    /// What runs each time a capture on this thread has listed `.git`.
    static LISTED: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
    /// What runs on this thread before a copy opens the agent's copy for
    /// a reader or a lock owner it moves there.
    static MOVING: std::cell::RefCell<Option<Moving>> =
        const { std::cell::RefCell::new(None) };
    /// What runs on this thread once an open for writing has looked at the
    /// file it copies.
    static WRITING: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
    /// What runs on this thread with each descriptor a sync syncs.
    static SYNCING: std::cell::RefCell<Option<Syncing>> =
        const { std::cell::RefCell::new(None) };
    /// What runs on this thread at each step of a rename, an exchange, or a
    /// removal.
    static STEPPING: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `hook` each time a capture of `.git` on this thread has listed it,
/// until it is set again. A test changes `.git` with it.
#[doc(hidden)]
pub fn when_git_is_listed(hook: Option<Box<dyn FnMut()>>) {
    LISTED.with(|listed| *listed.borrow_mut() = hook);
}

/// Runs `hook` before each file a copy on this thread opens on the agent's
/// copy, for a reader or a lock owner it moves there, until it is set
/// again. An error from `hook` fails that open. A test fails a move with it.
#[doc(hidden)]
pub fn when_a_copy_moves(hook: Option<Moving>) {
    MOVING.with(|moving| *moving.borrow_mut() = hook);
}

/// Runs `hook` each time an open for writing on this thread has looked at
/// the file, before it copies it, until it is set again. A test replaces
/// your file with it.
#[doc(hidden)]
pub fn when_a_write_opens(hook: Option<Box<dyn FnMut()>>) {
    WRITING.with(|writing| *writing.borrow_mut() = hook);
}

/// Runs `hook` with each descriptor that a sync on this thread syncs,
/// before it syncs it, until it is set again. A test sees what an fsync or
/// a rename syncs with it.
#[doc(hidden)]
pub fn when_a_descriptor_syncs(hook: Option<Syncing>) {
    SYNCING.with(|syncing| *syncing.borrow_mut() = hook);
}

/// Runs `hook` at each step of a rename, an exchange, or a removal on this
/// thread: once it has changed the tree, and once it has made each record,
/// until it is set again. A test stops the server there with it.
#[doc(hidden)]
pub fn when_a_move_steps(hook: Option<Box<dyn FnMut()>>) {
    STEPPING.with(|stepping| *stepping.borrow_mut() = hook);
}

/// A step of a rename, an exchange, or a removal, where a test can stop the
/// server.
fn step() {
    STEPPING.with(|hook| hook.borrow_mut().as_mut().map(|hook| hook()));
}

/// Syncs `fd`, or with `data_only`, only what reading it back needs.
fn sync(fd: BorrowedFd, data_only: bool) -> Result<(), i32> {
    SYNCING.with(|hook| hook.borrow_mut().as_mut().map(|hook| hook(fd)));
    sys::fsync(fd, data_only).map_err(errno)
}

/// Syncs the directory or the regular file at `path` in `within`, if there is
/// one, and all of it, but not what is beneath a directory. Returns it if it
/// is a directory.
fn sync_beneath(within: BorrowedFd, path: &[u8]) -> Result<Option<OwnedFd>, i32> {
    let found = match sys::open_beneath(within, &c(path), READ_FLAGS).map_err(errno) {
        Ok(found) => found,
        Err(libc::ENOENT | libc::ENOTDIR | libc::ELOOP | libc::ENXIO) => return Ok(None),
        Err(error) => return Err(error),
    };
    let mode = sys::fstat(found.as_fd()).map_err(errno)?.st_mode;
    let is_dir = is(mode, libc::S_IFDIR);
    if is_dir || is(mode, libc::S_IFREG) {
        sync(found.as_fd(), false)?;
    }
    Ok(is_dir.then_some(found))
}

/// How many times a capture copies a `.git` that changes while it copies.
const CAPTURES: usize = 5;

/// The copy of your `.git`.
struct Git {
    copy: OwnedFd,
    /// The path in it of each directory of objects, which the copy has
    /// empty, because the guest reads your own live.
    live: BTreeSet<Vec<u8>>,
}

/// The directories of objects in a git directory: git's own, and the one
/// where Git LFS keeps its files, each named by the hash of its content too.
const OBJECTS: [&[u8]; 2] = [b"objects", b"lfs/objects"];

/// Where a directory of your `.git` sits, for whether its [`OBJECTS`] are
/// directories of objects. A branch can have those names too.
#[derive(Clone, Copy, PartialEq)]
enum Within {
    /// It is a git directory: `.git`, or one that a holder holds.
    Git,
    /// It is `modules` or `worktrees` in a git directory, or beneath one,
    /// and above the git directories there, because a submodule's name can
    /// hold `/`.
    Holder,
    Other,
}

impl Within {
    /// Where the directory `name` sits, in one that sits here. What it lists
    /// then says if it is a git directory in a holder.
    fn of(self, name: &CStr) -> Self {
        let holder = || name.to_str().is_ok_and(|name| HOLDERS.contains(&name));
        match self {
            Within::Holder => Within::Holder,
            Within::Git if holder() => Within::Holder,
            Within::Git | Within::Other => Within::Other,
        }
    }
}

/// What a capture copied of a git directory.
struct Copied {
    seen: Seen,
    /// As in [`Git`].
    live: BTreeSet<Vec<u8>>,
    /// Whether what [`keeps_refs`] is a symlink, or that or `HEAD` is a
    /// special file.
    linked: bool,
}

/// What a capture saw of each entry beneath a git directory, but for what
/// its directories of objects hold, by path. Git can't change an entry
/// without changing what [`seen`] gives for it, or which entries there are.
type Seen = BTreeMap<Vec<u8>, (u32, u64, i64, [i64; 4])>;

/// The mode and inode of an entry, and if it isn't a directory, its size
/// and modification and change times. A directory's times move as git
/// changes its entries, which are seen on their own.
fn seen(stat: &libc::stat) -> (u32, u64, i64, [i64; 4]) {
    match is(stat.st_mode, libc::S_IFDIR) {
        true => (stat.st_mode, stat.st_ino, 0, [0; 4]),
        false => (
            stat.st_mode,
            stat.st_ino,
            stat.st_size,
            [
                stat.st_mtime,
                stat.st_mtime_nsec,
                stat.st_ctime,
                stat.st_ctime_nsec,
            ],
        ),
    }
}

/// Copies the `.git` directory at `root`, if it has one, to `git` in
/// `pending`, but for the objects, and writes `head`. Returns the copy. Git
/// can change `.git` while it is copied, as when it packs refs, so the copy
/// is checked against what `.git` holds afterwards, and made again if they
/// differ.
fn capture(root: BorrowedFd, pending: BorrowedFd) -> io::Result<Option<Git>> {
    let git = match sys::open_beneath(root, c".git", PATH_FLAGS) {
        Ok(git) => git,
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
        Err(error) => return Err(error),
    };
    let stat = sys::fstat(git.as_fd())?;
    // A `.git` file, as in a linked worktree, or a symlink, stays live.
    if !is(stat.st_mode, libc::S_IFDIR) {
        return Ok(None);
    }
    for _ in 0..CAPTURES {
        sys::mkdirat(pending, GIT, DIR_MODE)?;
        let copy = sys::open_beneath(pending, GIT, libc::O_PATH | libc::O_DIRECTORY)?;
        let mut copied = Copied {
            seen: Seen::new(),
            live: BTreeSet::new(),
            linked: false,
        };
        copy_tree(git.as_fd(), copy.as_fd(), b"", Within::Git, &mut copied)?;
        let Copied { seen, live, linked } = copied;
        let mut now = Seen::new();
        walk(git.as_fd(), b"", &live, &mut now)?;
        if seen == now {
            finish(copy.as_fd(), &stat)?;
            write_head(pending, copy.as_fd(), linked)?;
            return Ok(Some(Git { copy, live }));
        }
        remove_tree(pending, GIT)?;
    }
    Err(io::Error::other(
        "git kept changing `.git` while it was captured",
    ))
}

/// Writes `head` in `pending`, for the copy of `.git`.
fn write_head(pending: BorrowedFd, copy: BorrowedFd, linked: bool) -> io::Result<()> {
    // `HEAD` and the refs are read from the copy, so they are what the
    // guest sees. A ref that is a symlink is read as a symbolic ref, but a
    // symlink at `packed-refs`, in a reftable, or on the way to a ref,
    // would be followed, and a special file there could block the read, so
    // then no ref is read. A `HEAD` that names no commit git could read
    // counts as none, so a branch import starts from the agent's history
    // alone.
    let path = format!("/proc/self/fd/{}", copy.as_raw_fd());
    let head = match linked {
        true => Ok(None),
        false => git::Repository::at(path).resolve("HEAD"),
    };
    let head = match head {
        Ok(Some(id)) => format!("{id}\n"),
        Ok(None) | Err(git::Error::Corrupt(_)) => "none\n".to_owned(),
        Err(git::Error::Io(error)) => return Err(error),
    };
    let flags = libc::O_WRONLY | libc::O_EXCL;
    let file = sys::create_beneath(pending, HEAD, flags, FILE_MODE)?;
    if sys::pwrite(file.as_fd(), head.as_bytes(), 0)? != head.len() {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    Ok(())
}

/// Records what each entry beneath the directory `from`, at `path` in a
/// git directory, is now, but for what the directories in `live` hold.
fn walk(from: BorrowedFd, path: &[u8], live: &BTreeSet<Vec<u8>>, out: &mut Seen) -> io::Result<()> {
    for (name, _, _) in names(from).map_err(io::Error::from_raw_os_error)? {
        let inner = join(path, &name);
        let entry = match sys::open_beneath(from, &c(&name), PATH_FLAGS) {
            Ok(entry) => entry,
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => continue,
            Err(error) => return Err(error),
        };
        let stat = sys::fstat(entry.as_fd())?;
        if is(stat.st_mode, libc::S_IFDIR) && !live.contains(&inner) {
            walk(entry.as_fd(), &inner, live, out)?;
        }
        out.insert(inner, seen(&stat));
    }
    Ok(())
}

/// Removes the directory `name` in `directory`, and everything in it, which
/// a capture made or a server that stopped left. It holds no directory open
/// and no whole path for each level, because an agent decides how deep what it
/// left goes.
fn remove_tree(directory: BorrowedFd, name: &CStr) -> io::Result<()> {
    // The path of the last one it went into. What is left is in it, or in a
    // directory above it.
    let mut path = Vec::new();
    // The length of the path that each one is in, its name there, and whether
    // what was in it has been removed.
    let mut left = vec![(0, name.to_owned(), false)];
    while let Some((within, last, emptied)) = left.pop() {
        path.truncate(within);
        let above = sys::open_beneath(directory, &c(&path), libc::O_PATH | libc::O_DIRECTORY)?;
        // An empty one goes as it is, as `objects` does, whose mode may not
        // let it be read.
        match sys::unlinkat(above.as_fd(), &last, libc::AT_REMOVEDIR) {
            Err(error) if error.raw_os_error() == Some(libc::ENOTEMPTY) && !emptied => {}
            removed => {
                removed?;
                continue;
            }
        }
        let made = sys::open_beneath(above.as_fd(), &last, libc::O_RDONLY | libc::O_DIRECTORY)?;
        // The copy can have your mode, which may not let it be changed.
        sys::fchmod(made.as_fd(), DIR_MODE)?;
        path = join(&path, last.to_bytes());
        // Once everything pushed after it is gone, it is empty.
        left.push((within, last, true));
        for (entry, _, _) in names(made.as_fd()).map_err(io::Error::from_raw_os_error)? {
            let entry = c(&entry);
            match sys::unlinkat(made.as_fd(), &entry, 0) {
                Err(error) if error.raw_os_error() == Some(libc::EISDIR) => {
                    left.push((path.len(), entry, false));
                }
                removed => removed?,
            }
        }
    }
    Ok(())
}

/// Removes what the tree of a share of kept state holds with no record, or
/// after its `DELETE`: what a server that stopped between changing the tree
/// and recording it left there. It leaves what `ours` refuses alone. It holds
/// no directory open for each level, because the agent decides how deep they
/// go. Calls `lost` with each path in `entries` that the tree lacks, and its
/// entry, but for what is beneath another such path.
fn prune(
    tree: BorrowedFd,
    entries: &Paths<Entry>,
    ours: &dyn Fn(&[u8]) -> bool,
    lost: &mut dyn FnMut(&[u8], &Entry) -> io::Result<()>,
) -> io::Result<()> {
    // The share's root is always there.
    let root = Entry::Dir {
        mode: DIR_MODE,
        opaque: false,
    };
    // A lost path, and a directory that is another kind of file in the tree.
    // All beneath one comes right after it.
    let (mut gone, mut replaced) = (None::<Vec<u8>>, None::<Vec<u8>>);
    let within = |path: &[u8], above: &Option<Vec<u8>>| {
        (above.as_ref()).is_some_and(|above| beneath(path, above))
    };
    for (path, entry) in std::iter::once((Vec::new(), &root)).chain(entries.beneath(b"")) {
        if *entry == Entry::Deleted || within(&path, &gone) {
            continue;
        }
        let above = split(&path).0;
        let listed = above.is_empty() || matches!(entries.get(above), Some(Entry::Dir { .. }));
        if !listed || within(&path, &replaced) {
            lost(&path, entry)?;
            gone = Some(path);
            continue;
        }
        if !matches!(entry, Entry::Dir { .. }) {
            continue;
        }
        let dir = match sys::open_beneath(tree, &c(&path), libc::O_PATH | libc::O_DIRECTORY) {
            Ok(dir) => dir,
            Err(error) if error.raw_os_error() == Some(libc::ENOTDIR) => {
                replaced = Some(path);
                continue;
            }
            // The directory above it lacked it.
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) && !path.is_empty() => {
                gone = Some(path);
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut there = BTreeSet::new();
        for (name, _, _) in names(dir.as_fd()).map_err(io::Error::from_raw_os_error)? {
            let at = join(&path, &name);
            if !ours(&at) {
                continue;
            }
            if !matches!(entries.get(&at), Some(Entry::Deleted) | None) {
                there.insert(name);
                continue;
            }
            match sys::unlinkat(dir.as_fd(), &c(&name), 0) {
                Err(error) if error.raw_os_error() == Some(libc::EISDIR) => {
                    remove_tree(dir.as_fd(), &c(&name))?;
                }
                removed => removed?,
            }
        }
        for (name, entry) in entries.within(&path) {
            if *entry != Entry::Deleted && !there.contains(name) {
                lost(&join(&path, name), entry)?;
            }
        }
    }
    Ok(())
}

/// Makes the empty file of the whiteout at `path`, which the tree of a share
/// of kept state lacks. Returns whether it could, which it can't once the
/// directory isn't there.
fn make_whiteout(tree: BorrowedFd, path: &[u8]) -> io::Result<bool> {
    let flags = libc::O_WRONLY | libc::O_EXCL;
    match sys::create_beneath(tree, &c(path), flags, FILE_MODE) {
        Err(error) => match error.raw_os_error() {
            Some(libc::EEXIST) => Ok(true),
            Some(libc::ENOENT | libc::ENOTDIR) => Ok(false),
            _ => Err(error),
        },
        Ok(_) => Ok(true),
    }
}

/// Whether `path` in a git directory is where git keeps refs, or beneath
/// it.
fn keeps_refs(path: &[u8]) -> bool {
    let top = path.split(|&byte| byte == b'/').next();
    matches!(top, Some(b"packed-refs" | b"refs" | b"reftable"))
}

/// Copies the directory `from`, at `path` in a git directory, where it sits
/// `within`, into the directory `to`, but for the objects. What it copied
/// goes in `copied`.
fn copy_tree(
    from: BorrowedFd,
    to: BorrowedFd,
    path: &[u8],
    within: Within,
    copied: &mut Copied,
) -> io::Result<()> {
    let listed = names(from).map_err(io::Error::from_raw_os_error)?;
    if path.is_empty() {
        LISTED.with(|hook| hook.borrow_mut().as_mut().map(|hook| hook()));
    }
    // The names listed decide, not a lookup, so the check sees a name that
    // git adds since, and the copy is made again.
    let lists = |entry: &CStr| listed.iter().any(|(name, _, _)| name == entry.to_bytes());
    let within = match within {
        Within::Holder if bare(lists) => Within::Git,
        within => within,
    };
    if within == Within::Git {
        // Each is live even when it is a symlink, or isn't there, but the
        // guest reaches one only through directories that it sees.
        copied
            .live
            .extend(OBJECTS.map(|objects| join(path, objects)));
    }
    for (name, _, _) in listed {
        let inner = join(path, &name);
        let name = c(&name);
        let entry = match sys::open_beneath(from, &name, PATH_FLAGS) {
            Ok(entry) => entry,
            // Git removed it since, such as a lock file.
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => continue,
            Err(error) => return Err(error),
        };
        let stat = sys::fstat(entry.as_fd())?;
        match stat.st_mode & libc::S_IFMT {
            libc::S_IFDIR => {
                sys::mkdirat(to, &name, DIR_MODE)?;
                let made = sys::open_beneath(to, &name, libc::O_PATH | libc::O_DIRECTORY)?;
                // The guest reads objects live, so they are left out here.
                if !copied.live.contains(&inner) {
                    let within = within.of(&name);
                    copy_tree(entry.as_fd(), made.as_fd(), &inner, within, copied)?;
                }
                finish(made.as_fd(), &stat)?;
                copied.seen.insert(inner, seen(&stat));
            }
            libc::S_IFREG => {
                // Git can replace the file since, even with a symlink or a
                // directory. It is left out, so the check sees the change.
                let source = match sys::open_beneath(from, &name, READ_FLAGS) {
                    Ok(source) => source,
                    Err(error)
                        if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ELOOP)) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let stat = sys::fstat(source.as_fd())?;
                if !is(stat.st_mode, libc::S_IFREG) {
                    continue;
                }
                let flags = libc::O_WRONLY | libc::O_EXCL;
                let made = sys::create_beneath(to, &name, flags, FILE_MODE)?;
                copy_contents(source.as_fd(), made.as_fd())?;
                finish(made.as_fd(), &stat)?;
                copied.seen.insert(inner, seen(&stat));
            }
            libc::S_IFLNK => {
                let target = sys::readlink(entry.as_fd(), c"")?;
                let target =
                    CString::new(target).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
                sys::symlinkat(&target, to, &name)?;
                copied.linked |= keeps_refs(&inner);
                copied.seen.insert(inner, seen(&stat));
            }
            _ => {
                copied.linked |= inner == b"HEAD" || keeps_refs(&inner);
                sys::mknodat(
                    to,
                    &name,
                    stat.st_mode & libc::S_IFMT | FILE_MODE,
                    stat.st_rdev,
                )?;
                // A special file has no contents, and nothing opens it to
                // set its mode and times.
                let made = sys::open_beneath(to, &name, PATH_FLAGS)?;
                let path = CString::new(format!("/proc/self/fd/{}", made.as_raw_fd()))
                    .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
                // SAFETY: `path` is NUL-terminated and outlives the call.
                if unsafe { libc::chmod(path.as_ptr(), stat.st_mode & PERMISSIONS) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                copied.seen.insert(inner, seen(&stat));
            }
        }
    }
    Ok(())
}

/// Gives a copy the mode and times of your file, which `stat` describes.
fn finish(copy: BorrowedFd, stat: &libc::stat) -> io::Result<()> {
    let opened;
    let fd = match is(stat.st_mode, libc::S_IFDIR) {
        // `fchmod` and `futimens` need a descriptor that isn't `O_PATH`.
        true => {
            opened = sys::open_beneath(copy, c".", libc::O_RDONLY | libc::O_DIRECTORY)?;
            opened.as_fd()
        }
        false => copy,
    };
    sys::fchmod(fd, stat.st_mode & PERMISSIONS)?;
    sys::futimens(fd, &times_of(stat))
}

impl Cow {
    /// A share of `root`, or with `file`, of the file with that name in it,
    /// that keeps its changes in `pending`, which must be empty, so a run
    /// never takes over another's changes.
    pub(super) fn new(
        root: OwnedFd,
        file: Option<CString>,
        pending: OwnedFd,
        owner: Owner,
    ) -> io::Result<Self> {
        for fd in [&root, &pending] {
            if !is(sys::fstat(fd.as_fd())?.st_mode, libc::S_IFDIR) {
                return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
            }
        }
        let only = file.map(|name| Only::new(&root, name)).transpose()?;
        let store = Store::new(pending)?;
        // A `.git` beside a file isn't in the file's share.
        let git = match only {
            Some(_) => None,
            None => capture(root.as_fd(), store.pending.as_fd())?,
        };
        let made = Kept::default();
        let share = Self::serving(Some(root), owner, git, store, None, made)?;
        Ok(Self { only, ..share })
    }

    /// A share of kept state in `directory`, which holds what an earlier
    /// run's guest wrote, or nothing. With `names`, it keeps only the names
    /// listed there, and the rest in the run's directory, which must be
    /// empty.
    pub(super) fn state(
        directory: OwnedFd,
        names: Option<(Vec<CString>, OwnedFd)>,
        owner: Owner,
    ) -> io::Result<Self> {
        if !is(sys::fstat(directory.as_fd())?.st_mode, libc::S_IFDIR) {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        let (names, run) = match names {
            Some((names, run)) => {
                let names = names.into_iter().map(CString::into_bytes);
                (Some(names.collect::<BTreeSet<_>>()), Some(run))
            }
            None => (None, None),
        };
        let ours = |path: &[u8]| names.as_ref().is_none_or(|names| listed(names, path));
        match sys::mkdirat(directory.as_fd(), TREE, DIR_MODE) {
            Err(error) if error.raw_os_error() != Some(libc::EEXIST) => return Err(error),
            _ => {}
        }
        let tree = sys::open_beneath(directory.as_fd(), TREE, libc::O_PATH | libc::O_DIRECTORY)?;
        let flags = libc::O_RDWR | libc::O_APPEND;
        let records = sys::create_beneath(directory.as_fd(), RECORDS, flags, FILE_MODE)?;
        // Another server may be changing the tree, and holds the records
        // until it has recorded that.
        hold_records(records.as_fd())?;
        let mut kept = Kept::default();
        // An earlier server may not have synced a removal.
        let mut removed = Paths::default();
        let (from, within) = (records.as_fd(), tree.as_fd());
        let read = (kept.read(from, within, &ours, &mut removed))
            .and_then(|()| kept.mend(from, within, &ours))
            .and_then(|()| kept.read(from, within, &ours, &mut removed));
        let_records_go(records.as_fd())?;
        read?;
        let shared = Store::serving(directory, tree, records, kept.len)?;
        let (store, listed) = match (names, run) {
            (Some(names), Some(run)) => (Store::new(run)?, Some((names, shared))),
            _ => (shared, None),
        };
        let share = Self::serving(None, owner, None, store, listed, kept)?;
        Ok(Self { removed, ..share })
    }

    fn serving(
        root: Option<OwnedFd>,
        owner: Owner,
        git: Option<Git>,
        store: Store,
        listed: Option<(BTreeSet<Vec<u8>>, Store)>,
        kept: Kept,
    ) -> io::Result<Self> {
        let mut paths = Paths::default();
        paths.insert(b"", ROOT);
        let (device, _) = file_id(root.as_ref().unwrap_or(&store.tree).as_fd())
            .map_err(io::Error::from_raw_os_error)?;
        Ok(Self {
            root,
            only: None,
            owner,
            git,
            store,
            listed,
            entries: kept.entries,
            xattrs: kept.xattrs,
            based: Paths::default(),
            unsynced: kept.unsynced,
            made: Paths::default(),
            removed: Paths::default(),
            moved: None,
            nodes: BTreeMap::from([(
                ROOT,
                Node {
                    path: NodePath::Place(Place::root()),
                    lookups: 1,
                    number: None,
                    mode: None,
                    removed: None,
                },
            )]),
            paths,
            handles: BTreeMap::new(),
            open_files: BTreeSet::new(),
            open_dir_entries: 0,
            locks: BTreeMap::new(),
            held: Vec::new(),
            descriptors: descriptors()?,
            inodes: RefCell::new(inodes::Inodes::new(device)),
            next_node: ROOT + 1,
            next_handle: 1,
        })
    }

    /// What the share reaches of yours, if it shows any: its root, or a
    /// file share's file alone. Then its pending directories.
    pub(super) fn reached(&self) -> (Option<BorrowedFd<'_>>, Vec<BorrowedFd<'_>>) {
        let only = self.only.as_ref().map(|only| &only.file);
        let stores = self.stores().map(|store| store.pending.as_fd());
        (
            only.or(self.root.as_ref()).map(AsFd::as_fd),
            stores.collect(),
        )
    }

    /// Each store the share has.
    fn stores(&self) -> impl Iterator<Item = &Store> {
        std::iter::once(&self.store).chain(self.listed.as_ref().map(|(_, store)| store))
    }

    /// Whether `path` is one of the names the share keeps, or beneath one,
    /// in a share that keeps only the names it lists.
    fn is_listed(&self, path: &[u8]) -> bool {
        matches!(&self.listed, Some((names, _)) if listed(names, path))
    }

    /// The store that holds `path`.
    fn store(&self, path: &[u8]) -> &Store {
        match &self.listed {
            Some((names, store)) if listed(names, path) => store,
            _ => &self.store,
        }
    }

    /// The store in the directory of a share of kept state, which other
    /// servers can serve too.
    fn shared(&self) -> &Store {
        self.listed.as_ref().map_or(&self.store, |(_, store)| store)
    }

    /// Whether the store that [`Cow::shared`] gives holds `path`.
    fn is_shared(&self, path: &[u8]) -> bool {
        self.listed.is_none() || self.is_listed(path)
    }

    /// What the share, one of kept state, has at `path` as an overlay's
    /// layer.
    pub(super) fn layer(&self, path: &[u8]) -> Layer {
        let shows = |entry: &Entry| !matches!(entry, Entry::Deleted) && *entry != WHITEOUT;
        match self.entries.get(path) {
            None | Some(Entry::Deleted) => Layer::Nothing,
            Some(entry) if *entry == WHITEOUT => Layer::Whiteout,
            Some(Entry::Symlink { .. }) => Layer::Symlink,
            Some(Entry::File { .. } | Entry::Special { .. }) => Layer::File,
            Some(Entry::Dir { .. }) => {
                match self.entries.beneath(path).any(|(_, entry)| shows(entry)) {
                    true => Layer::Directory,
                    false => Layer::EmptyDirectory,
                }
            }
        }
    }

    /// Whether this is a share of kept state, which shows none of your
    /// files.
    pub(super) fn kept(&self) -> bool {
        self.root.is_none()
    }

    /// Takes the `flock` on the records of a share of kept state, and reads
    /// what another server recorded since.
    fn hold(&mut self) -> Result<(), i32> {
        let records = Rc::clone(&self.shared().records);
        hold_records(records.as_fd()).map_err(errno)?;
        let read = sys::fstat(records.as_fd()).and_then(|stat| {
            match stat.st_size as u64 == self.shared().recorded.get() {
                true => Ok(()),
                false => self.read_on(records.as_fd()),
            }
        });
        read.map_err(|error| {
            self.let_go();
            errno(error)
        })
    }

    /// Reads what another server put in `records`, those of a share of kept
    /// state, which this holds. A node at a path it removed names nothing from
    /// now on. The records can't tell a rename from a removal, so a node the
    /// other server moved names nothing too.
    fn read_on(&mut self, records: BorrowedFd) -> io::Result<()> {
        let mut kept = Kept {
            entries: std::mem::take(&mut self.entries),
            xattrs: std::mem::take(&mut self.xattrs),
            unsynced: std::mem::take(&mut self.unsynced),
            len: self.shared().recorded.get(),
            ..Kept::default()
        };
        let (mut deleted, mut moved) = (Paths::default(), Paths::default());
        let read = kept
            .rest(records, self.shared().tree.as_fd())
            .and_then(|mut rest| {
                while let Some(change) = kept.next(&mut rest, &|path| self.is_shared(path))? {
                    match change {
                        Change::Deleted(path, dropped) => {
                            self.keep_numbers(&path);
                            for (beneath, entry) in dropped.tree(b"") {
                                self.keep_mode(&join(&path, &beneath), entry);
                            }
                            self.move_nodes(&path, None);
                            self.removed.insert(&path, false);
                            moved.take(&path);
                            deleted.insert(&path, ());
                        }
                        Change::Moved(path) => {
                            moved.insert(&path, ());
                        }
                    }
                }
                Ok(())
            });
        self.shared().recorded.set(kept.len);
        (self.entries, self.xattrs, self.unsynced) = (kept.entries, kept.xattrs, kept.unsynced);
        read?;
        for (path, ()) in deleted.tree(b"") {
            if self.entries.get(&path) == Some(&Entry::Deleted) {
                // A server that stopped inside the removal left the copy,
                // which would keep its name taken.
                let _ = match self.unlink_upper(&path, 0) {
                    Err(libc::EISDIR) => self.unlink_upper(&path, libc::AT_REMOVEDIR),
                    removed => removed,
                };
            }
        }
        // Each file that is open has kept its number by now.
        for (path, ()) in moved.tree(b"") {
            let copy = self.open_upper(&path, PATH_FLAGS);
            if let Ok(file) = copy.and_then(|copy| file_id(copy.as_fd())) {
                self.inodes.get_mut().renew(file);
            }
        }
        Ok(())
    }

    /// Has each file that the guest has open at `path` or beneath it keep
    /// the inode number it has now.
    fn keep_numbers(&mut self, path: &[u8]) {
        let nodes: Vec<u64> = self.paths.tree(path).map(|(_, &node)| node).collect();
        for node in nodes {
            let open = self.handles_on(node).find_map(|(_, handle)| match handle {
                Handle::File { fd, .. } => sys::fstat(fd.as_fd()).ok(),
                Handle::Dir { .. } => None,
            });
            let number = open.and_then(|stat| self.shown((stat.st_dev, stat.st_ino)).ok());
            if let Some(found) = self.nodes.get_mut(&node) {
                found.number = number;
            }
        }
    }

    /// Has the node at `path` keep the mode of `entry`, which goes.
    fn keep_mode(&mut self, path: &[u8], entry: &Entry) {
        let node = self.paths.get(path);
        if let Some(found) = node.and_then(|node| self.nodes.get_mut(node)) {
            found.mode = Some(entry.mode());
        }
    }

    /// Lets the `flock` on the records go.
    fn let_go(&self) {
        let _ = let_records_go(self.shared().records.as_fd());
    }

    /// The sockets of the processes that set the times of the copies.
    pub(super) fn times(&self) -> Vec<RawFd> {
        self.stores().map(|store| store.times.socket()).collect()
    }

    /// Opens your file at `path` with `flags`. A file share opens the file
    /// it checked, and fails with `ESTALE` once your host put another in its
    /// place.
    fn open_lower(&self, path: &[u8], flags: i32) -> Result<OwnedFd, i32> {
        if let (Some(only), Some(root)) = (&self.only, &self.root)
            && !path.is_empty()
        {
            let found = still_the_file(&only.file, root, &c(path))?;
            return match flags & libc::O_PATH {
                0 => self.open_again(found.as_fd(), flags),
                _ => Ok(found),
            };
        }
        let (dir, path) = self.lower(path).ok_or(libc::ENOENT)?;
        sys::open_beneath(dir, &c(path), flags).map_err(errno)
    }

    /// Opens the file of yours that `fd` has open again, with `flags`,
    /// wherever it is now.
    fn open_again(&self, fd: BorrowedFd, flags: i32) -> Result<OwnedFd, i32> {
        let flags = flags & !libc::O_NOFOLLOW;
        sys::open_held(self.descriptors.as_fd(), fd, flags).map_err(errno)
    }

    /// Where your file at `path` is, as the guest sees it: the copy of your
    /// `.git` for what it holds, and the root for everything else, objects
    /// included.
    fn lower<'a>(&self, path: &'a [u8]) -> Option<(BorrowedFd<'_>, &'a [u8])> {
        let root = self.root.as_ref()?;
        if let Some(git) = &self.git {
            let rest = match path {
                b".git" => Some(&b""[..]),
                _ => path.strip_prefix(b".git/"),
            };
            if let Some(rest) = rest
                && !parents(rest).chain([rest]).any(|at| git.live.contains(at))
            {
                return Some((git.copy.as_fd(), rest));
            }
        }
        Some((root.as_fd(), path))
    }

    fn open_upper(&self, path: &[u8], flags: i32) -> Result<OwnedFd, i32> {
        sys::open_beneath(self.store(path).tree.as_fd(), &c(path), flags).map_err(errno)
    }

    /// The directory in the tree that holds `path`, which may be in
    /// another store than the directory's own path, and `path`'s name there.
    fn upper_parent<'a>(&self, path: &'a [u8]) -> Result<(OwnedFd, &'a [u8]), i32> {
        let (dir, name) = split(path);
        let flags = libc::O_PATH | libc::O_DIRECTORY;
        let tree = self.store(path).tree.as_fd();
        Ok((
            sys::open_beneath(tree, &c(dir), flags).map_err(errno)?,
            name,
        ))
    }

    /// What the guest sees at `path`.
    fn view(&self, path: &[u8]) -> Result<View, i32> {
        let mut hidden = false;
        for parent in self.entries.above(path) {
            match parent {
                Entry::Dir { opaque, .. } => hidden |= opaque,
                Entry::Deleted => return Err(libc::ENOENT),
                _ => return Err(libc::ENOTDIR),
            }
        }
        match self.entries.get(path) {
            Some(Entry::Deleted) => Err(libc::ENOENT),
            Some(entry) => {
                let upper = self.open_upper(path, PATH_FLAGS)?;
                let lower = match entry {
                    Entry::Dir { opaque: false, .. } if !hidden => self.lower_dir(path),
                    _ => None,
                };
                Ok(View {
                    entry: Some(entry.clone()),
                    upper: Some(upper),
                    lower,
                })
            }
            None => {
                // A directory is in the tree with no entry only to hold what
                // the agent changed beneath it.
                let upper = self.open_upper(path, PATH_FLAGS).ok().filter(|fd| {
                    sys::fstat(fd.as_fd()).is_ok_and(|stat| is(stat.st_mode, libc::S_IFDIR))
                });
                let lower = match (hidden, &upper) {
                    (true, _) => None,
                    (false, None) => Some(self.open_lower(path, PATH_FLAGS)?),
                    (false, Some(_)) => self.lower_dir(path),
                };
                if upper.is_none() && lower.is_none() {
                    return Err(libc::ENOENT);
                }
                Ok(View {
                    entry: None,
                    upper,
                    lower,
                })
            }
        }
    }

    /// Your directory at `path`, if you have one.
    fn lower_dir(&self, path: &[u8]) -> Option<OwnedFd> {
        self.open_lower(path, PATH_FLAGS)
            .ok()
            .filter(|fd| sys::fstat(fd.as_fd()).is_ok_and(|stat| is(stat.st_mode, libc::S_IFDIR)))
    }

    /// The path that leads to `node`, or `ESTALE` once it leads to another
    /// node, and then the guest's kernel looks its name up again.
    fn path(&self, node: u64) -> Result<Vec<u8>, i32> {
        match &self.nodes.get(&node).ok_or(libc::ESTALE)?.path {
            NodePath::Place(at) => Ok(self.paths.path(at)),
            NodePath::Replaced(_) => Err(libc::ESTALE),
            NodePath::Gone => Err(libc::ENOENT),
        }
    }

    /// The path that led to `node` last, which may lead to another by now.
    fn last_path(&self, node: u64) -> Result<Vec<u8>, i32> {
        match self.nodes.get(&node).map(|found| &found.path) {
            Some(NodePath::Replaced(path)) => Ok(path.clone()),
            _ => self.path(node),
        }
    }

    /// Each handle the guest has open on the file `node`.
    fn handles_on(&self, node: u64) -> impl Iterator<Item = (u64, &Handle)> {
        let all = (node, 0)..=(node, u64::MAX);
        (self.open_files.range(all)).filter_map(|(_, id)| Some((*id, self.handles.get(id)?)))
    }

    /// Your file that the guest has open as `node`, if it has one, which is
    /// what the node is even once you replace or remove that file.
    fn reading(&self, node: u64) -> Option<&OwnedFd> {
        self.handles_on(node).find_map(|(_, handle)| match handle {
            Handle::File {
                fd, lower: true, ..
            } => Some(fd),
            _ => None,
        })
    }

    /// Whether the guest has a file of yours open as `node` that isn't the
    /// one that `stat` describes.
    fn reads_another(&self, node: u64, stat: &libc::stat) -> Result<bool, i32> {
        match self.reading(node) {
            Some(fd) => Ok(!is_file(fd.as_fd(), stat)?),
            None => Ok(false),
        }
    }

    /// The path of a directory node.
    fn directory(&self, node: u64) -> Result<Vec<u8>, i32> {
        let path = self.path(node)?;
        match self.view(&path)?.is_dir()? {
            true => Ok(path),
            false => Err(libc::ENOTDIR),
        }
    }

    /// Records `line`, a change to `path`, in the store that holds `path`.
    fn record(&self, path: &[u8], line: Vec<u8>) -> Result<(), i32> {
        self.record_all(path, std::iter::once(line))
    }

    /// Records each of `lines`, all of them or none, in the store that holds
    /// `path`.
    fn record_all(&self, path: &[u8], mut lines: impl Iterator<Item = Vec<u8>>) -> Result<(), i32> {
        let store = self.store(path);
        let mut added = Added::new(store.records.as_fd());
        let written = (lines.try_for_each(|line| added.line(&line))).and_then(|()| added.flush());
        if let Err(error) = written {
            // A record is a whole line or none, so the next one starts on a
            // line of its own.
            let _ = sys::ftruncate(store.records.as_fd(), store.recorded.get());
            return Err(errno(error));
        }
        store.recorded.set(store.recorded.get() + added.len);
        Ok(())
    }

    /// Records a move before it is made: as one group in the store that holds
    /// `path`, a `MOVE` record of the copy with inode `ino` moving to `path` in
    /// the tree, the `BASE` record of each path in `unbased`, and `lines`, what
    /// the move changes. Returns how long the records were before, for
    /// [`Cow::take_back`].
    fn record_move(
        &self,
        path: &[u8],
        ino: u64,
        unbased: impl Iterator<Item = Vec<u8>> + Clone,
        lines: impl Iterator<Item = Vec<u8>> + Clone,
    ) -> Result<u64, i32> {
        let before = self.store(path).recorded.get();
        let mut head = b"MOVE".to_vec();
        quote(&mut head, path);
        // Counted on a pass of their own, because together they can be far
        // larger than what the share keeps.
        let count = unbased.clone().count() + lines.clone().count();
        head.extend(format!(" {ino} {count}").bytes());
        let bases = unbased.map(|path| self.base_record(&path));
        self.record_all(path, std::iter::once(head).chain(bases).chain(lines))?;
        step();
        Ok(before)
    }

    /// Syncs what a move of the copy at `path` to `to` relies on, once it is
    /// recorded and before the tree changes: what the copy holds, and the
    /// records. As for an fsync, only the store that outlives the run needs
    /// it.
    fn sync_move(&mut self, path: &[u8], to: &[u8]) -> Result<(), i32> {
        if !self.is_shared(to) {
            return Ok(());
        }
        self.sync_removals()?;
        match self.open_copy(path, READ_FLAGS) {
            Ok(copy) => {
                sync(copy.as_fd(), false)?;
                self.unsynced.remove(path);
            }
            // A directory, or what your host put in the copy's place.
            Err(libc::ELOOP | libc::ENXIO) => {}
            Err(error) => return Err(error),
        }
        self.sync_records()
    }

    /// Syncs the name that a move gave the copy now at each of `paths`,
    /// before a record says that the tree shows the move. Any later sync of
    /// the records puts that record on disk, whether the move is there or
    /// not.
    fn sync_moved(&mut self, paths: &[&[u8]]) -> Result<(), i32> {
        for path in paths {
            self.moved = Some((path.to_vec(), self.store(path).recorded.get()));
            if self.is_shared(path) {
                // If a sync fails, the next sync of the records tries each
                // one that is left again, because the move's records are
                // there already.
                self.unsynced.insert(split(path).0, ());
            }
        }
        for path in paths {
            if self.is_shared(path) {
                self.sync_upper(split(path).0)?;
            }
        }
        Ok(())
    }

    /// Records that the tree shows the move to `path`, so that the group
    /// [`Cow::record_move`] wrote counts whatever the tree holds later.
    fn record_moved(&self, path: &[u8]) -> Result<(), i32> {
        let mut line = b"MOVED".to_vec();
        quote(&mut line, path);
        self.record(path, line)?;
        step();
        Ok(())
    }

    /// Takes back what the store that holds `path` recorded since it was
    /// `len` long, for a move or a removal that failed.
    fn take_back(&self, path: &[u8], len: u64) {
        let store = self.store(path);
        if sys::ftruncate(store.records.as_fd(), len).is_ok() {
            store.recorded.set(len);
            // What is recorded next can end where the last sync did.
            store.synced.set(store.synced.get().min(len));
        }
    }

    /// Records that `path` is now `entry`, which isn't a deletion.
    fn set(&mut self, path: &[u8], entry: Entry) -> Result<(), i32> {
        self.record(path, line(path, &entry))?;
        let before = self.entries.insert(path, entry);
        if self.replaces(path) {
            self.removed.remove(path);
        } else if matches!(before, None | Some(Entry::Deleted)) && !self.kept() {
            self.made.insert(path, ());
        }
        Ok(())
    }

    /// Records that `path`, just made in the tree, is `entry`, or removes it
    /// from the tree again, so a path is in the tree only with its record.
    fn keep(&mut self, path: &[u8], entry: Entry) -> Result<(), i32> {
        let flags = match entry {
            Entry::Dir { .. } => libc::AT_REMOVEDIR,
            _ => 0,
        };
        self.set(path, entry).inspect_err(|_| {
            let _ = self.unlink_upper(path, flags);
        })
    }

    /// Records your file at `path` as it is before the agent's first change
    /// there. `stat` is your file's, if the caller has it.
    fn base(&mut self, path: &[u8], stat: Option<&libc::stat>) -> Result<(), i32> {
        if self.lacks_base(path) {
            let line = match stat {
                Some(_) => base_line(path, stat),
                None => self.base_record(path),
            };
            self.record(path, line)?;
            self.based.insert(path, ());
        }
        Ok(())
    }

    /// Whether `path` still needs a `BASE` record. One in a share of kept
    /// state never does.
    fn lacks_base(&self, path: &[u8]) -> bool {
        !self.kept() && !self.based.contains(path)
    }

    /// The `BASE` record of your file at `path` as it is now.
    fn base_record(&self, path: &[u8]) -> Vec<u8> {
        let lower = self.open_lower(path, PATH_FLAGS).ok();
        let stat = lower.and_then(|fd| sys::fstat(fd.as_fd()).ok());
        base_line(path, stat.as_ref())
    }

    /// Makes `path`'s directory in the tree.
    fn mkdir_upper(&mut self, path: &[u8]) -> Result<(), i32> {
        self.ready_name()?;
        let (dir, name) = self.upper_parent(path)?;
        sys::mkdirat(dir.as_fd(), &c(name), DIR_MODE).map_err(errno)?;
        self.named_upper(path);
        Ok(())
    }

    /// Makes `path` a regular file in the tree, open with `flags`.
    fn create_upper(&mut self, path: &[u8], flags: i32) -> Result<OwnedFd, i32> {
        let replaces = self.replaces(path);
        if !replaces {
            self.ready_name()?;
        }
        let flags = flags | libc::O_EXCL | libc::O_NOFOLLOW;
        let tree = self.store(path).tree.as_fd();
        let made = sys::create_beneath(tree, &c(path), flags, FILE_MODE).map_err(errno)?;
        if !replaces {
            self.named_upper(path);
        }
        Ok(made)
    }

    /// Whether a regular file made at `path` takes the place of a copy whose
    /// removal isn't synced. The disk then has one of the two there for the
    /// records to name, whether the records or the tree is synced first.
    fn replaces(&self, path: &[u8]) -> bool {
        self.removed.get(path) == Some(&true)
    }

    /// Syncs the records of any removals, because the tree gets a new name,
    /// which is synced before the records are.
    fn ready_name(&mut self) -> Result<(), i32> {
        match self.kept() {
            true => Ok(()),
            false => self.sync_removals(),
        }
    }

    /// Notes that the directory that holds `path` in the tree has a name to
    /// sync before the records.
    fn named_upper(&mut self, path: &[u8]) {
        if !self.kept() {
            self.unsynced.insert(split(path).0, ());
        }
    }

    /// Makes each directory above `path` in the tree.
    fn make_parents(&mut self, path: &[u8]) -> Result<(), i32> {
        for parent in parents(path).skip(1) {
            match self.open_upper(parent, PATH_FLAGS) {
                Ok(_) => {}
                Err(libc::ENOENT) => self.mkdir_upper(parent)?,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Gives `path` the agent's own copy of your file, if it has none yet. It
    /// fails with `ESTALE` if you replaced the file that the guest has open
    /// there, and the guest hasn't looked its name up since.
    fn copy_up(&mut self, path: &[u8]) -> Result<(), i32> {
        let view = self.view(path)?;
        if view.entry.is_some() {
            return Ok(());
        }
        if let Some(&node) = self.paths.get(path)
            && self.reads_another(node, &view.stat()?)?
        {
            return Err(libc::ESTALE);
        }
        self.make_parents(path)?;
        let Some(lower) = &view.lower else {
            // A directory in the tree that you have since removed.
            self.base(path, None)?;
            let entry = Entry::Dir {
                mode: 0o755,
                opaque: false,
            };
            return self.set(path, entry);
        };
        let stat = sys::fstat(lower.as_fd()).map_err(errno)?;
        self.base(path, Some(&stat))?;
        let mode = stat.st_mode & PERMISSIONS;
        let (entry, moves, copy) = match stat.st_mode & libc::S_IFMT {
            libc::S_IFDIR => {
                if view.upper.is_none() {
                    self.mkdir_upper(path)?;
                }
                self.store(path).times.set(path, &times_of(&stat))?;
                let entry = Entry::Dir {
                    mode,
                    opaque: false,
                };
                let copy = file_id(self.open_upper(path, PATH_FLAGS)?.as_fd())?;
                self.set(path, entry)?;
                self.trade(copy, &stat);
                return Ok(());
            }
            kind => {
                let copy = self.create_upper(path, libc::O_WRONLY)?;
                self.unsynced.insert(path, ());
                let made = (|| {
                    let entry = match kind {
                        libc::S_IFREG => {
                            self.copy_file(path, &stat, copy.as_fd())?;
                            Entry::File { mode }
                        }
                        libc::S_IFLNK => Entry::Symlink {
                            target: sys::readlink(lower.as_fd(), c"").map_err(errno)?,
                        },
                        _ => Entry::Special {
                            mode: stat.st_mode,
                            rdev: encode(stat.st_rdev),
                        },
                    };
                    self.store(path).times.set(path, &times_of(&stat))?;
                    // The copy of a symlink or a special file is a
                    // placeholder, so what the guest has open of your file
                    // stays there.
                    let moves = match kind {
                        libc::S_IFREG => self.ready_moves(path, &stat)?,
                        _ => Moves::default(),
                    };
                    Ok((entry, moves, file_id(copy.as_fd())?))
                })();
                // Removing the copy may need the descriptor it holds, as
                // when the move failed with `EMFILE`.
                drop(copy);
                match made {
                    Ok(made) => made,
                    Err(error) => {
                        // A copy with no entry would read as a directory.
                        let _ = self.unlink_upper(path, 0);
                        return Err(error);
                    }
                }
            }
        };
        self.keep(path, entry)?;
        self.trade(copy, &stat);
        // What the guest has open of your file reads the copy from now on,
        // and its locks are taken there, as well as the ones it holds. The
        // locks it holds on your file hold until it lets them go.
        for (from, to, fd) in moves.locks {
            if let Some(mut locks) = self.locks.remove(&from) {
                self.held.push((to, std::mem::replace(&mut locks.fd, fd)));
                self.locks.insert(to, locks);
            }
        }
        for (id, fd) in moves.readers {
            if let Some(Handle::File {
                fd: open,
                lower,
                kept,
                ..
            }) = self.handles.get_mut(&id)
            {
                *kept = Some(std::mem::replace(open, fd));
                *lower = false;
            }
        }
        Ok(())
    }

    /// Opens the agent's copy at `path` for each lock owner and each reader
    /// the guest has of your file there, which `stat` describes, and takes
    /// their locks on it, so that the copy's record is kept only once
    /// nothing can fail its move. One that opened a file you have since
    /// replaced stays on it.
    fn ready_moves(&self, path: &[u8], stat: &libc::stat) -> Result<Moves, i32> {
        let mut moves = Moves::default();
        let Some(node) = self.paths.get(path).copied() else {
            return Ok(moves);
        };
        let all = (node, 0, 0, 0)..=(node, u64::MAX, u64::MAX, u64::MAX);
        for (&key, locks) in self.locks.range(all) {
            if (key.2, key.3) != (stat.st_dev, stat.st_ino) {
                continue;
            }
            let fd = self.open_moved(path, LOCK_FLAGS)?;
            locks.take(fd.as_fd())?;
            let (dev, ino) = file_id(fd.as_fd())?;
            moves.locks.push((key, (key.0, key.1, dev, ino), fd));
        }
        for (id, handle) in self.handles_on(node) {
            if let Handle::File {
                fd: open_fd,
                lower: true,
                flock,
                ..
            } = handle
                && is_file(open_fd.as_fd(), stat)?
            {
                let fd = self.open_moved(path, READ_FLAGS)?;
                if let Some(operation) = *flock {
                    sys::flock(fd.as_fd(), operation | libc::LOCK_NB).map_err(errno)?;
                }
                moves.readers.push((id, fd));
            }
        }
        Ok(moves)
    }

    /// Opens the agent's copy of the file at `path` with `flags`. A copy
    /// that isn't a regular file can't be opened. One that opens all the
    /// same fails with `ELOOP`, as a symlink does with `O_NOFOLLOW`.
    fn open_copy(&self, path: &[u8], flags: i32) -> Result<OwnedFd, i32> {
        let fd = self.open_upper(path, flags)?;
        let stat = sys::fstat(fd.as_fd()).map_err(errno)?;
        match is(stat.st_mode, libc::S_IFREG) {
            true => Ok(fd),
            false => Err(libc::ELOOP),
        }
    }

    /// Opens the agent's copy at `path` for what the guest moves there.
    fn open_moved(&self, path: &[u8], flags: i32) -> Result<OwnedFd, i32> {
        MOVING.with(|moving| moving.borrow_mut().as_mut().map_or(Ok(()), |hook| hook()))?;
        self.open_upper(path, flags)
    }

    /// Removes `path` from the tree.
    fn unlink_upper(&self, path: &[u8], flags: i32) -> Result<(), i32> {
        let (dir, name) = self.upper_parent(path)?;
        sys::unlinkat(dir.as_fd(), &c(name), flags).map_err(errno)
    }

    /// Copies your file at `path`, which `stat` describes, to `copy`.
    fn copy_file(&self, path: &[u8], stat: &libc::stat, copy: BorrowedFd) -> Result<(), i32> {
        let from = self.open_lower(path, READ_FLAGS)?;
        if !is_file(from.as_fd(), stat)? {
            return Err(libc::ESTALE);
        }
        copy_contents(from.as_fd(), copy).map_err(errno)
    }

    /// The attributes of what `view` shows.
    fn attributes(&self, view: &View) -> Result<libc::stat, i32> {
        self.numbered(view.stat()?)
    }

    /// The attributes `stat` of a file, with the inode number the guest sees.
    fn numbered(&self, mut stat: libc::stat) -> Result<libc::stat, i32> {
        stat.st_ino = self.shown((stat.st_dev, stat.st_ino))?;
        Ok(stat)
    }

    /// The attributes of the file that `fd`, a handle on `node`, has open,
    /// once the node is gone.
    fn unnamed(&self, node: u64, fd: BorrowedFd) -> Result<libc::stat, i32> {
        let found = self.nodes.get(&node).ok_or(libc::ESTALE)?;
        let mut stat = sys::fstat(fd).map_err(errno)?;
        stat.st_mode = found.mode.ok_or(libc::ENOENT)?;
        stat.st_ino = match found.number {
            Some(number) => number,
            None => self.shown((stat.st_dev, stat.st_ino))?,
        };
        Ok(stat)
    }

    /// The number the guest sees for `file`, a filesystem and an inode.
    fn shown(&self, file: (u64, u64)) -> Result<u64, i32> {
        self.inodes.borrow_mut().shown(file.0, file.1)
    }

    /// Gives `copy`, a filesystem and an inode, the number of your file that
    /// `stat` describes, whose place it takes.
    fn trade(&self, copy: (u64, u64), stat: &libc::stat) {
        (self.inodes.borrow_mut()).trade(copy, (stat.st_dev, stat.st_ino));
    }

    /// Gives the guest a node for `path`, and answers with its entry.
    fn remember(&mut self, path: Vec<u8>) -> Answer {
        let stat = self.view(&path)?.stat()?;
        let shown = self.numbered(stat)?;
        let node = match self.paths.get(&path) {
            Some(&node) if !self.reads_another(node, &stat)? => {
                let found = self.nodes.get_mut(&node).ok_or(libc::EIO)?;
                found.lookups = found.lookups.saturating_add(1);
                node
            }
            _ => {
                let node = self.next_node;
                self.next_node += 1;
                let (at, value) = self.paths.entry(&path);
                if let Some(replaced) = value.replace(node)
                    && let Some(found) = self.nodes.get_mut(&replaced)
                {
                    found.path = NodePath::Replaced(path);
                }
                self.nodes.insert(
                    node,
                    Node {
                        path: NodePath::Place(at),
                        lookups: 1,
                        number: None,
                        mode: None,
                        removed: None,
                    },
                );
                node
            }
        };
        Ok(entry(node, &shown, self.owner))
    }

    fn lookup(&mut self, parent: u64, body: &[u8]) -> Answer {
        let name = entry_name(body)?;
        if parent == ROOT && self.only.as_ref().is_some_and(|only| only.name != name) {
            return Err(libc::ENOENT);
        }
        let dir = self.directory(parent)?;
        self.remember(join(&dir, name.as_bytes()))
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
            if let NodePath::Place(at) = &found.path {
                self.paths.remove_at(at);
            }
            self.nodes.remove(&node);
            self.locks.retain(|key, _| key.0 != node);
            self.held.retain(|(key, _)| key.0 != node);
        }
    }

    fn getattr(&self, node: u64) -> Answer {
        Ok(attr_out(&self.stat_of(node)?, self.owner))
    }

    /// The attributes of `node`. An `fstat` in the guest names no handle, so
    /// a node that has your file open is that file, and a file share's node
    /// is its file even once your host replaced it. A node that is gone is
    /// the directory that the agent removed, or its copy that any handle on
    /// it holds open.
    fn stat_of(&self, node: u64) -> Result<libc::stat, i32> {
        if let Some(fd) = self.reading(node) {
            return self.numbered(sys::fstat(fd.as_fd()).map_err(errno)?);
        }
        match self.path(node) {
            Ok(path) => {
                let stat = match (self.view(&path), &self.only) {
                    (Err(libc::ESTALE), Some(only)) => {
                        sys::fstat(only.file.as_fd()).map_err(errno)?
                    }
                    (view, _) => view?.stat()?,
                };
                self.numbered(stat)
            }
            Err(libc::ENOENT) => {
                if let Some(removed) = self.removed_dir(node) {
                    return Ok(removed.stat);
                }
                let open = self.handles_on(node).find_map(|(_, handle)| match handle {
                    Handle::File { fd, .. } => Some(fd),
                    Handle::Dir { .. } => None,
                });
                self.unnamed(node, open.ok_or(libc::ENOENT)?.as_fd())
            }
            Err(error) => Err(error),
        }
    }

    /// The directory that `node` was when the agent removed it.
    fn removed_dir(&self, node: u64) -> Option<&Removed> {
        self.nodes.get(&node)?.removed.as_deref()
    }

    fn add_handle(&mut self, handle: Handle) -> u64 {
        let id = self.next_handle;
        self.next_handle += 1;
        match &handle {
            Handle::File { node, .. } => {
                self.open_files.insert((*node, id));
            }
            Handle::Dir { entries } => self.open_dir_entries += counted(entries),
        }
        self.handles.insert(id, handle);
        id
    }

    fn release(&mut self, body: &[u8]) -> Answer {
        let handle = u64_at(body, 0).ok_or(libc::EINVAL)?;
        match self.handles.remove(&handle) {
            Some(Handle::File { node, .. }) => {
                self.open_files.remove(&(node, handle));
            }
            Some(Handle::Dir { entries }) => self.open_dir_entries -= counted(&entries),
            None => {}
        }
        Ok(Vec::new())
    }

    fn file(&self, body: &[u8]) -> Result<(&OwnedFd, u64), i32> {
        let handle = u64_at(body, 0).ok_or(libc::EINVAL)?;
        match self.handles.get(&handle) {
            Some(Handle::File { fd, node, .. }) => Ok((fd, *node)),
            Some(Handle::Dir { .. }) => Err(libc::EISDIR),
            None => Err(libc::EBADF),
        }
    }

    /// Opens the file at `path` as `node`, with the guest's `flags`. A write
    /// opens the agent's copy, which it makes first.
    fn open_path(&mut self, node: u64, path: &[u8], flags: i32) -> Result<u64, i32> {
        let view = self.view(path)?;
        let stat = view.stat()?;
        if self.reads_another(node, &stat)? {
            return Err(libc::ESTALE);
        }
        if !is(stat.st_mode, libc::S_IFREG) {
            return Err(libc::EINVAL);
        }
        let lower = !writes(flags) && view.entry.is_none();
        let fd = if writes(flags) {
            WRITING.with(|hook| hook.borrow_mut().as_mut().map(|hook| hook()));
            self.copy_up(path)?;
            // You may have replaced your file since the look above, and then
            // the copy can be a placeholder.
            if !matches!(self.entries.get(path), Some(Entry::File { .. })) {
                return Err(libc::EINVAL);
            }
            let fd = self.open_copy(path, open_flags(flags))?;
            if flags & libc::O_TRUNC != 0 {
                sys::ftruncate(fd.as_fd(), 0).map_err(errno)?;
            }
            fd
        } else if lower {
            let fd = self.open_lower(path, open_flags(flags))?;
            if self.reads_another(node, &sys::fstat(fd.as_fd()).map_err(errno)?)? {
                return Err(libc::ESTALE);
            }
            fd
        } else {
            self.open_copy(path, open_flags(flags))?
        };
        Ok(self.add_handle(Handle::File {
            fd,
            node,
            lower,
            kept: None,
            flock: None,
        }))
    }

    fn open(&mut self, node: u64, body: &[u8]) -> Answer {
        let flags = u32_at(body, 0).ok_or(libc::EINVAL)? as i32;
        let path = self.path(node)?;
        Ok(open_out(self.open_path(node, &path, flags)?))
    }

    /// What the guest lists in the directory at `path`, which `view` shows:
    /// the agent's entries, and yours where it has none. Each one's inode
    /// number is what `GETATTR` gives, but for an entry other than a directory
    /// that another file is mounted on.
    fn listing(&self, path: &[u8], view: &View) -> Result<Vec<Dirent>, i32> {
        let mut listed = BTreeMap::new();
        // The filesystem of a directory, and whether that is an overlayfs,
        // where a file can be on the filesystem of its layer.
        let on = |dir: BorrowedFd| -> Result<(u64, bool), i32> {
            Ok((file_id(dir)?.0, is_on(dir, OVERLAYFS_SUPER_MAGIC)))
        };
        // The number of `name`, which a directory there lists as `host`. The
        // guest can see another directory of yours at `name`, such as the copy
        // of your `.git` or the root of a mount.
        let ino = |(device, layered): (u64, bool), name: &[u8], kind: u8, host: u64| {
            let path = join(path, name);
            let yours = !self.kept() && matches!(kind, libc::DT_DIR | libc::DT_UNKNOWN);
            let elsewhere = layered || yours;
            let file = match elsewhere.then(|| self.view(&path)?.stat()) {
                Some(Ok(stat)) => (stat.st_dev, stat.st_ino),
                _ => (device, host),
            };
            self.shown(file)
        };
        let mut uppers = Vec::new();
        if let Some(upper) = &view.upper {
            uppers.push((upper.as_fd(), self.is_listed(path)));
        }
        // At the root of a share that keeps only the names it lists, those
        // are in a tree of their own.
        if path.is_empty()
            && let Some((_, store)) = &self.listed
        {
            uppers.push((store.tree.as_fd(), true));
        }
        for (upper, kept) in uppers {
            let on = on(upper)?;
            for (name, in_tree, host) in names(upper)? {
                if self.is_listed(&join(path, &name)) != kept {
                    continue;
                }
                let kind = match self.entries.get(&join(path, &name)) {
                    Some(Entry::Deleted) => continue,
                    Some(entry) => entry.mode() >> 12,
                    None => libc::S_IFDIR >> 12,
                };
                let ino = ino(on, &name, in_tree, host)?;
                listed.insert(name.clone(), Dirent { ino, kind, name });
            }
        }
        if let Some(lower) = &view.lower {
            let on = on(lower.as_fd())?;
            for (name, kind, host) in names(lower.as_fd())? {
                if listed.contains_key(&name) || self.entries.contains(&join(path, &name)) {
                    continue;
                }
                let ino = ino(on, &name, kind, host)?;
                let kind = u32::from(kind);
                listed.insert(name.clone(), Dirent { ino, kind, name });
            }
        }
        Ok(listed.into_values().collect())
    }

    /// Opens a directory, and lists it. One that the agent removed lists
    /// nothing, not even itself.
    fn opendir(&mut self, node: u64) -> Answer {
        let shown = match self.path(node) {
            Err(libc::ENOENT) if self.removed_dir(node).is_some() => None,
            path => {
                let path = path?;
                let view = self.view(&path)?;
                if !view.is_dir()? {
                    return Err(libc::ENOTDIR);
                }
                Some((path, view))
            }
        };
        if self.open_dir_entries >= MAX_OPEN_DIR_ENTRIES {
            return Err(libc::EMFILE);
        }
        let Some((path, view)) = shown else {
            let entries = Vec::new();
            return Ok(open_out(self.add_handle(Handle::Dir { entries })));
        };
        let dot = |name: &[u8], view: &View| -> Result<Dirent, i32> {
            Ok(Dirent {
                ino: self.attributes(view)?.st_ino,
                kind: libc::S_IFDIR >> 12,
                name: name.to_vec(),
            })
        };
        // Above the share's root is the root itself.
        let above = self.view(split(&path).0)?;
        let mut entries = vec![dot(b".", &view)?, dot(b"..", &above)?];
        entries.extend(self.listing(&path, &view)?);
        Ok(open_out(self.add_handle(Handle::Dir { entries })))
    }

    /// Lists a directory as `struct fuse_dirent`s, from the offset the last
    /// listing ended at, as many as fit in the size the guest asks for.
    fn readdir(&self, body: &[u8]) -> Answer {
        let handle = u64_at(body, 0).ok_or(libc::EINVAL)?;
        let Some(Handle::Dir { entries }) = self.handles.get(&handle) else {
            return Err(libc::EBADF);
        };
        let offset = u64_at(body, 8).ok_or(libc::EINVAL)?;
        let size = (u32_at(body, 16).ok_or(libc::EINVAL)? as usize).min(MAX_READ);
        let mut out = Vec::new();
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (at, dirent) in entries.iter().enumerate().skip(start) {
            if out.len() + (24 + dirent.name.len()).next_multiple_of(8) > size {
                break;
            }
            out.extend(dirent.ino.to_le_bytes());
            out.extend((at as u64 + 1).to_le_bytes());
            out.extend((dirent.name.len() as u32).to_le_bytes());
            out.extend(dirent.kind.to_le_bytes());
            out.extend(&dirent.name);
            out.resize(out.len().next_multiple_of(8), 0);
        }
        Ok(out)
    }

    fn readlink(&self, node: u64) -> Answer {
        let view = self.view(&self.path(node)?)?;
        match (&view.entry, &view.lower) {
            (Some(Entry::Symlink { target }), _) => Ok(target.clone()),
            (None, Some(lower)) if is(view.stat()?.st_mode, libc::S_IFLNK) => {
                sys::readlink(lower.as_fd(), c"").map_err(errno)
            }
            _ => Err(libc::EINVAL),
        }
    }

    /// The path for a new entry `name` in the directory `parent`, which the
    /// guest has nothing at, with the tree's directories above it made, and
    /// your file there recorded.
    fn fresh(&mut self, parent: u64, name: &CStr) -> Result<Vec<u8>, i32> {
        let path = join(&self.directory(parent)?, name.to_bytes());
        match self.view(&path) {
            Ok(_) => return Err(libc::EEXIST),
            Err(libc::ENOENT | libc::ENOTDIR) => {}
            Err(error) => return Err(error),
        }
        self.make_parents(&path)?;
        self.base(&path, None)?;
        Ok(path)
    }

    /// `struct fuse_create_in`, then the name. Answers with the entry and
    /// the open file.
    fn create(&mut self, parent: u64, body: &[u8]) -> Answer {
        let flags = u32_at(body, 0).ok_or(libc::EINVAL)? as i32;
        let mode = u32_at(body, 4).ok_or(libc::EINVAL)?;
        let umask = u32_at(body, 8).ok_or(libc::EINVAL)?;
        let name = entry_name(body.get(16..).ok_or(libc::EINVAL)?)?;
        let path = join(&self.directory(parent)?, name.as_bytes());
        let exists = match self.view(&path) {
            Ok(_) => true,
            Err(libc::ENOENT) => false,
            Err(error) => return Err(error),
        };
        if exists && flags & libc::O_EXCL != 0 {
            return Err(libc::EEXIST);
        }
        if !exists {
            self.fresh(parent, &name)?;
            let fd = self.create_upper(&path, open_flags(flags))?;
            let mode = mode & !umask & PERMISSIONS;
            self.keep(&path, Entry::File { mode })?;
            let mut out = self.remember(path)?;
            let node = u64_at(&out, 0).ok_or(libc::EIO)?;
            let handle = Handle::File {
                fd,
                node,
                lower: false,
                kept: None,
                flock: None,
            };
            out.extend(open_out(self.add_handle(handle)));
            return Ok(out);
        }
        let mut out = self.remember(path.clone())?;
        let node = u64_at(&out, 0).ok_or(libc::EIO)?;
        match self.open_path(node, &path, flags) {
            Ok(handle) => {
                out.extend(open_out(handle));
                Ok(out)
            }
            Err(error) => {
                self.forget(node, 1);
                Err(error)
            }
        }
    }

    /// `struct fuse_mkdir_in`, then the name.
    fn mkdir(&mut self, parent: u64, body: &[u8]) -> Answer {
        let mode = u32_at(body, 0).ok_or(libc::EINVAL)?;
        let umask = u32_at(body, 4).ok_or(libc::EINVAL)?;
        let name = entry_name(body.get(8..).ok_or(libc::EINVAL)?)?;
        let path = self.fresh(parent, &name)?;
        self.mkdir_upper(&path)?;
        // What you have at this path stays out of the agent's directory.
        let opaque = self.open_lower(&path, PATH_FLAGS).is_ok();
        let mode = mode & !umask & PERMISSIONS;
        self.keep(&path, Entry::Dir { mode, opaque })?;
        self.remember(path)
    }

    /// Makes `entry`, a symlink or a special file, at `name` in `parent`,
    /// with an empty file in the tree to hold its attributes.
    fn make(&mut self, parent: u64, name: &CStr, entry: Entry) -> Answer {
        let path = self.fresh(parent, name)?;
        if !matches!(entry, Entry::File { .. }) {
            // A record of a removed file must never name this empty one.
            self.ready_name()?;
        }
        self.create_upper(&path, libc::O_WRONLY)?;
        self.keep(&path, entry)?;
        self.remember(path)
    }

    /// The name, then the symlink's target, which only the guest resolves.
    fn symlink(&mut self, parent: u64, body: &[u8]) -> Answer {
        let name = entry_name(body)?;
        let rest = body.get(name.as_bytes().len() + 1..).ok_or(libc::EINVAL)?;
        let target = CStr::from_bytes_until_nul(rest).map_err(|_| libc::EINVAL)?;
        if target.is_empty() {
            return Err(libc::ENOENT);
        }
        let target = target.to_bytes().to_vec();
        self.make(parent, &name, Entry::Symlink { target })
    }

    /// `struct fuse_mknod_in`, then the name.
    fn mknod(&mut self, parent: u64, body: &[u8]) -> Answer {
        let mode = u32_at(body, 0).ok_or(libc::EINVAL)?;
        let rdev = u32_at(body, 4).ok_or(libc::EINVAL)?;
        let umask = u32_at(body, 8).ok_or(libc::EINVAL)?;
        let name = entry_name(body.get(16..).ok_or(libc::EINVAL)?)?;
        let permissions = mode & !umask & PERMISSIONS;
        let entry = match mode & libc::S_IFMT {
            libc::S_IFREG => Entry::File { mode: permissions },
            kind @ (libc::S_IFIFO | libc::S_IFSOCK | libc::S_IFCHR | libc::S_IFBLK) => {
                let rdev = match kind {
                    libc::S_IFCHR | libc::S_IFBLK => rdev,
                    _ => 0,
                };
                Entry::Special {
                    mode: kind | permissions,
                    rdev,
                }
            }
            _ => return Err(libc::EINVAL),
        };
        self.make(parent, &name, entry)
    }

    /// The records that put what the share has at `path` and beneath it at
    /// `to`, where `entry` takes the place of the one at `path`.
    fn moved_lines<'a>(
        &'a self,
        path: &'a [u8],
        to: &'a [u8],
        entry: &Entry,
    ) -> impl Iterator<Item = Vec<u8>> + Clone + use<'a> {
        let there = move |key: &[u8]| [to, &key[path.len()..]].concat();
        let entries = (self.moving(path)).map(move |(key, entry)| line(&there(&key), entry));
        let xattrs = self.xattrs.tree(path).flat_map(move |(key, held)| {
            let key = there(&key);
            (held.iter()).map(move |(name, value)| xattr_line(&key, name, Some(value)))
        });
        std::iter::once(line(to, entry))
            .chain(entries)
            .chain(xattrs)
    }

    /// Each entry beneath `path` that a move of `path` moves.
    fn moving(&self, path: &[u8]) -> impl Iterator<Item = (Vec<u8>, &Entry)> + Clone {
        (self.entries.beneath(path)).filter(|(_, entry)| **entry != Entry::Deleted)
    }

    /// Takes away what the records hold at `path` and beneath it, as a
    /// `DELETE` record does, and returns it.
    fn clear(&mut self, path: &[u8]) -> Moved {
        Moved {
            entries: self.entries.take(path),
            xattrs: self.xattrs.take(path),
        }
    }

    /// Puts what a move moved at `to`, which has nothing.
    fn put(&mut self, moved: Moved, to: &[u8]) {
        (self.entries).put(to, moved.entries, |_, _, entry| {
            (entry != Entry::Deleted).then_some(entry)
        });
        (self.xattrs).put(to, moved.xattrs, |_, _, held| Some(held));
    }

    /// The inode of the copy of `path` in the tree.
    fn inode_upper(&self, path: &[u8]) -> Result<u64, i32> {
        Ok(file_id(self.open_upper(path, PATH_FLAGS)?.as_fd())?.1)
    }

    /// Whether one store holds both `one` and `other`.
    fn together(&self, one: &[u8], other: &[u8]) -> bool {
        self.is_listed(one) == self.is_listed(other)
    }

    /// Takes the nodes at `path` and beneath it away from their paths, and
    /// with `to`, gives each the same place beneath `to`.
    fn move_nodes(&mut self, path: &[u8], to: Option<&[u8]>) {
        let taken = self.paths.take(path);
        self.place_nodes(taken, to);
    }

    /// Gives each node in `taken` its place beneath `to`, where there is no
    /// node, or without `to`, no path.
    fn place_nodes(&mut self, taken: Paths<u64>, to: Option<&[u8]>) {
        let mut place = |node: u64, at| {
            if let Some(found) = self.nodes.get_mut(&node) {
                found.path = at;
            }
        };
        match to {
            Some(to) => self.paths.put(to, taken, |at, _, node| {
                place(node, NodePath::Place(at.clone()));
                Some(node)
            }),
            None => taken
                .into_values()
                .for_each(|node| place(node, NodePath::Gone)),
        }
    }

    /// Takes the nodes at `path` and beneath it away from their paths, once
    /// the agent removed or replaced what was there, which `gone` shows. Its
    /// node keeps the mode of a file, and all that a directory was.
    fn remove_nodes(&mut self, path: &[u8], gone: Option<View>) {
        let node = self.paths.get(path).copied();
        if let Some(entry) = gone.as_ref().and_then(|gone| gone.entry.as_ref()) {
            self.keep_mode(path, entry);
        }
        self.move_nodes(path, None);
        let (Some(node), Some(held)) = (node, gone) else {
            return;
        };
        let Ok(host) = held.stat() else { return };
        if !is(host.st_mode, libc::S_IFDIR) {
            return;
        }
        let Ok(mut stat) = self.numbered(host) else {
            return;
        };
        stat.st_nlink = 0;
        if held.entry.is_none() {
            // Yours is still on the host, and if you rename it, the guest
            // sees another directory at the new name.
            (self.inodes.get_mut()).renew((host.st_dev, host.st_ino));
        }
        if let Some(found) = self.nodes.get_mut(&node) {
            found.removed = Some(Box::new(Removed { stat, _held: held }));
        }
    }

    /// `UNLINK` or `RMDIR`: the name.
    fn remove(&mut self, parent: u64, body: &[u8], dir: bool) -> Answer {
        let name = entry_name(body)?;
        let path = join(&self.directory(parent)?, name.as_bytes());
        let view = self.view(&path)?;
        match (dir, view.is_dir()?) {
            (true, false) => return Err(libc::ENOTDIR),
            (false, true) => return Err(libc::EISDIR),
            (true, true) if !self.listing(&path, &view)?.is_empty() => {
                return Err(libc::ENOTEMPTY);
            }
            _ => {}
        }
        self.base(&path, None)?;
        let on_disk = view.entry.is_some() && !self.made.contains(&path);
        if on_disk {
            // Nothing may be synced between the removal and its record, so
            // what the records need synced first is synced now.
            self.sync_names()?;
        }
        // Recorded first, so that each record names a copy that is there.
        let recorded = self.store(&path).recorded.get();
        self.record(&path, line(&path, &Entry::Deleted))?;
        step();
        let flags = if dir { libc::AT_REMOVEDIR } else { 0 };
        if view.upper.is_some()
            && let Err(error) = self.unlink_upper(&path, flags)
        {
            self.take_back(&path, recorded);
            return Err(error);
        }
        if on_disk {
            let moved = (self.moved.as_ref())
                .is_some_and(|(to, len)| *to == path && self.store.synced.get() <= *len);
            let replaceable = !dir && !moved && !self.kept();
            self.removed.insert(&path, replaceable);
        }
        step();
        self.clear(&path);
        self.entries.insert(&path, Entry::Deleted);
        self.remove_nodes(&path, Some(view));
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
        // A share of kept state takes the flags overlayfs needs of its
        // upper layer too.
        let allowed = match self.kept() {
            true => libc::RENAME_NOREPLACE | libc::RENAME_EXCHANGE | libc::RENAME_WHITEOUT,
            false => libc::RENAME_NOREPLACE,
        };
        if flags & !allowed != 0 {
            return Err(libc::EINVAL);
        }
        let (old, new) = two_names(names.ok_or(libc::EINVAL)?)?;
        let from = join(&self.directory(parent)?, old.as_bytes());
        let into = join(&self.directory(to)?, new.as_bytes());
        if flags & libc::RENAME_EXCHANGE != 0 {
            return match flags {
                libc::RENAME_EXCHANGE => self.exchange(&from, &into),
                _ => Err(libc::EINVAL),
            };
        }
        let whiteout = flags & libc::RENAME_WHITEOUT != 0;
        let source = self.view(&from)?;
        let source_dir = source.is_dir()?;
        let target = match self.view(&into) {
            Ok(view) => Some(view),
            Err(libc::ENOENT) => None,
            Err(error) => return Err(error),
        };
        if from == into {
            return Ok(Vec::new());
        }
        if beneath(&into, &from) {
            return Err(libc::EINVAL);
        }
        if let Some(target) = &target {
            if flags & libc::RENAME_NOREPLACE != 0 {
                return Err(libc::EEXIST);
            }
            match (source_dir, target.is_dir()?) {
                (true, false) => return Err(libc::ENOTDIR),
                (false, true) => return Err(libc::EISDIR),
                (true, true) if !self.listing(&into, target)?.is_empty() => {
                    return Err(libc::ENOTEMPTY);
                }
                _ => {}
            }
        }
        if source_dir && source.lower.is_some() {
            return Err(libc::EXDEV);
        }
        self.copy_up(&from)?;
        self.make_parents(&into)?;
        self.base(&into, None)?;
        let (from_dir, from_name) = self.upper_parent(&from)?;
        let (into_dir, into_name) = self.upper_parent(&into)?;
        let mut entry = self.entries.get(&from).cloned().ok_or(libc::EIO)?;
        if let Entry::Dir { opaque, .. } = &mut entry {
            *opaque = self.open_lower(&into, PATH_FLAGS).is_ok();
        }
        let unbased = (self.moving(&from))
            .map(|(path, _)| [&into[..], &path[from.len()..]].concat())
            .filter(|path| self.lacks_base(path));
        // Read in order, the records drop what was there first.
        let dropped = (target.is_some() || self.entries.beneath(&into).next().is_some())
            .then(|| line(&into, &Entry::Deleted));
        // What the old name is after the move.
        let mut left = vec![line(&from, &Entry::Deleted)];
        if whiteout {
            left.push(line(&from, &WHITEOUT));
        }
        let together = self.together(&from, &into);
        let lines = (dropped.into_iter())
            .chain(self.moved_lines(&from, &into, &entry))
            .chain(left.iter().filter(|_| together).cloned());
        let recorded = self.record_move(&into, self.inode_upper(&from)?, unbased, lines)?;
        // A directory there is empty, as the guest sees it, so it is empty in
        // the tree, and the rename replaces it, or fails and leaves it.
        let renamed = self.sync_move(&from, &into).and_then(|()| {
            let (from, into) = (c(from_name), c(into_name));
            sys::renameat2(from_dir.as_fd(), &from, into_dir.as_fd(), &into, 0).map_err(errno)
        });
        if let Err(error) = renamed {
            self.take_back(&into, recorded);
            return Err(error);
        }
        step();
        let moved = self.clear(&from);
        self.clear(&into);
        self.put(moved, &into);
        self.entries.insert(&into, entry);
        let old = if whiteout { WHITEOUT } else { Entry::Deleted };
        self.entries.insert(&from, old);
        if !self.kept() {
            for (path, _) in self.entries.beneath(&into) {
                self.based.insert(&path, ());
            }
        }
        self.sync_moved(&[&into])?;
        self.record_moved(&into)?;
        if !together {
            // The other store holds it no more.
            self.record(&from, left.join(&b'\n'))?;
            self.removed.insert(&from, false);
            step();
        }
        if whiteout {
            // If the server stops first, the next one makes it.
            self.create_upper(&from, libc::O_WRONLY)?;
            step();
        }
        self.remove_nodes(&into, target);
        self.move_nodes(&from, Some(&into));
        Ok(Vec::new())
    }

    /// `RENAME_EXCHANGE`, in a share of kept state, where everything the
    /// guest sees is in the tree, with an entry: `from` and `into` trade
    /// places, with everything beneath them.
    fn exchange(&mut self, from: &[u8], into: &[u8]) -> Answer {
        self.view(from)?;
        self.view(into)?;
        if from == into {
            return Ok(Vec::new());
        }
        if beneath(into, from) || beneath(from, into) {
            return Err(libc::EINVAL);
        }
        let entry = |path| self.entries.get(path).cloned().ok_or(libc::EIO);
        let sides = [(from, into, entry(from)?), (into, from, entry(into)?)];
        let (from_dir, from_name) = self.upper_parent(from)?;
        let (into_dir, into_name) = self.upper_parent(into)?;
        // Each place takes what the other held, and its records drop what
        // was there first.
        let in_group = if self.together(from, into) { 2 } else { 1 };
        let mut recorded = Vec::new();
        for group in sides.chunks(in_group) {
            let (at, to, _) = group[0];
            let lines = group.iter().flat_map(|(at, to, entry)| {
                std::iter::once(line(to, &Entry::Deleted)).chain(self.moved_lines(at, to, entry))
            });
            match (self.inode_upper(at))
                .and_then(|ino| self.record_move(to, ino, std::iter::empty(), lines))
            {
                Ok(len) => recorded.push((to, len)),
                Err(error) => {
                    for (to, len) in recorded {
                        self.take_back(to, len);
                    }
                    return Err(error);
                }
            }
        }
        let synced = (self.sync_move(from, into)).and_then(|()| self.sync_move(into, from));
        let exchanged = synced.and_then(|()| {
            let (from, into) = (c(from_name), c(into_name));
            let flags = libc::RENAME_EXCHANGE;
            sys::renameat2(from_dir.as_fd(), &from, into_dir.as_fd(), &into, flags).map_err(errno)
        });
        if let Err(error) = exchanged {
            for (to, len) in recorded {
                self.take_back(to, len);
            }
            return Err(error);
        }
        step();
        let moved = [from, into].map(|path| self.clear(path));
        for (moved, to) in moved.into_iter().zip([into, from]) {
            self.put(moved, to);
        }
        self.sync_moved(&[into, from])?;
        for (to, _) in recorded {
            self.record_moved(to)?;
        }
        let replaced = self.paths.take(into);
        self.move_nodes(from, Some(into));
        self.place_nodes(replaced, Some(from));
        Ok(Vec::new())
    }

    /// The node `node`'s path, which must show something, in a share of
    /// kept state, whose extended attributes the guest reaches.
    fn xattr_path(&self, node: u64) -> Result<Vec<u8>, i32> {
        if !self.kept() {
            return Err(libc::ENOSYS);
        }
        let path = self.path(node)?;
        self.view(&path)?;
        Ok(path)
    }

    /// `struct fuse_setxattr_in`, then the name and the value.
    fn setxattr(&mut self, node: u64, body: &[u8]) -> Answer {
        let path = self.xattr_path(node)?;
        let size = u32_at(body, 0).ok_or(libc::EINVAL)? as usize;
        let flags = u32_at(body, 4).ok_or(libc::EINVAL)?;
        let name = xattr_name(body.get(8..).ok_or(libc::EINVAL)?)?.to_vec();
        let value = body.get(8 + name.len() + 1..).unwrap_or_default();
        let value = value.get(..size).ok_or(libc::EINVAL)?;
        if size > XATTR_SIZE_MAX {
            return Err(libc::E2BIG);
        }
        if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0 {
            return Err(libc::EINVAL);
        }
        let names = self.xattrs.get(&path).into_iter().flat_map(BTreeMap::keys);
        let listed: usize = names
            .filter(|held| **held != name)
            .map(|held| held.len() + 1)
            .sum();
        if listed + name.len() + 1 > XATTR_LIST_MAX {
            return Err(libc::ENOSPC);
        }
        let held = self
            .xattrs
            .get(&path)
            .is_some_and(|held| held.contains_key(&name));
        if flags & XATTR_CREATE != 0 && held {
            return Err(libc::EEXIST);
        }
        if flags & XATTR_REPLACE != 0 && !held {
            return Err(libc::ENODATA);
        }
        self.record(&path, xattr_line(&path, &name, Some(value)))?;
        (self.xattrs.entry(&path).1)
            .get_or_insert_default()
            .insert(name, value.to_vec());
        Ok(Vec::new())
    }

    /// `struct fuse_getxattr_in`, then the name.
    fn getxattr(&self, node: u64, body: &[u8]) -> Answer {
        let path = self.xattr_path(node)?;
        let size = u32_at(body, 0).ok_or(libc::EINVAL)?;
        let name = xattr_name(body.get(8..).ok_or(libc::EINVAL)?)?;
        let value = self.xattrs.get(&path).and_then(|held| held.get(name));
        sized(value.ok_or(libc::ENODATA)?.clone(), size)
    }

    /// `struct fuse_getxattr_in`: each name, ended with a NUL.
    fn listxattr(&self, node: u64, body: &[u8]) -> Answer {
        let path = self.xattr_path(node)?;
        let size = u32_at(body, 0).ok_or(libc::EINVAL)?;
        let names = self.xattrs.get(&path).into_iter().flat_map(BTreeMap::keys);
        sized(
            names.flat_map(|name| [&name[..], b"\0"].concat()).collect(),
            size,
        )
    }

    /// The name.
    fn removexattr(&mut self, node: u64, body: &[u8]) -> Answer {
        let path = self.xattr_path(node)?;
        let name = xattr_name(body)?;
        let held = self.xattrs.get_mut(&path).ok_or(libc::ENODATA)?;
        if !held.contains_key(name) {
            return Err(libc::ENODATA);
        }
        self.record(&path, xattr_line(&path, name, None))?;
        if let Some(held) = self.xattrs.get_mut(&path) {
            held.remove(name);
            if held.is_empty() {
                self.xattrs.remove(&path);
            }
        }
        Ok(Vec::new())
    }

    /// `struct fuse_write_in`, then the data. Your file is open for reading
    /// alone, so a write to it fails.
    fn write(&self, body: &[u8]) -> Answer {
        let (fd, _) = self.file(body)?;
        let offset = u64_at(body, 8).ok_or(libc::EINVAL)?;
        let size = u32_at(body, 16).ok_or(libc::EINVAL)? as usize;
        let data = body.get(40..40 + size).ok_or(libc::EINVAL)?;
        let len = sys::pwrite(fd.as_fd(), data, offset).map_err(errno)?;
        let mut out = (len as u32).to_le_bytes().to_vec();
        out.extend([0; 4]);
        Ok(out)
    }

    fn read(&self, body: &[u8]) -> Answer {
        let (fd, _) = self.file(body)?;
        let offset = u64_at(body, 8).ok_or(libc::EINVAL)?;
        let size = u32_at(body, 16).ok_or(libc::EINVAL)? as usize;
        let mut data = vec![0; size.min(MAX_READ)];
        let len = sys::pread(fd.as_fd(), &mut data, offset).map_err(errno)?;
        data.truncate(len);
        Ok(data)
    }

    /// `struct fuse_setattr_in`. Each change is to the agent's copy. Owners
    /// don't change, because the agent's aren't the host's, and a mode is a
    /// record.
    fn setattr(&mut self, node: u64, body: &[u8]) -> Answer {
        let field = |at| u64_at(body, at).ok_or(libc::EINVAL);
        let word = |at| u32_at(body, at).ok_or(libc::EINVAL);
        let valid = word(0)?;
        let times = FATTR_ATIME | FATTR_MTIME | FATTR_ATIME_NOW | FATTR_MTIME_NOW;
        if valid & (FATTR_UID | FATTR_GID) != 0 {
            if !self.keeps_owner(node, valid, body)? {
                return Err(libc::EPERM);
            }
            if valid & (FATTR_SIZE | FATTR_MODE | times) == 0 {
                return self.getattr(node);
            }
        }
        let path = match self.path(node) {
            Err(libc::ENOENT) => {
                let found = self.nodes.get_mut(&node);
                let Some(removed) = found.and_then(|found| found.removed.as_mut()) else {
                    return self.setattr_open(node, body);
                };
                removed.set(body)?;
                return Ok(attr_out(&removed.stat, self.owner));
            }
            path => path?,
        };
        self.copy_up(&path)?;
        let entry = self.view(&path)?.entry.ok_or(libc::EIO)?;
        let dir = matches!(entry, Entry::Dir { .. });
        if valid & FATTR_SIZE != 0 {
            if dir {
                return Err(libc::EISDIR);
            }
            if !matches!(entry, Entry::File { .. }) {
                return Err(libc::EINVAL);
            }
            let fd =
                self.open_upper(&path, libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK)?;
            sys::ftruncate(fd.as_fd(), field(16)?).map_err(errno)?;
        }
        if valid & FATTR_MODE != 0 {
            let new = word(68)? & PERMISSIONS;
            let changed = match entry {
                Entry::File { .. } => Some(Entry::File { mode: new }),
                Entry::Dir { opaque, .. } => Some(Entry::Dir { mode: new, opaque }),
                Entry::Special { mode, rdev } => Some(Entry::Special {
                    mode: mode & libc::S_IFMT | new,
                    rdev,
                }),
                _ => None,
            };
            if let Some(changed) = changed {
                self.set(&path, changed)?;
            }
        }
        if valid & times != 0 {
            let access = time(valid, FATTR_ATIME, FATTR_ATIME_NOW, field(32)?, word(56)?);
            let modify = time(valid, FATTR_MTIME, FATTR_MTIME_NOW, field(40)?, word(60)?);
            self.store(&path).times.set(&path, &[access, modify])?;
        }
        Ok(attr_out(&self.attributes(&self.view(&path)?)?, self.owner))
    }

    /// Whether `SETATTR`'s owner, in `body`, is the one the guest sees
    /// `node` have. A share of kept state lets the guest give a file the
    /// owner it has, which changes nothing, as overlayfs does with each file
    /// it copies up.
    fn keeps_owner(&self, node: u64, valid: u32, body: &[u8]) -> Result<bool, i32> {
        if !self.kept() {
            return Ok(false);
        }
        let (uid, gid) = self.owner.guest(&self.stat_of(node)?);
        let word = |at| u32_at(body, at).ok_or(libc::EINVAL);
        Ok((valid & FATTR_UID == 0 || word(76)? == uid)
            && (valid & FATTR_GID == 0 || word(80)? == gid))
    }

    /// `SETATTR` for a node that is gone, through the agent's copy that a
    /// handle holds open. An `fchmod` or a `futimens` in the guest names no
    /// handle, and any on the node does, because all of them have the same
    /// file. Only a handle that is named is sure to be open for writing, as
    /// a new size needs. The mode has no record left to change, so the
    /// node keeps it.
    fn setattr_open(&mut self, node: u64, body: &[u8]) -> Answer {
        let field = |at| u64_at(body, at).ok_or(libc::EINVAL);
        let word = |at| u32_at(body, at).ok_or(libc::EINVAL);
        let valid = word(0)?;
        let times = FATTR_ATIME | FATTR_MTIME | FATTR_ATIME_NOW | FATTR_MTIME_NOW;
        let handle = match valid & (FATTR_FH | FATTR_SIZE) {
            0 => self.handles_on(node).next().ok_or(libc::ENOENT)?.0,
            FATTR_SIZE => return Err(libc::ENOENT),
            _ => u64_at(body, 8).ok_or(libc::EINVAL)?,
        };
        let Some(Handle::File {
            fd,
            node: open,
            lower: false,
            ..
        }) = self.handles.get(&handle)
        else {
            return Err(libc::ENOENT);
        };
        if *open != node {
            return Err(libc::EBADF);
        }
        // Another server gave the file a new name, whose record has its mode.
        if valid & (FATTR_MODE | times) != 0 && sys::fstat(fd.as_fd()).map_err(errno)?.st_nlink != 0
        {
            return Err(libc::ENOENT);
        }
        if valid & FATTR_SIZE != 0 {
            sys::ftruncate(fd.as_fd(), field(16)?).map_err(errno)?;
        }
        if valid & times != 0 {
            let access = time(valid, FATTR_ATIME, FATTR_ATIME_NOW, field(32)?, word(56)?);
            let modify = time(valid, FATTR_MTIME, FATTR_MTIME_NOW, field(40)?, word(60)?);
            // Its name is gone, so the times process takes the file itself.
            self.store
                .times
                .set_unnamed(fd.as_fd(), &[access, modify])?;
        }
        if valid & FATTR_MODE != 0
            && let Some(found) = self.nodes.get_mut(&node)
        {
            found.mode = Some(libc::S_IFREG | word(68)? & PERMISSIONS);
        }
        Ok(attr_out(&self.unnamed(node, fd.as_fd())?, self.owner))
    }

    /// `struct fuse_fallocate_in`.
    fn fallocate(&self, body: &[u8]) -> Answer {
        let (fd, _) = self.file(body)?;
        let offset = u64_at(body, 8).ok_or(libc::EINVAL)?;
        let len = u64_at(body, 16).ok_or(libc::EINVAL)?;
        let mode = u32_at(body, 24).ok_or(libc::EINVAL)? as i32;
        sys::fallocate(fd.as_fd(), mode, offset, len).map_err(errno)?;
        Ok(Vec::new())
    }

    /// `struct fuse_fsync_in`, for the file a handle has open, or for the
    /// directory `node`, which syncs its directory in the tree. A copy in
    /// the tree counts only if its name is there and a record names it, so
    /// the records are synced too, with what they rely on. Only the store
    /// that outlives the run needs it, because a share that keeps only the
    /// names it lists removes the run's store when the run ends.
    fn fsync(&mut self, node: u64, body: &[u8]) -> Answer {
        let data_only = u32_at(body, 8).ok_or(libc::EINVAL)? & 1 != 0;
        if self.kept() {
            // What another server removed until now counts too. The records
            // are let go before the sync, which can take long.
            self.hold()?;
            self.let_go();
        }
        // None once the agent removed it, or you replaced it.
        let path = self.path(node).ok();
        self.sync_removals()?;
        match (self.file(body), &path) {
            (Ok((fd, _)), path) => {
                sync(fd.as_fd(), data_only)?;
                if let Some(path) = path
                    && !self.reads_yours(body)
                {
                    self.unsynced.remove(path);
                }
            }
            (Err(libc::EISDIR), Some(path)) => self.sync_upper(path)?,
            (Err(libc::EISDIR), None) => {}
            (Err(error), _) => return Err(error),
        }
        self.sync_records()?;
        Ok(Vec::new())
    }

    /// Syncs what the records rely on in the tree, and then the records.
    pub(super) fn sync_records(&mut self) -> Result<(), i32> {
        self.sync_names()?;
        // A sync that fails can still put some of them on disk.
        self.made = Paths::default();
        self.shared().sync_records()?;
        self.removed = Paths::default();
        Ok(())
    }

    /// Syncs the records if a removal isn't on disk yet, before a sync of
    /// anything else can put the copy's removal there without them.
    fn sync_removals(&mut self) -> Result<(), i32> {
        match self.removed.is_empty() {
            true => Ok(()),
            false => self.sync_records(),
        }
    }

    /// Syncs what the records rely on in the tree.
    fn sync_names(&mut self) -> Result<(), i32> {
        loop {
            let Some((path, ())) = self.unsynced.tree(b"").next() else {
                return Ok(());
            };
            self.sync_upper(&path)?;
        }
    }

    /// Syncs the directory or the copy at `path` in the tree, if the tree
    /// has one, and all of it, so that every name in a directory is synced.
    fn sync_upper(&mut self, path: &[u8]) -> Result<(), i32> {
        // If it has none, the agent made nothing there, or removed it, or
        // your host put something else in its place. In a share of kept
        // state, another run may have done either.
        sync_beneath(self.shared().tree.as_fd(), path)?;
        self.unsynced.remove(path);
        Ok(())
    }

    /// Whether the handle in `body` has your file open, and not the agent's
    /// copy.
    fn reads_yours(&self, body: &[u8]) -> bool {
        let handle = u64_at(body, 0).and_then(|handle| self.handles.get(&handle));
        matches!(handle, Some(Handle::File { lower: true, .. }))
    }

    /// The file that holds `owner`'s POSIX locks on the file of the handle
    /// in `body`, opened the first time the owner locks it: the agent's
    /// copy, open for writing, or the file of yours that the handle reads,
    /// open for reading, which may no longer be at its path.
    fn lock_file(&mut self, body: &[u8], owner: u64) -> Result<&mut Locks, i32> {
        let (fd, node) = self.file(body)?;
        let reads_yours = self.reads_yours(body);
        let (dev, ino) = file_id(fd.as_fd())?;
        let key = (node, owner, dev, ino);
        if !self.locks.contains_key(&key) {
            let path = self.last_path(node)?;
            match self.view(&path) {
                // You may have replaced the file, which the handle still
                // reads.
                Ok(_) | Err(libc::ESTALE) if reads_yours => {}
                view => {
                    if !is(view?.stat()?.st_mode, libc::S_IFREG) {
                        return Err(libc::EINVAL);
                    }
                }
            }
            let fd = match reads_yours {
                true => self.open_again(fd.as_fd(), READ_FLAGS)?,
                false => self.open_upper(&path, LOCK_FLAGS)?,
            };
            self.locks.insert(key, Locks::new(fd));
        }
        self.locks.get_mut(&key).ok_or(libc::EIO)
    }

    /// `struct fuse_lk_in`: the handle, the owner, the lock, and its flags.
    fn setlk(&mut self, body: &[u8], wait: bool) -> Answer {
        let (fd, _) = self.file(body)?;
        let owner = u64_at(body, 8).ok_or(libc::EINVAL)?;
        let flags = u32_at(body, 40).ok_or(libc::EINVAL)?;
        let mut lock = lock_of(body)?;
        if flags & LK_FLOCK != 0 {
            let operation = match i32::from(lock.l_type) {
                libc::F_RDLCK => libc::LOCK_SH,
                libc::F_WRLCK => libc::LOCK_EX,
                _ => libc::LOCK_UN,
            };
            let taken = sys::flock(fd.as_fd(), operation | libc::LOCK_NB);
            // A change that fails has let go of what the handle held.
            let handle = u64_at(body, 0).ok_or(libc::EINVAL)?;
            if let Some(Handle::File { flock, .. }) = self.handles.get_mut(&handle) {
                *flock = (taken.is_ok() && operation != libc::LOCK_UN).then_some(operation);
            }
            taken.map_err(|error| busy(error, wait))?;
            return Ok(Vec::new());
        }
        let locks = self.lock_file(body, owner)?;
        sys::ofd_lock(locks.fd.as_fd(), libc::F_OFD_SETLK, &mut lock)
            .map_err(|error| busy(error, wait))?;
        locks.record(&lock);
        Ok(Vec::new())
    }

    /// Answers with `struct fuse_lk_out`: a lock that stands in the way, or
    /// none.
    fn getlk(&mut self, body: &[u8]) -> Answer {
        let owner = u64_at(body, 8).ok_or(libc::EINVAL)?;
        let mut lock = lock_of(body)?;
        let locks = self.lock_file(body, owner)?;
        sys::ofd_lock(locks.fd.as_fd(), libc::F_OFD_GETLK, &mut lock).map_err(errno)?;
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
    /// locks on the file the handle has open go, as POSIX says.
    fn flush(&mut self, body: &[u8]) -> Answer {
        let (fd, node) = self.file(body)?;
        let owner = u64_at(body, 16).ok_or(libc::EINVAL)?;
        let (dev, ino) = file_id(fd.as_fd())?;
        let closed = (node, owner, dev, ino);
        self.locks.remove(&closed);
        self.held.retain(|(key, _)| *key != closed);
        Ok(Vec::new())
    }

    fn statfs(&self) -> Answer {
        statfs(self.root.as_ref().unwrap_or(&self.shared().pending).as_fd())
    }
}

/// Takes the `flock` on `records`, the records of a share of kept state.
/// Job control stops the server only once [`let_records_go`] has let them
/// go, so a run that stops never holds up another run's server.
fn hold_records(records: BorrowedFd) -> io::Result<()> {
    crate::job_control(libc::SIG_BLOCK);
    let held = sys::flock(records, libc::LOCK_EX);
    if held.is_err() {
        crate::job_control(libc::SIG_UNBLOCK);
    }
    held
}

/// Lets the `flock` on `records` go, and then lets job control stop the
/// server.
fn let_records_go(records: BorrowedFd) -> io::Result<()> {
    let gone = sys::flock(records, libc::LOCK_UN);
    crate::job_control(libc::SIG_UNBLOCK);
    gone
}

/// The answer to a request, or `None` for one that gets no answer. A share
/// of kept state holds its records for each request that can reach a
/// path.
pub(super) fn dispatch(share: &mut Cow, request: &Request) -> Option<Answer> {
    if share.only.is_some() && !file_share_allows(request) {
        return Some(Err(libc::EPERM));
    }
    let holds = share.kept()
        && !matches!(
            request.opcode,
            INIT | DESTROY
                | FORGET
                | BATCH_FORGET
                | INTERRUPT
                | READ
                | WRITE
                | FALLOCATE
                | FSYNC
                | FSYNCDIR
                | FLUSH
                | RELEASE
                | RELEASEDIR
                | READDIR
                | STATFS
        );
    if holds && let Err(error) = share.hold() {
        return Some(Err(error));
    }
    let answer = answer(share, request);
    if holds {
        share.let_go();
    }
    answer
}

fn answer(share: &mut Cow, request: &Request) -> Option<Answer> {
    let Request { node, body, .. } = *request;
    Some(match request.opcode {
        INIT => init(body),
        LOOKUP => share.lookup(node, body),
        GETATTR => share.getattr(node),
        SETATTR => share.setattr(node, body),
        READLINK => share.readlink(node),
        SYMLINK => share.symlink(node, body),
        MKNOD => share.mknod(node, body),
        MKDIR => share.mkdir(node, body),
        UNLINK => share.remove(node, body, false),
        RMDIR => share.remove(node, body, true),
        RENAME => share.rename(node, body, false),
        RENAME2 => share.rename(node, body, true),
        LINK => Err(libc::EXDEV),
        OPEN => share.open(node, body),
        READ => share.read(body),
        WRITE => share.write(body),
        CREATE => share.create(node, body),
        FALLOCATE => share.fallocate(body),
        RELEASE | RELEASEDIR => share.release(body),
        OPENDIR => share.opendir(node),
        READDIR => share.readdir(body),
        STATFS => share.statfs(),
        FSYNC | FSYNCDIR => share.fsync(node, body),
        FLUSH => share.flush(body),
        GETLK => share.getlk(body),
        SETLK => share.setlk(body, false),
        SETLKW => share.setlk(body, true),
        SETXATTR => share.setxattr(node, body),
        GETXATTR => share.getxattr(node, body),
        LISTXATTR => share.listxattr(node, body),
        REMOVEXATTR => share.removexattr(node, body),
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

#[cfg(test)]
mod tests {
    use super::super::tests::{compared, outside};
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd};

    /// A directory for the test `name`, with `root` and `pending` in it.
    fn directories(name: &str) -> (std::path::PathBuf, [OwnedFd; 2]) {
        let base = std::env::temp_dir().join(format!("share-cow-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let opened = ["root", "pending"].map(|name| {
            std::fs::create_dir_all(base.join(name)).unwrap();
            std::fs::File::open(base.join(name)).unwrap().into()
        });
        (base, opened)
    }

    /// Makes the directory `name` in `parent`, and returns its node.
    fn mkdir(share: &mut Cow, parent: u64, name: &[u8]) -> u64 {
        let body = [&0o755u32.to_le_bytes()[..], &[0; 4], name, b"\0"].concat();
        u64_at(&share.mkdir(parent, &body).unwrap(), 0).unwrap()
    }

    #[test]
    fn nested_directories_take_memory_linear_in_their_number() {
        let (base, [root, pending]) = directories("nested");
        let state = std::fs::File::open(&base).unwrap().into();
        let owner = Owner::of_server;
        let shares = [
            Cow::new(root, None, pending, owner()),
            Cow::state(state, None, owner()),
        ];
        for share in shares {
            let mut share = share.unwrap();
            let (_, held) = counting_alloc::peak(|| {
                (0..64).fold(ROOT, |node, _| mkdir(&mut share, node, &[b'd'; 255]))
            });
            let kept = share.kept();
            assert!(
                held <= 64 * 6 * 1024,
                "{held} bytes, with kept state: {kept}"
            );
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The group that a move of a deep directory records has a whole path for
    /// each directory beneath it, so it is much longer than what a share keeps
    /// of them.
    #[test]
    fn a_long_group_takes_a_fixed_amount_of_memory_beyond_what_a_share_keeps() {
        const FIXED: usize = 512 << 10;
        let (base, _) = directories("group");
        let start = || {
            let state = std::fs::File::open(&base).unwrap().into();
            Cow::state(state, None, Owner::of_server()).unwrap()
        };
        // What a server that starts takes beyond what it keeps. Of two, the
        // second takes that while the first is kept.
        let starts = |step: &str| {
            let (_, one) = counting_alloc::peak(start);
            let (_, two) = counting_alloc::peak(|| [start(), start()]);
            assert!(2 * one <= two + FIXED, "{step}: {one} bytes, and {two}");
        };
        let mut share = start();
        let top = mkdir(&mut share, ROOT, b"old");
        let bottom = (0..128).fold(top, |node, _| mkdir(&mut share, node, &[b'd'; 255]));
        let names = || (0..32).map(|name| CString::new(format!("{name}")).unwrap());
        for name in names() {
            mkdir(&mut share, bottom, name.as_bytes());
        }
        let records = base.join("records");
        let before = std::fs::read(&records).unwrap();
        let mut other = start();
        let (renamed, held) = counting_alloc::peak(|| {
            let body = [&ROOT.to_le_bytes()[..], b"old\0new\0"].concat();
            share.rename(ROOT, &body, false)
        });
        renamed.unwrap();
        let after = std::fs::read(&records).unwrap();
        let group = after.len() - before.len();
        assert!(group > 6 * FIXED, "the group has {group} bytes");
        assert!(held <= FIXED, "the rename took {held} bytes");
        starts("after the rename");
        let (read, held) = counting_alloc::peak(|| other.hold());
        read.unwrap();
        other.let_go();
        assert!(other.entries.contains(b"new"));
        assert!(held <= FIXED, "another server took {held} bytes");

        // The tree lacks what the bottom had, as after a power loss.
        let path = |top: &[u8]| [top, &[b"/", &[b'd'; 255][..]].concat().repeat(128)].concat();
        let tree: OwnedFd = std::fs::File::open(base.join("tree")).unwrap().into();
        let bottom = sys::open_beneath(tree.as_fd(), &c(&path(b"new")), PATH_FLAGS).unwrap();
        for name in names() {
            sys::unlinkat(bottom.as_fd(), &name, libc::AT_REMOVEDIR).unwrap();
        }
        let (share, lost) = counting_alloc::peak(start);
        let (_, kept) = counting_alloc::peak(start);
        assert!(
            lost <= kept + FIXED,
            "{lost} bytes with lost copies, not {kept}"
        );
        let gone = share.entries.get(&join(&path(b"new"), b"7"));
        assert_eq!(gone, Some(&Entry::Deleted));

        // A server that stopped inside the group wrote half of it, and moved
        // nothing.
        std::fs::write(&records, &after[..before.len() + group / 2]).unwrap();
        std::fs::rename(base.join("tree/new"), base.join("tree/old")).unwrap();
        for name in names() {
            sys::mkdirat(bottom.as_fd(), &name, DIR_MODE).unwrap();
        }
        let share = start();
        assert_eq!(std::fs::read(&records).unwrap(), before);
        assert!(share.entries.contains(&join(&path(b"old"), b"7")));
        assert!(!share.entries.contains(b"new"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A tree holds directories with no record once a power loss took the end
    /// of `records`. Each of these holds the next one, and another with a file
    /// in it, which can be left at every level while the server goes deeper.
    #[test]
    fn removing_a_deep_directory_takes_a_fixed_amount_of_memory_for_each_level() {
        const LEVELS: usize = 256;
        let (base, _) = directories("unrecorded");
        let start = || {
            let state = std::fs::File::open(&base).unwrap().into();
            counting_alloc::peak(|| Cow::state(state, None, Owner::of_server()).unwrap()).1
        };
        // The first makes the tree.
        start();
        let without = start();
        let tree = base.join("tree");
        let mut dir: OwnedFd = std::fs::File::open(&tree).unwrap().into();
        let [deeper, beside] = (*b"de").map(|name| CString::new([name; 255]).unwrap());
        for _ in 0..LEVELS {
            let [next, other] = [&deeper, &beside].map(|name| {
                sys::mkdirat(dir.as_fd(), name, DIR_MODE).unwrap();
                sys::open_beneath(dir.as_fd(), name, PATH_FLAGS).unwrap()
            });
            sys::create_beneath(other.as_fd(), c"file", libc::O_WRONLY, FILE_MODE).unwrap();
            dir = next;
        }
        let removal = start() - without;
        assert_eq!(std::fs::read_dir(&tree).unwrap().count(), 0);
        assert!(
            removal <= LEVELS * (2 << 10),
            "the removal took {removal} bytes"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_removal_and_a_rename_compare_only_the_paths_beneath_theirs() {
        let (base, [root, pending]) = directories("compared");
        let mut share = Cow::new(root, None, pending, Owner::of_server()).unwrap();
        let mut mkdir = |parent, name: &[u8]| mkdir(&mut share, parent, name);
        let a = mkdir(ROOT, b"a");
        let b = mkdir(a, b"b");
        mkdir(b, b"gone");
        let from = mkdir(a, b"from");
        mkdir(from, b"kept");
        share.remove(b, b"gone\0", true).unwrap();
        for (path, node) in outside().zip(1 << 32..) {
            let entry = Entry::File { mode: 0o644 };
            share.entries.insert(&path, entry);
            share.xattrs.insert(&path, Xattrs::new());
            share.paths.insert(&path, node);
        }

        let removal = compared(|| {
            share.remove(a, b"b\0", true).unwrap();
        });
        let rename = compared(|| {
            let body = [&a.to_le_bytes()[..], b"from\0to\0"].concat();
            share.rename(a, &body, false).unwrap();
        });

        let changed = share.entries.tree(b"a");
        let dir = Entry::Dir {
            mode: 0o755,
            opaque: false,
        };
        let expected: [(&[u8], _); 5] = [
            (b"a", &dir),
            (b"a/b", &Entry::Deleted),
            (b"a/from", &Entry::Deleted),
            (b"a/to", &dir),
            (b"a/to/kept", &dir),
        ];
        let expected = expected.map(|(path, entry)| (path.to_vec(), entry));
        assert_eq!(changed.collect::<Vec<_>>(), expected);
        assert_eq!(share.entries.tree(b"").count(), 100_005);
        assert_eq!(share.xattrs.tree(b"").count(), 100_000);
        assert_eq!(share.paths.tree(b"").count(), 100_004);
        assert!(removal <= 36, "the removal compared {removal} paths");
        assert!(rename <= 36, "the rename compared {rename} paths");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_delete_record_compares_only_the_paths_beneath_its_own() {
        let file = || Entry::File { mode: 0o644 };
        let mut kept = Kept::default();
        for path in outside().chain([b"a".to_vec(), b"a/b".to_vec(), b"a-b".to_vec()]) {
            kept.xattrs.insert(&path, Xattrs::new());
            kept.entries.insert(&path, file());
        }
        let read = compared(|| {
            let change = kept.read_line(b"DELETE \"a\"", &|_| true);
            let Some(Some(Change::Deleted(path, dropped))) = change else {
                panic!("the record deletes nothing");
            };
            assert_eq!(path, b"a");
            let dropped: Vec<_> = dropped.tree(b"").collect();
            assert_eq!(dropped, [(b"".to_vec(), &file()), (b"b".to_vec(), &file())]);
        });
        assert_eq!(kept.entries.get(&b"a"[..]), Some(&Entry::Deleted));
        assert_eq!(kept.entries.get(&b"a-b"[..]), Some(&file()));
        assert_eq!(kept.entries.tree(b"").count(), 100_002);
        assert_eq!(kept.xattrs.tree(b"").count(), 100_001);
        assert!(read <= 36, "the record compared {read} paths");
    }

    #[test]
    fn a_path_s_parents_run_from_the_root_down() {
        let all: Vec<_> = parents(b"a/b/c").collect();
        assert_eq!(all, [&b""[..], b"a", b"a/b"]);
        assert_eq!(parents(b"a").collect::<Vec<_>>(), [&b""[..]]);
        assert_eq!(parents(b"").count(), 0);
        assert_eq!(split(b"a/b/c"), (&b"a/b"[..], &b"c"[..]));
        assert_eq!(split(b"c"), (&b""[..], &b"c"[..]));
        assert!(beneath(b"a/b", b"a"));
        assert!(beneath(b"a", b""));
        assert!(!beneath(b"ab", b"a"));
        assert!(!beneath(b"a", b"a"));
        assert!(!beneath(b"", b""));
    }

    #[test]
    fn a_device_reaches_a_record_as_its_major_and_minor() {
        let null = libc::makedev(1, 3);
        let big = libc::makedev(300, 70_000);
        let entry = |rdev| Entry::Special {
            mode: libc::S_IFCHR | 0o600,
            rdev: encode(rdev),
        };
        assert_eq!(line(b"null", &entry(null)), b"CHAR \"null\" 600 1 3");
        assert_eq!(line(b"big", &entry(big)), b"CHAR \"big\" 600 300 70000");
    }

    fn memfd() -> OwnedFd {
        // SAFETY: the name is a C string, and the call returns a new fd.
        let fd = unsafe { libc::memfd_create(c"locks".as_ptr(), 0) };
        assert!(fd >= 0);
        // SAFETY: `fd` is a new fd that nothing else owns.
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    /// Opens the file behind `fd` again, as a new open file description.
    fn again(fd: &OwnedFd) -> OwnedFd {
        let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
        std::fs::File::options()
            .read(true)
            .write(true)
            .open(path)
            .unwrap()
            .into()
    }

    /// The type of the lock that another owner sees on `at`, and on until
    /// the end of the file.
    fn seen(probe: &OwnedFd, at: i64) -> (i16, i16) {
        let test = |len| {
            // SAFETY: `struct flock` is plain data, valid when zeroed.
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = libc::F_WRLCK as i16;
            lock.l_start = at;
            lock.l_len = len;
            sys::ofd_lock(probe.as_fd(), libc::F_OFD_GETLK, &mut lock).unwrap();
            lock.l_type
        };
        (test(1), test(0))
    }

    #[test]
    fn locks_taken_again_match_what_the_kernel_holds() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below) as i64
        };
        for _ in 0..200 {
            let kernel = memfd();
            let mut locks = Locks::new(again(&kernel));
            for _ in 0..12 {
                // SAFETY: `struct flock` is plain data, valid when zeroed.
                let mut lock: libc::flock = unsafe { std::mem::zeroed() };
                lock.l_type =
                    [libc::F_RDLCK, libc::F_WRLCK, libc::F_UNLCK][next(3) as usize] as i16;
                // Some ranges end where the largest offset does.
                (lock.l_start, lock.l_len) = match next(4) {
                    0 => (i64::MAX - 3 + next(3), next(2)),
                    _ => (next(16), next(6)),
                };
                sys::ofd_lock(locks.fd.as_fd(), libc::F_OFD_SETLK, &mut lock).unwrap();
                locks.record(&lock);
            }
            let copy = memfd();
            locks.take(copy.as_fd()).unwrap();
            let (held, taken) = (again(&kernel), again(&copy));
            for at in (0..24).chain(i64::MAX - 4..i64::MAX) {
                assert_eq!(
                    seen(&held, at),
                    seen(&taken, at),
                    "at {at}: {:?}",
                    locks.ranges
                );
            }
            let mut sorted = locks.ranges.clone();
            sorted.sort();
            assert!(
                sorted.windows(2).all(|pair| pair[0].1 < pair[1].0
                    && (pair[0].2 != pair[1].2 || pair[0].1 + 1 < pair[1].0)),
                "{sorted:?}"
            );
        }
    }
}
