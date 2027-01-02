//! A guest's view of a share: FUSE requests as a guest's kernel, or a
//! guest that took its kernel over, would send them, and a tree to share.

#![allow(dead_code, reason = "each test binary uses only some of this module")]

use share::{Mode, Root, Server};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use vmm::deadline::Deadline;
use vmm::fs::{Relay, Server as _};

pub const CANARY: &[u8] = b"a host file outside the share";
pub const INSIDE: &[u8] = b"inside the share";

pub const LOOKUP: u32 = 1;
pub const FORGET: u32 = 2;
pub const GETATTR: u32 = 3;
pub const READLINK: u32 = 5;
pub const OPEN: u32 = 14;
pub const READ: u32 = 15;
pub const STATFS: u32 = 17;
pub const RELEASE: u32 = 18;
pub const FSYNC: u32 = 20;
pub const INIT: u32 = 26;
pub const OPENDIR: u32 = 27;
pub const READDIR: u32 = 28;
pub const FSYNCDIR: u32 = 30;
pub const BATCH_FORGET: u32 = 42;
pub const WRITES: [u32; 17] = [
    4, 6, 8, 9, 10, 11, 12, 13, 16, 21, 24, 35, 43, 45, 47, 48, 51,
];

/// Types of filesystem, from `<linux/magic.h>`.
pub const VFAT: u32 = 0x4d44;
pub const EXFAT: u32 = 0x2011_bab0;
/// The server's own number for msdos, which has vfat's type.
pub const MSDOS: u32 = 1 << 16 | VFAT;

pub const ENOENT: i32 = 2;
pub const EBADF: i32 = 9;
pub const ENODEV: i32 = 19;
pub const ENOTDIR: i32 = 20;
pub const EINVAL: i32 = 22;
pub const EROFS: i32 = 30;
pub const ENOSYS: i32 = 38;
pub const ELOOP: i32 = 40;
pub const ESTALE: i32 = 116;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_TRUNC: u32 = 0o1000;
pub const O_APPEND: u32 = 0o2000;
pub const S_IFMT: u32 = 0o170_000;
pub const S_IFLNK: u32 = 0o120_000;
pub const S_IFDIR: u32 = 0o040_000;
pub const S_IFREG: u32 = 0o100_000;

#[cfg(target_os = "linux")]
/// Whether this process has one thread. The filter a server installs
/// confines every thread of its process, so a thread of the test harness
/// would die at its next call that the filter refuses.
fn alone() -> bool {
    fs::read_dir("/proc/self/task").unwrap().count() == 1
}

#[cfg(target_os = "linux")]
/// The body of a server's process, which a test starts by running its own
/// program again with `var` set. A function in `.init_array` calls this
/// before the test harness starts, so that the process has one thread, as
/// it does in `ap`. If `var` is set, this runs `serve` with its value, and
/// ends the process with the status `serve` returns. Otherwise it returns.
pub fn server_process(var: &str, serve: impl FnOnce(String) -> u8) {
    let Some(value) = env::var_os(var) else {
        return;
    };
    vmm::confine::own_process(|| {
        assert!(alone(), "the server's process has threads it doesn't own");
        i32::from(serve(value.into_string().unwrap()))
    });
}

#[cfg(target_os = "linux")]
/// A call that moves this process into a new user namespace, and into the
/// other new namespaces `flags` names, where this process's user and group
/// have the uid and gid `inside`. The call allocates nothing, so a forked
/// child can make it.
pub fn user_namespace(
    flags: libc::c_int,
    inside: (u32, u32),
) -> impl Fn() -> io::Result<()> + Send + Sync + 'static {
    // SAFETY: both calls take nothing, and can't fail.
    let me = unsafe { (libc::geteuid(), libc::getegid()) };
    let uid_line = format!("{} {} 1\n", inside.0, me.0);
    let gid_line = format!("{} {} 1\n", inside.1, me.1);
    move || {
        // SAFETY: this call takes only flags.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER | flags) } != 0 {
            return Err(io::Error::last_os_error());
        }
        write_proc(c"/proc/self/setgroups", b"deny")?;
        write_proc(c"/proc/self/uid_map", uid_line.as_bytes())?;
        write_proc(c"/proc/self/gid_map", gid_line.as_bytes())
    }
}

