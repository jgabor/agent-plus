//! The disk that holds the guest's init, which the kernel mounts as its first
//! root.
//!
//! The init is all of `ap`, and a guest runs a part of it. The guest's kernel
//! reads the init from this disk as it runs, so the guest's memory holds only
//! what ran of it. On Linux the disk reads it from `ap`'s own file, so an idle
//! run costs nothing for the rest. On macOS, where `ap` has the guest's `ap`
//! inside, its process holds one unpacked copy.

use std::io;
use std::ops::Range;
use std::os::fd::RawFd;

use guest::MOUNTS;
use guest::linux::UPPER;
use vmm::block::Disk;

use super::INIT_PATH;

/// One thing to put on the init's disk. A path is relative to its root, and
/// the disk gets the directories above it too.
#[derive(Clone, Copy)]
pub enum Entry<'a> {
    File {
        path: &'a str,
        mode: u16,
        contents: &'a [u8],
    },
    Symlink {
        path: &'a str,
        target: &'a str,
    },
}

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
        let mut root = erofs::Dir::empty();
        let program = erofs::Node::File(erofs::File {
            mode: 0o755,
            size: init_size,
            content: Box::new(io::empty()),
        });
        root.put(INIT_PATH, program)?;
        for entry in files {
            let (path, node) = match *entry {
                Entry::File {
                    path,
                    mode,
                    contents,
                } => (path, crate::source::file(mode, Vec::from(contents))),
                Entry::Symlink { path, target } => {
                    let link = erofs::Symlink {
                        mode: 0o777,
                        target: target.into(),
                    };
                    (path, erofs::Node::Symlink(link))
                }
            };
            if root.put(path, node)?.is_some() {
                return Err(invalid(format!("the init's disk has two of {path:?}")));
            }
        }
        let targets = MOUNTS.iter().filter_map(|mount| mount.target.to_str().ok());
        for path in targets.chain([UPPER]) {
            root.make(path)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// The disk's bytes, read `step` at a time.
    fn read(disk: &InitDisk, step: usize) -> Vec<u8> {
        let mut bytes = vec![0xff; disk.size().unwrap() as usize];
        for (index, piece) in bytes.chunks_mut(step).enumerate() {
            disk.read_at(piece, (index * step) as u64).unwrap();
        }
        bytes
    }

    #[test]
    fn the_disk_holds_the_init_each_file_and_what_the_init_mounts_on() {
        let init: Vec<u8> = (0..10_000_u32).map(|at| at as u8).collect();
        let files = [
            Entry::File {
                path: "a/before",
                mode: 0o600,
                contents: b"one",
            },
            Entry::File {
                path: "z",
                mode: 0o644,
                contents: b"two",
            },
            Entry::Symlink {
                path: "usr/bin/ap",
                target: INIT_PATH,
            },
        ];
        let disk = InitDisk::new(Box::new(init.clone()), &files).unwrap();
        let whole = read(&disk, 1 << 20);
        for step in [512, 1000, 4096] {
            assert!(read(&disk, step) == whole, "{step} bytes at a time");
        }

        let image = || Cursor::new(whole.as_slice());
        let file = |path: &str| erofs::read_file(&mut image(), path.as_bytes()).unwrap();
        assert!(file("init") == Some(init));
        assert_eq!(file("a/before"), Some(b"one".to_vec()));
        assert_eq!(file("z"), Some(b"two".to_vec()));
        let directory = |path: &str| erofs::read_dir(&mut image(), path.as_bytes()).unwrap();
        assert_eq!(directory("usr/bin"), Some(vec![b"ap".to_vec()]));
        for path in ["proc", "sys", "dev", "tmp", "upper"] {
            assert!(directory(path).is_some(), "{path}");
        }
    }

    #[test]
    fn an_empty_init_and_a_path_given_twice_are_refused() {
        let refused = |init: &[u8], files: &[Entry]| {
            let disk = InitDisk::new(Box::new(init.to_vec()), files);
            disk.err().unwrap().to_string()
        };
        let file = |path| Entry::File {
            path,
            mode: 0o644,
            contents: b"file",
        };
        assert_eq!(refused(b"", &[]), "the init is empty");
        for path in ["init", "/init"] {
            let error = refused(b"init", &[file(path)]);
            assert!(error.contains("has two of"), "{path}: {error}");
        }
        for path in ["init/below", "tmp"] {
            let error = refused(b"init", &[file(path)]);
            assert!(error.contains("isn't a directory"), "{path}: {error}");
        }
    }
}
