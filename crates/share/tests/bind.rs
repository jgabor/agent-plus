//! A share whose root holds a bind mount. Past the top of a bind mount, the
//! kernel reads a file's path as `/`, so the path of a file the host moved
//! there starts with the path of a root that is `/`. So one test serves
//! `/`, and a file there is past the top of the mount the agent found it
//! through, where no name it knows leads to it.
//!
//! A bind mount also gives a file or a directory a second name with no
//! second link, as vfat's short names do.
//!
//! A mount beneath the root is another filesystem, which numbers its files
//! on its own.
//!
//! Its tests read the whole tree, because they mount file systems, which
//! `confine` can't allow.

#![cfg(target_os = "linux")]

mod guest;

use guest::*;
use std::collections::BTreeSet;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::os::fd::{IntoRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// The share's mode, its root, and each path to bind and where, one to a
/// line, for the server's process. An empty path to bind is a new tmpfs,
/// and one that starts with [`LAYERS`] is the options of an overlayfs.
const ARGS: &str = "AP_SHARE_BIND_ARGS";
const LAYERS: &str = "lowerdir=";

/// The share server's process, when a test below starts this program
/// again with [`ARGS`] set. It runs before the test harness, so that it is
/// the process's only thread, which a user namespace needs. In a mount
/// namespace of its own, it binds each path, and serves the root. Each new
/// tmpfs holds one file, with the name of the directory it is mounted on,
/// and all of them give it, and their root, the same inode numbers. Its
/// standard input is the socket.
#[used]
#[unsafe(link_section = ".init_array")]
static SERVER_PROCESS: extern "C" fn() = server_process;

extern "C" fn server_process() {
    guest::server_process(ARGS, serve);
}

fn serve(args: String) -> u8 {
    let mut args = args.lines();
    let (mode, root) = (args.next().unwrap(), args.next().unwrap());
    // SAFETY: both calls take nothing, and can't fail.
    let me = unsafe { (libc::geteuid(), libc::getegid()) };
    user_namespace(libc::CLONE_NEWNS, me)().unwrap();
    let path = |path: &str| std::ffi::CString::new(path).unwrap();
    let mut fresh = Vec::new();
    while let Some(from) = args.next() {
        let to = args.next().unwrap();
        let (source, target) = (path(from), path(to));
        let none = std::ptr::null();
        let (kind, flags, options) = match from {
            "" => (c"tmpfs".as_ptr(), 0, none),
            _ if from.starts_with(LAYERS) => (c"overlay".as_ptr(), 0, source.as_ptr()),
            _ => (none, libc::MS_BIND, none),
        };
        // SAFETY: each path is a valid string, and so are the type of a new
        // filesystem and its options, if it has any.
        let mounted = unsafe {
            libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                kind,
                flags,
                options.cast(),
            )
        };
        assert_eq!(mounted, 0, "{}", std::io::Error::last_os_error());
        if from.is_empty() {
            let to = Path::new(to);
            let file = to.join(to.file_name().unwrap());
            fs::write(&file, b"").unwrap();
            fresh.push([file_id(to), file_id(&file)]);
        }
    }
    for pair in fresh.windows(2) {
        for (one, other) in pair[0].iter().zip(&pair[1]) {
            assert_ne!(one.0, other.0, "the mounts are one filesystem");
            assert_eq!(one.1, other.1, "the host's inode numbers differ");
        }
    }
    // Opened here, so that it reaches the binds, which are in this
    // namespace alone.
    let root = File::open(root).unwrap().into_raw_fd();
    share::main(&[OsString::from(mode), OsString::from(root.to_string())])
}

/// A guest of the server's process, which serves `root` in `mode` with
/// each pair of paths bound, the first at the second, or a new filesystem
/// mounted there, as [`ARGS`] says.
fn bound(mode: &str, root: &Path, binds: &[(PathBuf, PathBuf)]) -> (Guest, Child) {
    let mut args = format!("{mode}\n{}", root.display());
    for (from, to) in binds {
        args += &format!("\n{}\n{}", from.display(), to.display());
    }
    let (mine, theirs) = UnixStream::pair().unwrap();
    let server = Command::new(env::current_exe().unwrap())
        .env(ARGS, args)
        .stdin(OwnedFd::from(theirs))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    (Guest::over(OwnedFd::from(mine)), server)
}