#[cfg(target_os = "linux")]
/// Writes `data` to `path` without allocating.
fn write_proc(path: &std::ffi::CStr, data: &[u8]) -> io::Result<()> {
    // SAFETY: both pointers are valid for the lengths given, and the
    // descriptor is closed before returning.
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let written = libc::write(fd, data.as_ptr().cast(), data.len());
        let error = io::Error::last_os_error();
        libc::close(fd);
        match usize::try_from(written) {
            Ok(written) if written == data.len() => Ok(()),
            Ok(_) => Err(io::Error::from_raw_os_error(libc::EIO)),
            Err(_) => Err(error),
        }
    }
}

/// Limits this process to `now` open files, which it can raise to `most`,
/// or if that is `None`, as far as it could before.
pub fn limit_open_files(now: libc::rlim_t, most: Option<libc::rlim_t>) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls read or write only `limit`.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
        limit.rlim_cur = now;
        limit.rlim_max = most.unwrap_or(limit.rlim_max);
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
    }
}

/// A directory tree with a share's root and a host file beside it.
pub struct Tree {
    pub base: PathBuf,
    pub root: PathBuf,
    pub secret: PathBuf,
}

impl Tree {
    pub fn new(label: &str) -> Self {
        let base = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("share-{label}-{}", std::process::id()));
        remove(&base);
        let root = base.join("root");
        let secret = base.join("outside/secret");
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::create_dir_all(base.join("outside")).unwrap();
        fs::write(&secret, CANARY).unwrap();
        fs::write(root.join("hello.txt"), INSIDE).unwrap();
        fs::write(root.join("dir/nested.txt"), b"nested").unwrap();
        symlink("hello.txt", root.join("link")).unwrap();
        symlink("../outside/secret", root.join("escape")).unwrap();
        symlink(&secret, root.join("absolute")).unwrap();
        symlink("../outside", root.join("dirlink")).unwrap();
        Tree { base, root, secret }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        remove(&self.base);
    }
}

/// Removes `path`, after giving you back each directory under it that a
/// test, even one that failed, left you unable to list or change.
fn remove(path: &Path) {
    writable(path);
    let _ = fs::remove_dir_all(path);
}

fn writable(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    for entry in fs::read_dir(path).into_iter().flatten().flatten() {
        writable(&entry.path());
    }
}

/// A guest's view: requests go through the device's relay to a server on a
/// thread of its own, as they go to the share server's process.
pub struct Guest {
    pub relay: Relay,
    pub unique: u64,
    /// The thread in the guest that asks, or 0 for a request with none.
    pub pid: u32,
    pub server: Option<JoinHandle<()>>,
}

/// What came back: the error, and the payload.
pub type Reply = (i32, Vec<u8>);

/// Held while a server is made. A copy-on-write share's server forks, and
/// until the child closes what it doesn't keep, it holds a copy of every
/// descriptor of this process, and so every lock taken through one. `ap`
/// makes a server in a process of its own, with one thread.
static STARTING: RwLock<()> = RwLock::new(());

/// Held by a test that checks a lock is gone once it lets it go, or that a
/// socket is closed, so that no server is made meanwhile.
pub fn no_server_starts() -> RwLockReadGuard<'static, ()> {
    STARTING.read().unwrap_or_else(PoisonError::into_inner)
}

/// The server that `make` makes, while no other is made.
pub fn start(make: impl FnOnce() -> Server) -> Server {
    let _starting = STARTING.write().unwrap_or_else(PoisonError::into_inner);
    make()
}

impl Guest {
    pub fn new(root: &Path) -> Self {
        Self::with(root, Mode::ReadOnly)
    }

    pub fn with(root: &Path, mode: Mode) -> Self {
        let root = OwnedFd::from(File::open(root).unwrap());
        Self::serving(Root::new(root, mode))
    }

    /// A guest of a copy-on-write share of the file `name` in `directory`,
    /// which keeps the agent's changes in `pending`, a new directory.
    pub fn cow_file(directory: &Path, name: &str, pending: &Path) -> Self {
        fs::create_dir(pending).unwrap();
        let pending = OwnedFd::from(File::open(pending).unwrap());
        Self::file(directory, name, Mode::CopyOnWrite(pending))
    }

    /// A guest of the file share of `name` in `directory`.
    pub fn file(directory: &Path, name: &str, mode: Mode) -> Self {
        let directory = OwnedFd::from(File::open(directory).unwrap());
        let name = CString::new(name).unwrap();
        Self::serving(Root::file(directory, name, mode))
    }

    pub fn serving(root: Root) -> Self {
        Self::made(move || Server::new(vec![root]).unwrap())
    }

