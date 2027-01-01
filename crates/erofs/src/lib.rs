//! Writes a directory tree as an uncompressed EROFS image, and reads a file,
//! a directory's names, or a tree back from one it wrote.
//!
//! The format follows the kernel's `Documentation/filesystems/erofs.rst` and
//! `fs/erofs/erofs_fs.h`. Every inode is a 32-byte compact inode with its
//! data in whole blocks of its own, and no xattrs. That limits a file or
//! directory to `u32::MAX` bytes, and an image to `u32::MAX` blocks of 4 KiB.
//! Anything larger is refused before a byte is written.
//!
//! The image is a function of the tree, and of the owners [`write_owned`]
//! gives it. Entries are sorted by name, and every time is zero. The tree has
//! no inode numbers: an inode's place in the image is its order in a
//! depth-first walk.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;

/// A directory, with its entries by name.
pub struct Dir {
    /// Permission bits, up to `0o7777`.
    pub mode: u16,
    pub entries: BTreeMap<Vec<u8>, Node>,
}

impl Dir {
    /// A directory that anyone can read, with nothing in it.
    pub fn empty() -> Self {
        Self {
            mode: 0o755,
            entries: BTreeMap::new(),
        }
    }

    /// The directory at `path` below this one, which it makes, with the
    /// directories above it, where they are missing. It is an error when
    /// something else is in the way.
    pub fn make(&mut self, path: &str) -> io::Result<&mut Dir> {
        let mut dir = self;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            let node = (dir.entries.entry(name.as_bytes().to_vec()))
                .or_insert_with(|| Node::Dir(Dir::empty()));
            let Node::Dir(next) = node else {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{name:?} in {path:?} isn't a directory"),
                ));
            };
            dir = next;
        }
        Ok(dir)
    }

    /// Puts `node` at `path` below this directory, with the directories above
    /// it, and returns what was there.
    pub fn put(&mut self, path: &str, node: Node) -> io::Result<Option<Node>> {
        let path = path.trim_end_matches('/');
        let (above, name) = path.rsplit_once('/').unwrap_or(("", path));
        let above = self.make(above)?;
        Ok(above.entries.insert(name.as_bytes().to_vec(), node))
    }
}

pub enum Node {
    Dir(Dir),
    File(File),
    Symlink(Symlink),
}

/// A regular file. `content` must yield exactly `size` bytes.
pub struct File {
    /// Permission bits, up to `0o7777`.
    pub mode: u16,
    pub size: u64,
    pub content: Box<dyn Read>,
}

pub struct Symlink {
    /// Permission bits, up to `0o7777`.
    pub mode: u16,
    pub target: Vec<u8>,
}

/// Who owns an inode. A compact inode holds 16-bit ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    pub uid: u16,
    pub gid: u16,
}

impl Owner {
    pub const ROOT: Owner = Owner { uid: 0, gid: 0 };
}

/// Why an image wasn't written. Only `Content` and `Io` can happen after
/// writing began, and then the output must be thrown away.
#[derive(Debug)]
pub enum Error {
    /// A file or directory is larger than a compact inode can describe.
    TooLarge {
        path: Vec<u8>,
        size: u64,
    },
    /// The image would need more blocks than the superblock can count.
    ImageTooLarge {
        blocks: u64,
    },
    /// A name, mode, or link target the format can't hold.
    Invalid {
        path: Vec<u8>,
        reason: &'static str,
    },
    /// A file's content didn't yield its declared size.
    Content {
        path: Vec<u8>,
        size: u64,
    },
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::TooLarge { path, size } => write!(
                f,
                "{}: {size} bytes is more than the image format holds",
                show(path)
            ),
            Error::ImageTooLarge { blocks } => write!(
                f,
                "the image needs {blocks} blocks, more than the format counts"
            ),
            Error::Invalid { path, reason } => write!(f, "{}: {reason}", show(path)),
            Error::Content { path, size } => {
                write!(f, "{}: the content isn't {size} bytes long", show(path))
            }
            Error::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

/// `path` as an error shows it, with each control character as
/// `\u{<hex>}`, so that a name in a tree from a remote can't drive your
/// terminal when the error is printed.
fn show(path: &[u8]) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let escape = |c: char| match c.is_control() {
        true => format!("\\u{{{:x}}}", u32::from(c)),
        false => c.to_string(),
    };
    String::from_utf8_lossy(path).chars().map(escape).collect()
}

