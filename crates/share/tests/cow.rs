//! A copy-on-write share, against the device's own relay in this process:
//! what the agent changes lands in the share's pending directory, and your
//! files stay as they were.

#![cfg(target_os = "linux")]

mod guest;

use guest::*;
use share::records::Words;
use share::{Mode, Root, Server};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// A tree to share, and a place beside it for the pending directory.
fn pending(tree: &Tree) -> PathBuf {
    tree.base.join("pending")
}

/// Every file beneath `dir`, with its path from `dir`.
fn walk(dir: &Path) -> Vec<(String, fs::Metadata)> {
    let mut found = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(next) = todo.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                todo.push(path.clone());
            }
            let name = path.strip_prefix(dir).unwrap().to_str().unwrap().to_owned();
            found.push((name, meta));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

// spec(SHARE): | copy-on-write (default) | Allowed; kept on your host as the run's pending changes | Unchanged until `ap apply` |
#[test]
fn the_agent_s_writes_land_in_pending_and_your_files_stay() {
    let tree = Tree::new("cow-writes");
    let before = walk(&tree.root);
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);

    let (file, handle) = guest.create(1, b"new.txt", 0).unwrap();
    assert_eq!(guest.write(handle, 0, b"from the agent"), Ok(14));
    guest.release(handle);
    guest.overwrite("hello.txt", b"changed").unwrap();
    let hello = guest.walk("hello.txt").unwrap();
    let handle = guest.open(hello, O_WRONLY | O_APPEND).unwrap();
    guest.write(handle, 0, b", appended").unwrap();
    guest.release(handle);
    assert_eq!(guest.setattr(file, FATTR_SIZE, 4, 0), 0);
    let nested = guest.walk("dir/nested.txt").unwrap();
    assert_eq!(guest.setattr(nested, FATTR_MODE, 0, 0o600), 0);
    assert_eq!(guest.setattr(nested, FATTR_MTIME, 0, 0), 0);
    let made = guest.mkdir(1, b"made").unwrap();
    guest.symlink(made, b"link", b"../new.txt").unwrap();
    assert_eq!(guest.remove(UNLINK, 1, b"link"), 0);
    let dir = guest.walk("dir").unwrap();
    assert_eq!(guest.remove(UNLINK, dir, b"nested.txt"), 0);
    assert_eq!(guest.remove(RMDIR, 1, b"dir"), 0);

    // The agent sees what it did.
    assert_eq!(guest.read_file("new.txt").unwrap(), b"from");
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"changed, appended");
    assert_eq!(guest.lookup(1, b"dir"), Err(ENOENT));
    assert_eq!(guest.lookup(1, b"link"), Err(ENOENT));
    let names = guest.list(1);
    let expected = [
        ".",
        "..",
        "absolute",
        "dirlink",
        "escape",
        "hello.txt",
        "made",
        "new.txt",
    ];
    assert_eq!(names, expected.into_iter().map(String::from).collect());
    assert_eq!(
        guest.list(made),
        [".", "..", "link"].into_iter().map(String::from).collect()
    );

    // Your files are as they were, and the agent's are pending.
    drop(guest);
    let after = walk(&tree.root);
    let names = |list: &[(String, fs::Metadata)]| {
        list.iter()
            .map(|(name, meta)| (name.clone(), meta.mode(), meta.len(), meta.mtime()))
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&after), names(&before));
    assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), INSIDE);
    assert_eq!(
        fs::read(tree.root.join("dir/nested.txt")).unwrap(),
        b"nested"
    );
    assert_eq!(fs::read(pending.join("tree/new.txt")).unwrap(), b"from");
    assert_eq!(
        fs::read(pending.join("tree/hello.txt")).unwrap(),
        b"changed, appended"
    );
    assert_eq!(fs::read(&tree.secret).unwrap(), CANARY);
}

// spec(SHARE): Files the agent has not written show your changes live.
#[test]
fn files_the_agent_has_not_written_show_your_changes_live() {
    let tree = Tree::new("cow-live");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    guest.overwrite("dir/nested.txt", b"the agent's").unwrap();

    fs::write(tree.root.join("hello.txt"), b"yours, changed").unwrap();
    fs::write(tree.root.join("dir/added.txt"), b"yours, added").unwrap();
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"yours, changed");
    assert_eq!(guest.read_file("dir/added.txt").unwrap(), b"yours, added");
    let dir = guest.walk("dir").unwrap();
    assert!(guest.list(dir).contains("added.txt"));
    // A file the agent wrote keeps the agent's copy.
    fs::write(tree.root.join("dir/nested.txt"), b"yours again").unwrap();
    assert_eq!(guest.read_file("dir/nested.txt").unwrap(), b"the agent's");
    // A file you remove goes, unless the agent wrote it.
    fs::remove_file(tree.root.join("hello.txt")).unwrap();
    fs::remove_file(tree.root.join("dir/nested.txt")).unwrap();
    assert_eq!(guest.lookup(1, b"hello.txt"), Err(ENOENT));
    assert_eq!(guest.read_file("dir/nested.txt").unwrap(), b"the agent's");
}

// The file is live until the agent writes it. A `.git` directory beside it
// isn't captured, and the records name the file alone.
#[test]
fn a_shared_file_s_changes_land_in_pending_and_your_file_stays() {
    let tree = Tree::new("cow-file");
    fs::create_dir(tree.root.join(".git")).unwrap();
    let before = walk(&tree.root);
    let pending = pending(&tree);
    let path = tree.root.join("hello.txt");
    let mut guest = Guest::cow_file(&tree.root, "hello.txt", &pending);
    assert_eq!(guest.read_file("hello.txt").unwrap(), INSIDE);
    fs::write(&path, b"yours, changed").unwrap();
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"yours, changed");

    // A reader and its lock move to the agent's copy, as in a directory.
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    assert_eq!(guest.lock(SETLK, reader, 7, F_RDLCK, 0).0, 0);
    guest.overwrite("hello.txt", b"the agent's").unwrap();
    assert_eq!(guest.setattr(hello, FATTR_MODE, 0, 0o600), 0);
    assert_eq!(guest.setattr(hello, FATTR_MTIME, 0, 0), 0);
    assert_eq!(
        guest.read(READ, reader, 0, 64),
        (0, b"the agent's".to_vec())
    );
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"the agent's");
    assert_eq!(guest.lookup(1, b".git"), Err(ENOENT));
    drop(guest);

    assert_eq!(fs::read(&path).unwrap(), b"yours, changed");
    let names = |list: Vec<(String, fs::Metadata)>| {
        list.into_iter()
            .map(|(name, meta)| (name, meta.mode()))
            .collect::<Vec<_>>()
    };
    assert_eq!(names(walk(&tree.root)), names(before));
    let kept: Vec<_> = walk(&pending).into_iter().map(|(name, _)| name).collect();
    assert_eq!(kept, ["records", "tree", "tree/hello.txt"]);
    assert_eq!(
        fs::read(pending.join("tree/hello.txt")).unwrap(),
        b"the agent's"
    );
    assert_eq!(base(&pending, "hello.txt"), state_of(&path));
}

// spec(SHARE): If a program on your host replaces a file that you share by itself, instead of changing it, as some editors do when they save, opening it in the agent fails with a `Stale file handle` error until the next run.
// spec(SHARE): In a copy-on-write share, when you replace a file that the agent has open for reading, the agent keeps reading the file it opened, and its locks stay on that file.
// spec(SHARE): In a copy-on-write share, `stat` on a shared file that you replaced, and the agent hasn't written, still describes the file the run started with.
#[test]
fn a_shared_file_you_replaced_is_stale_until_the_next_run() {
    let tree = Tree::new("cow-file-replaced");
    let mut guest = Guest::cow_file(&tree.root, "hello.txt", &pending(&tree));
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    // You keep the file it opened under another name, and replace it.
    let (path, opened) = (tree.root.join("hello.txt"), tree.base.join("opened"));
    fs::rename(&path, &opened).unwrap();
    fs::write(&path, b"replaced").unwrap();
    for flags in [0, O_WRONLY, O_RDWR] {
        assert_eq!(guest.open(hello, flags), Err(ESTALE), "{flags}");
    }
    assert_eq!(guest.lookup(1, b"hello.txt"), Err(ESTALE));
    assert_eq!(guest.setattr(hello, FATTR_SIZE, 0, 0), ESTALE);
    // What was open still shows, reads, and locks the file it opened, and
    // nothing is pending. A `stat` or an `fstat` names no handle.
    assert_eq!(guest.size(hello, None), Ok(INSIDE.len() as u64));
    assert_eq!(guest.read(READ, reader, 0, 64), (0, INSIDE.to_vec()));
    assert_eq!(guest.lock(SETLK, reader, 7, F_RDLCK, 0).0, 0);
    assert!(host_locked(&opened, libc::F_WRLCK as i16));
    assert!(!host_locked(&path, libc::F_WRLCK as i16));
    drop(guest);
    assert!(records(&pending(&tree)).is_empty());

    let mut guest = Guest::cow_file(&tree.root, "hello.txt", &tree.base.join("next"));
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"replaced");
}

// spec(SHARE): In a copy-on-write share, once the agent has written a shared file, it keeps its own copy, even if a program on your host replaces or removes yours.
#[test]
fn a_shared_file_the_agent_wrote_stays_its_own_when_you_replace_or_remove_yours() {
    let tree = Tree::new("cow-file-kept");
    let mut guest = Guest::cow_file(&tree.root, "hello.txt", &pending(&tree));
    guest.overwrite("hello.txt", b"the agent's").unwrap();
    fs::write(tree.base.join("new"), b"replaced").unwrap();
    fs::rename(tree.base.join("new"), tree.root.join("hello.txt")).unwrap();
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"the agent's");
    guest.overwrite("hello.txt", b"the agent's, again").unwrap();
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"the agent's, again");
    fs::remove_file(tree.root.join("hello.txt")).unwrap();
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"the agent's, again");
}

