//! The share server's rules, against the device's own relay in this
//! process: each request is a FUSE request as a guest's kernel, or a guest
//! that took its kernel over, would send it.

mod guest;

use guest::*;
use share::{Mode, Root, Server};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

#[test]
fn files_beneath_the_root_read_as_they_are() {
    let tree = Tree::new("read");
    let mut guest = Guest::new(&tree.root);
    assert_eq!(guest.read_file("hello.txt").unwrap(), INSIDE);
    assert_eq!(guest.read_file("dir/nested.txt").unwrap(), b"nested");
    // A change on the host shows at the next read.
    fs::write(tree.root.join("hello.txt"), b"changed").unwrap();
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"changed");
    let (node, mode) = guest.lookup(1, b"dir").unwrap();
    assert_eq!(kind(mode), S_IFDIR);
    let (error, attr) = guest.call(GETATTR, node, &[0; 16]);
    assert_eq!(error, 0);
    assert_eq!(attr.len(), 104);
    let (error, statfs) = guest.call(STATFS, 1, &[]);
    assert_eq!((error, statfs.len()), (0, 80));
}

#[test]
fn a_directory_lists_its_entries_across_requests() {
    let tree = Tree::new("list");
    let mut guest = Guest::new(&tree.root);
    let names = guest.list(1);
    let expected = [
        ".",
        "..",
        "absolute",
        "dir",
        "dirlink",
        "escape",
        "hello.txt",
        "link",
    ];
    assert_eq!(names, expected.into_iter().map(String::from).collect());
}

#[test]
fn a_name_that_isn_t_one_entry_is_refused() {
    let tree = Tree::new("names");
    let mut guest = Guest::new(&tree.root);
    let secret = tree.secret.to_str().unwrap().as_bytes().to_vec();
    for (name, error) in [
        (&b".."[..], ENOENT),
        (b".", ENOENT),
        (b"", EINVAL),
        (b"dir/nested.txt", EINVAL),
        (b"../outside/secret", EINVAL),
        (&secret[..], EINVAL),
        (b"/etc/passwd", EINVAL),
        (&[b'a'; 256], EINVAL),
    ] {
        assert_eq!(guest.lookup(1, name), Err(error), "{name:?}");
    }
    // A name with no end is refused, rather than read past.
    assert_eq!(guest.call(LOOKUP, 1, b"hello.txt").0, EINVAL);
    let (dir, _) = guest.lookup(1, b"dir").unwrap();
    assert_eq!(guest.lookup(dir, b".."), Err(ENOENT));
}

// spec(SHARE): The agent sees only what is under the share's root.
#[test]
fn a_symlink_reaches_the_guest_as_itself_and_leads_nowhere_on_the_host() {
    let tree = Tree::new("symlinks");
    let mut guest = Guest::new(&tree.root);
    let secret = tree.secret.to_str().unwrap().as_bytes().to_vec();
    for (name, target) in [
        (&b"link"[..], &b"hello.txt"[..]),
        (b"escape", b"../outside/secret"),
        (b"absolute", &secret),
        (b"dirlink", b"../outside"),
    ] {
        let (node, mode) = guest.lookup(1, name).unwrap();
        assert_eq!(kind(mode), S_IFLNK, "{name:?}");
        assert_eq!(guest.call(READLINK, node, &[]), (0, target.to_vec()));
        assert_eq!(guest.open(node, 0), Err(EINVAL));
        assert_eq!(guest.call(OPENDIR, node, &[0; 8]).0, ENOTDIR);
        assert_eq!(guest.lookup(node, b"secret"), Err(ENOTDIR));
    }
    let (file, _) = guest.lookup(1, b"hello.txt").unwrap();
    assert_eq!(guest.call(READLINK, file, &[]).0, EINVAL);
    assert_eq!(guest.lookup(file, b"x"), Err(ENOTDIR));
}

#[test]
fn a_symlink_swapped_in_after_a_lookup_is_never_followed() {
    let tree = Tree::new("swap");
    let mut guest = Guest::new(&tree.root);
    let (file, _) = guest.lookup(1, b"hello.txt").unwrap();
    let (dir, _) = guest.lookup(1, b"dir").unwrap();
    let swapped = tree.root.join("swapped");
    symlink(&tree.secret, &swapped).unwrap();
    fs::rename(&swapped, tree.root.join("hello.txt")).unwrap();
    fs::rename(tree.root.join("dir"), tree.root.join("dir-old")).unwrap();
    symlink("../outside", tree.root.join("dir")).unwrap();
    // The file's name is a symlink now, which opening refuses to follow.
    assert_eq!(guest.open(file, 0), Err(ELOOP));
    // The directory is still the one looked up, wherever it moved.
    let (nested, _) = guest.lookup(dir, b"nested.txt").unwrap();
    assert!(guest.open(nested, 0).is_ok());
    assert_eq!(guest.lookup(dir, b"secret"), Err(ENOENT));
    // A file put in the old one's place is a different file.
    fs::remove_file(tree.root.join("hello.txt")).unwrap();
    fs::write(tree.root.join("hello.txt"), b"another").unwrap();
    assert_eq!(guest.open(file, 0), Err(ESTALE));
}

#[test]
fn a_symlink_swapped_in_during_requests_never_reaches_outside() {
    let tree = Tree::new("race");
    let mut guest = Guest::new(&tree.root);
    let stop = Arc::new(AtomicBool::new(false));
    let swapper = {
        let (root, secret, stop) = (tree.root.clone(), tree.secret.clone(), Arc::clone(&stop));
        thread::spawn(move || {
            let (file, link) = (root.join("file.new"), root.join("link.new"));
            let mut swaps = 0;
            while !stop.load(Ordering::Relaxed) {
                fs::write(&file, INSIDE).unwrap();
                fs::rename(&file, root.join("target")).unwrap();
                let _ = fs::remove_file(&link);
                symlink(&secret, &link).unwrap();
                fs::rename(&link, root.join("target")).unwrap();
                swaps += 1;
            }
            swaps
        })
    };
    let mut read = 0;
    for _ in 0..2000 {
        if let Ok(data) = guest.read_file("target") {
            assert_eq!(data, INSIDE);
            read += 1;
        }
    }
    stop.store(true, Ordering::Relaxed);
    let swaps = swapper.join().unwrap();
    println!("{read} reads went through, across {swaps} swaps");
    assert!(swaps > 0);
}

#[test]
fn every_write_to_a_read_only_share_is_refused() {
    let tree = Tree::new("writes");
    let mut guest = Guest::new(&tree.root);
    let (file, mode) = guest.lookup(1, b"hello.txt").unwrap();
    assert_eq!(kind(mode), S_IFREG);
    for opcode in WRITES {
        for node in [1, file] {
            assert_eq!(guest.call(opcode, node, &[0; 64]).0, EROFS, "{opcode}");
        }
    }
    for flags in [O_WRONLY, O_RDWR, O_TRUNC, O_APPEND, O_WRONLY | O_TRUNC] {
        assert_eq!(guest.open(file, flags), Err(EROFS), "{flags:#o}");
    }
    assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), INSIDE);
}

#[test]
fn a_node_or_a_handle_the_server_never_gave_is_refused() {
    let tree = Tree::new("forged");
    let mut guest = Guest::new(&tree.root);
    for node in [0, 2, 1000, u64::MAX] {
        assert_eq!(guest.call(GETATTR, node, &[0; 16]).0, ESTALE, "{node}");
        assert_eq!(guest.lookup(node, b"hello.txt"), Err(ESTALE));
        assert_eq!(guest.open(node, 0), Err(ESTALE));
    }
    for handle in [0, 1, 1000, u64::MAX] {
        assert_eq!(guest.read(READ, handle, 0, 16).0, EBADF);
        assert_eq!(guest.read(READDIR, handle, 0, 16).0, EBADF);
    }
    assert_eq!(guest.call_share(1, GETATTR, 1, &[0; 16]).0, ENODEV);
    assert_eq!(guest.call(9999, 1, &[]).0, ENOSYS);
}

#[test]
fn a_forgotten_node_is_gone() {
    let tree = Tree::new("forget");
    let mut guest = Guest::new(&tree.root);
    let (file, _) = guest.lookup(1, b"hello.txt").unwrap();
    assert_eq!(guest.lookup(1, b"hello.txt").unwrap().0, file);
    // Forgetting gets no answer.
    assert_eq!(
        guest.call(FORGET, file, &1u64.to_le_bytes()),
        (0, Vec::new())
    );
    assert_eq!(guest.call(GETATTR, file, &[0; 16]).0, 0);
    let mut batch = 1u32.to_le_bytes().to_vec();
    batch.extend([0; 4]);
    batch.extend(file.to_le_bytes());
    batch.extend(1u64.to_le_bytes());
    assert_eq!(guest.call(BATCH_FORGET, 0, &batch), (0, Vec::new()));
    assert_eq!(guest.call(GETATTR, file, &[0; 16]).0, ESTALE);
    // The root can't be forgotten.
    guest.call(FORGET, 1, &u64::MAX.to_le_bytes());
    assert_eq!(guest.call(GETATTR, 1, &[0; 16]).0, 0);
}

#[test]
fn a_malformed_request_gets_no_answer() {
    let tree = Tree::new("malformed");
    let mut guest = Guest::new(&tree.root);
    assert!(guest.raw(0, &[]).is_empty());
    assert!(guest.raw(0, &[0; 39]).is_empty());
    // A length past the request's end.
    let mut request = vec![0; 40];
    request[..4].copy_from_slice(&41u32.to_le_bytes());
    assert!(guest.raw(0, &request).is_empty());
    // The server still answers after.
    assert_eq!(guest.read_file("hello.txt").unwrap(), INSIDE);
}

#[test]
fn a_file_share_shows_its_file_and_nothing_beside_it() {
    let tree = Tree::new("file");
    let guests = [
        Guest::file(&tree.root, "hello.txt", Mode::ReadOnly),
        Guest::file(&tree.root, "hello.txt", Mode::ReadWrite),
        // A Mac serves no copy-on-write share yet.
        #[cfg(target_os = "linux")]
        Guest::cow_file(&tree.root, "hello.txt", &tree.base.join("pending")),
    ];
    for mut guest in guests {
        assert_eq!(guest.read_file("hello.txt").unwrap(), INSIDE);
        for name in [
            "dir",
            "link",
            "escape",
            "absolute",
            "dirlink",
            "dir/nested.txt",
        ] {
            assert_eq!(guest.read_file(name), Err(ENOENT), "{name}");
        }
        // The directory that holds the file can't be listed, locked, or
        // changed, whatever the share allows.
        assert_eq!(guest.call(OPENDIR, 1, &[0; 8]).0, EPERM);
        let error = |code: i32| code == EPERM || code == EROFS;
        let file = guest.walk("hello.txt").unwrap();
        assert!(error(guest.create(1, b"new.txt", 0).unwrap_err()));
        assert!(error(guest.mkdir(1, b"made").unwrap_err()));
        assert!(error(guest.symlink(1, b"made", b"hello.txt").unwrap_err()));
        assert!(error(guest.link(file, 1, b"hard").unwrap_err()));
        assert!(error(guest.remove(UNLINK, 1, b"hello.txt")));
        assert!(error(guest.remove(UNLINK, 1, b"dir")));
        assert!(error(guest.rename(1, b"hello.txt", 1, b"moved", 0)));
        assert!(error(guest.setattr(1, FATTR_MODE, 0, 0o777)));
    }
    let names: BTreeSet<_> = fs::read_dir(&tree.root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    let before = ["absolute", "dir", "dirlink", "escape", "hello.txt", "link"];
    assert_eq!(names, before.map(str::to_owned).into());
    assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), INSIDE);
}

#[test]
fn a_read_write_file_share_changes_the_file_alone() {
    let tree = Tree::new("file-rw");
    let mut guest = Guest::file(&tree.root, "hello.txt", Mode::ReadWrite);
    guest.overwrite("hello.txt", b"changed").unwrap();
    assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), b"changed");
    let file = guest.walk("hello.txt").unwrap();
    assert_eq!(guest.setattr(file, FATTR_SIZE, 4, 0), 0);
    assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), b"chan");

    // A shared `Agentfile` stays as SPEC.md's SHARE section says.
    fs::write(tree.root.join("Agentfile"), INSIDE).unwrap();
    let mut guest = Guest::file(&tree.root, "Agentfile", Mode::ReadWrite);
    assert_eq!(guest.overwrite("Agentfile", b"changed"), Err(EPERM));
    assert_eq!(fs::read(tree.root.join("Agentfile")).unwrap(), INSIDE);
}

