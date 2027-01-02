//! The calls behind [`super`] on macOS, which answer with Linux's numbers and
//! layouts, but for errors.
//!
//! No flag here opens a file as `O_PATH` does, whatever the file's mode. So a
//! file that can't be opened is known by its volume and its inode number, and
//! the kernel finds it by those, at `/.vol`, wherever the host moves it. APFS
//! never gives the number to another file.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_int, c_void};
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::rc::Rc;

use crate::abi;

/// The flags of an open that holds a directory to reach what is in it, and
/// reads nothing. It takes only the permission to search it.
pub const BASE: i32 = libc::O_SEARCH;

/// The flags of an open that holds a file and reads nothing. It takes the
/// permission to read it, and a symlink opens as itself.
const HOLD: i32 = libc::O_EVTONLY | libc::O_SYMLINK | libc::O_NONBLOCK;

fn error(number: i32) -> io::Error {
    io::Error::from_raw_os_error(number)
}

fn check(result: c_int) -> io::Result<c_int> {
    match result {
        -1 => Err(io::Error::last_os_error()),
        value => Ok(value),
    }
}

fn check_len(len: isize) -> io::Result<usize> {
    usize::try_from(len).map_err(|_| io::Error::last_os_error())
}

fn offset_of(offset: u64) -> io::Result<i64> {
    i64::try_from(offset).map_err(|_| error(libc::EINVAL))
}

/// A file's attributes, with the types and the numbers that Linux has.
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_mode: u32,
    pub st_nlink: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub st_rdev: u64,
    pub st_size: i64,
    pub st_blksize: i64,
    pub st_blocks: i64,
    pub st_atime: i64,
    pub st_atime_nsec: i64,
    pub st_mtime: i64,
    pub st_mtime_nsec: i64,
    pub st_ctime: i64,
    pub st_ctime_nsec: i64,
}

impl From<libc::stat> for Stat {
    fn from(stat: libc::stat) -> Self {
        let (major, minor) = (libc::major(stat.st_rdev), libc::minor(stat.st_rdev));
        let rdev = abi::device(major as u32, minor as u32);
        Self {
            st_dev: u64::from(stat.st_dev as u32),
            st_ino: stat.st_ino,
            st_mode: u32::from(stat.st_mode),
            st_nlink: u32::from(stat.st_nlink),
            st_uid: stat.st_uid,
            st_gid: stat.st_gid,
            st_rdev: u64::from(rdev),
            st_size: stat.st_size,
            st_blksize: i64::from(stat.st_blksize),
            st_blocks: stat.st_blocks,
            st_atime: stat.st_atime,
            st_atime_nsec: stat.st_atime_nsec,
            st_mtime: stat.st_mtime,
            st_mtime_nsec: stat.st_mtime_nsec,
            st_ctime: stat.st_ctime,
            st_ctime_nsec: stat.st_ctime_nsec,
        }
    }
}

/// What `STATFS` shows of a filesystem, under Linux's names.
pub struct Statfs {
    /// Linux's number for the type of filesystem, which is 0, because each
    /// rule that depends on one is for what Linux's own driver does with a
    /// name. macOS's for exFAT keeps the dots at a name's end. Neither of its
    /// `msdos` drivers opens a new entry by a name of git's that it wasn't
    /// given. FSKit's, which attached images use, opens an entry with a long
    /// name by no short one, and takes no character for a letter in ASCII but
    /// that letter in its other case. That was checked on macOS 27.3.1 with
    /// FAT12, FAT16, and FAT32 images, with names such as `.gıt`, `.gİt`, and
    /// `H EAD`. `msdosfs.kext` was only read, in Apple's source
    /// (`msdosfs-788.100.31`). It opens an entry by its short name too, but
    /// that name has a `~` and a number if a character of the long one was
    /// dropped or replaced.
    pub f_type: i64,
    pub f_bsize: i64,
    pub f_frsize: i64,
    pub f_namelen: i64,
    pub f_blocks: u64,
    pub f_bfree: u64,
    pub f_bavail: u64,
    pub f_files: u64,
    pub f_ffree: u64,
}

/// A file that is held, whatever its mode allows, so that it is always told
/// apart from any other.
pub struct Held {
    at: At,
    /// How many names it had when it was held.
    links: u32,
}

/// How a file is held.
enum At {
    /// It is open, and that reads nothing.
    Open(Rc<OwnedFd>),
    /// It can't be opened, or an open would change it or wait for it, as for a
    /// FIFO or a device.
    Known { device: u64, inode: u64, mode: u32 },
}