    /// A guest of the server `make` makes, on the thread that serves it.
    /// It returns once the server is made. The process may then hold as
    /// many descriptors as the share server's process may.
    pub fn made(make: impl FnOnce() -> Server + Send + 'static) -> Self {
        share::raise_descriptor_limit();
        let (mine, theirs) = UnixStream::pair().unwrap();
        let (ready, started) = mpsc::channel();
        let server = thread::spawn(move || {
            let mut server = start(make);
            let _ = ready.send(());
            let mut theirs = theirs;
            share::serve(&mut theirs, &mut server).unwrap();
        });
        // A server that panicked sends nothing, and the guest's first call
        // fails.
        let _ = started.recv();
        let mut guest = Self::over(OwnedFd::from(mine));
        guest.server = Some(server);
        guest
    }

    /// A guest of the server at the other end of `socket`, which runs on
    /// its own.
    pub fn over(socket: OwnedFd) -> Self {
        let deadline = Deadline::after(Duration::from_secs(60));
        let mut guest = Guest {
            relay: Relay::new(socket, deadline).unwrap(),
            unique: 0,
            pid: 0,
            server: None,
        };
        let mut init = Vec::new();
        for value in [7u32, 41, 1 << 17, u32::MAX] {
            init.extend(value.to_le_bytes());
        }
        init.resize(64, 0);
        let (error, payload) = guest.call(INIT, 0, &init);
        assert_eq!(error, 0);
        assert_eq!(payload.len(), 64);
        guest
    }

    pub fn raw(&mut self, share: u32, request: &[u8]) -> Vec<u8> {
        self.relay.call(share, request).unwrap()
    }

    pub fn call_share(&mut self, share: u32, opcode: u32, node: u64, body: &[u8]) -> Reply {
        self.answer(share, opcode, node, body).unwrap()
    }

    /// The server's answer to a request, or what failed the relay, as a
    /// server that stopped does.
    pub fn answer(&mut self, share: u32, opcode: u32, node: u64, body: &[u8]) -> io::Result<Reply> {
        self.unique += 2;
        let mut request = Vec::new();
        request.extend(((40 + body.len()) as u32).to_le_bytes());
        request.extend(opcode.to_le_bytes());
        request.extend(self.unique.to_le_bytes());
        request.extend(node.to_le_bytes());
        request.extend([0; 8]);
        request.extend(self.pid.to_le_bytes());
        request.extend([0; 4]);
        request.extend(body);
        let answer = self.relay.call(share, &request)?;
        if answer.is_empty() {
            return Ok((0, answer));
        }
        assert_eq!(
            u32::from_le_bytes(answer[..4].try_into().unwrap()) as usize,
            answer.len()
        );
        assert_eq!(answer[8..16], self.unique.to_le_bytes());
        let error = -i32::from_le_bytes(answer[4..8].try_into().unwrap());
        Ok((error, answer[16..].to_vec()))
    }

    pub fn call(&mut self, opcode: u32, node: u64, body: &[u8]) -> Reply {
        self.call_share(0, opcode, node, body)
    }

    pub fn lookup(&mut self, parent: u64, name: &[u8]) -> Result<(u64, u32), i32> {
        let mut body = name.to_vec();
        body.push(0);
        match self.call(LOOKUP, parent, &body) {
            (0, entry) => {
                let node = u64::from_le_bytes(entry[..8].try_into().unwrap());
                // The mode, in the attributes after the entry's 40 bytes.
                let mode = u32::from_le_bytes(entry[40 + 60..40 + 64].try_into().unwrap());
                Ok((node, mode))
            }
            (error, _) => Err(error),
        }
    }

    pub fn open(&mut self, node: u64, flags: u32) -> Result<u64, i32> {
        let mut body = flags.to_le_bytes().to_vec();
        body.extend([0; 4]);
        match self.call(OPEN, node, &body) {
            (0, out) => Ok(u64::from_le_bytes(out[..8].try_into().unwrap())),
            (error, _) => Err(error),
        }
    }

    pub fn read(&mut self, opcode: u32, handle: u64, offset: u64, size: u32) -> Reply {
        let mut body = handle.to_le_bytes().to_vec();
        body.extend(offset.to_le_bytes());
        body.extend(size.to_le_bytes());
        body.extend([0; 20]);
        self.call(opcode, 0, &body)
    }

    /// Looks up a path one name at a time, opens it, and reads it.
    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>, i32> {
        let mut node = 1;
        for name in path.split('/') {
            node = self.lookup(node, name.as_bytes())?.0;
        }
        let handle = self.open(node, 0)?;
        let (error, data) = self.read(READ, handle, 0, 4096);
        self.read(RELEASE, handle, 0, 0);
        match error {
            0 => Ok(data),
            error => Err(error),
        }
    }

