//! A share of kept state, against the device's own relay in this process:
//! what the guest writes stays in the share's directory, as a copy-on-write
//! share keeps its changes, and the next server shows it again. It takes
//! what overlayfs needs of an upper layer, which `home_overlay` in T1 shows
//! on a real guest, and keeps each of those as a record too.

#![cfg(target_os = "linux")]

mod guest;

use guest::*;
use share::{Mode, Names, Root, Server};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::thread;

const GETXATTR: u32 = 22;
const LISTXATTR: u32 = 23;
const REMOVEXATTR: u32 = 24;
const FATTR_GID: u32 = 4;
const RENAME_WHITEOUT: u32 = 4;
const ERANGE: i32 = 34;
const ENODATA: i32 = 61;
const ENOSPC: i32 = 28;
/// The agent's uid and gid in the guest, which own everything in the share.
const AGENT: u32 = 1000;
const OPAQUE: &[u8] = b"trusted.overlay.opaque";

fn serve(dir: &Path) -> Guest {
    Guest::with(dir, Mode::State)
}

/// Serves the share of kept state in `dir`, and stops where `stop` says.
fn serve_stopping(dir: &Path, stop: Stop) -> Guest {
    let root = OwnedFd::from(File::open(dir).unwrap());
    Guest::stopping(Root::new(root, Mode::State), stop)
}

/// Serves the share of kept state in `dir`, and logs what the server syncs
/// and the steps of its moves, with each path from `dir`.
fn serve_logging(dir: &Path) -> (Guest, Log) {
    let root = OwnedFd::from(File::open(dir).unwrap());
    Guest::logging(Root::new(root, Mode::State), dir)
}

/// An fsync of the share's root, which has to succeed.
fn sync_root(guest: &mut Guest) {
    let listing = guest.opendir(1).unwrap();
    assert_eq!(guest.fsync(FSYNCDIR, 1, listing), 0);
}

fn getxattr(guest: &mut Guest, node: u64, name: &[u8], size: u32) -> Reply {
    let mut body = size.to_le_bytes().to_vec();
    body.extend([0; 4]);
    body.extend(named(name));
    guest.call(GETXATTR, node, &body)
}

fn listxattr(guest: &mut Guest, node: u64, size: u32) -> Reply {
    let mut body = size.to_le_bytes().to_vec();
    body.extend([0; 4]);
    guest.call(LISTXATTR, node, &body)
}

/// Gives `node` the owner `uid` and `gid`, as `struct fuse_setattr_in`.
fn chown(guest: &mut Guest, node: u64, uid: u32, gid: u32) -> i32 {
    let mut body = (FATTR_UID | FATTR_GID).to_le_bytes().to_vec();
    body.resize(76, 0);
    body.extend(uid.to_le_bytes());
    body.extend(gid.to_le_bytes());
    body.resize(88, 0);
    guest.call(SETATTR, node, &body).0
}

