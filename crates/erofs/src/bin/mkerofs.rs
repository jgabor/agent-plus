//! `mkerofs [--lower <dir>] [--owner <path>=<uid>:<gid>]... <dir> <image>`
//! writes the tree under `dir` as an EROFS image.
//!
//! The image holds what the writer can: directories, regular files, and
//! symlinks, with their permission bits. Times are zero, and so are owners,
//! except that `--owner` gives a path and everything under it to its owner.
//! Where two rules name a path, the last one wins. A hard link becomes a
//! copy. A device, FIFO, or socket is refused.
//!
//! With `--lower`, the image is a layer that overlayfs puts above that tree:
//! it holds only what differs from it, and the directories above that. A
//! layer can't remove anything, so a path that is only in the lower tree is
//! refused. The lower tree's owners aren't known, so a path that differs
//! only by its owner is left out.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use erofs::{Dir, File, Node, Owner, Symlink};

const USAGE: &str = "usage: mkerofs [--lower <dir>] [--owner <path>=<uid>:<gid>]... <dir> <image>";

fn main() -> ExitCode {
    let Some((dir, lower, owners, image)) = args(std::env::args_os().skip(1)) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match make(&dir, lower.as_deref(), &owners, &image) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mkerofs: {error}");
            ExitCode::FAILURE
        }
    }
}

type Owners = Vec<(Vec<u8>, Owner)>;

/// The tree, the lower tree, the owners, and the image, or `None` for
/// arguments that don't fit [`USAGE`].
fn args(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Option<(PathBuf, Option<PathBuf>, Owners, PathBuf)> {
    let mut lower = None;
    let mut owners = Vec::new();
    let mut paths = Vec::new();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--lower") if lower.is_none() => lower = Some(PathBuf::from(args.next()?)),
            Some("--owner") => owners.push(owner_rule(&args.next()?)?),
            _ => paths.push(PathBuf::from(arg)),
        }
    }
    let [dir, image] = <[PathBuf; 2]>::try_from(paths).ok()?;
    Some((dir, lower, owners, image))
}

/// `<path>=<uid>:<gid>`, with the path relative to the tree.
fn owner_rule(arg: &std::ffi::OsStr) -> Option<(Vec<u8>, Owner)> {
    let (path, ids) = arg.to_str()?.split_once('=')?;
    let (uid, gid) = ids.split_once(':')?;
    let path = path.trim_matches('/').as_bytes().to_vec();
    let owner = Owner {
        uid: uid.parse().ok()?,
        gid: gid.parse().ok()?,
    };
    Some((path, owner))
}

fn make(
    dir: &Path,
    lower: Option<&Path>,
    owners: &Owners,
    image: &Path,
) -> Result<(), erofs::Error> {
    let root = read_dir(dir, b"", lower)?.unwrap_or(Dir {
        mode: mode_of(dir)?,
        entries: BTreeMap::new(),
    });
    let owner = |path: &[u8]| {
        let rule = owners.iter().rev().find(|(dir, _)| {
            path.strip_prefix(&dir[..])
                .is_some_and(|rest| dir.is_empty() || rest.is_empty() || rest[0] == b'/')
        });
        rule.map_or(Owner::ROOT, |(_, owner)| *owner)
    };
    let mut out = BufWriter::new(fs::File::create(image).map_err(|e| at(image, e))?);
    erofs::write_owned(root, &owner, &mut out)?;
    out.flush()?;
    Ok(())
}