// spec(SHARE): **Bringing changes back.** Unapplied copy-on-write changes are kept per run, and they survive the end of the run until you apply or discard them.
// spec(SHARE): The next run starts from your current files, not from earlier unapplied changes.
#[test]
fn changes_survive_the_run_and_the_next_run_starts_from_your_files() {
    let tree = Tree::new("cow-runs");
    let first = tree.base.join("first");
    let mut guest = Guest::cow(&tree.root, &first);
    guest.overwrite("hello.txt", b"from the first run").unwrap();
    drop(guest);
    // The server is gone, and what it kept is still there.
    assert_eq!(
        fs::read(first.join("tree/hello.txt")).unwrap(),
        b"from the first run"
    );
    assert!(has(&records(&first), r#"FILE "hello.txt" "#));

    let mut guest = Guest::cow(&tree.root, &tree.base.join("second"));
    assert_eq!(guest.read_file("hello.txt").unwrap(), INSIDE);
    drop(guest);
    // A run never takes over another run's pending directory.
    let root = OwnedFd::from(File::open(&tree.root).unwrap());
    let reused = OwnedFd::from(File::open(&first).unwrap());
    assert!(Server::new(vec![Root::new(root, Mode::CopyOnWrite(reused))]).is_err());
}

#[test]
fn each_kind_of_change_is_stored_as_itself_or_as_a_record() {
    let tree = Tree::new("cow-kinds");
    fs::write(tree.root.join("run.sh"), b"#!/bin/sh\n").unwrap();
    fs::set_permissions(tree.root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);

    let (_, handle) = guest.create(1, b"file", 0).unwrap();
    guest.write(handle, 0, b"regular").unwrap();
    guest.release(handle);
    let made = guest.mkdir(1, b"made").unwrap();
    guest.symlink(made, b"link", b"../outside/secret").unwrap();
    assert!(guest.mknod(made, b"fifo", S_IFIFO | 0o644, 0).is_ok());
    assert!(guest.mknod(made, b"socket", S_IFSOCK | 0o644, 0).is_ok());
    // `/dev/null`: major 1, minor 3.
    assert!(
        guest
            .mknod(made, b"null", S_IFCHR | 0o666, (1 << 8) | 3)
            .is_ok()
    );
    let script = guest.walk("run.sh").unwrap();
    assert_eq!(guest.setattr(script, FATTR_MODE, 0, 0o700), 0);
    assert_eq!(guest.remove(UNLINK, 1, b"hello.txt"), 0);

    // The guest sees each kind as what the agent made.
    assert_eq!(kind(guest.mode("made/link").unwrap()), S_IFLNK);
    let link = guest.walk("made/link").unwrap();
    assert_eq!(
        guest.call(READLINK, link, &[]),
        (0, b"../outside/secret".to_vec())
    );
    assert_eq!(kind(guest.mode("made/fifo").unwrap()), S_IFIFO);
    assert_eq!(kind(guest.mode("made/socket").unwrap()), S_IFSOCK);
    assert_eq!(guest.mode("made/null").unwrap(), S_IFCHR | 0o666);
    assert_eq!(guest.mode("run.sh").unwrap(), S_IFREG | 0o700);
    assert_eq!(guest.mode("file").unwrap(), S_IFREG | 0o644);
    assert_eq!(guest.mode("made").unwrap(), S_IFDIR | 0o755);
    drop(guest);

    // In the pending directory, only regular files and directories, each
    // readable only by you: no symlink, and no device.
    let kept = walk(&pending);
    for (name, meta) in &kept {
        let mode = meta.mode() & 0o7777;
        match meta.is_dir() {
            true => assert_eq!(mode, 0o700, "{name}"),
            false => {
                assert!(meta.is_file(), "{name}");
                assert_eq!(mode, 0o600, "{name}");
            }
        }
    }
    let names: Vec<_> = kept.iter().map(|(name, _)| name.as_str()).collect();
    assert!(names.contains(&"tree/file"), "{names:?}");
    assert!(names.contains(&"tree/made"), "{names:?}");
    assert!(names.contains(&"tree/run.sh"), "{names:?}");
    assert!(!names.contains(&"tree/hello.txt"), "{names:?}");
    assert_eq!(fs::read(pending.join("tree/file")).unwrap(), b"regular");
    // Symlinks, modes, special files, and deletions are records.
    let records = records(&pending);
    for line in [
        r#"FILE "file" 644"#,
        r#"DIR "made" 755"#,
        r#"SYMLINK "made/link" "../outside/secret""#,
        r#"FIFO "made/fifo" 644"#,
        r#"SOCKET "made/socket" 644"#,
        r#"CHAR "made/null" 666 1 3"#,
        r#"FILE "run.sh" 755"#,
        r#"FILE "run.sh" 700"#,
        r#"DELETE "hello.txt""#,
    ] {
        assert!(records.contains(&line.to_owned()), "{line}: {records:#?}");
    }
    let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o7777;
    assert_eq!(mode(&tree.root.join("run.sh")), 0o755);
    assert_eq!(mode(&pending.join("records")), 0o600);
}

#[test]
fn a_name_that_needs_it_is_escaped_in_a_record() {
    let tree = Tree::new("cow-names");
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    for name in [
        &b"a \"quoted\" \\ name"[..],
        b"line\nbreak",
        b"\xff\xfe",
        "é".as_bytes(),
    ] {
        let (_, handle) = guest.create(1, name, 0).unwrap();
        guest.release(handle);
    }
    drop(guest);
    let records = records(&pending);
    for line in [
        r#"FILE "a \"quoted\" \\ name" 644"#,
        r#"FILE "line\x0abreak" 644"#,
        r#"FILE "\xff\xfe" 644"#,
        "FILE \"é\" 644",
    ] {
        assert!(records.contains(&line.to_owned()), "{line}: {records:#?}");
    }
}

/// Whether a record starts with `start`.
fn has(records: &[String], start: &str) -> bool {
    records.iter().any(|line| line.starts_with(start))
}

/// The state a `BASE` record keeps of your file: its inode, size,
/// modification time, and change time, or `none`.
fn base(pending: &Path, path: &str) -> String {
    let prefix = format!("BASE \"{path}\" ");
    let lines: Vec<_> = records(pending)
        .into_iter()
        .filter_map(|line| line.strip_prefix(&prefix).map(String::from))
        .collect();
    assert_eq!(lines.len(), 1, "{path}: {lines:?}");
    lines[0].clone()
}

fn state_of(path: &Path) -> String {
    let meta = fs::symlink_metadata(path).unwrap();
    format!(
        "{} {} {}.{:09} {}.{:09}",
        meta.ino(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec()
    )
}

#[test]
fn the_record_of_your_file_tells_a_later_change_apart() {
    let tree = Tree::new("cow-base");
    let pending = pending(&tree);
    let path = tree.root.join("hello.txt");
    let mut guest = Guest::cow(&tree.root, &pending);
    guest.overwrite("hello.txt", b"agent").unwrap();
    // Only the first write records it.
    guest.overwrite("hello.txt", b"agent, again").unwrap();
    let (_, handle) = guest.create(1, b"new.txt", 0).unwrap();
    guest.release(handle);
    let dir = guest.walk("dir").unwrap();
    assert_eq!(guest.remove(UNLINK, dir, b"nested.txt"), 0);
    drop(guest);

    assert_eq!(base(&pending, "hello.txt"), state_of(&path));
    assert_eq!(base(&pending, "new.txt"), "none");
    assert_eq!(
        base(&pending, "dir/nested.txt"),
        state_of(&tree.root.join("dir/nested.txt"))
    );
    // A change of the same length, even one that puts the time back, still
    // differs from the record.
    let times = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, b"INSIDE THE SHARE").unwrap();
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(times)
        .unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), INSIDE.len() as u64);
    assert_ne!(base(&pending, "hello.txt"), state_of(&path));
}

// spec(SHARE): File locks pass through to the host.
#[test]
fn a_lock_on_a_file_the_agent_wrote_is_taken_on_its_pending_copy() {
    let tree = Tree::new("cow-locks");
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    // A file the agent hasn't written locks your file.
    let nested = guest.walk("dir/nested.txt").unwrap();
    let handle = guest.open(nested, 0).unwrap();
    assert_eq!(guest.lock(SETLK, handle, 7, F_RDLCK, 0).0, 0);
    assert!(host_locked(
        &tree.root.join("dir/nested.txt"),
        libc::F_WRLCK as i16
    ));
    guest.release(handle);

    let hello = guest.walk("hello.txt").unwrap();
    let handle = guest.open(hello, O_RDWR).unwrap();
    assert_eq!(guest.lock(SETLK, handle, 7, F_WRLCK, 0).0, 0);
    let copy = pending.join("tree/hello.txt");
    assert!(host_locked(&copy, libc::F_RDLCK as i16));
    assert!(!host_locked(
        &tree.root.join("hello.txt"),
        libc::F_RDLCK as i16
    ));
    assert_eq!(guest.lock(SETLK, handle, 8, F_WRLCK, LK_FLOCK).0, 0);
    let held = File::open(&copy).unwrap();
    // SAFETY: flock takes no pointer.
    let free = unsafe {
        libc::flock(
            std::os::fd::AsRawFd::as_raw_fd(&held),
            libc::LOCK_SH | libc::LOCK_NB,
        )
    };
    assert_eq!(free, -1);
}

// spec(SHARE): In a copy-on-write share, renaming a directory that holds your files, or making a hard link, fails with an `Invalid cross-device link` error, as it does in overlayfs, so tools copy instead.
#[test]
fn a_rename_moves_the_agent_s_copy_and_leaves_yours() {
    let tree = Tree::new("cow-rename");
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    let dir = guest.walk("dir").unwrap();
    assert_eq!(guest.rename(1, b"hello.txt", dir, b"moved.txt", 0), 0);
    assert_eq!(guest.lookup(1, b"hello.txt"), Err(ENOENT));
    assert_eq!(guest.read_file("dir/moved.txt").unwrap(), INSIDE);
    assert_eq!(
        guest.rename(dir, b"moved.txt", dir, b"nested.txt", RENAME_NOREPLACE),
        EEXIST
    );
    // A directory that holds your files can't move, as in overlayfs, so a
    // tool copies it instead.
    assert_eq!(guest.rename(1, b"dir", 1, b"elsewhere", 0), EXDEV);
    // One the agent made moves with everything in it.
    let made = guest.mkdir(1, b"made").unwrap();
    let inner = guest.mkdir(made, b"inner").unwrap();
    let (_, handle) = guest.create(inner, b"deep.txt", 0).unwrap();
    guest.write(handle, 0, b"deep").unwrap();
    guest.release(handle);
    assert_eq!(guest.rename(1, b"made", dir, b"landed", 0), 0);
    assert_eq!(
        guest.read_file("dir/landed/inner/deep.txt").unwrap(),
        b"deep"
    );
    assert_eq!(guest.lookup(1, b"made"), Err(ENOENT));
    // The nodes the guest holds follow the move.
    assert_eq!(guest.lookup(inner, b"deep.txt").map(|_| ()), Ok(()));
    // A hard link would need your file on both sides, so it isn't made.
    let hello = guest.walk("dir/moved.txt").unwrap();
    assert_eq!(guest.link(hello, 1, b"twin"), Err(EXDEV));
    // A directory with something in it can't be removed, or replaced.
    assert_eq!(guest.remove(RMDIR, 1, b"dir"), ENOTEMPTY);
    let empty = guest.mkdir(1, b"empty").unwrap();
    assert_eq!(guest.rename(1, b"empty", 1, b"dir", 0), ENOTEMPTY);
    let _ = empty;
    drop(guest);

    assert_eq!(fs::read(tree.root.join("hello.txt")).unwrap(), INSIDE);
    assert!(!tree.root.join("dir/moved.txt").exists());
    assert!(!tree.root.join("dir/landed").exists());
    let records = records(&pending);
    for line in [
        r#"DELETE "hello.txt""#,
        r#"FILE "dir/moved.txt" "#,
        r#"DIR "dir/landed" 755"#,
        r#"DIR "dir/landed/inner" 755"#,
        r#"FILE "dir/landed/inner/deep.txt" 644"#,
        r#"DELETE "made""#,
    ] {
        assert!(has(&records, line), "{line}: {records:#?}");
    }
    assert_eq!(
        fs::read(pending.join("tree/dir/landed/inner/deep.txt")).unwrap(),
        b"deep"
    );
}