/// Whether a file of `mode` opens with no effect on anything that uses it.
fn opens_quietly(mode: u32) -> bool {
    matches!(
        mode & abi::S_IFMT,
        abi::S_IFREG | abi::S_IFDIR | abi::S_IFLNK
    )
}

/// Where the kernel finds the file `inode` on `device`, by any name it has.
fn volume_path(device: u64, inode: u64) -> io::Result<CString> {
    CString::new(format!("/.vol/{device}/{inode}")).map_err(|_| error(libc::EINVAL))
}

/// The directory that a path from the top is opened from, which it ignores.
fn top() -> BorrowedFd<'static> {
    // SAFETY: it is no descriptor, so nothing can close it, and it isn't -1.
    unsafe { BorrowedFd::borrow_raw(libc::AT_FDCWD) }
}

/// Holds the one entry `name` in `directory`, never following it if it is a
/// symlink, and returns what `fstat` says of it.
pub(super) fn hold_entry(directory: BorrowedFd, name: &CStr) -> io::Result<(Held, Stat)> {
    let mut stat = statat(directory, name)?;
    if opens_quietly(stat.st_mode) {
        match open(directory, name, HOLD, 0) {
            Ok(fd) => {
                stat = fstat(fd.as_fd())?;
                // The host may have put another file there since.
                if opens_quietly(stat.st_mode) {
                    let (at, links) = (At::Open(Rc::new(fd)), stat.st_nlink);
                    return Ok((Held { at, links }, stat));
                }
            }
            Err(error) => match error.raw_os_error() {
                Some(libc::EACCES | libc::EPERM) => {}
                _ => return Err(error),
            },
        }
    }
    let at = At::Known {
        device: stat.st_dev,
        inode: stat.st_ino,
        mode: stat.st_mode,
    };
    let links = stat.st_nlink;
    Ok((Held { at, links }, stat))
}

/// The directory `directory`, which is open, as one that is held.
pub fn held(directory: &Rc<OwnedFd>) -> Rc<Held> {
    Rc::new(Held {
        at: At::Open(Rc::clone(directory)),
        links: 0,
    })
}

/// The descriptor that reaches what is in the directory `held`. One that
/// can't be read is opened for each use, so it can't be reached once it can't
/// be searched either.
pub fn directory(held: &Rc<Held>) -> io::Result<Rc<OwnedFd>> {
    let (device, inode) = match &held.at {
        At::Open(fd) => return Ok(Rc::clone(fd)),
        At::Known { mode, .. } if mode & abi::S_IFMT != abi::S_IFDIR => {
            return Err(error(libc::ENOTDIR));
        }
        At::Known { device, inode, .. } => (*device, *inode),
    };
    let fd = open(top(), &volume_path(device, inode)?, BASE, 0)?;
    let stat = fstat(fd.as_fd())?;
    match (stat.st_dev, stat.st_ino) == (device, inode) {
        true => Ok(Rc::new(fd)),
        false => Err(error(libc::ENOENT)),
    }
}

/// What `fstat` says of the file `held`. One that isn't open fails with
/// `ESTALE` once it has no name left, and so does one on a volume that finds
/// no file by its number, such as `/dev`.
pub fn stat(held: &Held) -> io::Result<Stat> {
    match held.at {
        At::Open(ref fd) => fstat(fd.as_fd()),
        At::Known { device, inode, .. } => match statat(top(), &volume_path(device, inode)?) {
            Ok(stat) if (stat.st_dev, stat.st_ino) == (device, inode) => Ok(stat),
            Err(other) if other.raw_os_error() != Some(libc::ENOENT) => Err(other),
            _ => Err(error(libc::ESTALE)),
        },
    }
}

/// Whether the file `held` has no name left, now that one was removed, where
/// `before` is what `fstat` said of it until then. One that isn't open is then
/// found no more, and neither is any on a volume that finds no file by its
/// number, so there, its last name was the one removed if it had no other.
pub fn nameless(held: &Held, before: &Stat) -> bool {
    match stat(held) {
        Ok(stat) => stat.st_nlink == 0,
        Err(error) => error.raw_os_error() == Some(libc::ESTALE) && before.st_nlink <= 1,
    }
}