    pub fn opendir(&mut self, node: u64) -> Result<u64, i32> {
        match self.call(OPENDIR, node, &[0; 8]) {
            (0, out) => Ok(u64::from_le_bytes(out[..8].try_into().unwrap())),
            (error, _) => Err(error),
        }
    }

    pub fn list(&mut self, node: u64) -> BTreeSet<String> {
        self.list_inodes(node).into_keys().collect()
    }

    /// The name of each entry of a directory, and the inode number its
    /// listing gives it.
    pub fn list_inodes(&mut self, node: u64) -> BTreeMap<String, u64> {
        let handle = self.opendir(node).unwrap();
        let mut entries = BTreeMap::new();
        let mut offset = 0;
        loop {
            // A small size, so the listing takes several requests.
            let (error, out) = self.read(READDIR, handle, offset, 80);
            assert_eq!(error, 0);
            if out.is_empty() {
                return entries;
            }
            let mut at = 0;
            while at < out.len() {
                let inode = u64::from_le_bytes(out[at..at + 8].try_into().unwrap());
                offset = u64::from_le_bytes(out[at + 8..at + 16].try_into().unwrap());
                let len = u32::from_le_bytes(out[at + 16..at + 20].try_into().unwrap()) as usize;
                let name = String::from_utf8(out[at + 24..at + 24 + len].to_vec()).unwrap();
                entries.insert(name, inode);
                at += (24 + len).next_multiple_of(8);
            }
        }
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        // Closing the relay ends the server's loop. macOS makes no relay over
        // a socket whose other end is closed.
        let (mine, _theirs) = UnixStream::pair().unwrap();
        self.relay = Relay::new(OwnedFd::from(mine), Deadline::after(Duration::ZERO)).unwrap();
        if let Some(server) = self.server.take() {
            server.join().unwrap();
        }
    }
}

/// The opcode and body that rename `old`, in a directory, to `new` in the
/// directory `to`, with `flags`.
fn renaming(old: &[u8], to: u64, new: &[u8], flags: u32) -> (u32, Vec<u8>) {
    let mut body = to.to_le_bytes().to_vec();
    let opcode = match flags {
        0 => RENAME,
        _ => {
            body.extend(flags.to_le_bytes());
            body.extend([0; 4]);
            RENAME2
        }
    };
    body.extend(named(old));
    body.extend(named(new));
    (opcode, body)
}

pub fn kind(mode: u32) -> u32 {
    mode & S_IFMT
}

pub const SETATTR: u32 = 4;
pub const SYMLINK: u32 = 6;
pub const MKNOD: u32 = 8;
pub const MKDIR: u32 = 9;
pub const UNLINK: u32 = 10;
pub const RMDIR: u32 = 11;
pub const RENAME: u32 = 12;
pub const LINK: u32 = 13;
pub const SETXATTR: u32 = 21;
pub const WRITE: u32 = 16;
pub const FLUSH: u32 = 25;
pub const GETLK: u32 = 31;
pub const SETLK: u32 = 32;
pub const SETLKW: u32 = 33;
pub const CREATE: u32 = 35;
pub const RENAME2: u32 = 45;
pub const EPERM: i32 = 1;
pub const EAGAIN: i32 = 11;
pub const EEXIST: i32 = 17;
pub const EOPNOTSUPP: i32 = 95;
pub const O_EXCL: u32 = 0o200;
pub const FATTR_MODE: u32 = 1;
pub const FATTR_UID: u32 = 2;
pub const FATTR_SIZE: u32 = 8;
pub const FATTR_MTIME: u32 = 32;
pub const POSIX_LOCKS: u32 = 1 << 1;
pub const FLOCK_LOCKS: u32 = 1 << 10;
pub const LK_FLOCK: u32 = 1;
pub const F_RDLCK: u32 = 0;
pub const F_WRLCK: u32 = 1;
pub const F_UNLCK: u32 = 2;
pub const RENAME_NOREPLACE: u32 = 1;
pub const RENAME_EXCHANGE: u32 = 2;

pub fn named(name: &[u8]) -> Vec<u8> {
    let mut body = name.to_vec();
    body.push(0);
    body
}

/// The type and mode the guest sees of `node`.
pub fn mode_of(guest: &mut Guest, node: u64) -> u32 {
    let (error, attr) = guest.call(GETATTR, node, &[0; 16]);
    assert_eq!(error, 0);
    u32::from_le_bytes(attr[16 + 60..16 + 64].try_into().unwrap())
}