#[test]
fn a_file_share_shows_the_file_it_started_with() {
    let tree = Tree::new("file-replaced");
    let mut guest = Guest::file(&tree.root, "hello.txt", Mode::ReadOnly);
    fs::write(tree.root.join("hello.txt"), b"changed").unwrap();
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"changed");
    // Replaced on the host, it is another file, which the share never
    // shows.
    fs::write(tree.base.join("new"), b"replaced").unwrap();
    fs::rename(tree.base.join("new"), tree.root.join("hello.txt")).unwrap();
    assert_eq!(guest.read_file("hello.txt"), Err(ESTALE));
}

#[test]
fn a_file_share_must_be_of_a_file() {
    let tree = Tree::new("file-dir");
    let pending = tree.base.join("pending");
    fs::create_dir(&pending).unwrap();
    for name in ["dir", "link", "missing"] {
        let pending = OwnedFd::from(File::open(&pending).unwrap());
        for mode in [Mode::ReadOnly, Mode::CopyOnWrite(pending)] {
            let directory = OwnedFd::from(File::open(&tree.root).unwrap());
            let name = std::ffi::CString::new(name).unwrap();
            let root = Root::file(directory, name, mode);
            assert!(Server::new(vec![root]).is_err());
        }
    }
}

#[test]
fn a_root_must_be_a_directory() {
    let tree = Tree::new("root-file");
    let file = OwnedFd::from(File::open(tree.root.join("hello.txt")).unwrap());
    assert!(Server::new(vec![Root::new(file, Mode::ReadOnly)]).is_err());
}

#[test]
fn writes_in_a_read_write_share_change_the_host_s_files() {
    let tree = Tree::new("rw");
    let root = tree.root.clone();
    let mut guest = Guest::with(&root, Mode::ReadWrite);

    let (file, handle) = guest.create(1, b"new.txt", 0).unwrap();
    assert_eq!(guest.write(handle, 0, b"written by the agent"), Ok(20));
    assert_eq!(
        fs::read(root.join("new.txt")).unwrap(),
        b"written by the agent"
    );
    guest.release(handle);
    assert_eq!(guest.create(1, b"new.txt", O_EXCL), Err(EEXIST));

    guest.overwrite("hello.txt", b"changed").unwrap();
    assert_eq!(fs::read(root.join("hello.txt")).unwrap(), b"changed");
    let hello = guest.walk("hello.txt").unwrap();
    let handle = guest.open(hello, O_WRONLY | O_APPEND).unwrap();
    guest.write(handle, 0, b", appended").unwrap();
    guest.release(handle);
    assert_eq!(
        fs::read(root.join("hello.txt")).unwrap(),
        b"changed, appended"
    );

    assert_eq!(guest.setattr(file, FATTR_SIZE, 7, 0), 0);
    assert_eq!(fs::read(root.join("new.txt")).unwrap(), b"written");
    assert_eq!(guest.setattr(file, FATTR_MODE, 0, 0o600), 0);
    let mode = fs::metadata(root.join("new.txt")).unwrap().permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600
    );
    assert_eq!(guest.setattr(file, FATTR_MTIME, 0, 0), 0);

    let made = guest.mkdir(1, b"made").unwrap();
    assert!(root.join("made").is_dir());
    guest.symlink(made, b"link", b"../new.txt").unwrap();
    assert_eq!(
        fs::read_link(root.join("made/link")).unwrap(),
        Path::new("../new.txt")
    );
    guest.link(file, made, b"hard").unwrap();
    assert_eq!(fs::read(root.join("made/hard")).unwrap(), b"written");

    assert_eq!(guest.rename(1, b"new.txt", made, b"moved.txt", 0), 0);
    assert!(!root.join("new.txt").exists());
    assert_eq!(fs::read(root.join("made/moved.txt")).unwrap(), b"written");
    assert_eq!(
        guest.rename(made, b"moved.txt", made, b"hard", RENAME_NOREPLACE),
        EEXIST
    );
    assert_eq!(
        guest.rename(made, b"moved.txt", 1, b"hello.txt", RENAME_EXCHANGE),
        0
    );
    assert_eq!(
        fs::read(root.join("made/moved.txt")).unwrap(),
        b"changed, appended"
    );

    assert_eq!(guest.remove(UNLINK, made, b"link"), 0);
    assert_eq!(guest.remove(UNLINK, made, b"hard"), 0);
    assert_eq!(guest.remove(UNLINK, made, b"moved.txt"), 0);
    assert_eq!(guest.remove(RMDIR, 1, b"made"), 0);
    assert!(!root.join("made").exists());
    assert_eq!(fs::read(&tree.secret).unwrap(), CANARY);
}

