//! Shares on a disk that fills up, one test at a time and alone in their
//! process, because the limit each sets on file sizes is the whole
//! process's.

#![cfg(target_os = "linux")]

mod guest;

use guest::*;
use share::Mode;
use std::fs;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Held by each test, so that no other runs while one sets a limit.
static ALONE: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lets no file this process writes grow past `size` bytes.
fn limit(size: u64) {
    let limit = libc::rlimit {
        rlim_cur: size,
        rlim_max: libc::RLIM_INFINITY,
    };
    // SAFETY: both calls take only what is passed here.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
}

#[test]
fn a_record_is_a_whole_line_or_none() {
    let _alone = alone();
    let tree = Tree::new("cow-full");
    let pending = tree.base.join("pending");
    let mut guest = Guest::cow(&tree.root, &pending);
    limit(100);
    let mut refused = Vec::new();
    for at in 0..20 {
        let name = format!("file{at}");
        match guest.create(1, name.as_bytes(), 0) {
            Ok((_, handle)) => guest.release(handle),
            Err(_) => refused.push(name),
        }
    }
    limit(libc::RLIM_INFINITY);
    // What failed can be made again.
    for name in &refused {
        let (_, handle) = guest.create(1, name.as_bytes(), 0).unwrap();
        guest.release(handle);
    }
    let (_, handle) = guest.create(1, b"after", 0).unwrap();
    guest.release(handle);
    drop(guest);
    assert!(!refused.is_empty());
    let records = records(&pending);
    for line in &records {
        let words: Vec<_> = line.split(' ').collect();
        let whole = match words[0] {
            "BASE" => words.len() == 3 && words[2] == "none",
            "FILE" => words.len() == 3 && words[2] == "644",
            _ => false,
        };
        assert!(whole && words[1].starts_with('"'), "{line:?}: {records:#?}");
    }
    assert_eq!(records.last().unwrap(), r#"FILE "after" 644"#);
}

#[test]
fn a_removal_whose_record_fails_leaves_the_copy_it_names() {
    let _alone = alone();
    let tree = Tree::new("cow-full-removal");
    let pending = tree.base.join("pending");
    let mut guest = Guest::cow(&tree.root, &pending);
    guest.overwrite("hello.txt", b"the agent's").unwrap();
    let before = records(&pending);
    limit(fs::metadata(pending.join("records")).unwrap().len());
    let refused = guest.remove(UNLINK, 1, b"hello.txt");
    limit(libc::RLIM_INFINITY);
    assert_ne!(refused, 0);
    assert_eq!(records(&pending), before);
    assert_eq!(guest.read_file("hello.txt").unwrap(), b"the agent's");
}

#[test]
fn a_record_that_fails_leaves_another_server_s_records() {
    let _alone = alone();
    let dir = state("full");
    let mut one = Guest::with(&dir, Mode::State);
    let mut two = Guest::with(&dir, Mode::State);
    one.mkdir(1, b"one").unwrap();
    two.mkdir(1, b"two").unwrap();
    limit(fs::metadata(dir.join("records")).unwrap().len());
    let refused = one.mkdir(1, b"refused");
    limit(libc::RLIM_INFINITY);
    assert!(refused.is_err());
    drop((one, two));

    let mut next = Guest::with(&dir, Mode::State);
    let expected = [".", "..", "one", "two"].map(String::from);
    assert_eq!(next.list(1), expected.into());
}
