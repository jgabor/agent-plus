//! Resolves the host paths of an Agentfile, by the host side of SPEC.md's
//! Paths section, and opens them without following a symlink swapped in after
//! the check. The guest side is the `agentfile` crate's.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

/// Opens a directory only to reach what it holds by name, which needs no
/// permission to list it.
#[cfg(target_os = "linux")]
pub(crate) const SEARCH: libc::c_int = libc::O_PATH | libc::O_DIRECTORY;
#[cfg(target_os = "macos")]
pub(crate) const SEARCH: libc::c_int = libc::O_SEARCH;

/// The current directory, for a call that takes an open one.
// SAFETY: `AT_FDCWD` is no descriptor that can be closed, and it isn't -1.
pub(crate) const CWD: BorrowedFd<'static> = unsafe { BorrowedFd::borrow_raw(libc::AT_FDCWD) };

/// A host path from an Agentfile, canonicalized and checked against the
/// build context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPath {
    path: PathBuf,
    outside: bool,
}

impl HostPath {
    /// Resolves `text` from an Agentfile. A relative path resolves against
    /// `context`, the directory that holds the Agentfile, `~/` against
    /// `home`, and an absolute path is used as it is. The result is
    /// canonical: `.` and `..` are resolved, and every symlink is followed,
    /// so the path must exist.
    pub fn resolve(text: &str, context: &Path, home: &Path) -> io::Result<HostPath> {
        HostPath::resolve_pinned(text, &canonical(context)?, home)
    }

    /// Resolves `text` as [`HostPath::resolve`] does, against a `context`
    /// that is canonical already, as a build recorded it. The context isn't
    /// resolved again, so a link that took its place since can't move what
    /// counts as inside it.
    pub fn resolve_pinned(text: &str, context: &Path, home: &Path) -> io::Result<HostPath> {
        let joined = if text == "~" {
            home.to_path_buf()
        } else if let Some(rest) = text.strip_prefix("~/") {
            // `~//etc` stays under home.
            home.join(rest.trim_start_matches('/'))
        } else {
            // An absolute `text` replaces `context`.
            context.join(text)
        };
        let path = canonical(&joined)?;
        let outside = !path.starts_with(context);
        Ok(HostPath { path, outside })
    }

    /// Resolves a path you typed on the command line, against the current
    /// directory if it is relative. The result is canonical, as
    /// [`HostPath::resolve`] makes it. There is no build context, so it
    /// counts as outside one.
    pub fn resolve_typed(path: &Path) -> io::Result<HostPath> {
        Ok(HostPath {
            path: canonical(path)?,
            outside: true,
        })
    }

    /// The canonical `path` in the build context, as a build recorded it. It
    /// isn't resolved again, so opening it fails if a symlink has taken the
    /// place of a directory on the way since.
    pub fn recorded(path: PathBuf) -> HostPath {
        HostPath {
            path,
            outside: false,
        }
    }

    /// The same path for an image with no build context, so it counts as
    /// outside one.
    pub fn without_context(self) -> HostPath {
        HostPath {
            outside: true,
            ..self
        }
    }

    /// The canonical path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the canonical path is outside the build context. A symlink
    /// inside the build context that points outside it counts as outside.
    pub fn outside(&self) -> bool {
        self.outside
    }

    /// Whether the canonical path is a directory. A canonical path holds no
    /// symlink, so this doesn't follow one.
    pub fn is_dir(&self) -> io::Result<bool> {
        std::fs::symlink_metadata(&self.path)
            .map(|metadata| metadata.is_dir())
            .map_err(|error| with_path(&self.path, error))
    }

    /// Opens the canonical path one component at a time from `/`, refusing
    /// a symlink at any of them. If one was swapped in after `resolve`, this
    /// fails instead of following it. Read the path only through the handle.
    /// The handle is nonblocking, which matters only for a special file.
    pub fn open(&self) -> io::Result<File> {
        self.open_with_parent().map(|(_, file)| file)
    }

    /// Opens the canonical path as `open` does, and fails unless a regular
    /// file is there, so that a read can't go on forever, as one of
    /// `/dev/zero` does.
    pub fn open_file(&self) -> io::Result<File> {
        regular(self.open()?, &self.path)
    }

