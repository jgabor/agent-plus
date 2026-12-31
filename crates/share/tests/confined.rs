//! The share server as its own confined process, as `ap` starts it: every
//! change an agent makes in an `rw` share gets past its Landlock rules and
//! its filter, which would kill it, and an `ro` share, which has a server of
//! its own, refuses every write. A copy-on-write share's server can't change
//! your files' modes or times, and a server with an `rw` share holds no
//! other share, even if its own code were turned against it.

#![cfg(target_os = "linux")]

mod guest;

use guest::*;
use std::env;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};

/// The share server's arguments, one to a line, for the process the test
/// starts.
const ARGS: &str = "AP_SHARE_CONFINED_ARGS";
/// What the server's process does once it has served, as if its own code
/// were turned against it: the number of a descriptor it inherited, the
/// call it opens with, a path from the descriptor to a file, and the calls
/// it tries on that file, `fchmod`, `futimens`, or both, and `raise` first
/// to take up every capability it holds. With `mknodat` as the call, it
/// tries to make a FIFO at the path instead, and with `truncate`, to empty
/// the file as it opens it to read, and nothing more.
const AIM: &str = "AP_SHARE_CONFINED_AIM";
/// The number of the descriptor the server keeps, which its process tries
/// to unlock once it has served, as if its own code were turned against it.
const UNLOCK: &str = "AP_SHARE_CONFINED_UNLOCK";
const FALLOCATE: u32 = 43;

/// The share server's process, when a test below starts this program
/// again with [`ARGS`] set. It runs before the test harness, so that it is
/// the process's only thread, as it is in `ap`. Its standard input is the
/// socket.
#[used]
#[unsafe(link_section = ".init_array")]
static SERVER_PROCESS: extern "C" fn() = server_process;

extern "C" fn server_process() {
    // Or one that `share::start` started, as `ap` starts it.
    if vmm::confine::started_as(share::PROGRAM) {
        let cmdline = fs::read("/proc/self/cmdline").unwrap();
        let mut args: Vec<_> = cmdline.split(|&byte| byte == 0).skip(1).collect();
        args.pop();
        let args: Vec<_> = args
            .into_iter()
            .map(|arg| OsStr::from_bytes(arg).into())
            .collect();
        vmm::confine::own_process(|| i32::from(share::main(&args)));
    }
    guest::server_process(ARGS, serve);
}

fn serve(args: String) -> u8 {
    let args: Vec<OsString> = args.lines().map(OsString::from).collect();
    // A copy of the aim's descriptor, which the server doesn't close.
    let aim = env::var(AIM).ok().map(|aim| {
        let mut lines = aim.lines();
        let fd = lines.next().unwrap().parse().unwrap();
        // SAFETY: the test passed this descriptor, and it is open.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let call = lines.next().unwrap().to_owned();
        let path = CString::new(lines.next().unwrap()).unwrap();
        let changes: Vec<_> = lines.next().unwrap().split(' ').collect();
        let changes = ["fchmod", "futimens", "raise"].map(|change| changes.contains(&change));
        (fd.try_clone_to_owned().unwrap(), call, path, changes)
    });
    // The server adopts its times process, so a test finds it among the
    // server's children.
    // SAFETY: `prctl` takes and returns plain integers.
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let status = share::main(&args);
    if let (0, Some((directory, call, path, changes))) = (status, aim) {
        turn(&directory, &call, &path, changes);
    }
    if let (0, Some(fd)) = (status, env::var(UNLOCK).ok()) {
        // SAFETY: `flock` takes and returns plain integers.
        unsafe { libc::flock(fd.parse().unwrap(), libc::LOCK_UN) };
    }
    // The process ends with this status, before the test harness starts.
    status
}

/// What a server's code could do if it were turned against its rules: take
/// up every capability it holds if `raise` says so, open the file at `path`
/// from `directory`, with `openat2` or `openat` and no rule to stay beneath
/// it, and change its mode, its times, or both, as `mode` and `times` say,
/// through what it opened. Access mode 3 asks for neither reading nor
/// writing. If `call` is `mknodat`, it makes a FIFO at `path` instead, and if
/// it is `truncate`, it empties the file as it opens it to read.
fn turn(directory: &OwnedFd, call: &str, path: &CStr, [mode, times, raise]: [bool; 3]) {
    #[repr(C)]
    struct How {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    // `struct __user_cap_header_struct` and `struct __user_cap_data_struct`,
    // as version 3 of capabilities reads them.
    let header = [0x2008_0522_u32, 0];
    let mut data = [0_u32; 6];
    if raise {
        // SAFETY: both calls read `header`, and read or write `data`, which
        // outlive them.
        unsafe {
            libc::syscall(libc::SYS_capget, header.as_ptr(), data.as_mut_ptr());
            data[0] = data[1];
            data[3] = data[4];
            libc::syscall(libc::SYS_capset, header.as_ptr(), data.as_ptr());
        }
    }
    if call == "mknodat" {
        // SAFETY: `path` is NUL-terminated and outlives the call.
        unsafe { libc::mknodat(directory.as_raw_fd(), path.as_ptr(), S_IFIFO | 0o600, 0) };
        return;
    }
    if call == "truncate" {
        let flags = libc::O_RDONLY | libc::O_TRUNC | libc::O_CLOEXEC;
        // SAFETY: `path` is NUL-terminated and outlives the call.
        unsafe { libc::openat(directory.as_raw_fd(), path.as_ptr(), flags) };
        return;
    }
    for flags in [libc::O_RDONLY, libc::O_PATH, libc::O_ACCMODE] {
        let flags = flags | libc::O_CLOEXEC;
        let how = How {
            flags: flags as u64,
            mode: 0,
            resolve: 0,
        };
        // SAFETY: `path` and `how` outlive each call, which returns a new
        // descriptor or -1.
        let fd = unsafe {
            match call == "openat2" {
                true => libc::syscall(
                    libc::SYS_openat2,
                    directory.as_raw_fd(),
                    path.as_ptr(),
                    &raw const how,
                    size_of::<How>(),
                ),
                false => libc::syscall(
                    libc::SYS_openat,
                    directory.as_raw_fd(),
                    path.as_ptr(),
                    flags,
                ),
            }
        };
        let Ok(fd) = i32::try_from(fd) else {
            continue;
        };
        if fd < 0 {
            continue;
        }
        let zero = [libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }; 2];
        // SAFETY: both calls take a descriptor and plain values, and
        // `zero` outlives the call.
        unsafe {
            if mode {
                libc::syscall(libc::SYS_fchmod, fd, 0o777);
            }
            if times {
                let null = std::ptr::null::<libc::c_char>();
                libc::syscall(libc::SYS_utimensat, fd, null, zero.as_ptr(), 0);
            }
        }
    }
}