const BLKSZBITS: u8 = 12;
const BLOCK: usize = 1 << BLKSZBITS;
const SUPER_OFFSET: usize = 1024;
const MAGIC: u32 = 0xE0F5_E1E2;
const COMPAT_SB_CHKSUM: u32 = 0x1;
/// `crc32c(~0)` over the magic and a zero checksum, which `super.c` skips.
const CHECKSUM_SEED: u32 = 0x5045_B54A;
const INODE_SIZE: usize = 32;
const DIRENT_SIZE: usize = 12;
const NAME_LEN: usize = 255;
/// `PATH_MAX` less its NUL.
const TARGET_LEN: usize = 4095;
const NULL_ADDR: u32 = u32::MAX;
/// The metadata area starts after the superblock's block, so `nid` 0, the
/// root, is the first inode in block 1.
const META_BLKADDR: u32 = 1;
const S_IFMT: u16 = 0o170000;
const S_IFDIR: u16 = 0o040000;
const S_IFREG: u16 = 0o100000;
const S_IFLNK: u16 = 0o120000;
const FT_REG_FILE: u8 = 1;
const FT_DIR: u8 = 2;
const FT_SYMLINK: u8 = 7;

enum Data {
    Bytes(Vec<u8>),
    Content(Box<dyn Read>, Vec<u8>),
}

struct Inode {
    mode: u16,
    owner: Owner,
    nlink: u16,
    size: u32,
    start: u32,
    data: Data,
}

/// Writes `root` and everything under it to `out` as an EROFS image, with
/// every inode owned by root.
pub fn write(root: Dir, out: &mut dyn Write) -> Result<(), Error> {
    write_owned(root, &|_| Owner::ROOT, out)
}

/// Writes `root` like [`write`], with each inode owned by whoever `owner`
/// names for its path. A path is relative to the root, without a leading
/// `/`, and the root's own is empty.
pub fn write_owned(
    root: Dir,
    owner: &dyn Fn(&[u8]) -> Owner,
    out: &mut dyn Write,
) -> Result<(), Error> {
    write_around(root, owner, None, out).map(drop)
}

/// Writes `root` like [`write`], but leaves out the blocks of the file at
/// `path`, and never reads its content. Returns where in the image they
/// belong, or `None` if there is no such file, or it is empty. The file fills
/// them from their start, and zeros fill the rest of the last one.
pub fn write_without(
    root: Dir,
    path: &[u8],
    out: &mut dyn Write,
) -> Result<Option<Range<u64>>, Error> {
    write_around(root, &|_| Owner::ROOT, Some(path), out)
}

