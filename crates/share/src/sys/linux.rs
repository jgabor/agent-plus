//! The calls behind [`super`] on Linux.

use std::ffi::{CStr, CString, c_long};
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::rc::Rc;

pub use libc::stat as Stat;

/// The flags of an open that holds a directory to reach what is in it, and
/// reads nothing.
pub const BASE: i32 = libc::O_PATH | libc::O_DIRECTORY;

/// A file that is held, whatever its mode allows, so that no other takes its
/// inode number. It is opened with `O_PATH`, so it reads nothing.
pub type Held = OwnedFd;

/// Holds the one entry `name` in `directory`, never following it if it is a
/// symlink, and returns what `fstat` says of it.
pub(super) fn hold_entry(directory: BorrowedFd, name: &CStr) -> io::Result<(Held, Stat)> {
    let held = super::openat(directory, name, libc::O_PATH, 0)?;
    let stat = fstat(held.as_fd())?;
    Ok((held, stat))
}

/// The directory `directory`, which is open, as one that is held.
pub fn held(directory: &Rc<OwnedFd>) -> Rc<Held> {
    Rc::clone(directory)
}

/// The descriptor that reaches what is in the directory `held`.
pub fn directory(held: &Rc<Held>) -> io::Result<Rc<OwnedFd>> {
    Ok(Rc::clone(held))
}

/// What `fstat` says of the file `held`.
pub fn stat(held: &Held) -> io::Result<Stat> {
    fstat(held.as_fd())
}

/// Whether the file `held` has no name left, now that one was removed.
pub fn nameless(held: &Held, _before: &Stat) -> bool {
    stat(held).is_ok_and(|stat| stat.st_nlink == 0)
}

/// The device and the inode number of the file `held`.
pub fn id(held: &Held) -> io::Result<(u64, u64)> {
    stat(held).map(|stat| (stat.st_dev, stat.st_ino))
}

/// The target of the symlink `held`.
pub fn target(held: &Held) -> io::Result<Vec<u8>> {
    readlink(held.as_fd(), c"")
}

/// `/proc/self/fd`, opened with `O_PATH`.
pub type Descriptors = OwnedFd;

/// Opens what [`path`] reads. Call it before the process is confined,
/// because the filter refuses an open by a path from the top.
pub fn descriptors() -> io::Result<Descriptors> {
    let open = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open("/proc/self/fd")?;
    Ok(open.into())
}

/// The path that the file `fd` has now.
pub fn path(descriptors: &Descriptors, fd: BorrowedFd) -> io::Result<Vec<u8>> {
    let number = CString::new(fd.as_raw_fd().to_string())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    readlink(descriptors.as_fd(), &number)
}

/// The path that the file `held` has now.
pub fn path_of(descriptors: &Descriptors, held: &Held) -> io::Result<Vec<u8>> {
    path(descriptors, held.as_fd())
}

/// A listing of an open directory. The kernel keeps where each offset is.
pub struct Listing;

impl Listing {
    pub fn new() -> Self {
        Self
    }

    /// Reads entries of `fd` from `offset` on, as `getdents64` gives them.
    pub fn read(&self, fd: BorrowedFd, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        read_directory(fd, buffer, offset)
    }
}

/// Whether names in every directory on the filesystem of `directory` match
/// case-insensitively. No call tells on Linux.
pub fn folds_case(_directory: BorrowedFd) -> Option<bool> {
    None
}

/// Nothing asks this, because [`folds_case`] doesn't tell.
pub fn composes(_directory: BorrowedFd) -> bool {
    false
}

/// `FS_IOC_GETFLAGS` (`_IOR('f', 1, long)`) and `FS_CASEFOLD_FL`, from
/// `<linux/fs.h>`.
const FS_IOC_GETFLAGS: libc::c_long = 0x8008_6601;
const FS_CASEFOLD_FL: libc::c_int = 0x4000_0000;

