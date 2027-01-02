//! What a run's agent changed in its copy-on-write shares, read from the
//! pending directory that the share server writes, and shown as `ap diff`
//! prints it, from SPEC.md's `SHARE` section.
//!
//! Each share's `records` say what each path the agent changed is now, and
//! its `tree` holds the agent's regular files. The share server's `cow`
//! module describes both. `ap diff` compares that with your files as they
//! are now, and never follows a symlink of the agent's.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use share::records::{self, Words, mode, number, valid_path};
use share::{bare, bare_entry, fold_dir, is_dot_git, on_vfat, vfat_name};

use crate::gitignore::Gitignore;
use crate::output::chosen;
use crate::unified;

mod branch;
mod kept;
mod symlinks;

pub use branch::{Import, land};
use branch::{commits_line, or_why};
pub use kept::{keeps, settle};
pub use symlinks::{Symlinks, image_symlink};

/// How much of a file git reads to decide whether it is binary.
const BINARY_PROBE: usize = 8000;
/// How much of a diff [`Held`] holds, in bytes.
const HELD: usize = 16 << 20;
/// How many of the agent's files [`sync_run`] syncs at once. A
/// filesystem writes what syncs together in fewer steps: 1000 new files took
/// btrfs 0.1 s this way, and 0.9 s one at a time.
const SYNCS: usize = 32;
const REGULAR: u32 = 0o100644;
const EXECUTABLE: u32 = 0o100755;

/// What the agent made of a path, as its records leave it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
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
    /// A FIFO, a socket, or a device, by its record's word.
    Special {
        kind: String,
    },
    Deleted,
}

/// Your file at a path, as it was before the agent first changed it there:
/// its inode, size, modification time, and change time, in nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Base {
    pub ino: u64,
    pub size: u64,
    pub mtime: i128,
    pub ctime: i128,
}

impl Base {
    /// Your file as `stat` describes it.
    fn of(stat: &Stat) -> Base {
        let nanoseconds = |seconds: i64, nanoseconds: i64| {
            i128::from(seconds) * 1_000_000_000 + i128::from(nanoseconds)
        };
        Base {
            ino: stat.ino(),
            size: stat.size(),
            mtime: nanoseconds(stat.0.st_mtime, stat.0.st_mtime_nsec),
            ctime: nanoseconds(stat.0.st_ctime, stat.0.st_ctime_nsec),
        }
    }
}

/// A share's records, read in order.
#[derive(Debug, Default)]
pub struct Records {
    /// What each path the agent changed is now.
    pub entries: BTreeMap<Vec<u8>, Entry>,
    /// Your file at each path the agent changed, before it did, or `None`
    /// where you had none.
    pub bases: BTreeMap<Vec<u8>, Option<Base>>,
    /// Each path the agent deleted, even one it made again since, or
    /// deleted with a directory above it.
    pub deleted: BTreeSet<Vec<u8>>,
    /// In an `ap apply`'s journal, each path it was about to write, and
    /// each one beside it where it makes the agent's file before it renames
    /// it into place.
    pub temps: BTreeMap<Vec<u8>, Vec<Vec<u8>>>,
    /// How many paths `view_under` has looked up.
    #[cfg(test)]
    looked_up: std::cell::Cell<usize>,
}

/// What the agent sees at a path.
enum View<'a> {
    /// The agent's own entry.
    Agent(&'a Entry),
    /// Your file, which the agent hasn't changed.
    Yours,
    /// Nothing.
    Absent,
}

/// What the directories above a path say of it, as the share server shows
/// it.
#[derive(Clone, Copy, PartialEq)]
enum Above {
    /// Nothing, so the path is as its own entry says, or yours.
    Open,
    /// One is a directory the agent made in place of yours, so the path is
    /// as its own entry says, or nothing.
    Opaque,
    /// One is an entry of the agent's that isn't a directory, so the path
    /// is nothing.
    Gone,
}

impl Records {
    /// Reads `text`, a share's `records`. A last line with no newline is
    /// one the share server is still writing, so it is left out.
    pub fn read(text: &[u8]) -> Result<Records, String> {
        let mut records = Records::default();
        let complete = match text.iter().rposition(|&byte| byte == b'\n') {
            Some(end) => &text[..end],
            None => return Ok(records),
        };
        for line in complete.split(|&byte| byte == b'\n') {
            records
                .read_line(line)
                .ok_or_else(|| format!("bad record {:?}", String::from_utf8_lossy(line)))?;
        }
        Ok(records)
    }

    fn read_line(&mut self, line: &[u8]) -> Option<()> {
        let mut words = Words::new(line);
        let word = words.bare()?;
        let path = words.quoted()?;
        // The share's root is `""`, which the agent can change but not
        // remove or replace.
        let root = path.is_empty() && matches!(word, b"BASE" | b"DIR");
        if !root && !valid_path(&path) {
            return None;
        }
        let entry = match word {
            b"BASE" => {
                let base = match words.bare()? {
                    b"none" => None,
                    ino => Some(Base {
                        ino: number(ino)?,
                        size: number(words.bare()?)?,
                        mtime: time(words.bare()?)?,
                        ctime: time(words.bare()?)?,
                    }),
                };
                words.end()?;
                self.bases.entry(path).or_insert(base);
                return Some(());
            }
            b"TEMP" => {
                let temp = words.quoted().filter(|temp| valid_path(temp))?;
                words.end()?;
                self.temps.entry(path).or_default().push(temp);
                return Some(());
            }
            b"FILE" => Entry::File {
                mode: mode(words.bare()?)?,
            },
            b"DIR" => Entry::Dir {
                mode: mode(words.bare()?)?,
                opaque: match words.bare() {
                    None => false,
                    Some(b"opaque") => true,
                    Some(_) => return None,
                },
            },
            b"SYMLINK" => Entry::Symlink {
                target: words.quoted()?,
            },
            b"FIFO" | b"SOCKET" | b"CHAR" | b"BLOCK" => {
                mode(words.bare()?)?;
                if matches!(word, b"CHAR" | b"BLOCK") {
                    number(words.bare()?)?;
                    number(words.bare()?)?;
                }
                Entry::Special {
                    kind: String::from_utf8_lossy(word).into_owned(),
                }
            }
            // It heads the records of a move, which say what it changed.
            b"MOVE" => {
                number(words.bare()?)?;
                number(words.bare()?)?;
                words.end()?;
                return Some(());
            }
            // It says that the tree shows the move.
            b"MOVED" => {
                words.end()?;
                return Some(());
            }
            b"DELETE" => {
                let beneath: Vec<Vec<u8>> = (self.entries.keys())
                    .filter(|other| beneath(other, &path))
                    .cloned()
                    .collect();
                for other in beneath {
                    self.entries.remove(&other);
                }
                self.deleted.insert(path.clone());
                Entry::Deleted
            }
            _ => return None,
        };
        words.end()?;
        self.entries.insert(path, entry);
        Some(())
    }

    /// Each path the agent changed, and some of them twice.
    fn touched(&self) -> impl Iterator<Item = &[u8]> + Clone {
        (self.bases.keys().chain(self.entries.keys())).map(Vec::as_slice)
    }

    /// Your `.gitignore` files in the share whose root is `root`. This fails
    /// on one you can't read if the agent changed what it could name: a path
    /// beneath its directory, or all of it, where the agent removed or
    /// replaced that directory or one above it. Nothing in the root's `.git`
    /// ever lands in yours, whatever a `.gitignore` says.
    fn gitignore(&self, root: &Path) -> io::Result<Gitignore> {
        let ignore = Gitignore::load(root, self.touched())?;
        let gone = |dir: &[u8]| match self.entries.get(dir) {
            None | Some(Entry::Dir { opaque: false, .. }) => self.deleted.contains(dir),
            Some(_) => true,
        };
        let named = |dir: &[u8]| {
            parents(dir).any(gone)
                || (self.touched())
                    .any(|path| path.len() > dir.len() && path.starts_with(dir) && !in_git(path))
        };
        match ignore.unread.iter().find(|(dir, _)| named(dir)) {
            Some((dir, error)) => {
                let mut file = Vec::new();
                quote(&mut file, dir, b".gitignore");
                Err(io::Error::other(format!(
                    "can't read {}, which may name files the agent changed: {error}",
                    String::from_utf8_lossy(&file)
                )))
            }
            None => Ok(ignore),
        }
    }

    /// What the agent sees at `path`, as the share server shows it.
    fn view(&self, path: &[u8]) -> View<'_> {
        self.view_under(self.above(path), path).0
    }

    /// What the directories above `path` say of it.
    fn above(&self, path: &[u8]) -> Above {
        parents(path).fold(Above::Open, |above, dir| self.view_under(above, dir).1)
    }

    /// Each submodule's git directory, beneath `.git/modules`, that the
    /// agent wrote an object in, loose or in a pack.
    fn submodule_git_dirs(&self) -> BTreeSet<Vec<u8>> {
        let wrote_in = |(path, entry): (&Vec<u8>, &Entry)| {
            let mut names = path.rsplitn(4, |&byte| byte == b'/');
            let (name, dir, objects) = (names.next()?, names.next()?, names.next()?);
            // Any other name there is of a ref, such as the branch
            // `objects/ab/c`, or of a file that git is still writing.
            let object = match dir {
                b"pack" => name.starts_with(b"pack-"),
                _ => dir.len() == 2 && name.len() == 38,
            };
            let wrote = matches!(entry, Entry::File { .. }) && objects == b"objects" && object;
            names.next().filter(|_| wrote).map(<[u8]>::to_vec)
        };
        (self.entries.range(branch::below(b".git/modules")))
            .filter_map(wrote_in)
            .collect()
    }

    /// Whether the agent wrote a file or symlink at `path`, which takes
    /// the place of yours in one rename.
    fn written(&self, path: &[u8]) -> bool {
        matches!(
            self.view(path),
            View::Agent(Entry::File { .. } | Entry::Symlink { .. })
        )
    }

    /// Where in the share's tree each of the agent's files that an `ap apply`
    /// can read is, with the directories that name them, and `""` for the
    /// tree itself. It reads no file that `ignore`, your `.gitignore` files,
    /// names, and those can be most of what the agent wrote.
    fn copies(&self, ignore: &Gitignore) -> BTreeSet<&[u8]> {
        let mut copies = BTreeSet::new();
        for (path, entry) in &self.entries {
            if matches!(entry, Entry::File { .. })
                && (in_git(path) || !ignore.is_ignored(bytes_path(path), false))
            {
                let mut copy = path.as_slice();
                while copies.insert(copy) && !copy.is_empty() {
                    copy = split(copy).0;
                }
            }
        }
        copies
    }

    /// What the agent sees at `path`, where `above` is what the directories
    /// above it say of it, and what they and `path` say of each path in it.
    /// A walk down from the root carries that down, so that it looks up
    /// each path once, and not each directory above it again.
    fn view_under(&self, above: Above, path: &[u8]) -> (View<'_>, Above) {
        if above == Above::Gone {
            return (View::Absent, above);
        }
        #[cfg(test)]
        self.looked_up.set(self.looked_up.get() + 1);
        match self.entries.get(path) {
            None if above == Above::Opaque => (View::Absent, above),
            None => (View::Yours, above),
            Some(Entry::Deleted) => (View::Absent, Above::Gone),
            Some(entry @ Entry::Dir { opaque: true, .. }) => (View::Agent(entry), Above::Opaque),
            Some(entry @ Entry::Dir { .. }) => (View::Agent(entry), above),
            Some(entry) => (View::Agent(entry), Above::Gone),
        }
    }
}

/// A time as `<seconds>.<nanoseconds>`, in nanoseconds.
fn time(word: &[u8]) -> Option<i128> {
    let (seconds, nanoseconds) = std::str::from_utf8(word).ok()?.split_once('.')?;
    let seconds: i64 = seconds.parse().ok()?;
    let nanoseconds: u32 = nanoseconds.parse().ok().filter(|&n| n < 1_000_000_000)?;
    Some(i128::from(seconds) * 1_000_000_000 + i128::from(nanoseconds))
}

/// Each directory above `path`, from the root's first down.
fn parents(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    (path.iter().enumerate())
        .filter(|(_, byte)| **byte == b'/')
        .map(|(at, _)| &path[..at])
}

/// Whether `path` is beneath `dir`.
pub(crate) fn beneath(path: &[u8], dir: &[u8]) -> bool {
    path.len() > dir.len() && path.starts_with(dir) && path[dir.len()] == b'/'
}

/// Adds `name` to the relative `path`, below what it names, or at the root
/// when `path` is empty.
pub(crate) fn join(path: &mut Vec<u8>, name: &[u8]) {
    if !path.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(name);
}

/// Finds the directories of a share that are bare repositories, as git
/// finds one: a directory that holds `HEAD`, and either `commondir` or both
/// `objects` and `refs`. It counts each of yours, and each entry the agent
/// made, matched folded and as vfat could open it, as the share server
/// matches it, so that nothing the agent wrote completes one. It also says
/// whether the share's root is in a `.git` directory.
struct Bare {
    /// The entries git finds a bare repository by that the agent made in
    /// each directory, by its folded path, with each directory its records
    /// put a path beneath.
    made: BTreeMap<Vec<u8>, BTreeSet<&'static str>>,
    /// Whether a directory above the share's root is one.
    above: bool,
    /// Whether a name along the share's path on your host matches `.git`,
    /// folded, or is a second name of one, the root's own included.
    git: bool,
    /// Each directory looked at so far, and whether it is one.
    found: std::cell::RefCell<BTreeMap<Vec<u8>, bool>>,
}

impl Bare {
    fn new(root: &Path, host: &Host, records: &Records) -> Bare {
        let mut made: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
        let mut last: &[u8] = b"";
        for (path, entry) in &records.entries {
            if let Entry::Deleted = entry {
                continue;
            }
            // The paths are in order, so most are beside the last one, whose
            // directories are in `made` already.
            let new = parents(path).filter(|dir| !beneath(last, dir));
            last = path;
            for made_here in new.chain([path.as_slice()]) {
                // Even where you have an entry, because `ap apply` can remove
                // it and make it again, and vfat then shortens its name anew.
                if let Some(entry) = bare_entry(host.made_as(made_here)) {
                    let dir = fold_dir(split(made_here).0);
                    made.entry(dir).or_default().insert(entry);
                }
            }
        }
        // The run found the root with no symlink on the way. An entry that
        // can't be looked up counts as there.
        let above = root.ancestors().skip(1).any(|dir| {
            bare(|entry| {
                let found = fs::symlink_metadata(dir.join(bytes_path(entry.to_bytes())));
                !matches!(found, Err(error) if error.kind() == io::ErrorKind::NotFound)
            })
        });
        // The same goes for a name that can't be compared with `.git`.
        let path = root.as_os_str().as_bytes();
        let path = path.strip_prefix(b"/").unwrap_or(path);
        let git = Host::new(Path::new("/")).and_then(|host| host.in_git(path));
        let git = git.unwrap_or(true);
        Bare {
            made,
            above,
            git,
            found: Default::default(),
        }
    }