fn write_around(
    root: Dir,
    owner: &dyn Fn(&[u8]) -> Owner,
    left_out: Option<&[u8]>,
    out: &mut dyn Write,
) -> Result<Option<Range<u64>>, Error> {
    let mut inodes = Vec::new();
    plan_dir(root, Vec::new(), 0, owner, &mut inodes)?;

    let meta_blocks = (inodes.len() * INODE_SIZE).div_ceil(BLOCK) as u64;
    let mut next = u64::from(META_BLKADDR) + meta_blocks;
    for inode in &mut inodes {
        inode.start = NULL_ADDR;
        if inode.size > 0 {
            // `next` stays below `NULL_ADDR`, or the check after the loop
            // refuses the image.
            inode.start = next as u32;
            next += u64::from(inode.size).div_ceil(BLOCK as u64);
        }
    }
    if next > u64::from(u32::MAX) {
        return Err(Error::ImageTooLarge { blocks: next });
    }

    out.write_all(&superblock(inodes.len() as u64, next as u32))?;
    let mut meta = vec![0; meta_blocks as usize * BLOCK];
    for (index, (slot, inode)) in meta.chunks_mut(INODE_SIZE).zip(&inodes).enumerate() {
        put16(slot, 4, inode.mode);
        put16(slot, 6, inode.nlink);
        put32(slot, 8, inode.size);
        put32(slot, 16, inode.start);
        // Only for 32-bit stat. The kernel names an inode by its nid.
        put32(slot, 20, (index as u32).wrapping_add(1));
        put16(slot, 24, inode.owner.uid);
        put16(slot, 26, inode.owner.gid);
    }
    out.write_all(&meta)?;

    let mut gap = None;
    for inode in inodes {
        let size = u64::from(inode.size);
        match inode.data {
            Data::Content(_, path) if size > 0 && left_out == Some(path.as_slice()) => {
                let start = u64::from(inode.start) * BLOCK as u64;
                gap = Some(start..start + size.next_multiple_of(BLOCK as u64));
                continue;
            }
            Data::Bytes(bytes) => out.write_all(&bytes)?,
            Data::Content(mut content, path) => {
                let copied = io::copy(&mut (&mut content).take(size), out)?;
                if copied != size || content.read(&mut [0])? != 0 {
                    return Err(Error::Content { path, size });
                }
            }
        }
        let tail = inode.size as usize % BLOCK;
        if tail != 0 {
            out.write_all(&[0; BLOCK][tail..])?;
        }
    }
    Ok(gap)
}

/// Adds `dir` and everything under it to `inodes` in depth-first order, and
/// returns its index, which is also its nid.
fn plan_dir(
    dir: Dir,
    path: Vec<u8>,
    parent: usize,
    owner: &dyn Fn(&[u8]) -> Owner,
    inodes: &mut Vec<Inode>,
) -> Result<usize, Error> {
    check_mode(dir.mode, &path)?;
    let me = inodes.len();
    inodes.push(Inode {
        mode: 0,
        owner: Owner::ROOT,
        nlink: 0,
        size: 0,
        start: 0,
        data: Data::Bytes(Vec::new()),
    });
    let mut dirents = vec![
        (b".".to_vec(), me, FT_DIR),
        (b"..".to_vec(), parent, FT_DIR),
    ];
    let mut subdirs = 0usize;
    for (name, node) in dir.entries {
        let child = join(&path, &name);
        check_name(&name, &child)?;
        let entry = match node {
            Node::Dir(d) => {
                subdirs += 1;
                (plan_dir(d, child, me, owner, inodes)?, FT_DIR)
            }
            Node::File(f) => {
                check_mode(f.mode, &child)?;
                let size = u32::try_from(f.size).map_err(|_| Error::TooLarge {
                    path: child.clone(),
                    size: f.size,
                })?;
                inodes.push(Inode {
                    mode: S_IFREG | f.mode,
                    owner: owner(&child),
                    nlink: 1,
                    size,
                    start: 0,
                    data: Data::Content(f.content, child),
                });
                (inodes.len() - 1, FT_REG_FILE)
            }
            Node::Symlink(s) => {
                check_mode(s.mode, &child)?;
                let reason = if s.target.is_empty() {
                    Some("a link target can't be empty")
                } else if s.target.contains(&0) {
                    Some("a link target can't hold a NUL byte")
                } else if s.target.len() > TARGET_LEN {
                    Some("a link target can't be longer than 4095 bytes")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    return Err(Error::Invalid {
                        path: child,
                        reason,
                    });
                }
                inodes.push(Inode {
                    mode: S_IFLNK | s.mode,
                    owner: owner(&child),
                    nlink: 1,
                    size: s.target.len() as u32,
                    start: 0,
                    data: Data::Bytes(s.target),
                });
                (inodes.len() - 1, FT_SYMLINK)
            }
        };
        dirents.push((name, entry.0, entry.1));
    }
    // `.` and `..` sort among the names, as the kernel's lookup expects.
    dirents.sort_by(|a, b| a.0.cmp(&b.0));
    let bytes = dir_blocks(&dirents);
    let size = u32::try_from(bytes.len()).map_err(|_| Error::TooLarge {
        path: path.clone(),
        size: bytes.len() as u64,
    })?;
    let me_owner = owner(&path);
    let nlink = u16::try_from(2 + subdirs).map_err(|_| Error::Invalid {
        path,
        reason: "a directory can't hold more than 65533 directories",
    })?;
    inodes[me] = Inode {
        mode: S_IFDIR | dir.mode,
        owner: me_owner,
        nlink,
        size,
        start: 0,
        data: Data::Bytes(bytes),
    };
    Ok(me)
}