/// Starts a confined server with one `rw` share at `root`, which, once it
/// has served, turns on `path` from the root with `call`, and with every
/// capability it holds if `raise` says so. Returns how it ended.
fn serve_and_turn(root: &Path, call: &str, path: &str, raise: bool) -> ExitStatus {
    let raise = if raise { " raise" } else { "" };
    let aim = format!("{call}\n{path}\nfchmod futimens{raise}");
    let (mut server, socket) = start(&[("rw", root)], Some((0, &aim)));
    drop(socket);
    server.wait().unwrap()
}

/// Starts one share server's process for `roots`, which it serves
/// together, passing each root as `share::start` does: a descriptor it
/// inherits, numbered in its arguments after the words that come before
/// it. With `aim`, once it has served, it turns
/// from the descriptor of root `index` as the rest of the aim says.
/// Returns the process, and the other end of its socket.
fn start(roots: &[(&str, &Path)], aim: Option<(usize, &str)>) -> (Child, OwnedFd) {
    // `ap` starts a server of `rw` shares alone in a user namespace.
    let namespace = roots.iter().all(|(words, _)| words.ends_with("rw"));
    launch(roots, aim, namespace)
}

/// Starts a share server as [`start`] does, in a user namespace as
/// `namespace` says.
fn launch(
    roots: &[(&str, &Path)],
    aim: Option<(usize, &str)>,
    namespace: bool,
) -> (Child, OwnedFd) {
    let (mine, theirs) = UnixStream::pair().unwrap();
    let mut command = Command::new(env::current_exe().unwrap());
    let inherited: Vec<OwnedFd> = (roots.iter())
        .map(|(_, root)| {
            share::inheritable(&mut command, File::open(root).unwrap().as_fd()).unwrap()
        })
        .collect();
    let mut args = Vec::new();
    for ((words, _), fd) in roots.iter().zip(&inherited) {
        if !words.is_empty() {
            args.push(words.to_string());
        }
        args.push(fd.as_raw_fd().to_string());
    }
    // Linux discards `SIGTSTP` when it would stop a process in an orphaned
    // process group, and a runner can start the tests in one. So the server
    // has a process group of its own, which the test, its parent, is outside
    // of in the same session, as a shell is outside `ap`'s job. That puts it
    // out of reach of a kill of the test's process group, so it dies with
    // the thread that starts it.
    command
        .env(ARGS, args.join("\n"))
        .stdin(OwnedFd::from(theirs))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    // SAFETY: `prctl` takes and returns plain integers.
    unsafe {
        command.pre_exec(|| {
            match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        })
    };
    if let Some((index, rest)) = aim {
        command.env(AIM, format!("{}\n{rest}", inherited[index].as_raw_fd()));
    }
    let server = match namespace {
        true => share::spawn_read_write(&mut command).unwrap(),
        false => command.spawn().unwrap(),
    };
    // The command holds the server's end of the socket.
    drop(command);
    drop(inherited);
    (server, OwnedFd::from(mine))
}

/// The mode and modification time of the file at `path`.
fn mode_and_time(path: &Path) -> (u32, i64) {
    let metadata = fs::metadata(path).unwrap();
    (metadata.permissions().mode(), metadata.mtime())
}

#[test]
fn a_confined_rw_server_can_t_change_the_mode_or_times_of_a_file_outside_it() {
    let tree = Tree::new("confined-turned");
    let before = mode_and_time(&tree.secret);
    let absolute = tree.secret.to_str().unwrap();
    for call in ["openat", "openat2"] {
        for path in ["../outside/secret", absolute] {
            // The filter kills it at `openat2`, or at access mode 3.
            let status = serve_and_turn(&tree.root, call, path, false);
            assert_eq!(status.signal(), Some(libc::SIGSYS), "{call} {path}");
            assert_eq!(mode_and_time(&tree.secret), before, "{call} {path}");
        }
    }

    // The same server changes a file of its own share that way.
    serve_and_turn(&tree.root, "openat", "hello.txt", false);
    let hello = tree.root.join("hello.txt");
    assert_eq!(mode_and_time(&hello), (0o100_777, 0));
}