// spec(SHARE): In an `rw` share, the agent can give back a mode it took away from a file or a directory, while the agent's kernel still holds the file in its cache.
#[test]
fn an_rw_share_gives_back_a_mode_it_took_away() {
    let tree = Tree::new("rw-mode-back");
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let mode = |path: &str| fs::metadata(tree.root.join(path)).unwrap().mode() & 0o7777;
    let taken = [
        ("hello.txt", 0, 0o600),
        ("dir", 0, 0o700),
        ("dir", 0o600, 0o700),
        ("dir", 0o300, 0o700),
        ("", 0, 0o755),
    ];
    for (path, taken, back) in taken {
        let node = guest.walk(path).unwrap();
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, taken), 0, "{path}");
        assert_eq!(mode(path), taken, "{path}");
        assert_eq!(guest.setattr(node, FATTR_MTIME, 0, 0), 0, "{path}");
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, back), 0, "{path}");
        assert_eq!(mode(path), back, "{path}");
    }
    // What it can't write, it still can't truncate.
    let hello = guest.walk("hello.txt").unwrap();
    assert_eq!(guest.setattr(hello, FATTR_MODE, 0, 0), 0);
    assert_eq!(guest.setattr(hello, FATTR_SIZE, 0, 0), EACCES);
    // Once given back, a mode the host takes away stays taken, and so does
    // one the agent took from a file its kernel then forgot, for a server
    // outside the user namespace `ap` starts one in.
    assert_eq!(guest.setattr(hello, FATTR_MODE, 0, 0o600), 0);
    assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), INSIDE);
    fs::set_permissions(tree.root.join("hello.txt"), fs::Permissions::from_mode(0o0)).unwrap();
    assert_eq!(guest.setattr(hello, FATTR_MODE, 0, 0o600), EACCES);
    fs::set_permissions(
        tree.root.join("hello.txt"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    assert_eq!(guest.setattr(hello, FATTR_MODE, 0, 0), 0);
    guest.call(FORGET, hello, &u64::MAX.to_le_bytes());
    let hello = guest.walk("hello.txt").unwrap();
    assert_eq!(guest.setattr(hello, FATTR_MODE, 0, 0o600), EACCES);
    fs::set_permissions(
        tree.root.join("hello.txt"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    // A directory with no search permission is changed only at its name
    // beneath the root.
    fs::create_dir_all(tree.root.join("leaving/inner")).unwrap();
    let inner = guest.walk("leaving/inner").unwrap();
    assert_eq!(guest.setattr(inner, FATTR_MODE, 0, 0), 0);
    let gone = tree.base.join("outside/leaving");
    fs::rename(tree.root.join("leaving"), &gone).unwrap();
    assert_eq!(guest.setattr(inner, FATTR_MODE, 0, 0o700), ENOENT);
    assert_eq!(fs::metadata(gone.join("inner")).unwrap().mode() & 0o7777, 0);
    fs::set_permissions(gone.join("inner"), fs::Permissions::from_mode(0o700)).unwrap();
    // The file it gives a mode back to is still the one at its name, beneath
    // the root.
    let file = guest.walk("dir/nested.txt").unwrap();
    assert_eq!(guest.setattr(file, FATTR_MODE, 0, 0), 0);
    let away = tree.base.join("outside/nested.txt");
    fs::rename(tree.root.join("dir/nested.txt"), &away).unwrap();
    assert_eq!(guest.setattr(file, FATTR_MODE, 0, 0o600), ENOENT);
    fs::write(tree.root.join("dir/nested.txt"), b"another").unwrap();
    fs::set_permissions(
        tree.root.join("dir/nested.txt"),
        fs::Permissions::from_mode(0o0),
    )
    .unwrap();
    assert_eq!(guest.setattr(file, FATTR_MODE, 0, 0o600), ESTALE);
    assert_eq!(fs::metadata(&away).unwrap().mode() & 0o7777, 0);
}

#[test]
fn a_write_never_reaches_outside_a_read_write_share() {
    let tree = Tree::new("rw-escape");
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    // Through a symlink, every write lands on the symlink or fails.
    let escape = guest.walk("escape").unwrap();
    assert_eq!(guest.open(escape, O_WRONLY), Err(EINVAL));
    assert_eq!(guest.setattr(escape, FATTR_SIZE, 0, 0), ELOOP);
    let dirlink = guest.walk("dirlink").unwrap();
    assert_eq!(guest.create(dirlink, b"planted", 0), Err(ENOTDIR));
    assert_eq!(guest.mkdir(dirlink, b"planted"), Err(ENOTDIR));
    for name in [&b"../planted"[..], b"/tmp/planted", b"a/b", b"..", b"."] {
        assert!(guest.create(1, name, 0).is_err(), "{name:?}");
        assert!(guest.mkdir(1, name).is_err(), "{name:?}");
        assert_ne!(guest.rename(1, b"hello.txt", 1, name, 0), 0, "{name:?}");
    }
    assert_eq!(guest.remove(UNLINK, 1, b"escape"), 0);
    assert_eq!(fs::read(&tree.secret).unwrap(), CANARY);
    let outside: Vec<_> = fs::read_dir(tree.base.join("outside")).unwrap().collect();
    assert_eq!(outside.len(), 1);
    assert!(!tree.base.join("planted").exists());
}

// spec(SHARE): The agent sees only what is under the share's root.
#[test]
fn a_directory_the_host_moves_outside_the_root_is_no_longer_served() {
    let tree = Tree::new("moved-out");
    fs::create_dir(tree.root.join("dir/deeper")).unwrap();
    fs::write(tree.root.join("dir/deeper/kept.txt"), INSIDE).unwrap();
    let mut guest = Guest::new(&tree.root);
    let dir = guest.walk("dir").unwrap();
    let deeper = guest.walk("dir/deeper").unwrap();
    let nested = guest.walk("dir/nested.txt").unwrap();
    let (error, out) = guest.call(OPENDIR, dir, &[0; 8]);
    assert_eq!(error, 0);
    let listing = u64::from_le_bytes(out[..8].try_into().unwrap());
    let away = tree.base.join("outside/dir");
    fs::rename(tree.root.join("dir"), &away).unwrap();
    fs::write(away.join("new.txt"), CANARY).unwrap();
    fs::write(away.join("deeper/new.txt"), CANARY).unwrap();
    // Neither the directory nor one beneath it is served, wherever the
    // guest starts from.
    for node in [dir, deeper] {
        assert_eq!(guest.lookup(node, b"new.txt"), Err(ENOENT));
        assert_eq!(guest.call(OPENDIR, node, &[0; 8]).0, ENOENT);
    }
    assert_eq!(guest.lookup(deeper, b"kept.txt"), Err(ENOENT));
    assert_eq!(guest.open(nested, 0), Err(ENOENT));
    assert_eq!(guest.read(READDIR, listing, 0, 4096).0, ENOENT);
    // Moved back beneath the root, it is served again.
    fs::rename(&away, tree.root.join("back")).unwrap();
    assert_eq!(guest.read_file("back/deeper/new.txt").unwrap(), CANARY);
    assert!(guest.lookup(deeper, b"kept.txt").is_ok());
    assert!(guest.open(nested, 0).is_ok());
}

// spec(SHARE): The agent sees only what is under the share's root.
#[test]
fn a_known_node_the_host_moves_outside_the_root_shows_no_attributes() {
    let tree = Tree::new("attributes-moved-out");
    fs::create_dir_all(tree.root.join("dir/locked/sub")).unwrap();
    fs::write(tree.root.join("dir/locked/inner.txt"), INSIDE).unwrap();
    let mut guest = Guest::new(&tree.root);
    let dir = guest.walk("dir").unwrap();
    let nested = guest.walk("dir/nested.txt").unwrap();
    let locked = guest.walk("dir/locked").unwrap();
    let inner = guest.walk("dir/locked/inner.txt").unwrap();
    let sub = guest.walk("dir/locked/sub").unwrap();
    let known = [dir, nested, locked, inner, sub];
    // A directory with no search permission still shows where it is, by
    // its name, and so does each node beneath it.
    let path = tree.root.join("dir/locked");
    fs::set_permissions(path, fs::Permissions::from_mode(0o0)).unwrap();
    let getattr = |guest: &mut Guest, node| guest.call(GETATTR, node, &[0; 16]).0;
    for node in [locked, inner, sub] {
        assert_eq!(getattr(&mut guest, node), 0, "{node}");
    }
    let away = tree.base.join("outside/dir");
    fs::rename(tree.root.join("dir"), &away).unwrap();
    fs::create_dir(away.join("new")).unwrap();
    fs::write(away.join("nested.txt"), CANARY).unwrap();
    for node in known {
        assert_eq!(getattr(&mut guest, node), ENOENT, "{node}");
    }
    // Moved back beneath the root, each shows its attributes again.
    fs::rename(&away, tree.root.join("back")).unwrap();
    for node in known {
        assert_eq!(getattr(&mut guest, node), 0, "{node}");
    }
    // Moved out on its own, with another directory at its name, it shows
    // nothing, and nor does a node beneath it.
    let away = tree.base.join("outside/locked");
    let path = tree.root.join("back/locked");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(&path, &away).unwrap();
    fs::set_permissions(&away, fs::Permissions::from_mode(0o0)).unwrap();
    fs::create_dir(&path).unwrap();
    for node in [locked, inner, sub] {
        assert_eq!(getattr(&mut guest, node), ENOENT, "{node}");
    }
    fs::set_permissions(away, fs::Permissions::from_mode(0o755)).unwrap();
}

// spec(SHARE): The agent sees only what is under the share's root.
#[test]
fn a_directory_far_below_the_root_shows_no_attributes_once_moved_outside() {
    let tree = Tree::new("far-below");
    // Deeper than the server's walk up the tree reads at once.
    let path = ["d"; 40].join("/");
    fs::create_dir_all(tree.root.join(&path)).unwrap();
    fs::write(tree.root.join(&path).join("file.txt"), INSIDE).unwrap();
    let mut guest = Guest::new(&tree.root);
    let dir = guest.walk(&path).unwrap();
    let file = guest.walk(&format!("{path}/file.txt")).unwrap();
    let getattr = |guest: &mut Guest, node| guest.call(GETATTR, node, &[0; 16]).0;
    for node in [dir, file] {
        assert_eq!(getattr(&mut guest, node), 0, "{node}");
    }
    let away = tree.base.join("outside/d");
    fs::rename(tree.root.join("d"), &away).unwrap();
    for node in [dir, file] {
        assert_eq!(getattr(&mut guest, node), ENOENT, "{node}");
    }
    fs::rename(&away, tree.root.join("d")).unwrap();
    for node in [dir, file] {
        assert_eq!(getattr(&mut guest, node), 0, "{node}");
    }
}

#[test]
fn a_directory_the_host_moves_up_during_a_walk_is_still_served() {
    let tree = Tree::new("moved-up");
    fs::create_dir_all(tree.root.join("a/b/c/d")).unwrap();
    let moving = Arc::new(AtomicBool::new(false));
    let root = OwnedFd::from(File::open(&tree.root).unwrap());
    let (from, to) = (tree.root.join("a/b/c/d"), tree.root.join("d"));
    let armed = Arc::clone(&moving);
    let mut guest = Guest::made(move || {
        // The host moves `d` up to the root once a walk from it has read
        // the directory above it, so a path that goes up further from `d`
        // leads past the root.
        share::when_a_walk_goes_up(Some(Box::new(move || {
            if armed.swap(false, Ordering::Relaxed) {
                fs::rename(&from, &to).unwrap();
            }
        })));
        Server::new(vec![Root::new(root, Mode::ReadOnly)]).unwrap()
    });
    let d = guest.walk("a/b/c/d").unwrap();
    moving.store(true, Ordering::Relaxed);
    assert_eq!(guest.call(GETATTR, d, &[0; 16]).0, 0);
    assert!(!moving.load(Ordering::Relaxed));
    assert!(tree.root.join("d").is_dir());
}

/// The file size that `GETATTR` on `node` answers with, or its error.
fn size_of(guest: &mut Guest, node: u64) -> Result<u64, i32> {
    match guest.call(GETATTR, node, &[0; 16]) {
        (0, out) => Ok(u64::from_le_bytes(out[24..32].try_into().unwrap())),
        (error, _) => Err(error),
    }
}

// spec(SHARE): The agent sees only what is under the share's root.
#[test]
fn a_known_file_the_host_moves_alone_outside_the_root_shows_no_attributes() {
    let tree = Tree::new("file-moved-out");
    let mut guest = Guest::new(&tree.root);
    let nested = guest.walk("dir/nested.txt").unwrap();
    assert_eq!(size_of(&mut guest, nested), Ok(6));
    // Its directory stays beneath the root, and the file goes alone.
    let away = tree.base.join("outside/nested.txt");
    fs::rename(tree.root.join("dir/nested.txt"), &away).unwrap();
    fs::write(&away, CANARY).unwrap();
    assert_eq!(size_of(&mut guest, nested), Err(ENOENT));
    // Moved back beneath the root by another name, it shows them again, as
    // a file the host renames there does.
    fs::rename(&away, tree.root.join("dir/renamed.txt")).unwrap();
    let size = CANARY.len() as u64;
    assert_eq!(size_of(&mut guest, nested), Ok(size));
    fs::rename(
        tree.root.join("dir/renamed.txt"),
        tree.root.join("moved.txt"),
    )
    .unwrap();
    assert_eq!(size_of(&mut guest, nested), Ok(size));
    // In a directory with no search permission, where its name can't be
    // checked, its path still shows where it is.
    let locked = tree.root.join("locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("inner.txt"), INSIDE).unwrap();
    let inner = guest.walk("locked/inner.txt").unwrap();
    let mode = |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o0);
    assert_eq!(size_of(&mut guest, inner), Ok(INSIDE.len() as u64));
    mode(0o755);
    fs::rename(
        locked.join("inner.txt"),
        tree.base.join("outside/inner.txt"),
    )
    .unwrap();
    mode(0o0);
    assert_eq!(size_of(&mut guest, inner), Err(ENOENT));
    // Nor does a name that only another link outside keeps, which leaves
    // the file's path in it.
    mode(0o755);
    fs::write(locked.join("linked.txt"), INSIDE).unwrap();
    let linked = guest.walk("locked/linked.txt").unwrap();
    fs::hard_link(
        locked.join("linked.txt"),
        tree.base.join("outside/linked.txt"),
    )
    .unwrap();
    fs::remove_file(locked.join("linked.txt")).unwrap();
    mode(0o0);
    assert_eq!(size_of(&mut guest, linked), Err(EACCES));
    mode(0o755);
    // Linked outside, unlinked beneath the root, and then removed outside,
    // its path is still beneath the root, and it shows nothing.
    fs::write(tree.root.join("dir/linked.txt"), INSIDE).unwrap();
    let nested = guest.walk("dir/linked.txt").unwrap();
    let away = tree.base.join("outside/linked-out.txt");
    fs::hard_link(tree.root.join("dir/linked.txt"), &away).unwrap();
    fs::remove_file(tree.root.join("dir/linked.txt")).unwrap();
    fs::write(&away, CANARY).unwrap();
    fs::remove_file(&away).unwrap();
    assert_eq!(size_of(&mut guest, nested), Err(ENOENT));
    // Moved outside and then removed there, it has no name left, and still
    // shows nothing.
    let hello = guest.walk("hello.txt").unwrap();
    fs::rename(
        tree.root.join("hello.txt"),
        tree.base.join("outside/hello.txt"),
    )
    .unwrap();
    fs::remove_file(tree.base.join("outside/hello.txt")).unwrap();
    assert_eq!(size_of(&mut guest, hello), Err(ENOENT));
    // A file share's file shows nothing once its name doesn't lead to it,
    // as it opens.
    fs::write(tree.root.join("hello.txt"), INSIDE).unwrap();
    let mut guest = Guest::file(&tree.root, "hello.txt", Mode::ReadOnly);
    let hello = guest.walk("hello.txt").unwrap();
    fs::rename(tree.root.join("hello.txt"), tree.root.join("renamed.txt")).unwrap();
    assert_eq!(size_of(&mut guest, hello), Err(ENOENT));
    let away = tree.base.join("outside/hello.txt");
    fs::rename(tree.root.join("renamed.txt"), &away).unwrap();
    fs::write(&away, CANARY).unwrap();
    assert_eq!(size_of(&mut guest, hello), Err(ENOENT));
}

// spec(SHARE): In an `ro` or `rw` share, `fstat` on a file the agent holds open fails once the name the agent last reached the file by is removed, unless the file has no name left and the agent removed its last name in that share.
#[test]
fn a_file_with_no_name_left_shows_its_attributes_if_the_agent_removed_its_last_name() {
    let tree = Tree::new("unlinked-open");
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let dir = guest.walk("dir").unwrap();
    let nested = guest.walk("dir/nested.txt").unwrap();
    guest.open(nested, 0).unwrap();
    assert_eq!(guest.remove(UNLINK, dir, b"nested.txt"), 0);
    assert_eq!(size_of(&mut guest, nested), Ok(6));
    // Still, once the agent removes its directory too.
    assert_eq!(guest.remove(RMDIR, 1, b"dir"), 0);
    assert_eq!(size_of(&mut guest, nested), Ok(6));
    // And a file the agent renames another over.
    fs::write(tree.root.join("other.txt"), CANARY).unwrap();
    let hello = guest.walk("hello.txt").unwrap();
    assert_eq!(guest.rename(1, b"other.txt", 1, b"hello.txt", 0), 0);
    assert_eq!(size_of(&mut guest, hello), Ok(INSIDE.len() as u64));
    // A file the host removes has no name the agent removed.
    fs::write(tree.root.join("removed.txt"), INSIDE).unwrap();
    let removed = guest.walk("removed.txt").unwrap();
    fs::remove_file(tree.root.join("removed.txt")).unwrap();
    assert_eq!(size_of(&mut guest, removed), Err(ENOENT));
}

// spec(SHARE): In an `ro` or `rw` share, `fstat` on a file the agent holds open fails once the name the agent last reached the file by is removed, unless the file has no name left and the agent removed its last name in that share.
#[test]
fn a_linked_file_s_attributes_need_the_name_the_agent_last_reached_it_by() {
    let tree = Tree::new("linked-unlinked");
    let other = tree.root.join("dir/other.txt");
    fs::hard_link(tree.root.join("dir/nested.txt"), &other).unwrap();
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let dir = guest.walk("dir").unwrap();
    let nested = guest.walk("dir/nested.txt").unwrap();
    guest.open(nested, 0).unwrap();
    assert_eq!(guest.walk("dir/other.txt"), Ok(nested));
    assert_eq!(guest.remove(UNLINK, dir, b"other.txt"), 0);
    assert_eq!(size_of(&mut guest, nested), Err(ENOENT));
    // Reached by its other name, it shows them again, and still does once
    // the host renames that name within the share.
    assert_eq!(guest.walk("dir/nested.txt"), Ok(nested));
    assert_eq!(size_of(&mut guest, nested), Ok(6));
    fs::rename(
        tree.root.join("dir/nested.txt"),
        tree.root.join("moved.txt"),
    )
    .unwrap();
    assert_eq!(size_of(&mut guest, nested), Ok(6));
}

#[test]
fn a_write_never_reaches_a_directory_the_host_moves_outside_the_root() {
    let tree = Tree::new("rw-moved-out");
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let dir = guest.walk("dir").unwrap();
    let nested = guest.walk("dir/nested.txt").unwrap();
    let away = tree.base.join("outside/dir");
    fs::rename(tree.root.join("dir"), &away).unwrap();
    assert_eq!(guest.create(dir, b"planted", 0), Err(ENOENT));
    assert_eq!(guest.mkdir(dir, b"planted"), Err(ENOENT));
    assert_eq!(guest.symlink(dir, b"planted", b"x"), Err(ENOENT));
    assert_eq!(guest.remove(UNLINK, dir, b"nested.txt"), ENOENT);
    assert_eq!(guest.rename(dir, b"nested.txt", 1, b"taken", 0), ENOENT);
    assert_eq!(guest.rename(1, b"hello.txt", dir, b"given", 0), ENOENT);
    assert_eq!(guest.link(nested, 1, b"taken"), Err(ENOENT));
    assert_eq!(guest.open(nested, O_WRONLY), Err(ENOENT));
    assert_eq!(guest.setattr(dir, FATTR_MODE, 0, 0o777), ENOENT);
    assert_eq!(guest.setattr(nested, FATTR_SIZE, 0, 0), ENOENT);
    let mut names: Vec<_> = fs::read_dir(&away)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["nested.txt"]);
    assert_eq!(fs::read(away.join("nested.txt")).unwrap(), b"nested");
    assert!(tree.root.join("hello.txt").exists());
    assert!(!tree.root.join("taken").exists());
}

// spec(SHARE): In `rw` shares, the files your host acts on are read-only to the agent.
// spec(SHARE): An entry named `Agentfile` or `Agentfile.lock` can't be created, changed, removed, or renamed, so an agent can't change what a later build does.
// spec(SHARE): A change these rules refuse fails with an `Operation not permitted` error.
#[test]
fn an_agentfile_can_t_be_created_changed_removed_or_renamed() {
    let tree = protected_tree("agentfile");
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let app = guest.walk("app").unwrap();
    let dir = guest.walk("dir").unwrap();
    for path in ["Agentfile", "Agentfile.lock", "app/Agentfile"] {
        assert_eq!(guest.overwrite(path, b"agent"), Err(EPERM), "{path}");
        let node = guest.walk(path).unwrap();
        assert_eq!(guest.setattr(node, FATTR_SIZE, 0, 0), EPERM, "{path}");
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, 0o777), EPERM, "{path}");
        assert_eq!(guest.link(node, dir, b"alias"), Err(EPERM), "{path}");
    }
    for (parent, name) in [
        (1, &b"Agentfile"[..]),
        (1, b"Agentfile.lock"),
        (app, b"Agentfile"),
    ] {
        assert_eq!(guest.remove(UNLINK, parent, name), EPERM);
        assert_eq!(guest.rename(parent, name, dir, b"moved", 0), EPERM);
        assert_eq!(guest.rename(1, b"hello.txt", parent, name, 0), EPERM);
        assert_eq!(
            guest.rename(1, b"hello.txt", parent, name, RENAME_EXCHANGE),
            EPERM
        );
    }
    for name in [&b"Agentfile"[..], b"Agentfile.lock"] {
        assert_eq!(guest.create(dir, name, 0), Err(EPERM));
        assert_eq!(guest.mkdir(dir, name), Err(EPERM));
        assert_eq!(guest.symlink(dir, name, b"../hello.txt"), Err(EPERM));
        let hello = guest.walk("hello.txt").unwrap();
        assert_eq!(guest.link(hello, dir, name), Err(EPERM));
    }
    for file in ["Agentfile", "Agentfile.lock", "app/Agentfile"] {
        assert_eq!(fs::read(tree.root.join(file)).unwrap(), b"host", "{file}");
    }
    assert!(!tree.root.join("dir/Agentfile").exists());
}