/// Lays out sorted entries in directory blocks: each block holds its dirents,
/// then their names. A name ends at the next one's offset, or for the last
/// entry in a block, at a NUL or the end of the directory. The last block is
/// cut where its last name ends.
fn dir_blocks(dirents: &[(Vec<u8>, usize, u8)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut first = 0;
    while first < dirents.len() {
        let mut used = 0;
        let mut end = first;
        while end < dirents.len() && used + DIRENT_SIZE + dirents[end].0.len() <= BLOCK {
            used += DIRENT_SIZE + dirents[end].0.len();
            end += 1;
        }
        let block = &dirents[first..end];
        let start = out.len();
        let mut nameoff = DIRENT_SIZE * block.len();
        for (name, nid, file_type) in block {
            out.extend((*nid as u64).to_le_bytes());
            out.extend((nameoff as u16).to_le_bytes());
            out.extend([*file_type, 0]);
            nameoff += name.len();
        }
        for (name, ..) in block {
            out.extend(name);
        }
        if end < dirents.len() {
            out.resize(start + BLOCK, 0);
        }
        first = end;
    }
    out
}

fn superblock(inos: u64, blocks: u32) -> [u8; BLOCK] {
    let mut block = [0; BLOCK];
    let sb = &mut block[SUPER_OFFSET..];
    put32(sb, 0, MAGIC);
    put32(sb, 8, COMPAT_SB_CHKSUM);
    sb[12] = BLKSZBITS;
    // The root's nid, at 14, is 0.
    sb[16..24].copy_from_slice(&inos.to_le_bytes());
    put32(sb, 36, blocks);
    put32(sb, 40, META_BLKADDR);
    let checksum = crc32c(CHECKSUM_SEED, &sb[8..]);
    put32(sb, 4, checksum);
    block
}

fn check_name(name: &[u8], path: &[u8]) -> Result<(), Error> {
    let reason = if name.is_empty() {
        "a name can't be empty"
    } else if name == b"." || name == b".." {
        "a name can't be . or .."
    } else if name.contains(&b'/') || name.contains(&0) {
        "a name can't hold / or a NUL byte"
    } else if name.len() > NAME_LEN {
        "a name can't be longer than 255 bytes"
    } else {
        return Ok(());
    };
    Err(Error::Invalid {
        path: path.to_vec(),
        reason,
    })
}

fn check_mode(mode: u16, path: &[u8]) -> Result<(), Error> {
    if mode & !0o7777 == 0 {
        return Ok(());
    }
    Err(Error::Invalid {
        path: path.to_vec(),
        reason: "a mode holds only permission bits, up to 0o7777",
    })
}

fn join(path: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = path.to_vec();
    if !out.is_empty() {
        out.push(b'/');
    }
    out.extend(name);
    out
}

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// CRC-32C as Linux's `crc32c()` computes it: with the caller's seed and no
/// final inversion.
fn crc32c(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc = CRC_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

/// Reads the regular file at `path` from an image written by [`write`] or
/// [`write_owned`], or returns `None` when `path` is absent or isn't a
/// regular file, or when the image holds what [`write`] doesn't write: a
/// malformed image, or an inode that isn't compact with plain data. It reads
/// only the directories on the way and the file, whatever else `image`
/// holds. An offset that `image` refuses to seek to is an error.
pub fn read_file<R: Read + Seek>(image: &mut R, path: &[u8]) -> io::Result<Option<Vec<u8>>> {
    read(image, path, S_IFREG)
}

/// The names in the directory at `path`, in order and without `.` and `..`,
/// from an image as [`read_file`] reads one, or `None` when `path` isn't a
/// directory there.
pub fn read_dir<R: Read + Seek>(image: &mut R, path: &[u8]) -> io::Result<Option<Vec<Vec<u8>>>> {
    let dirents = read(image, path, S_IFDIR)?.and_then(|data| dirents(&data));
    Ok(dirents.map(|dirents| {
        (dirents.into_iter())
            .map(|(name, _)| name)
            .filter(|name| !matches!(&name[..], b"." | b".."))
            .collect()
    }))
}

/// What an image holds at a path, as [`walk`] gives it. A mode holds
/// permission bits alone.
pub enum Entry<'a> {
    Dir {
        mode: u16,
    },
    /// `content` yields `size` bytes, or fewer if the image is cut short.
    File {
        mode: u16,
        size: u32,
        content: &'a mut dyn Read,
    },
    Symlink {
        target: Vec<u8>,
    },
}

/// Gives `found` what an image that [`write`] or [`write_owned`] wrote holds
/// at `path`, and everything beneath it, each with its path beneath `path`,
/// which is empty for `path` itself. A directory comes before what it holds,
/// which is left out if `found` returns `false` for it. It returns whether
/// `path` is there. An image that holds what [`write`] doesn't write is an
/// error.
pub fn walk<R: Read + Seek>(
    image: &mut R,
    path: &[u8],
    found: &mut dyn FnMut(&[u8], Entry) -> io::Result<bool>,
) -> io::Result<bool> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "the image is malformed");
    let table = Table::read(image)?.ok_or_else(bad)?;
    let Some(nid) = table.find(image, path)? else {
        return Ok(false);
    };
    // `write` gives each inode one name, so a walk that finds more names
    // than there are inodes goes round a loop.
    let mut left = table.inodes;
    let mut next = vec![(Vec::new(), nid)];
    while let Some((path, nid)) = next.pop() {
        left = left.checked_sub(1).ok_or_else(bad)?;
        let inode = table.inode(image, nid)?.ok_or_else(bad)?;
        let mode = inode.mode & !S_IFMT;
        match inode.mode & S_IFMT {
            S_IFDIR => {
                if found(&path, Entry::Dir { mode })? {
                    let data = inode.data(image)?.ok_or_else(bad)?;
                    let dirents = dirents(&data).ok_or_else(bad)?;
                    let named = (dirents.into_iter().rev())
                        .filter(|(name, _)| !matches!(&name[..], b"." | b".."))
                        .map(|(name, nid)| (join(&path, &name), nid));
                    next.extend(named);
                }
            }
            S_IFREG => {
                image.seek(SeekFrom::Start(inode.offset()))?;
                let content = &mut (&mut *image).take(u64::from(inode.size));
                let size = inode.size;
                found(
                    &path,
                    Entry::File {
                        mode,
                        size,
                        content,
                    },
                )?;
            }
            S_IFLNK => {
                let target = inode.data(image)?.ok_or_else(bad)?;
                found(&path, Entry::Symlink { target })?;
            }
            _ => return Err(bad()),
        }
    }
    Ok(true)
}