#[test]
fn a_directory_made_again_hides_what_you_had_in_it() {
    let tree = Tree::new("cow-opaque");
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    let dir = guest.walk("dir").unwrap();
    assert_eq!(guest.remove(UNLINK, dir, b"nested.txt"), 0);
    assert_eq!(guest.remove(RMDIR, 1, b"dir"), 0);
    let dir = guest.mkdir(1, b"dir").unwrap();
    assert_eq!(
        guest.list(dir),
        [".", ".."].into_iter().map(String::from).collect()
    );
    // Even a file you add there now stays out of it.
    fs::write(tree.root.join("dir/added.txt"), b"yours").unwrap();
    assert_eq!(guest.lookup(dir, b"added.txt"), Err(ENOENT));
    assert_eq!(guest.lookup(dir, b"nested.txt"), Err(ENOENT));
    drop(guest);
    let records = records(&pending);
    assert!(records.contains(&r#"DIR "dir" 755 opaque"#.to_owned()));
    assert_eq!(
        fs::read(tree.root.join("dir/nested.txt")).unwrap(),
        b"nested"
    );
}

#[test]
fn a_write_never_reaches_outside_a_copy_on_write_share() {
    let tree = Tree::new("cow-escape");
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    let escape = guest.walk("escape").unwrap();
    assert_eq!(guest.open(escape, O_WRONLY), Err(EINVAL));
    let dirlink = guest.walk("dirlink").unwrap();
    assert_eq!(guest.create(dirlink, b"planted", 0), Err(ENOTDIR));
    assert_eq!(guest.mkdir(dirlink, b"planted"), Err(ENOTDIR));
    for name in [&b"../planted"[..], b"/tmp/planted", b"a/b", b"..", b"."] {
        assert!(guest.create(1, name, 0).is_err(), "{name:?}");
        assert!(guest.mkdir(1, name).is_err(), "{name:?}");
        assert_ne!(guest.rename(1, b"hello.txt", 1, name, 0), 0, "{name:?}");
    }
    // Changing a symlink changes the agent's copy of it, not its target.
    assert_eq!(guest.setattr(escape, FATTR_MTIME, 0, 0), 0);
    assert_eq!(guest.remove(UNLINK, 1, b"escape"), 0);
    drop(guest);
    assert_eq!(fs::read(&tree.secret).unwrap(), CANARY);
    assert!(
        fs::symlink_metadata(tree.root.join("escape"))
            .unwrap()
            .is_symlink()
    );
    let outside: Vec<_> = fs::read_dir(tree.base.join("outside")).unwrap().collect();
    assert_eq!(outside.len(), 1);
    assert!(!tree.base.join("planted").exists());
}

#[test]
fn a_copy_that_fails_leaves_nothing_behind() {
    let tree = Tree::new("cow-failed-copy");
    let path = tree.root.join("hello.txt");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let hello = guest.walk("hello.txt").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(guest.open(hello, O_RDWR), Err(EACCES));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(kind(guest.mode("hello.txt").unwrap()), S_IFREG);
    guest.overwrite("hello.txt", b"agent").unwrap();
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"agent");
}

#[test]
fn a_file_open_for_reading_reads_the_agent_s_copy_once_it_has_one() {
    let tree = Tree::new("cow-reader");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    guest.overwrite("hello.txt", b"agent").unwrap();
    assert_eq!(guest.read(READ, reader, 0, 64), (0, b"agent".to_vec()));
}

/// The modification time the guest sees of `node`.
fn mtime_of(guest: &mut Guest, node: u64) -> i64 {
    let (error, attr) = guest.call(GETATTR, node, &[0; 16]);
    assert_eq!(error, 0);
    i64::from_le_bytes(attr[16 + 32..16 + 40].try_into().unwrap())
}

#[test]
fn the_agent_s_copy_keeps_your_times_until_it_sets_its_own() {
    let tree = Tree::new("cow-times");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let nested = tree.root.join("dir/nested.txt");
    let yours = fs::metadata(&nested).unwrap().mtime();
    let node = guest.walk("dir/nested.txt").unwrap();
    // A mode change copies your file, with its times.
    assert_eq!(guest.setattr(node, FATTR_MODE, 0, 0o600), 0);
    assert_eq!(mtime_of(&mut guest, node), yours);
    assert_eq!(guest.setattr(node, FATTR_MTIME, 0, 0), 0);
    assert_eq!(mtime_of(&mut guest, node), 0);
    // A file the agent removed takes them through its handle.
    let (file, handle) = guest.create(1, b"temp", 0).unwrap();
    assert_eq!(guest.remove(UNLINK, 1, b"temp"), 0);
    let mut body = (FATTR_MTIME | 64).to_le_bytes().to_vec();
    body.extend([0; 4]);
    body.extend(handle.to_le_bytes());
    body.resize(88, 0);
    let (error, attr) = guest.call(SETATTR, file, &body);
    assert_eq!(error, 0);
    assert_eq!(
        i64::from_le_bytes(attr[16 + 32..16 + 40].try_into().unwrap()),
        0
    );
    assert_eq!(fs::metadata(&nested).unwrap().mtime(), yours);
}

#[test]
fn a_file_the_agent_removed_still_changes_through_its_handle() {
    let tree = Tree::new("cow-removed-open");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let (file, handle) = guest.create(1, b"temp", 0).unwrap();
    guest.write(handle, 0, b"temporary").unwrap();
    assert_eq!(guest.remove(UNLINK, 1, b"temp"), 0);
    // `FATTR_SIZE | FATTR_FH`, to 4 bytes, through the handle.
    let mut body = (FATTR_SIZE | 64).to_le_bytes().to_vec();
    body.extend([0; 4]);
    body.extend(handle.to_le_bytes());
    body.extend(4u64.to_le_bytes());
    body.resize(88, 0);
    assert_eq!(guest.call(SETATTR, file, &body).0, 0);
    assert_eq!(guest.read(READ, handle, 0, 64), (0, b"temp".to_vec()));
    let mut body = (FATTR_MODE | 64).to_le_bytes().to_vec();
    body.extend([0; 4]);
    body.extend(handle.to_le_bytes());
    body.resize(68, 0);
    body.extend(0o600u32.to_le_bytes());
    body.resize(88, 0);
    let (error, attr) = guest.call(SETATTR, file, &body);
    assert_eq!(error, 0);
    let mode = u32::from_le_bytes(attr[16 + 60..16 + 64].try_into().unwrap());
    assert_eq!(mode, S_IFREG | 0o600);
    // Your file, open for reading, never changes through a handle.
    let dir = guest.walk("dir").unwrap();
    let nested = guest.walk("dir/nested.txt").unwrap();
    let reader = guest.open(nested, 0).unwrap();
    assert_eq!(guest.remove(UNLINK, dir, b"nested.txt"), 0);
    let mut body = (FATTR_SIZE | FATTR_MTIME | 64).to_le_bytes().to_vec();
    body.extend([0; 4]);
    body.extend(reader.to_le_bytes());
    body.resize(88, 0);
    assert_ne!(guest.call(SETATTR, nested, &body).0, 0);
    assert_eq!(
        fs::read(tree.root.join("dir/nested.txt")).unwrap(),
        b"nested"
    );
}

#[test]
fn a_lock_moves_to_the_agent_s_copy_once_it_has_one() {
    let tree = Tree::new("cow-lock-moves");
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    assert_eq!(guest.lock(GETLK, reader, 7, F_WRLCK, 0).0, 0);
    let writer = guest.open(hello, O_RDWR).unwrap();
    assert_eq!(guest.lock(SETLK, writer, 7, F_WRLCK, 0).0, 0);
    assert!(host_locked(
        &pending.join("tree/hello.txt"),
        libc::F_RDLCK as i16
    ));
}

#[test]
fn a_directory_you_removed_is_recorded_before_the_agent_changes_it() {
    let tree = Tree::new("cow-orphan");
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    guest.overwrite("dir/nested.txt", b"agent").unwrap();
    fs::remove_dir_all(tree.root.join("dir")).unwrap();
    let dir = guest.walk("dir").unwrap();
    assert_eq!(guest.setattr(dir, FATTR_MODE, 0, 0o700), 0);
    drop(guest);
    assert_eq!(base(&pending, "dir"), "none");
}

#[test]
fn a_rename_over_a_directory_records_what_it_replaced() {
    let tree = Tree::new("cow-replaced");
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    let target = guest.mkdir(1, b"target").unwrap();
    let (_, handle) = guest.create(target, b"ghost", 0).unwrap();
    guest.release(handle);
    assert_eq!(guest.remove(UNLINK, target, b"ghost"), 0);
    guest.mkdir(1, b"source").unwrap();
    assert_eq!(guest.rename(1, b"source", 1, b"target", 0), 0);
    // An exchange isn't a rename this share makes.
    guest.mkdir(1, b"other").unwrap();
    assert_eq!(
        guest.rename(1, b"other", 1, b"target", RENAME_EXCHANGE),
        EINVAL
    );
    drop(guest);
    // Read in order, the records leave nothing of the old directory.
    let records = records(&pending);
    let last = |line: &str| records.iter().rposition(|found| found == line).unwrap();
    let cleared = last(r#"DELETE "target""#);
    assert!(last(r#"DELETE "target/ghost""#) < cleared, "{records:#?}");
    assert!(cleared < last(r#"DIR "target" 755"#), "{records:#?}");
}

/// How many names the guest sees `node` have.
fn links_of(guest: &mut Guest, node: u64) -> u32 {
    let (error, attr) = guest.call(GETATTR, node, &[0; 16]);
    assert_eq!(error, 0);
    u32::from_le_bytes(attr[16 + 64..16 + 68].try_into().unwrap())
}

#[test]
fn every_handle_of_a_removed_file_sees_its_mode() {
    let tree = Tree::new("cow-handle-modes");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let (file, first) = guest.create(1, b"temp", 0).unwrap();
    let second = guest.open(file, O_RDWR).unwrap();
    assert_eq!(guest.setattr(file, FATTR_MODE, 0, 0o640), 0);
    assert_eq!(guest.remove(UNLINK, 1, b"temp"), 0);
    assert_eq!(mode_of(&mut guest, file), S_IFREG | 0o640);
    let mut body = (FATTR_MODE | 64).to_le_bytes().to_vec();
    body.extend([0; 4]);
    body.extend(first.to_le_bytes());
    body.resize(68, 0);
    body.extend(0o600u32.to_le_bytes());
    body.resize(88, 0);
    assert_eq!(guest.call(SETATTR, file, &body).0, 0);
    for handle in [first, second] {
        assert_eq!(mode_of(&mut guest, file), S_IFREG | 0o600);
        guest.release(handle);
    }
}

#[test]
fn a_lock_held_on_your_file_holds_after_the_agent_writes_it() {
    let tree = Tree::new("cow-lock-held");
    let path = tree.root.join("hello.txt");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let _quiet = no_server_starts();
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    assert_eq!(guest.lock(SETLK, reader, 7, F_RDLCK, 0).0, 0);
    assert_eq!(guest.lock(SETLK, reader, 8, F_RDLCK, LK_FLOCK).0, 0);
    guest.overwrite("hello.txt", b"agent").unwrap();
    assert!(host_locked(&path, libc::F_WRLCK as i16));
    let host = File::open(&path).unwrap();
    // SAFETY: flock takes no pointer.
    let taken = unsafe {
        libc::flock(
            std::os::fd::AsRawFd::as_raw_fd(&host),
            libc::LOCK_EX | libc::LOCK_NB,
        )
    };
    assert_eq!(taken, -1);
    // Closing the file lets them go.
    assert_eq!(guest.flush(hello, reader, 7), 0);
    guest.release(reader);
    assert!(!host_locked(&path, libc::F_WRLCK as i16));
}

#[test]
fn a_lock_held_across_the_agent_s_first_write_stands_against_its_copy() {
    let tree = Tree::new("cow-lock-across");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let _quiet = no_server_starts();
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    assert_eq!(guest.lock(SETLK, reader, 7, F_RDLCK, 0).0, 0);
    assert_eq!(guest.lock(SETLK, reader, 7, F_RDLCK, LK_FLOCK).0, 0);
    let writer = guest.open(hello, O_RDWR).unwrap();
    assert_eq!(guest.write(writer, 0, b"agent"), Ok(5));
    assert_eq!(guest.lock(SETLK, writer, 8, F_WRLCK, 0).0, EAGAIN);
    assert_eq!(guest.lock(SETLK, writer, 8, F_WRLCK, LK_FLOCK).0, EAGAIN);
    // The agent's copy holds no more than the agent locked.
    assert_eq!(guest.lock(SETLK, writer, 8, F_RDLCK, 0).0, 0);
    assert_eq!(guest.lock(SETLK, writer, 8, F_RDLCK, LK_FLOCK).0, 0);
    assert_eq!(guest.lock(SETLK, writer, 8, F_UNLCK, 0).0, 0);
    assert_eq!(guest.lock(SETLK, writer, 8, F_UNLCK, LK_FLOCK).0, 0);
    // Closing the file lets them go there too.
    assert_eq!(guest.flush(hello, reader, 7), 0);
    guest.release(reader);
    assert_eq!(guest.lock(SETLK, writer, 8, F_WRLCK, 0).0, 0);
    assert_eq!(guest.lock(SETLK, writer, 8, F_WRLCK, LK_FLOCK).0, 0);
}

#[test]
fn a_flock_lost_to_a_failed_change_is_not_taken_on_the_agent_s_copy() {
    let tree = Tree::new("cow-flock-lost");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let hello = guest.walk("hello.txt").unwrap();
    let first = guest.open(hello, 0).unwrap();
    let second = guest.open(hello, 0).unwrap();
    assert_eq!(guest.lock(SETLK, first, 7, F_RDLCK, LK_FLOCK).0, 0);
    assert_eq!(guest.lock(SETLK, second, 8, F_RDLCK, LK_FLOCK).0, 0);
    // A change that fails lets the shared lock go, as in Linux.
    assert_eq!(guest.lock(SETLK, first, 7, F_WRLCK, LK_FLOCK).0, EAGAIN);
    assert_eq!(guest.lock(SETLK, second, 8, F_WRLCK, LK_FLOCK).0, 0);
    guest.overwrite("hello.txt", b"agent").unwrap();
    assert_eq!(guest.lock(SETLK, first, 7, F_RDLCK, LK_FLOCK).0, EAGAIN);
}

#[test]
fn a_copy_that_fails_to_move_what_the_guest_holds_leaves_nothing_half_moved() {
    let tree = Tree::new("cow-failed-move");
    let pending = pending(&tree);
    let root = cow_root(&tree.root, &pending);
    let mut guest = Guest::made(move || {
        // The second file the move opens fails, as with `EMFILE`.
        let mut opens = 0;
        share::when_a_copy_moves(Some(Box::new(move || {
            opens += 1;
            match opens {
                2 => Err(libc::EMFILE),
                _ => Ok(()),
            }
        })));
        Server::new(vec![root]).unwrap()
    });
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    assert_eq!(guest.lock(SETLK, reader, 7, F_RDLCK, 0).0, 0);
    assert_eq!(guest.lock(SETLK, reader, 7, F_RDLCK, LK_FLOCK).0, 0);
    assert_eq!(guest.open(hello, O_RDWR), Err(libc::EMFILE));
    assert!(!pending.join("tree/hello.txt").exists());
    // The next write makes the copy, and moves the reader and its locks.
    let writer = guest.open(hello, O_RDWR).unwrap();
    assert_eq!(guest.write(writer, 0, b"agent"), Ok(5));
    assert_eq!(guest.read(READ, reader, 0, 5), (0, b"agent".to_vec()));
    assert_eq!(guest.lock(SETLK, writer, 8, F_WRLCK, 0).0, EAGAIN);
    assert_eq!(guest.lock(SETLK, writer, 8, F_WRLCK, LK_FLOCK).0, EAGAIN);
}

#[test]
fn a_reader_of_a_file_you_replaced_with_a_symlink_reads_the_file_it_opened() {
    let tree = Tree::new("cow-reader-symlink");
    let path = tree.root.join("hello.txt");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("dir/nested.txt", &path).unwrap();
    // An open that raced the replacement looks the name up again, and a lock
    // is taken on the file it opened.
    for flags in [0, O_RDWR] {
        assert_eq!(guest.open(hello, flags), Err(ESTALE), "{flags}");
    }
    assert_eq!(guest.lock(SETLK, reader, 7, F_RDLCK, 0).0, 0);
    // Renaming it makes the agent's copy, a symlink. The guest's kernel looks
    // a name up before it renames it.
    guest.walk("hello.txt").unwrap();
    assert_eq!(guest.rename(1, b"hello.txt", 1, b"moved", 0), 0);
    let read = guest.read(READ, reader, 0, 64);
    assert_eq!(read, (0, INSIDE.to_vec()));
}

#[test]
fn an_open_for_writing_fails_when_you_replace_the_file_with_a_symlink_as_it_copies() {
    let tree = Tree::new("cow-write-symlink");
    let pending = pending(&tree);
    let root = cow_root(&tree.root, &pending);
    let path = tree.root.join("hello.txt");
    let mut guest = Guest::made(move || {
        // You replace your file once the open has seen that it is one.
        share::when_a_write_opens(Some(Box::new(move || {
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink("dir/nested.txt", &path).unwrap();
        })));
        Server::new(vec![root]).unwrap()
    });
    let hello = guest.walk("hello.txt").unwrap();
    assert_eq!(guest.open(hello, O_RDWR), Err(EINVAL));
    // The agent's copy is your symlink, and its placeholder stays empty.
    assert_eq!(kind(guest.mode("hello.txt").unwrap()), S_IFLNK);
    assert_eq!(fs::read(pending.join("tree/hello.txt")).unwrap(), b"");
}

// spec(SHARE): In a copy-on-write share, when you replace a file that the agent has open for reading, the agent keeps reading the file it opened, and its locks stay on that file.
#[test]
fn a_reader_of_a_file_you_replaced_with_another_file_reads_the_file_it_opened() {
    let tree = Tree::new("cow-reader-replaced");
    let path = tree.root.join("hello.txt");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    assert_eq!(guest.lock(SETLK, reader, 7, F_RDLCK, 0).0, 0);
    // You keep the file it opened under another name.
    let opened = tree.root.join("hello.txt~");
    fs::rename(&path, &opened).unwrap();
    fs::write(&path, b"yours, again").unwrap();
    // A lock through the reader is taken on the file it opened.
    assert_eq!(guest.lock(SETLK, reader, 9, F_RDLCK, 0).0, 0);
    // Renaming it makes the agent's copy, of the file that replaced it, once
    // the guest looks its name up again, as its kernel does for `ESTALE`.
    assert_eq!(guest.rename(1, b"hello.txt", 1, b"moved", 0), ESTALE);
    guest.walk("hello.txt").unwrap();
    assert_eq!(guest.rename(1, b"hello.txt", 1, b"moved", 0), 0);
    let read = guest.read(READ, reader, 0, 64);
    assert_eq!(read, (0, INSIDE.to_vec()));
    // The lock stays on the file it was taken on.
    let moved = guest.walk("moved").unwrap();
    let writer = guest.open(moved, O_RDWR).unwrap();
    assert_eq!(guest.lock(SETLK, writer, 8, F_WRLCK, 0).0, 0);
    assert_eq!(guest.lock(SETLK, writer, 8, F_UNLCK, 0).0, 0);
    // Its owner's next lock through the agent's copy is taken there.
    assert_eq!(guest.lock(SETLK, writer, 7, F_WRLCK, 0).0, 0);
    assert_eq!(guest.lock(SETLK, writer, 8, F_WRLCK, 0).0, EAGAIN);
    assert!(host_locked(&opened, libc::F_WRLCK as i16));
    // The name it was opened by is gone.
    assert_eq!(guest.lock(SETLK, reader, 10, F_RDLCK, 0).0, ENOENT);
}

// spec(SHARE): In a copy-on-write share, when you remove a file that the agent has open for reading, the agent keeps reading the file it opened.
// spec(SHARE): In a copy-on-write share, `fstat` on a file that the agent has open for reading, and hasn't written, describes the file it opened, after you replace or remove that file.
// spec(SHARE): In a copy-on-write share, once you replace or remove a file that the agent has open for reading, and hasn't written, changing its mode or times through the open file fails.
#[test]
fn a_file_open_for_reading_is_the_one_it_opened_once_you_replace_or_remove_it() {
    let tree = Tree::new("cow-reader-describes");
    let pending = pending(&tree);
    let path = tree.root.join("hello.txt");
    let mut guest = Guest::cow(&tree.root, &pending);
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    let is_opened = |guest: &mut Guest| {
        let size = Ok(INSIDE.len() as u64);
        assert_eq!(guest.size(hello, Some(reader)), size);
        assert_eq!(guest.size(hello, None), size);
        assert_eq!(guest.read(READ, reader, 0, 64), (0, INSIDE.to_vec()));
        for change in [FATTR_MODE, FATTR_MTIME] {
            assert_ne!(guest.setattr(hello, change, 0, 0o600), 0);
        }
    };

    fs::remove_file(&path).unwrap();
    is_opened(&mut guest);
    assert_eq!(guest.lookup(1, b"hello.txt"), Err(ENOENT));
    is_opened(&mut guest);

    // An open that raced the replacement looks the name up again, as the
    // guest's kernel does for `ESTALE`.
    fs::write(&path, b"new").unwrap();
    is_opened(&mut guest);
    for flags in [0, O_RDWR] {
        assert_eq!(guest.open(hello, flags), Err(ESTALE), "{flags}");
    }
    let new = guest.walk("hello.txt").unwrap();
    assert_ne!(new, hello);
    assert_eq!(guest.size(new, None), Ok(3));
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"new");
    is_opened(&mut guest);
    assert!(records(&pending).is_empty());

    // The agent's own copy is of the new file, and the guest forgetting the
    // old one leaves the new one's node.
    guest.overwrite("hello.txt", b"the agent's").unwrap();
    is_opened(&mut guest);
    guest.release(reader);
    guest.call(FORGET, hello, &1u64.to_le_bytes());
    assert_eq!(guest.size(hello, None), Err(ESTALE));
    assert_eq!(guest.walk("hello.txt"), Ok(new));
    assert_eq!(guest.size(new, None), Ok(11));
}

// spec(SHARE): In a copy-on-write share, `fstat` on a file that the agent has open still describes that file, after the agent removes it or renames another over it.
#[test]
fn a_file_the_agent_has_open_is_still_described_once_it_removes_or_replaces_it() {
    let tree = Tree::new("cow-removed-describes");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    // One the agent made, one of yours that it changed, and one it only reads.
    let (made, first) = guest.create(1, b"made", 0).unwrap();
    guest.write(first, 0, b"temporary").unwrap();
    let changed = guest.walk("hello.txt").unwrap();
    let second = guest.open(changed, O_RDWR).unwrap();
    guest
        .write(second, 0, b"changed, and longer than before")
        .unwrap();
    let read = guest.walk("dir/nested.txt").unwrap();
    let third = guest.open(read, 0).unwrap();
    let dir = guest.walk("dir").unwrap();
    let open = [(made, first), (changed, second), (read, third)];
    let sizes = open.map(|(node, _)| guest.size(node, None).unwrap());
    assert_eq!(sizes[..2], [9, 31]);

    assert_eq!(guest.remove(UNLINK, 1, b"made"), 0);
    guest.create(1, b"other", 0).unwrap();
    assert_eq!(guest.rename(1, b"other", 1, b"hello.txt", 0), 0);
    assert_eq!(guest.remove(UNLINK, dir, b"nested.txt"), 0);
    // The size is the file's own, by itself or by any handle on it.
    for ((node, handle), size) in open.into_iter().zip(sizes) {
        assert_eq!(guest.size(node, None), Ok(size));
        assert_eq!(guest.size(node, Some(handle)), Ok(size));
    }
    // It follows a write, and what is at the name now is another file.
    guest.write(first, 9, b", still").unwrap();
    assert_eq!(guest.size(made, None), Ok(16));
    let new = guest.walk("hello.txt").unwrap();
    assert_eq!(guest.size(new, None), Ok(0));
    // Once nothing has it open, nothing describes it.
    guest.release(first);
    assert_eq!(guest.size(made, None), Err(ENOENT));
}

// spec(SHARE): In a copy-on-write share, the agent can still change the mode and times of a file that it made or changed, and has open, after it removes that file or renames another over it.
#[test]
fn a_file_the_agent_has_open_still_changes_once_it_removes_or_replaces_it() {
    let tree = Tree::new("cow-removed-changes");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    // One the agent made, one of yours that it changed, and one it only reads.
    let (made, _) = guest.create(1, b"made", 0).unwrap();
    let changed = guest.walk("hello.txt").unwrap();
    guest.overwrite("hello.txt", b"changed").unwrap();
    guest.open(changed, 0).unwrap();
    let dir = guest.walk("dir").unwrap();
    let read = guest.walk("dir/nested.txt").unwrap();
    guest.open(read, 0).unwrap();
    assert_eq!(guest.remove(UNLINK, 1, b"made"), 0);
    guest.create(1, b"other", 0).unwrap();
    assert_eq!(guest.rename(1, b"other", 1, b"hello.txt", 0), 0);
    assert_eq!(guest.remove(UNLINK, dir, b"nested.txt"), 0);
    let new = guest.walk("hello.txt").unwrap();
    let kept = (mode_of(&mut guest, new), mtime_of(&mut guest, new));

    // As `fchmod` and `futimens` ask, with no handle.
    for node in [made, changed] {
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, 0o600), 0);
        assert_eq!(mode_of(&mut guest, node), S_IFREG | 0o600);
        assert_ne!(mtime_of(&mut guest, node), 0);
        assert_eq!(guest.setattr(node, FATTR_MTIME, 0, 0), 0);
        assert_eq!(mtime_of(&mut guest, node), 0);
        assert_eq!(mode_of(&mut guest, node), S_IFREG | 0o600);
    }
    // A new size needs a handle that is open for writing, so it names one.
    assert_eq!(guest.setattr(made, FATTR_SIZE, 0, 0), ENOENT);
    // What is at the name now is another file, and yours never changes.
    assert_eq!(mode_of(&mut guest, new), kept.0);
    assert_eq!(mtime_of(&mut guest, new), kept.1);
    let yours = tree.root.join("dir/nested.txt");
    let before = fs::metadata(&yours).unwrap();
    for change in [FATTR_MODE, FATTR_MTIME] {
        assert_eq!(guest.setattr(read, change, 0, 0o600), ENOENT);
    }
    let after = fs::metadata(&yours).unwrap();
    assert_eq!(after.mode(), before.mode());
    assert_eq!(after.mtime(), before.mtime());
}

// spec(SHARE): In a copy-on-write share, `stat` on a directory that a process works in or has open still describes that directory, with a link count of 0, after the agent removes it or renames another over it.
#[test]
fn a_directory_in_use_is_still_described_once_the_agent_removes_or_replaces_it() {
    let tree = Tree::new("cow-removed-dir-describes");
    for name in ["yours", "changed", "replaced"] {
        fs::create_dir(tree.root.join(name)).unwrap();
    }
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let [made, over] = [b"made", b"over"].map(|name| guest.mkdir(1, name).unwrap());
    let [yours, changed, replaced] =
        ["yours", "changed", "replaced"].map(|name| guest.walk(name).unwrap());
    assert_eq!(guest.setattr(changed, FATTR_MODE, 0, 0o700), 0);
    assert_eq!(guest.setattr(changed, FATTR_MTIME, 0, 0), 0);
    let [other, last] = [&b"other"[..], b"last"].map(|name| guest.mkdir(1, name).unwrap());
    let handle = guest.opendir(made).unwrap();
    // The type and mode, the inode number, and the time of the last change.
    let seen = |guest: &mut Guest, node| {
        (
            mode_of(guest, node),
            guest.inode(node),
            mtime_of(guest, node),
        )
    };
    let nodes = [made, over, yours, changed, replaced];
    let before = nodes.map(|node| seen(&mut guest, node));
    assert_eq!((before[3].0, before[3].2), (S_IFDIR | 0o700, 0));

    for name in ["made", "yours", "changed"] {
        assert_eq!(guest.remove(RMDIR, 1, name.as_bytes()), 0);
    }
    assert_eq!(guest.rename(1, b"other", 1, b"replaced", 0), 0);
    assert_eq!(guest.rename(1, b"last", 1, b"over", 0), 0);
    // What is at the name now is another directory, with its own number.
    let again = guest.mkdir(1, b"made").unwrap();
    assert_eq!(guest.setattr(again, FATTR_MODE, 0, 0o711), 0);
    assert_eq!(guest.walk("replaced"), Ok(other));
    assert_eq!(guest.walk("over"), Ok(last));
    // Yours is still there, and what becomes of it is no change of the one
    // that the agent removed.
    let moved = tree.root.join("moved");
    fs::rename(tree.root.join("yours"), &moved).unwrap();
    fs::set_permissions(&moved, fs::Permissions::from_mode(0o750)).unwrap();
    let moved = guest.walk("moved").unwrap();
    assert_ne!(guest.inode(moved), before[2].1);
    assert_eq!(guest.setattr(moved, FATTR_MODE, 0, 0o711), 0);
    for (node, before) in nodes.into_iter().zip(before) {
        assert_eq!(seen(&mut guest, node), before);
        assert_eq!(links_of(&mut guest, node), 0);
    }
    assert!(guest.size(made, Some(handle)).is_ok());
    assert_ne!(guest.inode(again), before[0].1);
    assert_ne!(links_of(&mut guest, again), 0);
    // Nothing is in it any more, and nothing can be made there.
    assert_eq!(guest.lookup(made, b"file"), Err(ENOENT));
    assert_eq!(guest.mkdir(made, b"new"), Err(ENOENT));
    // Once nothing uses it, nothing describes it.
    guest.call(FORGET, made, &1u64.to_le_bytes());
    assert_eq!(guest.size(made, None), Err(ESTALE));
}

// spec(SHARE): In a copy-on-write share, once the agent removes a directory that a process works in or has open, or renames another over it, the directory lists nothing, and the agent can still change its mode, and its access and modification times, but its change time stays the same.
#[test]
fn a_directory_in_use_lists_nothing_and_still_changes_once_the_agent_removes_or_replaces_it() {
    let tree = Tree::new("cow-removed-dir-changes");
    for name in ["yours", "replaced"] {
        fs::create_dir(tree.root.join(name)).unwrap();
    }
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let made = guest.mkdir(1, b"made").unwrap();
    let [yours, replaced] = ["yours", "replaced"].map(|name| guest.walk(name).unwrap());
    let other = guest.mkdir(1, b"other").unwrap();
    for name in ["made", "yours"] {
        assert_eq!(guest.remove(RMDIR, 1, name.as_bytes()), 0);
    }
    assert_eq!(guest.rename(1, b"other", 1, b"replaced", 0), 0);
    // What is at the name now is another directory, and has a file in it.
    guest.create(other, b"file", 0).unwrap();
    let again = guest.mkdir(1, b"yours").unwrap();
    guest.create(again, b"file", 0).unwrap();
    // The seconds of the access, modification, and change times, then their
    // nanoseconds, and the mode.
    let seen = |guest: &mut Guest, node| {
        let (error, attr) = guest.call(GETATTR, node, &[0; 16]);
        assert_eq!(error, 0);
        let long = |at: usize| u64::from_le_bytes(attr[at..at + 8].try_into().unwrap());
        let word = |at: usize| u32::from_le_bytes(attr[at..at + 4].try_into().unwrap());
        let seconds = [40, 48, 56].map(long);
        (seconds, [64, 68, 72].map(word), word(76))
    };
    let kept = [other, again].map(|node| seen(&mut guest, node));
    let host = ["yours", "replaced"].map(|name| tree.root.join(name));
    let before = host.clone().map(|path| fs::metadata(path).unwrap());

    // As the guest asks for both times. For the time that it is, it sends
    // that too.
    const FATTR_ATIME: u32 = 1 << 4;
    const NOW: u32 = 1 << 7 | 1 << 8;
    let times = |valid: u32, seconds: [u64; 2], nanoseconds: [u32; 2]| {
        let mut body = valid.to_le_bytes().to_vec();
        body.resize(32, 0);
        body.extend(seconds.map(u64::to_le_bytes).concat());
        body.resize(56, 0);
        body.extend(nanoseconds.map(u32::to_le_bytes).concat());
        body.resize(88, 0);
        body
    };
    for node in [made, yours, replaced] {
        assert_eq!(guest.list(node), BTreeSet::new());
        let ([a, m, c], [an, mn, cn], old) = seen(&mut guest, node);
        let mode = S_IFDIR | 0o711;
        assert_ne!(old, mode);
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, 0o711), 0);
        assert_eq!(seen(&mut guest, node), ([a, m, c], [an, mn, cn], mode));
        // One of them alone, then both.
        let body = times(FATTR_ATIME, [1, 2], [3, 4]);
        assert_eq!(guest.call(SETATTR, node, &body).0, 0);
        assert_eq!(seen(&mut guest, node), ([1, m, c], [3, mn, cn], mode));
        let body = times(FATTR_MTIME, [5, 6], [7, 8]);
        assert_eq!(guest.call(SETATTR, node, &body).0, 0);
        assert_eq!(seen(&mut guest, node), ([1, 6, c], [3, 8, cn], mode));
        let body = times(FATTR_ATIME | FATTR_MTIME | NOW, [77, 78], [79, 80]);
        assert_eq!(guest.call(SETATTR, node, &body).0, 0);
        assert_eq!(seen(&mut guest, node), ([77, 78, c], [79, 80, cn], mode));
        assert_eq!(links_of(&mut guest, node), 0);
        assert_eq!(guest.setattr(node, FATTR_SIZE, 0, 0), EISDIR);
    }
    // The other directories, and yours on the host, never change.
    assert_eq!([other, again].map(|node| seen(&mut guest, node)), kept);
    for (path, before) in host.iter().zip(before) {
        let after = fs::metadata(path).unwrap();
        assert_eq!(
            (after.mode(), after.mtime()),
            (before.mode(), before.mtime())
        );
    }
}

#[test]
fn an_open_for_writing_that_races_your_replacement_of_a_file_it_reads_copies_nothing() {
    let tree = Tree::new("cow-reader-raced");
    let pending = pending(&tree);
    let root = cow_root(&tree.root, &pending);
    let path = tree.root.join("hello.txt");
    let mut guest = Guest::made(move || {
        // You replace your file once the open has seen the one it reads.
        share::when_a_write_opens(Some(Box::new(move || {
            let _ = fs::remove_file(&path);
            fs::write(&path, b"new").unwrap();
        })));
        Server::new(vec![root]).unwrap()
    });
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    assert_eq!(guest.open(hello, O_RDWR), Err(ESTALE));
    assert!(records(&pending).is_empty());
    let new = guest.walk("hello.txt").unwrap();
    let writer = guest.open(new, O_RDWR).unwrap();
    assert_eq!(guest.read(READ, writer, 0, 64), (0, b"new".to_vec()));
    assert_eq!(guest.size(new, Some(writer)), Ok(3));
    assert_eq!(guest.read(READ, reader, 0, 64), (0, INSIDE.to_vec()));
}

#[test]
fn every_handle_of_a_removed_file_sees_the_mode_its_copy_took() {
    let tree = Tree::new("cow-copied-mode");
    let root = cow_root(&tree.root, &pending(&tree));
    let path = tree.root.join("hello.txt");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let mut guest = Guest::made(move || {
        // You change your file's mode once the open has seen the old one.
        share::when_a_write_opens(Some(Box::new(move || {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        })));
        Server::new(vec![root]).unwrap()
    });
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    let writer = guest.open(hello, O_RDWR).unwrap();
    assert_eq!(mode_of(&mut guest, hello), S_IFREG | 0o600);
    assert_eq!(guest.remove(UNLINK, 1, b"hello.txt"), 0);
    for handle in [reader, writer] {
        assert_eq!(mode_of(&mut guest, hello), S_IFREG | 0o600);
        guest.release(handle);
    }
}

#[test]
fn a_file_the_agent_puts_where_you_removed_one_it_reads_is_another_file() {
    let tree = Tree::new("cow-reader-made");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    fs::remove_file(tree.root.join("hello.txt")).unwrap();
    let (made, _) = guest.create(1, b"hello.txt", 0).unwrap();
    assert_ne!(made, hello);
    assert_eq!(guest.size(made, None), Ok(0));
    let size = Ok(INSIDE.len() as u64);
    assert_eq!(guest.size(hello, None), size);
    // Once nothing has it open, no name leads to it.
    guest.release(reader);
    assert_eq!(guest.size(hello, None), Err(ESTALE));
}

#[test]
fn a_first_lock_through_a_reader_of_a_file_you_replaced_lands_on_the_file_it_opened() {
    let tree = Tree::new("cow-lock-replaced");
    let path = tree.root.join("hello.txt");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    // You keep the file it opened under another name, and replace it.
    let opened = tree.root.join("hello.txt~");
    fs::rename(&path, &opened).unwrap();
    fs::write(&path, b"yours, again").unwrap();
    assert_eq!(guest.lock(SETLK, reader, 7, F_RDLCK, 0).0, 0);
    assert!(host_locked(&opened, libc::F_WRLCK as i16));
    assert!(!host_locked(&path, libc::F_WRLCK as i16));
}

#[test]
fn one_owner_s_locks_through_readers_of_two_files_at_one_path_land_on_each_file() {
    let tree = Tree::new("cow-lock-two-files");
    let path = tree.root.join("hello.txt");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let _quiet = no_server_starts();
    let hello = guest.walk("hello.txt").unwrap();
    let first = guest.open(hello, 0).unwrap();
    // You keep the file it opened under another name, and replace it.
    let opened = tree.root.join("hello.txt~");
    fs::rename(&path, &opened).unwrap();
    fs::write(&path, b"yours, again").unwrap();
    let replaced = guest.walk("hello.txt").unwrap();
    let second = guest.open(replaced, 0).unwrap();
    assert_eq!(guest.lock(SETLK, first, 7, F_RDLCK, 0).0, 0);
    assert_eq!(guest.lock(SETLK, second, 7, F_RDLCK, 0).0, 0);
    assert!(host_locked(&opened, libc::F_WRLCK as i16));
    assert!(host_locked(&path, libc::F_WRLCK as i16));
    // Closing the reader of the file that replaced it lets go only the
    // owner's lock on that file.
    assert_eq!(guest.flush(replaced, second, 7), 0);
    assert!(host_locked(&opened, libc::F_WRLCK as i16));
    assert!(!host_locked(&path, libc::F_WRLCK as i16));
}

// The agent's copy counts only if a record names it, so `ap diff` and `ap
// apply` read the copy that an fsync made it sync only if the records
// that name it are synced too. The records also name what the agent made and
// didn't sync, so the names of that are synced with them.
#[test]
fn an_fsync_syncs_the_records_that_name_what_it_syncs() {
    let tree = Tree::new("cow-fsync");
    let pending = pending(&tree);
    let (mut guest, synced) = Guest::syncing(cow_root(&tree.root, &pending));
    guest.mkdir(1, b"made").unwrap();
    check_syncs(
        &mut guest,
        &synced,
        "made",
        &pending,
        &["tree", "tree/made"],
    );
}

/// The device and inode of each of `names` in `pending`.
fn ids_in(pending: &Path, names: &[&str]) -> BTreeSet<(u64, u64)> {
    let paths = names.iter().map(|name| pending.join(name));
    paths.map(|path| file_id(&path)).collect()
}

// To the guest, your file and the directories above it already had their
// names, so it syncs none of the directories that hold them in the tree.
#[test]
fn an_fsync_syncs_each_directory_the_server_put_a_name_in_for_it() {
    let host = Tree::new("cow-fsync-parents");
    fs::create_dir_all(host.root.join("a/b")).unwrap();
    for name in ["a/b/one", "a/b/two"] {
        fs::write(host.root.join(name), "yours").unwrap();
    }
    let pending = pending(&host);
    let (mut guest, synced) = Guest::syncing(cow_root(&host.root, &pending));
    let ids = |names: &[&str]| ids_in(&pending, names);
    let sync = |guest: &mut Guest, path: &str| {
        let node = guest.walk(path).unwrap();
        let handle = guest.open(node, O_RDWR).unwrap();
        assert_eq!(guest.fsync(FSYNC, node, handle), 0);
        guest.release(handle);
        synced.take()
    };

    // The first sync also covers the names `tree` and `records`.
    guest.overwrite("a/b/one", b"the agent's").unwrap();
    let first = ["", "records", "tree", "tree/a", "tree/a/b", "tree/a/b/one"];
    assert_eq!(sync(&mut guest, "a/b/one"), ids(&first));
    assert_eq!(sync(&mut guest, "a/b/one"), ids(&["tree/a/b/one"]));
    let second = ["records", "tree/a/b", "tree/a/b/two"];
    assert_eq!(sync(&mut guest, "a/b/two"), ids(&second));

    // A directory of yours gets its copy when the agent changes its mode.
    let dir = guest.walk("dir").unwrap();
    assert_eq!(guest.setattr(dir, FATTR_MODE, 0, 0o700), 0);
    let listing = guest.opendir(dir).unwrap();
    assert_eq!(guest.fsync(FSYNCDIR, dir, listing), 0);
    assert_eq!(synced.take(), ids(&["records", "tree", "tree/dir"]));
}

// The agent can rename a directory you removed, with the directories that
// the server made in it. The rename syncs them, and leaves an fsync only the
// file and the records.
#[test]
fn an_fsync_syncs_the_directories_the_server_made_where_a_rename_moved_them() {
    let host = Tree::new("cow-fsync-moved");
    fs::create_dir_all(host.root.join("a/b")).unwrap();
    fs::write(host.root.join("a/b/file"), "yours").unwrap();
    let pending = pending(&host);
    let (mut guest, synced) = Guest::syncing(cow_root(&host.root, &pending));
    guest.overwrite("a/b/file", b"the agent's").unwrap();
    fs::remove_dir_all(host.root.join("a")).unwrap();
    assert_eq!(guest.rename(1, b"a", 1, b"moved", 0), 0);

    let ids = |names: &[&str]| ids_in(&pending, names);
    let made = ids(&["tree", "tree/moved", "tree/moved/b", "tree/moved/b/file"]);
    let renamed = synced.take();
    assert!(
        renamed.is_superset(&made),
        "{renamed:?} lacks some of {made:?}"
    );
    let node = guest.walk("moved/b/file").unwrap();
    let handle = guest.open(node, O_RDWR).unwrap();
    assert_eq!(guest.fsync(FSYNC, node, handle), 0);
    assert_eq!(synced.take(), ids(&["tree/moved/b/file", "records"]));
}

// A rename syncs the directories that the server made for either name, or
// put your file's copy in, before the records that rely on them.
#[test]
fn a_rename_syncs_each_directory_the_server_put_a_name_in_for_it() {
    let host = Tree::new("cow-rename-syncs");
    for dir in ["a", "b/deep", "c"] {
        fs::create_dir_all(host.root.join(dir)).unwrap();
        fs::write(host.root.join(dir).join("file"), "yours").unwrap();
    }
    let pending = pending(&host);
    let (mut guest, log) = Guest::logging(cow_root(&host.root, &pending), &pending);
    guest.overwrite("c/file", b"the agent's").unwrap();
    let [a, deep] = ["a", "b/deep"].map(|dir| guest.walk(dir).unwrap());
    assert_eq!(guest.rename(a, b"file", deep, b"moved", 0), 0);
    assert_eq!(
        log.take(),
        [
            "step",
            "sync tree/a/file",
            "sync tree",
            "sync tree/a",
            "sync tree/b",
            "sync tree/c",
            "sync tree/c/file",
            "sync records",
            "sync ",
            "step",
            "sync tree/b/deep",
            "step",
        ]
    );
}

// The guest thinks that your file was on disk long before it renamed it, so
// it syncs only the directory, and not the copy that the server made.
#[test]
fn an_fsync_of_the_directory_of_a_renamed_file_finds_the_copy_synced() {
    let host = Tree::new("cow-rename-fsync");
    fs::create_dir(host.root.join("a")).unwrap();
    fs::write(host.root.join("a/file"), "yours").unwrap();
    let pending = pending(&host);
    let (mut guest, log) = Guest::logging(cow_root(&host.root, &pending), &pending);
    let a = guest.walk("a").unwrap();
    assert_eq!(guest.rename(a, b"file", a, b"moved", 0), 0);
    let listing = guest.opendir(a).unwrap();
    assert_eq!(guest.fsync(FSYNCDIR, a, listing), 0);
    assert_eq!(
        log.take(),
        [
            "step",
            "sync tree/a/file",
            "sync tree",
            "sync tree/a",
            "sync records",
            "sync ",
            "step",
            "sync tree/a",
            "step",
            "sync tree/a",
            "sync records",
        ]
    );
}

// The records say that the copy is at its new name once the rename has
// moved it, though it failed to sync that name.
#[test]
fn an_fsync_syncs_the_directory_that_a_rename_failed_to() {
    let host = Tree::new("cow-rename-unsynced");
    let pending = pending(&host);
    let (mut guest, log) = Guest::logging(cow_root(&host.root, &pending), &pending);
    let made = guest.mkdir(1, b"made").unwrap();
    let (z, handle) = guest.create(1, b"z", 0).unwrap();
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    // A directory that can't be read still takes a name.
    let dir = pending.join("tree/made");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o300)).unwrap();
    assert_eq!(guest.rename(1, b"hello.txt", made, b"moved", 0), EACCES);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(dir.join("moved").exists());
    log.take();
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    assert_eq!(log.take(), ["sync tree/z", "sync tree/made"]);

    // The records on disk still end at the rename, which counts only while
    // the copy it moved is there, so another in its place waits for them.
    assert_eq!(guest.remove(UNLINK, made, b"moved"), 0);
    guest.create(made, b"moved", 0).unwrap();
    assert_eq!(log.take(), ["step", "step", "sync records"]);
}