// spec(SHARE): An entry named `.git` can't be created, removed, or renamed, and when it is a file (as in worktrees), it can't be changed.
#[test]
fn a_git_entry_can_t_be_created_removed_or_renamed() {
    let tree = protected_tree("dotgit");
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let dir = guest.walk("dir").unwrap();
    let worktree = guest.walk("worktree").unwrap();
    assert_eq!(guest.mkdir(dir, b".git"), Err(EPERM));
    assert_eq!(guest.create(dir, b".git", 0), Err(EPERM));
    assert_eq!(guest.symlink(dir, b".git", b"/elsewhere"), Err(EPERM));
    assert_eq!(
        guest.rename(1, b"dir", worktree, b".git", RENAME_EXCHANGE),
        EPERM
    );
    assert_eq!(guest.rename(1, b".git", dir, b"stolen", 0), EPERM);
    assert_eq!(guest.remove(RMDIR, 1, b".git"), EPERM);
    assert_eq!(guest.remove(UNLINK, worktree, b".git"), EPERM);
    assert_eq!(
        guest.overwrite("worktree/.git", b"gitdir: /elsewhere"),
        Err(EPERM)
    );
    let file = guest.walk("worktree/.git").unwrap();
    assert_eq!(guest.setattr(file, FATTR_SIZE, 0, 0), EPERM);
    assert_eq!(fs::read(tree.root.join("worktree/.git")).unwrap(), b"host");
    assert!(!tree.root.join("dir/.git").exists());
    // What else is in a `.git` directory changes, as git changes it.
    guest
        .overwrite(".git/HEAD", b"ref: refs/heads/agent")
        .unwrap();
    guest.overwrite(".git/refs/heads/main", b"agent").unwrap();
    let refs = guest.walk(".git/refs/heads").unwrap();
    let (_, handle) = guest.create(refs, b"config", 0).unwrap();
    guest.release(handle);
    assert_eq!(
        fs::read(tree.root.join(".git/HEAD")).unwrap(),
        b"ref: refs/heads/agent"
    );
}

// spec(SHARE): In every git directory, including `.git/modules/*` and `.git/worktrees/*`, these are read-only, because git runs hooks and configured commands on your host: `config`, `config.worktree`, `commondir`, `gitdir`, and `hooks/`.
#[test]
fn a_git_directory_s_config_and_hooks_are_read_only() {
    let tree = protected_tree("gitdir");
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    for path in [
        ".git/config",
        ".git/config.worktree",
        ".git/hooks/pre-commit",
        ".git/modules/sub/config",
        ".git/modules/sub/hooks/post-checkout",
        ".git/modules/libs/deep/config",
        ".git/worktrees/wt/commondir",
        ".git/worktrees/wt/gitdir",
        ".git/worktrees/wt/config.worktree",
        "nested/.git/config",
    ] {
        assert_eq!(guest.overwrite(path, b"agent"), Err(EPERM), "{path}");
        let node = guest.walk(path).unwrap();
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, 0o777), EPERM, "{path}");
        let (parent, name) = path.rsplit_once('/').unwrap();
        let parent = guest.walk(parent).unwrap();
        assert_eq!(
            guest.remove(UNLINK, parent, name.as_bytes()),
            EPERM,
            "{path}"
        );
        assert_eq!(
            guest.rename(parent, name.as_bytes(), 1, b"out", 0),
            EPERM,
            "{path}"
        );
        assert_eq!(
            guest.rename(1, b"hello.txt", parent, name.as_bytes(), 0),
            EPERM
        );
    }
    for dir in [
        ".git",
        ".git/modules/sub",
        ".git/worktrees/wt",
        "nested/.git",
    ] {
        let parent = guest.walk(dir).unwrap();
        for name in [&b"config"[..], b"config.worktree", b"commondir", b"gitdir"] {
            if guest.lookup(parent, name).is_err() {
                assert_eq!(guest.create(parent, name, 0), Err(EPERM), "{dir}");
                assert_eq!(guest.symlink(parent, name, b"/x"), Err(EPERM), "{dir}");
            }
        }
        if guest.lookup(parent, b"hooks").is_err() {
            assert_eq!(guest.mkdir(parent, b"hooks"), Err(EPERM), "{dir}");
        }
    }
    // Nothing in `hooks/` changes, and nothing joins it.
    let hooks = guest.walk(".git/hooks").unwrap();
    assert_eq!(guest.create(hooks, b"post-merge", 0), Err(EPERM));
    assert_eq!(guest.mkdir(hooks, b"more"), Err(EPERM));
    assert_eq!(
        guest.rename(1, b"hello.txt", hooks, b"post-merge", 0),
        EPERM
    );
    let git = guest.walk(".git").unwrap();
    assert_eq!(guest.remove(RMDIR, git, b"hooks"), EPERM);
    // A directory the agent filled can't move into a place git reads as a
    // git directory, and neither can a symlink.
    let staged = guest.mkdir(1, b"staged").unwrap();
    guest
        .create(staged, b"config", 0)
        .map(|(_, h)| guest.release(h))
        .unwrap();
    let modules = guest.walk(".git/modules").unwrap();
    assert_eq!(guest.rename(1, b"staged", modules, b"evil", 0), EPERM);
    assert_eq!(guest.symlink(modules, b"evil", b"../../staged"), Err(EPERM));
    assert_eq!(
        guest.rename(1, b"staged", git, b"worktrees", RENAME_EXCHANGE),
        EPERM
    );
    for file in [
        ".git/config",
        ".git/hooks/pre-commit",
        ".git/modules/sub/config",
    ] {
        assert_eq!(fs::read(tree.root.join(file)).unwrap(), b"host", "{file}");
    }
    assert!(!tree.root.join(".git/hooks/post-merge").exists());
    assert!(!tree.root.join(".git/modules/evil").exists());
}