pub fn node_of(entry: &[u8]) -> u64 {
    u64::from_le_bytes(entry[..8].try_into().unwrap())
}

/// The ways an agent changes a file in a share, as the guest's kernel
/// sends them.
impl Guest {
    pub fn walk(&mut self, path: &str) -> Result<u64, i32> {
        let mut node = 1;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            node = self.lookup(node, name.as_bytes())?.0;
        }
        Ok(node)
    }

    /// The inode number an `fstat` of the guest's gives for `node`.
    pub fn inode(&mut self, node: u64) -> u64 {
        let (error, attr) = self.call(GETATTR, node, &[0; 16]);
        assert_eq!(error, 0, "{node}");
        u64::from_le_bytes(attr[16..24].try_into().unwrap())
    }

    /// The size the guest sees of `node`: by itself, as an `fstat` or a `stat`
    /// asks, or by `handle`, as the guest's kernel asks before a read.
    pub fn size(&mut self, node: u64, handle: Option<u64>) -> Result<u64, i32> {
        // `struct fuse_getattr_in`, with `FUSE_GETATTR_FH` for a handle.
        let mut body = u64::from(handle.is_some()).to_le_bytes().to_vec();
        body.extend(handle.unwrap_or(0).to_le_bytes());
        match self.call(GETATTR, node, &body) {
            (0, attr) => Ok(u64::from_le_bytes(attr[24..32].try_into().unwrap())),
            (error, _) => Err(error),
        }
    }

    /// The inode number that a `stat` of `path` gives the guest, which forgets
    /// the file afterwards, as its kernel does with one that nothing uses.
    pub fn inode_of(&mut self, path: &str) -> u64 {
        let node = self.walk(path).unwrap();
        let inode = self.inode(node);
        self.call(FORGET, node, &u64::MAX.to_le_bytes());
        inode
    }

    /// Creates `name` in `parent`, and returns its node and handle.
    pub fn create(&mut self, parent: u64, name: &[u8], flags: u32) -> Result<(u64, u64), i32> {
        let mut body = Vec::new();
        for value in [flags | O_RDWR, 0o644, 0o022, 0] {
            body.extend(value.to_le_bytes());
        }
        body.extend(named(name));
        match self.call(CREATE, parent, &body) {
            (0, out) => {
                assert_eq!(out.len(), 128 + 16);
                let handle = u64::from_le_bytes(out[128..136].try_into().unwrap());
                Ok((node_of(&out), handle))
            }
            (error, _) => Err(error),
        }
    }

    pub fn write(&mut self, handle: u64, offset: u64, data: &[u8]) -> Result<u32, i32> {
        let mut body = handle.to_le_bytes().to_vec();
        body.extend(offset.to_le_bytes());
        body.extend((data.len() as u32).to_le_bytes());
        body.extend([0; 20]);
        body.extend(data);
        match self.call(WRITE, 0, &body) {
            (0, out) => Ok(u32::from_le_bytes(out[..4].try_into().unwrap())),
            (error, _) => Err(error),
        }
    }

    pub fn release(&mut self, handle: u64) {
        self.read(RELEASE, handle, 0, 0);
    }

    /// Opens a path for writing, writes `data` over it, and closes it.
    pub fn overwrite(&mut self, path: &str, data: &[u8]) -> Result<(), i32> {
        let node = self.walk(path)?;
        let handle = self.open(node, O_WRONLY | O_TRUNC)?;
        let written = self.write(handle, 0, data);
        self.release(handle);
        written.map(|_| ())
    }

    pub fn mkdir(&mut self, parent: u64, name: &[u8]) -> Result<u64, i32> {
        let mut body = 0o755u32.to_le_bytes().to_vec();
        body.extend(0o022u32.to_le_bytes());
        body.extend(named(name));
        match self.call(MKDIR, parent, &body) {
            (0, out) => Ok(node_of(&out)),
            (error, _) => Err(error),
        }
    }

    pub fn symlink(&mut self, parent: u64, name: &[u8], target: &[u8]) -> Result<u64, i32> {
        let mut body = named(name);
        body.extend(named(target));
        match self.call(SYMLINK, parent, &body) {
            (0, out) => Ok(node_of(&out)),
            (error, _) => Err(error),
        }
    }

    pub fn link(&mut self, node: u64, parent: u64, name: &[u8]) -> Result<u64, i32> {
        let mut body = node.to_le_bytes().to_vec();
        body.extend(named(name));
        match self.call(LINK, parent, &body) {
            (0, out) => Ok(node_of(&out)),
            (error, _) => Err(error),
        }
    }

    pub fn remove(&mut self, opcode: u32, parent: u64, name: &[u8]) -> i32 {
        self.call(opcode, parent, &named(name)).0
    }

    pub fn rename(&mut self, from: u64, old: &[u8], to: u64, new: &[u8], flags: u32) -> i32 {
        let (opcode, body) = renaming(old, to, new, flags);
        self.call(opcode, from, &body).0
    }

    /// Renames as [`Guest::rename`] does, through a server that may stop on
    /// the way. Returns the error it answers, or `None` once it stopped and
    /// its thread ended.
    pub fn rename_or_stop(
        &mut self,
        from: u64,
        old: &[u8],
        to: u64,
        new: &[u8],
        flags: u32,
    ) -> Option<i32> {
        let (opcode, body) = renaming(old, to, new, flags);
        self.call_or_stop(opcode, from, &body)
    }

    /// Removes as [`Guest::remove`] does, through a server that may stop on
    /// the way, and returns what [`Guest::rename_or_stop`] does.
    pub fn remove_or_stop(&mut self, opcode: u32, parent: u64, name: &[u8]) -> Option<i32> {
        self.call_or_stop(opcode, parent, &named(name))
    }

    fn call_or_stop(&mut self, opcode: u32, node: u64, body: &[u8]) -> Option<i32> {
        match self.answer(0, opcode, node, body) {
            Ok((error, _)) => Some(error),
            Err(_) => {
                let server = self.server.take().expect("the server has a thread");
                assert!(server.join().is_err(), "the server ended with no panic");
                None
            }
        }
    }

    pub fn setattr(&mut self, node: u64, valid: u32, size: u64, mode: u32) -> i32 {
        let mut body = valid.to_le_bytes().to_vec();
        body.extend([0; 4]);
        body.extend(0u64.to_le_bytes());
        body.extend(size.to_le_bytes());
        body.extend([0; 8 * 4 + 4 * 3]);
        body.extend(mode.to_le_bytes());
        body.extend([0; 4 * 4]);
        assert_eq!(body.len(), 88);
        self.call(SETATTR, node, &body).0
    }

    pub fn setxattr(&mut self, node: u64, name: &[u8], value: &[u8], flags: u32) -> i32 {
        let mut body = (value.len() as u32).to_le_bytes().to_vec();
        body.extend(flags.to_le_bytes());
        body.extend(named(name));
        body.extend(value);
        self.call(SETXATTR, node, &body).0
    }

    /// A lock request: `fuse_lk_in`, for the whole file.
    pub fn lock(&mut self, opcode: u32, handle: u64, owner: u64, kind: u32, flags: u32) -> Reply {
        let mut body = handle.to_le_bytes().to_vec();
        body.extend(owner.to_le_bytes());
        body.extend(0u64.to_le_bytes());
        body.extend(i64::MAX.to_le_bytes());
        body.extend(kind.to_le_bytes());
        body.extend(0u32.to_le_bytes());
        body.extend(flags.to_le_bytes());
        body.extend([0; 4]);
        self.call(opcode, 0, &body)
    }

    /// A flush request: `fuse_flush_in`, as closing a descriptor sends it.
    pub fn flush(&mut self, node: u64, handle: u64, owner: u64) -> i32 {
        let mut body = handle.to_le_bytes().to_vec();
        body.extend([0; 8]);
        body.extend(owner.to_le_bytes());
        self.call(FLUSH, node, &body).0
    }
}