    /// Whether `dir`, where the share's root is empty, is a bare repository.
    fn is(&self, host: &Host, dir: &[u8]) -> io::Result<bool> {
        if let Some(&found) = self.found.borrow().get(dir) {
            return Ok(found);
        }
        let made = self.made.get(&fold_dir(dir));
        let mut failed = None;
        let found = bare(|entry| {
            let entry = entry.to_bytes();
            let made = made.zip(bare_entry(entry));
            if made.is_some_and(|(made, entry)| made.contains(entry)) || failed.is_some() {
                return true;
            }
            let mut path = dir.to_vec();
            join(&mut path, entry);
            match host.stat(&path) {
                Ok(found) => found.is_some(),
                Err(error) => {
                    failed = Some(error);
                    true
                }
            }
        });
        if let Some(error) = failed {
            return Err(error);
        }
        self.found.borrow_mut().insert(dir.to_vec(), found);
        Ok(found)
    }

    /// Whether `path` is a bare repository or beneath one, the share's root
    /// included.
    fn holds(&self, host: &Host, path: &[u8]) -> io::Result<bool> {
        if self.above {
            return Ok(true);
        }
        for dir in std::iter::once(&b""[..]).chain(parents(path)) {
            if self.is(host, dir)? {
                return Ok(true);
            }
        }
        // Only a directory can be one, of yours or of the agent's. A path
        // the agent's directory matches folded counts as it.
        if self.made.contains_key(&fold_dir(path)) || host.stat(path)?.is_some_and(|m| m.is_dir()) {
            return self.is(host, path);
        }
        Ok(false)
    }

    /// What [`Bare::holds`] says now, with nothing remembered from before.
    /// Two names that only your filesystem takes for one directory, as vfat
    /// does a long name and its short one, can't be matched before something
    /// lands under one of them.
    fn holds_now(&self, host: &Host, path: &[u8]) -> io::Result<bool> {
        self.found.borrow_mut().clear();
        self.holds(host, path)
    }
}

/// How long `ap diff` keeps reading a share again when a file its records
/// name has gone from the tree, or is no longer a file, as happens while
/// the agent moves or removes it, and how long it waits between reads. The
/// share server changes the tree and the records one after the other, and
/// can be held up between the two on a busy machine.
const PATIENCE: Duration = Duration::from_secs(2);
const PAUSE: Duration = Duration::from_millis(1);
/// Why it fails then.
const KEPT_CHANGING: &str = "the agent kept changing files while they were read, so try again";

/// What `read` returns once it can, or why it couldn't once `patience` ends.
/// Patience counts from the first read that fails, so another always follows
/// it, however long a read takes.
fn again<T>(
    patience: Duration,
    mut read: impl FnMut() -> io::Result<Result<T, String>>,
) -> io::Result<T> {
    let mut end = None;
    loop {
        let why = match read()? {
            Ok(read) => return Ok(read),
            Err(why) => why,
        };
        let now = Instant::now();
        if now > *end.get_or_insert(now + patience) {
            return Err(io::Error::other(why));
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "the agent of an active run can change the share between two reads, so the diff reads it again after a pause"
        )]
        std::thread::sleep(PAUSE);
    }
}

/// How long a path the kernel takes in one call can be, with its NUL.
const PATH_MAX: usize = libc::PATH_MAX as usize;
/// How long a name in a path can be, which `libc` has only for Linux.
const NAME_MAX: usize = 255;

/// `RESOLVE_NO_SYMLINKS` and `RESOLVE_NO_MAGICLINKS`, from
/// `<linux/openat2.h>`.
#[cfg(target_os = "linux")]
const NO_SYMLINKS: u64 = 0x04 | 0x02;
/// Those, and `RESOLVE_BENEATH`.
#[cfg(target_os = "linux")]
const BENEATH: u64 = NO_SYMLINKS | 0x08;

/// `O_PATH`, which opens a file to stat it, or to read it if it is a
/// symlink, and not to read or write its content.
#[cfg(target_os = "linux")]
const O_PATH: i32 = libc::O_PATH;
/// Flag that opens a directory to traverse or operate on its entries without
/// requiring read permission (`O_PATH` on Linux, `O_SEARCH` on macOS).
#[cfg(target_os = "linux")]
const DIR_SEARCH: i32 = libc::O_PATH;
#[cfg(target_os = "macos")]
const DIR_SEARCH: i32 = libc::O_SEARCH;

/// Metadata of an entry, from `fstat` or `fstatat`.
struct Stat(libc::stat);

impl Stat {
    fn is_dir(&self) -> bool {
        self.0.st_mode & libc::S_IFMT == libc::S_IFDIR
    }

    fn is_file(&self) -> bool {
        self.0.st_mode & libc::S_IFMT == libc::S_IFREG
    }

    fn is_symlink(&self) -> bool {
        self.0.st_mode & libc::S_IFMT == libc::S_IFLNK
    }

    fn mode(&self) -> u32 {
        #[cfg(target_os = "linux")]
        {
            self.0.st_mode
        }
        #[cfg(target_os = "macos")]
        {
            u32::from(self.0.st_mode)
        }
    }

    fn ino(&self) -> u64 {
        self.0.st_ino
    }

    fn dev(&self) -> u64 {
        #[cfg(target_os = "linux")]
        {
            self.0.st_dev
        }
        #[cfg(target_os = "macos")]
        {
            self.0.st_dev as u64
        }
    }

    fn size(&self) -> u64 {
        self.0.st_size as u64
    }
}

/// What [`look_in`] found at a path beneath a root directory.
enum Looked {
    None,
    Dir,
    Special,
    Symlink(Vec<u8>),
    File { mode: u32, file: File },
}

/// Whether `error` means no non-symlink entry exists at the looked-up path
/// beneath a root directory.
fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP | libc::EXDEV | libc::ENAMETOOLONG)
    )
}