// The records are one file, so a sync for one path makes the records of
// every other path last. Each of those counts on its copy's name, and a copy
// of your file on what it holds, which the guest thinks was on disk before.
#[test]
fn an_fsync_syncs_each_copy_the_records_name_before_them() {
    let host = Tree::new("cow-fsync-others");
    for dir in ["a", "b"] {
        fs::create_dir(host.root.join(dir)).unwrap();
        fs::write(host.root.join(dir).join("file"), "yours").unwrap();
    }
    fs::write(host.root.join("z"), "yours").unwrap();
    let pending = pending(&host);
    let (mut guest, log) = Guest::logging(cow_root(&host.root, &pending), &pending);
    guest.overwrite("a/file", b"the agent's").unwrap();
    // One whose copy is gone again has nothing to sync.
    guest.overwrite("b/file", b"the agent's").unwrap();
    let b = guest.walk("b").unwrap();
    assert_eq!(guest.remove(UNLINK, b, b"file"), 0);
    let made = guest.mkdir(1, b"made").unwrap();
    guest.create(made, b"new", 0).unwrap();
    guest.overwrite("z", b"the agent's").unwrap();

    let z = guest.walk("z").unwrap();
    let handle = guest.open(z, O_RDWR).unwrap();
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    assert_eq!(
        log.take(),
        [
            "step",
            "step",
            "sync tree/z",
            "sync tree",
            "sync tree/a",
            "sync tree/a/file",
            "sync tree/b",
            "sync tree/made",
            "sync records",
            "sync ",
        ]
    );
    // The next one syncs no more than the file.
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    assert_eq!(log.take(), ["sync tree/z"]);
}