    /// Opens the canonical path as `open` does, and returns the directory that
    /// it was opened in, as `open_parent` does, and then its handle.
    pub fn open_with_parent(&self) -> io::Result<(File, File)> {
        let (parent, name) = self.open_parent()?;
        // Nonblocking, so a FIFO can't hang it.
        let file = self.open_at(&parent, &name, libc::O_RDONLY | libc::O_NONBLOCK)?;
        Ok((parent, file))
    }

    /// Opens the directory that holds the canonical path the way `open`
    /// does, with only search permission, and returns it with the last
    /// name, so a caller can look at what is there before opening it. The
    /// root's name is `.`.
    pub fn open_parent(&self) -> io::Result<(File, CString)> {
        let mut names = self
            .path
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name.as_bytes()),
                // A canonical path holds only the root and names.
                _ => None,
            });
        let last = names.next_back().unwrap_or(b".");
        let mut dir = File::open("/")?;
        for name in names {
            // A directory on the way needs only search permission.
            dir = self.open_at(&dir, &c_name(name)?, SEARCH)?;
        }
        Ok((dir, c_name(last)?))
    }

    fn open_at(&self, dir: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        open_at(dir.as_fd(), name, flags).map_err(|error| match error.raw_os_error() {
            Some(libc::ELOOP) | Some(libc::ENOTDIR) => io::Error::new(
                error.kind(),
                format!(
                    "{} changed after it was checked: {error}",
                    self.path.display()
                ),
            ),
            _ => with_path(&self.path, error),
        })
    }
}

/// A file to make later, at a path that was checked now. It keeps the
/// directory that holds the path open, so the file is made there even if the
/// path leads elsewhere by then.
pub struct NewFile {
    path: PathBuf,
    dir: File,
    name: CString,
}

impl NewFile {
    /// Checks that a file can be made at `path`, and that nothing is there,
    /// not even a symlink. The file this makes to find out is removed.
    pub fn check(path: &Path) -> io::Result<NewFile> {
        let bytes = path.as_os_str().as_bytes();
        // A slash at the end stays in the name, so that making the file
        // fails as it does for the whole path.
        let named = bytes.iter().rposition(|&byte| byte != b'/').unwrap_or(0);
        let (dir, name) = match bytes[..named].iter().rposition(|&byte| byte == b'/') {
            Some(slash) => bytes.split_at(slash + 1),
            None => (&b"."[..], bytes),
        };
        let file = NewFile {
            path: path.to_owned(),
            dir: File::options()
                .read(true)
                .custom_flags(SEARCH)
                .open(OsStr::from_bytes(dir))?,
            name: c_name(name)?,
        };
        file.create()?;
        unlink_at(&file.dir, &file.name)?;
        Ok(file)
    }

    /// The path, as it was given.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Makes the file, and opens it for writing. Fails if something is there.
    pub fn create(&self) -> io::Result<File> {
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
        open_at(self.dir.as_fd(), &self.name, flags)
    }
}

/// Replaces the file `name` in `dir`, a directory that is open, with `text`,
/// as `store::replace` replaces the file at a path. The file stays in `dir`,
/// even if the path that led there leads elsewhere by then.
pub fn replace_in(dir: &File, name: &CStr, text: &[u8]) -> io::Result<()> {
    let mut id = 0;
    let (temp, mut file) = loop {
        let mut temp = b".".to_vec();
        temp.extend(name.to_bytes());
        temp.extend(format!(".{}.{id}", std::process::id()).bytes());
        let temp = c_name(&temp)?;
        match open_at(
            dir.as_fd(),
            &temp,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        ) {
            Ok(file) => break (temp, file),
            // Another writer holds the name, or a killed process left it.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => id += 1,
            Err(error) => return Err(error),
        }
    };
    let replaced = (file.write_all(text))
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            let fd = dir.as_raw_fd();
            // SAFETY: the descriptor is open, and both names are valid C
            // strings that outlive the call.
            match unsafe { libc::renameat(fd, temp.as_ptr(), fd, name.as_ptr()) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        });
    if replaced.is_err() {
        let _ = unlink_at(dir, &temp);
    }
    replaced
}