/// The data of the inode at `path` in `image`, if its type is `kind`.
fn read<R: Read + Seek>(image: &mut R, path: &[u8], kind: u16) -> io::Result<Option<Vec<u8>>> {
    let Some(table) = Table::read(image)? else {
        return Ok(None);
    };
    let Some(nid) = table.find(image, path)? else {
        return Ok(None);
    };
    match table.inode(image, nid)? {
        Some(inode) if inode.mode & S_IFMT == kind => inode.data(image),
        _ => Ok(None),
    }
}

/// Where an image keeps its inodes, from its superblock.
struct Table {
    offset: u64,
    root: u64,
    inodes: u64,
}

impl Table {
    /// Reads it, or returns `None` if `image` isn't one that [`write`]
    /// wrote.
    fn read<R: Read + Seek>(image: &mut R) -> io::Result<Option<Table>> {
        let sb = bytes_at(image, SUPER_OFFSET as u64, 64)?;
        // Every image `write` makes has this block size.
        let sb = sb.filter(|sb| get32(sb, 0) == MAGIC && sb[12] == BLKSZBITS);
        Ok(sb.map(|sb| Table {
            offset: u64::from(get32(&sb, 40)) * BLOCK as u64,
            root: u64::from(get16(&sb, 14)),
            inodes: get64(&sb, 16),
        }))
    }