/// Every file beneath `dir`, which nothing in a share of kept state may
/// make anything but a regular file or a directory, or give an attribute
/// of overlayfs's.
fn plain(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let kind = fs::symlink_metadata(&path).unwrap().file_type();
        assert!(kind.is_file() || kind.is_dir(), "{path:?} is {kind:?}");
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut names = vec![0u8; 64 << 10];
        // SAFETY: `name` is NUL-terminated, and the buffer is as long as the
        // call is told it is.
        let len =
            unsafe { libc::llistxattr(name.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
        names.truncate(usize::try_from(len).unwrap());
        for held in names.split(|&byte| byte == 0) {
            let overlay = held.starts_with(b"trusted.") || held.starts_with(b"user.overlay.");
            assert!(!overlay, "{path:?} has {}", String::from_utf8_lossy(held));
        }
        if kind.is_dir() {
            plain(&path);
        }
    }
}

#[test]
fn the_next_server_shows_what_the_guest_wrote() {
    let dir = state("kept");
    let mut guest = serve(&dir);
    let (_, handle) = guest.create(1, b"notes.txt", 0).unwrap();
    assert_eq!(guest.write(handle, 0, b"kept"), Ok(4));
    guest.release(handle);
    let made = guest.mkdir(1, b"made").unwrap();
    assert_eq!(guest.setxattr(made, OPAQUE, b"y", 0), 0);
    assert_eq!(guest.setxattr(made, b"user.gone", b"soon", 0), 0);
    assert_eq!(guest.call(REMOVEXATTR, made, &named(b"user.gone")).0, 0);
    guest.symlink(made, b"link", b"../notes.txt").unwrap();
    assert_eq!(guest.mknod(made, b"whiteout", S_IFCHR, 0).map(drop), Ok(()));
    let notes = guest.walk("notes.txt").unwrap();
    assert_eq!(guest.setattr(notes, FATTR_MODE, 0, 0o600), 0);
    drop(guest);

    let mut guest = serve(&dir);
    assert_eq!(guest.read_file("notes.txt").unwrap(), b"kept");
    assert_eq!(guest.mode("notes.txt"), Ok(S_IFREG | 0o600));
    let link = guest.walk("made/link").unwrap();
    assert_eq!(
        guest.call(READLINK, link, &[]),
        (0, b"../notes.txt".to_vec())
    );
    assert_eq!(guest.mode("made/whiteout"), Ok(S_IFCHR));
    let made = guest.walk("made").unwrap();
    assert_eq!(
        getxattr(&mut guest, made, OPAQUE, 0),
        (0, vec![1, 0, 0, 0, 0, 0, 0, 0])
    );
    assert_eq!(getxattr(&mut guest, made, OPAQUE, 1), (0, b"y".to_vec()));
    let names = [OPAQUE, b"\0"].concat();
    assert_eq!(listxattr(&mut guest, made, 64), (0, names));
    assert_eq!(getxattr(&mut guest, made, b"user.gone", 64).0, ENODATA);
    let expected = [".", "..", "made", "notes.txt"].map(String::from);
    assert_eq!(guest.list(1), expected.into());
    drop(guest);
    plain(&dir);
}

// Something on the host can put another kind of file where the share keeps
// a file the guest wrote. The guest still sees the regular file it wrote,
// and can't open it, to read or to write. A directory there holds a file,
// so that its size isn't 0 on any filesystem.
#[test]
fn a_file_the_host_replaced_with_another_kind_is_one_the_guest_cant_open() {
    let dir = state("another-kind");
    let mut guest = serve(&dir);
    for name in [&b"dir"[..], b"link", b"pipe"] {
        write_new(&mut guest, 1, name, b"kept");
    }
    drop(guest);
    let tree = dir.join("tree");
    for name in ["dir", "link", "pipe"] {
        fs::remove_file(tree.join(name)).unwrap();
    }
    fs::create_dir(tree.join("dir")).unwrap();
    fs::write(tree.join("dir/inside"), "").unwrap();
    std::os::unix::fs::symlink("dir/inside", tree.join("link")).unwrap();
    make_special(&tree.join("pipe"), S_IFIFO | 0o600);

    let mut guest = serve(&dir);
    for name in ["dir", "link", "pipe"] {
        assert_eq!(guest.mode(name), Ok(S_IFREG | 0o644), "{name}");
        let node = guest.walk(name).unwrap();
        assert_eq!(guest.open(node, 0), Err(ELOOP), "{name}");
    }
    let pipe = guest.walk("pipe").unwrap();
    assert_eq!(guest.open(pipe, O_RDWR), Err(ELOOP));
    drop(guest);
    assert_eq!(
        fs::read_link(tree.join("link")).unwrap(),
        Path::new("dir/inside")
    );
    assert!(tree.join("dir/inside").is_file());
}

// A rename syncs the copy it moves, and moves what your host put in its
// place all the same.
#[test]
fn a_file_the_host_replaced_with_another_kind_is_renamed() {
    let dir = state("another-kind-renamed");
    let names = ["dir", "link", "pipe", "socket"];
    let mut guest = serve(&dir);
    make(&mut guest, &names.map(|name| (name, Some("kept"))));
    let tree = dir.join("tree");
    for name in names {
        fs::remove_file(tree.join(name)).unwrap();
    }
    fs::create_dir(tree.join("dir")).unwrap();
    std::os::unix::fs::symlink("gone", tree.join("link")).unwrap();
    make_special(&tree.join("pipe"), S_IFIFO | 0o600);
    make_special(&tree.join("socket"), S_IFSOCK | 0o600);

    for name in names {
        let moved = format!("{name}-moved");
        let renamed = guest.rename(1, name.as_bytes(), 1, moved.as_bytes(), 0);
        assert_eq!(renamed, 0, "{name}");
        assert!(fs::symlink_metadata(tree.join(&moved)).is_ok(), "{name}");
    }
}

// The server that starts makes each whiteout a stopped one left out, but not
// one whose directory your host removed or replaced with a file.
#[test]
fn a_whiteout_whose_directory_is_gone_stops_no_server() {
    let dir = state("whiteout-unmade");
    let mut guest = serve(&dir);
    for name in [&b"gone"[..], b"file"] {
        let made = guest.mkdir(1, name).unwrap();
        assert_eq!(guest.mknod(made, b"out", S_IFCHR, 0).map(drop), Ok(()));
    }
    write_new(&mut guest, 1, b"kept", b"kept");
    drop(guest);
    let tree = dir.join("tree");
    for name in ["gone", "file"] {
        fs::remove_dir_all(tree.join(name)).unwrap();
    }
    fs::write(tree.join("file"), "").unwrap();

    let mut guest = serve(&dir);
    assert_eq!(guest.read_file("kept").unwrap(), b"kept");
    assert!(!tree.join("gone").exists());
}

// A power loss can keep a record and lose the copy that it names. The next
// server drops what the records say of such a path, so its attributes don't
// come back with a new file there, for that server or a later one.
#[test]
fn a_record_whose_copy_is_lost_is_dropped_by_the_next_server() {
    let dir = state("lost");
    let mut guest = serve(&dir);
    make(
        &mut guest,
        &[
            ("lost", Some("L")),
            ("dir", None),
            ("dir-kept", None),
            ("dir/a", Some("A")),
            ("kept", Some("K")),
        ],
    );
    for name in ["lost", "dir", "dir/a", "kept"] {
        let node = guest.walk(name).unwrap();
        assert_eq!(guest.setxattr(node, b"user.old", b"y", 0), 0, "{name}");
    }
    drop(guest);
    fs::remove_file(dir.join("tree/lost")).unwrap();
    fs::remove_dir_all(dir.join("tree/dir")).unwrap();
    let records = || String::from_utf8(share::records::read(&dir).unwrap()).unwrap();
    let before = records();

    let mut guest = serve(&dir);
    let after = records();
    // A `DELETE` drops what the records say of a path and all beneath it.
    let dropped = "DELETE \"dir\"\nDELETE \"lost\"\n";
    assert_eq!(after.strip_prefix(&before), Some(dropped), "{after}");
    let kept = contents(&[("dir-kept", None), ("kept", Some("K"))]);
    assert_eq!(shown(&mut guest), kept);
    drop(guest);
    let mut guest = serve(&dir);
    assert_eq!(records(), after);

    make(
        &mut guest,
        &[("lost", Some("new")), ("dir", None), ("dir/a", Some("new"))],
    );
    for _ in 0..2 {
        for name in ["lost", "dir", "dir/a"] {
            let node = guest.walk(name).unwrap();
            let held = getxattr(&mut guest, node, b"user.old", 64);
            assert_eq!(held.0, ENODATA, "{name}");
        }
        let node = guest.walk("kept").unwrap();
        let held = getxattr(&mut guest, node, b"user.old", 64);
        assert_eq!(held, (0, b"y".to_vec()));
        drop(guest);
        guest = serve(&dir);
    }
}

// Your host can put a file in place of a directory, and a power loss can keep
// the record of a path and not that of its directory. One `DELETE` covers a
// lost path and all beneath it.
#[test]
fn what_a_lost_directory_held_is_dropped_once_by_the_next_server() {
    let dir = state("lost-directory");
    let mut guest = serve(&dir);
    make(
        &mut guest,
        &[
            ("file", None),
            ("file/a", None),
            ("file/a/b", None),
            ("file/a/b/c", Some("C")),
            ("file/z", Some("Z")),
            ("kept", Some("K")),
        ],
    );
    drop(guest);
    let tree = dir.join("tree");
    fs::remove_dir_all(tree.join("file")).unwrap();
    fs::write(tree.join("file"), "").unwrap();
    fs::create_dir_all(tree.join("up/on")).unwrap();
    fs::write(tree.join("up/on/x"), "").unwrap();
    let records = dir.join("records");
    let mut before = fs::read_to_string(&records).unwrap();
    for path in ["file/up", "up"] {
        before += &format!("DIR \"{path}/on\" 755\nFILE \"{path}/on/x\" 644\n");
    }
    fs::write(&records, &before).unwrap();

    let mut guest = serve(&dir);
    let after = fs::read_to_string(&records).unwrap();
    let dropped = ["file/a", "file/up/on", "file/z", "up/on"];
    let dropped = dropped.map(|path| format!("DELETE \"{path}\"\n")).concat();
    assert_eq!(after.strip_prefix(&before), Some(&dropped[..]), "{after}");
    assert!(!tree.join("up").exists());
    assert_eq!(guest.read_file("kept").unwrap(), b"K");
}

#[test]
fn an_extended_attribute_keeps_to_its_limits_and_flags() {
    let dir = state("xattr-flags");
    let mut guest = serve(&dir);
    let made = guest.mkdir(1, b"made").unwrap();
    assert_eq!(guest.setxattr(made, OPAQUE, b"y", 2), ENODATA);
    assert_eq!(guest.setxattr(made, OPAQUE, b"y", 1), 0);
    assert_eq!(guest.setxattr(made, OPAQUE, b"n", 1), EEXIST);
    assert_eq!(guest.setxattr(made, OPAQUE, b"n", 2), 0);
    assert_eq!(getxattr(&mut guest, made, OPAQUE, 0).1[..4], [1, 0, 0, 0]);
    assert_eq!(getxattr(&mut guest, made, OPAQUE, 1), (0, b"n".to_vec()));
    let long = vec![b'a'; 256];
    assert_eq!(guest.setxattr(made, &long, b"y", 0), ERANGE);
    assert_eq!(listxattr(&mut guest, made, 1).0, ERANGE);
    assert_eq!(guest.setxattr(made, OPAQUE, b"y", 4), EINVAL);
    // The names of one file's attributes fit in 64 KiB.
    let name = |at: usize| format!("user.{at:0250}").into_bytes();
    let fit = (1 << 16) / 256 - 1;
    for at in 0..fit {
        assert_eq!(guest.setxattr(made, &name(at), b"", 0), 0, "{at}");
    }
    assert_eq!(guest.setxattr(made, &name(fit), b"", 0), ENOSPC);
    assert_eq!(guest.setxattr(made, &name(0), b"again", 0), 0);
    assert_eq!(
        guest.call(REMOVEXATTR, made, &named(b"user.none")).0,
        ENODATA
    );
}

#[test]
fn a_whiteout_rename_leaves_a_whiteout_and_an_exchange_trades_places() {
    let dir = state("renames");
    let mut guest = serve(&dir);
    guest.create(1, b"moved.txt", 0).unwrap();
    assert_eq!(
        guest.rename(1, b"moved.txt", 1, b"there.txt", RENAME_WHITEOUT),
        0
    );
    let left = guest.mkdir(1, b"left").unwrap();
    guest.create(left, b"from-left", 0).unwrap();
    assert_eq!(guest.setxattr(left, OPAQUE, b"y", 0), 0);
    let right = guest.mkdir(1, b"right").unwrap();
    guest.create(right, b"from-right", 0).unwrap();
    assert_eq!(guest.rename(1, b"left", 1, b"right", RENAME_EXCHANGE), 0);
    // The guest's nodes follow what they name.
    assert_eq!(
        guest.list(left),
        [".", "..", "from-left"].map(String::from).into()
    );
    assert_eq!(guest.rename(1, b"left", 1, b"left", RENAME_EXCHANGE), 0);
    let both = RENAME_EXCHANGE | RENAME_NOREPLACE;
    assert_eq!(guest.rename(1, b"left", 1, b"right", both), EINVAL);
    assert_eq!(
        guest.rename(1, b"left", 1, b"none", RENAME_EXCHANGE),
        ENOENT
    );
    // A name that starts with the other is a place of its own.
    let longer = guest.mkdir(1, b"leftover").unwrap();
    assert_eq!(guest.rename(1, b"left", 1, b"leftover", RENAME_EXCHANGE), 0);
    assert_eq!(guest.list(longer), [".", ".."].map(String::from).into());
    assert_eq!(guest.rename(1, b"left", 1, b"leftover", RENAME_EXCHANGE), 0);
    drop(guest);

    let mut guest = serve(&dir);
    assert_eq!(guest.mode("moved.txt"), Ok(S_IFCHR));
    assert_eq!(guest.mode("there.txt").map(kind), Ok(S_IFREG));
    let left = guest.walk("left").unwrap();
    let right = guest.walk("right").unwrap();
    assert_eq!(
        guest.list(left),
        [".", "..", "from-right"].map(String::from).into()
    );
    assert_eq!(
        guest.list(right),
        [".", "..", "from-left"].map(String::from).into()
    );
    assert_eq!(getxattr(&mut guest, right, OPAQUE, 1), (0, b"y".to_vec()));
    assert_eq!(getxattr(&mut guest, left, OPAQUE, 1).0, ENODATA);
    drop(guest);
    plain(&dir);
}

// spec(PERSIST): In persisted state, a run can give a file or a directory the owner it already has, which changes nothing, even after that run removes it or renames another over it while a process works in the directory or has the file open.
#[test]
fn a_file_takes_the_owner_it_has_and_no_other() {
    let dir = state("owner");
    let mut guest = serve(&dir);
    let check = |guest: &mut Guest, node| {
        let before = guest.call(GETATTR, node, &[0; 16]);
        assert_eq!(before.0, 0);
        assert_eq!(chown(guest, node, AGENT, AGENT), 0);
        assert_eq!(chown(guest, node, 0, AGENT), EPERM);
        assert_eq!(chown(guest, node, AGENT, 0), EPERM);
        assert_eq!(guest.call(GETATTR, node, &[0; 16]), before);
    };
    // The share's root, before anything in it has a record.
    check(&mut guest, 1);
    let files = [b"file", b"over"].map(|name| guest.create(1, name, 0).unwrap().0);
    let dirs = [b"work", b"into"].map(|name| guest.mkdir(1, name).unwrap());
    for node in files.into_iter().chain(dirs) {
        check(&mut guest, node);
    }
    write_new(&mut guest, 1, b"new", b"");
    guest.mkdir(1, b"sub").unwrap();
    assert_eq!(guest.remove(UNLINK, 1, b"file"), 0);
    assert_eq!(guest.remove(RMDIR, 1, b"work"), 0);
    assert_eq!(guest.rename(1, b"new", 1, b"over", 0), 0);
    assert_eq!(guest.rename(1, b"sub", 1, b"into", 0), 0);
    for node in files.into_iter().chain(dirs) {
        check(&mut guest, node);
    }
}

// As the guest's kernel does to clear a setuid bit at a `chown`.
#[test]
fn an_owner_and_a_mode_in_one_request_change_the_mode() {
    let dir = state("owner-and-mode");
    let mut guest = serve(&dir);
    let [named, removed] = [b"named", b"other"].map(|name| guest.create(1, name, 0).unwrap().0);
    assert_eq!(guest.remove(UNLINK, 1, b"other"), 0);
    for node in [named, removed] {
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, 0o4755), 0);
        let mut body = (FATTR_UID | FATTR_GID | FATTR_MODE).to_le_bytes().to_vec();
        body.resize(68, 0);
        body.extend([0o755, 0, AGENT, AGENT, 0].map(u32::to_le_bytes).concat());
        assert_eq!(guest.call(SETATTR, node, &body).0, 0);
        assert_eq!(mode_of(&mut guest, node), S_IFREG | 0o755);
    }
}

#[test]
fn a_record_half_written_goes_and_a_bad_one_stops_the_server() {
    let dir = state("records");
    let mut guest = serve(&dir);
    guest.mkdir(1, b"made").unwrap();
    drop(guest);
    let records = dir.join("records");
    let whole = fs::read(&records).unwrap();
    let mut file = OpenOptions::new().append(true).open(&records).unwrap();
    file.write_all(b"FILE \"made/half").unwrap();
    drop(file);

    // A server that stopped there may have made the file, too.
    fs::write(dir.join("tree/made/half"), b"").unwrap();
    // Or it moved a directory, with what it holds, before it recorded that.
    fs::create_dir_all(dir.join("tree/moved/inside")).unwrap();

    let mut guest = serve(&dir);
    assert_eq!(fs::read(&records).unwrap(), whole);
    assert_eq!(guest.mode("made").map(kind), Ok(S_IFDIR));
    let made = guest.walk("made").unwrap();
    assert_eq!(guest.lookup(made, b"half"), Err(ENOENT));
    assert!(guest.create(made, b"half", 0).is_ok());
    assert_eq!(guest.lookup(1, b"moved"), Err(ENOENT));
    assert!(!dir.join("tree/moved").exists());
    drop(guest);

    fs::write(&records, b"FILE \"../outside\" 644\n").unwrap();
    let root = OwnedFd::from(File::open(&*dir).unwrap());
    let started = Server::new(vec![Root::new(root, Mode::State)]);
    let error = started.err().map(|error| error.to_string());
    assert_eq!(
        error.as_deref(),
        Some("bad record \"FILE \\\"../outside\\\" 644\"")
    );
}