// #697: a server that may open a file past its mode, to change the mode,
// still opens nothing outside its roots.
#[test]
fn a_confined_rw_server_can_t_change_the_mode_of_an_unreadable_file_outside_it() {
    let tree = Tree::new("confined-turned-unreadable");
    fs::set_permissions(&tree.secret, fs::Permissions::from_mode(0o0)).unwrap();
    let before = mode_and_time(&tree.secret);
    for path in ["../outside/secret", tree.secret.to_str().unwrap()] {
        let status = serve_and_turn(&tree.root, "openat", path, true);
        assert_eq!(status.signal(), Some(libc::SIGSYS), "{path}");
        assert_eq!(mode_and_time(&tree.secret), before, "{path}");
    }
    // The same server changes a file of its own share that way.
    let hello = tree.root.join("hello.txt");
    fs::set_permissions(&hello, fs::Permissions::from_mode(0o0)).unwrap();
    serve_and_turn(&tree.root, "openat", "hello.txt", true);
    assert_eq!(mode_and_time(&hello), (0o100_777, 0));
}

// spec(SHARE): In an `rw` share, the agent can change the mode and times of a file or a directory it can't read, if you own it and its group is your primary group, as you can on your host.
// spec(SHARE): On a host that doesn't let you make a user namespace, it can't.
#[test]
fn a_confined_rw_server_changes_the_mode_of_what_it_can_t_read() {
    let tree = Tree::new("confined-unreadable");
    fs::create_dir(tree.root.join("shut")).unwrap();
    for path in ["hello.txt", "shut"] {
        fs::set_permissions(tree.root.join(path), fs::Permissions::from_mode(0o0)).unwrap();
    }
    let (mut server, socket) = start(&[("rw", &tree.root)], None);
    let mut guest = Guest::over(socket);
    for (path, kind, mode) in [("hello.txt", 0o100_000, 0o600), ("shut", 0o040_000, 0o700)] {
        let node = guest.walk(path).unwrap();
        assert_eq!(guest.setattr(node, FATTR_MTIME, 0, 0), 0, "{path}");
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, mode), 0, "{path}");
        assert_eq!(
            mode_and_time(&tree.root.join(path)),
            (kind | mode, 0),
            "{path}"
        );
        // And again once the guest has forgotten it.
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, 0), 0, "{path}");
        guest.call(FORGET, node, &u64::MAX.to_le_bytes());
        let node = guest.walk(path).unwrap();
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, mode), 0, "{path}");
        assert_eq!(
            mode_and_time(&tree.root.join(path)).0,
            kind | mode,
            "{path}"
        );
    }
    // What it can't write, it still can't truncate.
    let hello = guest.walk("hello.txt").unwrap();
    assert_eq!(guest.setattr(hello, FATTR_MODE, 0, 0o400), 0);
    assert_eq!(guest.setattr(hello, FATTR_SIZE, 0, 0), EACCES);
    assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), INSIDE);
    drop(guest);
    assert!(server.wait().unwrap().success());

    // Where the host makes no user namespace, `ap` starts the server
    // outside one, as here.
    fs::set_permissions(tree.root.join("hello.txt"), fs::Permissions::from_mode(0o0)).unwrap();
    let (mut server, socket) = launch(&[("rw", &tree.root)], None, false);
    let mut guest = Guest::over(socket);
    let hello = guest.walk("hello.txt").unwrap();
    assert_eq!(guest.setattr(hello, FATTR_MODE, 0, 0o600), EACCES);
    assert_eq!(mode_and_time(&tree.root.join("hello.txt")).0, 0o100_000);
    drop(guest);
    assert!(server.wait().unwrap().success());
}

// #440: Landlock doesn't cover a file's mode or times, and a server with
// an `rw` share may change those, so it holds no other share's root.
#[test]
fn a_server_of_rw_shares_keeps_nothing_but_its_shares() {
    let tree = Tree::new("confined-rw-kept");
    let record = tree.base.join("record");
    fs::write(&record, "").unwrap();
    let (mut server, socket) = start(&[("keep", &record), ("rw", &tree.root)], None);
    drop(socket);
    // It refuses before it serves, and exits with 1.
    assert_eq!(server.wait().unwrap().code(), Some(1));
}

#[test]
fn a_server_that_changes_modes_and_times_serves_only_rw_shares() {
    for mode in ["ro", "cow"] {
        let tree = Tree::new(&format!("confined-mixed-{mode}-rw"));
        let other = Tree::new(&format!("confined-mixed-{mode}"));
        let pending = other.base.join("pending");
        fs::create_dir(&pending).unwrap();
        let hello = other.root.join("hello.txt");
        let before = mode_and_time(&hello);
        let mut roots = vec![("rw", tree.root.as_path()), (mode, &other.root)];
        if mode == "cow" {
            roots.push(("", &pending));
        }
        let aim = "openat\nhello.txt\nfchmod futimens";
        let (mut server, socket) = start(&roots, Some((1, aim)));
        drop(socket);
        let status = server.wait().unwrap();
        assert_eq!(mode_and_time(&hello), before, "{mode}");
        // It refuses the roots before it serves, and exits with 1.
        assert_eq!(status.code(), Some(1), "{mode} {status}");
    }
}