// spec(SHARE): The agent sees only what is under the share's root.
#[test]
fn a_known_file_the_host_moves_past_a_bind_mount_s_top_and_deletes_shows_no_attributes() {
    let tree = Tree::new("bind");
    let base = tree.base.canonicalize().unwrap();
    let (top, mount) = (base.join("top"), base.join("mount"));
    fs::create_dir(&top).unwrap();
    fs::create_dir(&mount).unwrap();
    fs::write(top.join("known.txt"), INSIDE).unwrap();
    let binds = [(top.clone(), mount.clone())];
    let (mut guest, mut server) = bound("ro", Path::new("/"), &binds);
    let path = |path: &Path| path.to_str().unwrap().to_owned();
    let known = guest.walk(&path(&mount.join("known.txt"))).unwrap();
    let size = |guest: &mut Guest| match guest.call(GETATTR, known, &[0; 16]) {
        (0, out) => Ok(u64::from_le_bytes(out[24..32].try_into().unwrap())),
        (error, _) => Err(error),
    };
    assert_eq!(size(&mut guest), Ok(INSIDE.len() as u64));
    // Out of the bound directory, the file is past the mount's top, where
    // no name beneath the root leads to it.
    let away = base.join("known.txt");
    fs::rename(top.join("known.txt"), &away).unwrap();
    fs::write(&away, CANARY).unwrap();
    assert_eq!(size(&mut guest), Err(ENOENT));
    fs::remove_file(&away).unwrap();
    assert_eq!(size(&mut guest), Err(ENOENT));
    drop(guest);
    assert!(server.wait().unwrap().success());
}

// spec(SHARE): A second name in the same directory for one of these entries is protected as that entry is, such as `AGENTF~1`, the short name that vfat gives `Agentfile`.
#[test]
fn another_name_with_no_link_of_its_own_is_protected() {
    let tree = protected_tree("bind-short-names");
    let root = tree.root.canonicalize().unwrap();
    let files = [
        ("Agentfile", "AGENTF~1"),
        ("Agentfile.lock", "AGENTF~1.LOC"),
        ("worktree/.git", "worktree/GIT~1"),
        (".git/config.worktree", ".git/CONFIG~1.WOR"),
        (".git/worktrees/wt/commondir", ".git/worktrees/wt/COMMON~1"),
    ];
    let directories = [
        (".git", "GIT~1"),
        (".git/hooks", ".git/HOOKS~1"),
        (".git/worktrees", ".git/WORKTR~1"),
    ];
    for (_, short) in files {
        fs::write(root.join(short), b"").unwrap();
    }
    for (_, short) in directories {
        fs::create_dir(root.join(short)).unwrap();
    }
    let binds: Vec<_> = (files.iter().chain(&directories))
        .map(|(name, short)| (root.join(name), root.join(short)))
        .collect();
    let (mut guest, mut server) = bound("rw", &root, &binds);
    let split = |guest: &mut Guest, path: &str| match path.rsplit_once('/') {
        Some((dir, name)) => (guest.walk(dir).unwrap(), name.as_bytes().to_vec()),
        None => (1, path.as_bytes().to_vec()),
    };
    // Each short name is the first one the agent finds the entry by.
    for (name, short) in files {
        assert_eq!(guest.overwrite(short, b"agent"), Err(EPERM), "{short}");
        let node = guest.walk(short).unwrap();
        assert_eq!(guest.setattr(node, FATTR_SIZE, 0, 0), EPERM, "{short}");
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, 0o777), EPERM, "{short}");
        let (parent, last) = split(&mut guest, short);
        assert_eq!(guest.create(parent, &last, 0), Err(EPERM), "{short}");
        assert_eq!(guest.remove(UNLINK, parent, &last), EPERM, "{short}");
        assert_eq!(guest.rename(parent, &last, 1, b"moved", 0), EPERM);
        assert_eq!(guest.rename(1, b"hello.txt", parent, &last, 0), EPERM);
        assert_eq!(fs::read(root.join(name)).unwrap(), b"host", "{name}");
    }
    assert_eq!(guest.remove(RMDIR, 1, b"GIT~1"), EPERM);
    assert_eq!(guest.rename(1, b"GIT~1", 1, b"moved", 0), EPERM);
    // What is protected in a directory is protected by its short name too.
    assert_eq!(guest.overwrite("GIT~1/config", b"agent"), Err(EPERM));
    let git = guest.walk("GIT~1").unwrap();
    assert_eq!(guest.create(git, b"hooks", 0), Err(EPERM));
    let hooks = guest.walk(".git/HOOKS~1").unwrap();
    assert_eq!(guest.create(hooks, b"post-merge", 0), Err(EPERM));
    let worktree = guest.walk(".git/WORKTR~1/wt").unwrap();
    assert_eq!(guest.create(worktree, b"config", 0), Err(EPERM));
    let git = guest.walk(".git").unwrap();
    assert_eq!(guest.rename(1, b"dir", git, b"WORKTR~1", 0), EPERM);
    // The rest of a git directory still changes.
    guest.overwrite("GIT~1/HEAD", b"agent").unwrap();
    assert_eq!(fs::read(root.join(".git/HEAD")).unwrap(), b"agent");
    assert_eq!(fs::read(root.join(".git/config")).unwrap(), b"host");
    drop(guest);
    assert!(server.wait().unwrap().success());
}