// A sync of anything can put a removal on disk, where the records may still
// name the copy that went. So the removal's record is synced before anything
// else is, and before the tree gets a new name, which the records need
// synced first. The two steps are the removal's record and the removal.
#[test]
fn a_removal_is_in_the_records_on_disk_before_anything_else_is_synced() {
    let host = Tree::new("cow-remove-syncs");
    let pending = pending(&host);
    let (mut guest, log) = Guest::logging(cow_root(&host.root, &pending), &pending);
    let a = guest.mkdir(1, b"a").unwrap();
    guest.mkdir(a, b"dir").unwrap();
    for name in ["one", "two", "three", "four", "five"] {
        guest.create(a, name.as_bytes(), 0).unwrap();
    }
    let (z, handle) = guest.create(1, b"z", 0).unwrap();
    let sync = |guest: &mut Guest| assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    sync(&mut guest);
    log.take();

    // The directory it was in, and then another file.
    assert_eq!(guest.remove(UNLINK, a, b"one"), 0);
    let listing = guest.opendir(a).unwrap();
    assert_eq!(guest.fsync(FSYNCDIR, a, listing), 0);
    assert_eq!(log.take(), ["step", "step", "sync records", "sync tree/a"]);
    assert_eq!(guest.remove(RMDIR, a, b"dir"), 0);
    sync(&mut guest);
    assert_eq!(log.take(), ["step", "step", "sync records", "sync tree/z"]);

    // A new name after the removal, and then one before it.
    assert_eq!(guest.remove(UNLINK, a, b"two"), 0);
    guest.create(a, b"after", 0).unwrap();
    assert_eq!(log.take(), ["step", "step", "sync records"]);
    sync(&mut guest);
    assert_eq!(log.take(), ["sync tree/z", "sync tree/a", "sync records"]);
    assert_eq!(guest.remove(UNLINK, a, b"after"), 0);
    guest.mkdir(a, b"after").unwrap();
    assert_eq!(log.take(), ["step", "step", "sync records"]);
    sync(&mut guest);
    log.take();
    guest.create(a, b"before", 0).unwrap();
    assert_eq!(guest.remove(UNLINK, a, b"three"), 0);
    assert_eq!(log.take(), ["sync tree/a", "step", "step"]);
    sync(&mut guest);
    assert_eq!(log.take(), ["sync records", "sync tree/z"]);

    // A rename syncs too, once it has recorded what it will move.
    assert_eq!(guest.remove(UNLINK, a, b"four"), 0);
    log.take();
    assert_eq!(guest.rename(a, b"five", 1, b"moved", 0), 0);
    assert_eq!(
        log.take(),
        [
            "step",
            "sync records",
            "sync tree/a/five",
            "step",
            "sync tree",
            "step",
        ]
    );
}