/// The device and the inode number of the file `held`.
pub fn id(held: &Held) -> io::Result<(u64, u64)> {
    match held.at {
        At::Open(ref fd) => fstat(fd.as_fd()).map(|stat| (stat.st_dev, stat.st_ino)),
        At::Known { device, inode, .. } => Ok((device, inode)),
    }
}

/// The target of the symlink `held`.
pub fn target(held: &Held) -> io::Result<Vec<u8>> {
    let mut target = vec![0; libc::PATH_MAX as usize];
    let (buffer, size) = (target.as_mut_ptr().cast(), target.len());
    let len = match held.at {
        // SAFETY: `target` has room for the length passed.
        At::Open(ref fd) => unsafe { libc::freadlink(fd.as_raw_fd(), buffer, size) as isize },
        At::Known { device, inode, .. } => {
            let path = volume_path(device, inode)?;
            // SAFETY: as above, and `path` is NUL-terminated.
            unsafe { libc::readlink(path.as_ptr(), buffer, size) }
        }
    };
    let len = check_len(len)?;
    // A target as long as the buffer may have been cut short.
    if len == target.len() {
        return Err(error(libc::ENAMETOOLONG));
    }
    target.truncate(len);
    Ok(target)
}

/// Nothing, because the kernel gives a file's path itself.
pub struct Descriptors;

pub fn descriptors() -> io::Result<Descriptors> {
    Ok(Descriptors)
}

/// The path that the file `fd` has now. It fails with `ENOENT` once the name
/// that the kernel knew it by is gone.
pub fn path(_descriptors: &Descriptors, fd: BorrowedFd) -> io::Result<Vec<u8>> {
    let mut path = vec![0; libc::PATH_MAX as usize];
    // SAFETY: `F_GETPATH` writes no more than `PATH_MAX` bytes.
    check(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) })?;
    Ok(until_nul(path))
}

/// The path that the file `held` has now. It fails with `ENOENT` if the file
/// has fewer names than it had when it was held, because the kernel then gives
/// the path of another one, as it does for a file that was renamed.
pub fn path_of(descriptors: &Descriptors, held: &Held) -> io::Result<Vec<u8>> {
    // From `<sys/fsgetpath.h>`.
    unsafe extern "C" {
        fn fsgetpath(
            buffer: *mut libc::c_char,
            size: libc::size_t,
            volume: *const libc::fsid_t,
            inode: u64,
        ) -> libc::ssize_t;
    }
    match stat(held) {
        Ok(stat) if stat.st_nlink >= held.links => {}
        Err(other) if other.raw_os_error() != Some(libc::ESTALE) => return Err(other),
        _ => return Err(error(libc::ENOENT)),
    }
    let (device, inode) = match held.at {
        At::Open(ref fd) => return path(descriptors, fd.as_fd()),
        At::Known { device, inode, .. } => (device, inode),
    };
    // The kernel finds the volume by the first of these, its device.
    let volume = [device as i32, 0];
    let mut path = vec![0; libc::PATH_MAX as usize];
    // SAFETY: `path` has room for the length passed, and a `fsid_t` is two
    // `int32_t`s.
    check_len(unsafe {
        fsgetpath(
            path.as_mut_ptr().cast(),
            path.len(),
            volume.as_ptr().cast(),
            inode,
        )
    })?;
    Ok(until_nul(path))
}

fn until_nul(mut bytes: Vec<u8>) -> Vec<u8> {
    let end = bytes.iter().position(|&byte| byte == 0);
    bytes.truncate(end.unwrap_or(bytes.len()));
    bytes
}

/// One entry of a directory.
struct Entry {
    inode: u64,
    kind: u8,
    name: CString,
}

/// A listing of an open directory, as it was when its first entry was last
/// read. macOS gives no offset that an entry can be found by again, so each
/// one's place in the list is its offset.
pub struct Listing(RefCell<Option<Vec<Entry>>>);

impl Listing {
    pub fn new() -> Self {
        Self(RefCell::new(None))
    }