#[test]
fn a_confined_server_changes_an_rw_share_and_nothing_else() {
    let tree = Tree::new("confined-rw");
    let (mut server, socket) = start(&[("rw", &tree.root)], None);
    let mut guest = Guest::over(socket);
    let root = tree.root.clone();

    let (file, handle) = guest.create(1, b"new.txt", 0).unwrap();
    assert_eq!(guest.write(handle, 0, b"from the agent"), Ok(14));
    let mut range = handle.to_le_bytes().to_vec();
    for value in [0u64, 4096] {
        range.extend(value.to_le_bytes());
    }
    range.extend([0; 8]);
    assert_eq!(guest.call(FALLOCATE, file, &range).0, 0);
    assert_eq!(guest.fsync(FSYNC, file, handle), 0);
    assert_eq!(guest.lock(SETLK, handle, 7, F_WRLCK, 0).0, 0);
    assert_eq!(guest.lock(GETLK, handle, 8, F_WRLCK, 0).0, 0);
    assert_eq!(guest.lock(SETLK, handle, 7, F_WRLCK, LK_FLOCK).0, 0);
    assert_eq!(guest.flush(file, handle, 7), 0);
    guest.release(handle);
    // Access mode 3 asks for neither reading nor writing, and opens.
    let neither = guest.open(file, 3).unwrap();
    guest.release(neither);
    assert_eq!(guest.setattr(file, FATTR_SIZE, 4, 0), 0);
    assert_eq!(guest.setattr(file, FATTR_MODE, 0, 0), 0);
    assert_eq!(guest.setattr(file, FATTR_MTIME, 0, 0), 0);
    assert_eq!(guest.setattr(file, FATTR_MODE, 0, 0o640), 0);
    let made = guest.mkdir(1, b"made").unwrap();
    guest.symlink(made, b"link", b"../new.txt").unwrap();
    guest.link(file, made, b"hard").unwrap();
    assert_eq!(guest.rename(1, b"new.txt", made, b"moved", 0), 0);
    assert_eq!(
        guest.rename(made, b"moved", 1, b"hello.txt", RENAME_EXCHANGE),
        0
    );
    assert_eq!(fs::read(root.join("hello.txt")).unwrap(), b"from");
    assert_eq!(fs::read(root.join("made/hard")).unwrap(), b"from");
    for name in [&b"link"[..], b"hard", b"moved"] {
        assert_eq!(guest.remove(UNLINK, made, name), 0);
    }
    assert_eq!(guest.remove(RMDIR, 1, b"made"), 0);
    assert_eq!(guest.create(1, b"Agentfile", 0), Err(EPERM));
    // A directory the host moves outside the root is gone, and the server
    // finds that out within its filter.
    let away = guest.mkdir(1, b"away").unwrap();
    fs::rename(root.join("away"), tree.base.join("outside/away")).unwrap();
    assert_eq!(guest.create(away, b"planted", 0), Err(ENOENT));
    assert!(!tree.base.join("outside/away/planted").exists());

    // Closing the socket ends the server, which lived through all of it.
    drop(guest);
    assert!(server.wait().unwrap().success());
    assert_eq!(fs::read(&tree.secret).unwrap(), CANARY);
}

// Landlock checks a move or a link of one of these as it checks making it.
// spec(SHARE): Anything else the agent changes in an `rw` share, it changes for real, including files your tools run later, such as build scripts and hooks kept in the working tree.
#[test]
fn a_confined_rw_server_renames_moves_and_links_a_fifo_and_a_socket() {
    let tree = Tree::new("confined-special");
    let (mut server, socket) = start(&[("rw", &tree.root)], None);
    let mut guest = Guest::over(socket);
    let dir = guest.walk("dir").unwrap();
    for (label, kind) in [("fifo", S_IFIFO), ("socket", S_IFSOCK)] {
        let [here, there] = ["here", "there"].map(|name| format!("{label}-{name}"));
        let made = [&here, &there].map(|name| {
            make_special(&tree.root.join(name), kind | 0o600);
            file_id(&tree.root.join(name))
        });
        let [renamed, moved, linked] =
            ["renamed", "moved", "linked"].map(|name| format!("{label}-{name}"));
        let node = guest.walk(&here).unwrap();
        let answers = [
            guest.link(node, dir, linked.as_bytes()).err().unwrap_or(0),
            guest.rename(1, here.as_bytes(), 1, renamed.as_bytes(), 0),
            guest.rename(1, there.as_bytes(), dir, moved.as_bytes(), 0),
        ];
        assert_eq!(answers, [0; 3], "{label}: linked, renamed, moved");
        assert_eq!(file_id(&tree.root.join(&renamed)), made[0], "{label}");
        assert_eq!(file_id(&tree.root.join("dir").join(&linked)), made[0]);
        assert_eq!(file_id(&tree.root.join("dir").join(&moved)), made[1]);
        for name in [here, there] {
            assert!(!tree.root.join(&name).exists(), "{name}");
        }
    }
    drop(guest);
    assert!(server.wait().unwrap().success());
}

// Landlock lets the server make a FIFO or a socket, so that it can move
// one. Only its filter keeps it from making either, with the same call.
#[test]
fn a_confined_rw_server_can_t_make_a_fifo() {
    let tree = Tree::new("confined-turned-fifo");
    let status = serve_and_turn(&tree.root, "mknodat", "fifo", false);
    assert_eq!(status.signal(), Some(libc::SIGSYS));
    assert!(!tree.root.join("fifo").exists());
}

