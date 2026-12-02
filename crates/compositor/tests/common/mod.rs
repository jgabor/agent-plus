//! What the tests that talk to the compositor share. Each test crate uses
//! only some of it.

#![allow(dead_code, reason = "each test binary uses only some of this module")]

use compositor::{Headless, Socket};
use std::ops::Deref;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::{fs, process};

/// The name of the compositor's socket in its directory.
pub const SOCKET: &str = "wayland-0";

/// An empty directory, reached through a short link, because a socket
/// address holds about 104 bytes, fewer than a deep checkout's target
/// directory needs.
pub struct Directory {
    path: PathBuf,
    /// The short way to the directory.
    pub link: PathBuf,
}

impl Directory {
    pub fn new(name: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let link = PathBuf::from(format!("/tmp/{name}-{}", process::id()));
        let _ = fs::remove_file(&link);
        symlink(&path, &link).unwrap();
        Self { path, link }
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.link);
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// The compositor, serving clients on [`SOCKET`] in a directory of its own.
pub struct Compositor {
    pub directory: Directory,
    headless: Headless,
}

impl Compositor {
    /// Starts the compositor, which takes clients once this returns.
    pub fn start(name: &str) -> Self {
        let directory = Directory::new(name);
        let socket = Socket::bind(&directory.link.join(SOCKET)).unwrap();
        Self {
            directory,
            headless: Headless::serve(socket),
        }
    }

    /// Stops the compositor, and checks that it stopped without an error.
    pub fn stop(self) {
        self.headless.stop().unwrap();
    }
}

impl Deref for Compositor {
    type Target = Headless;

    fn deref(&self) -> &Headless {
        &self.headless
    }
}