// spec(SHARE): A directory that holds `HEAD`, and either `commondir` or both `objects` and `refs`, is a git directory too, because that is how git finds a bare repository.
// spec(SHARE): None of those entries can be removed or moved out of it.
// spec(SHARE): Its `modules` and `worktrees` are protected as they are in `.git`.
// spec(SHARE): Your filesystem decides whether it holds those entries, so on one that tells case apart, `head` isn't `HEAD`.
#[test]
fn a_bare_repository_s_config_and_hooks_are_read_only() {
    let tree = Tree::new("bare");
    let root = &tree.root;
    for dir in [
        "repo.git/objects",
        "repo.git/refs",
        "repo.git/hooks",
        "repo.git/worktrees/wt",
        "linked",
        "later/objects",
        "later/refs",
        "cased/objects",
        "cased/refs",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for file in [
        "repo.git/HEAD",
        "repo.git/config",
        "repo.git/hooks/pre-receive",
        "repo.git/worktrees/wt/config",
        "linked/HEAD",
        "linked/commondir",
        "linked/config.worktree",
        "cased/head",
        "cased/config",
    ] {
        fs::write(root.join(file), b"host").unwrap();
    }
    let mut guest = Guest::with(root, Mode::ReadWrite);
    for path in [
        "repo.git/config",
        "repo.git/hooks/pre-receive",
        "repo.git/worktrees/wt/config",
        "linked/commondir",
        "linked/config.worktree",
    ] {
        assert_eq!(guest.overwrite(path, b"agent"), Err(EPERM), "{path}");
    }
    let repo = guest.walk("repo.git").unwrap();
    let hooks = guest.walk("repo.git/hooks").unwrap();
    assert_eq!(guest.create(hooks, b"post-receive", 0), Err(EPERM));
    assert_eq!(guest.create(repo, b"config.worktree", 0), Err(EPERM));
    let worktrees = guest.walk("repo.git/worktrees").unwrap();
    assert_eq!(guest.symlink(worktrees, b"evil", b"/x"), Err(EPERM));
    // `HEAD` changes, as git changes it, by a rename over it.
    guest
        .overwrite("repo.git/HEAD", b"ref: refs/heads/agent")
        .unwrap();
    let (_, handle) = guest.create(repo, b"HEAD.lock", 0).unwrap();
    guest.release(handle);
    assert_eq!(guest.rename(repo, b"HEAD.lock", repo, b"HEAD", 0), 0);
    // What git finds the repository by stays.
    for (name, opcode) in [
        (&b"HEAD"[..], UNLINK),
        (b"objects", RMDIR),
        (b"refs", RMDIR),
    ] {
        assert_eq!(guest.remove(opcode, repo, name), EPERM, "{name:?}");
        assert_eq!(guest.rename(repo, name, 1, b"out", 0), EPERM, "{name:?}");
        let exchange = RENAME_EXCHANGE;
        assert_eq!(guest.rename(repo, name, 1, b"dir", exchange), EPERM);
        assert_eq!(guest.rename(1, b"dir", repo, name, exchange), EPERM);
    }
    let linked = guest.walk("linked").unwrap();
    assert_eq!(guest.remove(UNLINK, linked, b"HEAD"), EPERM);
    assert_eq!(guest.rename(linked, b"HEAD", 1, b"out", 0), EPERM);
    // One the host makes during the run is one from then on.
    let later = guest.walk("later").unwrap();
    fs::write(root.join("later/HEAD"), b"host").unwrap();
    fs::write(root.join("later/config"), b"host").unwrap();
    let (config, _) = guest.lookup(later, b"config").unwrap();
    assert_eq!(guest.open(config, O_WRONLY), Err(EPERM));
    assert_eq!(guest.create(later, b"config.worktree", 0), Err(EPERM));
    // A root whose entries can't be looked for counts as one.
    fs::create_dir(root.join("shut")).unwrap();
    let mut shut = Guest::with(&root.join("shut"), Mode::ReadWrite);
    fs::set_permissions(root.join("shut"), fs::Permissions::from_mode(0o600)).unwrap();
    let refused = shut.remove(UNLINK, 1, b"HEAD");
    fs::set_permissions(root.join("shut"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(refused, EPERM);
    // The host's filesystem says whether `head` is `HEAD`.
    let folds = root.join("cased/HEAD").exists();
    let written = guest.overwrite("cased/config", b"agent");
    assert_eq!(written, if folds { Err(EPERM) } else { Ok(()) });
    // So is a root that is one, or that is beneath one.
    let mut bare = Guest::with(&root.join("repo.git"), Mode::ReadWrite);
    assert_eq!(bare.overwrite("config", b"agent"), Err(EPERM));
    let mut beneath = Guest::with(&root.join("repo.git/hooks"), Mode::ReadWrite);
    assert_eq!(beneath.overwrite("pre-receive", b"agent"), Err(EPERM));
    for file in [
        "repo.git/config",
        "repo.git/hooks/pre-receive",
        "repo.git/worktrees/wt/config",
        "linked/commondir",
        "later/config",
    ] {
        assert_eq!(fs::read(root.join(file)).unwrap(), b"host", "{file}");
    }
    assert!(root.join("repo.git/objects").is_dir());
    assert!(!root.join("repo.git/hooks/post-receive").exists());
}

// spec(SHARE): Anywhere else, the agent can't make the entry that would complete that set, so nothing the agent wrote becomes a bare repository.
#[test]
fn no_directory_the_agent_writes_becomes_a_bare_repository() {
    let tree = Tree::new("make-bare");
    fs::create_dir_all(tree.root.join(".git/worktrees")).unwrap();
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let made = |guest: &mut Guest, parent, name: &[u8]| {
        let (_, handle) = guest.create(parent, name, 0)?;
        guest.release(handle);
        Ok::<(), i32>(())
    };
    // Part of the set is no git directory, so it can be made.
    let refs_last = guest.mkdir(1, b"refs-last").unwrap();
    made(&mut guest, refs_last, b"HEAD").unwrap();
    made(&mut guest, refs_last, b"config").unwrap();
    guest.mkdir(refs_last, b"objects").unwrap();
    assert_eq!(guest.mkdir(refs_last, b"refs"), Err(EPERM));
    assert_eq!(guest.symlink(refs_last, b"refs", b"/x"), Err(EPERM));
    guest.mkdir(1, b"staged").unwrap();
    assert_eq!(guest.rename(1, b"staged", refs_last, b"refs", 0), EPERM);
    // `HEAD` can't be made in any way, in any case.
    let head_last = guest.mkdir(1, b"head-last").unwrap();
    guest.mkdir(head_last, b"objects").unwrap();
    guest.mkdir(head_last, b"refs").unwrap();
    for name in [&b"HEAD"[..], b"head"] {
        assert_eq!(made(&mut guest, head_last, name), Err(EPERM), "{name:?}");
    }
    assert_eq!(guest.symlink(head_last, b"HEAD", b"refs"), Err(EPERM));
    let hello = guest.walk("hello.txt").unwrap();
    assert_eq!(guest.link(hello, head_last, b"HEAD"), Err(EPERM));
    assert_eq!(guest.rename(1, b"hello.txt", head_last, b"HEAD", 0), EPERM);
    // `commondir` with `HEAD` is enough, in either order.
    let common = guest.mkdir(1, b"common").unwrap();
    made(&mut guest, common, b"HEAD").unwrap();
    assert_eq!(made(&mut guest, common, b"commondir"), Err(EPERM));
    let head = guest.mkdir(1, b"head").unwrap();
    made(&mut guest, head, b"commondir").unwrap();
    assert_eq!(made(&mut guest, head, b"HEAD"), Err(EPERM));
    // Entries already made match in any case too.
    let lower = guest.mkdir(1, b"lower").unwrap();
    made(&mut guest, lower, b"head").unwrap();
    assert_eq!(made(&mut guest, lower, b"commondir"), Err(EPERM));
    let upper = guest.mkdir(1, b"upper").unwrap();
    made(&mut guest, upper, b"HEAD").unwrap();
    guest.mkdir(upper, b"REFS").unwrap();
    assert_eq!(guest.mkdir(upper, b"Objects"), Err(EPERM));
    // A directory that can't be listed might complete it.
    let blind = guest.mkdir(1, b"blind").unwrap();
    guest.mkdir(blind, b"objects").unwrap();
    guest.mkdir(blind, b"refs").unwrap();
    assert_eq!(guest.setattr(blind, FATTR_MODE, 0, 0o300), 0);
    let refused = made(&mut guest, blind, b"HEAD");
    fs::set_permissions(tree.root.join("blind"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(refused, Err(EPERM));
    // Nor where git keeps other git directories, from which one could move.
    let worktrees = guest.walk(".git/worktrees").unwrap();
    made(&mut guest, worktrees, b"HEAD").unwrap();
    guest.mkdir(worktrees, b"objects").unwrap();
    assert_eq!(guest.mkdir(worktrees, b"refs"), Err(EPERM));
    for path in [
        "refs-last/refs",
        "head-last/HEAD",
        "head-last/head",
        "common/commondir",
        "head/HEAD",
        "lower/commondir",
        "upper/Objects",
        "blind/HEAD",
        ".git/worktrees/refs",
    ] {
        assert!(
            fs::symlink_metadata(tree.root.join(path)).is_err(),
            "{path}"
        );
    }
    assert!(tree.root.join("staged").is_dir());
}

// spec(SHARE): Names match case-insensitively, as they do on macOS filesystems.
// spec(SHARE): Trailing dots are ignored too, as they are on vfat and exFAT filesystems.
#[test]
fn protected_names_match_without_regard_to_case() {
    let tree = protected_tree("case");
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let dir = guest.walk("dir").unwrap();
    for name in [
        &b"AGENTFILE"[..],
        b"agentfile.LOCK",
        // The Kelvin sign folds to `k` on macOS.
        "agentfile.loc\u{212a}".as_bytes(),
        b".GIT",
        b".Git",
        // HFS+ ignores some code points in names, as git knows.
        ".g\u{200c}it".as_bytes(),
        // vfat and exFAT ignore trailing dots on lookup and create.
        b"Agentfile.",
        b"agentfile.lock..",
        b".git.",
        "Agentfile.\u{200c}".as_bytes(),
    ] {
        assert_eq!(guest.create(dir, name, 0), Err(EPERM), "{name:?}");
        assert_eq!(guest.mkdir(dir, name), Err(EPERM), "{name:?}");
    }
    let git = guest.walk(".git").unwrap();
    for name in [
        &b"CONFIG"[..],
        b"Config.Worktree",
        b"HOOKS",
        b"CommonDir",
        b"GITDIR",
        b"config.",
        b"hooks.",
        b"config.worktree.",
    ] {
        assert_eq!(guest.create(git, name, 0), Err(EPERM), "{name:?}");
    }
    assert!(!tree.root.join("dir/AGENTFILE").exists());
    // Looking up an existing trailing-dot spelling keeps its protected place.
    fs::create_dir_all(tree.root.join(".git/hooks.")).unwrap();
    let hooks_dot = guest.walk(".git/hooks.").unwrap();
    assert_eq!(guest.create(hooks_dot, b"pre-commit", 0), Err(EPERM));
    fs::write(tree.root.join("dir/Agentfile."), b"host").unwrap();
    assert_eq!(guest.overwrite("dir/Agentfile.", b"agent"), Err(EPERM));
    assert_eq!(fs::read(tree.root.join("dir/Agentfile.")).unwrap(), b"host");
}

// spec(SHARE): A second name in the same directory for one of these entries is protected as that entry is, such as `AGENTF~1`, the short name that vfat gives `Agentfile`.
#[test]
fn another_name_of_a_protected_entry_is_protected_beside_it() {
    let tree = protected_tree("short-names");
    let bare = tree.root.join("bare");
    fs::create_dir_all(bare.join("objects")).unwrap();
    fs::create_dir(bare.join("refs")).unwrap();
    fs::write(bare.join("HEAD"), b"host").unwrap();
    // A second name that a hard link gives leads to the same file, as a
    // short name on vfat does. `bind.rs` has names with a link count of one.
    let short = [
        ("", "Agentfile", "AGENTF~1"),
        ("", "Agentfile.lock", "AGENTF~1.LOC"),
        ("worktree", ".git", "GIT~1"),
        (".git", "config", "CONFIG~2"),
        (".git", "config.worktree", "CONFIG~1.WOR"),
        (".git/worktrees/wt", "commondir", "COMMON~1"),
        (".git/worktrees/wt", "gitdir", "GITDIR~1"),
        ("bare", "HEAD", "HEAD~1"),
    ];
    for (dir, name, short) in short {
        let dir = tree.root.join(dir);
        fs::hard_link(dir.join(name), dir.join(short)).unwrap();
    }
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let away = guest.walk("dir").unwrap();
    for (dir, name, short) in short {
        let parent = match dir {
            "" => 1,
            dir => guest.walk(dir).unwrap(),
        };
        let path = tree.root.join(dir).join(short);
        let short = short.as_bytes();
        assert_eq!(guest.remove(UNLINK, parent, short), EPERM, "{path:?}");
        assert_eq!(
            guest.rename(parent, short, away, b"moved", 0),
            EPERM,
            "{path:?}"
        );
        for (from, old, to, new) in [
            (away, &b"nested.txt"[..], parent, short),
            (parent, short, away, b"nested.txt"),
        ] {
            let exchanged = guest.rename(from, old, to, new, RENAME_EXCHANGE);
            assert_eq!(exchanged, EPERM, "{path:?}");
        }
        // Files land over a bare repository's `HEAD`, as git writes it.
        if name != "HEAD" {
            let replaced = guest.rename(away, b"nested.txt", parent, short, 0);
            assert_eq!(replaced, EPERM, "{path:?}");
        }
        assert_eq!(guest.create(parent, short, 0), Err(EPERM), "{path:?}");
        assert_eq!(fs::read(&path).unwrap(), b"host", "{path:?}");
    }
    // A name that only looks like a short one is the agent's to change.
    fs::write(tree.root.join("AGENTF~2"), b"host").unwrap();
    guest.overwrite("AGENTF~2", b"agent").unwrap();
    assert_eq!(guest.remove(UNLINK, 1, b"AGENTF~2"), 0);
}

/// A guest of an `rw` share at `root`, whose server takes the filesystem there
/// for one of the type `magic`, if there is one, because mounting one takes
/// root.
fn guest_on(root: &Path, magic: Option<u32>) -> Guest {
    let directory = OwnedFd::from(File::open(root).unwrap());
    Guest::made(move || {
        share::serve_as(move |_| magic);
        Server::new(vec![Root::new(directory, Mode::ReadWrite)]).unwrap()
    })
}

/// Makes the entry `name` in the directory `dir` in each way there is. If
/// `refused`, each fails and makes nothing, and otherwise each works.
fn make_each_way(guest: &mut Guest, root: &Path, dir: &str, name: &[u8], refused: bool) {
    let path = root.join(dir).join(OsStr::from_bytes(name));
    let parent = guest.walk(dir).unwrap();
    let hello = guest.walk("hello.txt").unwrap();
    let check = |step: &str, error: i32| {
        assert_eq!(error, if refused { EPERM } else { 0 }, "{step} {path:?}");
        let made = path.symlink_metadata().is_ok();
        assert_eq!(made, !refused, "{step} {path:?}");
        let _ = fs::remove_file(&path).or_else(|_| fs::remove_dir(&path));
    };
    let error = |made: Result<u64, i32>| made.err().unwrap_or(0);
    let created = guest.create(parent, name, 0).map(|(node, handle)| {
        guest.release(handle);
        node
    });
    check("create", error(created));
    check("mkdir", error(guest.mkdir(parent, name)));
    check("symlink", error(guest.symlink(parent, name, b"/x")));
    check("link", error(guest.link(hello, parent, name)));
    fs::write(root.join("own"), b"agent").unwrap();
    check("rename", guest.rename(1, b"own", parent, name, 0));
}

// spec(SHARE): An entry named `Agentfile` or `Agentfile.lock` can't be created, changed, removed, or renamed, so an agent can't change what a later build does.
// spec(SHARE): On vfat, a new name counts as the short name that vfat could give it, such as `co nfig`, which opens as `config` too when vfat is mounted with `nonumtail`.
// spec(SHARE): On vfat, `İ`, `ı`, and each run of bytes that aren't UTF-8 count as an `i` in a new name, because in some of vfat's character sets a name with one of them opens with an `i` too.
#[test]
fn a_name_that_vfat_could_open_as_a_protected_one_is_not_made_there() {
    for vfat in [true, false] {
        let tree = Tree::new(&format!("shortened-{vfat}"));
        let root = &tree.root;
        for dir in [".git", "bare/objects", "bare/refs", "headed", "staged"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("headed/HEAD"), b"host").unwrap();
        let mut guest = guest_on(root, vfat.then_some(VFAT));
        let refused = |error: i32| if vfat { error } else { 0 };
        let git = guest.walk(".git").unwrap();
        for (dir, name) in [
            (".git", &b"co nfig"[..]),
            (".git", b".config"),
            (".git", "conf\u{131}g".as_bytes()),
            (".git", b"ho oks"),
            (".git", b"git dir"),
            // Mounted with `uni_xlate`, vfat reads each escape as a character.
            (".git", b"c:006fnfig"),
            (".git", b"co:0020nfig"),
            (".git", b"config:002Eworktree"),
            (".git", b"con.fig:002e"),
            ("staged", b":002egit"),
            ("staged", b".g:0130t"),
            ("staged", b"A:0067entfile"),
            ("staged", b"Agentfile.loc:006B"),
            ("bare", b"H:0045AD"),
            // These two bytes are one dotless `i` in `cp949`.
            (".git", b"conf\xa9\xa5g"),
            // 0xDD is a dotted capital `I` in `iso8859-9`.
            ("staged", b".g\xddt"),
            ("staged", ".g\u{130}t".as_bytes()),
            ("staged", ".g\u{131}t".as_bytes()),
            ("staged", b".G\xddT."),
            ("staged", b"Agentf\xddle"),
            ("staged", b"Agentf\xddle.lock"),
            (".git", b"commond\xddr"),
            (".git", b"conf\xddg.worktree"),
            // With a `HEAD` beside it, this completes a bare repository.
            ("headed", b"commond\xddr"),
        ] {
            // Some filesystems hold no name that isn't UTF-8, so only the
            // server that refuses it is asked for one.
            if !vfat && str::from_utf8(name).is_err() {
                continue;
            }
            make_each_way(&mut guest, root, dir, name, vfat);
        }
        // No directory of the agent's becomes one that holds git directories.
        let moved = guest.rename(1, b"staged", git, b"mod ules", 0);
        assert_eq!(moved, refused(EPERM));
        // Nor does one become a bare repository.
        let bare = guest.walk("bare").unwrap();
        let made = guest.create(bare, b"H EAD", 0);
        assert_eq!(made.err().unwrap_or(0), refused(EPERM));
        assert_eq!(root.join("bare/H EAD").exists(), !vfat);
        // A name with an extension, or one vfat opens as another, is free.
        for name in [&b"con.fig"[..], b"config 2", b"common dir", b"c:006f"] {
            let (_, handle) = guest.create(git, name, 0).unwrap();
            guest.release(handle);
        }
        // An entry that is there, with a short name of its own, changes.
        fs::write(root.join(".git/con fig"), b"host").unwrap();
        guest.overwrite(".git/con fig", b"agent").unwrap();
        assert_eq!(guest.rename(1, b"hello.txt", git, b"con fig", 0), 0);
    }
}

// spec(SHARE): On a drive mounted as `msdos`, a new name that is cut to the same name as one of these entries counts as that entry, such as `agentfilxyz` for `Agentfile`.
// spec(SHARE): So does one that differs from that only in the dot at its start, such as `git` for `.git`, because with `dotsOK=yes` the two can open as one.
#[test]
fn a_name_that_msdos_cuts_to_a_protected_one_is_not_made_there() {
    for msdos in [true, false] {
        let tree = Tree::new(&format!("cut-{msdos}"));
        let root = &tree.root;
        for dir in [".git", "bare/objects", "bare/refs", "headed", "staged"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("headed/HEAD"), b"host").unwrap();
        let mut guest = guest_on(root, msdos.then_some(MSDOS));
        for (dir, name) in [
            ("staged", "agentfilxyz"),
            ("staged", "AGENTFIL"),
            ("staged", "Agentfile..txt"),
            ("staged", "agentfil.location"),
            ("staged", ".agentfile"),
            ("staged", ".git..x"),
            ("staged", "git"),
            (".git", "config..x"),
            (".git", "config.work"),
            (".git", "commondi"),
            (".git", "gitdir..x"),
            (".git", ".hooks"),
            // With what is beside it, each completes a bare repository.
            ("bare", "head..x"),
            ("headed", "commondiary"),
        ] {
            make_each_way(&mut guest, root, dir, name.as_bytes(), msdos);
        }
        // No directory of the agent's becomes one that holds git directories.
        let git = guest.walk(".git").unwrap();
        for name in [&b"modules..x"[..], b"worktree"] {
            let moved = guest.rename(1, b"staged", git, name, 0);
            assert_eq!(moved, if msdos { EPERM } else { 0 });
            if !msdos {
                assert_eq!(guest.rename(git, name, 1, b"staged", 0), 0);
            }
        }
        // msdos keeps each of these apart, even one that vfat doesn't.
        for name in ["co nfig", "config.txt", "commond", "Agentfile.txt"] {
            make_each_way(&mut guest, root, ".git", name.as_bytes(), false);
        }
    }
}

// spec(SHARE): File locks pass through to the host.
// spec(SHARE): A lock that would wait for another holder fails at once with an `Operation not supported` error, because the agent's machine waits for each answer from your host.
#[test]
fn file_locks_pass_through_to_the_host() {
    for mode in [Mode::ReadWrite, Mode::ReadOnly] {
        let tree = Tree::new(&format!("locks-{mode:?}"));
        let path = tree.root.join("hello.txt");
        let mut guest = Guest::with(&tree.root, mode);
        let _quiet = no_server_starts();
        let mut init = Vec::new();
        for value in [7u32, 31, 1 << 17, u32::MAX] {
            init.extend(value.to_le_bytes());
        }
        init.resize(64, 0);
        let (_, out) = guest.call(INIT, 0, &init);
        let flags = u32::from_le_bytes(out[12..16].try_into().unwrap());
        assert_eq!(
            flags & (POSIX_LOCKS | FLOCK_LOCKS),
            POSIX_LOCKS | FLOCK_LOCKS
        );

        let node = guest.walk("hello.txt").unwrap();
        let handle = guest.open(node, 0).unwrap();
        // A POSIX lock the guest takes is one the host sees.
        assert_eq!(guest.lock(SETLK, handle, 7, F_RDLCK, 0).0, 0);
        assert!(host_locked(&path, WRITE_LOCK));
        assert!(!host_locked(&path, READ_LOCK));
        // Another owner in the guest shares it, as a reader.
        assert_eq!(guest.lock(SETLK, handle, 8, F_RDLCK, 0).0, 0);
        assert_eq!(guest.lock(SETLK, handle, 7, F_UNLCK, 0).0, 0);
        assert_eq!(guest.lock(SETLK, handle, 8, F_UNLCK, 0).0, 0);
        assert!(!host_locked(&path, WRITE_LOCK));

        // A lock the host holds stops the guest's, which never waits.
        let host = File::options().read(true).write(true).open(&path).unwrap();
        assert!(host_lock(&host, WRITE_LOCK));
        assert_eq!(guest.lock(SETLK, handle, 7, F_RDLCK, 0).0, EAGAIN);
        assert_eq!(guest.lock(SETLKW, handle, 7, F_RDLCK, 0).0, EOPNOTSUPP);
        let (error, conflict) = guest.lock(GETLK, handle, 7, F_RDLCK, 0);
        assert_eq!(error, 0);
        assert_eq!(
            u32::from_le_bytes(conflict[16..20].try_into().unwrap()),
            F_WRLCK
        );
        drop(host);
        assert_eq!(guest.lock(SETLKW, handle, 7, F_RDLCK, 0).0, 0);
        let (_, free) = guest.lock(GETLK, handle, 9, F_RDLCK, 0);
        assert_eq!(
            u32::from_le_bytes(free[16..20].try_into().unwrap()),
            F_UNLCK
        );
        // Closing the file in the guest lets the owner's locks go.
        assert_eq!(guest.flush(node, handle, 7), 0);
        assert!(!host_locked(&path, WRITE_LOCK));

        // `flock` passes through as `flock`.
        assert_eq!(guest.lock(SETLK, handle, 7, F_RDLCK, LK_FLOCK).0, 0);
        assert!(!host_flock(&path, libc::LOCK_EX));
        assert!(host_flock(&path, libc::LOCK_SH));
        guest.release(handle);
        assert!(host_flock(&path, libc::LOCK_EX));
    }
}

/// Takes a lock of `kind` on the whole file, without waiting.
fn host_lock(file: &File, kind: i16) -> bool {
    // SAFETY: a `struct flock` of zeros is a valid one.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = kind;
    // SAFETY: as in `host_locked`.
    unsafe {
        libc::fcntl(
            std::os::fd::AsRawFd::as_raw_fd(file),
            libc::F_OFD_SETLK,
            &mut lock,
        ) == 0
    }
}

/// Whether the host takes a `flock` of `kind` without waiting.
fn host_flock(path: &Path, kind: i32) -> bool {
    let file = File::open(path).unwrap();
    // SAFETY: flock takes no pointer.
    unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), kind | libc::LOCK_NB) == 0 }
}

#[test]
fn a_root_in_a_git_directory_keeps_its_place() {
    let tree = protected_tree("root-in-git");
    let mut guest = Guest::with(&tree.root.join(".git"), Mode::ReadWrite);
    assert_eq!(guest.overwrite("config", b"agent"), Err(EPERM));
    assert_eq!(guest.overwrite("modules/sub/config", b"agent"), Err(EPERM));
    guest.overwrite("HEAD", b"agent").unwrap();
    let mut hooks = Guest::with(&tree.root.join(".git/hooks"), Mode::ReadWrite);
    assert_eq!(hooks.overwrite("pre-commit", b"agent"), Err(EPERM));
    assert_eq!(hooks.create(1, b"post-merge", 0), Err(EPERM));
    assert_eq!(fs::read(tree.root.join(".git/config")).unwrap(), b"host");
    assert_eq!(
        fs::read(tree.root.join(".git/hooks/pre-commit")).unwrap(),
        b"host"
    );
}

// spec(SHARE): A file with more than one hard link can't be changed in place in an `rw` share, because another of its names may be one of these.
#[test]
fn a_file_with_another_name_can_t_be_changed_in_place() {
    let tree = protected_tree("alias");
    fs::hard_link(tree.root.join("Agentfile"), tree.root.join("alias")).unwrap();
    fs::hard_link(tree.root.join("hello.txt"), tree.root.join("dir/twin")).unwrap();
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    // The other name is found first, so nothing says it is an Agentfile.
    let alias = guest.walk("alias").unwrap();
    assert_eq!(guest.overwrite("alias", b"agent"), Err(EPERM));
    assert_eq!(guest.create(1, b"alias", O_TRUNC), Err(EPERM));
    assert_eq!(guest.setattr(alias, FATTR_SIZE, 0, 0), EPERM);
    assert_eq!(guest.setattr(alias, FATTR_MODE, 0, 0o777), EPERM);
    assert_eq!(guest.overwrite("dir/twin", b"agent"), Err(EPERM));
    assert_eq!(fs::read(tree.root.join("Agentfile")).unwrap(), b"host");
    // Its names still move and go, and with one name left, it changes.
    let dir = guest.walk("dir").unwrap();
    assert_eq!(guest.rename(dir, b"twin", 1, b"moved", 0), 0);
    assert_eq!(guest.remove(UNLINK, 1, b"moved"), 0);
    guest.overwrite("hello.txt", b"agent").unwrap();
    // A link the agent makes takes the change away too.
    let hello = guest.walk("hello.txt").unwrap();
    guest.link(hello, dir, b"again").unwrap();
    assert_eq!(guest.overwrite("hello.txt", b"more"), Err(EPERM));
    assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), b"agent");
    // Nor does a file open from before the link, even to append.
    let (file, handle) = guest.create(1, b"open.txt", O_APPEND).unwrap();
    assert_eq!(guest.write(handle, 0, b"one"), Ok(3));
    fs::hard_link(tree.root.join("open.txt"), tree.root.join("Agentfile.copy")).unwrap();
    assert_eq!(guest.write(handle, 0, b"two"), Err(EPERM));
    let mut range = handle.to_le_bytes().to_vec();
    for value in [0u64, 4096] {
        range.extend(value.to_le_bytes());
    }
    range.extend([0; 8]);
    assert_eq!(guest.call(43, file, &range).0, EPERM);
    assert_eq!(fs::read(tree.root.join("open.txt")).unwrap(), b"one");
}