#[test]
fn a_confined_server_can_t_unlock_what_it_keeps() {
    let tree = Tree::new("confined-kept");
    let record = tree.base.join("record");
    fs::write(&record, "").unwrap();
    let locked = File::open(&record).unwrap();
    locked.lock().unwrap();
    let mut command = Command::new(env::current_exe().unwrap());
    let kept = share::inheritable(&mut command, locked.as_fd()).unwrap();
    let root = share::inheritable(&mut command, File::open(&tree.root).unwrap().as_fd()).unwrap();
    let args = ["keep", &kept.as_raw_fd().to_string(), "ro"].join("\n");
    let args = format!("{args}\n{}", root.as_raw_fd());
    let (mine, theirs) = UnixStream::pair().unwrap();
    command
        .env(ARGS, args)
        .env(UNLOCK, kept.as_raw_fd().to_string())
        .stdin(OwnedFd::from(theirs))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut server = command.spawn().unwrap();
    drop((command, kept, root));
    drop(Guest::over(OwnedFd::from(mine)));

    // The filter kills it at `flock`. An unlock would have unlocked this
    // process's copy too, which is the same open file.
    assert_eq!(server.wait().unwrap().signal(), Some(libc::SIGSYS));
    let other = File::open(&record).unwrap();
    assert!(other.try_lock_shared().is_err(), "the server unlocked it");
    drop(locked);
}

#[test]
fn a_confined_ro_server_refuses_every_write_and_still_locks() {
    let tree = Tree::new("confined-ro");
    let (mut server, socket) = start(&[("ro", &tree.root)], None);
    let mut guest = Guest::over(socket);

    let node = guest.walk("hello.txt").unwrap();
    assert_eq!(guest.open(node, O_WRONLY), Err(EROFS));
    assert_eq!(guest.open(node, 3), Err(EROFS));
    assert_eq!(guest.call(MKDIR, 1, &[0; 16]).0, EROFS);
    let handle = guest.open(node, 0).unwrap();
    assert_eq!(guest.lock(SETLK, handle, 7, F_RDLCK, 0).0, 0);
    // It reads where a file the host renamed is now, past its filter.
    fs::rename(tree.root.join("hello.txt"), tree.root.join("dir/moved.txt")).unwrap();
    assert_eq!(guest.call(GETATTR, node, &[0; 16]).0, 0);

    drop(guest);
    assert!(server.wait().unwrap().success());
    assert_eq!(fs::read(tree.root.join("dir/moved.txt")).unwrap(), INSIDE);
}

// #3413: Landlock lets an open for reading empty the file before Linux 6.2,
// so the filter refuses it, whatever the kernel.
#[test]
fn a_confined_server_can_t_empty_your_file_as_it_opens_it_to_read() {
    for mode in ["ro", "cow"] {
        let tree = Tree::new(&format!("confined-turned-truncate-{mode}"));
        let pending = tree.base.join("pending");
        fs::create_dir(&pending).unwrap();
        let mut roots = vec![(mode, tree.root.as_path())];
        if mode == "cow" {
            roots.push(("", &pending));
        }
        let (mut server, socket) = start(&roots, Some((0, "truncate\nhello.txt\n\n")));
        drop(socket);
        let status = server.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGSYS), "{mode} {status}");
        assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), INSIDE);
    }
}