/// Removes the file `name` from `dir`.
fn unlink_at(dir: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: the descriptor is open, and the name is a valid C string that
    // outlives the call.
    match unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Opens `name` in `dir`, a directory that is open, for reading. A symlink
/// there is followed. It doesn't wait for a FIFO's writer.
pub fn open_in(dir: &File, name: &CStr) -> io::Result<File> {
    let flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY;
    openat(dir.as_fd(), name, flags, 0)
}

/// `file`, which was opened from `path`, if it is a regular file.
pub fn regular(file: File, path: &Path) -> io::Result<File> {
    let metadata = file.metadata().map_err(|error| with_path(path, error))?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} isn't a file", path.display()),
        ));
    }
    Ok(file)
}

/// Opens what is at `path`, the names beneath `dir`, a directory that
/// [`HostPath::open`] opened, for reading. Each name opens from the one
/// before it, refusing a symlink, so this reaches only what `dir` holds. It
/// doesn't wait for a FIFO's writer.
pub fn open_beneath(dir: &File, path: &Path) -> io::Result<File> {
    let (parent, name) = parent_beneath(dir, path)?;
    let flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY;
    open_at(parent.as_fd(), &name, flags)
}

/// The directory that holds `path`, reached from `dir` as [`open_beneath`]
/// reaches it, and the last name in `path`.
fn parent_beneath(dir: &File, path: &Path) -> io::Result<(File, CString)> {
    let mut names = path.components().filter_map(|component| match component {
        Component::Normal(name) => Some(name.as_bytes()),
        _ => None,
    });
    let last = c_name(names.next_back().ok_or(io::ErrorKind::NotFound)?)?;
    let mut parent = dir.try_clone()?;
    for name in names {
        parent = open_at(parent.as_fd(), &c_name(name)?, SEARCH)?;
    }
    Ok((parent, last))
}

/// Fails unless something is at `path`, the names beneath `dir`, a directory
/// that is open. It is reached as [`open_beneath`] reaches it, so the path can
/// be longer than one call takes.
pub fn find_beneath(dir: &File, path: &Path) -> io::Result<()> {
    let (parent, last) = parent_beneath(dir, path)?;
    stat_at(parent.as_fd(), &last).map(drop)
}

/// The target of the symlink at `path`, the names beneath `dir`, a directory
/// that [`HostPath::open`] opened, if one is there. It is reached as
/// [`open_beneath`] reaches it.
pub fn symlink_beneath(dir: &File, path: &Path) -> Option<PathBuf> {
    let (parent, last) = parent_beneath(dir, path).ok()?;
    let max = libc::PATH_MAX as usize;
    let target = readlink_at(parent.as_fd(), &last, max).ok()?;
    // A target as long as `max` may have been cut short, and the guest's
    // kernel can't follow it either.
    if target.len() == max {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(target)))
}

/// How many directories [`symlinks_beneath`] keeps open above the one it looks
/// at, far below the usual limits on open files, 256 on macOS and 1024 on
/// Linux.
const HELD: usize = 64;