/// Stats the single entry `name` in `dir`, never following a symlink.
fn stat_at(dir: &OwnedFd, name: &CStr) -> io::Result<Stat> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `name` is NUL-terminated and `stat` has room for the result.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstatat` succeeded, so it initialized `stat`.
    Ok(Stat(unsafe { stat.assume_init() }))
}

#[cfg(target_os = "linux")]
fn fstat_fd(fd: &OwnedFd) -> io::Result<Stat> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is open and `stat` has room for the result.
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded, so it initialized `stat`.
    Ok(Stat(unsafe { stat.assume_init() }))
}

/// Reads the target of the symlink `name` in `dir` (or of `dir` itself when
/// `name` is empty on Linux with an `O_PATH` descriptor).
fn readlink_at(dir: &OwnedFd, name: &CStr) -> io::Result<Vec<u8>> {
    let mut target = vec![0; PATH_MAX];
    // SAFETY: `name` is NUL-terminated, and `target` has room for the length
    // passed.
    let len = unsafe {
        libc::readlinkat(
            dir.as_raw_fd(),
            name.as_ptr(),
            target.as_mut_ptr().cast(),
            target.len(),
        )
    };
    let len = usize::try_from(len).map_err(|_| io::Error::last_os_error())?;
    target.truncate(len);
    Ok(target)
}

/// `struct open_how`.
#[cfg(target_os = "linux")]
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// Opens `name` from `directory` with `openat2`, resolving it as `resolve`
/// says.
#[cfg(target_os = "linux")]
fn openat2(directory: i32, name: &CStr, flags: i32, resolve: u64) -> io::Result<OwnedFd> {
    let how = OpenHow {
        flags: (flags | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve,
    };
    // SAFETY: `name` is NUL-terminated and `how` is a `struct open_how`,
    // both outliving the call, which returns a new descriptor or -1.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            directory,
            name.as_ptr(),
            &raw const how,
            size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new, and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// Opens the single component `name` in `dir` with `flags`, staying beneath
/// `dir` and following no symlink.
#[cfg(target_os = "linux")]
fn open_step(dir: &OwnedFd, name: &CStr, flags: i32) -> io::Result<OwnedFd> {
    openat2(dir.as_raw_fd(), name, flags, BENEATH)
}

/// Opens the single component `name` in `dir` with `flags`.
#[cfg(target_os = "macos")]
fn open_step(dir: &OwnedFd, name: &CStr, flags: i32) -> io::Result<OwnedFd> {
    // SAFETY: `name` is NUL-terminated and outlives the call, which returns
    // a new descriptor or -1.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new, and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Opens the directory `dir`, or `None` if nothing is there. Its path is the
/// store's, which may go through a symlink of yours.
fn open_dir(dir: &Path) -> io::Result<Option<OwnedFd>> {
    let name = CString::new(dir.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: `name` is NUL-terminated and outlives the call, which returns
    // a new descriptor or -1.
    let fd = unsafe { libc::openat(libc::AT_FDCWD, name.as_ptr(), flags) };
    if fd >= 0 {
        // SAFETY: the descriptor is new, and nothing else owns it.
        return Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }));
    }
    match io::Error::last_os_error() {
        error if error.kind() == io::ErrorKind::NotFound => Ok(None),
        error => Err(error),
    }
}

/// Walks each intermediate directory of `path` beneath `root` one component at
/// a time without following symlinks, returning the parent directory (if not
/// `root` itself) and the final component. Handles paths longer than `PATH_MAX`
/// and rejects absolute paths or `..`.
#[cfg(target_os = "macos")]
fn resolve_parent(root: &OwnedFd, path: &[u8]) -> io::Result<Option<(Option<OwnedFd>, CString)>> {
    if path.is_empty() || path.starts_with(b"/") {
        return Ok(None);
    }
    if path.contains(&0) {
        return Err(io::Error::other("path contains a NUL byte"));
    }
    let trailing = path.ends_with(b"/").then_some(&b"."[..]);
    let mut parts = path
        .split(|&byte| byte == b'/')
        .filter(|part| !part.is_empty())
        .chain(trailing);
    let Some(mut last) = parts.next() else {
        return Ok(None);
    };
    if last == b".." {
        return Ok(None);
    }
    let mut above: Option<OwnedFd> = None;
    for next in parts {
        if next == b".." {
            return Ok(None);
        }
        if last != b"." {
            let name = CString::new(last).map_err(io::Error::other)?;
            let from = above.as_ref().unwrap_or(root);
            match open_step(
                from,
                &name,
                DIR_SEARCH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            ) {
                Ok(dir) => above = Some(dir),
                Err(error) if is_absent(&error) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        last = next;
    }
    let last = CString::new(last).map_err(io::Error::other)?;
    Ok(Some((above, last)))
}

/// Opens `path` beneath `root` with `flags`, or `None` if nothing is there
/// that a path with no symlink in it reaches. A name too long for the
/// filesystem is no entry of it. A path too long for one call is opened in
/// parts, so that what is there, or a symlink beyond the first part, is found
/// too. A symlink at the end opens as itself, with [`O_PATH`].
#[cfg(target_os = "linux")]
fn open_in(root: &OwnedFd, path: &[u8], flags: i32) -> io::Result<Option<OwnedFd>> {
    let open = |dir: &OwnedFd, path: &[u8], flags: i32| {
        let name = CString::new(path).map_err(io::Error::other)?;
        match openat2(dir.as_raw_fd(), &name, flags | libc::O_NOFOLLOW, BENEATH) {
            Ok(fd) => Ok(Some(fd)),
            Err(error) if is_absent(&error) => Ok(None),
            Err(error) => Err(error),
        }
    };
    let (mut above, mut path) = (None, path);
    while path.len() >= PATH_MAX {
        let (first, rest) = split(&path[..PATH_MAX]);
        let dir = open(
            above.as_ref().unwrap_or(root),
            first,
            O_PATH | libc::O_DIRECTORY,
        )?;
        if dir.is_none() {
            return Ok(None);
        }
        above = dir;
        path = &path[PATH_MAX - rest.len()..];
    }
    open(above.as_ref().unwrap_or(root), path, flags)
}

/// Opens `path` beneath `root` with `flags`, walking one component at a time
/// without following symlinks, or `None` if nothing is there.
#[cfg(target_os = "macos")]
fn open_in(root: &OwnedFd, path: &[u8], flags: i32) -> io::Result<Option<OwnedFd>> {
    let Some((above, last)) = resolve_parent(root, path)? else {
        return Ok(None);
    };
    let dir = above.as_ref().unwrap_or(root);
    match open_step(dir, &last, flags | libc::O_NOFOLLOW) {
        Ok(fd) => Ok(Some(fd)),
        Err(error) if is_absent(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Stats `path` beneath `root`, as itself if it is a symlink, or `None` if
/// nothing is there that a path with no symlink in it reaches.
#[cfg(target_os = "linux")]
fn stat_in(root: &OwnedFd, path: &[u8]) -> io::Result<Option<Stat>> {
    match open_in(root, path, O_PATH)? {
        Some(fd) => Ok(Some(fstat_fd(&fd)?)),
        None => Ok(None),
    }
}

#[cfg(target_os = "macos")]
fn stat_in(root: &OwnedFd, path: &[u8]) -> io::Result<Option<Stat>> {
    let Some((above, last)) = resolve_parent(root, path)? else {
        return Ok(None);
    };
    let dir = above.as_ref().unwrap_or(root);
    match stat_at(dir, &last) {
        Ok(stat) => Ok(Some(stat)),
        Err(error) if is_absent(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Looks up `path` beneath `root` without following symlinks: reads a
/// symlink's target, opens a regular file for reading without blocking, or
/// reports a directory, special file, or missing entry.
#[cfg(target_os = "linux")]
fn look_in(root: &OwnedFd, path: &[u8]) -> io::Result<Looked> {
    let Some(fd) = open_in(root, path, O_PATH)? else {
        return Ok(Looked::None);
    };
    let stat = fstat_fd(&fd)?;
    if stat.is_symlink() {
        return Ok(Looked::Symlink(readlink_at(&fd, c"")?));
    }
    if stat.is_dir() {
        return Ok(Looked::Dir);
    }
    if !stat.is_file() {
        return Ok(Looked::Special);
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
    Ok(Looked::File {
        mode: stat.mode(),
        file,
    })
}

#[cfg(target_os = "macos")]
fn look_in(root: &OwnedFd, path: &[u8]) -> io::Result<Looked> {
    let Some((above, last)) = resolve_parent(root, path)? else {
        return Ok(Looked::None);
    };
    let dir = above.as_ref().unwrap_or(root);
    let stat = match stat_at(dir, &last) {
        Ok(stat) => stat,
        Err(error) if is_absent(&error) => return Ok(Looked::None),
        Err(error) => return Err(error),
    };
    if stat.is_symlink() {
        return match readlink_at(dir, &last) {
            Ok(target) => Ok(Looked::Symlink(target)),
            Err(error) if is_absent(&error) => Ok(Looked::None),
            Err(error) => Err(error),
        };
    }
    if stat.is_dir() {
        return Ok(Looked::Dir);
    }
    if !stat.is_file() {
        return Ok(Looked::Special);
    }
    let file = match open_step(
        dir,
        &last,
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW,
    ) {
        Ok(fd) => File::from(fd),
        Err(error) if is_absent(&error) => return Ok(Looked::None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if metadata.is_dir() {
        return Ok(Looked::Dir);
    }
    if !metadata.is_file() {
        return Ok(Looked::Special);
    }
    Ok(Looked::File {
        mode: metadata.mode(),
        file,
    })
}

/// Opens `root` with no symlink on the way, returning `None` if it doesn't
/// exist.
#[cfg(target_os = "macos")]
fn open_root_no_symlinks(root: &Path) -> io::Result<Option<OwnedFd>> {
    let bytes = root.as_os_str().as_bytes();
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.contains(&0) {
        return Err(io::Error::other("path contains a NUL byte"));
    }
    let start = if bytes.starts_with(b"/") { c"/" } else { c"." };
    // SAFETY: `start` is a static C string; `openat` returns a new fd or -1.
    let fd = unsafe {
        libc::openat(
            libc::AT_FDCWD,
            start.as_ptr(),
            DIR_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new, and nothing else owns it.
    let mut dir = unsafe { OwnedFd::from_raw_fd(fd) };
    for part in bytes.split(|&byte| byte == b'/').filter(|p| !p.is_empty()) {
        if part == b"." {
            continue;
        }
        let name = CString::new(part).map_err(io::Error::other)?;
        let flags = DIR_SEARCH | libc::O_DIRECTORY | libc::O_NOFOLLOW;
        dir = match open_step(&dir, &name, flags) {
            Ok(next) => next,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                return Err(io::Error::other(
                    "the share's directory is now reached through a symlink",
                ));
            }
            Err(error) if error.raw_os_error() == Some(libc::ENOTDIR) => {
                if stat_at(&dir, &name).is_ok_and(|stat| stat.is_symlink()) {
                    return Err(io::Error::other(
                        "the share's directory is now reached through a symlink",
                    ));
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
    }
    Ok(Some(dir))
}

/// Why you can't see all that you have at a path.
#[derive(Clone, Copy, PartialEq)]
enum Closed {
    /// It is a directory that you can't list or search.
    Dir,
    /// It is in one, so there may be nothing there.
    Within,
}

impl Closed {
    fn why(self) -> &'static str {
        match self {
            Closed::Dir => "you have a directory there that you can't list or search",
            Closed::Within => "it is in a directory that you can't list or search",
        }
    }
}

/// What [`Host::beneath`] found at a path.
#[derive(Clone, Copy, PartialEq)]
enum Found {
    /// Anything but a directory.
    File,
    Dir,
    Closed(Closed),
}

/// What `looked` found, or `None` if you aren't allowed to look there.
fn allowed<T>(looked: io::Result<T>) -> io::Result<Option<T>> {
    match looked {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(None),
        looked => looked.map(Some),
    }
}

/// Your files in a share, each reached beneath the share's root and never
/// through a symlink.
#[derive(Default)]
struct Host {
    /// Opened with [`DIR_SEARCH`], because you may be able to search it and not
    /// list it.
    root: Option<OwnedFd>,
    /// How long the path of `root` is.
    len: usize,
    /// While `ap apply` changes your files, its journal.
    journal: Option<std::cell::RefCell<Journal>>,
    /// Each directory that [`Host::in_git`] looked at, and whether it is a
    /// `.git`. That holds while `ap apply` changes your files, because
    /// nothing it applies becomes one.
    git: std::cell::RefCell<BTreeMap<Vec<u8>, bool>>,
    /// Each directory that [`Host::on_vfat`] looked at, and whether what is
    /// made in it is on vfat.
    vfat: std::cell::RefCell<BTreeMap<Vec<u8>, bool>>,
}

impl Host {
    /// Your files beneath `root`, which is reached with no symlink on the
    /// way, as the run that recorded it found it.
    fn new(root: &Path) -> io::Result<Host> {
        let host = Host {
            len: root.as_os_str().len(),
            ..Host::default()
        };
        #[cfg(target_os = "linux")]
        let opened = {
            let name = CString::new(root.as_os_str().as_bytes()).map_err(io::Error::other)?;
            let flags = O_PATH | libc::O_DIRECTORY;
            match openat2(libc::AT_FDCWD, &name, flags, NO_SYMLINKS) {
                Ok(root) => Ok(Some(root)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) if error.raw_os_error() == Some(libc::ELOOP) => Err(io::Error::other(
                    "the share's directory is now reached through a symlink",
                )),
                Err(error) => Err(error),
            }
        };
        #[cfg(target_os = "macos")]
        let opened = open_root_no_symlinks(root);
        Ok(Host {
            root: opened?,
            ..host
        })
    }

    /// Opens `path` with `flags`, or `None` if you have nothing there, as
    /// [`open_in`] says.
    fn open(&self, path: &[u8], flags: i32) -> io::Result<Option<OwnedFd>> {
        match &self.root {
            Some(root) => open_in(root, path, flags),
            None => Ok(None),
        }
    }

    /// Whether `path`, where the agent wrote a file or symlink, is too long
    /// on your host, or in the share's pending directory, `dir`. A directory
    /// there must leave room for any name in it, so that what is beside a
    /// file that lands, or that stays pending, is never too long either.
    fn too_long(&self, dir: &Path, path: &[u8]) -> bool {
        let root = self.len.max(tree_file(dir, b"").as_os_str().len());
        root + 1 + split(path).0.len() + 1 + NAME_MAX >= PATH_MAX
    }

    /// What you have at `path`, as itself if it is a symlink.
    fn stat(&self, path: &[u8]) -> io::Result<Option<Stat>> {
        match &self.root {
            Some(root) => stat_in(root, path),
            None => Ok(None),
        }
    }

    /// Whether what is made in the directory `dir` is on vfat. The agent can
    /// have made the directory too, and then it lands on the filesystem of
    /// the nearest one of yours above it that opens.
    fn on_vfat(&self, dir: &[u8]) -> bool {
        let known = |dir| self.vfat.borrow().get(dir).copied();
        if let Some(vfat) = known(dir) {
            return vfat;
        }
        let mut above = dir;
        let vfat = loop {
            if let Some(vfat) = known(above) {
                break vfat;
            }
            match self.dir(above, DIR_SEARCH) {
                Ok(Some(yours)) => break on_vfat(yours.as_fd()),
                // Nothing lands in one that can't be opened.
                _ if above.is_empty() => break false,
                _ => {}
            }
            above = split(above).0;
        };
        self.vfat.borrow_mut().insert(dir.to_vec(), vfat);
        vfat
    }

    /// The name that an entry made at `path` counts as. On vfat, that is the
    /// protected name that it can open as, as in the share server.
    fn made_as<'a>(&self, path: &'a [u8]) -> &'a [u8] {
        let (dir, name) = split(path);
        // Only vfat pays for reading a name as vfat does.
        match self.on_vfat(dir).then(|| vfat_name(name)).flatten() {
            Some(opens) => opens.as_bytes(),
            None => name,
        }
    }

    /// Whether the entry at `path` is a `.git`, by a name that matches it
    /// folded, or that vfat could open as it if the entry is new, or by a
    /// second name, as [`Host::opens_git`] says.
    fn is_git(&self, path: &[u8]) -> io::Result<bool> {
        let (_, name) = split(path);
        if is_dot_git(name) || is_dot_git(self.made_as(path)) && self.stat(path)?.is_none() {
            return Ok(true);
        }
        self.opens_git(path)
    }

    /// Whether the entry you have at `path` is the `.git` in its directory,
    /// such as by a second name that your filesystem gives yours, as vfat
    /// gives it `GIT~1`. Both stay open while they are compared on Linux,
    /// because vfat can number a file anew once nothing holds it.
    fn opens_git(&self, path: &[u8]) -> io::Result<bool> {
        let (dir, name) = split(path);
        let Some(dir) = self.dir(dir, DIR_SEARCH)? else {
            return Ok(false);
        };
        #[cfg(target_os = "linux")]
        {
            let dir = Host {
                root: Some(dir),
                ..Host::default()
            };
            let Some(git) = dir.open(b".git", O_PATH)? else {
                return Ok(false);
            };
            let Some(entry) = dir.open(name, O_PATH)? else {
                return Ok(false);
            };
            let (yours, found) = (fstat_fd(&git)?, fstat_fd(&entry)?);
            Ok((yours.dev(), yours.ino()) == (found.dev(), found.ino()))
        }
        #[cfg(target_os = "macos")]
        {
            let Some(yours) = stat_in(&dir, b".git")? else {
                return Ok(false);
            };
            let Some(found) = stat_in(&dir, name)? else {
                return Ok(false);
            };
            Ok((yours.dev(), yours.ino()) == (found.dev(), found.ino()))
        }
    }

    /// Whether `path` is a `.git` or beneath one, as [`Host::is_git`] says.
    /// A name that says so needs no lookup, which you may not be allowed.
    fn in_git(&self, path: &[u8]) -> io::Result<bool> {
        if path.split(|&byte| byte == b'/').any(is_dot_git) {
            return Ok(true);
        }
        for dir in parents(path) {
            let known = self.git.borrow().get(dir).copied();
            let git = match known {
                Some(git) => git,
                None => {
                    let git = self.is_git(dir)?;
                    self.git.borrow_mut().insert(dir.to_vec(), git);
                    git
                }
            };
            if git {
                return Ok(true);
            }
        }
        self.is_git(path)
    }

    /// Your file at `path` now.
    fn yours(&self, path: &[u8]) -> io::Result<Yours> {
        let Some(root) = &self.root else {
            return Ok(Yours::None);
        };
        let Some(looked) = allowed(look_in(root, path))? else {
            // One in a directory you can't search fails here too.
            let now = self.stat(path)?;
            return Ok(now.map_or(Yours::None, |now| Yours::Unreadable(now.mode())));
        };
        Ok(match looked {
            Looked::None | Looked::Dir => Yours::None,
            Looked::Special => Yours::Special,
            Looked::Symlink(target) => Yours::Symlink(target),
            Looked::File { mode, file } => {
                let data = match branch::read_at_most(file) {
                    Ok(data) => Some(data),
                    Err(error) if error.kind() == io::ErrorKind::FileTooLarge => None,
                    Err(error) => return Err(error),
                };
                Yours::File { mode, data }
            }
        })
    }

    /// The names in your directory at `path`, in order.
    fn names(&self, path: &[u8]) -> io::Result<Vec<Vec<u8>>> {
        let Some(dir) = self.open(path, libc::O_RDONLY | libc::O_DIRECTORY)? else {
            return Ok(Vec::new());
        };
        Ok(crate::add::list(&File::from(dir))?
            .into_iter()
            .map(CString::into_bytes)
            .collect())
    }

    /// Calls `found` with each of your files and directories at or beneath
    /// `path`, and what it is. It goes on past what is [`Closed`].
    fn beneath(&self, path: &[u8], found: &mut dyn FnMut(Vec<u8>, Found)) -> io::Result<()> {
        let Some(stat) = allowed(self.stat(path))? else {
            found(path.to_vec(), Found::Closed(Closed::Within));
            return Ok(());
        };
        let Some(stat) = stat else {
            return Ok(());
        };
        if !stat.is_dir() {
            found(path.to_vec(), Found::File);
            return Ok(());
        }
        // Looking up `.` in it takes what looking up a name does.
        let searched = self.stat(&[path, b"/."].concat());
        let Some(names) = allowed(searched.and_then(|_| self.names(path)))? else {
            found(path.to_vec(), Found::Closed(Closed::Dir));
            return Ok(());
        };
        found(path.to_vec(), Found::Dir);
        for name in names {
            let mut inner = path.to_vec();
            join(&mut inner, &name);
            self.beneath(&inner, found)?;
        }
        Ok(())
    }

    /// Your directory at `path`, if a path with no symlink in it reaches
    /// one. It is opened with `access`: [`DIR_SEARCH`] is enough to change what
    /// it holds, and `O_RDONLY` is for its own mode, or to sync it.
    fn dir(&self, path: &[u8], access: i32) -> io::Result<Option<OwnedFd>> {
        let path = if path.is_empty() { b"." } else { path };
        self.open(path, access | libc::O_DIRECTORY)
    }

    /// Opens your directory at `path`, through no symlink, and makes each
    /// one that is missing on the way with the mode the agent gave it.
    fn make_dir(&self, records: &Records, path: &[u8]) -> io::Result<OwnedFd> {
        let root = (self.root.as_ref()).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let mut dir = root.try_clone()?;
        if path.is_empty() {
            return Ok(dir);
        }
        let flags = DIR_SEARCH | libc::O_DIRECTORY | libc::O_NOFOLLOW;
        let mut end = 0;
        for name in path.split(|&byte| byte == b'/') {
            end += name.len();
            let at = &path[..end];
            end += 1;
            let name = CString::new(name).map_err(io::Error::other)?;
            dir = match open_step(&dir, &name, flags) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // You can write in it until what goes in it is written,
                    // and [`Host::seal`] gives it the agent's mode.
                    let mode = match records.view(at) {
                        View::Agent(Entry::Dir { mode, .. }) => *mode | 0o700,
                        _ => 0o755,
                    };
                    // SAFETY: `name` is NUL-terminated, and outlives the call.
                    let made = unsafe {
                        libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), mode as libc::mode_t)
                    } == 0;
                    if !made {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::AlreadyExists {
                            return Err(error);
                        }
                    }
                    let opened = open_step(&dir, &name, flags)?;
                    if made {
                        self.touch(split(at).0);
                        self.note(at);
                    }
                    opened
                }
                // A symlink there is never followed, and says so.
                Err(error) if error.raw_os_error() == Some(libc::ENOTDIR) => {
                    return match stat_at(&dir, &name) {
                        Ok(stat) if stat.is_symlink() => {
                            Err(io::Error::from_raw_os_error(libc::ELOOP))
                        }
                        _ => Err(error),
                    };
                }
                opened => opened?,
            };
        }
        Ok(dir)
    }

    /// Removes your file at `path`, if a path with no symlink in it reaches
    /// one.
    fn remove(&self, path: &[u8]) -> io::Result<()> {
        let (parent, name) = split(path);
        let Some(dir) = self.dir(parent, DIR_SEARCH)? else {
            return Ok(());
        };
        self.touch(parent);
        match unlink(&dir, name, 0) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            removed => removed,
        }
    }

    /// Removes the copy at `temp` that a stopped `ap apply` left, if there
    /// is one. A journal names one for each file that landed too, where
    /// nothing is left.
    fn remove_temp(&self, temp: &[u8]) -> io::Result<()> {
        let removed = match self.stat(temp) {
            Ok(None) => Ok(()),
            Ok(Some(_)) => self.remove(temp),
            Err(error) => Err(error),
        };
        removed.map_err(|error| {
            let copy = chosen(bytes_path(temp).display());
            copy_left(io::Error::new(error.kind(), format!("{copy}: {error}")))
        })
    }

    /// Removes each of your directories in `going` that is empty, deepest
    /// first. One that isn't stays, holding files that weren't applied, such
    /// as git-ignored ones, or a directory that isn't in `going`.
    fn prune(&self, going: &BTreeSet<Vec<u8>>) {
        for path in going.iter().rev() {
            let (parent, name) = split(path);
            if let Ok(Some(dir)) = self.dir(parent, DIR_SEARCH)
                && unlink(&dir, name, libc::AT_REMOVEDIR).is_ok()
            {
                self.touch(parent);
                self.removed(going, path);
            }
        }
    }

    /// Whether your file at `path` is the same as the agent's, which is
    /// `entry`, with the contents of `from`, or `None` if you can't read
    /// yours. One of yours too large to read isn't, because `verdict` skips
    /// one of the agent's that large.
    fn same(&self, path: &[u8], entry: &Entry, from: &Path) -> io::Result<Option<bool>> {
        Ok(Some(match (self.yours(path)?, entry) {
            (Yours::Unreadable(_), _) => return Ok(None),
            (
                Yours::File {
                    mode: yours,
                    data: Some(data),
                },
                Entry::File { mode },
            ) => yours & 0o7777 == *mode && fs::read(from)? == data,
            (Yours::Symlink(yours), Entry::Symlink { target }) => yours == *target,
            _ => false,
        }))
    }

    /// Puts the agent's file or symlink at `path`, made at `temp` first,
    /// from the share's pending directory, `dir`, unless yours is known to be
    /// the same already, and says whether it did.
    fn write(&self, records: &Records, path: &[u8], temp: &[u8], dir: &Path) -> io::Result<bool> {
        let from = tree_file(dir, path);
        match records.view(path) {
            View::Agent(entry) if self.same(path, entry, &from)? == Some(true) => return Ok(false),
            View::Agent(Entry::File { mode }) => {
                self.write_file(records, path, temp, *mode, &from)?;
            }
            View::Agent(Entry::Symlink { target }) => {
                self.write_symlink(records, path, temp, target)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Puts the agent's file at `path`, with this mode and the contents of
    /// `from`, made at `temp` first. Its data is on disk before it takes
    /// your file's place, so a crash never leaves an empty file there, and
    /// its pending copy can go.
    fn write_file(
        &self,
        records: &Records,
        path: &[u8],
        temp: &[u8],
        mode: u32,
        from: &Path,
    ) -> io::Result<()> {
        let mut source = File::open(from)?;
        self.replace(records, path, temp, |dir, temp| {
            let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
            // SAFETY: `temp` is NUL-terminated, and outlives the call,
            // which returns a new descriptor or -1.
            let fd = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    temp.as_ptr(),
                    flags | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the descriptor is new, and nothing else owns it.
            let mut file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
            io::copy(&mut source, &mut file)?;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
            file.sync_all()
        })
    }

    /// Puts the agent's symlink at `path`, made at `temp` first.
    fn write_symlink(
        &self,
        records: &Records,
        path: &[u8],
        temp: &[u8],
        target: &[u8],
    ) -> io::Result<()> {
        let target = CString::new(target).map_err(io::Error::other)?;
        self.replace(records, path, temp, |dir, temp| {
            // SAFETY: both names are NUL-terminated, and outlive the call.
            match unsafe { libc::symlinkat(target.as_ptr(), dir.as_raw_fd(), temp.as_ptr()) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        })
    }

    /// Puts what `make` makes at `temp`, beside `path`, in its place, in
    /// one rename, so whatever happens, your file at `path` is either as it
    /// was or the agent's. A directory you made there since stays, and the
    /// rename fails.
    fn replace(
        &self,
        records: &Records,
        path: &[u8],
        temp: &[u8],
        make: impl FnOnce(&OwnedFd, &CStr) -> io::Result<()>,
    ) -> io::Result<()> {
        let (parent, name) = split(path);
        let dir = self.make_dir(records, parent)?;
        let name = CString::new(name).map_err(io::Error::other)?;
        let temp = CString::new(split(temp).1).map_err(io::Error::other)?;
        self.touch(parent);
        let made = make(&dir, &temp).and_then(|()| {
            // SAFETY: both names are NUL-terminated, and outlive the call.
            match unsafe {
                libc::renameat(
                    dir.as_raw_fd(),
                    temp.as_ptr(),
                    dir.as_raw_fd(),
                    name.as_ptr(),
                )
            } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        });
        if made.is_err() {
            let _ = unlink(&dir, temp.as_bytes(), 0);
        }
        made
    }

    /// Has [`Host::sync`] sync your directory at `path`, where `ap apply`
    /// changes something.
    fn touch(&self, path: &[u8]) {
        if let Some(journal) = &self.journal {
            journal.borrow_mut().dirs.insert(path.to_vec());
        }
    }

    /// Syncs each directory of yours in `dirs`, so that a crash can't undo
    /// what `ap apply` changed there. One that is gone went with a change to
    /// the directory above it. On macOS, `O_SEARCH` opens an unlistable
    /// directory and accepts `F_FULLFSYNC`/`fsync` directly (unlike `libc::sync`,
    /// which returns before flushing); on Linux, an unlistable directory can't
    /// be opened with `O_RDONLY`, so every filesystem is synced.
    fn sync(&self, dirs: &BTreeSet<Vec<u8>>) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        let access = libc::O_RDONLY;
        #[cfg(target_os = "macos")]
        let access = DIR_SEARCH;
        let mut unlisted = false;
        for path in dirs {
            match self.dir(path, access) {
                Ok(Some(dir)) => sync(&File::from(dir))?,
                Ok(None) => {}
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => unlisted = true,
                Err(error) => return Err(error),
            }
        }
        if unlisted {
            // SAFETY: `sync` takes nothing, and can't fail.
            unsafe { libc::sync() };
        }
        Ok(())
    }

    /// Adds what you have at `path` now, or that you have nothing there,
    /// to the journal, as `ap apply` changes it.
    fn note(&self, path: &[u8]) {
        if let Some(journal) = &self.journal
            && let Ok(now) = self.stat(path)
        {
            journal
                .borrow_mut()
                .add(path, now.as_ref().map(Base::of).as_ref());
        }
    }

    /// Once `ap apply` removes what you had at `path`, adds to the journal
    /// that nothing is left there, and what is left at the directory above
    /// it, for each that is one of `going`, so that a later one doesn't take
    /// it for your change. What you put at `path` since is your change.
    fn removed(&self, going: &BTreeSet<Vec<u8>>, path: &[u8]) {
        if going.contains(path)
            && let Some(journal) = &self.journal
        {
            journal.borrow_mut().add(path, None);
        }
        let parent = split(path).0;
        if going.contains(parent) {
            self.note(parent);
        }
    }

    /// Gives each directory that `ap apply` made, by its journal, the mode
    /// the agent gave it, deepest first, once nothing beneath it stays
    /// pending. Until then it stays one you can write in.
    fn seal(
        &self,
        records: &Records,
        landed: &BTreeMap<Vec<u8>, Option<Base>>,
        kept: &BTreeMap<Vec<u8>, Option<Base>>,
    ) {
        for path in records.entries.keys().rev() {
            let View::Agent(Entry::Dir { mode, .. }) = records.view(path) else {
                continue;
            };
            let made = |stat: &Stat| matches!(landed.get(path), Some(Some(base)) if base.ino == stat.ino());
            if kept.keys().any(|other| beneath(other, path))
                || !matches!(self.stat(path), Ok(Some(m)) if m.is_dir() && made(&m))
            {
                continue;
            }
            if let Ok(Some(dir)) = self.dir(path, libc::O_RDONLY) {
                let dir = File::from(dir);
                let _ = (dir.set_permissions(fs::Permissions::from_mode(*mode)))
                    .and_then(|()| sync(&dir));
            }
        }
    }
}

/// The journal of what an `ap apply` changed, which it adds to.
struct Journal {
    file: File,
    /// How much of the file holds whole records.
    len: u64,
    /// Each directory of yours where this `ap apply` made, replaced, or
    /// removed something.
    dirs: BTreeSet<Vec<u8>>,
    /// What [`Journal::add`] was given, by its path, even what it couldn't
    /// write.
    bases: BTreeMap<Vec<u8>, Option<Base>>,
}

impl Journal {
    /// Opens the journal at `path`, without the part of a record that an
    /// `ap apply` stopped while it wrote.
    fn open(path: &Path) -> io::Result<Journal> {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        let mut text = Vec::new();
        io::Read::read_to_end(&mut file, &mut text)?;
        let len = text
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |at| at + 1);
        file.set_len(len as u64)?;
        Ok(Journal {
            file,
            len: len as u64,
            dirs: BTreeSet::new(),
            bases: BTreeMap::new(),
        })
    }

    /// Adds a record that your file at `path` is `base`, or that you have
    /// nothing there. A record it can't write whole is left out of the file,
    /// which only costs a later `ap apply` the file's exemption if this one
    /// is stopped.
    fn add(&mut self, path: &[u8], base: Option<&Base>) {
        self.bases.insert(path.to_vec(), base.copied());
        let mut out = Vec::new();
        base_record(&mut out, path, base);
        let _ = self.append(&out);
    }

    /// Adds a record of each of `paths`, where `ap apply` is about to write
    /// the agent's file, with a new name beside it to make that file at,
    /// and returns the names, in order. The records are on disk before
    /// anything changes, so that after a crash the next `ap apply` knows
    /// what this one landed, and it or [`discard`] removes what is left at
    /// a new name.
    fn temps<'a>(
        &mut self,
        paths: impl Iterator<Item = &'a Vec<u8>>,
    ) -> io::Result<BTreeMap<&'a [u8], Vec<u8>>> {
        let mut temps = BTreeMap::new();
        let mut out = Vec::new();
        for path in paths {
            let mut temp = split(path).0.to_vec();
            let name = format!(".ap-{}", store::random_name()?);
            join(&mut temp, name.as_bytes());
            temp_record(&mut out, path, &temp);
            temps.insert(path.as_slice(), temp);
        }
        if !temps.is_empty() {
            self.append(&out)?;
            self.file.sync_all()?;
        }
        Ok(temps)
    }

    /// Adds `out`, whole records, or nothing.
    fn append(&mut self, out: &[u8]) -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        match self.file.write_all_at(out, self.len) {
            Ok(()) => {
                self.len += out.len() as u64;
                Ok(())
            }
            Err(error) => {
                let _ = self.file.set_len(self.len);
                Err(error)
            }
        }
    }
}

/// Says that `error` keeps a copy that a stopped `ap apply` left.
fn copy_left(error: io::Error) -> io::Error {
    let why = format!("can't remove the copy a killed `ap apply` left: {error}");
    io::Error::new(error.kind(), why)
}

/// Removes `name` from the directory `dir`, as `unlinkat` does with `flags`.
fn unlink(dir: &OwnedFd, name: &[u8], flags: i32) -> io::Result<()> {
    let name = CString::new(name).map_err(io::Error::other)?;
    // SAFETY: `name` is NUL-terminated, and outlives the call.
    match unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Syncs your file or directory `file`, on a filesystem that can. One that
/// can't sync a directory says that the call is invalid.
fn sync(file: &File) -> io::Result<()> {
    match file.sync_all() {
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        synced => synced,
    }
}

/// Syncs the file or directory at `path` beneath `root`, if there is one, as
/// [`open_in`] finds it. It never waits for a FIFO there to be written.
fn sync_in(root: &OwnedFd, path: &[u8]) -> io::Result<()> {
    let path = if path.is_empty() { b"." } else { path };
    match open_in(root, path, libc::O_RDONLY | libc::O_NONBLOCK)? {
        Some(file) => sync(&File::from(file)),
        None => Ok(()),
    }
}

/// The directory above `path`, `""` for the share's root, and its name.
fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(at) => (&path[..at], &path[at + 1..]),
        None => (b"", path),
    }
}

/// Whether `path`, beneath a repository, is its `.git` or beneath it.
fn in_git(path: &[u8]) -> bool {
    path == b".git" || beneath(path, b".git")
}

/// The agent's file at `path` in a share's pending directory, `dir`.
fn tree_file(dir: &Path, path: &[u8]) -> PathBuf {
    dir.join("tree").join(bytes_path(path))
}

fn bytes_path(path: &[u8]) -> &Path {
    Path::new(std::ffi::OsStr::from_bytes(path))
}

/// Your file at a path.
enum Yours {
    /// Nothing, or a directory, which no diff shows.
    None,
    File {
        mode: u32,
        /// `None` for one larger than `MAX_OBJECT`, which is never read.
        data: Option<Vec<u8>>,
    },
    /// A file you can't read, with this mode.
    Unreadable(u32),
    Symlink(Vec<u8>),
    /// A FIFO, a socket, or a device.
    Special,
}

/// The agent's file at a path.
enum Theirs {
    None,
    File { mode: u32, data: Vec<u8> },
    Symlink(Vec<u8>),
}

/// A file's mode as a git diff's header gives it: executable by you or
/// not.
fn git_mode(mode: u32) -> u32 {
    match mode & 0o100 {
        0 => REGULAR,
        _ => EXECUTABLE,
    }
}

/// In a share's pending directory, the share server's record of changes,
/// and the journal of what an `ap apply` changed, until it rewrites the
/// records: a `TEMP` record of each file it is about to land, and of the
/// path beside it where it makes the agent's before it renames it, then a
/// `BASE` record of each of your files once it landed it, and of what it
/// left of your directory each time it emptied it, or removed it. Only the
/// `TEMP` records are sure to be on disk after a crash.
const RECORDS: &str = "records";
const LANDED: &str = "landed";
/// An empty file there, which says that the share is of one file.
const FILE: &str = "file";

/// One copy-on-write share of a run, as `ap diff` reads it.
pub struct Share<'a> {
    /// The share's directory on your host, or the file it shares.
    pub root: &'a Path,
    /// The directory that keeps its changes.
    pub dir: &'a Path,
}

/// Holds the end of what `ap diff` prints to `out`, so that a diff of no more
/// than [`HELD`] prints whole, once every share is read, or not at all. A
/// longer one prints as it grows, so that it never takes more memory.
pub struct Held<'a> {
    out: &'a mut dyn Write,
    text: Vec<u8>,
    /// How many times it has printed.
    prints: usize,
}

impl<'a> Held<'a> {
    pub fn new(out: &'a mut dyn Write) -> Held<'a> {
        Held {
            out,
            text: Vec::new(),
            prints: 0,
        }
    }

    /// Whether any of the diff is out.
    pub fn printed(&self) -> bool {
        self.prints > 0
    }

    /// The end of the diff so far, for [`Held::rewind`].
    fn mark(&self) -> (usize, usize) {
        (self.prints, self.text.len())
    }

    /// Forgets what was written since `mark`, or returns whether it is too
    /// late, because some of it is out.
    fn rewind(&mut self, (prints, len): (usize, usize)) -> bool {
        let held = prints == self.prints;
        if held {
            self.text.truncate(len);
        }
        held
    }

    /// Prints what it holds.
    fn print(&mut self) -> io::Result<()> {
        self.prints += 1;
        self.out.write_all(&self.text)?;
        self.text.clear();
        Ok(())
    }
}

impl Write for Held<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.text.len() + bytes.len() > HELD {
            self.print()?;
        }
        match bytes.len() > HELD {
            true => self.out.write_all(bytes)?,
            false => self.text.extend(bytes),
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.print()?;
        self.out.flush()
    }
}

/// What of a share's changes `ap diff` has written, which it doesn't write
/// again when it reads the share again.
#[derive(Default)]
struct Shown {
    /// Whether the lines that come before the first change are written.
    title: bool,
    paths: BTreeSet<Vec<u8>>,
}

/// Says in `dir`, the pending directory of a share, that the share is of
/// one file, whatever your host has at its path later.
pub fn mark_file(dir: &Path) -> io::Result<()> {
    File::create_new(dir.join(FILE)).map(drop)
}

impl Share<'_> {
    /// The directory on your host that the records' paths are beneath, and
    /// whether the share is of one file in it, which is then its root.
    /// Nothing else in that directory is in the share.
    fn directory(&self) -> io::Result<(&Path, bool)> {
        match self.root.parent() {
            Some(directory) if self.dir.join(FILE).try_exists()? => Ok((directory, true)),
            _ => Ok((self.root, false)),
        }
    }

    /// Writes the changes the agent made to this share, as `ap diff` prints
    /// them, and returns how many git-ignored files it left out. If there
    /// are any, `title` comes first, and then, for a share whose root holds
    /// a `.git` directory, how many commits the branch of `run` would carry,
    /// or why they can't be counted. `agent` is the run's, if it has a
    /// record.
    ///
    /// While the run is active, the agent can move a file between reading
    /// the records and reading the file, so it reads the share again. It
    /// starts over, unless some of the share is out already. Then it goes on
    /// with what isn't.
    pub fn diff(
        &self,
        out: &mut Held,
        title: &[u8],
        agent: Option<&str>,
        run: &str,
    ) -> io::Result<usize> {
        let mark = out.mark();
        let mut shown = Shown::default();
        again(PATIENCE, || {
            if out.rewind(mark) {
                shown = Shown::default();
            }
            self.attempt(out, &mut shown, title, agent, run)
        })
    }

    /// What the file `name` in the share's pending directory holds, or
    /// nothing if it is missing.
    fn text(&self, name: &str) -> io::Result<Vec<u8>> {
        match fs::read(self.dir.join(name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            read => read,
        }
    }

    /// The share's records, as much of them as counts by its tree.
    fn read(&self) -> io::Result<Records> {
        Records::read(&self.counted()?).map_err(io::Error::other)
    }

    /// The text of those records.
    fn counted(&self) -> io::Result<Vec<u8>> {
        let mut text = self.text(RECORDS)?;
        text.truncate(records::counted_in(&text, &self.dir.join("tree"))?);
        Ok(text)
    }

    /// What `ignore` says of each file in `records` once it holds all of
    /// your `.gitignore` files, from only those above such a file, because
    /// your share can be far larger than what the agent wrote. One that can't
    /// be read leaves out nothing.
    fn ignore_above(&self, records: &Records) -> io::Result<Gitignore> {
        let mut ignore = Gitignore::default();
        let (directory, false) = self.directory()? else {
            return Ok(ignore);
        };
        let files = (records.entries.iter())
            .filter(|(path, entry)| matches!(entry, Entry::File { .. }) && !in_git(path));
        let dirs: BTreeSet<&[u8]> = files
            .flat_map(|(path, _)| parents(path).chain([&b""[..]]))
            .collect();
        let host = Host::new(directory)?;
        for dir in dirs {
            let mut file = dir.to_vec();
            join(&mut file, b".gitignore");
            if !ignore.is_ignored(bytes_path(dir), true)
                && let Ok(Yours::File {
                    data: Some(content),
                    ..
                }) = host.yours(&file)
            {
                ignore.add(bytes_path(dir), &content);
            }
        }
        Ok(ignore)
    }

    /// Syncs [`Records::copies`], before `ap apply` changes anything. The end
    /// of the run did too, unless `ap run` was killed, so this is quick with
    /// no threads, which would each take from the memory `ap apply` may use.
    fn sync_copies(&self, records: &Records, ignore: &Gitignore) -> io::Result<()> {
        match open_dir(&self.dir.join("tree"))? {
            Some(tree) => (records.copies(ignore).iter()).try_for_each(|path| sync_in(&tree, path)),
            None => Ok(()),
        }
    }

    /// The share's journal, whose bases are what an `ap apply` left at each
    /// path it changed, by the path's last record. A power loss can garble a
    /// record that was never synced, so one that can't be read is left out,
    /// and hides no other.
    fn landed(&self) -> io::Result<Records> {
        let mut landed = Records::default();
        let text = self.text(LANDED)?;
        let lines = text.split_inclusive(|&byte| byte == b'\n');
        for mut record in lines.filter_map(|line| Records::read(line).ok()) {
            landed.bases.append(&mut record.bases);
            for (path, temps) in record.temps {
                landed.temps.entry(path).or_default().extend(temps);
            }
        }
        Ok(landed)
    }

    /// Writes the share's changes that aren't in `shown`, as [`Share::diff`]
    /// says, or returns why they couldn't be read this time: a file its
    /// records name was gone. Git moves each object and ref into place
    /// whole, so history it can't read now is no better a moment later.
    fn attempt(
        &self,
        out: &mut Held,
        shown: &mut Shown,
        title: &[u8],
        agent: Option<&str>,
        run: &str,
    ) -> io::Result<Result<usize, String>> {
        let (directory, one_file) = self.directory()?;
        let host = Host::new(directory)?;
        let repository = !one_file && host.stat(b".git")?.is_some_and(|m| m.is_dir());
        let (records, head) = match repository {
            true => {
                let (records, head) = self.read_with_head()?;
                (records, Some(head))
            }
            false => (self.read()?, None),
        };
        let landed = self.landed()?;
        let ignore = match host.stat(b".")? {
            Some(metadata) if metadata.is_dir() && !one_file => records.gitignore(directory)?,
            _ => Gitignore::default(),
        };
        // History that can't be read is said once, on the first line.
        let (commits, replacing) = match head {
            Some(Ok(head)) => {
                let mut commits = or_why(self.commits(&records, head))?;
                let replacing = or_why(self.replacing(&records, &ignore, head))?;
                let replacing = replacing.unwrap_or_else(|why| {
                    if commits.is_ok() {
                        commits = Err(why);
                    }
                    Replacing::default()
                });
                (Some(commits), Some(replacing))
            }
            Some(Err(why)) => (Some(Err(why)), Some(Replacing::default())),
            None => (None, None),
        };
        if let Some(commits) = &commits
            && !shown.title
        {
            let agent = agent.ok_or_else(|| {
                io::Error::other("the run has no record, so its branch would have no name")
            })?;
            out.write_all(title)?;
            out.write_all(commits_line(agent, run, commits).as_bytes())?;
            shown.title = true;
        }
        let mut ignored = 0;
        let bare;
        let landing = match &replacing {
            Some(replacing) => Landing::Branch(replacing),
            None => {
                bare = Bare::new(directory, &host, &records);
                Landing::Files(&bare, &landed)
            }
        };
        // A git-ignored file its `HEAD` holds stays where the agent changed
        // it, so it is counted, whether you have it or not.
        let Changed {
            mut paths, closed, ..
        } = changed(&records, &landed, &host)?;
        if let Some(replacing) = &replacing {
            paths.extend(replacing.stays(&records));
        }
        for path in paths {
            if shown.paths.contains(&path) {
                continue;
            }
            let mut lines = Vec::new();
            let mut texts = None;
            let closed = closed.get(&path).copied();
            match verdict(&records, &host, &ignore, landing, self.dir, &path, closed)? {
                Verdict::History | Verdict::Landed => {}
                Verdict::Ignored => ignored += 1,
                Verdict::Skipped { why, .. } => line(&mut lines, "skipped", &path, &why),
                Verdict::Change => {
                    let theirs = match self.theirs(&records, &path)? {
                        Ok(theirs) => theirs,
                        Err(why) => return Ok(Err(why)),
                    };
                    let yours = match closed {
                        Some(closed) => {
                            line(&mut lines, "unreadable", &path, closed.why());
                            Yours::None
                        }
                        None => host.yours(&path)?,
                    };
                    texts = render(&mut lines, &path, yours, theirs);
                }
            }
            if lines.is_empty() {
                continue;
            }
            if !shown.title {
                out.write_all(title)?;
                shown.title = true;
            }
            out.write_all(&lines)?;
            if let Some((old, new)) = texts {
                unified::write_hunks(out, &old, &new)?;
            }
            shown.paths.insert(path);
        }
        Ok(Ok(ignored))
    }

    /// The agent's file at `path`, or why it couldn't be read this time.
    fn theirs(&self, records: &Records, path: &[u8]) -> io::Result<Result<Theirs, String>> {
        Ok(Ok(match records.view(path) {
            View::Agent(Entry::File { mode }) => {
                let file = File::open(tree_file(self.dir, path));
                match file.and_then(branch::read_at_most) {
                    Ok(data) => Theirs::File { mode: *mode, data },
                    // The agent moved, replaced, or grew it since.
                    Err(error)
                        if matches!(
                            error.raw_os_error(),
                            Some(libc::ENOENT | libc::EISDIR | libc::ENOTDIR)
                        ) || error.kind() == io::ErrorKind::FileTooLarge =>
                    {
                        return Ok(Err(KEPT_CHANGING.to_owned()));
                    }
                    Err(error) => return Err(error),
                }
            }
            View::Agent(Entry::Symlink { target }) => Theirs::Symlink(target.clone()),
            _ => Theirs::None,
        }))
    }

    /// Whether the share's root on your host holds a `.git` directory, so
    /// that its changes come back as a branch.
    pub fn is_repository(&self) -> io::Result<bool> {
        let (directory, one_file) = self.directory()?;
        Ok(!one_file && (Host::new(directory)?.stat(b".git")?).is_some_and(|m| m.is_dir()))
    }

    /// Applies the agent's changes to your files in this share, which holds
    /// no repository, while the run isn't active. Then its records keep
    /// only the files it couldn't apply. Each file is written beside its
    /// target and renamed into place, so your file is either as it was or
    /// the agent's.
    pub fn apply(&self) -> io::Result<Applied> {
        let records = self.read()?;
        let mut landed = self.landed()?;
        let (directory, one_file) = self.directory()?;
        let host = Host::new(directory)?;
        if host.root.is_none() {
            return Err(io::Error::other("the share's directory is gone"));
        }
        // What one stopped before it renamed the agent's file into place
        // left beside yours, which goes before anything looks at yours. The
        // journal goes on naming one that can't be removed.
        let stopped = self.dir.join(LANDED).try_exists()?;
        let mut left = Vec::new();
        let mut stuck = BTreeMap::new();
        for (path, temps) in &landed.temps {
            for temp in temps {
                if let Err(error) = host.remove_temp(temp) {
                    left.push((path.as_slice(), temp.as_slice()));
                    stuck.insert(path, error);
                }
            }
        }
        let ignore = match one_file {
            true => Gitignore::default(),
            false => records.gitignore(directory)?,
        };
        let mut applied = Applied {
            text: Vec::new(),
            ignored: 0,
            pending: 0,
        };
        // Each line of the report by its path, so they print in order.
        let mut report = BTreeMap::new();
        // Each path that stays pending, and the `BASE` record it keeps.
        let mut kept = BTreeMap::new();
        let mut changes = Vec::new();
        let bare = Bare::new(directory, &host, &records);
        let Changed {
            paths,
            dirs,
            closed,
        } = changed(&records, &landed, &host)?;
        // Each directory of yours that goes once it is empty. These are
        // chosen before anything changes, because removing a file in one
        // changes it. Nothing is ever applied under `.git` or in a bare
        // repository, and that includes removing a repository's empty
        // directories. One that can't be looked up stays.
        let goes = |dir: &Vec<u8>| {
            !bare.git
                && matches!(host.in_git(dir), Ok(false))
                && matches!(bare.holds(&host, dir), Ok(false))
                && matches!(
                    changed_on_your_side(&records, &landed.bases, &host, dir),
                    Ok(false)
                )
        };
        let going: BTreeSet<_> = dirs.into_iter().filter(goes).collect();
        // Why each file that can't be applied stays pending. One whose copy
        // couldn't be removed does, whatever becomes of it, because nothing
        // would name the copy otherwise.
        let mut failed = BTreeMap::new();
        for path in paths {
            if let Some(error) = stuck.remove(&path) {
                failed.insert(path, error);
                continue;
            }
            let landing = Landing::Files(&bare, &landed);
            let closed = closed.get(&path).copied();
            match verdict(&records, &host, &ignore, landing, self.dir, &path, closed)? {
                Verdict::History | Verdict::Landed => {}
                Verdict::Ignored => applied.ignored += 1,
                Verdict::Skipped { why, pending } => {
                    let mut out = Vec::new();
                    line(&mut out, "skipped", &path, &why);
                    if pending {
                        // As an earlier `ap apply` last left it, or as it
                        // was before the agent first changed it. One you put
                        // there since has no record, so you had no file
                        // there before.
                        let base = last_base(&records, &landed.bases, &path).copied().flatten();
                        kept.insert(path.clone(), base);
                    }
                    report.insert(path, out);
                }
                Verdict::Change => changes.push(path),
            }
        }
        // Each file and directory this lands, as it lands it, and what is
        // left of your directory each time it empties or removes it, so that
        // one stopped before it rewrites the records doesn't find them
        // changed on your side.
        let mut host = host;
        // After a power loss, the next `ap apply` compares what landed with
        // the agent's files, so they are on disk before the journal is.
        self.sync_copies(&records, &ignore)?;
        let mut journal = Journal::open(&self.dir.join(LANDED))?;
        let temps = journal.temps(changes.iter().filter(|path| records.written(path)))?;
        if !temps.is_empty() {
            File::open(self.dir)?.sync_all()?;
        }
        host.journal = Some(journal.into());
        // From here on, a failure keeps its one file pending, and nothing
        // stops the rest, so the records always say what stays.
        // Your files the agent's go in place of, deepest first.
        for path in changes.iter().rev() {
            if records.written(path) {
                continue;
            }
            match host.remove(path) {
                Ok(()) => host.removed(&going, path),
                Err(error) => {
                    failed.insert(path.clone(), error);
                }
            }
        }
        host.prune(&going);
        // Nothing else is written here. A directory of the agent's is made
        // only to hold what lands in it, as that lands.
        for (&path, temp) in &temps {
            let landed = match bare.holds_now(&host, path) {
                Ok(true) => {
                    let mut out = Vec::new();
                    line(&mut out, "skipped", path, IN_BARE);
                    report.insert(path.to_vec(), out);
                    continue;
                }
                Ok(false) => host.write(&records, path, temp, self.dir),
                Err(error) => Err(error),
            };
            match landed {
                Ok(true) => host.note(path),
                Ok(false) => {}
                Err(error) => {
                    // What stopped the write can keep its copy there too.
                    if host.remove_temp(temp).is_err() {
                        left.push((path, temp));
                    }
                    failed.insert(path.to_vec(), error);
                }
            }
        }
        let mut dirs = BTreeSet::new();
        if let Some(journal) = host.journal.take() {
            let journal = journal.into_inner();
            dirs = journal.dirs;
            landed.bases.extend(journal.bases);
        }
        for (path, error) in failed {
            let why = match error.raw_os_error() {
                Some(libc::ELOOP) => "a directory on its way is a symlink on your side".to_owned(),
                _ => error.to_string(),
            };
            let mut out = Vec::new();
            line(&mut out, "failed", &path, &why);
            report.insert(path.clone(), out);
            // A later `ap apply` can try again, unless what you have there
            // isn't what this one left, such as a directory you just made.
            let base = last_base(&records, &landed.bases, &path).copied().flatten();
            kept.insert(path, base);
        }
        // One that was stopped may have synced nothing that it changed, and
        // its journal doesn't say what it deleted.
        if stopped {
            let written = landed.bases.keys().chain(landed.temps.keys());
            let changed = written.chain(&records.deleted);
            dirs.extend(changed.map(|path| split(path).0.to_vec()));
        }
        host.sync(&dirs)?;
        host.seal(&records, &landed.bases, &kept);
        applied.text = report.into_values().flatten().collect();
        applied.pending = kept.len();
        self.keep(&records, &landed.bases, &kept, &left)?;
        Ok(applied)
    }

    /// Removes what an `ap apply` stopped before it renamed the agent's file
    /// into place left beside yours, and syncs that, because nothing names
    /// it once the journal is gone. It looks at your files only if a record
    /// names such a copy, and says so if it can't remove one. One that is
    /// gone is synced too, because what removed it may have been killed
    /// before it synced that.
    fn remove_temps(&self) -> io::Result<()> {
        let temps = self.landed()?.temps;
        if temps.is_empty() {
            return Ok(());
        }
        let host = Host::new(self.directory()?.0).map_err(copy_left)?;
        let mut dirs = BTreeSet::new();
        for temp in temps.values().flatten() {
            host.remove_temp(temp)?;
            dirs.insert(split(temp).0.to_vec());
        }
        host.sync(&dirs).map_err(copy_left)
    }

    /// Rewrites the share's records to hold only the paths in `kept`, each
    /// with the `BASE` record given, and removes the rest of the tree. Its
    /// journal goes on naming each copy in `left`, beside the path it is
    /// of. What landed must be on disk first, renames and all, because the
    /// records can reach the disk without it.
    fn keep(
        &self,
        records: &Records,
        landed: &BTreeMap<Vec<u8>, Option<Base>>,
        kept: &BTreeMap<Vec<u8>, Option<Base>>,
        left: &[(&[u8], &[u8])],
    ) -> io::Result<()> {
        let mut out = Vec::new();
        let mut files = BTreeSet::new();
        let mut dirs = BTreeSet::new();
        for (path, base) in kept {
            // The directories the agent made above it, so that a later
            // `ap apply` makes them as the agent did. One that stays pending
            // itself has its own record.
            for dir in parents(path) {
                if let View::Agent(Entry::Dir { mode, .. }) = records.view(dir)
                    && !kept.contains_key(dir)
                    && dirs.insert(dir)
                {
                    if let Some(base) = records.bases.get(dir) {
                        base_record(&mut out, dir, base.as_ref());
                    }
                    let entry = Entry::Dir {
                        mode: *mode,
                        opaque: false,
                    };
                    entry_record(&mut out, dir, &entry);
                }
            }
            base_record(&mut out, path, base.as_ref());
            let mut entry = match records.view(path) {
                View::Agent(entry) => entry.clone(),
                _ => Entry::Deleted,
            };
            // It goes on hiding what you have in it, though the directory
            // above it that hid that may not stay.
            if let Entry::Dir { opaque, .. } = &mut entry {
                *opaque |= records.above(path) == Above::Opaque;
            }
            if let Entry::File { .. } = entry {
                files.insert(path.clone());
            }
            entry_record(&mut out, path, &entry);
        }
        // What you had beneath each one that stays, as this left it, so that
        // a later `ap apply` doesn't take it for something you added since.
        for path in records.bases.keys() {
            if !kept.contains_key(path)
                && !dirs.contains(path.as_slice())
                && parents(path).any(|parent| kept.contains_key(parent))
                && let Some(base) = last_base(records, landed, path)
            {
                base_record(&mut out, path, base.as_ref());
            }
        }
        self.replace(RECORDS, &out)?;
        // The journal keeps only the directories it made above what stays,
        // so a later `ap apply` gives them the agent's mode, and the copies
        // it couldn't remove, so a later one does.
        let mut journal = Vec::new();
        for dir in dirs {
            if let Some(Some(base)) = landed.get(dir) {
                base_record(&mut journal, dir, Some(base));
            }
        }
        for (path, temp) in left.iter().filter(|(path, _)| kept.contains_key(*path)) {
            temp_record(&mut journal, path, temp);
        }
        match journal.is_empty() {
            true => match fs::remove_file(self.dir.join(LANDED)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            },
            false => self.replace(LANDED, &journal)?,
        }
        match prune_tree(&self.dir.join("tree"), b"", &files) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

impl Share<'_> {
    /// Replaces the file `name` in the share's pending directory with one
    /// that holds `text`, which is on disk once this returns.
    fn replace(&self, name: &str, text: &[u8]) -> io::Result<()> {
        let new = self.dir.join(format!("{name}.new"));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&new)?;
        file.write_all(text)?;
        file.sync_all()?;
        fs::rename(&new, self.dir.join(name))?;
        File::open(self.dir)?.sync_all()
    }
}

/// Syncs the files that the agent left in the pending changes of the run
/// `name`, which has ended, so that a power loss can't empty one that a
/// later `ap apply` lands. The share server syncs only what its records
/// need, and what the agent syncs.
pub fn sync_run(runs: &store::Runs, name: &str) -> io::Result<()> {
    for share in runs.pending_shares(name)? {
        let share = Share {
            root: &share.root,
            dir: &share.dir,
        };
        let records = share.read()?;
        let Some(tree) = &open_dir(&share.dir.join("tree"))? else {
            continue;
        };
        let copies =
            Vec::from_iter(records.copies(&share.ignore_above(&records).unwrap_or_default()));
        thread::scope(|scope| {
            let sync = |copies: &[&[u8]]| copies.iter().try_for_each(|path| sync_in(tree, path));
            let syncing = (copies.chunks(copies.len().div_ceil(SYNCS).max(1)))
                .map(|copies| thread::Builder::new().spawn_scoped(scope, move || sync(copies)))
                .collect::<io::Result<Vec<_>>>()?;
            (syncing.into_iter()).try_for_each(|syncing| {
                (syncing.join()).unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
        })?;
    }
    Ok(())
}

/// Throws away the pending changes of the run `name`, which isn't active,
/// with what an `ap apply` of it that was stopped left beside your files.
/// That goes first, so the changes stay if it can't be removed.
pub fn discard(runs: &store::Runs, name: &str) -> io::Result<()> {
    for share in runs.pending_shares(name)? {
        Share {
            root: &share.root,
            dir: &share.dir,
        }
        .remove_temps()
        .map_err(|error| {
            let root = chosen(share.root.display());
            io::Error::new(error.kind(), format!("{root}: {error}"))
        })?;
    }
    runs.discard(name)
}

/// What `ap apply` did with one share.
pub struct Applied {
    /// A line for each file it skipped or couldn't write, in order.
    pub text: Vec<u8>,
    /// How many git-ignored files it left out.
    pub ignored: usize,
    /// How many files stay pending.
    pub pending: usize,
}

/// What becomes of a path whose file the agent changed.
enum Verdict {
    /// The repository's own history, which the branch carries.
    History,
    Ignored,
    /// It is left out, and why. A file that changed on your side too stays
    /// pending, as does what is [`Closed`], and anything else left out never
    /// applies.
    Skipped {
        why: String,
        pending: bool,
    },
    /// An `ap apply` that was stopped landed it already.
    Landed,
    Change,
}

/// What of the agent's a branch import leaves out, because git can't hold
/// a file and a directory at one path, and a git-ignored file and a
/// submodule stay as the agent's `HEAD` holds them.
#[derive(Default)]
struct Replacing {
    /// Each file and symlink of the agent's that would replace a directory
    /// its `HEAD` holds with a git-ignored file in it.
    files: BTreeSet<Vec<u8>>,
    /// Each directory in the share, made by the agent or yours with what it
    /// wrote in it, that would replace a git-ignored file its `HEAD` holds.
    dirs: BTreeSet<Vec<u8>>,
    /// Each git-ignored file its `HEAD` holds that the agent deleted, by
    /// itself or with a directory above it.
    deleted: BTreeSet<Vec<u8>>,
    /// Each submodule its `HEAD` holds that is still a directory in the
    /// share.
    submodules: BTreeSet<Vec<u8>>,
    /// Each submodule's git directory that the agent wrote an object in.
    git_dirs: BTreeSet<Vec<u8>>,
}

impl Replacing {
    /// Each path that is no changed file, and is left out all the same: a
    /// submodule's git directory, and where a git-ignored file its `HEAD`
    /// holds stays, a directory the agent made in its place, and one it
    /// deleted. One of yours there was never the agent's to count.
    fn stays<'a>(&'a self, records: &'a Records) -> impl Iterator<Item = Vec<u8>> + 'a {
        (self.dirs.iter())
            .filter(|path| records.entries.contains_key(*path))
            .chain(&self.deleted)
            .chain(&self.git_dirs)
            .cloned()
    }

    /// Whether a directory above `path` is one of `dirs`.
    fn beneath_dir(&self, path: &[u8]) -> bool {
        parents(path).any(|parent| self.dirs.contains(parent))
    }

    /// Whether a directory above `path` is one of `submodules`.
    fn in_submodule(&self, path: &[u8]) -> bool {
        parents(path).any(|parent| self.submodules.contains(parent))
    }
}

/// Why a file in a bare repository is skipped.
const IN_BARE: &str = "it is in a bare repository";

/// Where the agent's changes land.
#[derive(Clone, Copy)]
enum Landing<'a> {
    /// A branch, which leaves out what this holds, where git-ignored files
    /// and submodules stay.
    Branch(&'a Replacing),
    /// Your files, out of the bare repositories this finds, where an earlier
    /// `ap apply` left what its journal says.
    Files(&'a Bare, &'a Records),
}

/// What becomes of the agent's change at `path`, which lands as `landing`
/// says, from the share's pending directory, `dir`. `closed` is what
/// [`changed`] says of the path.
fn verdict(
    records: &Records,
    host: &Host,
    ignore: &Gitignore,
    landing: Landing,
    dir: &Path,
    path: &[u8],
    closed: Option<Closed>,
) -> io::Result<Verdict> {
    let (branch, bare, landed) = match landing {
        Landing::Branch(replacing) => (Some(replacing), None, None),
        Landing::Files(bare, landed) => (None, Some(bare), Some(landed)),
    };
    let skipped = |why: &str| {
        Ok(Verdict::Skipped {
            why: why.to_owned(),
            pending: false,
        })
    };
    let stays = |why: &str| {
        Ok(Verdict::Skipped {
            why: why.to_owned(),
            pending: true,
        })
    };
    // What can't be looked up among your files is no reason to leave the
    // change out, because nothing of yours changes where it is: the change
    // lands on a branch, or stays pending.
    let known = |found: io::Result<bool>| match branch.is_some() || closed.is_some() {
        true => Ok(allowed(found)?.unwrap_or(false)),
        false => found,
    };
    if let Some(replacing) = branch
        && path.split(|&byte| byte == b'/').next() == Some(b".git")
    {
        return match replacing.git_dirs.contains(path) {
            true => skipped("a submodule's commits are never applied"),
            false => Ok(Verdict::History),
        };
    }
    let closed_dir = match records.view(path) {
        View::Agent(Entry::Dir { .. }) => closed.is_some(),
        View::Absent => closed == Some(Closed::Dir),
        _ => false,
    };
    if ignore.is_ignored(bytes_path(path), closed_dir) {
        return Ok(Verdict::Ignored);
    }
    if bare.is_some_and(|bare| bare.git) || known(host.in_git(path))? {
        return skipped("it is under .git");
    }
    if let Some(bare) = bare
        && known(bare.holds(host, path))?
    {
        return skipped(IN_BARE);
    }
    match records.view(path) {
        View::Agent(Entry::Special { kind }) => {
            let kind = kind.to_ascii_lowercase();
            return skipped(&format!(
                "it is a {kind}, and special files are never applied"
            ));
        }
        View::Agent(Entry::File { .. } | Entry::Symlink { .. }) if host.too_long(dir, path) => {
            return skipped("its path is too long");
        }
        // Where its target leads can't be told until you can look there.
        View::Agent(Entry::Symlink { .. }) if landed.is_some() && closed.is_some() => {}
        View::Agent(Entry::Symlink { target }) => {
            if let Some(why) = leaves(records, host, path, target)? {
                return skipped(why);
            }
        }
        _ => {}
    }
    let written = records.written(path);
    // Git can't hold a file and a directory at one path, and a git-ignored
    // file stays as the agent's `HEAD` holds it. Of a submodule, it holds
    // only the commit.
    if let Some(replacing) = branch {
        if replacing.in_submodule(path) {
            return skipped("it is in a submodule");
        }
        if replacing.files.contains(path) {
            return skipped("it would replace a directory that holds a git-ignored file");
        }
        if written && replacing.beneath_dir(path) {
            return skipped("it is in a directory that would replace a git-ignored file");
        }
    }
    // A file too large to read. It comes after the reasons above, which
    // `left_at` goes by before it asks. One that can't be measured is left
    // for its read to report.
    if let View::Agent(Entry::File { .. }) = records.view(path)
        && fs::metadata(tree_file(dir, path)).is_ok_and(|m| m.len() > branch::MAX_OBJECT as u64)
    {
        return skipped(&format!(
            "it is larger than {} MiB",
            branch::MAX_OBJECT >> 20
        ));
    }
    // A branch import leaves your working tree as it is, so a file you
    // changed too isn't skipped there. Your directory the agent wrote over
    // changed with anything in it.
    if let Some(landed) = landed {
        if let Some(closed) = closed {
            return stays(closed.why());
        }
        if landed_by_apply(records, landed, host, dir, path)? {
            return Ok(Verdict::Landed);
        }
        if changed_on_your_side(records, &landed.bases, host, path)?
            || written && changed_beneath(records, &landed.bases, host, path)?
        {
            return stays("it changed on your side after the agent first changed it");
        }
    }
    // Your directory keeps its git-ignored files and repositories, as one
    // the agent deleted does, so nothing the agent wrote can take its place.
    if let Some(bare) = bare
        && written
        && let Some(why) = kept_beneath(host, ignore, bare, path)?
    {
        return skipped(why);
    }
    Ok(Verdict::Change)
}

/// Why your directory at `path` stays where the agent deleted it, if it
/// does: it holds, at any depth, a git-ignored file, a `.git` entry, or a
/// bare repository, which `ap apply` leaves. The first found says. At
/// `path` itself, `verdict` has already said why for a git-ignored file
/// and a bare repository.
fn kept_beneath(
    host: &Host,
    ignore: &Gitignore,
    bare: &Bare,
    path: &[u8],
) -> io::Result<Option<&'static str>> {
    if !host.stat(path)?.is_some_and(|m| m.is_dir()) {
        if ignore.is_ignored(bytes_path(path), false) {
            return Ok(Some(
                "it would replace a directory that holds a git-ignored file",
            ));
        }
        return Ok(None);
    }
    let repository = Some("it would replace a directory that holds a repository");
    if bare.is(host, path)? {
        return Ok(repository);
    }
    for name in host.names(path)? {
        if is_dot_git(&name) {
            return Ok(repository);
        }
        let mut inner = path.to_vec();
        join(&mut inner, &name);
        if let Some(why) = kept_beneath(host, ignore, bare, &inner)? {
            return Ok(Some(why));
        }
    }
    Ok(None)
}

/// Whether your file at `path` is one an earlier `ap apply` landed, with
/// nothing changed since, by the journal it left when it was stopped before
/// it rewrote the records. A directory or nothing there is only what it
/// left as it emptied or removed your directory. A power loss can take the
/// record that it landed a file, and not the one that it was about to, so a
/// file with that one counts if it is the same as the agent's in the
/// share's pending directory, `dir`.
fn landed_by_apply(
    records: &Records,
    landed: &Records,
    host: &Host,
    dir: &Path,
    path: &[u8],
) -> io::Result<bool> {
    let noted = landed.bases.get(path).copied().flatten();
    let about_to = landed.temps.contains_key(path);
    if noted.is_none() && !about_to {
        return Ok(false);
    }
    let Some(now) = host.stat(path)?.filter(|now| !now.is_dir()) else {
        return Ok(false);
    };
    if noted == Some(Base::of(&now)) {
        return Ok(true);
    }
    let View::Agent(entry) = records.view(path) else {
        return Ok(false);
    };
    if !about_to {
        return Ok(false);
    }
    let from = tree_file(dir, path);
    // One that can't be compared didn't land, as far as this can tell.
    // [`Host::write`] compares it again, and only that file fails.
    let same = host.same(path, entry, &from).unwrap_or(Some(false));
    Ok(match (same, entry) {
        // The agent can leave a file so that you can't read it. Its mode and
        // size decide then, unless it is the one you had before, or the
        // journal says that it changed since it landed.
        (None, Entry::File { mode }) => {
            let old = records.bases.get(path).copied().flatten();
            noted.is_none()
                && old.is_none_or(|old| old.ino != now.ino())
                && now.mode() & 0o7777 == *mode
                && fs::metadata(from).is_ok_and(|from| from.size() == now.size())
        }
        (same, _) => same == Some(true),
    })
}

/// Prints a line of the report for `path`: what happened to it, and why.
fn line(out: &mut Vec<u8>, what: &str, path: &[u8], why: &str) {
    out.extend(what.bytes());
    out.push(b' ');
    quote(out, b"", path);
    out.extend(format!(": {why}\n").bytes());
}

/// Removes every file in the tree at or beneath `path` but those in `keep`,
/// and every directory left empty, and returns whether anything is left. A
/// directory that holds none of those goes whole, however deep it is. It
/// closes a directory before it goes into one beneath it, because those above
/// a file in `keep` can be more than the limit on open files.
fn prune_tree(tree: &Path, path: &[u8], keep: &BTreeSet<Vec<u8>>) -> io::Result<bool> {
    let mut left = false;
    let entries: Vec<_> = fs::read_dir(tree.join(bytes_path(path)))?
        .map(|entry| entry.and_then(|entry| Ok((entry.file_name(), entry.file_type()?))))
        .collect::<io::Result<_>>()?;
    for (name, kind) in entries {
        let mut child = path.to_vec();
        join(&mut child, name.as_bytes());
        let at = tree.join(bytes_path(&child));
        if kind.is_dir() {
            let holds = keep.range(branch::below(&child)).next().is_some();
            match holds && prune_tree(tree, &child, keep)? {
                true => left = true,
                false => store::remove_tree_in(tree, &at)?,
            }
        } else if keep.contains(&child) {
            left = true;
        } else {
            fs::remove_file(at)?;
        }
    }
    Ok(left)
}

/// The `BASE` record of `path`.
fn base_record(out: &mut Vec<u8>, path: &[u8], base: Option<&Base>) {
    out.extend(b"BASE");
    records::quote(out, path);
    let time = |time: i128| {
        let second = 1_000_000_000;
        format!("{}.{:09}", time.div_euclid(second), time.rem_euclid(second))
    };
    match base {
        None => out.extend(b" none"),
        Some(base) => out.extend(
            format!(
                " {} {} {} {}",
                base.ino,
                base.size,
                time(base.mtime),
                time(base.ctime)
            )
            .bytes(),
        ),
    }
    out.push(b'\n');
}

/// The journal's record that `path` is about to be written, by way of a
/// copy at `temp`.
fn temp_record(out: &mut Vec<u8>, path: &[u8], temp: &[u8]) {
    out.extend(b"TEMP");
    records::quote(out, path);
    records::quote(out, temp);
    out.push(b'\n');
}

/// The record that sets `path` to `entry`. A special file keeps its kind,
/// and nothing else, because it is never applied.
fn entry_record(out: &mut Vec<u8>, path: &[u8], entry: &Entry) {
    let word = match entry {
        Entry::File { .. } => "FILE",
        Entry::Dir { .. } => "DIR",
        Entry::Symlink { .. } => "SYMLINK",
        Entry::Special { kind } => kind,
        Entry::Deleted => "DELETE",
    };
    out.extend(word.bytes());
    records::quote(out, path);
    match entry {
        Entry::File { mode } => out.extend(format!(" {mode:o}").bytes()),
        Entry::Dir { mode, opaque } => {
            out.extend(format!(" {mode:o}").bytes());
            if *opaque {
                out.extend(b" opaque");
            }
        }
        Entry::Symlink { target } => records::quote(out, target),
        Entry::Special { kind } => match kind.as_str() {
            "CHAR" | "BLOCK" => out.extend(b" 0 0 0"),
            _ => out.extend(b" 0"),
        },
        Entry::Deleted => {}
    }
    out.push(b'\n');
}

/// What differs between your files and the agent's view, in order.
#[derive(Default)]
struct Changed {
    /// Every path whose file differs.
    paths: BTreeSet<Vec<u8>>,
    /// Each directory of yours that the agent's view doesn't have.
    dirs: BTreeSet<Vec<u8>>,
    /// Each of `paths` where you can't see what differs.
    closed: BTreeMap<Vec<u8>, Closed>,
}

/// Finds what differs between your files and the agent's view. What a stopped
/// `ap apply` left beside your files, by its journal, `landed`, is neither,
/// and a later one removes it.
///
/// What the agent has in a directory it put in place of one that is
/// [`Closed`] counts as closed too. A later `ap apply` would otherwise find it
/// there, and take it for a file of yours that the agent removed.
fn changed(records: &Records, landed: &Records, host: &Host) -> io::Result<Changed> {
    let mut changed = Changed::default();
    for (path, entry) in &records.entries {
        let agents = || matches!(records.view(path), View::Agent(entry) if !matches!(entry, Entry::Dir { .. }));
        if parents(path).any(|dir| changed.closed.contains_key(dir)) {
            if agents() {
                changed.paths.insert(path.clone());
                changed.closed.insert(path.clone(), Closed::Within);
            }
            continue;
        }
        if let Entry::Dir { opaque: false, .. } = entry {
            // A directory where you have a file replaces it. Where that can't
            // be looked up, neither can what the agent has in it.
            let yours = allowed(host.stat(path))?.flatten();
            if yours.is_some_and(|m| !m.is_dir()) {
                changed.paths.insert(path.clone());
            }
            continue;
        }
        if agents() {
            changed.paths.insert(path.clone());
        }
        // Whatever the agent put here hides what you have at and beneath
        // it, unless it made a directory that shows yours.
        host.beneath(
            path,
            &mut |yours, found| match (records.view(&yours), found) {
                (View::Yours, _) => {}
                (_, Found::Closed(closed)) => {
                    changed.paths.insert(yours.clone());
                    changed.closed.insert(yours, closed);
                }
                (View::Agent(Entry::Dir { .. }), Found::Dir) => {}
                (_, Found::Dir) => {
                    changed.dirs.insert(yours);
                }
                (_, Found::File) => {
                    changed.paths.insert(yours);
                }
            },
        )?;
    }
    for temp in landed.temps.values().flatten() {
        changed.paths.remove(temp);
    }
    Ok(changed)
}

/// Whether your file at `path` changed since an earlier `ap apply` last
/// changed it, by the journal it left, or else since the agent first
/// changed it, by the record the share server kept of it then. The agent
/// empties a directory before it removes or replaces it, and the share
/// server keeps a record of each file and directory it removes, so one of
/// yours it has no record of, beneath what it removed or replaced and
/// recorded, is one you put there since.
fn changed_on_your_side(
    records: &Records,
    landed: &BTreeMap<Vec<u8>, Option<Base>>,
    host: &Host,
    path: &[u8],
) -> io::Result<bool> {
    match last_base(records, landed, path) {
        Some(base) => Ok(host.stat(path)?.as_ref().map(Base::of) != *base),
        None => Ok(!records.entries.contains_key(path)
            && parents(path).any(|parent| records.bases.contains_key(parent))),
    }
}

/// Your file at `path` as an earlier `ap apply` last left it, by its
/// journal, or else as it was before the agent first changed it, by the
/// records, if either has it.
fn last_base<'a>(
    records: &'a Records,
    landed: &'a BTreeMap<Vec<u8>, Option<Base>>,
    path: &[u8],
) -> Option<&'a Option<Base>> {
    landed.get(path).or(records.bases.get(path))
}

/// Whether a file or directory of yours at any depth in your directory at
/// `path` changed on your side. One that is [`Closed`] did, because the agent
/// can only empty a directory that it can list and search, as you could.
fn changed_beneath(
    records: &Records,
    landed: &BTreeMap<Vec<u8>, Option<Base>>,
    host: &Host,
    path: &[u8],
) -> io::Result<bool> {
    let mut yours = Vec::new();
    host.beneath(path, &mut |inner, found| yours.push((inner, found)))?;
    for (inner, found) in yours {
        if matches!(found, Found::Closed(_)) || changed_on_your_side(records, landed, host, &inner)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Why a symlink at `path` with this target would leave the share, if it
/// would, or could. The target is read as your host would read it once
/// applied, and a symlink on the way, yours or the agent's, could lead
/// anywhere. One of yours counts even where the agent changed it, because
/// that change may be skipped.
///
/// A target may climb only before its first name, through the real
/// directories above `path`. A `..` after a name climbs from wherever that
/// name leads, and a later run can put a symlink there. With none, no
/// symlink of the agent's can lead another one out.
fn leaves(
    records: &Records,
    host: &Host,
    path: &[u8],
    target: &[u8],
) -> io::Result<Option<&'static str>> {
    const OUTSIDE: Option<&str> = Some("it is a symlink whose target leaves the share");
    const THROUGH: Option<&str> = Some("it is a symlink whose target goes through a symlink");
    const BACK: Option<&str> = Some("it is a symlink whose target has `..` after a name");
    // A symlink on the way can't be ruled out.
    const UNSEEN: Option<&str> =
        Some("it is a symlink whose target goes through a directory you can't search");
    if target.starts_with(b"/") || target.is_empty() {
        return Ok(OUTSIDE);
    }
    let mut at: Vec<&[u8]> = path.split(|&byte| byte == b'/').collect();
    at.pop();
    let mut named = false;
    for name in target.split(|&byte| byte == b'/') {
        match name {
            b"" | b"." => continue,
            b".." if named => return Ok(BACK),
            b".." => {
                if at.pop().is_none() {
                    return Ok(OUTSIDE);
                }
                continue;
            }
            _ => at.push(name),
        }
        named = true;
        let reached = at.join(&b'/');
        // Yours counts too, because the agent's change there may not land.
        let agent = matches!(records.view(&reached), View::Agent(Entry::Symlink { .. }));
        let Some(yours) = allowed(host.stat(&reached))? else {
            return Ok(UNSEEN);
        };
        if agent || yours.is_some_and(|m| m.is_symlink()) {
            return Ok(THROUGH);
        }
    }
    Ok(None)
}

/// Prints one path's change, if there is one: a unified diff for a text file,
/// and one line for a binary file, a mode change, a symlink, or a file of
/// yours that is special or that you can't read. It leaves the diff's hunks
/// to its caller, and returns the two texts they are between.
fn render(
    out: &mut Vec<u8>,
    path: &[u8],
    yours: Yours,
    theirs: Theirs,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let delete = |out: &mut Vec<u8>, what: &str| {
        out.extend(format!("delete {what} ").bytes());
        quote(out, b"", path);
        out.push(b'\n');
    };
    let mode_change = |out: &mut Vec<u8>, old: u32, new: u32| {
        let (old, new) = (old & 0o7777, new & 0o7777);
        if old != new {
            // Git's bits for a regular file, which a Mac's `S_IFREG` has
            // too, but in a narrower type.
            let file = 0o100000;
            out.extend(format!("mode change {:o} => {:o} ", file | old, file | new).bytes());
            quote(out, b"", path);
            out.push(b'\n');
        }
    };
    let yours = match yours {
        Yours::Symlink(old) => {
            match &theirs {
                Theirs::Symlink(new) if *new == old => return None,
                Theirs::Symlink(_) => {}
                _ => delete(out, "symlink"),
            }
            None
        }
        Yours::Special => {
            delete(out, "special file");
            None
        }
        Yours::Unreadable(old) => {
            delete(out, "unreadable file");
            if let Theirs::File { mode, .. } = &theirs {
                mode_change(out, old, *mode);
            }
            None
        }
        Yours::File { mode, data } => Some((mode, data)),
        Yours::None => None,
    };
    let theirs = match theirs {
        Theirs::Symlink(target) => {
            out.extend(b"symlink ");
            quote(out, b"", path);
            out.extend(b" -> ");
            quote(out, b"", &target);
            out.push(b'\n');
            None
        }
        Theirs::File { mode, data } => Some((mode, data)),
        Theirs::None => None,
    };
    let (old, new) = match (yours, theirs) {
        (None, None) => return None,
        (Some((old_mode, old)), Some((new_mode, new))) => {
            mode_change(out, old_mode, new_mode);
            if old.as_ref() == Some(&new) {
                return None;
            }
            (
                Some((git_mode(old_mode), old)),
                Some((git_mode(new_mode), new)),
            )
        }
        (old, new) => (
            old.map(|(mode, data)| (git_mode(mode), data)),
            new.map(|(mode, data)| (git_mode(mode), data)),
        ),
    };
    let binary = |data: &[u8]| data[..data.len().min(BINARY_PROBE)].contains(&0);
    let empty = Vec::new();
    let old_data = match &old {
        Some((_, data)) => data.as_ref(),
        None => Some(&empty),
    };
    let new_data = new.as_ref().map_or(&empty, |(_, data)| data);
    let side = |out: &mut Vec<u8>, prefix: &[u8], present: bool| match present {
        true => quote(out, prefix, path),
        false => out.extend(b"/dev/null"),
    };
    // Git takes a file too large to read as binary too.
    let text = old_data.filter(|old_data| !binary(old_data) && !binary(new_data));
    let Some(old_data) = text else {
        out.extend(b"Binary files ");
        side(out, b"a/", old.is_some());
        out.extend(b" and ");
        side(out, b"b/", new.is_some());
        out.extend(b" differ\n");
        return None;
    };
    out.extend(b"diff --git ");
    quote(out, b"a/", path);
    out.push(b' ');
    quote(out, b"b/", path);
    out.push(b'\n');
    match (&old, &new) {
        (None, Some((mode, _))) => out.extend(format!("new file mode {mode:o}\n").bytes()),
        (Some((mode, _)), None) => out.extend(format!("deleted file mode {mode:o}\n").bytes()),
        _ => {}
    }
    // An empty file that was added or deleted has no hunks.
    if old_data == new_data {
        return None;
    }
    out.extend(b"--- ");
    side(out, b"a/", old.is_some());
    out.extend(b"\n+++ ");
    side(out, b"b/", new.is_some());
    out.push(b'\n');
    let old = old.and_then(|(_, data)| data);
    let new = new.map(|(_, data)| data);
    Some((old.unwrap_or_default(), new.unwrap_or_default()))
}

/// Prints `prefix` and `path` as git does, in double quotes with C escapes
/// when the path holds a control character, `"`, `\`, or a byte that isn't
/// ASCII.
pub fn quote(out: &mut Vec<u8>, prefix: &[u8], path: &[u8]) {
    let plain = |byte: u8| (0x20..0x7f).contains(&byte) && byte != b'"' && byte != b'\\';
    if prefix.iter().chain(path).all(|&byte| plain(byte)) {
        out.extend(prefix);
        out.extend(path);
        return;
    }
    out.push(b'"');
    for &byte in prefix.iter().chain(path) {
        match byte {
            b'\x07' => out.extend(b"\\a"),
            b'\x08' => out.extend(b"\\b"),
            b'\t' => out.extend(b"\\t"),
            b'\n' => out.extend(b"\\n"),
            b'\x0b' => out.extend(b"\\v"),
            b'\x0c' => out.extend(b"\\f"),
            b'\r' => out.extend(b"\\r"),
            b'"' => out.extend(b"\\\""),
            b'\\' => out.extend(b"\\\\"),
            byte if plain(byte) => out.push(byte),
            byte => out.extend(format!("\\{byte:03o}").bytes()),
        }
    }
    out.push(b'"');
}