#[test]
fn a_copy_on_write_share_takes_none_of_what_overlayfs_needs() {
    let tree = Tree::new("cow-overlay");
    let mut guest = Guest::cow(&tree.root, &tree.base.join("pending"));
    let dir = guest.walk("dir").unwrap();
    assert_eq!(guest.setxattr(dir, OPAQUE, b"y", 0), ENOSYS);
    assert_eq!(getxattr(&mut guest, dir, OPAQUE, 0).0, ENOSYS);
    let flags = [RENAME_WHITEOUT, RENAME_EXCHANGE];
    for flag in flags {
        assert_eq!(guest.rename(1, b"hello.txt", 1, b"link", flag), EINVAL);
    }
    let hello = guest.walk("hello.txt").unwrap();
    assert_eq!(chown(&mut guest, hello, AGENT, AGENT), EPERM);
}

#[test]
fn two_servers_serve_one_share_and_each_sees_what_the_other_records() {
    let dir = state("two");
    let mut one = serve(&dir);
    let mut two = serve(&dir);
    let (_, handle) = one.create(1, b"session", 0).unwrap();
    assert_eq!(one.write(handle, 0, b"first"), Ok(5));
    one.release(handle);
    assert_eq!(two.read_file("session").unwrap(), b"first");
    let made = two.mkdir(1, b"made").unwrap();
    assert_eq!(one.mode("made").map(kind), Ok(S_IFDIR));
    assert_eq!(two.rename(1, b"session", made, b"moved", 0), 0);
    assert_eq!(one.lookup(1, b"session"), Err(ENOENT));
    assert_eq!(one.read_file("made/moved").unwrap(), b"first");
    let theirs = one.walk("made").unwrap();
    let (_, handle) = one.create(theirs, b"gone", 0).unwrap();
    one.release(handle);
    assert_eq!(two.remove(UNLINK, made, b"gone"), 0);
    assert_eq!(one.lookup(theirs, b"gone"), Err(ENOENT));
    assert_eq!(
        one.list(theirs),
        [".", "..", "moved"].map(String::from).into()
    );

    // Both make one new directory, and the second finds it there.
    assert!(one.mkdir(1, b"both").is_ok());
    assert_eq!(two.mkdir(1, b"both"), Err(EEXIST));
    assert_eq!(two.mode("both").map(kind), Ok(S_IFDIR));
    drop((one, two));

    let mut next = serve(&dir);
    let expected = [".", "..", "both", "made"].map(String::from);
    assert_eq!(next.list(1), expected.into());
    assert_eq!(next.read_file("made/moved").unwrap(), b"first");
    drop(next);
    plain(&dir);
}

#[test]
fn a_lock_through_one_server_holds_against_the_other() {
    let dir = state("locks");
    let mut one = serve(&dir);
    let mut two = serve(&dir);
    let (_, mine) = one.create(1, b"lock", 0).unwrap();
    let node = two.walk("lock").unwrap();
    let theirs = two.open(node, O_RDWR).unwrap();
    for flags in [LK_FLOCK, 0] {
        assert_eq!(one.lock(SETLK, mine, 7, F_WRLCK, flags).0, 0);
        assert_eq!(two.lock(SETLK, theirs, 8, F_WRLCK, flags).0, EAGAIN);
        assert_eq!(two.lock(SETLK, theirs, 8, F_RDLCK, flags).0, EAGAIN);
        assert_eq!(one.lock(SETLK, mine, 7, F_UNLCK, flags).0, 0);
        assert_eq!(two.lock(SETLK, theirs, 8, F_WRLCK, flags).0, 0);
        assert_eq!(one.lock(SETLK, mine, 7, F_RDLCK, flags).0, EAGAIN);
        assert_eq!(two.lock(SETLK, theirs, 8, F_UNLCK, flags).0, 0);
    }
}

/// Whether something waits for a `flock` on the file `file` has open, as
/// `/proc/locks` shows.
fn waits_for(file: &File) -> bool {
    let ino = file.metadata().unwrap().ino();
    let locks = fs::read_to_string("/proc/locks").unwrap();
    locks
        .lines()
        .any(|line| line.contains("-> FLOCK") && line.contains(&format!(":{ino} ")))
}

fn flock(file: &File, operation: i32) {
    // SAFETY: `file` is open, and the call takes no pointer.
    assert_eq!(unsafe { libc::flock(file.as_raw_fd(), operation) }, 0);
}

#[test]
fn a_server_that_starts_while_another_changes_the_tree_keeps_the_change() {
    let dir = state("starting");
    drop(serve(&dir));
    // A server holds the records while it changes the tree and records
    // the change, and this one has made a file it hasn't recorded yet.
    let mut records = OpenOptions::new()
        .append(true)
        .open(dir.join("records"))
        .unwrap();
    flock(&records, libc::LOCK_EX);
    fs::write(dir.join("tree/made"), b"").unwrap();
    let starting = thread::spawn({
        let dir = dir.to_path_buf();
        move || serve(&dir)
    });
    while !starting.is_finished() && !waits_for(&records) {
        thread::yield_now();
    }
    records.write_all(b"FILE \"made\" 644\n").unwrap();
    flock(&records, libc::LOCK_UN);
    let mut guest = starting.join().unwrap();
    assert_eq!(guest.mode("made"), Ok(S_IFREG | 0o644));
}

#[test]
fn a_file_the_other_server_replaces_is_a_new_node() {
    let dir = state("replaced");
    let mut one = serve(&dir);
    let mut two = serve(&dir);
    let (first, handle) = one.create(1, b"x", 0).unwrap();
    one.release(handle);
    assert_eq!(two.remove(UNLINK, 1, b"x"), 0);
    let (_, handle) = two.create(1, b"x", 0).unwrap();
    two.release(handle);
    let (again, _) = one.lookup(1, b"x").unwrap();
    assert_ne!(again, first);
    assert_eq!(one.call(GETATTR, first, &[0; 16]).0, ENOENT);
}

// spec(PERSIST): When another run renames a file or directory, a run sees it removed and made again at the new name, with a new inode number.
#[test]
fn a_rename_through_the_other_server_is_a_removal_and_a_new_file() {
    let dir = state("renamed");
    let mut one = serve(&dir);
    let mut two = serve(&dir);
    let (file, handle) = one.create(1, b"file", 0).unwrap();
    one.release(handle);
    let made = one.mkdir(1, b"dir").unwrap();
    let (child, handle) = one.create(made, b"child", 0).unwrap();
    one.release(handle);
    assert_eq!(two.rename(1, b"file", 1, b"moved", 0), 0);
    assert_eq!(two.rename(1, b"dir", 1, b"moved-dir", 0), 0);
    // What the other run makes again at the old names is new to this one.
    let (_, handle) = two.create(1, b"file", 0).unwrap();
    two.release(handle);
    let again = two.mkdir(1, b"dir").unwrap();
    let (_, handle) = two.create(again, b"child", 0).unwrap();
    two.release(handle);
    for old in [file, made, child] {
        assert_eq!(one.call(GETATTR, old, &[0; 16]).0, ENOENT);
    }
    assert_eq!(one.lookup(made, b"child"), Err(ENOENT));
    for (old, new) in [
        (file, "moved"),
        (made, "moved-dir"),
        (child, "moved-dir/child"),
    ] {
        assert_ne!(one.walk(new).unwrap(), old);
    }
}

// spec(PERSIST): When another run renames a file or directory, a run sees it removed and made again at the new name, with a new inode number.
#[test]
fn a_rename_through_the_other_server_gives_a_new_inode_number() {
    let dir = state("renamed-inodes");
    let mut one = serve(&dir);
    let mut two = serve(&dir);
    write_new(&mut one, 1, b"file", b"first");
    write_new(&mut one, 1, b"other", b"second");
    let made = one.mkdir(1, b"dir").unwrap();
    write_new(&mut one, made, b"child", b"third");
    let mut seen = BTreeSet::new();
    let mut new = |guest: &mut Guest, paths: &[&str]| {
        for path in paths {
            let inode = guest.inode_of(path);
            assert!(seen.insert(inode), "{path} has {inode} of {seen:?}");
            // It keeps that one, which its directory lists too.
            assert_eq!(guest.inode_of(path), inode, "{path}");
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            let parent = guest.walk(parent).unwrap();
            assert_eq!(guest.list_inodes(parent)[name], inode, "{path}");
        }
    };
    new(&mut one, &["file", "other", "dir", "dir/child"]);

    // A file that this run has open is the one it was, though the other run
    // gave it, or a directory above it, another name.
    let open = ["file", "dir/child"].map(|path| {
        let node = one.walk(path).unwrap();
        (node, one.open(node, O_RDWR).unwrap(), one.inode(node))
    });
    assert_eq!(two.rename(1, b"file", 1, b"moved", 0), 0);
    assert_eq!(two.rename(1, b"dir", 1, b"moved-dir", 0), 0);
    new(&mut one, &["moved", "moved-dir", "moved-dir/child"]);
    for (node, handle, inode) in open {
        assert_eq!(one.inode(node), inode);
        // `FATTR_SIZE | FATTR_FH`, through the handle, answers with it too.
        let mut body = u64::from(FATTR_SIZE | 64).to_le_bytes().to_vec();
        body.extend(handle.to_le_bytes());
        body.resize(88, 0);
        let (error, attr) = one.call(SETATTR, node, &body);
        assert_eq!((error, &attr[16..24]), (0, &inode.to_le_bytes()[..]));
        // Its mode and times are those of the new name, which this run can
        // still change there.
        for change in [FATTR_MODE, FATTR_MTIME] {
            assert_eq!(one.setattr(node, change, 0, 0o600), ENOENT);
        }
        one.release(handle);
    }

    let exchange = RENAME_EXCHANGE;
    assert_eq!(two.rename(1, b"moved", 1, b"other", exchange), 0);
    new(&mut one, &["moved", "other"]);

    // This run's own rename keeps the number that the other's gave.
    let inodes = ["moved", "moved-dir/child"].map(|path| one.inode_of(path));
    assert_eq!(one.rename(1, b"moved", 1, b"mine", 0), 0);
    assert_eq!(one.rename(1, b"moved-dir", 1, b"my-dir", 0), 0);
    assert_eq!(
        ["mine", "my-dir/child"].map(|path| one.inode_of(path)),
        inodes
    );
}