// `git checkout` removes each file it changes and makes it again. The disk
// has the old copy or the new one, whatever is synced first, so no number of
// them costs a sync. A new file with another name still does, as does one
// that takes the place of a directory.
#[test]
fn a_file_that_replaces_a_removed_one_syncs_nothing() {
    let host = Tree::new("cow-remove-replaced");
    let pending = pending(&host);
    let (mut guest, log) = Guest::logging(cow_root(&host.root, &pending), &pending);
    let names = [&b"one"[..], b"two"];
    for name in names {
        guest.create(1, name, 0).unwrap();
    }
    guest.mkdir(1, b"made").unwrap();
    let (z, handle) = guest.create(1, b"z", 0).unwrap();
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    log.take();
    for _ in 0..2 {
        for name in names {
            assert_eq!(guest.remove(UNLINK, 1, name), 0);
            guest.create(1, name, 0).unwrap();
        }
    }
    assert_eq!(log.take(), ["step"; 8]);
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    assert_eq!(log.take(), ["sync tree/z", "sync records"]);

    // Once it is gone for good, its record goes first again.
    assert_eq!(guest.remove(UNLINK, 1, b"one"), 0);
    guest.create(1, b"one", 0).unwrap();
    assert_eq!(guest.remove(UNLINK, 1, b"one"), 0);
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    let steps = ["step"; 4].into_iter();
    let expected: Vec<_> = steps.chain(["sync records", "sync tree/z"]).collect();
    assert_eq!(log.take(), expected);

    assert_eq!(guest.remove(RMDIR, 1, b"made"), 0);
    guest.create(1, b"made", 0).unwrap();
    assert_eq!(log.take(), ["step", "step", "sync records"]);

    // The tree holds an empty file for a symlink, which isn't a copy of the
    // removed file that the records on disk name.
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    log.take();
    assert_eq!(guest.remove(UNLINK, 1, b"two"), 0);
    guest.symlink(1, b"two", b"z").unwrap();
    assert_eq!(log.take(), ["step", "step", "sync records"]);
    assert_eq!(guest.remove(UNLINK, 1, b"two"), 0);
    guest.create(1, b"two", 0).unwrap();

    // Until its last record is synced, the records on disk count a rename
    // only while the file it moved is there. No other file will do.
    let replaced = ["step", "step"].as_slice();
    let ordered = ["step", "step", "sync records"].as_slice();
    for (synced, expected) in [(false, ordered), (true, replaced)] {
        assert_eq!(guest.rename(1, b"two", 1, b"moved", 0), 0);
        if synced {
            assert_eq!(guest.fsync(FSYNC, z, handle), 0);
        }
        log.take();
        assert_eq!(guest.remove(UNLINK, 1, b"made"), 0);
        guest.create(1, b"made", 0).unwrap();
        assert_eq!(log.take(), replaced);
        assert_eq!(guest.remove(UNLINK, 1, b"moved"), 0);
        guest.create(1, b"moved", 0).unwrap();
        assert_eq!(log.take(), expected, "synced: {synced}");
        guest.create(1, b"two", 0).unwrap();
    }
}

