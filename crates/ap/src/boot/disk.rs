//! The disk that holds the guest's init, which the kernel mounts as its first
//! root.
//!
//! The init is all of `ap`, and a guest runs a part of it. The guest's kernel
//! reads the init from this disk as it runs, so the guest's memory holds only
//! what ran of it, and an idle run costs nothing for the rest.

use std::collections::BTreeMap;
use std::io;
use std::ops::Range;
use std::os::fd::RawFd;

use guest::MOUNTS;
use guest::linux::UPPER;
use vmm::block::Disk;
use vmm::initramfs::Entry;

use super::INIT_PATH;

/// An EROFS image, with the blocks of the init still in the init's own file.
pub struct InitDisk {
    /// The image without the init's blocks.
    image: Vec<u8>,
    init: Box<dyn Disk>,
    init_size: u64,
    /// Where the init's blocks go in the image.
    gap: Range<u64>,
}

impl InitDisk {
    /// A disk with `init` at [`INIT_PATH`], each of `files`, and a directory
    /// for everything that the init mounts before it has a root to write to.
    pub fn new(init: Box<dyn Disk>, files: &[Entry]) -> io::Result<Self> {
        let invalid = |reason: String| io::Error::new(io::ErrorKind::InvalidInput, reason);
        let init_size = init.size()?;
        let mut root = directory();
        let program = erofs::Node::File(erofs::File {
            mode: 0o755,
            size: init_size,
            content: Box::new(io::empty()),
        });
        insert(&mut root, INIT_PATH, program)?;
        for entry in files {
            let (path, node) = match *entry {
                Entry::File {
                    path,
                    mode,
                    contents,
                } => (path, crate::source::file(mode as u16, contents.to_vec())),
                Entry::Symlink { path, target } => {
                    let link = erofs::Symlink {
                        mode: 0o777,
                        target: target.into(),
                    };
                    (path, erofs::Node::Symlink(link))
                }
            };
            insert(&mut root, path, node)?;
        }
        let targets = MOUNTS.iter().filter_map(|mount| mount.target.to_str().ok());
        for path in targets.chain([UPPER]) {
            make_directory(&mut root, path)?;
        }
        let mut image = Vec::new();
        let gap = erofs::write_without(root, INIT_PATH.trim_matches('/').as_bytes(), &mut image)
            .map_err(|error| invalid(error.to_string()))?
            .ok_or_else(|| invalid("the init is empty".to_owned()))?;
        Ok(Self {
            image,
            init,
            init_size,
            gap,
        })
    }
}

impl Disk for InitDisk {
    fn size(&self) -> io::Result<u64> {
        Ok(self.image.len() as u64 + (self.gap.end - self.gap.start))
    }

    fn read_at(&self, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
        let Range { start, end } = self.gap;
        while !buffer.is_empty() {
            // Up to the gap, the init in it, the zeros after the init, and
            // what comes after the gap.
            let init_end = start + self.init_size;
            let until = [start, init_end, end, u64::MAX]
                .into_iter()
                .find(|until| offset < *until)
                .unwrap_or(u64::MAX);
            let len = (until - offset).min(buffer.len() as u64) as usize;
            let (piece, rest) = buffer.split_at_mut(len);
            if offset < start {
                self.image.read_at(piece, offset)?;
            } else if offset < init_end {
                self.init.read_at(piece, offset - start)?;
            } else if offset < end {
                piece.fill(0);
            } else {
                self.image.read_at(piece, offset - (end - start))?;
            }
            offset += len as u64;
            buffer = rest;
        }
        Ok(())
    }

    fn descriptor(&self) -> Option<RawFd> {
        self.init.descriptor()
    }
}

fn directory() -> erofs::Dir {
    erofs::Dir {
        mode: 0o755,
        entries: BTreeMap::new(),
    }
}

/// The directory at `path` under `root`, which is made with each one above it
/// that isn't there.
fn make_directory<'a>(root: &'a mut erofs::Dir, path: &str) -> io::Result<&'a mut erofs::Dir> {
    let names = path.split('/').filter(|name| !name.is_empty());
    let mut at = root;
    for name in names {
        let node = (at.entries.entry(name.as_bytes().to_vec()))
            .or_insert_with(|| erofs::Node::Dir(directory()));
        let erofs::Node::Dir(next) = node else {
            return Err(taken(path));
        };
        at = next;
    }
    Ok(at)
}

/// Puts `node` at `path` under `root`.
fn insert(root: &mut erofs::Dir, path: &str, node: erofs::Node) -> io::Result<()> {
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    let parent = make_directory(root, parent)?;
    match parent.entries.insert(name.as_bytes().to_vec(), node) {
        None => Ok(()),
        Some(_) => Err(taken(path)),
    }
}

fn taken(path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("the init's disk would hold {path:?} twice"),
    )
}