/// Each symlink beneath the directory at `path`, the names beneath `dir`, a
/// directory that [`HostPath::open`] opened, as its own names beneath `dir`.
/// Each directory is reached as [`open_beneath`] reaches it, and there are
/// none where `path` isn't one. It asks `looks_at` about each symlink, and
/// each directory, with `true`, before it goes in, and leaves out what that
/// refuses. A directory that this process can't list is an error that names
/// it, unless this process can't go through it either.
///
/// An agent can nest directories deeper than the limit on open files, so this
/// closes those more than [`HELD`] above the one it looks at. It comes back to
/// each from the one below, so that the time grows with the number of
/// directories, or from `dir` again if the one below has moved.
pub fn symlinks_beneath(
    dir: &File,
    path: &Path,
    looks_at: impl Fn(&Path, bool) -> bool,
) -> Result<Vec<PathBuf>, (PathBuf, io::Error)> {
    let start = match path.as_os_str().is_empty() {
        true => dir.try_clone().map(|dir| (dir, c".".to_owned())),
        false => parent_beneath(dir, path),
    };
    let (parent, name) = match start {
        Ok(start) => start,
        Err(error) if unreachable(&error) => return Ok(Vec::new()),
        Err(error) => return Err((path.to_owned(), error)),
    };
    // With the device, which can't change during the walk.
    let id_of = |dir: &File| Some((dir.metadata().ok()?.dev(), directory_id(dir).ok()?));
    let mut found = Vec::new();
    // The directory that the last of `left` is, beneath `dir`.
    let mut above = path.parent().unwrap_or(path).to_owned();
    // Each directory on the way down, unless it is closed, with its id once it
    // was, and the names in it that are left to look at.
    let mut left = vec![(Some(parent), None, vec![name])];
    while let Some((held, _, names)) = left.last_mut() {
        let Some(name) = names.pop() else {
            let below = held.take();
            left.pop();
            above.pop();
            // The first has no other name, and can be above what `dir` holds.
            if left.len() > 1
                && let (Some(below), Some((held @ None, id @ Some(_), _))) =
                    (below, left.last_mut())
                && let Ok(parent) = open_at(below.as_fd(), c"..", SEARCH)
                && id_of(&parent) == *id
            {
                *held = Some(parent);
            }
            continue;
        };
        let at = match name.as_c_str() == c"." {
            true => above.clone(),
            false => above.join(OsStr::from_bytes(name.to_bytes())),
        };
        let parent = match held {
            Some(parent) => parent,
            None => match parent_beneath(dir, &at) {
                Ok((parent, _)) => held.insert(parent),
                Err(error) if unreachable(&error) => {
                    left.pop();
                    above.pop();
                    continue;
                }
                Err(error) => return Err((at, error)),
            },
        };
        let entries = match open_to_list(parent, &name) {
            Ok(None) => continue,
            Ok(Some(dir)) => crate::add::entries(&dir).map(|entries| (dir, entries)),
            Err(error) => Err(error),
        };
        let (dir, entries) = entries.map_err(|error| (at.clone(), error))?;
        let mut beneath = Vec::new();
        for (name, kind) in entries {
            let entry = Path::new(OsStr::from_bytes(name.to_bytes()));
            let symlink = match kind {
                libc::DT_LNK => true,
                libc::DT_DIR => false,
                libc::DT_UNKNOWN => symlink_beneath(&dir, entry).is_some(),
                _ => continue,
            };
            let at = at.join(entry);
            match looks_at(&at, !symlink) {
                true if symlink => found.push(at),
                true => beneath.push(name),
                false => {}
            }
        }
        if let Some(far) = left.len().checked_sub(HELD) {
            let (held, id, _) = &mut left[far];
            if let Some(dir) = held.take() {
                *id = id_of(&dir);
            }
        }
        left.push((Some(dir), None, beneath));
        above = at;
    }
    Ok(found)
}

/// Whether `error` says that a path leads to no directory this process can
/// go through.
fn unreachable(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP | libc::EACCES)
    )
}

/// Opens the directory `name` in `parent` to list it, unless there is none
/// that this process can go through.
fn open_to_list(parent: &File, name: &CStr) -> io::Result<Option<File>> {
    let parent = parent.as_fd();
    let through = || open_at(open_at(parent, name, SEARCH)?.as_fd(), c".", SEARCH);
    match open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY) {
        Ok(dir) => Ok(Some(dir)),
        Err(error) => match through() {
            Err(closed) if unreachable(&closed) => Ok(None),
            _ => Err(error),
        },
    }
}