/// The directory at `path`, or with `lower`, what differs from it, which is
/// `None` when nothing does.
fn read_dir(path: &Path, name: &[u8], lower: Option<&Path>) -> Result<Option<Dir>, erofs::Error> {
    let mut entries = BTreeMap::new();
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(path).map_err(|e| at(path, e))? {
        let entry = entry.map_err(|e| at(path, e))?;
        let child = entry.path();
        let child_name = join(name, entry.file_name().as_bytes());
        let below = lower.map(|lower| lower.join(entry.file_name()));
        names.insert(entry.file_name());
        let meta = fs::symlink_metadata(&child).map_err(|e| at(&child, e))?;
        let mode = (meta.permissions().mode() & 0o7777) as u16;
        let kind = meta.file_type();
        let below_meta = below.as_deref().and_then(|b| fs::symlink_metadata(b).ok());
        let below_mode = below_meta
            .as_ref()
            .map(|m| (m.permissions().mode() & 0o7777) as u16);
        let node = if kind.is_dir() {
            let below = below.filter(|_| below_meta.as_ref().is_some_and(|m| m.is_dir()));
            match read_dir(&child, &child_name, below.as_deref())? {
                Some(dir) => Node::Dir(dir),
                None => continue,
            }
        } else if kind.is_file() {
            let same = match (&below, &below_meta) {
                (Some(below), Some(m)) if m.is_file() && m.len() == meta.len() => {
                    below_mode == Some(mode) && same_content(&child, below)?
                }
                _ => false,
            };
            if same {
                continue;
            }
            Node::File(File {
                mode,
                size: meta.len(),
                content: Box::new(Lazy::Path(child)),
            })
        } else if kind.is_symlink() {
            let target = fs::read_link(&child).map_err(|e| at(&child, e))?;
            let same = below_meta.as_ref().is_some_and(|m| m.is_symlink())
                && below_mode == Some(mode)
                && below.as_deref().and_then(|b| fs::read_link(b).ok()) == Some(target.clone());
            if same {
                continue;
            }
            Node::Symlink(Symlink {
                mode,
                target: target.into_os_string().into_vec(),
            })
        } else {
            return Err(erofs::Error::Invalid {
                path: child_name,
                reason: "a device, FIFO, or socket can't go in an image",
            });
        };
        entries.insert(entry.file_name().into_vec(), node);
    }
    let mode = mode_of(path)?;
    let Some(lower) = lower else {
        return Ok(Some(Dir { mode, entries }));
    };
    for entry in fs::read_dir(lower).map_err(|e| at(lower, e))? {
        let entry = entry.map_err(|e| at(lower, e))?;
        if !names.contains(&entry.file_name()) {
            return Err(erofs::Error::Invalid {
                path: join(name, entry.file_name().as_bytes()),
                reason: "only the lower tree has it, and a layer can't remove it",
            });
        }
    }
    let same = entries.is_empty() && mode_of(lower)? == mode;
    Ok((!same).then_some(Dir { mode, entries }))
}

fn mode_of(path: &Path) -> io::Result<u16> {
    let meta = fs::symlink_metadata(path).map_err(|e| at(path, e))?;
    Ok((meta.permissions().mode() & 0o7777) as u16)
}

/// Whether two files of the same length hold the same bytes.
fn same_content(a: &Path, b: &Path) -> io::Result<bool> {
    let open = |path: &Path| {
        fs::File::open(path)
            .map(BufReader::new)
            .map_err(|e| at(path, e))
    };
    let (mut a, mut b) = (open(a)?, open(b)?);
    loop {
        let (left, right) = (a.fill_buf()?, b.fill_buf()?);
        let n = left.len().min(right.len());
        if n == 0 {
            return Ok(left.len() == right.len());
        }
        if left[..n] != right[..n] {
            return Ok(false);
        }
        a.consume(n);
        b.consume(n);
    }
}

/// A file opened when the writer first reads it, so that a tree of any size
/// holds one file open at a time.
enum Lazy {
    Path(PathBuf),
    Open(fs::File),
}

impl Read for Lazy {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Lazy::Path(path) = self {
            *self = Lazy::Open(fs::File::open(&*path).map_err(|e| at(path, e))?);
        }
        let Lazy::Open(file) = self else {
            unreachable!("opened above")
        };
        file.read(buf)
    }
}

fn join(path: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = path.to_vec();
    if !out.is_empty() {
        out.push(b'/');
    }
    out.extend(name);
    out
}

fn at(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}