// The server has synced no record of a file that was made since it last did,
// so an agent can make and remove many with no sync.
#[test]
fn a_removal_of_a_file_that_no_synced_record_names_syncs_nothing() {
    let host = Tree::new("cow-remove-temporary");
    let pending = pending(&host);
    let (mut guest, log) = Guest::logging(cow_root(&host.root, &pending), &pending);
    let (z, handle) = guest.create(1, b"z", 0).unwrap();
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    log.take();
    for _ in 0..2 {
        guest.create(1, b"temporary", 0).unwrap();
        assert_eq!(guest.remove(UNLINK, 1, b"temporary"), 0);
        // Nor has it synced one of the copy of your file.
        guest.overwrite("hello.txt", b"the agent's").unwrap();
    }
    assert_eq!(guest.remove(UNLINK, 1, b"hello.txt"), 0);
    assert_eq!(log.take(), ["step"; 6]);
}

// A branch import reads `head`, and `HEAD` and the refs in the captured
// `.git`. It reads nothing else of the copy. A symlink or a special file has
// nothing but its name to sync, so one that you can't read fails no fsync.
#[test]
fn the_captured_refs_are_synced_before_the_first_fsync_is_answered() {
    let host = Tree::new("cow-fsync-git");
    let git = host.root.join(".git");
    for dir in ["logs", "objects", "refs/heads/topic", "reftable"] {
        fs::create_dir_all(git.join(dir)).unwrap();
    }
    for file in [
        "HEAD",
        "config",
        "index",
        "logs/HEAD",
        "packed-refs",
        "refs/heads/main",
        "refs/heads/topic/one",
        "reftable/tables.list",
    ] {
        fs::write(git.join(file), "ref: refs/heads/none\n").unwrap();
    }
    std::os::unix::fs::symlink("main", git.join("refs/heads/link")).unwrap();
    make_special(&git.join("refs/heads/pipe"), S_IFIFO | 0o644);
    make_special(&git.join("refs/heads/unreadable"), S_IFIFO | 0o200);
    let pending = pending(&host);
    let (mut guest, log) = Guest::logging(cow_root(&host.root, &pending), &pending);

    // Before the agent changes anything, there is nothing to lose.
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    assert_eq!(guest.fsync(FSYNC, hello, reader), 0);
    let yours = format!("sync {}", host.root.join("hello.txt").display());
    assert_eq!(log.take(), [yours]);

    let (z, handle) = guest.create(1, b"z", 0).unwrap();
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    let mut synced = log.take();
    assert_eq!(synced.pop().as_deref(), Some("sync "));
    let mut captured = synced.split_off(synced.len().min(3));
    assert_eq!(synced, ["sync tree/z", "sync tree", "sync records"]);
    captured.sort();
    assert_eq!(
        captured,
        [
            "sync git",
            "sync git/HEAD",
            "sync git/packed-refs",
            "sync git/refs",
            "sync git/refs/heads",
            "sync git/refs/heads/main",
            "sync git/refs/heads/topic",
            "sync git/refs/heads/topic/one",
            "sync git/reftable",
            "sync git/reftable/tables.list",
            "sync head",
        ]
    );

    // The server never changes them, so they are synced once.
    guest.create(1, b"y", 0).unwrap();
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    assert_eq!(log.take(), ["sync tree/z", "sync tree", "sync records"]);
}

/// From #3992: your `HEAD` names a branch with a name too long for your host,
/// or with a path too long to open in one call, and no file there. The branch
/// has no commit yet.
// spec(SHARE): The exception is the `.git` directory at the root of a copy-on-write share: everything in it except objects is captured when the run starts, so commits you make during the run don't move `HEAD` under the agent.
#[test]
fn a_head_that_names_a_branch_too_long_for_your_host_is_captured_with_no_commit() {
    let host = Tree::new("cow-long-head");
    fs::create_dir_all(host.root.join(".git/refs/heads")).unwrap();
    for (name, branch) in [
        ("name", "b".repeat(300)),
        ("path", vec!["b".repeat(200); 21].join("/")),
    ] {
        let head = format!("ref: refs/heads/{branch}\n");
        fs::write(host.root.join(".git/HEAD"), head).unwrap();
        let pending = host.base.join(name);

        drop(Guest::cow(&host.root, &pending));

        assert_eq!(fs::read(pending.join("head")).unwrap(), b"none\n", "{name}");
    }
}

// The agent syncs nothing here, or nothing more, so a power loss after the
// run would lose what the server didn't sync once the VMM hung up.
// spec(SHARE): It also writes the list of the agent's changes there, deletions and renames included, so that `ap diff` still shows them after a power loss.
#[test]
fn the_records_are_synced_once_the_vmm_hangs_up() {
    let host = Tree::new("cow-hang-up");
    fs::create_dir_all(host.root.join(".git/refs")).unwrap();
    fs::write(host.root.join(".git/HEAD"), "ref: refs/heads/none\n").unwrap();
    let logging = |name: &str| {
        let pending = host.base.join(name);
        Guest::logging(cow_root(&host.root, &pending), &pending)
    };

    let (mut guest, log) = logging("changed");
    let made = guest.mkdir(1, b"made").unwrap();
    guest.create(made, b"new", 0).unwrap();
    guest.overwrite("dir/nested.txt", b"the agent's").unwrap();
    assert_eq!(log.take(), [""; 0]);
    drop(guest);
    let mut synced = log.take();
    let mut captured = synced.split_off(synced.len().min(5));
    // What the records name, and then the records.
    assert_eq!(
        synced,
        [
            "sync tree",
            "sync tree/dir",
            "sync tree/dir/nested.txt",
            "sync tree/made",
            "sync records",
        ]
    );
    // The directory that names them all is last.
    assert_eq!(captured.pop().as_deref(), Some("sync "));
    captured.sort();
    assert_eq!(
        captured,
        ["sync git", "sync git/HEAD", "sync git/refs", "sync head"]
    );

    // The disk may have a removal already, so its record goes first.
    let (mut guest, log) = logging("removed");
    let (z, handle) = guest.create(1, b"z", 0).unwrap();
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    assert_eq!(guest.remove(UNLINK, 1, b"z"), 0);
    log.take();
    drop(guest);
    assert_eq!(log.take(), ["sync records"]);

    // A rename syncs what it needs, but not the record that it was made.
    let (mut guest, log) = logging("renamed");
    guest.create(1, b"y", 0).unwrap();
    assert_eq!(guest.rename(1, b"y", 1, b"z", 0), 0);
    log.take();
    drop(guest);
    assert_eq!(log.take(), ["sync records"]);

    // What the agent synced last needs nothing more, and neither does a run
    // that changed nothing.
    let (mut guest, log) = logging("synced");
    let (z, handle) = guest.create(1, b"z", 0).unwrap();
    assert_eq!(guest.fsync(FSYNC, z, handle), 0);
    log.take();
    drop(guest);
    assert_eq!(log.take(), [""; 0]);
    let (guest, log) = logging("unchanged");
    drop(guest);
    assert_eq!(log.take(), [""; 0]);
}

// `ap stop` can end the VMM before it reads an answer, which fails the
// server's next call on their socket.
#[test]
fn the_records_are_synced_when_the_vmm_hangs_up_on_an_answer() {
    let host = Tree::new("cow-hang-up-early");
    let pending = pending(&host);
    let root = cow_root(&host.root, &pending);
    let mut server = start(|| Server::new(vec![root]).unwrap());
    // A server that starts meanwhile would keep the VMM's end open.
    let _quiet = no_server_starts();
    let (mut vmm, mut socket) = UnixStream::pair().unwrap();
    // `struct fuse_in_header` and `struct fuse_mkdir_in`, for share 0.
    let mut request = Vec::new();
    for value in [40 + 8 + 5, MKDIR, 2, 0, 1, 0, 0, 0, 0, 0, 0o755, 0o022] {
        request.extend(value.to_le_bytes());
    }
    request.extend(b"made\0");
    vmm.write_all(&(request.len() as u32).to_le_bytes())
        .unwrap();
    vmm.write_all(&0u32.to_le_bytes()).unwrap();
    vmm.write_all(&request).unwrap();
    drop(vmm);

    let synced = Synced::default();
    synced.watch();
    let served = share::serve(&mut socket, &mut server);
    // With one test at a time, the next one runs on this thread.
    share::when_a_descriptor_syncs(None);
    assert_eq!(served.unwrap_err().kind(), ErrorKind::BrokenPipe);
    assert_eq!(records(&pending).len(), 2, "{:?}", records(&pending));
    assert_eq!(synced.take(), ids_in(&pending, &["", "records", "tree"]));
}

// A reader of a file you replaced stays on it, so its fsync isn't one of the
// copy the agent has since made at that path.
#[test]
fn an_fsync_through_a_reader_of_a_file_you_replaced_syncs_the_copy_too() {
    let host = Tree::new("cow-fsync-replaced");
    let path = host.root.join("hello.txt");
    let pending = pending(&host);
    let (mut guest, synced) = Guest::syncing(cow_root(&host.root, &pending));
    let hello = guest.walk("hello.txt").unwrap();
    let reader = guest.open(hello, 0).unwrap();
    // You keep the file it opened under another name, and replace it.
    fs::rename(&path, host.root.join("hello.txt~")).unwrap();
    fs::write(&path, b"yours, again").unwrap();
    guest.overwrite("hello.txt", b"the agent's").unwrap();
    assert_eq!(guest.fsync(FSYNC, hello, reader), 0);
    let copy = file_id(&pending.join("tree/hello.txt"));
    assert!(synced.take().contains(&copy));
}

/// Each path that the records in `pending` leave as the agent's regular
/// file, read as `ap` reads them.
fn recorded_files(pending: &Path) -> BTreeSet<Vec<u8>> {
    let text = fs::read(pending.join("records")).unwrap();
    let counted = share::records::counted_in(&text, &pending.join("tree")).unwrap();
    let mut files = BTreeSet::new();
    for line in text[..counted].split(|&byte| byte == b'\n') {
        let mut words = Words::new(line);
        let (Some(word), Some(path)) = (words.bare(), words.quoted()) else {
            continue;
        };
        let under = |file: &Vec<u8>| file.starts_with(&[&path[..], b"/"].concat());
        match word {
            b"FILE" => drop(files.insert(path)),
            b"DELETE" => files.retain(|file| *file != path && !under(file)),
            b"BASE" | b"MOVE" | b"MOVED" => {}
            _ => drop(files.remove(&path)),
        }
    }
    files
}

