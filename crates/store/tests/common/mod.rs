//! What more than one of the store's tests waits for.

#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

/// Waits until `done` is true, and fails the test after a minute.
pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "{what} took over a minute");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(1));
    }
}

/// Whether this process waits for a lock on the file at `path`, as
/// `/proc/locks` lists a waiter: `1: -> FLOCK  ADVISORY  WRITE <pid>
/// <device>:<inode> ...`. None does while the path names no file.
#[cfg(target_os = "linux")]
pub fn waits_for_a_lock_on(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let inode = match fs::metadata(path) {
        Ok(file) => format!(":{}", file.ino()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(error) => panic!("{error}"),
    };
    let locks = fs::read_to_string("/proc/locks").unwrap();
    let pid = std::process::id().to_string();
    locks.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.get(1) == Some(&"->")
            && fields.get(5) == Some(&pid.as_str())
            && fields.get(6).is_some_and(|file| file.ends_with(&inode))
    })
}