/// A tree that holds what SPEC.md protects in an `rw` share.
pub fn protected_tree(label: &str) -> Tree {
    let tree = Tree::new(label);
    let root = &tree.root;
    for dir in [
        ".git/hooks",
        ".git/refs/heads",
        ".git/modules/sub/hooks",
        ".git/modules/libs/deep/hooks",
        ".git/worktrees/wt",
        "nested/.git/hooks",
        "app",
        "worktree",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for file in [
        "Agentfile",
        "Agentfile.lock",
        "app/Agentfile",
        ".git/HEAD",
        ".git/config",
        ".git/config.worktree",
        ".git/hooks/pre-commit",
        ".git/refs/heads/main",
        ".git/modules/sub/config",
        ".git/modules/sub/hooks/post-checkout",
        ".git/modules/libs/deep/config",
        ".git/worktrees/wt/commondir",
        ".git/worktrees/wt/gitdir",
        ".git/worktrees/wt/config.worktree",
        "nested/.git/config",
        "worktree/.git",
    ] {
        fs::write(root.join(file), b"host").unwrap();
    }
    tree
}

/// The host's kinds of a file lock.
#[allow(clippy::unnecessary_cast, reason = "they are `c_int`s on Linux")]
pub const READ_LOCK: libc::c_short = libc::F_RDLCK as libc::c_short;
#[allow(clippy::unnecessary_cast, reason = "they are `c_int`s on Linux")]
pub const WRITE_LOCK: libc::c_short = libc::F_WRLCK as libc::c_short;

/// Whether the host can't take a lock of `kind` on the whole file now.
pub fn host_locked(path: &Path, kind: i16) -> bool {
    let file = File::options().read(true).write(true).open(path).unwrap();
    // SAFETY: a `struct flock` of zeros is a valid one.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = kind;
    // SAFETY: `lock` is a `struct flock`, which outlives the call.
    let got = unsafe {
        libc::fcntl(
            std::os::fd::AsRawFd::as_raw_fd(&file),
            libc::F_OFD_GETLK,
            &mut lock,
        )
    };
    assert_eq!(got, 0);
    matches!(lock.l_type, READ_LOCK | WRITE_LOCK)
}

pub const EACCES: i32 = 13;
pub const EXDEV: i32 = 18;
pub const EISDIR: i32 = 21;
pub const ENOTEMPTY: i32 = 39;
pub const S_IFIFO: u32 = 0o010_000;
pub const S_IFCHR: u32 = 0o020_000;
pub const S_IFSOCK: u32 = 0o140_000;

/// A copy-on-write share of `root`, which keeps the agent's changes in
/// `pending`, a new directory.
pub fn cow_root(root: &Path, pending: &Path) -> Root {
    fs::create_dir(pending).unwrap();
    let root = OwnedFd::from(File::open(root).unwrap());
    let pending = OwnedFd::from(File::open(pending).unwrap());
    Root::new(root, Mode::CopyOnWrite(pending))
}

impl Guest {
    /// A guest of a copy-on-write share of `root`, which keeps the agent's
    /// changes in `pending`, a new directory.
    pub fn cow(root: &Path, pending: &Path) -> Self {
        Self::serving(cow_root(root, pending))
    }

    pub fn mknod(&mut self, parent: u64, name: &[u8], mode: u32, rdev: u32) -> Result<u64, i32> {
        let mut body = mode.to_le_bytes().to_vec();
        body.extend(rdev.to_le_bytes());
        body.extend([0; 8]);
        body.extend(named(name));
        match self.call(MKNOD, parent, &body) {
            (0, out) => Ok(node_of(&out)),
            (error, _) => Err(error),
        }
    }

    /// The mode of the file at `path`, as the guest sees it.
    pub fn mode(&mut self, path: &str) -> Result<u32, i32> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let parent = self.walk(parent)?;
        self.lookup(parent, name.as_bytes()).map(|(_, mode)| mode)
    }
}

