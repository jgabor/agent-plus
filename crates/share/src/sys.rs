//! The system calls the share server makes on files. None takes a path that
//! can leave a descriptor, but [`above`] and [`stat_above`], which only go up
//! and read no more than a directory's attributes, and those in the host's own
//! module, which lead only to a file the process holds already. On Linux, each
//! is exactly the call its filter allows. [`memory_file`] is for the process
//! that starts the server.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
pub use macos::*;

/// Holds `name` beneath `directory`, following no symlink on the way or at
/// the end, and returns what `fstat` says of it. It reads nothing.
pub fn hold(directory: BorrowedFd, name: &CStr) -> io::Result<(Held, Stat)> {
    let (above, last) = walk(directory, name)?;
    let from = above.as_ref().map_or(directory, AsFd::as_fd);
    hold_entry(from, last.as_c_str())
}

/// Opens `name` beneath `directory`, following no symlink on the way. With
/// Linux's `O_PATH`, a symlink at the end opens as itself.
pub fn open_beneath(directory: BorrowedFd, name: &CStr, flags: i32) -> io::Result<OwnedFd> {
    let (above, last) = walk(directory, name)?;
    let from = above.as_ref().map_or(directory, AsFd::as_fd);
    openat(from, last.as_c_str(), flags, 0)
}

/// Opens `name` beneath `directory` as [`open_beneath`] does, and with
/// `O_CREAT`, makes it with `mode` if it is missing.
pub fn create_beneath(
    directory: BorrowedFd,
    name: &CStr,
    flags: i32,
    mode: u32,
) -> io::Result<OwnedFd> {
    // A name that ends in a slash can't be made a file, once the way to it
    // opens.
    let bytes = name.to_bytes();
    if let Some(at) = bytes.iter().rposition(|&byte| byte != b'/')
        && at + 1 < bytes.len()
    {
        let way =
            CString::new(&bytes[..=at]).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        walk(directory, &way)?;
        return Err(io::Error::from_raw_os_error(libc::EISDIR));
    }
    let (above, last) = walk(directory, name)?;
    let from = above.as_ref().map_or(directory, AsFd::as_fd);
    openat(from, last.as_c_str(), flags | libc::O_CREAT, mode)
}

/// The most directories that [`above`] and [`stat_above`] go up at once.
/// Each call looks up every `..` in its path again, so a walk further up
/// opens the directory it reached and goes on from there. Measured, a walk
/// that does so every 8 to 12 directories is the cheapest.
pub const MOST_LEVELS: usize = 12;

/// The directory `levels` above `directory`, opened so that it
/// reads nothing. Above the top of the tree is the top itself.
pub fn above(directory: BorrowedFd, levels: usize) -> io::Result<OwnedFd> {
    up(levels, |path| openat(directory, path, BASE, 0))
}

/// What `fstat` says of the directory that [`above`] opens, read without
/// opening it.
pub fn stat_above(directory: BorrowedFd, levels: usize) -> io::Result<Stat> {
    up(levels, |path| statat(directory, path))
}

/// What `fstat` says of the one entry `name` in `directory`, read without
/// opening it. A symlink is read as itself. Neither the filter nor Landlock
/// checks the name, and it shows no more than `fstat` after an `O_PATH`
/// open, which Landlock doesn't check either.
pub fn stat_entry(directory: BorrowedFd, name: &[u8]) -> io::Result<Stat> {
    if name.contains(&b'/') {
        return Err(io::Error::from_raw_os_error(libc::EXDEV));
    }
    statat(directory, component(name)?.as_c_str())
}