#[test]
fn a_confined_server_keeps_a_copy_on_write_share_s_changes_pending() {
    let tree = Tree::new("confined-cow");
    let pending = tree.base.join("pending");
    fs::create_dir(&pending).unwrap();
    let (mut server, socket) = start(&[("cow", &tree.root), ("", &pending)], None);
    let mut guest = Guest::over(socket);

    guest.overwrite("hello.txt", b"from the agent").unwrap();
    let hello = guest.walk("hello.txt").unwrap();
    let handle = guest.open(hello, O_RDWR).unwrap();
    assert_eq!(guest.lock(SETLK, handle, 7, F_WRLCK, 0).0, 0);
    assert_eq!(guest.fsync(FSYNC, hello, handle), 0);
    guest.release(handle);
    let neither = guest.open(hello, 3).unwrap();
    guest.release(neither);
    assert_eq!(guest.setattr(hello, FATTR_MODE, 0, 0o600), 0);
    assert_eq!(guest.setattr(hello, FATTR_MTIME, 0, 0), 0);
    // A file the agent removed takes its times through its handle.
    let (file, handle) = guest.create(1, b"temp", 0).unwrap();
    assert_eq!(guest.remove(UNLINK, 1, b"temp"), 0);
    let mut body = (FATTR_MTIME | 64).to_le_bytes().to_vec();
    body.extend([0; 4]);
    body.extend(handle.to_le_bytes());
    body.resize(88, 0);
    assert_eq!(guest.call(SETATTR, file, &body).0, 0);
    guest.release(handle);
    let made = guest.mkdir(1, b"made").unwrap();
    guest.symlink(made, b"link", b"../hello.txt").unwrap();
    assert!(guest.mknod(made, b"fifo", S_IFIFO | 0o644, 0).is_ok());
    let listing = guest.opendir(made).unwrap();
    assert_eq!(guest.fsync(FSYNCDIR, made, listing), 0);
    assert_eq!(guest.rename(1, b"made", 1, b"moved", 0), 0);
    let dir = guest.walk("dir").unwrap();
    assert_eq!(guest.remove(UNLINK, dir, b"nested.txt"), 0);
    assert_eq!(guest.remove(RMDIR, 1, b"dir"), 0);
    assert_eq!(guest.list(1).len(), 8);

    drop(guest);
    assert!(server.wait().unwrap().success());
    assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), INSIDE);
    assert!(tree.root.join("dir/nested.txt").exists());
    assert!(!tree.root.join("made").exists() && !tree.root.join("moved").exists());
    assert_eq!(
        fs::read(pending.join("tree/hello.txt")).unwrap(),
        b"from the agent"
    );
    assert!(records(&pending).contains(&r#"DELETE "dir""#.to_owned()));
}

#[test]
fn a_confined_copy_on_write_server_locks_the_file_a_reader_opened() {
    let tree = Tree::new("confined-cow-lock");
    let pending = tree.base.join("pending");
    fs::create_dir(&pending).unwrap();
    let (mut server, socket) = start(&[("cow", &tree.root), ("", &pending)], None);
    let mut guest = Guest::over(socket);

    let path = tree.root.join("hello.txt");
    let opened = File::open(&path).unwrap();
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    // You save over it as an editor does, so the file it opened has no name.
    let saved = tree.root.join("hello.txt.new");
    fs::write(&saved, b"yours, again").unwrap();
    fs::rename(&saved, &path).unwrap();
    assert_eq!(guest.lock(SETLK, reader, 7, F_RDLCK, 0).0, 0);
    let unnamed = format!("/proc/self/fd/{}", opened.as_raw_fd());
    assert!(host_locked(Path::new(&unnamed), F_WRLCK as i16));
    assert!(!host_locked(&path, F_WRLCK as i16));

    drop(guest);
    assert!(server.wait().unwrap().success());
}

#[test]
fn a_copy_on_write_server_can_t_change_the_mode_or_times_of_your_file() {
    for call in ["fchmod", "futimens"] {
        let tree = Tree::new(&format!("confined-cow-turned-{call}"));
        let pending = tree.base.join("pending");
        fs::create_dir(&pending).unwrap();
        let hello = tree.root.join("hello.txt");
        let before = mode_and_time(&hello);
        let roots = [("cow", tree.root.as_path()), ("", &pending)];
        let aim = format!("openat\nhello.txt\n{call}");
        let (mut server, socket) = start(&roots, Some((0, &aim)));
        let mut guest = Guest::over(socket);
        // The agent changes its own copy's mode and times first.
        let file = guest.walk("hello.txt").unwrap();
        assert_eq!(guest.setattr(file, FATTR_MODE, 0, 0o600), 0);
        assert_eq!(guest.setattr(file, FATTR_MTIME, 0, 0), 0);

        drop(guest);
        let status = server.wait().unwrap();
        assert_eq!(mode_and_time(&hello), before, "{call}");
        assert_eq!(status.signal(), Some(libc::SIGSYS), "{call} {status}");
    }
}

#[test]
fn a_confined_server_serves_a_file_share_s_file_alone() {
    let tree = Tree::new("confined-file");
    let (mut server, socket) = start(&[("file\nhello.txt\nrw", &tree.root)], None);
    let mut guest = Guest::over(socket);

    guest.overwrite("hello.txt", b"from the agent").unwrap();
    let hello = guest.walk("hello.txt").unwrap();
    assert_eq!(guest.setattr(hello, FATTR_SIZE, 4, 0), 0);
    assert_eq!(guest.read_file("dir/nested.txt"), Err(ENOENT));
    assert_eq!(guest.create(1, b"new.txt", 0), Err(EPERM));
    drop(guest);
    assert!(server.wait().unwrap().success());

    // An `ro` share of the same file, from a server of its own, reads it,
    // and refuses every write.
    let (mut server, socket) = start(&[("file\nhello.txt\nro", &tree.root)], None);
    let mut guest = Guest::over(socket);
    assert_eq!(guest.read_file("hello.txt"), Ok(b"from".to_vec()));
    let node = guest.walk("hello.txt").unwrap();
    assert_eq!(guest.open(node, O_WRONLY), Err(EROFS));
    assert_eq!(guest.lookup(1, b"dir"), Err(ENOENT));

    drop(guest);
    assert!(server.wait().unwrap().success());
    assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), b"from");
    assert!(!tree.root.join("new.txt").exists());

    // A copy-on-write share of it reads it until the agent writes it.
    let pending = tree.base.join("pending");
    fs::create_dir(&pending).unwrap();
    let roots = [
        ("file\nhello.txt\ncow", tree.root.as_path()),
        ("", &pending),
    ];
    let (mut server, socket) = start(&roots, None);
    let mut guest = Guest::over(socket);
    let node = guest.walk("hello.txt").unwrap();
    let reader = guest.open(node, 0).unwrap();
    assert_eq!(guest.read(READ, reader, 0, 64), (0, b"from".to_vec()));
    assert_eq!(guest.lock(SETLK, reader, 7, F_RDLCK, 0).0, 0);
    guest.overwrite("hello.txt", b"pending").unwrap();
    assert_eq!(guest.read_file("hello.txt"), Ok(b"pending".to_vec()));
    assert_eq!(guest.lookup(1, b"dir"), Err(ENOENT));

    drop(guest);
    assert!(server.wait().unwrap().success());
    assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), b"from");
    assert_eq!(
        fs::read(pending.join("tree/hello.txt")).unwrap(),
        b"pending"
    );
}