#[cfg(test)]
thread_local! {
    /// How many times [`openat`] ran.
    static OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Opens `name` in `dir` with `flags`, refusing a symlink there. A file that
/// this makes gets the mode that `File::create` gives one.
pub(crate) fn open_at(dir: BorrowedFd, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    openat(dir, name, flags | libc::O_NOFOLLOW, 0o666)
}

/// Opens `name` in `dir` with `flags`, following a symlink there unless
/// `flags` refuses one. A file that this makes gets `mode`, less the umask.
pub(crate) fn openat(
    dir: BorrowedFd,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> io::Result<File> {
    #[cfg(test)]
    OPENS.set(OPENS.get() + 1);
    let flags = flags | libc::O_CLOEXEC;
    // SAFETY: the descriptor is open, or `CWD`, and the name is a valid C
    // string that outlives the call.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, mode) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// The status of `name` in `dir`, as itself if it is a symlink.
pub(crate) fn stat_at(dir: BorrowedFd, name: &CStr) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the descriptor is open, the name is a valid C string, and
    // `stat` has room for the result.
    let done = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if done != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstatat` succeeded, so it filled `stat`.
    Ok(unsafe { stat.assume_init() })
}

/// The status of what is open as `fd`.
pub(crate) fn fstat(fd: BorrowedFd) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the descriptor is open, and `stat` has room for the result.
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded, so it filled `stat`.
    Ok(unsafe { stat.assume_init() })
}

/// The first `max` bytes of the target of the symlink `name` in `dir`, or on
/// Linux, of `dir` itself when `name` is empty and `O_PATH` opened `dir`.
pub(crate) fn readlink_at(dir: BorrowedFd, name: &CStr, max: usize) -> io::Result<Vec<u8>> {
    let mut target = vec![0; max];
    // SAFETY: the descriptor is open, the name is a valid C string, and
    // `target` has room for the length passed.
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

/// What tells the open directory `dir` from another one that takes its path:
/// its inode number, and on Linux its creation time where the filesystem keeps
/// one, because each btrfs subvolume has the same number, and ext4 gives a
/// number out again. The device number is left out, because it can change when
/// the host starts again.
pub fn directory_id(dir: &File) -> io::Result<String> {
    let inode = dir.metadata()?.ino();
    #[cfg(target_os = "linux")]
    if let Some((seconds, nanoseconds)) = created(dir)? {
        return Ok(format!("{inode}:{seconds}.{nanoseconds:09}"));
    }
    Ok(inode.to_string())
}

/// When `file` was created, in seconds and nanoseconds, or `None` if its
/// filesystem doesn't say. The standard library can't tell with musl.
#[cfg(target_os = "linux")]
fn created(file: &File) -> io::Result<Option<(i64, u32)>> {
    let mut stat = MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: the descriptor is open, the name is a valid C string, and
    // `statx` writes one `struct statx` through the pointer.
    let read = unsafe {
        libc::syscall(
            libc::SYS_statx,
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_BTIME,
            stat.as_mut_ptr(),
        )
    };
    if read != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the struct started zeroed, and holds only integers.
    let stat = unsafe { stat.assume_init() };
    let created = stat.stx_btime;
    Ok((stat.stx_mask & libc::STATX_BTIME != 0).then_some((created.tv_sec, created.tv_nsec)))
}

fn c_name(name: &[u8]) -> io::Result<CString> {
    CString::new(name).map_err(io::Error::other)
}

fn canonical(path: &Path) -> io::Result<PathBuf> {
    path.canonicalize().map_err(|error| with_path(path, error))
}

/// `error`, from an operation on `path`, with the path in its message.
pub fn with_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    // From #4130: an agent can nest directories in a share, each beside others
    // that are still to be looked at.
    #[test]
    fn a_deep_tree_is_looked_through_with_few_opens_for_each_directory() {
        const LEVELS: usize = 2000;
        let name = format!("ap-test-paths-opens-{}", std::process::id());
        let root = std::env::temp_dir().join(name);
        let _ = store::remove_tree(&root);
        // From the bottom up, because the path of the last one is too long.
        fs::create_dir_all(root.join("m")).unwrap();
        for _ in 0..LEVELS {
            let next = root.join("next");
            for beside in ["a", "z"] {
                fs::create_dir_all(next.join(beside)).unwrap();
                symlink("to", next.join(beside).join("link")).unwrap();
            }
            fs::rename(root.join("m"), next.join("m")).unwrap();
            fs::rename(next, root.join("m")).unwrap();
        }

        let share = File::open(root.join("m")).unwrap();
        let before = OPENS.get();
        let found = symlinks_beneath(&share, Path::new(""), |_, _| true).unwrap();
        let opens = OPENS.get() - before;
        store::remove_tree(&root).unwrap();
        assert_eq!(found.len(), 2 * LEVELS);
        let directories = 3 * LEVELS + 1;
        assert!(opens < 10 * directories, "{opens} for {directories}");
    }
}