/// The records a copy-on-write share kept in `pending`, one to a line.
pub fn records(pending: &Path) -> Vec<String> {
    fs::read_to_string(pending.join("records"))
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

/// An empty directory for a share of kept state, removed when it drops.
pub struct State(PathBuf);

impl std::ops::Deref for State {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn state(label: &str) -> State {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("share-state-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    State(dir)
}

/// The device and inode of each file a server synced since they were last
/// taken.
#[derive(Clone, Default)]
pub struct Synced(Arc<Mutex<BTreeSet<(u64, u64)>>>);

impl Synced {
    /// Adds each file a server on this thread syncs from now on.
    pub fn watch(&self) {
        let seen = self.clone();
        share::when_a_descriptor_syncs(Some(Box::new(move |fd| {
            let file = File::from(fd.try_clone_to_owned().unwrap());
            let meta = file.metadata().unwrap();
            seen.0.lock().unwrap().insert((meta.dev(), meta.ino()));
        })));
    }

    pub fn take(&self) -> BTreeSet<(u64, u64)> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

/// Makes the special file at `path` that `mode` says, by its kind and
/// permission bits.
pub fn make_special(path: &Path, mode: u32) {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `path` is NUL-terminated and outlives the call.
    let made = unsafe { libc::mknod(path.as_ptr(), mode as libc::mode_t, 0) };
    assert_eq!(made, 0);
}

/// The device and inode of the file at `path`.
pub fn file_id(path: &Path) -> (u64, u64) {
    let meta = fs::metadata(path).unwrap();
    (meta.dev(), meta.ino())
}

/// What a server did, in order, since it was last taken: `sync` and the path
/// of each file it synced, from the directory that the log is of, and `step`
/// at each step of a move or a removal.
#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }

    fn add(&self, line: String) {
        self.0.lock().unwrap().push(line);
    }
}

/// Where a server stops in a move or a removal: how many of its steps are
/// left until it stops, or none while it shouldn't. A panic ends its thread
/// there, as a kill ends `ap run`'s share server wherever it is.
#[derive(Clone, Default)]
pub struct Stop(Arc<AtomicUsize>);

impl Stop {
    /// Stops the server at the `step`th step of a move or a removal from
    /// now, counting from 1.
    pub fn at(&self, step: usize) {
        self.0.store(step, Ordering::SeqCst);
    }
}

impl Guest {
    /// A guest of a server of `root`, which stops where `stop` says.
    pub fn stopping(root: Root, stop: Stop) -> Self {
        Self::made(move || {
            share::when_a_move_steps(Some(Box::new(move || {
                let left = stop.0.load(Ordering::SeqCst);
                if left > 0 && stop.0.fetch_sub(1, Ordering::SeqCst) == 1 {
                    panic!("the share server stops here");
                }
            })));
            Server::new(vec![root]).unwrap()
        })
    }

    /// A guest of a server of `root`, and what the server syncs.
    pub fn syncing(root: Root) -> (Self, Synced) {
        let synced = Synced::default();
        let seen = synced.clone();
        let guest = Self::made(move || {
            seen.watch();
            Server::new(vec![root]).unwrap()
        });
        (guest, synced)
    }

    #[cfg(target_os = "linux")]
    /// A guest of a server of `root`, and what the server syncs and the
    /// steps of its moves, in order, with each path from `dir`.
    pub fn logging(root: Root, dir: &Path) -> (Self, Log) {
        let log = Log::default();
        let (synced, stepped) = (log.clone(), log.clone());
        let dir = dir.canonicalize().unwrap();
        let guest = Self::made(move || {
            share::when_a_descriptor_syncs(Some(Box::new(move |fd| {
                let path = format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&fd));
                let path = fs::read_link(path).unwrap();
                let path = path.strip_prefix(&dir).unwrap_or(&path);
                synced.add(format!("sync {}", path.display()));
            })));
            share::when_a_move_steps(Some(Box::new(move || stepped.add("step".to_owned()))));
            Server::new(vec![root]).unwrap()
        });
        (guest, log)
    }

    /// An fsync of the file or directory that `handle` has open, as
    /// `struct fuse_fsync_in`.
    pub fn fsync(&mut self, opcode: u32, node: u64, handle: u64) -> i32 {
        let mut body = handle.to_le_bytes().to_vec();
        body.extend([0; 8]);
        self.call(opcode, node, &body).0
    }
}

/// Makes a file in the directory at `dir` and fsyncs it, then makes another
/// and fsyncs the directory, then fsyncs the first again. `store` is the
/// directory that keeps what the agent makes there. A copy in its tree
/// counts only if its records name it, so each fsync syncs the records too,
/// unless nothing was recorded since they were last synced. The first sync
/// of the records syncs `store` too, which holds their name and the tree's,
/// and each of `named`, the directories in the tree that hold a name the
/// server syncs for the records.
pub fn check_syncs(guest: &mut Guest, synced: &Synced, dir: &str, store: &Path, named: &[&str]) {
    let parent = guest.walk(dir).unwrap();
    let (file, handle) = guest.create(parent, b"x", 0).unwrap();
    assert_eq!(guest.write(handle, 0, b"synced"), Ok(6));
    assert_eq!(guest.fsync(FSYNC, file, handle), 0);
    let first = synced.take();
    guest.create(parent, b"y", 0).unwrap();
    let listing = guest.opendir(parent).unwrap();
    assert_eq!(guest.fsync(FSYNCDIR, parent, listing), 0);
    let second = synced.take();
    assert_eq!(guest.fsync(FSYNC, file, handle), 0);
    let third = synced.take();

    let tree = store.join("tree").join(dir);
    let (records, copy) = (file_id(&store.join("records")), file_id(&tree.join("x")));
    let mut covered = BTreeSet::from([copy, records, file_id(store)]);
    covered.extend(named.iter().map(|name| file_id(&store.join(name))));
    assert_eq!(
        [first, second, third],
        [
            covered,
            BTreeSet::from([file_id(&tree), records]),
            BTreeSet::from([copy]),
        ]
    );
}