// spec(PERSIST): `fstat` on a file in persisted state that a run has open still describes that file, after any run of the agent removes it or renames another over it.
#[test]
fn a_removed_file_that_is_open_shows_the_mode_the_other_server_gave_it() {
    let dir = state("removed-modes");
    let mut one = serve(&dir);
    let mut two = serve(&dir);
    let made = one.mkdir(1, b"dir").unwrap();
    let names = ["removed", "replaced", "mine", "over"];
    let files = names.map(|name| (1, name)).into_iter();
    let open: Vec<_> = (files.chain([(made, "beneath")]))
        .map(|(parent, name)| {
            let (node, handle) = one.create(parent, name.as_bytes(), 0).unwrap();
            one.write(handle, 0, name.as_bytes()).unwrap();
            (node, one.inode(node), name.len() as u64)
        })
        .collect();
    write_new(&mut one, 1, b"other", b"");
    write_new(&mut one, 1, b"last", b"");
    for path in names.into_iter().chain(["dir/beneath"]) {
        let node = two.walk(path).unwrap();
        assert_eq!(two.setattr(node, FATTR_MODE, 0, 0o600), 0);
    }

    // The other server takes these away before this one reads the new modes,
    // and what it makes at the name afterwards is another file.
    assert_eq!(two.remove(UNLINK, 1, b"removed"), 0);
    let (again, _) = two.create(1, b"removed", 0).unwrap();
    assert_eq!(two.setattr(again, FATTR_MODE, 0, 0o640), 0);
    assert_eq!(two.remove(UNLINK, 1, b"removed"), 0);
    assert_eq!(two.rename(1, b"other", 1, b"replaced", 0), 0);
    assert_eq!(two.rename(1, b"dir", 1, b"moved", 0), 0);
    // This one takes these away itself.
    assert_eq!(one.remove(UNLINK, 1, b"mine"), 0);
    assert_eq!(one.rename(1, b"last", 1, b"over", 0), 0);
    for (node, inode, size) in open {
        assert_eq!(mode_of(&mut one, node), S_IFREG | 0o600, "{node}");
        assert_eq!(one.inode(node), inode);
        assert_eq!(one.size(node, None), Ok(size));
    }
}

/// Writes, changes, and renames files and directories in a share, and checks
/// that each keeps its inode number, though the guest forgets it each time.
fn keeps_inode_numbers(guest: &mut Guest) {
    let made = guest.mkdir(1, b"made").unwrap();
    write_new(guest, made, b"file", b"first");
    write_new(guest, 1, b"kept", b"first");
    guest.symlink(1, b"link", b"kept").unwrap();
    let mut paths = ["", "made", "made/file", "kept", "link"];
    let before = paths.map(|path| guest.inode_of(path));
    let different: BTreeSet<_> = before.iter().collect();
    assert_eq!(different.len(), paths.len(), "{before:?}");
    let unchanged = |guest: &mut Guest, paths: [&str; 5]| {
        assert_eq!(paths.map(|path| guest.inode_of(path)), before);
        for (path, inode) in paths.into_iter().zip(before).skip(1) {
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            let parent = guest.walk(parent).unwrap();
            assert_eq!(guest.list_inodes(parent)[name], inode, "{path}");
        }
        let made = guest.walk(paths[1]).unwrap();
        let listed = guest.list_inodes(made);
        assert_eq!((listed["."], listed[".."]), (before[1], before[0]));
    };
    unchanged(guest, paths);
    for path in ["made/file", "kept"] {
        guest.overwrite(path, b"second").unwrap();
        unchanged(guest, paths);
    }
    for path in ["", "made", "kept"] {
        let node = guest.walk(path).unwrap();
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, 0o700), 0);
        unchanged(guest, paths);
    }
    for (at, from, to) in [(1, "made", "moved"), (3, "kept", "new"), (4, "link", "to")] {
        assert_eq!(guest.rename(1, from.as_bytes(), 1, to.as_bytes(), 0), 0);
        paths[at] = to;
        paths[2] = "moved/file";
        unchanged(guest, paths);
    }
}

// spec(PERSIST): Without `PERSIST home`, a file or a directory in persisted state keeps its inode number while a run lasts, even once the agent changes or renames it.
#[test]
fn a_file_or_a_directory_in_kept_state_keeps_its_inode_number() {
    let dir = state("inodes");
    keeps_inode_numbers(&mut serve(&dir));
    // Some of the names are kept, and the others are the run's.
    let (kept, run) = (state("inodes-kept"), state("inodes-run"));
    keeps_inode_numbers(&mut serve_names(&kept, &run, &["made", "moved", "new"]));
}

/// A share of kept state in `kept` that keeps only `names` at its root,
/// and everything else in `run`.
fn names_root(kept: &Path, run: &Path, names: &[&str]) -> Root {
    let kept = OwnedFd::from(File::open(kept).unwrap());
    let run = OwnedFd::from(File::open(run).unwrap());
    let names = names.iter().map(|name| CString::new(*name).unwrap());
    let names = Names::new(names.collect(), run).unwrap();
    Root::new(kept, Mode::Names(names))
}

fn serve_names(kept: &Path, run: &Path, names: &[&str]) -> Guest {
    Guest::serving(names_root(kept, run, names))
}

/// Writes `data` to a new file `name` in `parent`.
fn write_new(guest: &mut Guest, parent: u64, name: &[u8], data: &[u8]) {
    let (_, handle) = guest.create(parent, name, 0).unwrap();
    assert_eq!(guest.write(handle, 0, data), Ok(data.len() as u32));
    guest.release(handle);
}

#[test]
fn a_share_of_listed_names_keeps_them_alone() {
    let kept = state("names");
    const SIGN_IN: &[&str] = &[".credentials.json"];
    let run = state("names-run-1");
    let mut guest = serve_names(&kept, &run, SIGN_IN);
    write_new(&mut guest, 1, b".credentials.json", b"old");
    drop(guest);
    drop(run);

    let run = state("names-run-2");
    let mut guest = serve_names(&kept, &run, SIGN_IN);
    assert_eq!(guest.read_file(".credentials.json").unwrap(), b"old");
    write_new(&mut guest, 1, b".credentials.json.tmp", b"new");
    let renamed = guest.rename(1, b".credentials.json.tmp", 1, b".credentials.json", 0);
    assert_eq!(renamed, 0);
    write_new(&mut guest, 1, b"history.jsonl", b"history");
    let todos = guest.mkdir(1, b"todos").unwrap();
    write_new(&mut guest, todos, b"a.json", b"todo");
    let expected = [".", "..", ".credentials.json", "history.jsonl", "todos"];
    assert_eq!(guest.list(1), expected.map(String::from).into());
    drop(guest);
    // What the guest wrote but the share doesn't keep went to the run's
    // directory.
    assert_eq!(
        fs::read(run.join("tree/history.jsonl")).unwrap(),
        b"history"
    );
    assert!(!kept.join("tree/history.jsonl").exists());
    drop(run);

    let run = state("names-run-3");
    let mut guest = serve_names(&kept, &run, SIGN_IN);
    assert_eq!(guest.read_file(".credentials.json").unwrap(), b"new");
    assert_eq!(
        guest.list(1),
        [".", "..", ".credentials.json"].map(String::from).into()
    );
    assert_eq!(guest.lookup(1, b".credentials.json.tmp"), Err(ENOENT));
    drop(guest);
    plain(&kept);
}

// spec(PERSIST): When another run renames a file or directory, a run sees it removed and made again at the new name, with a new inode number.
#[test]
fn two_servers_of_listed_names_share_their_locks_and_renames() {
    let kept = state("names-two");
    let (run_one, run_two) = (state("names-two-1"), state("names-two-2"));
    const AUTH: &[&str] = &["auth.json", "auth.json.lock"];
    let mut one = serve_names(&kept, &run_one, AUTH);
    let mut two = serve_names(&kept, &run_two, AUTH);
    let (_, mine) = one.create(1, b"auth.json.lock", 0).unwrap();
    let node = two.walk("auth.json.lock").unwrap();
    let theirs = two.open(node, O_RDWR).unwrap();
    for flags in [LK_FLOCK, 0] {
        assert_eq!(one.lock(SETLK, mine, 7, F_WRLCK, flags).0, 0);
        assert_eq!(two.lock(SETLK, theirs, 8, F_WRLCK, flags).0, EAGAIN);
        assert_eq!(one.lock(SETLK, mine, 7, F_UNLCK, flags).0, 0);
        assert_eq!(two.lock(SETLK, theirs, 8, F_WRLCK, flags).0, 0);
        assert_eq!(two.lock(SETLK, theirs, 8, F_UNLCK, flags).0, 0);
    }

    write_new(&mut one, 1, b"auth.json", b"first");
    let (first, _) = two.lookup(1, b"auth.json").unwrap();
    // The other server's name for its sign-in isn't this one's to see.
    write_new(&mut one, 1, b"auth.json.tmp", b"second");
    assert_eq!(two.lookup(1, b"auth.json.tmp"), Err(ENOENT));
    assert_eq!(one.rename(1, b"auth.json.tmp", 1, b"auth.json", 0), 0);
    assert_eq!(two.call(GETATTR, first, &[0; 16]).0, ENOENT);
    let (again, _) = two.lookup(1, b"auth.json").unwrap();
    assert_ne!(again, first);
    assert_eq!(two.read_file("auth.json").unwrap(), b"second");
    // And back, to a name the share doesn't keep.
    assert_eq!(two.rename(1, b"auth.json", 1, b"auth.json.old", 0), 0);
    assert_eq!(one.lookup(1, b"auth.json"), Err(ENOENT));
    assert_eq!(two.read_file("auth.json.old").unwrap(), b"second");
    assert_eq!(one.lookup(1, b"auth.json.old"), Err(ENOENT));
}