#[test]
fn a_confined_server_keeps_only_the_names_it_lists() {
    let tree = Tree::new("confined-names");
    let (kept, run) = (tree.base.join("kept"), tree.base.join("run"));
    fs::create_dir(&kept).unwrap();
    fs::create_dir(&run).unwrap();
    let (kept_fd, run_fd) = (File::open(&kept).unwrap(), File::open(&run).unwrap());
    let names = [c"auth.json", c"skills"].map(CStr::to_owned).to_vec();
    let names = share::Names::new(names, run_fd.as_fd()).unwrap();
    let root = share::Root::new(kept_fd.as_fd(), share::Mode::Names(names));
    let program = env::current_exe().unwrap();
    let mut servers = share::start(&program, &[root], &[], None, io::stderr().as_fd()).unwrap();
    let share::Started {
        mut process,
        socket,
    } = servers.started.remove(0);
    let mut guest = Guest::over(socket);

    let (_, handle) = guest.create(1, b"auth.json.tmp", 0).unwrap();
    assert_eq!(guest.write(handle, 0, b"signed in"), Ok(9));
    guest.release(handle);
    assert_eq!(guest.rename(1, b"auth.json.tmp", 1, b"auth.json", 0), 0);
    let (_, handle) = guest.create(1, b"history.jsonl", 0).unwrap();
    guest.release(handle);
    // Each store's times process sets the times of its copies.
    for name in ["auth.json", "history.jsonl"] {
        let node = guest.walk(name).unwrap();
        assert_eq!(guest.setattr(node, FATTR_MTIME, 0, 0), 0, "{name}");
        let handle = guest.open(node, O_RDWR).unwrap();
        assert_eq!(guest.lock(SETLK, handle, 7, F_WRLCK, 0).0, 0, "{name}");
        guest.release(handle);
    }
    let skills = guest.mkdir(1, b"skills").unwrap();
    guest.mkdir(skills, b"made").unwrap();

    drop(guest);
    assert!(process.wait().unwrap().success());
    assert_eq!(fs::read(kept.join("tree/auth.json")).unwrap(), b"signed in");
    assert_eq!(mode_and_time(&kept.join("tree/auth.json")).1, 0);
    assert!(kept.join("tree/skills/made").is_dir());
    assert_eq!(mode_and_time(&run.join("tree/history.jsonl")).1, 0);
    assert!(!kept.join("tree/history.jsonl").exists());
    assert!(!run.join("tree/auth.json").exists());
}

// #1890: Landlock's first version refuses every move to another directory, and
// a kernel with none, or with it turned off, answers -1.
// spec(Host requirements): On Linux, a run with a share or persisted state needs Linux 5.19 or newer with Landlock on.
#[test]
fn no_server_starts_on_a_kernel_whose_landlock_can_t_confine_it() {
    let tree = Tree::new("confined-landlock-version");
    let program = env::current_exe().unwrap();
    let directory = File::open(&tree.root).unwrap();
    let start = |version, mode| {
        let root = share::Root::new(directory.as_fd(), mode);
        let stderr = io::stderr();
        share::start_with(version, &program, &[root], &[], None, stderr.as_fd())
    };
    for version in [-1, 0, 1] {
        for mode in [share::Mode::ReadOnly, share::Mode::ReadWrite] {
            let error = start(version, mode).err().unwrap().to_string();
            assert!(
                error.contains("needs Linux 5.19 or newer with Landlock on"),
                "{version}: {error}"
            );
        }
    }
    let mut servers = start(2, share::Mode::ReadOnly).unwrap();
    let share::Started {
        mut process,
        socket,
    } = servers.started.remove(0);
    drop(socket);
    assert!(process.wait().unwrap().success());
    // A run with nothing to share needs no Landlock.
    let none = share::start_with(-1, &program, &[], &[], None, io::stderr().as_fd());
    assert!(none.unwrap().started.is_empty());
}

/// Each server that `share::start` starts takes the rules of its shares.
#[test]
fn a_confined_server_refuses_what_its_share_s_rules_deny() {
    let tree = Tree::new("confined-rules");
    let directory = File::open(&tree.root).unwrap();
    let rule = |argument: &str, path: &CStr| share::Rule::read(argument, path.to_owned()).unwrap();
    let mut roots = Vec::new();
    for mode in [share::Mode::ReadWrite, share::Mode::ReadOnly] {
        let mut root = share::Root::new(directory.as_fd(), mode);
        root.rules = vec![
            rule("-read:3", c"hello.txt"),
            rule("-read:4", c"dir/nested.txt"),
        ];
        roots.push(root);
    }
    let program = env::current_exe().unwrap();
    let servers = share::start(&program, &roots, &[], None, io::stderr().as_fd()).unwrap();
    for share::Started {
        mut process,
        socket,
    } in servers.started
    {
        let mut guest = Guest::over(socket);
        for path in ["hello.txt", "dir/nested.txt"] {
            assert_eq!(guest.read_file(path), Err(EACCES), "{path}");
        }
        let node = guest.walk("link").unwrap();
        assert_eq!(guest.call(READLINK, node, &[]).0, 0);
        drop(guest);
        assert!(process.wait().unwrap().success());
    }
}