// A server that stops part way through a rename, as a kill stops `ap
// run`'s, leaves records that name the moved file at its old name or its
// new one, and the agent's copy in the tree there.
// spec(SHARE): If a run is killed while the agent renames a file or directory in a copy-on-write share, `ap diff` and `ap apply` still read the run, and find the rename either made or not made.
#[test]
fn a_server_stopped_inside_a_rename_leaves_a_copy_of_each_file_it_records() {
    // An editor saves by writing a new file and renaming it over yours.
    let saved = |guest: &mut Guest| {
        let (_, handle) = guest.create(1, b"hello.txt.new", 0).unwrap();
        assert_eq!(guest.write(handle, 0, b"saved"), Ok(5));
        guest.release(handle);
    };
    let made = |guest: &mut Guest| {
        let made = guest.mkdir(1, b"made").unwrap();
        let (_, handle) = guest.create(made, b"deep.txt", 0).unwrap();
        assert_eq!(guest.write(handle, 0, b"deep"), Ok(4));
        guest.release(handle);
    };
    type Making<'a> = &'a dyn Fn(&mut Guest);
    let moves: [(&str, Making, [&str; 2], &str); 2] = [
        ("file", &saved, ["hello.txt.new", "hello.txt"], ""),
        ("directory", &made, ["made", "landed"], "/deep.txt"),
    ];
    for (label, make, [old, new], beneath) in moves {
        let at = |name: &str| BTreeSet::from([format!("{name}{beneath}").into_bytes()]);
        let ended = (1..=64).any(|step| {
            let tree = Tree::new(&format!("cow-stop-{label}-{step}"));
            let pending = pending(&tree);
            let stop = Stop::default();
            let mut guest = Guest::stopping(cow_root(&tree.root, &pending), stop.clone());
            make(&mut guest);
            stop.at(step);
            let answer = guest.rename_or_stop(1, old.as_bytes(), 1, new.as_bytes(), 0);
            drop(guest);
            let files = recorded_files(&pending);
            let named = files == at(new) || (answer.is_none() && files == at(old));
            assert!(named, "{label} stopped at step {step}: {files:?}");
            for file in &files {
                let copy = pending.join("tree").join(OsStr::from_bytes(file));
                let is_file = fs::symlink_metadata(&copy).is_ok_and(|meta| meta.is_file());
                assert!(is_file, "{label} stopped at step {step}: {copy:?}");
            }
            assert!(matches!(answer, None | Some(0)), "{label}: {answer:?}");
            answer.is_some()
        });
        assert!(ended, "{label} never ended");
    }
}

// A server that stops part way through a removal, as a kill stops `ap
// run`'s, leaves either a `DELETE` record or the copy that the last record
// names, so `ap diff` and `ap apply` never look for a copy that is gone.
// spec(SHARE): If a run is killed while the agent deletes a file or an empty directory in a copy-on-write share, its pending changes have the deletion either made or not made.
#[test]
fn a_server_stopped_inside_a_removal_leaves_the_copy_or_the_deletion() {
    let removals = [
        (UNLINK, "hello.txt", "FILE \"hello.txt\" 644"),
        (RMDIR, "made", "DIR \"made\" 755"),
    ];
    for (opcode, name, made) in removals {
        let deleted = format!("DELETE \"{name}\"");
        let ended = (1..=64).any(|step| {
            let tree = Tree::new(&format!("cow-stop-{name}-{step}"));
            let pending = pending(&tree);
            let stop = Stop::default();
            let mut guest = Guest::stopping(cow_root(&tree.root, &pending), stop.clone());
            guest.overwrite("hello.txt", b"the agent's").unwrap();
            guest.mkdir(1, b"made").unwrap();
            stop.at(step);
            let answer = guest.remove_or_stop(opcode, 1, name.as_bytes());
            drop(guest);
            let records = records(&pending);
            let last = (records.iter())
                .rfind(|line| **line == made || **line == deleted)
                .unwrap();
            let copy = fs::symlink_metadata(pending.join("tree").join(name));
            assert!(
                *last == deleted || copy.is_ok(),
                "stopped at step {step}: {last}, and {copy:?}"
            );
            if answer.is_some() {
                assert_eq!(answer, Some(0), "{name}");
                assert_eq!(*last, deleted);
                assert!(copy.is_err(), "{name} is still in the tree");
            }
            answer.is_some()
        });
        assert!(ended, "{name} never ended");
    }
}

// Something on your host put a file in the agent's directory, which the
// guest doesn't see, so the directory can't go.
#[test]
fn a_removal_that_fails_leaves_the_records_as_they_were() {
    let tree = Tree::new("cow-failed-removal");
    let pending = pending(&tree);
    let mut guest = Guest::cow(&tree.root, &pending);
    let made = guest.mkdir(1, b"made").unwrap();
    guest.create(made, b"gone.txt", 0).unwrap();
    assert_eq!(guest.remove(UNLINK, made, b"gone.txt"), 0);
    fs::write(pending.join("tree/made/gone.txt"), b"yours").unwrap();
    let before = records(&pending);
    assert_eq!(guest.remove(RMDIR, 1, b"made"), ENOTEMPTY);
    assert_eq!(records(&pending), before);
    // The next record starts where the last one left off.
    guest.create(made, b"new.txt", 0).unwrap();
    let after = records(&pending);
    assert_eq!(after[..before.len()], before);
    assert!(after.contains(&r#"FILE "made/new.txt" 644"#.to_owned()));
}

#[test]
fn open_directories_stop_at_the_listing_bound() {
    const RELEASEDIR: u32 = 29;
    let tree = Tree::new("cow-open-dirs");
    let many = tree.root.join("many");
    fs::create_dir(&many).unwrap();
    for i in 0..1_000 {
        File::create(many.join(format!("entry-{i}"))).unwrap();
    }
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let dir = guest.walk("many").unwrap();
    let hello = guest.walk("hello.txt").unwrap();

    // Open `many` without releasing it until the share's listing bound stops it.
    let mut handles = Vec::new();
    let mut hit = None;
    for _ in 0..200 {
        match guest.opendir(dir) {
            Ok(handle) => handles.push(handle),
            Err(error) => {
                hit = Some(error);
                break;
            }
        }
    }
    assert!(!handles.is_empty());
    assert_eq!(hit, Some(libc::EMFILE));
    assert_eq!(guest.opendir(dir), Err(libc::EMFILE));
    // Non-directory error still wins over EMFILE.
    assert_eq!(guest.opendir(hello), Err(ENOTDIR));

    // Releasing one handle frees enough of the budget for one more OPENDIR.
    let released = handles.pop().unwrap();
    assert_eq!(guest.read(RELEASEDIR, released, 0, 0), (0, Vec::new()));
    let reopened = guest.opendir(dir).unwrap();
    let (error, out) = guest.read(READDIR, reopened, 0, 4096);
    assert_eq!(error, 0);
    assert!(!out.is_empty());
    assert_eq!(guest.opendir(dir), Err(libc::EMFILE));
    // Releasing the same handle twice does not free another slot.
    assert_eq!(guest.read(RELEASEDIR, released, 0, 0), (0, Vec::new()));
    assert_eq!(guest.opendir(dir), Err(libc::EMFILE));

    // Release all handles and check the exact 65,536-entry boundary:
    // 1,022 files plus `.` and `..` make 1,024 entries, so 64 opens fill it.
    handles.push(reopened);
    for handle in handles.drain(..) {
        assert_eq!(guest.read(RELEASEDIR, handle, 0, 0), (0, Vec::new()));
    }
    for i in 1_000..1_022 {
        File::create(many.join(format!("entry-{i}"))).unwrap();
    }
    for _ in 0..64 {
        handles.push(guest.opendir(dir).unwrap());
    }
    assert_eq!(guest.opendir(dir), Err(libc::EMFILE));
}

#[test]
fn open_removed_directories_stop_at_the_listing_bound() {
    const BOUND: usize = 1 << 16;
    let tree = Tree::new("cow-open-removed-dirs");
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let made = guest.mkdir(1, b"made").unwrap();
    assert_eq!(guest.remove(RMDIR, 1, b"made"), 0);
    // Each one counts, though it lists nothing.
    let opened = (0..=BOUND).map_while(|_| guest.opendir(made).ok());
    let handles: Vec<_> = opened.collect();
    assert_eq!(handles.len(), BOUND);
    assert_eq!(guest.opendir(made), Err(libc::EMFILE));
    guest.release(handles[0]);
    assert!(guest.opendir(made).is_ok());
}

// spec(SHARE): In a copy-on-write share, a file or a directory keeps its inode number, even once the agent changes or renames it.
#[test]
fn a_file_or_a_directory_keeps_its_inode_number() {
    let tree = Tree::new("cow-inodes");
    // The guest sees a copy of `.git`, but the objects live.
    fs::create_dir_all(tree.root.join(".git/objects")).unwrap();
    fs::write(tree.root.join("unwritten.txt"), INSIDE).unwrap();
    let mut guest = Guest::cow(&tree.root, &pending(&tree));
    let made = guest.mkdir(1, b"made").unwrap();
    let (file, handle) = guest.create(made, b"file", 0).unwrap();
    guest.release(handle);
    for node in [file, made] {
        guest.call(FORGET, node, &u64::MAX.to_le_bytes());
    }
    let paths = [
        "",
        "hello.txt",
        "unwritten.txt",
        "link",
        "dir",
        "dir/nested.txt",
        "made",
        "made/file",
        ".git",
        ".git/objects",
    ];
    let before = paths.map(|path| guest.inode_of(path));
    let different: BTreeSet<_> = before.iter().collect();
    assert_eq!(different.len(), paths.len(), "{before:?}");
    let list = |guest: &mut Guest, path: &str| {
        let node = guest.walk(path).unwrap();
        guest.list_inodes(node)
    };
    let unchanged = |guest: &mut Guest, paths: [&str; 10]| {
        assert_eq!(paths.map(|path| guest.inode_of(path)), before);
        for (path, inode) in paths.into_iter().zip(before).skip(1) {
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            assert_eq!(list(guest, parent)[name], inode, "{path}");
        }
        // Each directory, and the one above it.
        for (at, above) in [(0, 0), (4, 0), (6, 0), (8, 0), (9, 8)] {
            let listed = list(guest, paths[at]);
            assert_eq!(listed["."], before[at], "{}", paths[at]);
            assert_eq!(listed[".."], before[above], "{}", paths[at]);
        }
    };
    unchanged(&mut guest, paths);

    // The agent writes each file, first beneath your directory, which has
    // no change of its own then, and changes each directory.
    for path in ["dir/nested.txt", "hello.txt", "made/file"] {
        guest.overwrite(path, b"the agent's").unwrap();
        unchanged(&mut guest, paths);
    }
    for path in ["dir", "made", ".git", ".git/objects"] {
        let node = guest.walk(path).unwrap();
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, 0o700), 0);
        unchanged(&mut guest, paths);
    }

    // A rename copies a file that the agent hasn't written.
    let mut moved = paths;
    for (at, from, to) in [
        (1, "hello.txt", "moved.txt"),
        (2, "unwritten.txt", "moved-unwritten.txt"),
        (3, "link", "moved-link"),
        (6, "made", "moved"),
    ] {
        assert_eq!(guest.rename(1, from.as_bytes(), 1, to.as_bytes(), 0), 0);
        moved[at] = to;
    }
    moved[7] = "moved/file";
    unchanged(&mut guest, moved);

    // Your own file, which you move from under the agent's copy, is another.
    fs::rename(tree.root.join("hello.txt"), tree.root.join("yours.txt")).unwrap();
    assert!(!before.contains(&guest.inode_of("yours.txt")));
}

// spec(SHARE): In a copy-on-write share, when the agent changes or renames a file that has other hard links, the file keeps its inode number, and the other links get a new one.
#[test]
fn a_changed_file_and_its_other_hard_links_have_different_inode_numbers() {
    for renames in [false, true] {
        let tree = Tree::new("cow-inodes-linked");
        fs::hard_link(tree.root.join("hello.txt"), tree.root.join("link.txt")).unwrap();
        let mut guest = Guest::cow(&tree.root, &pending(&tree));
        let shared = guest.inode_of("hello.txt");
        assert_eq!(guest.inode_of("link.txt"), shared);
        let changed = match renames {
            true => {
                assert_eq!(guest.rename(1, b"hello.txt", 1, b"moved.txt", 0), 0);
                "moved.txt"
            }
            false => {
                guest.overwrite("hello.txt", b"the agent's").unwrap();
                "hello.txt"
            }
        };
        assert_eq!(guest.inode_of(changed), shared);
        let link = guest.inode_of("link.txt");
        assert_ne!(link, shared);
        guest.overwrite("link.txt", b"the agent's").unwrap();
        assert_eq!(guest.inode_of("link.txt"), link);
        assert_eq!(guest.inode_of(changed), shared);
    }
}