#[test]
fn files_in_a_git_directory_beneath_modules_still_change() {
    let tree = protected_tree("nested-head");
    fs::write(tree.root.join(".git/modules/sub/HEAD"), b"host").unwrap();
    fs::write(tree.root.join(".git/worktrees/wt/HEAD"), b"host").unwrap();
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    guest.overwrite(".git/modules/sub/HEAD", b"agent").unwrap();
    guest.overwrite(".git/worktrees/wt/HEAD", b"agent").unwrap();
    let sub = guest.walk(".git/modules/sub").unwrap();
    let (_, handle) = guest.create(sub, b"index.lock", 0).unwrap();
    assert_eq!(guest.write(handle, 0, b"index"), Ok(5));
    assert_eq!(
        fs::read(tree.root.join(".git/modules/sub/HEAD")).unwrap(),
        b"agent"
    );
}

// spec(SHARE): An agent's first POSIX lock on a file fails if the name the agent last reached the file by is gone.
#[test]
fn a_first_lock_needs_the_file_s_name() {
    let tree = Tree::new("lock-unlinked");
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let (_, handle) = guest.create(1, b"temp", 0).unwrap();
    assert_eq!(guest.lock(SETLK, handle, 7, F_WRLCK, 0).0, 0);
    assert_eq!(guest.remove(UNLINK, 1, b"temp"), 0);
    // The owner that locked it keeps its lock file.
    assert_eq!(guest.lock(SETLK, handle, 7, F_UNLCK, 0).0, 0);
    assert_eq!(guest.lock(SETLK, handle, 8, F_WRLCK, 0).0, ENOENT);
    // `flock` needs no name.
    assert_eq!(guest.lock(SETLK, handle, 8, F_WRLCK, LK_FLOCK).0, 0);
}