/// #3333: Linux refuses arguments that take more than a quarter of the stack
/// limit, and a `-write` rule can cover a path for each symlink beneath it.
#[test]
fn a_server_starts_with_more_rules_than_its_arguments_could_hold() {
    let tree = Tree::new("confined-many-rules");
    let directory = File::open(&tree.root).unwrap();
    let mut root = share::Root::new(directory.as_fd(), share::Mode::ReadWrite);
    root.rules = (0..50_000)
        .map(|index| format!("elsewhere/{index:0128}"))
        .chain(["hello.txt".to_owned()])
        .map(|path| share::Rule::read("-write:3", CString::new(path).unwrap()).unwrap())
        .collect();
    let program = env::current_exe().unwrap();
    let mut servers = share::start(&program, &[root], &[], None, io::stderr().as_fd()).unwrap();
    let share::Started {
        mut process,
        socket,
    } = servers.started.remove(0);
    let mut guest = Guest::over(socket);
    assert_eq!(guest.overwrite("hello.txt", b"agent"), Err(EACCES));
    assert_eq!(guest.overwrite("dir/nested.txt", b"agent"), Ok(()));
    drop(guest);
    assert!(process.wait().unwrap().success());
}

// spec(PERSIST): While job control suspends one run of an agent, the agent's other runs still reach the persisted state.
#[test]
fn a_server_that_job_control_stops_while_it_holds_the_records_lets_them_go_first() {
    let state = state("confined-stopped");
    let (mut one, socket) = start(&[("state", &state)], None);
    let mut stopped = Guest::over(socket);
    let (mut two, socket) = start(&[("state", &state)], None);
    let mut other = Guest::over(socket);
    let (file, handle) = stopped.create(1, b"file", 0).unwrap();
    stopped.release(handle);
    let [times] = children(one.id())[..] else {
        panic!("no one times process: {:?}", children(one.id()));
    };
    // A stop sent to the job before the times process left it would stop it
    // outside the job, so the process holds that back, and its server doesn't.
    assert!(in_set(times, "SigBlk", libc::SIGTSTP));
    assert!(!in_set(one.id(), "SigBlk", libc::SIGTSTP));
    let resumed = Resumed {
        server: one.id(),
        times,
    };

    // The server holds the records while its times process sets the times,
    // which it can't while stopped.
    signal(times, libc::SIGSTOP);
    until(|| state_of(times) == 'T', "the times process didn't stop");
    let setting = std::thread::spawn(move || {
        let set = stopped.setattr(file, FATTR_MTIME, 0, 0);
        (stopped, set)
    });
    let records = File::open(state.join("records")).unwrap();
    until(|| held(one.id(), &records), "the server didn't take them");
    // As Ctrl-Z does.
    signal(one.id(), libc::SIGTSTP);
    until(
        || state_of(one.id()) == 'T' || in_set(one.id(), "ShdPnd", libc::SIGTSTP),
        "the stop didn't reach the server",
    );
    signal(times, libc::SIGCONT);

    assert_eq!(other.lookup(1, b"file").map(|(node, _)| node > 1), Ok(true));
    // It stops once it lets the records go, as the rest of its run did.
    until(|| state_of(one.id()) == 'T', "the server didn't stop");
    assert!(!held(one.id(), &records));
    signal(one.id(), libc::SIGCONT);
    let (stopped, set) = setting.join().unwrap();
    assert_eq!(set, 0);
    drop((stopped, other, resumed));
    assert!(one.wait().unwrap().success());
    assert!(two.wait().unwrap().success());
}

/// Resumes the times process and kills the server if the test fails before
/// it drops this, so that neither is left stopped. Drop it before the server
/// is reaped, so that its id is still the server's.
struct Resumed {
    server: u32,
    times: u32,
}

impl Drop for Resumed {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // Either may have ended, and a failed signal is no failure here.
            // SAFETY: `kill` takes and returns plain integers.
            unsafe {
                libc::kill(self.times as libc::pid_t, libc::SIGCONT);
                libc::kill(self.server as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}

fn signal(pid: u32, signal: i32) {
    // SAFETY: `kill` takes and returns plain integers.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, signal) }, 0);
}

/// Waits for `done`, and fails with `message` if it takes a minute.
#[track_caller]
fn until(done: impl Fn() -> bool, message: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "{message}");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The children of the process `pid`.
fn children(pid: u32) -> Vec<u32> {
    let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap();
    children
        .split_whitespace()
        .map(|child| child.parse().unwrap())
        .collect()
}

/// The state of the process `pid`, where `T` is stopped.
fn state_of(pid: u32) -> char {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let after = stat.rsplit_once(") ").unwrap().1;
    after.chars().next().unwrap()
}

/// Whether `signal` is in the process `pid`'s set `name`, as
/// `/proc/<pid>/status` names it: `ShdPnd` holds the signals that wait for
/// the process to take them, and `SigBlk` those that it holds back.
fn in_set(pid: u32, name: &str, signal: i32) -> bool {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let mask = (status.lines())
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
        .map(|mask| u64::from_str_radix(mask.trim(), 16).unwrap())
        .unwrap();
    mask & 1 << (signal - 1) != 0
}

/// Whether the process `pid` holds a `flock` on the file `file` has open,
/// as `/proc/locks` lists a holder: `1: FLOCK  ADVISORY  WRITE <pid>
/// <device>:<inode> ...`.
fn held(pid: u32, file: &File) -> bool {
    let (pid, ino) = (pid.to_string(), file.metadata().unwrap().ino());
    let locks = fs::read_to_string("/proc/locks").unwrap();
    locks.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.get(1) == Some(&"FLOCK")
            && fields.get(4) == Some(&pid.as_str())
            && fields
                .get(5)
                .is_some_and(|file| file.ends_with(&format!(":{ino}")))
    })
}