    /// Reads entries of `fd` from `offset` on, as Linux's `getdents64` gives
    /// them.
    pub fn read(&self, fd: BorrowedFd, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        let mut entries = self.0.borrow_mut();
        let entries = match &mut *entries {
            Some(entries) if offset > 0 => entries,
            entries => entries.insert(read_entries(fd)?),
        };
        let first = usize::try_from(offset).map_err(|_| error(libc::EINVAL))?;
        let mut len = 0;
        for (index, entry) in entries.iter().enumerate().skip(first) {
            let name = entry.name.as_bytes_with_nul();
            let record = (19 + name.len()).next_multiple_of(8);
            let Some(out) = buffer.get_mut(len..len + record) else {
                // No entry fits, as opposed to no entry being left.
                if len == 0 {
                    return Err(error(libc::EINVAL));
                }
                break;
            };
            out.fill(0);
            out[..8].copy_from_slice(&entry.inode.to_le_bytes());
            out[8..16].copy_from_slice(&(index as u64 + 1).to_le_bytes());
            out[16..18].copy_from_slice(&(record as u16).to_le_bytes());
            out[18] = entry.kind;
            out[19..19 + name.len()].copy_from_slice(name);
            len += record;
        }
        Ok(len)
    }
}

/// Every entry of the directory `fd`.
fn read_entries(fd: BorrowedFd) -> io::Result<Vec<Entry>> {
    /// A stream of a directory's entries, which closes with it.
    struct Stream(*mut libc::DIR);

    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: `fdopendir` gave it, and nothing uses it after this.
            unsafe { libc::closedir(self.0) };
        }
    }

    let copy = fd.try_clone_to_owned()?;
    // SAFETY: the descriptor is open, and the stream owns it once this
    // succeeds.
    let stream = unsafe { libc::fdopendir(copy.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error());
    }
    std::mem::forget(copy);
    let stream = Stream(stream);
    // SAFETY: the stream is open. The copy shares its place with `fd`.
    unsafe { libc::rewinddir(stream.0) };
    let mut entries = Vec::new();
    loop {
        // SAFETY: the stream is open, and the entry it returns is read before
        // the next call. Only the thread's error number tells the end from a
        // failure.
        let entry = unsafe {
            *libc::__error() = 0;
            libc::readdir(stream.0).as_ref()
        };
        let Some(entry) = entry else {
            return match io::Error::last_os_error() {
                error if error.raw_os_error() == Some(0) => Ok(entries),
                error => Err(error),
            };
        };
        // SAFETY: the kernel ends the name with a NUL.
        let name = unsafe { CStr::from_ptr(entry.d_name.as_ptr()) };
        entries.push(Entry {
            inode: entry.d_ino,
            kind: entry.d_type,
            name: name.to_owned(),
        });
    }
}

/// Whether names in `directory` match case-insensitively, as its volume says.
pub fn folds_case(directory: BorrowedFd) -> Option<bool> {
    // SAFETY: this call takes no pointer.
    match unsafe { libc::fpathconf(directory.as_raw_fd(), libc::_PC_CASE_SENSITIVE) } {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

/// Whether the filesystem of `directory` always takes a letter with its
/// accents as one character for the same letter with them after it. APFS does,
/// for each that Unicode has, and HFS+ and exFAT only for some, as checked on
/// macOS 27.3.1. Nothing tells what the server of a network volume does.
pub fn composes(directory: BorrowedFd) -> bool {
    statfs_of(directory).is_ok_and(|stat| {
        // SAFETY: the kernel ends the name with a NUL.
        unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) == c"apfs" }
    })
}

/// Only Linux has directories that each say how their names match.
pub fn casefold_flag(_directory: BorrowedFd) -> bool {
    false
}

/// A file in memory, which only the process that starts a server makes.
pub fn memory_file(_name: &CStr, _flags: libc::c_uint, _len: usize) -> io::Result<File> {
    Err(crate::macos::missing())
}

pub(super) fn statat(directory: BorrowedFd, path: &CStr) -> io::Result<Stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `path` is NUL-terminated, and the call fills `stat`.
    check(unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            path.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    // SAFETY: the call succeeded, so it wrote the whole struct.
    Ok(unsafe { stat.assume_init() }.into())
}

/// The `openat` call, which follows a symlink at the end unless `flags`
/// asks it not to.
pub(super) fn open(
    directory: BorrowedFd,
    name: &CStr,
    flags: i32,
    mode: u32,
) -> io::Result<OwnedFd> {
    let flags = flags | libc::O_CLOEXEC;
    // SAFETY: `name` is NUL-terminated and outlives the call, which returns
    // a new descriptor or -1.
    let fd = check(unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags, mode) })?;
    // SAFETY: the descriptor is new, and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(super) fn is_symlink(directory: BorrowedFd, name: &CStr) -> bool {
    statat(directory, name).is_ok_and(|stat| stat.st_mode & abi::S_IFMT == abi::S_IFLNK)
}

