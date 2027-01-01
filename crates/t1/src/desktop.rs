//! The compositor, for a guest whose init's disk is its root. It links
//! libxkbcommon, and it starts XWayland, which runs `xkbcomp` through
//! `/bin/sh`, so the guest gets the host's: the host's XWayland, `xkbcomp`,
//! and `/bin/sh`, the dynamic loader
//! each program was linked for, each library that `ldd` finds for it, the
//! libraries XWayland loads as it runs, the loader's cache, and the XKB
//! keymaps, each at the path the host has it at.
//! The compositor then runs by its own path, with no environment, as it does
//! from an OS layer. All of it lives in `t1`, and none of it in `ap`.

use crate::guest_binary;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use vmm::initramfs::Entry;

/// Where libxkbcommon finds its keymaps on the hosts that run the gate.
const XKB: &str = "/usr/share/X11/xkb";
/// Where the loader looks first for a library, when the host has one.
const LOADER_CACHE: &str = "/etc/ld.so.cache";
/// XWayland, the keymap compiler it runs, and the shell it runs it with,
/// where the hosts that run the gate have them, and where XWayland looks
/// for them in an OS layer.
const XWAYLAND: [&str; 3] = ["/usr/bin/Xwayland", "/usr/bin/xkbcomp", "/bin/sh"];
/// What XWayland loads as it runs, by the name it asks for. It aborts
/// without libEGL, even when it uses no GPU, as in the guest.
const LOADED: [&str; 1] = ["libEGL.so.1"];

/// A file of the init's disk, before it borrows its path and contents.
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
    let mut files = Vec::new();
    add_program(&mut files, compositor, &guest_binary::compositor());
    for program in XWAYLAND {
        add_program(&mut files, program, Path::new(program));
    }
    for library in LOADED {
        let path = found(library);
        add_program(&mut files, path.to_str().unwrap(), &path);
    }
    if Path::new(LOADER_CACHE).exists() {
        files.push(File::new(LOADER_CACHE, 0o644, Path::new(LOADER_CACHE)));
    }
    add_tree(&mut files, Path::new(XKB));
    // The programs share libraries, and each goes in once.
    files.sort_by(|one, other| one.path.cmp(&other.path));
    files.dedup_by(|one, other| one.path == other.path);
    files
}

/// Adds the host's program at `built`, at `to` in the guest, with the
/// loader and the libraries it needs.
fn add_program(files: &mut Vec<File>, to: &str, built: &Path) {
    files.push(File::new(to, 0o755, built));
    let listed = Command::new("ldd").arg(built).output().unwrap();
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
            // Where the program asks for its loader.
            let name = name.split(" (").next().unwrap();
            files.push(File::new(name, 0o755, path));
        } else if path.is_absolute() {
            files.push(File::new(path.to_str().unwrap(), 0o755, path));
        }
    }
}

/// Where the host's loader finds the library `name`, as its cache says.
fn found(name: &str) -> PathBuf {
    let cached = Command::new("ldconfig").arg("-p").output().unwrap();
    assert!(cached.status.success(), "ldconfig -p failed");
    // `\tname (kind) => /path` for each library, 64-bit ones first.
    let cached = String::from_utf8(cached.stdout).unwrap();
    (cached.lines())
        .filter_map(|line| line.trim().split_once(" => "))
        .find(|(entry, _)| entry.split(' ').next() == Some(name) && entry.contains("x86-64"))
        .map(|(_, path)| PathBuf::from(path))
        .unwrap_or_else(|| panic!("the host lacks {name}"))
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