/// The share's root, for the line that names it.
pub fn root_line(root: &Path) -> Vec<u8> {
    let mut out = b"share ".to_vec();
    quote(&mut out, b"", root.as_os_str().as_bytes());
    out.push(b'\n');
    out
}

/// The line that counts the git-ignored files `ap diff` left out.
pub fn ignored_line(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("skipped 1 git-ignored file\n".to_owned()),
        n => Some(format!("skipped {n} git-ignored files\n")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No patience stands in for a first read that takes longer than it.
    // spec(SHARE): If a file the agent wrote is gone, or is now a directory, when `ap diff` gets to it, `ap diff` reads the share again at least once before it fails.
    #[test]
    fn a_share_that_changed_while_it_was_read_is_always_read_again() {
        let mut reads = 0;
        let read = again(Duration::ZERO, || {
            reads += 1;
            Ok(match reads {
                1 => Err("moved".to_owned()),
                _ => Ok("read"),
            })
        });
        assert_eq!(read.unwrap(), "read");
        assert_eq!(reads, 2);
    }

    /// The hour is never waited for.
    #[test]
    fn a_share_is_read_again_until_it_holds_still() {
        let mut reads = 0;
        let read = again(Duration::from_secs(3600), || {
            reads += 1;
            Ok(match reads {
                1 | 2 => Err("moved".to_owned()),
                _ => Ok("read"),
            })
        });
        assert_eq!(read.unwrap(), "read");
        assert_eq!(reads, 3);
    }

    #[test]
    fn a_share_that_keeps_changing_fails_once_patience_ends() {
        let read = again::<()>(Duration::ZERO, || Ok(Err("moved".to_owned())));
        assert_eq!(read.unwrap_err().to_string(), "moved");
    }

    /// The end of a run syncs each file that `ap apply` can land, which goes
    /// by the `.gitignore` files that `Gitignore::load` reads: none through
    /// a symlink of yours, and none beside a share of one file.
    #[test]
    fn the_end_of_a_run_leaves_out_only_what_apply_ignores() {
        // `Host` opens no share that it reaches through a symlink.
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let scratch = &temp.join(format!("ap-copies-{}", std::process::id()));
        let _ = fs::remove_dir_all(scratch);
        let (root, dir) = (&scratch.join("share"), &scratch.join("pending"));
        let mut text = String::new();
        let files = [
            ".git/out",
            "built/a",
            "built/deep/b",
            "link/out",
            "sub/kept",
            "sub/out",
        ];
        for path in files {
            text += &format!("FILE \"{path}\" 644\n");
        }
        fs::create_dir_all(dir).unwrap();
        let records = Records::read(text.as_bytes()).unwrap();
        for (path, content) in [
            ("share/.gitignore", "/built\n"),
            ("share/built/.gitignore", "!a\n"),
            ("share/sub/.gitignore", "out\n"),
            ("other/.gitignore", "*\n"),
        ] {
            fs::create_dir_all(scratch.join(path).parent().unwrap()).unwrap();
            fs::write(scratch.join(path), content).unwrap();
        }
        std::os::unix::fs::symlink("../other", root.join("link")).unwrap();
        let synced = |root: &Path| -> Vec<&str> {
            let share = Share { root, dir };
            let ignore = share.ignore_above(&records).unwrap();
            let copies = records.copies(&ignore);
            (files.into_iter())
                .filter(|path| copies.contains(path.as_bytes()))
                .collect()
        };

        let applies = [".git/out", "link/out", "sub/kept"];
        assert_eq!(synced(root), applies);
        let ignore = records.gitignore(root).unwrap();
        let ignored = |path: &&str| ignore.is_ignored(Path::new(path), false);
        assert!(!applies.iter().any(ignored));
        assert_eq!(files.iter().filter(|path| ignored(path)).count(), 3);
        mark_file(dir).unwrap();
        assert_eq!(synced(&root.join("sub")), files);
        fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn a_name_joins_the_root_bare_and_a_directory_after_a_slash() {
        let mut path = Vec::new();
        join(&mut path, b"src");
        assert_eq!(path, b"src");
        join(&mut path, b"main.rs");
        assert_eq!(path, b"src/main.rs");
    }

    /// `/proc` is a filesystem that can't sync a directory.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_directory_that_can_t_be_synced_is_no_failure() {
        let dir = File::open("/proc").unwrap();
        let error = dir.sync_all().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
        sync(&dir).unwrap();
    }

    #[test]
    fn records_read_back_in_order() {
        let text = concat!(
            "BASE \"src/main.rs\" 1234 210 1794567729.123456789 1794567729.000000001\n",
            "MOVE \"src/main.rs\" 5678 1\n",
            "FILE \"src/main.rs\" 644\n",
            "DIR \"src/new\" 755\n",
            "DIR \"build\" 755 opaque\n",
            "SYMLINK \"latest\" \"build/out\"\n",
            "FIFO \"pipe\" 644\n",
            "CHAR \"null\" 666 1 3\n",
            "BASE \"notes.txt\" none\n",
            "FILE \"notes.txt\" 600\n",
            "FILE \"src/new/a\" 600\n",
            "DELETE \"src/new\"\n",
            "FILE \"say \\\"hi\\\"\\\\\\x0a\\xff\" 600\n",
            "FILE \"half",
        );
        let records = Records::read(text.as_bytes()).unwrap();
        let entries: Vec<(&[u8], &Entry)> = (records.entries.iter())
            .map(|(path, entry)| (path.as_slice(), entry))
            .collect();
        assert_eq!(
            entries,
            [
                (
                    &b"build"[..],
                    &Entry::Dir {
                        mode: 0o755,
                        opaque: true
                    }
                ),
                (
                    b"latest",
                    &Entry::Symlink {
                        target: b"build/out".to_vec()
                    }
                ),
                (b"notes.txt", &Entry::File { mode: 0o600 }),
                (
                    b"null",
                    &Entry::Special {
                        kind: "CHAR".to_owned()
                    }
                ),
                (
                    b"pipe",
                    &Entry::Special {
                        kind: "FIFO".to_owned()
                    }
                ),
                (b"say \"hi\"\\\n\xff", &Entry::File { mode: 0o600 }),
                (b"src/main.rs", &Entry::File { mode: 0o644 }),
                (b"src/new", &Entry::Deleted),
            ]
        );
        assert_eq!(
            records.bases[&b"src/main.rs"[..]],
            Some(Base {
                ino: 1234,
                size: 210,
                mtime: 1794567729123456789,
                ctime: 1794567729000000001,
            })
        );
        assert_eq!(records.bases[&b"notes.txt"[..]], None);
        for bad in [
            "FILE \"a\"\n",
            "FILE \"a\" 9\n",
            "FILE \"../a\" 644\n",
            "FILE \"a//b\" 644\n",
            "FILE \"/a\" 644\n",
            "FILE \"a\" 644 more\n",
            "DIR \"a\" 755 shut\n",
            "MOVE \"a\" 644\n",
            "MOVE \"../a\" 5678 1\n",
            "BASE \"a\" 1 2 3 4\n",
            "SYMLINK \"a\" \"b\\q\"\n",
        ] {
            assert!(Records::read(bad.as_bytes()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn records_that_apply_keeps_read_back_as_they_were() {
        let base = Base {
            ino: 7,
            size: 3,
            mtime: -4_999_999_900,
            ctime: 1_794_567_729_000_000_001,
        };
        let entries = [
            (&b"a file"[..], Entry::File { mode: 0o755 }),
            (
                b"dir",
                Entry::Dir {
                    mode: 0o700,
                    opaque: true,
                },
            ),
            (
                b"say \"hi\"\\\n\xff",
                Entry::Symlink {
                    target: b"t\x01\"".to_vec(),
                },
            ),
            (
                b"null",
                Entry::Special {
                    kind: "CHAR".to_owned(),
                },
            ),
            (
                b"pipe",
                Entry::Special {
                    kind: "FIFO".to_owned(),
                },
            ),
            (b"gone", Entry::Deleted),
        ];
        let mut out = Vec::new();
        base_record(&mut out, b"a file", Some(&base));
        base_record(&mut out, b"gone", None);
        for (path, entry) in &entries {
            entry_record(&mut out, path, entry);
        }
        let records = Records::read(&out).unwrap();
        for (path, entry) in &entries {
            assert_eq!(records.entries.get(*path), Some(entry), "{path:?}");
        }
        assert_eq!(records.entries.len(), entries.len());
        assert_eq!(records.bases[&b"a file"[..]], Some(base));
        assert_eq!(records.bases[&b"gone"[..]], None);
    }

    #[test]
    fn a_record_quotes_its_words_as_the_share_server_does() {
        let mut out = Vec::new();
        // An é, a control character, and a byte that isn't UTF-8.
        base_record(&mut out, b"\xc3\xa9\x7f\xff", None);
        assert_eq!(out, b"BASE \"\xc3\xa9\\x7f\\xff\" none\n");
    }

    #[test]
    fn a_symlink_stays_inside_only_if_its_target_does() {
        let mut records = Records::default();
        records.entries.insert(
            b"hop".to_vec(),
            Entry::Symlink {
                target: b"/".to_vec(),
            },
        );
        let host = Host::default();
        let inside =
            |path: &[u8], target: &[u8]| leaves(&records, &host, path, target).unwrap().is_none();
        assert!(inside(b"latest", b"build/out"));
        assert!(inside(b"a/b/link", b"../../c"));
        assert!(inside(b"a/link", b"./.././y"));
        assert!(!inside(b"a/b/link", b"../../../c"));
        assert!(!inside(b"link", b"/etc/passwd"));
        assert!(!inside(b"link", b".."));
        assert!(!inside(b"link", b""));
        // Through the agent's own symlink, which could lead anywhere.
        assert!(!inside(b"link", b"hop/etc"));
        // Back up from a name, where a later run can put a symlink.
        assert!(!inside(b"a/link", b"./x/../y"));
        assert!(!inside(b"link", b"x/.."));
    }

    #[test]
    fn a_path_is_quoted_as_git_quotes_it() {
        let quoted = |path: &[u8]| {
            let mut out = Vec::new();
            quote(&mut out, b"a/", path);
            String::from_utf8(out).unwrap()
        };
        assert_eq!(quoted(b"src/main.rs"), "a/src/main.rs");
        assert_eq!(quoted(b"a b"), "a/a b");
        assert_eq!(quoted(b"tab\there"), "\"a/tab\\there\"");
        assert_eq!(quoted("é".as_bytes()), "\"a/\\303\\251\"");
        assert_eq!(quoted(b"q\"\\"), "\"a/q\\\"\\\\\"");
    }

    #[test]
    fn host_rejects_symlinks_on_root_and_beneath_and_reads_deep_paths() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let scratch = temp.join(format!("ap-host-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        let root = scratch.join("root");
        let outside = scratch.join("outside");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret"), "secret").unwrap();
        fs::write(root.join("sub/file"), "hello").unwrap();
        std::os::unix::fs::symlink(&root, scratch.join("link-root")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        std::os::unix::fs::symlink("sub/file", root.join("sym")).unwrap();

        // `Host::new` rejects a symlink at the root or along the way to it.
        let expected = "the share's directory is now reached through a symlink";
        for bad in [scratch.join("link-root"), scratch.join("link-root/sub")] {
            assert_eq!(Host::new(&bad).err().unwrap().to_string(), expected);
        }
        assert!(Host::new(&scratch.join("missing")).unwrap().root.is_none());

        let host = Host::new(&root).unwrap();
        // Traversal refuses `..`, absolute paths, and symlinks on the way.
        assert!(host.stat(b"../outside/secret").unwrap().is_none());
        assert!(host.stat(b"sub/../../outside/secret").unwrap().is_none());
        assert!(host.stat(b"/etc/hosts").unwrap().is_none());
        assert!(host.stat(b"escape/secret").unwrap().is_none());
        assert!(host.stat(b"escape").unwrap().unwrap().is_symlink());
        assert!(matches!(host.yours(b"escape/secret").unwrap(), Yours::None));
        assert!(matches!(
            host.yours(b"sym").unwrap(),
            Yours::Symlink(target) if target == b"sub/file"
        ));
        assert!(matches!(
            host.yours(b"sub/file").unwrap(),
            Yours::File { data: Some(data), .. } if data == b"hello"
        ));
        assert_eq!(host.names(b"sub").unwrap(), vec![b"file".to_vec()]);

        // Case-folded `.git`, nested `.git`, and filesystem inode-alias checks
        // (hard link to a `.git` file bypasses `is_dot_git` and hits `(dev, ino)`).
        fs::create_dir(root.join(".git")).unwrap();
        assert!(host.is_git(b".git").unwrap());
        assert!(host.is_git(b".GIT").unwrap());
        assert!(host.in_git(b".Git/config").unwrap());
        assert!(!host.in_git(b"sub/file").unwrap());
        let wt = root.join("wt");
        fs::create_dir(&wt).unwrap();
        fs::write(wt.join(".git"), "gitdir: ../.git\n").unwrap();
        fs::hard_link(wt.join(".git"), wt.join("alias")).unwrap();
        assert!(host.is_git(b"wt/alias").unwrap());
        assert!(host.in_git(b"wt/alias/config").unwrap());

        // `Host::sync` syncs an unlistable (`0o311`) directory directly on macOS
        // via `O_SEARCH`, and falls back to `libc::sync` on Linux.
        let unlistable = root.join("unlistable");
        fs::create_dir(&unlistable).unwrap();
        fs::set_permissions(&unlistable, fs::Permissions::from_mode(0o311)).unwrap();
        let synced = host.sync(&BTreeSet::from([b"unlistable".to_vec()]));
        fs::set_permissions(&unlistable, fs::Permissions::from_mode(0o755)).unwrap();
        synced.unwrap();

        // Paths longer than `PATH_MAX` are walked in parts by `Host::yours`
        // and `branch::read_beneath`.
        let half = PATH_MAX / 400 + 1;
        let [above, below] = ["a", "b"].map(|name| vec![name.repeat(200); half].join("/"));
        fs::create_dir_all(root.join(&above)).unwrap();
        fs::create_dir_all(root.join(&below)).unwrap();
        fs::write(root.join(&below).join("leaf"), "deep").unwrap();
        std::os::unix::fs::symlink("leaf", root.join(&below).join("link")).unwrap();
        let first = below.split('/').next().unwrap();
        fs::rename(root.join(first), root.join(&above).join(first)).unwrap();
        let deep_file = format!("{above}/{below}/leaf");
        let deep_link = format!("{above}/{below}/link");
        assert!(deep_file.len() > PATH_MAX);
        assert!(matches!(
            host.yours(deep_file.as_bytes()).unwrap(),
            Yours::File { data: Some(data), .. } if data == b"deep"
        ));
        assert!(matches!(
            host.yours(deep_link.as_bytes()).unwrap(),
            Yours::Symlink(target) if target == b"leaf"
        ));
        assert!(matches!(
            branch::read_beneath(&root, &deep_file).unwrap(),
            Some(git::Content::File(data)) if data == b"deep"
        ));
        assert!(matches!(
            branch::read_beneath(&root, &deep_link).unwrap(),
            Some(git::Content::Link(target)) if target == b"leaf"
        ));

        // Move the deep subtree back up so `remove_dir_all` can delete it.
        fs::rename(root.join(&above).join(first), root.join(first)).unwrap();
        fs::remove_dir_all(&scratch).unwrap();
    }
}