pub fn fstat(fd: BorrowedFd) -> io::Result<Stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the call fills `stat`.
    check(unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) })?;
    // SAFETY: the call succeeded, so it wrote the whole struct.
    Ok(unsafe { stat.assume_init() }.into())
}

fn statfs_of(fd: BorrowedFd) -> io::Result<libc::statfs> {
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the call fills `stat`.
    check(unsafe { libc::fstatfs(fd.as_raw_fd(), stat.as_mut_ptr()) })?;
    // SAFETY: the call succeeded, so it wrote the whole struct.
    Ok(unsafe { stat.assume_init() })
}

pub fn fstatfs(fd: BorrowedFd) -> io::Result<Statfs> {
    let stat = statfs_of(fd)?;
    Ok(Statfs {
        f_type: 0,
        f_bsize: i64::from(stat.f_bsize),
        f_frsize: i64::from(stat.f_bsize),
        f_namelen: super::NAME_MAX as i64,
        f_blocks: stat.f_blocks,
        f_bfree: stat.f_bfree,
        f_bavail: stat.f_bavail,
        f_files: stat.f_files,
        f_ffree: stat.f_ffree,
    })
}

/// The access mode and the status flags that `fd` was opened with.
fn flags_of(fd: BorrowedFd) -> io::Result<i32> {
    // SAFETY: this call takes no pointer.
    check(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) })
}

/// Writes `data` at `offset`, or at the end of a file opened to append, as
/// Linux's `pwrite` does. macOS's would write at the offset there too.
pub fn pwrite(fd: BorrowedFd, data: &[u8], offset: u64) -> io::Result<usize> {
    let offset = offset_of(offset)?;
    let (from, len) = (data.as_ptr().cast::<c_void>(), data.len());
    check_len(match flags_of(fd)? & libc::O_APPEND {
        // SAFETY: `data` holds the length passed.
        0 => unsafe { libc::pwrite(fd.as_raw_fd(), from, len, offset) },
        // SAFETY: as above.
        _ => unsafe { libc::write(fd.as_raw_fd(), from, len) },
    })
}

pub fn ftruncate(fd: BorrowedFd, size: u64) -> io::Result<()> {
    // SAFETY: this call takes no pointer.
    check(unsafe { libc::ftruncate(fd.as_raw_fd(), offset_of(size)?) }).map(drop)
}

pub fn fchmod(fd: BorrowedFd, mode: u32) -> io::Result<()> {
    // SAFETY: this call takes no pointer.
    check(unsafe { libc::fchmod(fd.as_raw_fd(), mode as libc::mode_t) }).map(drop)
}

/// Sets the access and change times of the file `fd` is.
pub fn futimens(fd: BorrowedFd, times: &[libc::timespec; 2]) -> io::Result<()> {
    // SAFETY: `times` is two `struct timespec`s, which outlive the call.
    check(unsafe { libc::futimens(fd.as_raw_fd(), times.as_ptr()) }).map(drop)
}

/// Gives a file the space from `offset` on, for `len` bytes, and makes it as
/// long as that, as Linux does with a `mode` of 0. macOS gives space only past
/// a file's end, so one with holes fails with `EOPNOTSUPP`, and so does any
/// other `mode`, as they do on a filesystem of Linux's that can't.
pub fn fallocate(fd: BorrowedFd, mode: i32, offset: u64, len: u64) -> io::Result<()> {
    let (offset, len) = (offset_of(offset)?, offset_of(len)?);
    if len == 0 {
        return Err(error(libc::EINVAL));
    }
    let end = offset.checked_add(len).ok_or_else(|| error(libc::EFBIG))?;
    if flags_of(fd)? & libc::O_ACCMODE == libc::O_RDONLY {
        return Err(error(libc::EBADF));
    }
    let stat = fstat(fd)?;
    if mode != 0 || stat.st_blocks * 512 < stat.st_size {
        return Err(error(libc::EOPNOTSUPP));
    }
    if end <= stat.st_size {
        return Ok(());
    }
    let mut space = libc::fstore_t {
        fst_flags: libc::F_ALLOCATEALL,
        fst_posmode: libc::F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: end - stat.st_size,
        fst_bytesalloc: 0,
    };
    // SAFETY: `space` is a `struct fstore`, which outlives the call.
    check(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_PREALLOCATE, &raw mut space) })?;
    ftruncate(fd, end as u64)
}

