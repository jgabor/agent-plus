//! The compositor, for a guest whose initramfs is its root. It links
//! libxkbcommon, so the guest gets the host's: the dynamic loader the
//! compositor was linked for, each library that `ldd` finds for it, the
//! loader's cache, and the XKB keymaps, each at the path the host has it at.
//! The compositor then runs by its own path, with no environment, as it does
//! from an OS layer. All of it lives in `t1`, and none of it in `ap`.

use crate::guest_binary;
use std::fs;
use std::path::Path;
use std::process::Command;
use vmm::initramfs::Entry;

/// Where libxkbcommon finds its keymaps on the hosts that run the gate.
const XKB: &str = "/usr/share/X11/xkb";
/// Where the loader looks first for a library, when the host has one.
const LOADER_CACHE: &str = "/etc/ld.so.cache";

/// A file of the initramfs, before it borrows its path and contents.
pub struct File {
    path: String,
    mode: u32,
    contents: Vec<u8>,
}

impl File {
    /// The host's file at `from`, at `to` in the guest.
    fn new(to: &str, mode: u32, from: &Path) -> Self {
        let contents = fs::read(from).unwrap_or_else(|error| panic!("{from:?}: {error}"));
        Self {
            path: to.trim_start_matches('/').to_owned(),
            mode,
            contents,
        }
    }

    pub fn entry(&self) -> Entry<'_> {
        Entry::File {
            path: &self.path,
            mode: self.mode,
            contents: &self.contents,
        }
    }
}

/// The compositor at `compositor` in the guest, and what it needs to run.
pub fn compositor(compositor: &str) -> Vec<File> {
    let built = guest_binary::compositor();
    let mut files = vec![File::new(compositor, 0o755, &built)];
    let listed = Command::new("ldd").arg(&built).output().unwrap();
    assert!(listed.status.success(), "ldd failed on {built:?}");
    for line in String::from_utf8(listed.stdout).unwrap().lines() {
        // `name => /path (address)` for a library, `/path (address)` or
        // `/path => /path (address)` for the loader, and `name (address)` for
        // the vDSO, which the kernel gives.
        let line = line.trim();
        assert!(!line.ends_with("not found"), "the host lacks {line}");
        let (name, path) = line.split_once(" => ").unwrap_or((line, line));
        let path = Path::new(path.split(" (").next().unwrap());
        if name.starts_with('/') {
            // Where the compositor asks for its loader.
            let name = name.split(" (").next().unwrap();
            files.push(File::new(name, 0o755, path));
        } else if path.is_absolute() {
            files.push(File::new(path.to_str().unwrap(), 0o755, path));
        }
    }
    if Path::new(LOADER_CACHE).exists() {
        files.push(File::new(LOADER_CACHE, 0o644, Path::new(LOADER_CACHE)));
    }
    add_tree(&mut files, Path::new(XKB));
    files
}

/// Adds each file under `directory`, following links, at its own path.
fn add_tree(files: &mut Vec<File>, directory: &Path) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if fs::metadata(&path).unwrap().is_dir() {
            add_tree(files, &path);
        } else {
            files.push(File::new(path.to_str().unwrap(), 0o644, &path));
        }
    }
}
