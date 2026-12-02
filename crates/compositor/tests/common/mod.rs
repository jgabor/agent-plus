//! What the tests that talk to the compositor share. Each test crate uses
//! only some of it.

#![allow(dead_code, reason = "each test binary uses only some of this module")]

use compositor::{Request, Socket, WindowInfo};
use smithay::reexports::calloop::channel::{self, Sender};
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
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

/// The compositor, serving clients on [`SOCKET`] in a directory of its own
/// on another thread.
pub struct Compositor {
    pub directory: Directory,
    requests: Sender<Request>,
    server: JoinHandle<io::Result<()>>,
}

impl Compositor {
    /// Starts the compositor, which takes clients once this returns.
    pub fn start(name: &str) -> Self {
        let directory = Directory::new(name);
        let socket = Socket::bind(&directory.link.join(SOCKET)).unwrap();
        let (requests, channel) = channel::channel();
        let server = thread::spawn(move || socket.serve(channel));
        Self {
            directory,
            requests,
            server,
        }
    }

    /// Asks the compositor for its windows, after everything it already has.
    pub fn windows(&self) -> Vec<WindowInfo> {
        let (reply, answer) = mpsc::channel();
        self.requests.send(Request::Windows(reply)).unwrap();
        answer.recv().unwrap()
    }

    /// Asks the compositor what the buffer of its window at `at` shows,
    /// after everything it already has.
    pub fn pixels(&self, at: usize) -> Option<Vec<u8>> {
        let (reply, answer) = mpsc::channel();
        self.requests.send(Request::Pixels(at, reply)).unwrap();
        answer.recv().unwrap()
    }

    /// Hands the compositor these events, as from the keyboard and the
    /// pointer.
    pub fn input(&self, events: Vec<compositor::input::Event>) {
        self.requests.send(Request::Input(events)).unwrap();
    }

    /// Asks the compositor's window at `at` to close.
    pub fn close(&self, at: usize) {
        self.requests.send(Request::Close(at)).unwrap();
    }

    /// Stops the compositor, and checks that it stopped without an error.
    pub fn stop(self) {
        drop(self.requests);
        self.server.join().unwrap().unwrap();
    }
}