    /// The inode numbered `nid`, or `None` if there is none of the kind that
    /// [`write`] makes.
    fn inode<R: Read + Seek>(&self, image: &mut R, nid: u64) -> io::Result<Option<Stored>> {
        let at = nid.checked_mul(INODE_SIZE as u64);
        let Some(at) = at.and_then(|at| at.checked_add(self.offset)) else {
            return Ok(None);
        };
        let inode = bytes_at(image, at, INODE_SIZE as u32)?;
        // Format 0 is a compact inode whose data is in whole blocks of its
        // own, the only kind `write` makes.
        let inode = inode.filter(|inode| get16(inode, 0) == 0);
        Ok(inode.map(|inode| Stored {
            mode: get16(&inode, 4),
            size: get32(&inode, 8),
            start: get32(&inode, 16),
        }))
    }

    /// The number of the inode at `path`, or `None` if nothing is there.
    fn find<R: Read + Seek>(&self, image: &mut R, path: &[u8]) -> io::Result<Option<u64>> {
        let mut nid = self.root;
        for want in path.split(|&b| b == b'/').filter(|part| !part.is_empty()) {
            let dir = self.inode(image, nid)?;
            let Some(dir) = dir.filter(|dir| dir.mode & S_IFMT == S_IFDIR) else {
                return Ok(None);
            };
            let found = dir.data(image)?.and_then(|data| {
                (dirents(&data)?.into_iter()).find_map(|(name, nid)| (name == want).then_some(nid))
            });
            match found {
                Some(found) => nid = found,
                None => return Ok(None),
            }
        }
        Ok(Some(nid))
    }
}

/// An inode, as an image holds it.
struct Stored {
    mode: u16,
    size: u32,
    start: u32,
}

impl Stored {
    fn offset(&self) -> u64 {
        u64::from(self.start) * BLOCK as u64
    }

    /// Its data, or `None` past the end of `image`.
    fn data<R: Read + Seek>(&self, image: &mut R) -> io::Result<Option<Vec<u8>>> {
        match self.size {
            0 => Ok(Some(Vec::new())),
            size => bytes_at(image, self.offset(), size),
        }
    }
}

/// The `len` bytes at `offset` in `image`, or `None` past its end.
fn bytes_at<R: Read + Seek>(image: &mut R, offset: u64, len: u32) -> io::Result<Option<Vec<u8>>> {
    image.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    image.take(u64::from(len)).read_to_end(&mut bytes)?;
    Ok((bytes.len() == len as usize).then_some(bytes))
}

/// Each name in a directory's `data`, with its inode's number, in order, or
/// `None` when `data` is malformed.
fn dirents(data: &[u8]) -> Option<Vec<(Vec<u8>, u64)>> {
    let mut found = Vec::new();
    for chunk in data.chunks(BLOCK) {
        if chunk.len() < DIRENT_SIZE {
            return None;
        }
        let nameoff0 = usize::from(get16(chunk, 8));
        if nameoff0 % DIRENT_SIZE != 0 || nameoff0 > chunk.len() {
            return None;
        }
        let count = nameoff0 / DIRENT_SIZE;
        for k in 0..count {
            let entry = &chunk[k * DIRENT_SIZE..(k + 1) * DIRENT_SIZE];
            let start = usize::from(get16(entry, 8));
            let end = if k + 1 < count {
                usize::from(get16(chunk, (k + 1) * DIRENT_SIZE + 8))
            } else {
                let tail = chunk.get(start..)?;
                start + tail.iter().position(|&b| b == 0).unwrap_or(tail.len())
            };
            let name = chunk.get(start..end)?;
            found.push((name.to_vec(), get64(entry, 0)));
        }
    }
    Some(found)
}

fn get16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}

fn get32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn get64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};