/// Whether `dir` carries `FS_CASEFOLD_FL`, as ext4, f2fs, and tmpfs casefold
/// directories do. Runs before the server is confined.
pub fn casefold_flag(dir: BorrowedFd) -> bool {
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

pub(super) fn check(result: c_long) -> io::Result<c_long> {
    match result {
        -1 => Err(io::Error::last_os_error()),
        value => Ok(value),
    }
}

/// A new file of `len` zero bytes, in memory, which no program runs.
pub fn memory_file(name: &CStr, flags: libc::c_uint, len: usize) -> io::Result<File> {
    // SAFETY: the name is a C string that outlives the call, and the call
    // takes only it and plain integers.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new, and nothing else owns it.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.set_len(len as u64)?;
    Ok(file)
}

pub(super) fn statat(directory: BorrowedFd, path: &CStr) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `path` is NUL-terminated, and the kernel fills `stat`, which
    // is its `struct stat` on x86_64.
    check(unsafe {
        libc::syscall(
            libc::SYS_newfstatat,
            directory.as_raw_fd(),
            path.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    // SAFETY: the call succeeded, so it wrote the whole struct.
    Ok(unsafe { stat.assume_init() })
}

/// Opens the file `fd` has open again, as a new open file description, by
/// its link in `descriptors`, the process's `/proc/self/fd`. Landlock
/// checks the file it leads to, as for any other open.
pub fn open_held(descriptors: BorrowedFd, fd: BorrowedFd, flags: i32) -> io::Result<OwnedFd> {
    let number = CString::new(fd.as_raw_fd().to_string())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    open(descriptors, &number, flags, 0)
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
    let fd = check(unsafe {
        libc::syscall(
            libc::SYS_openat,
            directory.as_raw_fd(),
            name.as_ptr(),
            flags,
            mode,
        )
    })?;
    // SAFETY: the descriptor is new, and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

pub(super) fn is_symlink(directory: BorrowedFd, name: &CStr) -> bool {
    let found = super::openat(directory, name, libc::O_PATH, 0);
    found
        .and_then(|fd| fstat(fd.as_fd()))
        .is_ok_and(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFLNK)
}

pub fn fstat(fd: BorrowedFd) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the kernel fills `stat`, which is its `struct stat` on x86_64.
    check(unsafe { libc::syscall(libc::SYS_fstat, fd.as_raw_fd(), stat.as_mut_ptr()) })?;
    // SAFETY: the call succeeded, so it wrote the whole struct.
    Ok(unsafe { stat.assume_init() })
}

pub fn fstatfs(fd: BorrowedFd) -> io::Result<libc::statfs> {
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the kernel fills `stat`, which is its `struct statfs`.
    check(unsafe { libc::syscall(libc::SYS_fstatfs, fd.as_raw_fd(), stat.as_mut_ptr()) })?;
    // SAFETY: the call succeeded, so it wrote the whole struct.
    Ok(unsafe { stat.assume_init() })
}

/// The target of the symlink `name` in `directory`, or with an empty
/// name, of the symlink that `directory` is, opened with `O_PATH`.
pub fn readlink(directory: BorrowedFd, name: &CStr) -> io::Result<Vec<u8>> {
    let mut target = vec![0; libc::PATH_MAX as usize];
    // SAFETY: the name is NUL-terminated, and `target` has room for the
    // length passed.
    let len = check(unsafe {
        libc::syscall(
            libc::SYS_readlinkat,
            directory.as_raw_fd(),
            name.as_ptr(),
            target.as_mut_ptr(),
            target.len(),
        )
    })? as usize;
    // A target as long as the buffer may have been cut short.
    if len == target.len() {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    target.truncate(len);
    Ok(target)
}

/// Reads directory entries from `offset` on, as `getdents64` gives them.
pub fn read_directory(fd: BorrowedFd, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    let offset = i64::try_from(offset).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: lseek takes no pointer.
    check(unsafe { libc::lseek(fd.as_raw_fd(), offset, libc::SEEK_SET) } as c_long)?;
    // SAFETY: `buffer` has room for the length passed.
    let len = check(unsafe {
        libc::syscall(
            libc::SYS_getdents64,
            fd.as_raw_fd(),
            buffer.as_mut_ptr(),
            buffer.len(),
        )
    })?;
    Ok(len as usize)
}

pub fn pwrite(fd: BorrowedFd, data: &[u8], offset: u64) -> io::Result<usize> {
    let offset = i64::try_from(offset).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `data` holds the length passed.
    let len = check(unsafe {
        libc::syscall(
            libc::SYS_pwrite64,
            fd.as_raw_fd(),
            data.as_ptr(),
            data.len(),
            offset,
        )
    })?;
    Ok(len as usize)
}

pub fn ftruncate(fd: BorrowedFd, size: u64) -> io::Result<()> {
    let size = i64::try_from(size).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: this call takes no pointer.
    check(unsafe { libc::syscall(libc::SYS_ftruncate, fd.as_raw_fd(), size) }).map(drop)
}

pub fn fchmod(fd: BorrowedFd, mode: u32) -> io::Result<()> {
    // SAFETY: this call takes no pointer.
    check(unsafe { libc::syscall(libc::SYS_fchmod, fd.as_raw_fd(), mode) }).map(drop)
}

/// Sets the access and change times of the file `fd` is, and never of a
/// path: the name it passes is always null.
pub fn futimens(fd: BorrowedFd, times: &[libc::timespec; 2]) -> io::Result<()> {
    // SAFETY: `times` is two `struct timespec`s, which outlive the call.
    check(unsafe {
        libc::syscall(
            libc::SYS_utimensat,
            fd.as_raw_fd(),
            std::ptr::null::<libc::c_char>(),
            times.as_ptr(),
            0,
        )
    })
    .map(drop)
}

pub fn fallocate(fd: BorrowedFd, mode: i32, offset: u64, len: u64) -> io::Result<()> {
    let bad = || io::Error::from_raw_os_error(libc::EINVAL);
    let offset = i64::try_from(offset).map_err(|_| bad())?;
    let len = i64::try_from(len).map_err(|_| bad())?;
    // SAFETY: this call takes no pointer.
    check(unsafe { libc::syscall(libc::SYS_fallocate, fd.as_raw_fd(), mode, offset, len) })
        .map(drop)
}

pub fn fsync(fd: BorrowedFd, data_only: bool) -> io::Result<()> {
    let call = match data_only {
        true => libc::SYS_fdatasync,
        false => libc::SYS_fsync,
    };
    // SAFETY: this call takes no pointer.
    check(unsafe { libc::syscall(call, fd.as_raw_fd()) }).map(drop)
}

/// Syncs all that the filesystem of the file `fd` holds.
pub fn syncfs(fd: BorrowedFd) -> io::Result<()> {
    // SAFETY: this call takes no pointer.
    check(unsafe { libc::syscall(libc::SYS_syncfs, fd.as_raw_fd()) }).map(drop)
}

/// Makes the directory `name` in `directory`. A name is one entry, so
/// nothing is made anywhere else.
pub fn mkdirat(directory: BorrowedFd, name: &CStr, mode: u32) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and outlives the call.
    check(unsafe {
        libc::syscall(
            libc::SYS_mkdirat,
            directory.as_raw_fd(),
            name.as_ptr(),
            mode,
        )
    })
    .map(drop)
}

pub fn unlinkat(directory: BorrowedFd, name: &CStr, flags: i32) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and outlives the call.
    check(unsafe {
        libc::syscall(
            libc::SYS_unlinkat,
            directory.as_raw_fd(),
            name.as_ptr(),
            flags,
        )
    })
    .map(drop)
}

/// Makes the special file `name` in `directory`, of `mode`'s kind.
pub fn mknodat(directory: BorrowedFd, name: &CStr, mode: u32, rdev: u64) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and outlives the call.
    check(unsafe {
        libc::syscall(
            libc::SYS_mknodat,
            directory.as_raw_fd(),
            name.as_ptr(),
            mode,
            rdev,
        )
    })
    .map(drop)
}

pub fn symlinkat(target: &CStr, directory: BorrowedFd, name: &CStr) -> io::Result<()> {
    // SAFETY: both names are NUL-terminated and outlive the call.
    check(unsafe {
        libc::syscall(
            libc::SYS_symlinkat,
            target.as_ptr(),
            directory.as_raw_fd(),
            name.as_ptr(),
        )
    })
    .map(drop)
}

/// Links `old` in `from` as `new` in `to`. A symlink is linked as itself.
pub fn linkat(from: BorrowedFd, old: &CStr, to: BorrowedFd, new: &CStr) -> io::Result<()> {
    // SAFETY: both names are NUL-terminated and outlive the call.
    check(unsafe {
        libc::syscall(
            libc::SYS_linkat,
            from.as_raw_fd(),
            old.as_ptr(),
            to.as_raw_fd(),
            new.as_ptr(),
            0,
        )
    })
    .map(drop)
}

pub fn renameat2(
    from: BorrowedFd,
    old: &CStr,
    to: BorrowedFd,
    new: &CStr,
    flags: u32,
) -> io::Result<()> {
    // SAFETY: both names are NUL-terminated and outlive the call.
    check(unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from.as_raw_fd(),
            old.as_ptr(),
            to.as_raw_fd(),
            new.as_ptr(),
            flags,
        )
    })
    .map(drop)
}

/// An open file description lock: `F_OFD_SETLK` or `F_OFD_GETLK`, which
/// never waits.
pub fn ofd_lock(fd: BorrowedFd, command: i32, lock: &mut libc::flock) -> io::Result<()> {
    // SAFETY: `lock` is a `struct flock`, which outlives the call.
    check(unsafe {
        libc::syscall(
            libc::SYS_fcntl,
            fd.as_raw_fd(),
            command,
            lock as *mut libc::flock,
        )
    })
    .map(drop)
}

pub fn flock(fd: BorrowedFd, operation: i32) -> io::Result<()> {
    // SAFETY: this call takes no pointer.
    check(unsafe { libc::syscall(libc::SYS_flock, fd.as_raw_fd(), operation) }).map(drop)
}