#[test]
fn a_listed_directory_is_kept_with_what_it_holds() {
    let kept = state("names-dir");
    let run = state("names-dir-1");
    let mut guest = serve_names(&kept, &run, &["skills"]);
    let made = guest.mkdir(1, b"made").unwrap();
    let inner = guest.mkdir(made, b"inner").unwrap();
    write_new(&mut guest, inner, b"SKILL.md", b"skill");
    assert_eq!(guest.rename(1, b"made", 1, b"skills", 0), 0);
    drop(guest);
    drop(run);

    let run = state("names-dir-2");
    let mut guest = serve_names(&kept, &run, &["skills"]);
    let skill = guest.read_file("skills/inner/SKILL.md");
    assert_eq!(skill.unwrap(), b"skill");
    assert_eq!(
        guest.list(1),
        [".", "..", "skills"].map(String::from).into()
    );
    drop(guest);

    let directory = || OwnedFd::from(File::open(&*run).unwrap());
    for name in ["a/b", ".", "..", "", "/"] {
        let names = vec![CString::new(name).unwrap()];
        assert!(Names::new(names, directory()).is_err(), "{name:?}");
    }
}

#[test]
fn a_rename_between_two_filesystems_fails_and_changes_nothing() {
    let kept = state("names-exdev");
    /// A directory on another filesystem, removed when it drops.
    struct Elsewhere(std::path::PathBuf);
    impl Drop for Elsewhere {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let run = Elsewhere(Path::new("/dev/shm").join(format!("share-exdev-{}", std::process::id())));
    let run = &run.0;
    let _ = fs::remove_dir_all(run);
    fs::create_dir(run).unwrap();
    let devices = [&*kept, run.as_path()].map(|dir| fs::metadata(dir).unwrap().dev());
    assert_ne!(devices[0], devices[1], "/dev/shm is another filesystem");
    let mut guest = serve_names(&kept, run, &["skills"]);
    guest.mkdir(1, b"skills").unwrap();
    guest.mkdir(1, b"made").unwrap();
    assert_eq!(guest.rename(1, b"made", 1, b"skills", 0), EXDEV);
    assert_eq!(guest.mode("skills").map(kind), Ok(S_IFDIR));
    assert_eq!(guest.mode("made").map(kind), Ok(S_IFDIR));
}

#[test]
fn a_path_forgotten_while_no_server_serves_is_gone_for_the_next_one() {
    let dir = state("forgotten");
    let mut guest = serve(&dir);
    let upper = guest.mkdir(1, b"upper").unwrap();
    let held = guest.mkdir(upper, b"held").unwrap();
    write_new(&mut guest, held, b"secret", b"token");
    write_new(&mut guest, held, b"kept", b"kept");
    assert_eq!(guest.mknod(held, b"gone", S_IFCHR, 0).map(drop), Ok(()));
    let inside = guest.mkdir(held, b"dir").unwrap();
    write_new(&mut guest, inside, b"deep", b"deep");
    drop(guest);
    // A server that stopped writing a record left half of one.
    let records = dir.join("records");
    let whole = fs::read(&records).unwrap();
    let mut file = OpenOptions::new().append(true).open(&records).unwrap();
    file.write_all(b"FILE \"upper/half").unwrap();
    drop(file);

    let forgotten: [&[u8]; 4] = [
        b"upper/held/secret",
        b"upper/held/gone",
        b"upper/held/dir",
        b"upper/never",
    ];
    share::records::forget(&dir, &forgotten).unwrap();
    let text = fs::read(&records).unwrap();
    assert!(
        text.starts_with(&whole),
        "{}",
        String::from_utf8_lossy(&text)
    );
    for gone in ["secret", "gone", "dir"] {
        assert!(!dir.join("tree/upper/held").join(gone).exists(), "{gone}");
    }
    let mut guest = serve(&dir);
    let held = guest.walk("upper/held").unwrap();
    for gone in [&b"secret"[..], b"gone", b"dir"] {
        assert_eq!(guest.lookup(held, gone), Err(ENOENT));
    }
    assert_eq!(guest.read_file("upper/held/kept").unwrap(), b"kept");
    drop(guest);
    // Nothing is left to forget, so the records stay as they are.
    let text = fs::read(&records).unwrap();
    share::records::forget(&dir, &forgotten).unwrap();
    assert_eq!(fs::read(&records).unwrap(), text);
}

/// Not a check of its own: the next test runs it, with a limit of 256 open
/// files.
#[test]
#[ignore = "another test runs this one"]
fn forget_nested() {
    let dir = std::env::var_os(CHANGED).expect(CHANGED);
    share::records::forget(Path::new(&dir), &[b"login"]).unwrap();
}

// From #3570: an agent can nest directories at the path of a login file
// deeper than the limit on open files, and each run forgets that path.
#[test]
fn forget_removes_directories_nested_deeper_than_the_limit_on_open_files() {
    let dir = state("forget-nested");
    let nested = vec!["d"; 300].join("/");
    fs::create_dir_all(dir.join("tree/login").join(nested)).unwrap();
    fs::write(dir.join("records"), "DIR \"login\" 755\n").unwrap();

    let output = Command::new("sh")
        .args(["-c", "ulimit -n 256 && exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "--ignored", "--nocapture", "forget_nested"])
        .env(CHANGED, &*dir)
        .output()
        .unwrap();

    let said = [output.stdout, output.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    assert!(output.status.success(), "{said}");
    assert!(said.contains("1 passed"), "{said}");
    assert!(!dir.join("tree/login").exists());
}

// `forget` drops the records of a move that a stopped server never made,
// so the `DELETE` it adds after them doesn't make them count.
#[test]
fn forget_leaves_a_move_that_was_never_made_undone() {
    let dir = state("forget-unmoved");
    let stop = Stop::default();
    let mut guest = serve_stopping(&dir, stop.clone());
    make(&mut guest, &[("a", Some("A")), ("other", Some("O"))]);
    stop.at(1);
    assert_eq!(guest.rename_or_stop(1, b"a", 1, b"b", 0), None);
    drop(guest);
    share::records::forget(&dir, &[b"other"]).unwrap();
    assert_eq!(shown(&mut serve(&dir)), contents(&[("a", Some("A"))]));
}

// `ap` adds records as one group, so a server shows all that they say, or,
// if `ap` was killed as it wrote them, what the share held before.
#[test]
fn records_added_while_no_server_serves_all_count_or_none_do() {
    let dir = state("added");
    let mut guest = serve(&dir);
    make(
        &mut guest,
        &[("repo", None), ("repo/a", Some("A")), ("repo/b", Some("B"))],
    );
    drop(guest);
    let before = fs::read(dir.join("records")).unwrap();
    let text = share::records::read(&dir).unwrap();
    assert_eq!(text, before);
    let copies = || {
        // The server before this pruned what no record names, and removed
        // what one deletes.
        fs::write(dir.join("tree/repo/b"), "B").unwrap();
        fs::create_dir_all(dir.join("tree/repo/new")).unwrap();
        fs::write(dir.join("tree/repo/new/c"), "C").unwrap();
    };
    copies();
    let lines = [
        &b"XATTR \"repo\" \"trusted.overlay.opaque\" \"y\"\n"[..],
        b"DIR \"repo/new\" 755\n",
        b"FILE \"repo/new/c\" 644\n",
        b"DELETE \"repo/b\"\n",
    ];
    share::records::add(&dir, b"repo", &lines.map(<[u8]>::to_vec)).unwrap();
    let whole = share::records::read(&dir).unwrap();
    assert_eq!(whole, fs::read(dir.join("records")).unwrap());

    let after = [
        ("repo", None),
        ("repo/a", Some("A")),
        ("repo/new", None),
        ("repo/new/c", Some("C")),
    ];
    // Up to the end of the last record that the group counts, it doesn't.
    let last = b"MOVED \"repo\"\n".len();
    for end in before.len()..=whole.len() {
        copies();
        fs::write(dir.join("records"), &whole[..end]).unwrap();
        let mut guest = serve(&dir);
        if end < whole.len() - last {
            let held = contents(&[("repo", None), ("repo/a", Some("A")), ("repo/b", Some("B"))]);
            assert_eq!(shown(&mut guest), held, "{end}");
        } else {
            assert_eq!(shown(&mut guest), contents(&after), "{end}");
            let repo = guest.walk("repo").unwrap();
            assert_eq!(getxattr(&mut guest, repo, OPAQUE, 1), (0, b"y".to_vec()));
        }
    }
}

/// The directory of the state that a test which another runs changes.
const CHANGED: &str = "STATE_TEST_CHANGED";

/// Runs the ignored test `name` under `strace`, for the state in `dir`, with
/// an error from each of the calls that `fails` lists. Returns whether it
/// passed, and its calls that sync something, each with the path it syncs.
fn traced(name: &str, dir: &Path, fails: &str) -> (bool, String) {
    let trace = dir.join("trace");
    let mut strace = Command::new("strace");
    strace.args(["-f", "-qq", "-y", "-e", "trace=syncfs,fsync,fdatasync"]);
    if !fails.is_empty() {
        strace.args(["-e", &format!("inject={fails}:error=EIO")]);
    }
    let output = (strace.arg("-o").arg(&trace))
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "--ignored", name])
        .env(CHANGED, dir)
        .output()
        .expect("this test runs itself under strace, which must be on PATH");
    (output.status.success(), fs::read_to_string(trace).unwrap())
}

/// Not a check of its own: the next test runs it, under `strace`.
#[test]
#[ignore = "another test runs this one"]
fn add_records_to_a_state() {
    let dir = std::env::var_os(CHANGED).expect(CHANGED);
    let lines = [
        &b"DIR \"repo/new\" 755\n"[..],
        b"FILE \"repo/new/c\" 644\n",
        b"FILE \"repo/src/d\" 644\n",
        b"DELETE \"repo/gone/e\"\n",
    ];
    share::records::add(Path::new(&dir), b"repo", &lines.map(<[u8]>::to_vec)).unwrap();
}

// `syncfs` also fails for what the disk lost of another program's writes to
// the same file system. The sync of each copy, and of the directory that
// names it, then says whether the records may count.
#[test]
fn records_are_added_only_once_the_disk_has_their_copies() {
    let state = state("synced-copies");
    let dir = fs::canonicalize(&*state).unwrap();
    let repo = dir.join("tree/repo");
    fs::create_dir_all(repo.join("new")).unwrap();
    fs::create_dir(repo.join("src")).unwrap();
    fs::write(repo.join("new/c"), "C").unwrap();
    fs::write(repo.join("src/d"), "D").unwrap();
    let before = "DIR \"repo\" 755\nDIR \"repo/src\" 755\n";
    for (fails, added) in [("syncfs,fsync", false), ("syncfs", true)] {
        fs::write(dir.join("records"), before).unwrap();
        let (passed, trace) = traced("add_records_to_a_state", &dir, fails);
        assert_eq!(passed, added, "{fails}: {trace}");
        let records = fs::read_to_string(dir.join("records")).unwrap();
        assert_eq!(records != before, added, "{fails}: {records}");
        for copy in ["", "/new", "/new/c", "/src", "/src/d"] {
            let copy = format!("<{}{copy}>)", repo.display());
            let synced = (trace.lines()).any(|line| {
                line.contains("fsync(") && line.contains(&copy) && line.ends_with("= 0")
            });
            assert_eq!(synced, added, "{fails} {copy}: {trace}");
        }
    }
}

// The next server prunes a copy that no record names, so an fsync syncs the
// records that name what it syncs. In a share that keeps only the names it
// lists, the run's own records go when the run ends, so only the records
// of what it keeps are synced.
#[test]
fn an_fsync_syncs_the_records_that_keep_what_it_syncs() {
    let kept = state("fsync");
    let root = Root::new(OwnedFd::from(File::open(&*kept).unwrap()), Mode::State);
    let (mut guest, synced) = Guest::syncing(root);
    guest.mkdir(1, b"made").unwrap();
    check_syncs(&mut guest, &synced, "made", &kept, &[]);
    drop(guest);

    let (kept, run) = (state("fsync-names"), state("fsync-names-run"));
    let (mut guest, synced) = Guest::syncing(names_root(&kept, &run, &["x", "y"]));
    check_syncs(&mut guest, &synced, "", &kept, &[]);
}

// Linux answers an fsync of a directory that is gone, so a directory that
// another run replaced with a file answers too.
#[test]
fn an_fsync_of_a_directory_the_other_server_replaced_answers() {
    let dir = state("fsync-replaced");
    let (mut one, mut two) = (serve(&dir), serve(&dir));
    let made = one.mkdir(1, b"made").unwrap();
    let listing = one.opendir(made).unwrap();
    assert_eq!(two.remove(RMDIR, 1, b"made"), 0);
    two.create(1, b"made", 0).unwrap();
    assert_eq!(one.fsync(FSYNCDIR, made, listing), 0);
}

/// What [`shown`] gives for a whiteout, which no file here holds.
const A_WHITEOUT: Option<&str> = Some("a whiteout");

/// What a share shows: each directory, as `None`, each regular file, with
/// what it holds, and each whiteout, as [`A_WHITEOUT`], by path. Another
/// special file shows its mode, and a name that can't be looked up or read
/// shows its error.
fn shown(guest: &mut Guest) -> BTreeMap<String, Option<String>> {
    let mut shown = BTreeMap::new();
    let mut dirs = vec![(1, String::new())];
    while let Some((node, dir)) = dirs.pop() {
        for name in guest.list(node) {
            if name == "." || name == ".." {
                continue;
            }
            let path = match dir.is_empty() {
                true => name.clone(),
                false => format!("{dir}/{name}"),
            };
            let seen = match guest.lookup(node, name.as_bytes()) {
                Err(error) => Some(format!("error {error}")),
                Ok((child, mode)) if kind(mode) == S_IFDIR => {
                    dirs.push((child, path.clone()));
                    None
                }
                Ok((_, mode)) if kind(mode) == S_IFREG => Some(match guest.read_file(&path) {
                    Ok(data) => String::from_utf8(data).unwrap(),
                    Err(error) => format!("error {error}"),
                }),
                Ok((_, S_IFCHR)) => A_WHITEOUT.map(String::from),
                Ok((_, mode)) => Some(format!("mode {mode:o}")),
            };
            shown.insert(path, seen);
        }
    }
    shown
}

/// A share's contents, as [`shown`] gives them, from a list of paths, each
/// with what it holds, or `None` for a directory.
fn contents(paths: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
    (paths.iter())
        .map(|(path, data)| (path.to_string(), data.map(String::from)))
        .collect()
}

/// Makes each of `paths` in the share, in order, as [`contents`] lists
/// them.
fn make(guest: &mut Guest, paths: &[(&str, Option<&str>)]) {
    for (path, data) in paths {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let parent = guest.walk(parent).unwrap();
        match data {
            None => drop(guest.mkdir(parent, name.as_bytes()).unwrap()),
            Some(data) => write_new(guest, parent, name.as_bytes(), data.as_bytes()),
        }
    }
}

/// A move, from the paths the share holds before it, to the paths it holds
/// after: the old name and the new one, at the root, and the flags.
struct Move<'a> {
    label: &'a str,
    before: &'a [(&'a str, Option<&'a str>)],
    rename: (&'a str, &'a str, u32),
    after: &'a [(&'a str, Option<&'a str>)],
}

// A sync of anything can put a removal on disk, where the records may still
// name the copy that went. So the removal's record is synced first,
// whichever server syncs: the one that removed the file, another run's, or
// the next. Those two also remove a copy that a server left when it stopped
// inside the removal.
#[test]
fn a_removal_is_in_the_records_on_disk_before_any_server_syncs_anything_else() {
    let records_first = ["sync records", "sync ", "sync tree"];

    let dir = state("remove-syncs");
    let (mut guest, log) = serve_logging(&dir);
    make(&mut guest, &[("x", Some("X"))]);
    sync_root(&mut guest);
    log.take();
    assert_eq!(guest.remove(UNLINK, 1, b"x"), 0);
    sync_root(&mut guest);
    assert_eq!(log.take(), ["step", "step", "sync records", "sync tree"]);

    for next in [false, true] {
        let dir = state(&format!("remove-syncs-stopped-{next}"));
        let stop = Stop::default();
        let mut one = serve_stopping(&dir, stop.clone());
        let other = (!next).then(|| serve_logging(&dir));
        make(&mut one, &[("x", Some("X"))]);
        sync_root(&mut one);
        stop.at(1);
        assert_eq!(one.remove_or_stop(UNLINK, 1, b"x"), None);
        assert!(dir.join("tree/x").exists());
        let (mut two, log) = other.unwrap_or_else(|| serve_logging(&dir));
        assert_eq!(two.walk("x"), Err(ENOENT));
        assert!(!dir.join("tree/x").exists());
        sync_root(&mut two);
        assert_eq!(log.take(), records_first, "next: {next}");
    }

    // What takes the place of a removed file or directory doesn't hide the
    // removal, from this server or the next.
    let dir = state("remove-syncs-remade");
    let (mut guest, log) = serve_logging(&dir);
    make(
        &mut guest,
        &[("x", Some("X")), ("d", None), ("d/y", Some("Y"))],
    );
    sync_root(&mut guest);
    assert_eq!(guest.remove(UNLINK, 1, b"x"), 0);
    guest.mkdir(1, b"x").unwrap();
    log.take();
    sync_root(&mut guest);
    assert_eq!(log.take(), ["sync records", "sync tree"]);
    let d = guest.walk("d").unwrap();
    assert_eq!(guest.remove(UNLINK, d, b"y"), 0);
    assert_eq!(guest.remove(RMDIR, 1, b"d"), 0);
    guest.mkdir(1, b"d").unwrap();
    drop(guest);
    let (mut guest, log) = serve_logging(&dir);
    sync_root(&mut guest);
    assert_eq!(log.take(), records_first);

    // The guest syncs a file it already has open, so no request names a path
    // after the other server removes one. Either server can have synced the
    // record of the other's file.
    let dir = state("remove-syncs-open");
    let ((mut one, first), (mut two, second)) = (serve_logging(&dir), serve_logging(&dir));
    let (z, handle) = two.create(1, b"z", 0).unwrap();
    make(&mut one, &[("x", Some("X")), ("y", Some("Y"))]);
    let listing = one.opendir(1).unwrap();
    assert_eq!(two.fsync(FSYNC, z, handle), 0);
    second.take();
    first.take();
    assert_eq!(one.remove(UNLINK, 1, b"x"), 0);
    assert_eq!(two.fsync(FSYNC, z, handle), 0);
    assert_eq!(second.take(), ["sync records", "sync tree/z"]);
    assert_eq!(one.remove(UNLINK, 1, b"y"), 0);
    assert_eq!(one.fsync(FSYNCDIR, 1, listing), 0);
    let expected = ["step", "step", "step", "step"].into_iter();
    let expected: Vec<_> = expected.chain(records_first).collect();
    assert_eq!(first.take(), expected);

    // A rename to what the run alone keeps takes the file from the share.
    let dir = state("remove-syncs-names");
    let (kept, run) = (dir.join("kept"), dir.join("run"));
    for made in [&kept, &run] {
        fs::create_dir(made).unwrap();
    }
    let (mut guest, log) = Guest::logging(names_root(&kept, &run, &["x"]), &kept);
    make(&mut guest, &[("x", Some("X"))]);
    assert_eq!(guest.rename(1, b"x", 1, b"y", 0), 0);
    log.take();
    sync_root(&mut guest);
    assert_eq!(log.take(), records_first);
}

/// Stops a server of a share of kept state at each step of `moving` in
/// turn, from the first, and checks that the next server shows what the
/// share keeps of it, which `keeps` says, as it was before the move, or as
/// it is after it. The last time, the move ends. `serve` gives a server of
/// the share in its first directory, with the second as the run's own, a
/// new directory for each server.
fn stop_at_each_step(
    moving: &Move,
    keeps: impl Fn(&str) -> bool,
    serve: impl Fn(&Path, &Path, Stop) -> Guest,
) {
    let (old, new, flags) = moving.rename;
    let [before, after] = [moving.before, moving.after].map(|paths| {
        let mut kept = contents(paths);
        kept.retain(|path, _| keeps(path));
        kept
    });
    for step in 1..=64 {
        let label = format!("stop-{}-{step}", moving.label);
        let (dir, runs) = (state(&label), state(&format!("{label}-runs")));
        let (first, next) = (runs.join("first"), runs.join("next"));
        fs::create_dir(&first).unwrap();
        fs::create_dir(&next).unwrap();
        let stop = Stop::default();
        let mut guest = serve(&dir, &first, stop.clone());
        make(&mut guest, moving.before);
        stop.at(step);
        let answer = guest.rename_or_stop(1, old.as_bytes(), 1, new.as_bytes(), flags);
        drop(guest);

        let shows = shown(&mut serve(&dir, &next, Stop::default()));
        assert!(
            shows == before || shows == after,
            "{} stopped at step {step}: {shows:?}",
            moving.label
        );
        if let Some(error) = answer {
            assert_eq!(error, 0, "{}", moving.label);
            assert_eq!(shows, after, "{}", moving.label);
            return;
        }
    }
    panic!("{} never ended", moving.label);
}

// A server that stops part way through a rename or an exchange, as a kill
// stops `ap run`'s, leaves each file at its old name or its new one, for the
// next server.
// spec(PERSIST): If a run is killed while the agent renames a file or directory, the next run finds the rename either made or not made.
#[test]
fn a_server_stopped_inside_a_move_leaves_each_file_at_one_of_its_names() {
    let a = &[("a", Some("A"))][..];
    let both = &[("a", Some("A")), ("b", Some("B"))][..];
    let tree = &[
        ("d", None),
        ("d/one", Some("1")),
        ("d/sub", None),
        ("d/sub/two", Some("2")),
    ][..];
    let tree_and_empty = &[("d", None), ("d/one", Some("1")), ("e", None)][..];
    let sides = &[
        ("a", None),
        ("a/one", Some("1")),
        ("b", None),
        ("b/two", Some("2")),
    ][..];
    let moves = [
        Move {
            label: "file",
            before: a,
            rename: ("a", "b", 0),
            after: &[("b", Some("A"))],
        },
        Move {
            label: "replacing",
            before: both,
            rename: ("a", "b", 0),
            after: &[("b", Some("A"))],
        },
        Move {
            label: "directory",
            before: tree,
            rename: ("d", "e", 0),
            after: &[
                ("e", None),
                ("e/one", Some("1")),
                ("e/sub", None),
                ("e/sub/two", Some("2")),
            ],
        },
        Move {
            label: "replacing-directory",
            before: tree_and_empty,
            rename: ("d", "e", 0),
            after: &[("e", None), ("e/one", Some("1"))],
        },
        // Without the whiteout, the image's file would show at `a` again.
        Move {
            label: "whiteout",
            before: a,
            rename: ("a", "b", RENAME_WHITEOUT),
            after: &[("a", A_WHITEOUT), ("b", Some("A"))],
        },
        Move {
            label: "whiteout-replacing",
            before: both,
            rename: ("a", "b", RENAME_WHITEOUT),
            after: &[("a", A_WHITEOUT), ("b", Some("A"))],
        },
        Move {
            label: "whiteout-directory",
            before: tree_and_empty,
            rename: ("d", "e", RENAME_WHITEOUT),
            after: &[("d", A_WHITEOUT), ("e", None), ("e/one", Some("1"))],
        },
        Move {
            label: "exchange",
            before: sides,
            rename: ("a", "b", RENAME_EXCHANGE),
            after: &[
                ("a", None),
                ("a/two", Some("2")),
                ("b", None),
                ("b/one", Some("1")),
            ],
        },
        Move {
            label: "exchange-files",
            before: both,
            rename: ("a", "b", RENAME_EXCHANGE),
            after: &[("a", Some("B")), ("b", Some("A"))],
        },
    ];
    for moving in &moves {
        stop_at_each_step(moving, |_| true, |dir, _, stop| serve_stopping(dir, stop));
    }
}

// A run can be killed while it removes a file that another run of the agent
// shares. The other run then sees the file or finds it gone, and can make
// another in its place, or remove the directory it was in.
// spec(PERSIST): If a run is killed while the agent deletes a file or an empty directory, another run finds the deletion either made or not made.
#[test]
fn a_removal_one_server_stopped_inside_leaves_its_name_free_for_the_other() {
    let ended = (1..=64).any(|step| {
        let dir = state(&format!("stop-removal-{step}"));
        let stop = Stop::default();
        let mut one = serve_stopping(&dir, stop.clone());
        make(
            &mut one,
            &[("d", None), ("d/a", Some("A")), ("d/sub", None)],
        );
        let mut two = serve(&dir);
        let held = one.walk("d").unwrap();
        stop.at(step);
        let file = one.remove_or_stop(UNLINK, held, b"a");
        if let Some(error) = file {
            assert_eq!(error, 0, "step {step}");
        }
        let removed = file.and_then(|_| one.remove_or_stop(RMDIR, held, b"sub"));
        if let Some(error) = removed {
            assert_eq!(error, 0, "step {step}");
        }
        drop(one);

        let held = two.walk("d").unwrap();
        for (opcode, name) in [(UNLINK, &b"a"[..]), (RMDIR, b"sub")] {
            let error = two.remove(opcode, held, name);
            assert!([0, ENOENT].contains(&error), "step {step}: {error}");
        }
        write_new(&mut two, held, b"a", b"again");
        write_new(&mut two, held, b"sub", b"a file now");
        for name in [&b"a"[..], b"sub"] {
            assert_eq!(two.remove(UNLINK, held, name), 0, "step {step}");
        }
        assert_eq!(two.remove(RMDIR, 1, b"d"), 0, "step {step}");
        removed.is_some()
    });
    assert!(ended, "the removals never ended");
}

// A rename the server finished counts for every server after it, though
// the copy it moved is replaced on your host, as a restore from a backup
// replaces it.
#[test]
fn a_finished_rename_stays_when_its_copy_is_replaced() {
    let dir = state("renamed-then-replaced");
    let mut guest = serve(&dir);
    make(&mut guest, &[("a", Some("A"))]);
    assert_eq!(guest.rename(1, b"a", 1, b"b", 0), 0);
    drop(guest);
    let tree = dir.join("tree");
    fs::copy(tree.join("b"), tree.join("b.new")).unwrap();
    fs::rename(tree.join("b.new"), tree.join("b")).unwrap();
    for _ in 0..2 {
        assert_eq!(shown(&mut serve(&dir)), contents(&[("b", Some("A"))]));
    }
}

// A harness replaces its sign-in by rename, from a name the share doesn't
// keep to one it keeps, so the run's own directory holds the new copy until
// the rename moves it. A move the other way, or an exchange, crosses the
// same two directories.
// spec(PERSIST): If a run is killed while the agent renames a file or directory, the next run finds the rename either made or not made.
#[test]
fn a_server_stopped_inside_a_rename_to_a_kept_name_keeps_the_old_file_or_the_new() {
    let names = [".credentials.json"];
    let both = &[(".credentials.json", Some("old")), ("new", Some("new"))][..];
    let moves = [
        Move {
            label: "names",
            before: both,
            rename: ("new", ".credentials.json", 0),
            after: &[(".credentials.json", Some("new"))],
        },
        Move {
            label: "names-out",
            before: &[(".credentials.json", Some("old"))],
            rename: (".credentials.json", "old", 0),
            after: &[("old", Some("old"))],
        },
        Move {
            label: "names-exchange",
            before: both,
            rename: ("new", ".credentials.json", RENAME_EXCHANGE),
            after: &[(".credentials.json", Some("new")), ("new", Some("old"))],
        },
    ];
    for moving in &moves {
        stop_at_each_step(
            moving,
            |path| names.contains(&path),
            |kept, run, stop| Guest::stopping(names_root(kept, run, &names), stop),
        );
    }
}

/// Files in two directories, for a move from one to the other.
const APART: &[(&str, Option<&str>)] = &[
    ("d", None),
    ("d/a", Some("A")),
    ("e", None),
    ("e/b", Some("B")),
];

/// Makes `before` in a share of `root`, whose directory is `dir`, and
/// renames there as `rename` says. Returns what the server did for it, as
/// [`Guest::logging`] gives it.
fn log_of(
    root: Root,
    dir: &Path,
    before: &[(&str, Option<&str>)],
    rename: (&str, &str, u32),
) -> Vec<String> {
    let (mut guest, log) = Guest::logging(root, dir);
    make(&mut guest, before);
    log.take();
    let (old, new, flags) = rename;
    let [(from, old), (to, new)] = [old, new].map(|path| {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        (guest.walk(parent).unwrap(), name.as_bytes())
    });
    assert_eq!(guest.rename(from, old, to, new, flags), 0);
    log.take()
}

// After a power loss, the disk can hold a later change and not an earlier
// one, unless the earlier one was synced, and the next server goes by the
// records. So the records and what the copy holds are synced before the
// move. The copy's new name is synced before `MOVED`, because a later sync
// of the records makes that last too. The first step is the group of
// records, the second is the move, and the third is `MOVED`.
#[test]
fn a_rename_is_on_disk_before_the_records_say_it_was_made() {
    let both = &[("a", Some("A")), ("b", Some("B"))][..];
    let file = &[
        "step",
        "sync tree/a",
        "sync records",
        "sync ",
        "step",
        "sync tree",
        "step",
    ][..];
    let cases = [
        ("file", &both[..1], ("a", "b", 0), file),
        ("replacing", both, ("a", "b", 0), file),
        (
            "directories",
            APART,
            ("d/a", "e/b", 0),
            &[
                "step",
                "sync tree/d/a",
                "sync records",
                "sync ",
                "step",
                "sync tree/e",
                "step",
            ][..],
        ),
        // A directory's own file holds nothing the agent wrote.
        (
            "directory",
            &[("d", None), ("d/one", Some("1"))][..],
            ("d", "e", 0),
            &["step", "sync records", "sync ", "step", "sync tree", "step"][..],
        ),
        (
            "exchange",
            APART,
            ("d/a", "e/b", RENAME_EXCHANGE),
            &[
                "step",
                "sync tree/d/a",
                "sync records",
                "sync ",
                "sync tree/e/b",
                "step",
                "sync tree/e",
                "sync tree/d",
                "step",
            ][..],
        ),
    ];
    for (label, before, rename, expected) in cases {
        let dir = state(&format!("rename-syncs-{label}"));
        let root = Root::new(OwnedFd::from(File::open(&*dir).unwrap()), Mode::State);
        assert_eq!(log_of(root, &dir, before, rename), expected, "{label}");
    }
}

// Nothing syncs what a share of kept state holds when the run ends, so its
// records don't say on disk that it is there.
#[test]
fn a_share_of_kept_state_syncs_nothing_when_the_vmm_hangs_up() {
    let dir = state("hang-up");
    let root = Root::new(OwnedFd::from(File::open(&*dir).unwrap()), Mode::State);
    let (mut guest, log) = Guest::logging(root, &dir);
    guest.create(1, b"new", 0).unwrap();
    drop(guest);
    assert_eq!(log.take(), [""; 0]);
}

// The run's own directory goes when the run ends, so a rename syncs only
// what the share keeps.
#[test]
fn a_rename_syncs_only_what_the_share_keeps() {
    let both = &[("kept", Some("old")), ("new", Some("new"))][..];
    let cases = [
        (
            "in",
            ("new", "kept", 0),
            &[
                "step",
                "sync run/tree/new",
                "sync kept/records",
                "sync kept",
                "step",
                "sync kept/tree",
                "step",
                "step",
            ][..],
        ),
        ("out", ("kept", "new", 0), &["step"; 4][..]),
        ("beside", ("new", "other", 0), &["step"; 3][..]),
    ];
    for (label, rename, expected) in cases {
        let dir = state(&format!("rename-syncs-names-{label}"));
        let (kept, run) = (dir.join("kept"), dir.join("run"));
        for made in [&kept, &run] {
            fs::create_dir(made).unwrap();
        }
        let root = names_root(&kept, &run, &["kept"]);
        assert_eq!(log_of(root, &dir, both, rename), expected, "{label}");
    }
}

// The server takes the records of a rename that failed back, after it
// synced them. What it records next is synced, though it makes the records
// just as long again.
#[test]
fn an_fsync_after_a_rename_that_failed_syncs_the_records() {
    let dir = state("failed-then-fsync");
    let (mut guest, log) = serve_logging(&dir);
    make(&mut guest, &[("a", Some("A")), ("b", Some("B"))]);
    let records = || fs::read_to_string(dir.join("records")).unwrap();
    let before = records();
    // The guest sees a file at `b`, and the move finds a directory there.
    let copy = dir.join("tree/b");
    fs::remove_file(&copy).unwrap();
    fs::create_dir(&copy).unwrap();
    log.take();
    assert_eq!(guest.rename(1, b"a", 1, b"b", 0), EISDIR);
    assert!(
        log.take()
            .ends_with(&["sync records", "sync "].map(String::from))
    );
    assert_eq!(records(), before);

    let ino = fs::metadata(dir.join("tree/a")).unwrap().ino();
    let group = format!("MOVE \"b\" {ino} 3\nDELETE \"b\"\nFILE \"b\" 644\nDELETE \"a\"\n");
    let name = "x".repeat(group.len() - "FILE \"\" 644\n".len());
    let (file, handle) = guest.create(1, name.as_bytes(), 0).unwrap();
    assert_eq!(records().len(), before.len() + group.len());
    log.take();
    assert_eq!(guest.fsync(FSYNC, file, handle), 0);
    assert_eq!(
        log.take(),
        [format!("sync tree/{name}"), "sync records".to_owned()]
    );
}

// The records of a rename are on disk before the copy moves. If the sync of
// a directory that names the copy then fails, a later record makes them
// count, so the next fsync syncs that directory too. Otherwise a power loss
// can leave the copy at its old name alone, where no record names it.
#[test]
fn an_fsync_syncs_the_directories_of_a_rename_that_failed_to() {
    let cases = [
        (
            "rename",
            0,
            &["e"][..],
            &[("d", None), ("e", None), ("e/b", Some("A"))][..],
        ),
        (
            "exchange",
            RENAME_EXCHANGE,
            &["d", "e"],
            &[
                ("d", None),
                ("d/a", Some("B")),
                ("e", None),
                ("e/b", Some("A")),
            ],
        ),
    ];
    for (label, flags, named, after) in cases {
        let dir = state(&format!("unsynced-{label}"));
        let (mut guest, log) = serve_logging(&dir);
        make(&mut guest, APART);
        let (d, e) = (guest.walk("d").unwrap(), guest.walk("e").unwrap());
        // The server can move a file into a directory that it can't read,
        // and can't open the directory to sync it.
        let tree = dir.join("tree");
        let mode = |mode| fs::set_permissions(tree.join("e"), PermissionsExt::from_mode(mode));
        mode(0o300).unwrap();
        assert_eq!(guest.rename(d, b"a", e, b"b", flags), EACCES, "{label}");
        mode(0o700).unwrap();
        make(&mut guest, &[("later", Some("L"))]);
        log.take();
        sync_root(&mut guest);
        let log = log.take();
        let at = |line: &str| log.iter().position(|done| done == line);
        for name in named {
            let synced = at(&format!("sync tree/{name}"));
            assert!(synced.is_some(), "{label}: {name} isn't in {log:?}");
            assert!(synced < at("sync records"), "{label}: {log:?}");
        }
        drop(guest);

        let mut after = contents(after);
        after.insert("later".to_owned(), Some("L".to_owned()));
        assert_eq!(shown(&mut serve(&dir)), after, "{label}");
    }
}

/// Moves `d/a` to `e/b` with `flags`, in a share in `dir` that holds
/// [`APART`], through a server that stops at the `step`th step.
fn stop_between_directories(dir: &Path, flags: u32, step: usize) {
    let stop = Stop::default();
    let mut guest = serve_stopping(dir, stop.clone());
    make(&mut guest, APART);
    let (d, e) = (guest.walk("d").unwrap(), guest.walk("e").unwrap());
    stop.at(step);
    assert_eq!(guest.rename_or_stop(d, b"a", e, b"b", flags), None);
}

// A server that stopped after it moved a copy, and before `MOVED`, may not
// have synced the directory that names it. Its records count for the next
// server, and for another run's that was there all along. So their next
// fsync syncs that directory, and before the records, which a later record
// makes count whatever the tree holds. The old name's directory can wait: a
// disk that has the removal alone has the copy at no name.
#[test]
fn an_fsync_syncs_the_directories_of_a_rename_that_another_server_left() {
    let cases = [
        ("rename", 0, 2, &["sync tree/e"][..]),
        ("whiteout", RENAME_WHITEOUT, 2, &["sync tree/e"]),
        (
            "exchange",
            RENAME_EXCHANGE,
            2,
            &["sync tree/d", "sync tree/e"],
        ),
        // The third step is `MOVED`, which follows the sync.
        ("moved", 0, 3, &[]),
        ("exchanged", RENAME_EXCHANGE, 3, &[]),
    ];
    for (label, flags, step, named) in cases {
        for there in [false, true] {
            let label = format!("left-{label}-{there}");
            let dir = state(&label);
            let other = there.then(|| serve_logging(&dir));
            stop_between_directories(&dir, flags, step);
            let (mut guest, log) = other.unwrap_or_else(|| serve_logging(&dir));
            log.take();
            sync_root(&mut guest);
            let expected = [named, &["sync records", "sync ", "sync tree"]].concat();
            assert_eq!(log.take(), expected, "{label}");
            // They are synced once.
            sync_root(&mut guest);
            assert_eq!(log.take(), ["sync tree"], "{label}");
        }
    }
}

// An fsync syncs all the records of a share, those of names that another
// run keeps and this one doesn't included, so it syncs what they rely on.
#[test]
fn an_fsync_syncs_the_directories_of_a_rename_of_names_it_does_not_keep() {
    let dir = state("left-names");
    let (kept, run) = (dir.join("kept"), dir.join("run"));
    for made in [&kept, &run] {
        fs::create_dir(made).unwrap();
    }
    stop_between_directories(&kept, RENAME_EXCHANGE, 2);
    let (mut guest, log) = Guest::logging(names_root(&kept, &run, &["x"]), &kept);
    sync_root(&mut guest);
    let expected = [
        "sync tree",
        "sync tree/d",
        "sync tree/e",
        "sync records",
        "sync ",
    ];
    assert_eq!(log.take(), expected);
}

// `ap` can add records for the path that a server left a rename to. Their
// `MOVED` says nothing of the other directory of that rename.
#[test]
fn a_later_move_to_the_same_path_leaves_the_earlier_one_to_sync() {
    let dir = state("left-then-added");
    stop_between_directories(&dir, RENAME_EXCHANGE, 2);
    let line = b"FILE \"e/b\" 600\n".to_vec();
    share::records::add(&dir, b"e/b", &[line]).unwrap();
    let (mut guest, log) = serve_logging(&dir);
    sync_root(&mut guest);
    let log = log.take();
    assert!(log.starts_with(&["sync tree/d".to_owned()]), "{log:?}");
}

/// Not checks of their own: the next test runs them, under `strace`.
#[test]
#[ignore = "another test runs this one"]
fn forget_other() {
    let dir = std::env::var_os(CHANGED).expect(CHANGED);
    share::records::forget(Path::new(&dir), &[b"other"]).unwrap();
}

#[test]
#[ignore = "another test runs this one"]
fn add_other() {
    let dir = std::env::var_os(CHANGED).expect(CHANGED);
    let line = b"FILE \"other\" 644\n".to_vec();
    share::records::add(Path::new(&dir), b"other", &[line]).unwrap();
}

// The records that `ap` adds make a rename before them count, whatever the
// tree holds. So `ap` first syncs each directory that a server which stopped
// before `MOVED` may not have synced, as the next server would. Otherwise a
// power loss can leave the copy at its old name alone, where no record names
// it.
#[test]
fn records_are_added_only_once_the_disk_has_a_rename_a_server_left() {
    let cases = [
        ("rename", 0, 2, &["tree/e"][..]),
        ("whiteout", RENAME_WHITEOUT, 2, &["tree/e"]),
        ("exchange", RENAME_EXCHANGE, 2, &["tree/d", "tree/e"]),
        // The third step is `MOVED`, which follows the sync.
        ("moved", 0, 3, &[]),
    ];
    let changes = [
        ("forget_other", "", &[][..]),
        ("add_other", "syncfs", &["tree", "tree/other"]),
    ];
    for (label, flags, step, named) in cases {
        for (change, fails, copies) in changes {
            let label = format!("{change}-{label}");
            let state = state(&label);
            let dir = fs::canonicalize(&*state).unwrap();
            stop_between_directories(&dir, flags, step);
            let synced = || {
                fs::write(dir.join("tree/other"), "O").unwrap();
                let (passed, trace) = traced(change, &dir, fails);
                assert!(passed, "{label}: {trace}");
                let within = format!("<{}/", dir.display());
                (trace.lines().filter(|line| line.ends_with("= 0")))
                    .filter_map(|line| Some(line.split_once(&within)?.1.split_once('>')?.0.into()))
                    .collect::<Vec<String>>()
            };
            assert_eq!(synced(), [copies, named, &["records"]].concat(), "{label}");
            // Something on the host can put a symlink where the directory was.
            // It leads to a directory that isn't the share's to sync.
            fs::remove_dir_all(dir.join("tree/e")).unwrap();
            fs::create_dir(dir.join("outside")).unwrap();
            std::os::unix::fs::symlink("../outside", dir.join("tree/e")).unwrap();
            let left: Vec<_> = (named.iter().copied())
                .filter(|&name| name != "tree/e")
                .collect();
            assert_eq!(synced(), [copies, &left, &["records"]].concat(), "{label}");
        }
    }
}

// If the disk can't take the name that a rename gave a copy, `forget` fails,
// and adds no record that makes the rename count.
#[test]
fn nothing_is_forgotten_while_the_disk_lacks_a_rename_a_server_left() {
    let dir = state("forget-unsynced");
    stop_between_directories(&dir, 0, 2);
    fs::write(dir.join("tree/other"), "O").unwrap();
    let before = fs::read(dir.join("records")).unwrap();
    let (passed, trace) = traced("forget_other", &dir, "fsync");
    assert!(!passed, "{trace}");
    assert_eq!(fs::read(dir.join("records")).unwrap(), before);
    assert!(dir.join("tree/other").exists());
}