// spec(SHARE): The agent can't make a device, a FIFO, or a socket in an `rw` share, change a file's owner, or set an extended attribute.
#[test]
fn an_rw_share_makes_no_special_file_and_changes_no_owner() {
    let tree = Tree::new("special");
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    for (kind, name) in [
        (0o020_000u32, &b"char"[..]),
        (0o060_000, b"block"),
        (0o010_000, b"fifo"),
        (0o140_000, b"socket"),
        (0o100_000, b"regular"),
    ] {
        let mut body = (kind | 0o644).to_le_bytes().to_vec();
        body.extend([0; 12]);
        body.extend(named(name));
        assert_eq!(guest.call(MKNOD, 1, &body).0, EPERM, "{kind:o}");
        assert!(fs::symlink_metadata(tree.root.join(std::str::from_utf8(name).unwrap())).is_err());
    }
    let file = guest.walk("hello.txt").unwrap();
    for owner in [FATTR_UID, 4] {
        assert_eq!(guest.setattr(file, owner, 0, 0), EPERM);
    }
    let setxattr = 21;
    let mut body = 4u32.to_le_bytes().to_vec();
    body.extend([0; 4]);
    body.extend(named(b"user.agent"));
    body.extend(b"data");
    assert_eq!(guest.call(setxattr, file, &body).0, ENOSYS);
    assert_eq!(guest.call(24, file, &named(b"user.agent")).0, ENOSYS);
}

// spec(SHARE): Beneath `.git/modules` and `.git/worktrees`, every directory counts as a git directory, because a submodule's name can hold `/`.
// spec(SHARE): A directory or a symlink can't be moved or linked beneath `.git/modules` or `.git/worktrees`, or to `modules` or `worktrees` in a git directory, and no symlink can be made in those places, so nothing the agent wrote becomes a git directory.
#[test]
fn nothing_the_agent_wrote_becomes_a_git_directory() {
    let tree = protected_tree("holders");
    fs::create_dir_all(tree.root.join(".git/modules/sub/refs/heads")).unwrap();
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    // Deep beneath `modules`, the names are protected too.
    let heads = guest.walk(".git/modules/sub/refs/heads").unwrap();
    assert_eq!(guest.create(heads, b"config", 0), Err(EPERM));
    let libs = guest.walk(".git/modules/libs").unwrap();
    assert_eq!(guest.create(libs, b"config", 0), Err(EPERM));
    // A payload can't take the place of `modules` or `worktrees`, as a
    // symlink or as a directory.
    let payload = guest.mkdir(1, b"payload").unwrap();
    guest.mkdir(payload, b"sub").unwrap();
    let git = guest.walk(".git").unwrap();
    assert_eq!(guest.rename(git, b"modules", 1, b"moved-away", 0), 0);
    assert_eq!(guest.symlink(git, b"modules", b"../payload"), Err(EPERM));
    assert_eq!(guest.symlink(git, b"MODULES", b"../payload"), Err(EPERM));
    assert_eq!(guest.rename(1, b"payload", git, b"modules", 0), EPERM);
    guest.symlink(1, b"aim", b"payload").unwrap();
    assert_eq!(guest.rename(1, b"aim", git, b"modules", 0), EPERM);
    assert_eq!(
        guest.rename(1, b"aim", git, b"worktrees", RENAME_EXCHANGE),
        EPERM
    );
    let aim = guest.walk("aim").unwrap();
    assert_eq!(guest.link(aim, git, b"modules"), Err(EPERM));
    assert!(fs::symlink_metadata(tree.root.join(".git/modules")).is_err());
    assert!(tree.root.join(".git/worktrees").is_dir());
    // Nor can a symlink land beneath them.
    let worktrees = guest.walk(".git/worktrees").unwrap();
    assert_eq!(
        guest.symlink(worktrees, b"wt2", b"../../payload"),
        Err(EPERM)
    );
    assert_eq!(guest.rename(1, b"aim", worktrees, b"wt2", 0), EPERM);
    // A symlink lands elsewhere in a git directory, as git makes them.
    guest.symlink(git, b"elsewhere", b"refs").unwrap();
}

#[test]
fn a_file_is_truncated_only_if_it_is_the_one_looked_up() {
    let tree = Tree::new("stale-trunc");
    fs::write(tree.root.join("a"), b"a").unwrap();
    fs::write(tree.root.join("b"), b"b").unwrap();
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let b = guest.walk("b").unwrap();
    guest.walk("a").unwrap();
    // The host replaces `b`, as an editor saves it.
    fs::rename(tree.root.join("a"), tree.root.join("b")).unwrap();
    assert_eq!(guest.open(b, O_WRONLY | O_TRUNC), Err(ESTALE));
    assert_eq!(fs::read(tree.root.join("b")).unwrap(), b"a");
}

/// The attributes that `GETATTR` on `node` answers with: `struct fuse_attr`.
fn attributes(guest: &mut Guest, node: u64) -> Vec<u8> {
    let (error, out) = guest.call(GETATTR, node, &[0; 16]);
    assert_eq!((error, out.len()), (0, 16 + 88));
    out[16..].to_vec()
}

/// What `struct fuse_attr` holds for a file of the server's own user, as
/// Linux numbers it.
fn attributes_of(meta: &fs::Metadata) -> Vec<u8> {
    let (major, minor) = (
        libc::major(meta.rdev() as libc::dev_t) as u32,
        libc::minor(meta.rdev() as libc::dev_t) as u32,
    );
    let rdev = minor & 0xff | major << 8 | (minor & !0xff) << 12;
    let owner = |own| if own { 1000 } else { 65534 };
    // SAFETY: both calls take nothing, and can't fail.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let mut out = Vec::new();
    for value in [
        meta.ino(),
        meta.size(),
        meta.blocks(),
        meta.atime() as u64,
        meta.mtime() as u64,
        meta.ctime() as u64,
    ] {
        out.extend(value.to_le_bytes());
    }
    for value in [
        meta.atime_nsec() as u32,
        meta.mtime_nsec() as u32,
        meta.ctime_nsec() as u32,
        meta.mode(),
        meta.nlink() as u32,
        owner(meta.uid() == uid),
        owner(meta.gid() == gid),
        rdev,
        meta.blksize() as u32,
        0,
    ] {
        out.extend(value.to_le_bytes());
    }
    out
}

/// Makes a FIFO, which needs no privilege.
fn make_fifo(path: &Path) {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `path` is NUL-terminated and outlives the call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o640) }, 0);
}

#[test]
fn each_attribute_is_the_host_s_as_linux_numbers_it() {
    let tree = Tree::new("attributes");
    let root = &tree.root;
    make_fifo(&root.join("fifo"));
    fs::hard_link(root.join("hello.txt"), root.join("twin")).unwrap();
    fs::write(root.join("unreadable"), vec![1; 70_000]).unwrap();
    fs::create_dir(root.join("shut")).unwrap();
    for path in ["unreadable", "shut"] {
        fs::set_permissions(root.join(path), fs::Permissions::from_mode(0o0)).unwrap();
    }
    let mut guest = Guest::new(root);
    for path in ["hello.txt", "dir", "link", "fifo", "unreadable", "shut"] {
        let node = guest.walk(path).unwrap();
        let meta = fs::symlink_metadata(root.join(path)).unwrap();
        assert_eq!(attributes(&mut guest, node), attributes_of(&meta), "{path}");
    }
    // An entry has the same attributes, and a device has its number there.
    let mut guest = Guest::new(Path::new("/dev"));
    let (error, out) = guest.call(LOOKUP, 1, b"null\0");
    assert_eq!((error, out.len()), (0, 40 + 88));
    let expected = attributes_of(&fs::metadata("/dev/null").unwrap());
    assert_eq!(out[40..64], expected[..24]);
    // Any process can change its times, which are between these.
    assert_eq!(out[40 + 60..], expected[60..]);
}

#[test]
fn statfs_is_the_host_filesystem_s() {
    let tree = Tree::new("statfs");
    let mut guest = Guest::new(&tree.root);
    let (error, out) = guest.call(STATFS, 1, &[]);
    assert_eq!((error, out.len()), (0, 80));
    let path = std::ffi::CString::new(tree.root.as_os_str().as_bytes()).unwrap();
    // SAFETY: a `struct statvfs` of zeros is a valid one, `path` is
    // NUL-terminated, and both outlive the call.
    let host = unsafe {
        let mut host: libc::statvfs = std::mem::zeroed();
        assert_eq!(libc::statvfs(path.as_ptr(), &mut host), 0);
        host
    };
    let blocks = u64::from_le_bytes(out[..8].try_into().unwrap());
    let word = |at: usize| u32::from_le_bytes(out[at..at + 4].try_into().unwrap());
    assert_eq!(blocks, host.f_blocks as u64);
    assert_eq!(u64::from(word(48)), host.f_frsize as u64, "the block size");
    assert_eq!(word(44), 255, "the longest name");
}

/// Linux's own numbers for errors that no other test here has.
#[test]
fn an_error_is_the_one_linux_gives() {
    let tree = Tree::new("errors");
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    assert_eq!(guest.remove(RMDIR, 1, b"dir"), ENOTEMPTY);
    assert_eq!(guest.remove(RMDIR, 1, b"hello.txt"), ENOTDIR);
    assert_eq!(guest.remove(UNLINK, 1, b"dir"), EISDIR);
    assert_eq!(guest.remove(UNLINK, 1, b"missing"), ENOENT);
    let long = vec![b'x'; 5000];
    let enametoolong = 36;
    assert_eq!(guest.symlink(1, b"long", &long), Err(enametoolong));
    assert_eq!(guest.mkdir(1, b"dir"), Err(EEXIST));
}

#[test]
fn a_listing_goes_on_where_it_was_while_its_entries_go() {
    let tree = Tree::new("list-removed");
    let many = tree.root.join("many");
    fs::create_dir(&many).unwrap();
    let names: BTreeSet<_> = (0..500).map(|n| format!("file-{n}")).collect();
    for name in &names {
        fs::write(many.join(name), b"").unwrap();
    }
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let node = guest.walk("many").unwrap();
    let handle = guest.opendir(node).unwrap();
    let mut seen = BTreeSet::new();
    let mut offset = 0;
    // As `rm -r` does, each entry goes once it is listed.
    loop {
        let (error, out) = guest.read(READDIR, handle, offset, 512);
        assert_eq!(error, 0);
        if out.is_empty() {
            break;
        }
        let mut at = 0;
        while at < out.len() {
            offset = u64::from_le_bytes(out[at + 8..at + 16].try_into().unwrap());
            let len = u32::from_le_bytes(out[at + 16..at + 20].try_into().unwrap()) as usize;
            let name = std::str::from_utf8(&out[at + 24..at + 24 + len]).unwrap();
            let kind = u32::from_le_bytes(out[at + 20..at + 24].try_into().unwrap());
            if name.starts_with("file-") {
                // `DT_REG`.
                assert_eq!(kind, 8, "{name}");
                assert!(seen.insert(name.to_owned()), "{name}");
                assert_eq!(guest.remove(UNLINK, node, name.as_bytes()), 0);
            }
            at += (24 + len).next_multiple_of(8);
        }
    }
    assert_eq!(seen, names);
    // From its start again, it shows what is there now.
    fs::write(many.join("new"), b"").unwrap();
    let (error, out) = guest.read(READDIR, handle, 0, 4096);
    assert_eq!(error, 0);
    assert!(out.windows(3).any(|name| name == b"new"));
    assert!(!out.windows(5).any(|name| name == b"file-"));
}