// spec(SHARE): In an `ro` or `rw` share, files on different filesystems or btrfs subvolumes of your host never have the same inode number.
// spec(SHARE): In an `ro` or `rw` share, a file on the same filesystem as the share's root keeps the inode number it has on your host, if that is below 2^40.
#[test]
fn files_on_different_filesystems_have_different_inode_numbers() {
    let tree = Tree::new("bind-inodes");
    let root = tree.root.canonicalize().unwrap();
    let [a, b, layers] = ["a", "b", "layers"].map(|name| root.join(name));
    for mount in [&a, &b, &layers] {
        fs::create_dir(mount).unwrap();
    }
    // Each file in this overlayfs is on its layer's filesystem, and the
    // overlayfs lists it with the number it has there.
    let options = format!("{LAYERS}{}:{},xino=off", a.display(), b.display());
    let mounts = [
        (PathBuf::new(), a),
        (PathBuf::new(), b),
        (PathBuf::from(options), layers),
    ];
    let host = |path: &str| file_id(&root.join(path)).1;
    for mode in ["ro", "rw"] {
        let (mut guest, mut server) = bound(mode, &root, &mounts);
        let inode = |guest: &mut Guest, path: &str| {
            let node = guest.walk(path).unwrap();
            let (error, out) = guest.call(GETATTR, node, &[0; 16]);
            assert_eq!(error, 0, "{path}");
            u64::from_le_bytes(out[16..24].try_into().unwrap())
        };
        // Listed first, so that no lookup has told the server of a mount.
        let listed = guest.list_inodes(1);
        assert_eq!((listed["."], listed[".."]), (host("."), host(".")));
        let mut seen = Vec::new();
        for (name, files) in [
            ("a", &["a"][..]),
            ("b", &["b"]),
            ("layers", &["a", "b"]),
            ("dir", &["nested.txt"]),
        ] {
            let directory = inode(&mut guest, name);
            assert_eq!(listed[name], directory, "{mode} {name}");
            seen.push(directory);
            let node = guest.walk(name).unwrap();
            let listed = guest.list_inodes(node);
            assert_eq!(listed["."], directory, "{mode} {name}");
            // The root is on the host's own filesystem, above any mount.
            assert_eq!(listed[".."], host("."), "{mode} {name}");
            for file in files {
                let number = inode(&mut guest, &format!("{name}/{file}"));
                assert_eq!(listed[*file], number, "{mode} {name}/{file}");
                seen.push(number);
            }
        }
        // The root's own filesystem keeps the host's numbers.
        for path in ["dir", "dir/nested.txt"] {
            assert_eq!(inode(&mut guest, path), host(path), "{mode} {path}");
        }
        seen.push(host("."));
        let different: BTreeSet<_> = seen.iter().collect();
        assert_eq!(different.len(), seen.len(), "{mode}: {seen:?}");
        drop(guest);
        assert!(server.wait().unwrap().success());
    }
}