/// Syncs the file to the disk itself. macOS's own `fsync` leaves it in the
/// drive's cache, and is for a filesystem that can do no more.
pub fn fsync(fd: BorrowedFd, _data_only: bool) -> io::Result<()> {
    // SAFETY: neither call takes a pointer.
    unsafe {
        check(libc::fcntl(fd.as_raw_fd(), libc::F_FULLFSYNC))
            .or_else(|error| match error.raw_os_error() {
                Some(libc::ENOTSUP | libc::ENOTTY | libc::EINVAL) => {
                    check(libc::fsync(fd.as_raw_fd()))
                }
                _ => Err(error),
            })
            .map(drop)
    }
}

/// Makes the directory `name` in `directory`. A name is one entry, so
/// nothing is made anywhere else.
pub fn mkdirat(directory: BorrowedFd, name: &CStr, mode: u32) -> io::Result<()> {
    let mode = mode as libc::mode_t;
    // SAFETY: `name` is NUL-terminated and outlives the call.
    check(unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), mode) }).map(drop)
}

/// Removes `name` from `directory`. Without `AT_REMOVEDIR`, a directory fails
/// with `EISDIR`, as on Linux, and not with macOS's `EPERM`.
pub fn unlinkat(directory: BorrowedFd, name: &CStr, flags: i32) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and outlives the call.
    let removed = check(unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), flags) });
    removed.map(drop).map_err(|failed| {
        let is_directory =
            || statat(directory, name).is_ok_and(|stat| stat.st_mode & abi::S_IFMT == abi::S_IFDIR);
        match failed.raw_os_error() {
            Some(libc::EPERM) if flags == 0 && is_directory() => error(libc::EISDIR),
            _ => failed,
        }
    })
}

pub fn symlinkat(target: &CStr, directory: BorrowedFd, name: &CStr) -> io::Result<()> {
    // SAFETY: both names are NUL-terminated and outlive the call.
    check(unsafe { libc::symlinkat(target.as_ptr(), directory.as_raw_fd(), name.as_ptr()) })
        .map(drop)
}

/// Links `old` in `from` as `new` in `to`. A symlink is linked as itself.
pub fn linkat(from: BorrowedFd, old: &CStr, to: BorrowedFd, new: &CStr) -> io::Result<()> {
    // SAFETY: both names are NUL-terminated and outlive the call.
    check(unsafe {
        libc::linkat(
            from.as_raw_fd(),
            old.as_ptr(),
            to.as_raw_fd(),
            new.as_ptr(),
            0,
        )
    })
    .map(drop)
}

/// Renames `old` in `from` to `new` in `to`, with the flags of Linux's
/// `renameat2`.
pub fn renameat2(
    from: BorrowedFd,
    old: &CStr,
    to: BorrowedFd,
    new: &CStr,
    flags: u32,
) -> io::Result<()> {
    let flags = match flags {
        0 => 0,
        abi::RENAME_NOREPLACE => libc::RENAME_EXCL,
        abi::RENAME_EXCHANGE => libc::RENAME_SWAP,
        _ => return Err(error(libc::EINVAL)),
    };
    // SAFETY: both names are NUL-terminated and outlive the call.
    check(unsafe {
        libc::renameatx_np(
            from.as_raw_fd(),
            old.as_ptr(),
            to.as_raw_fd(),
            new.as_ptr(),
            flags,
        )
    })
    .map(drop)
    .map_err(|failed| match failed.raw_os_error() {
        // The filesystem can't do that, as HFS+ can't exchange two files.
        Some(libc::ENOTSUP) => error(libc::EINVAL),
        _ => failed,
    })
}

/// An open file description lock: `F_OFD_SETLK` or `F_OFD_GETLK`, which
/// never waits. Unlike on Linux, the kernel refuses one that conflicts with a
/// [`flock`], and the other way around, even on the same open file.
pub fn ofd_lock(fd: BorrowedFd, command: i32, lock: &mut libc::flock) -> io::Result<()> {
    // SAFETY: `lock` is a `struct flock`, which outlives the call.
    check(unsafe { libc::fcntl(fd.as_raw_fd(), command, lock as *mut libc::flock) }).map(drop)
}

pub fn flock(fd: BorrowedFd, operation: i32) -> io::Result<()> {
    // SAFETY: this call takes no pointer.
    check(unsafe { libc::flock(fd.as_raw_fd(), operation) }).map(drop)
}