/// The server can hold a file that it can't read, and on a Mac, no open does
/// that.
#[test]
fn a_file_that_can_t_be_read_is_held_wherever_it_goes() {
    let tree = Tree::new("unreadable");
    let root = &tree.root;
    for name in ["written", "renamed", "left", "swapped"] {
        fs::write(root.join(name), INSIDE).unwrap();
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o200)).unwrap();
    }
    let mut guest = Guest::with(root, Mode::ReadWrite);
    let size = INSIDE.len() as u64;
    // It opens for what its mode allows, and no more.
    let written = guest.walk("written").unwrap();
    assert_eq!(guest.open(written, 0), Err(EACCES));
    let handle = guest.open(written, O_WRONLY).unwrap();
    assert_eq!(guest.write(handle, 0, b"written"), Ok(7));
    // Once the agent removes it, the open file still has its attributes.
    assert_eq!(guest.remove(UNLINK, 1, b"written"), 0);
    assert_eq!(size_of(&mut guest, written), Ok(size));
    guest.release(handle);
    // Renamed by the host beneath the root, it shows them too.
    let renamed = guest.walk("renamed").unwrap();
    fs::rename(root.join("renamed"), root.join("dir/away")).unwrap();
    assert_eq!(size_of(&mut guest, renamed), Ok(size));
    // Moved outside, it doesn't, and neither does one that took its place.
    let left = guest.walk("left").unwrap();
    fs::rename(root.join("left"), tree.base.join("outside/left")).unwrap();
    assert_eq!(size_of(&mut guest, left), Err(ENOENT));
    let swapped = guest.walk("swapped").unwrap();
    fs::rename(&tree.secret, root.join("swapped")).unwrap();
    assert_eq!(guest.open(swapped, O_WRONLY), Err(ESTALE));
    assert_eq!(size_of(&mut guest, swapped), Err(ENOENT));
    assert_eq!(fs::read(root.join("swapped")).unwrap(), CANARY);
}

/// A directory that can only be searched is reached by name, as on any host.
#[test]
fn a_directory_that_can_t_be_listed_is_still_searched() {
    let tree = Tree::new("search-only");
    let path = tree.root.join("dir");
    let mode = |mode| fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o300);
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let dir = guest.walk("dir").unwrap();
    assert_eq!(guest.opendir(dir), Err(EACCES));
    assert_eq!(guest.read_file("dir/nested.txt").unwrap(), b"nested");
    guest.mkdir(dir, b"made").unwrap();
    // It is found wherever the host moves it beneath the root, and nowhere
    // else.
    fs::rename(&path, tree.root.join("moved")).unwrap();
    assert!(guest.lookup(dir, b"nested.txt").is_ok());
    let away = tree.base.join("outside/moved");
    fs::rename(tree.root.join("moved"), &away).unwrap();
    assert_eq!(guest.lookup(dir, b"nested.txt"), Err(ENOENT));
    fs::rename(&away, &path).unwrap();
    // Once it can't be searched, nothing in it is reached.
    mode(0o0);
    assert_eq!(guest.lookup(dir, b"nested.txt"), Err(EACCES));
    assert_eq!(guest.mkdir(dir, b"more"), Err(EACCES));
}

#[test]
fn a_file_is_given_space_and_synced() {
    let tree = Tree::new("fallocate");
    let mut guest = Guest::with(&tree.root, Mode::ReadWrite);
    let (node, handle) = guest.create(1, b"space", 0).unwrap();
    guest.write(handle, 0, b"data").unwrap();
    // `struct fuse_fallocate_in`.
    let give = |guest: &mut Guest, handle: u64, offset: u64, len: u64, mode: u32| {
        let mut body = handle.to_le_bytes().to_vec();
        body.extend(offset.to_le_bytes());
        body.extend(len.to_le_bytes());
        body.extend(mode.to_le_bytes());
        body.extend([0; 4]);
        guest.call(43, node, &body).0
    };
    assert_eq!(give(&mut guest, handle, 0, 1 << 20, 0), 0);
    let meta = fs::metadata(tree.root.join("space")).unwrap();
    assert_eq!(meta.len(), 1 << 20);
    assert!(meta.blocks() * 512 >= 1 << 20, "{}", meta.blocks());
    // What the file has already stays.
    assert_eq!(give(&mut guest, handle, 0, 4, 0), 0);
    assert_eq!(size_of(&mut guest, node), Ok(1 << 20));
    assert_eq!(guest.read(READ, handle, 0, 4), (0, b"data".to_vec()));
    assert_eq!(give(&mut guest, handle, 0, 0, 0), EINVAL);
    // macOS gives no space past the end without making the file longer.
    #[cfg(target_os = "macos")]
    assert_eq!(give(&mut guest, handle, 0, 1 << 21, 1), EOPNOTSUPP);
    let reading = guest.open(node, 0).unwrap();
    assert_eq!(give(&mut guest, reading, 0, 1 << 21, 0), EBADF);
    assert_eq!(guest.fsync(FSYNC, node, handle), 0);
    let listing = guest.opendir(1).unwrap();
    assert_eq!(guest.fsync(FSYNCDIR, 1, listing), 0);
}

/// What only a Mac's server, or only its filesystem, does.
#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use share::Rule;
    use std::ffi::CString;
    use std::os::fd::AsFd;

    /// Whether the host's filesystem opens `name` in `dir` as `other`.
    fn one_entry(dir: &Path, name: &str, other: &str) -> bool {
        let inode = |name: &str| fs::symlink_metadata(dir.join(name)).map(|meta| meta.ino());
        inode(name).ok() == Some(inode(other).unwrap())
    }

    // spec(SHARE): Names match case-insensitively, as they do on macOS filesystems.
    #[test]
    fn a_protected_entry_is_protected_by_each_name_apfs_opens_it_by() {
        let tree = protected_tree("apfs-names");
        let root = &tree.root;
        assert!(
            one_entry(root, "HELLO.TXT", "hello.txt"),
            "the tests run on a volume that tells case apart"
        );
        let mut guest = Guest::with(root, Mode::ReadWrite);
        let dir = guest.walk("dir").unwrap();
        for (name, other) in [
            (".GIT", ".git"),
            ("AGENTFILE", "Agentfile"),
            ("agentfile.LOCK", "Agentfile.lock"),
            // The Kelvin sign is `K`, decomposed.
            ("Agentfile.loc\u{212a}", "Agentfile.lock"),
        ] {
            assert!(one_entry(root, name, other), "{name}");
            let file = name.as_bytes();
            let opcode = if other == ".git" { RMDIR } else { UNLINK };
            assert_eq!(guest.remove(opcode, 1, file), EPERM, "{name}");
            assert_eq!(guest.rename(1, file, dir, b"moved", 0), EPERM, "{name}");
            let onto = guest.rename(1, b"hello.txt", 1, file, 0);
            assert_eq!(onto, EPERM, "{name}");
            let traded = guest.rename(1, b"hello.txt", 1, file, RENAME_EXCHANGE);
            assert_eq!(traded, EPERM, "{name}");
            // Where there is none yet, none is made.
            assert_eq!(guest.create(dir, file, 0), Err(EPERM), "{name}");
            assert_eq!(guest.mkdir(dir, file), Err(EPERM), "{name}");
            assert_eq!(guest.symlink(dir, file, b"/x"), Err(EPERM), "{name}");
            if other != ".git" {
                assert_eq!(guest.overwrite(name, b"agent"), Err(EPERM), "{name}");
                let node = guest.walk(name).unwrap();
                assert_eq!(guest.setattr(node, FATTR_SIZE, 0, 0), EPERM, "{name}");
                assert_eq!(fs::read(root.join(other)).unwrap(), b"host");
            }
        }
        for name in [".GIT/CONFIG", ".Git/Hooks/PRE-COMMIT", "WORKTREE/.GIT"] {
            assert_eq!(guest.overwrite(name, b"agent"), Err(EPERM), "{name}");
        }
        // A rename that changes only a name's case is one of the same file.
        assert_eq!(guest.rename(1, b"hello.txt", 1, b"Hello.TXT", 0), 0);
        let names: Vec<_> = fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(names.iter().any(|name| name == "Hello.TXT"), "{names:?}");
    }

    /// A guest of an `rw` share of `root`, whose rules are `rules`, each an
    /// argument and a path.
    fn guest_with_rules(root: &Path, rules: &[(&str, &str)]) -> Guest {
        let rule = |&(argument, path): &(&str, &str)| {
            Rule::read(argument, CString::new(path).unwrap()).unwrap()
        };
        let directory = OwnedFd::from(File::open(root).unwrap());
        let mut root = Root::new(directory, Mode::ReadWrite);
        root.rules = rules.iter().map(rule).collect();
        Guest::serving(root)
    }

    // spec(PERMISSIONS): Paths in a share match the way your host's filesystem does, so on macOS, `-read:.env` also covers `.ENV`.
    #[test]
    fn a_rule_covers_each_name_that_apfs_opens_its_path_by() {
        let tree = Tree::new("apfs-rules");
        let root = &tree.root;
        fs::write(root.join(".env"), CANARY).unwrap();
        fs::write(root.join("caf\u{e9}"), CANARY).unwrap();
        let rules = [
            ("-read:1", ".env"),
            ("-read:2", "caf\u{e9}"),
            ("-write:3", ""),
            ("+write:4", "out"),
            ("-write:5", "out/kept"),
            ("-write:6", "out/lin\u{e9}"),
            ("+write:7", "\u{e9}t\u{e9}"),
        ];
        let mut guest = guest_with_rules(root, &rules);
        for name in [".env", ".ENV", "caf\u{e9}", "cafe\u{301}", "CAFE\u{301}"] {
            assert_eq!(guest.read_file(name), Err(EACCES), "{name}");
        }
        assert_eq!(guest.read_file("hello.txt").unwrap(), INSIDE);
        // A rule that allows a path allows it in another case, and by another
        // form of the same letters.
        assert_eq!(guest.mkdir(1, b"other"), Err(EACCES));
        assert_eq!(guest.mkdir(1, "ou\u{200c}t".as_bytes()), Err(EACCES));
        guest.mkdir(1, "e\u{301}Te\u{301}".as_bytes()).unwrap();
        let out = guest.mkdir(1, b"OUT").unwrap();
        for name in ["kept", "KEPT", "\u{212a}ept", "LINE\u{301}"] {
            let made = guest.create(out, name.as_bytes(), 0);
            assert_eq!(made, Err(EACCES), "{name}");
        }
        assert!(guest.create(out, b"made", 0).is_ok());
    }

    #[test]
    fn a_mac_serves_ro_and_rw_shares_alone() {
        let tree = Tree::new("mac-modes");
        let open = || OwnedFd::from(File::open(tree.root.join("dir")).unwrap());
        let names = share::Names::new(Vec::new(), open()).unwrap();
        for mode in [
            Mode::CopyOnWrite(open()),
            Mode::State,
            Mode::Overlay(c"work".to_owned()),
            Mode::Names(names),
        ] {
            let what = format!("{mode:?}");
            let error = Server::new(vec![Root::new(open(), mode)]).err().unwrap();
            assert_eq!(
                error.to_string(),
                "the share server doesn't run on macOS yet",
                "{what}"
            );
        }
    }

    #[test]
    fn a_mac_starts_no_server() {
        let tree = Tree::new("mac-start");
        let root = File::open(&tree.root).unwrap();
        // It would leave a file behind if it ran.
        let program = tree.base.join("program");
        let ran = tree.base.join("ran");
        fs::write(&program, format!("#!/bin/sh\n: > '{}'\n", ran.display())).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        for mode in [Mode::ReadOnly, Mode::ReadWrite] {
            let roots = [Root::new(root.as_fd(), mode)];
            let started = share::start(&program, &roots, &[], None, std::io::stderr().as_fd());
            let error = started.err().unwrap();
            assert_eq!(
                error.to_string(),
                "the share server doesn't run on macOS yet"
            );
        }
        assert!(!ran.exists());
    }
}
