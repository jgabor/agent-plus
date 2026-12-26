//! A server holds a descriptor for each file the guest looked up, so it
//! raises its limit on open files, whatever limit the process started with.
//! What it reads as it starts can be nested deeper than that limit.

#![cfg(target_os = "linux")]

mod guest;

use guest::*;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::os::fd::{IntoRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// The most files the server's process can raise its limit to, or nothing
/// to leave that as it is, then the share's mode and each of its
/// directories, one to a line, for the process that a test starts. The
/// limit belongs to the whole process, so no test changes its own.
const ARGS: &str = "AP_SHARE_DESCRIPTORS_ARGS";
/// The limit on open files that a server starts with.
const LIMIT: libc::rlim_t = 256;
/// More files, or directories each in the one before, than [`LIMIT`].
const MORE: usize = 300;

/// The share server's process, when a test below starts this program again
/// with [`ARGS`] set. It runs before the test harness, so that it is the
/// process's only thread, as it is in `ap`. Its standard input is the
/// socket.
#[used]
#[unsafe(link_section = ".init_array")]
static SERVER_PROCESS: extern "C" fn() = server_process;

extern "C" fn server_process() {
    guest::server_process(ARGS, |args| {
        let mut args = args.lines();
        limit(args.next().unwrap().parse().ok());
        let mode = OsString::from(args.next().unwrap());
        let directories = args.map(|directory| {
            let directory = File::open(directory).unwrap().into_raw_fd();
            OsString::from(directory.to_string())
        });
        share::main(&[mode].into_iter().chain(directories).collect::<Vec<_>>())
    });
}

/// Limits this process to [`LIMIT`] open files, which it can raise to
/// `most`, or if that is `None`, as far as it could before.
fn limit(most: Option<libc::rlim_t>) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls read or write only `limit`.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
        limit.rlim_cur = LIMIT;
        limit.rlim_max = most.unwrap_or(limit.rlim_max);
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
    }
}

/// A guest of a server in a process of its own, which starts with the limit
/// that [`limit`] sets, and serves the share of `directories` in `mode`.
fn limited(most: Option<libc::rlim_t>, mode: &str, directories: &[&Path]) -> (Guest, Child) {
    let most = most.map(|most| most.to_string()).unwrap_or_default();
    let mut args = format!("{most}\n{mode}");
    for directory in directories {
        args += &format!("\n{}", directory.display());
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

#[test]
fn a_server_looks_up_more_files_than_its_starting_limit() {
    let tree = Tree::new("descriptors");
    for file in 0..MORE {
        fs::write(tree.root.join(format!("file{file}")), INSIDE).unwrap();
    }
    let (mut guest, mut server) = limited(None, "ro", &[&tree.root]);
    for file in 0..MORE {
        let name = format!("file{file}");
        assert!(guest.lookup(1, name.as_bytes()).is_ok(), "{name}");
    }
    drop(guest);
    assert!(server.wait().unwrap().success());
}

/// From #3431: the server held a directory open for each level it went down
/// in kept state. It can't raise its limit here, so it can't hold them.
#[test]
fn a_server_starts_on_kept_state_nested_deeper_than_its_limit() {
    let dir = state("deep");
    let deepest = vec!["d"; MORE].join("/");
    fs::create_dir_all(dir.join("tree").join(&deepest)).unwrap();
    // Each name takes two bytes with the slash before it.
    let records = (0..MORE).map(|above| format!("DIR \"{}\" 755\n", &deepest[..2 * above + 1]));
    fs::write(dir.join("records"), records.collect::<String>()).unwrap();
    // What a server that stopped left with no record, which the next one
    // removes wherever it is, and however deep it goes.
    let left = dir.join("tree").join(&deepest).join("left");
    fs::write(&left, INSIDE).unwrap();
    let left_deep = dir.join("tree/left");
    fs::create_dir_all(left_deep.join(&deepest)).unwrap();
    fs::write(left_deep.join("d/file"), INSIDE).unwrap();

    let (mut guest, mut server) = limited(Some(LIMIT), "state", &[&dir]);
    let node = guest.walk(&deepest).unwrap();
    assert!(!left.exists() && !left_deep.exists());
    assert!(guest.mkdir(node, b"left").is_ok());
    drop(guest);
    assert!(server.wait().unwrap().success());
}

/// A server copies your `.git` before it serves, and holds each directory
/// that it is in open.
#[test]
fn a_server_raises_its_limit_before_it_copies_a_deep_git_directory() {
    let tree = Tree::new("descriptors-git");
    let refs = format!(".git/refs/{}", vec!["d"; MORE].join("/"));
    fs::create_dir_all(tree.root.join(&refs)).unwrap();
    let pending = tree.base.join("pending");
    fs::create_dir(&pending).unwrap();

    let (mut guest, mut server) = limited(None, "cow", &[&tree.root, &pending]);
    assert!(guest.walk(&refs).is_ok());
    drop(guest);
    assert!(server.wait().unwrap().success());
}