/// Calls `call` with a path of `levels` names, each `..`.
fn up<T>(levels: usize, call: impl FnOnce(&CStr) -> io::Result<T>) -> io::Result<T> {
    if !(1..=MOST_LEVELS).contains(&levels) {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut path = [0; 3 * MOST_LEVELS];
    for name in path.as_chunks_mut::<3>().0.iter_mut().take(levels) {
        *name = *b"../";
    }
    path[3 * levels - 1] = 0;
    // It holds a NUL, where the last name ends.
    call(CStr::from_bytes_until_nul(&path).unwrap_or_default())
}

/// Opens each directory on the way to `name`'s last component, one at a
/// time, so no component is a symlink, `..`, or a path from the top. Returns
/// the directory the last component is in, unless it is `directory` itself,
/// and that component. It allocates nothing, so the times process can walk
/// too.
fn walk(directory: BorrowedFd, name: &CStr) -> io::Result<(Option<OwnedFd>, Component)> {
    let name = name.to_bytes();
    if name.starts_with(b"/") {
        return Err(io::Error::from_raw_os_error(libc::EXDEV));
    }
    // A name that ends in a slash names a directory, as `.` in it does.
    let trailing = name.ends_with(b"/").then_some(&b"."[..]);
    let mut components = (name.split(|&byte| byte == b'/'))
        .filter(|c| !c.is_empty())
        .chain(trailing);
    let mut last = components.next().unwrap_or_default();
    let mut above: Option<OwnedFd> = None;
    for next in components {
        let from = above.as_ref().map_or(directory, AsFd::as_fd);
        let step = component(last)?;
        above = Some(openat(from, step.as_c_str(), BASE, 0)?);
        last = next;
    }
    Ok((above, component(last)?))
}

/// The longest component that a name may have, on each host.
const NAME_MAX: usize = 255;

/// One component of a name, NUL-terminated, and no longer than the kernel
/// takes.
struct Component([u8; NAME_MAX + 1]);

impl Component {
    fn as_c_str(&self) -> &CStr {
        // It holds a NUL, as `component` made it.
        CStr::from_bytes_until_nul(&self.0).unwrap_or_default()
    }
}

fn component(name: &[u8]) -> io::Result<Component> {
    let error = match name {
        b".." => libc::EXDEV,
        // It came from a `CStr`, so it holds no NUL.
        name if name.contains(&0) => libc::EINVAL,
        name if name.len() > NAME_MAX => libc::ENAMETOOLONG,
        name => {
            let mut component = Component([0; NAME_MAX + 1]);
            component.0[..name.len()].copy_from_slice(name);
            return Ok(component);
        }
    };
    Err(io::Error::from_raw_os_error(error))
}

/// Opens the one entry `name` in `directory`, never following it if it is a
/// symlink. The filter reads these flags, and refuses access mode 3, which
/// asks for neither reading nor writing, so Landlock would check nothing.
/// A symlink where a directory is asked for fails with `ELOOP`.
fn openat(directory: BorrowedFd, name: &CStr, flags: i32, mode: u32) -> io::Result<OwnedFd> {
    let flags = flags | libc::O_NOFOLLOW;
    match open(directory, name, flags, mode) {
        Ok(fd) => Ok(fd),
        Err(error)
            if error.raw_os_error() == Some(libc::ENOTDIR)
                && flags & libc::O_DIRECTORY != 0
                && is_symlink(directory, name) =>
        {
            Err(io::Error::from_raw_os_error(libc::ELOOP))
        }
        Err(error) => Err(error),
    }
}

pub fn pread(fd: BorrowedFd, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    let offset = i64::try_from(offset).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `buffer` has room for the length passed.
    let len = unsafe {
        libc::pread(
            fd.as_raw_fd(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            offset,
        )
    };
    usize::try_from(len).map_err(|_| io::Error::last_os_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    /// The flags to open each name with.
    #[cfg(target_os = "linux")]
    const FLAGS: [i32; 5] = [
        libc::O_RDONLY,
        libc::O_RDONLY | libc::O_NOFOLLOW,
        libc::O_RDONLY | libc::O_DIRECTORY,
        libc::O_PATH | libc::O_NOFOLLOW,
        libc::O_PATH | libc::O_DIRECTORY,
    ];
    #[cfg(target_os = "macos")]
    const FLAGS: [i32; 5] = [
        libc::O_RDONLY,
        libc::O_RDONLY | libc::O_NOFOLLOW,
        libc::O_RDONLY | libc::O_DIRECTORY,
        libc::O_EVTONLY | libc::O_NOFOLLOW,
        BASE,
    ];

    /// The kernel's own `openat2`, staying beneath `directory` and
    /// following no symlink, which the walk must match.
    #[cfg(target_os = "linux")]
    fn oracle(directory: BorrowedFd, name: &CStr, flags: i32) -> io::Result<OwnedFd> {
        let how = [(flags | libc::O_CLOEXEC) as u64, 0, 0x02 | 0x04 | 0x08];
        // SAFETY: `name` and `how`, a `struct open_how`, outlive the call.
        let fd = linux::check(unsafe {
            libc::syscall(
                libc::SYS_openat2,
                directory.as_raw_fd(),
                name.as_ptr(),
                how.as_ptr(),
                size_of_val(&how),
            )
        })?;
        // SAFETY: the descriptor is new, and nothing else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
    }

    /// The kernel's own walk, staying beneath `directory` and following no
    /// symlink, which the server's must match.
    #[cfg(target_os = "macos")]
    fn oracle(directory: BorrowedFd, name: &CStr, flags: i32) -> io::Result<OwnedFd> {
        // From `<sys/fcntl.h>`, in macOS 26 and newer.
        const O_RESOLVE_BENEATH: i32 = 0x1000;
        // It takes only one of the flags that follow no symlink.
        let flags = flags & !libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let flags = flags | libc::O_NOFOLLOW_ANY | O_RESOLVE_BENEATH;
        // SAFETY: `name` is NUL-terminated and outlives the call.
        match unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags, 0o600) } {
            -1 => Err(match io::Error::last_os_error() {
                // Its error for a path that leaves the directory.
                error if error.raw_os_error() == Some(libc::ENOTCAPABLE) => {
                    io::Error::from_raw_os_error(libc::EXDEV)
                }
                error => error,
            }),
            // SAFETY: the descriptor is new, and nothing else owns it.
            fd => Ok(unsafe { OwnedFd::from_raw_fd(fd) }),
        }
    }

    fn outcome(opened: io::Result<OwnedFd>) -> Result<(u64, u64), i32> {
        match opened {
            Ok(fd) => {
                let stat = fstat(fd.as_fd()).unwrap();
                Ok((stat.st_dev, stat.st_ino))
            }
            Err(error) => Err(error.raw_os_error().unwrap()),
        }
    }

    #[test]
    fn opening_beneath_a_directory_matches_the_kernel_s_walk() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/sys-test")
            .join(std::process::id().to_string());
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("root/dir")).unwrap();
        fs::write(base.join("root/hello.txt"), "hello").unwrap();
        fs::write(base.join("root/dir/nested.txt"), "nested").unwrap();
        fs::write(base.join("outside"), "outside").unwrap();
        symlink("hello.txt", base.join("root/link")).unwrap();
        symlink("dir", base.join("root/dirlink")).unwrap();
        symlink("../outside", base.join("root/escape")).unwrap();
        let root = File::open(base.join("root")).unwrap();
        let names = [
            ".",
            "hello.txt",
            "dir",
            "dir/nested.txt",
            "dir//nested.txt",
            "./dir/nested.txt",
            "link",
            "dirlink",
            "dirlink/nested.txt",
            "escape",
            "hello.txt/",
            "hello.txt/x",
            "dir/",
            "link/",
            "dirlink/",
            "missing",
            "missing/x",
            "..",
            "../outside",
            "/etc/hostname",
            "",
        ];
        // A component as long as the kernel takes, and one longer.
        let long = ["x".repeat(255), "x".repeat(256)];
        let long = long
            .iter()
            .flat_map(|x| [x.clone(), format!("dir/{x}"), format!("{x}/x")]);
        let mut checked = 0;
        for name in names.map(str::to_owned).into_iter().chain(long) {
            let name = CString::new(name).unwrap();
            for flags in FLAGS {
                let walked = outcome(open_beneath(root.as_fd(), &name, flags));
                let expected = outcome(oracle(root.as_fd(), &name, flags));
                assert_eq!(walked, expected, "{name:?} {flags:#o}");
                checked += 1;
            }
        }
        // Making a file beneath it, too.
        for name in [
            "made",
            "dir/made",
            "link",
            "dirlink/made",
            "made/",
            "dir/made/",
            "missing/made/",
            "dir/",
            "../made",
        ] {
            // macOS has its own error for a new file's name that ends in a
            // slash, which no request holds.
            if cfg!(target_os = "macos") && name.ends_with('/') {
                continue;
            }
            let name = CString::new(name).unwrap();
            let flags = libc::O_WRONLY | libc::O_EXCL;
            let walked = outcome(create_beneath(root.as_fd(), &name, flags, 0o600));
            if walked.is_ok() {
                fs::remove_file(base.join("root").join(name.to_str().unwrap())).unwrap();
            }
            let how = flags | libc::O_CREAT;
            let expected = outcome(oracle(root.as_fd(), &name, how)).map(|_| ());
            assert_eq!(walked.map(|_| ()), expected, "{name:?}");
            if expected.is_ok() {
                fs::remove_file(base.join("root").join(name.to_str().unwrap())).unwrap();
            }
            checked += 1;
        }
        let _ = fs::remove_dir_all(&base);
        assert_eq!(checked, if cfg!(target_os = "macos") { 140 } else { 144 });
    }
}
