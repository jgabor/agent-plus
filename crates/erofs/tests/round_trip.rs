//! Reads images back with a reader written from the kernel's
//! `Documentation/filesystems/erofs.rst` and `fs/erofs/erofs_fs.h`, and the
//! checks in `fs/erofs/super.c`, `inode.c`, and `dir.c`.
//!
//! Its tests read the whole tree, because one hashes what the compositor is
//! built from.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Cursor, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use erofs::{Dir, Entry, Error, File, Node, Owner, Symlink};

const SUPER_OFFSET: usize = 1024;
const MAGIC: u32 = 0xE0F5_E1E2;
const COMPAT_SB_CHKSUM: u32 = 0x1;
const NULL_ADDR: u32 = u32::MAX;
const S_IFMT: u16 = 0o170000;
const S_IFDIR: u16 = 0o040000;
const S_IFREG: u16 = 0o100000;
const S_IFLNK: u16 = 0o120000;
const FT_REG_FILE: u8 = 1;
const FT_DIR: u8 = 2;
const FT_SYMLINK: u8 = 7;

/// What a tree holds, in a form both sides can compare.
#[derive(Debug, PartialEq, Eq)]
enum Tree {
    Dir(u16, BTreeMap<Vec<u8>, Tree>),
    File(u16, Vec<u8>),
    Symlink(u16, Vec<u8>),
}

fn to_node(tree: &Tree) -> Node {
    match tree {
        Tree::Dir(mode, entries) => Node::Dir(Dir {
            mode: *mode,
            entries: entries
                .iter()
                .map(|(name, t)| (name.clone(), to_node(t)))
                .collect(),
        }),
        Tree::File(mode, data) => Node::File(file(*mode, data.clone())),
        Tree::Symlink(mode, target) => Node::Symlink(Symlink {
            mode: *mode,
            target: target.clone(),
        }),
    }
}

fn file(mode: u16, data: Vec<u8>) -> File {
    File {
        mode,
        size: data.len() as u64,
        content: Box::new(Cursor::new(data)),
    }
}

fn image(tree: &Tree) -> Vec<u8> {
    let Node::Dir(root) = to_node(tree) else {
        panic!("the root is a directory");
    };
    let mut out = Vec::new();
    erofs::write(root, &mut out).expect("write the image");
    out
}

/// CRC-32C as Linux's `crc32c()` computes it: reflected, with the caller's
/// seed and no final inversion. Bitwise, so it shares no table with the
/// writer.
fn crc32c(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
        }
    }
    crc
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

struct Reader<'a> {
    img: &'a [u8],
    block: usize,
    meta: usize,
    seen: usize,
    cover: Cover,
    /// Each inode's user and group id, by its path.
    owners: BTreeMap<Vec<u8>, (u16, u16)>,
}

/// What the seeded trees exercised, so a change to the generator can't
/// quietly stop covering a case.
#[derive(Default)]
struct Cover {
    empty_files: usize,
    block_files: usize,
    multi_block_dirs: usize,
    longest_name: usize,
    deepest: usize,
}

impl Reader<'_> {
    fn read(img: &[u8]) -> Tree {
        Self::read_covering(img).0
    }

    fn read_covering(img: &[u8]) -> (Tree, Cover) {
        let (tree, cover, owners) = Self::read_all(img);
        assert!(
            owners.values().all(|owner| *owner == (0, 0)),
            "root owns every inode: {owners:?}"
        );
        (tree, cover)
    }

    fn read_all(img: &[u8]) -> (Tree, Cover, BTreeMap<Vec<u8>, (u16, u16)>) {
        let sb = &img[SUPER_OFFSET..];
        assert_eq!(u32_at(sb, 0), MAGIC, "magic");
        let blkszbits = sb[12];
        assert!((9..=12).contains(&blkszbits), "blkszbits {blkszbits}");
        let block = 1usize << blkszbits;
        let compat = u32_at(sb, 8);
        assert_eq!(compat & COMPAT_SB_CHKSUM, COMPAT_SB_CHKSUM, "checksum on");
        // super.c: crc32c(0x5045B54A) over the rest of block 0 after
        // .checksum.
        let len = if block > SUPER_OFFSET {
            block - SUPER_OFFSET
        } else {
            block
        };
        assert_eq!(
            crc32c(0x5045_B54A, &img[SUPER_OFFSET + 8..SUPER_OFFSET + len]),
            u32_at(sb, 4),
            "superblock checksum"
        );
        assert_eq!(sb[13], 0, "sb_extslots");
        assert_eq!(u32_at(sb, 80), 0, "feature_incompat");
        assert_eq!(sb[90], 0, "dirblkbits");
        assert_eq!(u64_at(sb, 24), 0, "epoch");
        assert_eq!(u32_at(sb, 32), 0, "fixed_nsec");
        let blocks = u32_at(sb, 36) as usize;
        assert_eq!(blocks * block, img.len(), "blocks count");
        let inos = u64_at(sb, 16) as usize;
        let root = u64::from(u16_at(sb, 14));
        let mut reader = Reader {
            img,
            block,
            meta: u32_at(sb, 40) as usize * block,
            seen: 0,
            cover: Cover::default(),
            owners: BTreeMap::new(),
        };
        let tree = reader.inode(root, root, 0, Vec::new());
        assert_eq!(reader.seen, inos, "inos");
        (tree, reader.cover, reader.owners)
    }

    fn inode(&mut self, nid: u64, parent: u64, depth: usize, path: Vec<u8>) -> Tree {
        self.cover.deepest = self.cover.deepest.max(depth);
        self.seen += 1;
        let at = self.meta + nid as usize * 32;
        let i = &self.img[at..at + 32];
        let format = u16_at(i, 0);
        assert_eq!(format & 1, 0, "compact inode");
        assert_eq!((format >> 1) & 7, 0, "flat plain");
        assert_eq!(format >> 4, 0, "no other format bits");
        assert_eq!(u16_at(i, 2), 0, "no xattrs");
        let mode = u16_at(i, 4);
        let nlink = u16_at(i, 6);
        let size = u32_at(i, 8) as usize;
        assert_eq!(u32_at(i, 12), 0, "mtime");
        let start = u32_at(i, 16);
        self.owners
            .insert(path.clone(), (u16_at(i, 24), u16_at(i, 26)));
        assert_eq!(u32_at(i, 28), 0, "reserved");
        let data = if size == 0 {
            assert_eq!(start, NULL_ADDR, "an empty inode has no blocks");
            &[][..]
        } else {
            let from = start as usize * self.block;
            assert!(from >= self.meta, "data after the superblock");
            &self.img[from..from + size]
        };
        let perm = mode & !S_IFMT;
        match mode & S_IFMT {
            S_IFREG => {
                assert_eq!(nlink, 1, "file nlink");
                self.cover.empty_files += usize::from(size == 0);
                self.cover.block_files += usize::from(size > 0 && size.is_multiple_of(self.block));
                Tree::File(perm, data.to_vec())
            }
            S_IFLNK => {
                assert_eq!(nlink, 1, "symlink nlink");
                assert!(!data.is_empty() && !data.contains(&0), "link target");
                Tree::Symlink(perm, data.to_vec())
            }
            S_IFDIR => {
                self.cover.multi_block_dirs += usize::from(size > self.block);
                let entries = self.dir(nid, parent, data, depth, &path);
                let subdirs = entries
                    .values()
                    .filter(|t| matches!(t, Tree::Dir(..)))
                    .count();
                assert_eq!(usize::from(nlink), 2 + subdirs, "dir nlink");
                Tree::Dir(perm, entries)
            }
            other => panic!("unexpected file type {other:o}"),
        }
    }

    /// Follows `erofs_readdir` and `erofs_fill_dentries`.
    fn dir(
        &mut self,
        nid: u64,
        parent: u64,
        data: &[u8],
        depth: usize,
        path: &[u8],
    ) -> BTreeMap<Vec<u8>, Tree> {
        let mut found = Vec::new();
        // Each block's bytes in use, and its first name's length.
        let mut packing = Vec::new();
        for (index, blk) in data.chunks(self.block).enumerate() {
            let maxsize = blk.len();
            let nameoff0 = usize::from(u16_at(blk, 8));
            assert!(
                nameoff0 != 0 && nameoff0 < self.block && nameoff0.is_multiple_of(12),
                "nameoff0 {nameoff0} in block {index}"
            );
            let count = nameoff0 / 12;
            let before = found.len();
            for k in 0..count {
                let de = &blk[k * 12..k * 12 + 12];
                let nameoff = usize::from(u16_at(de, 8));
                let len = if k + 1 < count {
                    usize::from(u16_at(blk, (k + 1) * 12 + 8)) - nameoff
                } else {
                    assert!(nameoff < maxsize, "last name in the block");
                    blk[nameoff..maxsize]
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(maxsize - nameoff)
                };
                assert!((1..=255).contains(&len), "name length {len}");
                assert!(nameoff + len <= maxsize, "name inside the block");
                let name = blk[nameoff..nameoff + len].to_vec();
                found.push((name, u64_at(de, 0), de[10]));
            }
            let names = found[before..].iter().map(|(n, ..)| n.len());
            packing.push((nameoff0 + names.sum::<usize>(), found[before].0.len()));
        }
        // Not the format's rule, but the writer's: no block could have taken
        // the next entry, and the directory ends where its last name does.
        for pair in packing.windows(2) {
            assert!(pair[0].0 + 12 + pair[1].1 > self.block, "packed blocks");
        }
        let last = packing.last().expect("a directory has a block").0;
        assert_eq!(
            last,
            (data.len() - 1) % self.block + 1,
            "no padding at the end"
        );
        let names: Vec<_> = found.iter().map(|(n, ..)| n.clone()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(names, sorted, "entries strictly sorted by name");
        let mut entries = BTreeMap::new();
        for (name, child, ftype) in found {
            match name.as_slice() {
                b"." => {
                    assert_eq!((child, ftype), (nid, FT_DIR), "dot");
                }
                b".." => {
                    assert_eq!((child, ftype), (parent, FT_DIR), "dot dot");
                }
                _ => {
                    assert!(!name.contains(&b'/') && !name.contains(&0));
                    self.cover.longest_name = self.cover.longest_name.max(name.len());
                    let mut child_path = path.to_vec();
                    if !child_path.is_empty() {
                        child_path.push(b'/');
                    }
                    child_path.extend(&name);
                    let tree = self.inode(child, nid, depth + 1, child_path);
                    let want = match tree {
                        Tree::Dir(..) => FT_DIR,
                        Tree::File(..) => FT_REG_FILE,
                        Tree::Symlink(..) => FT_SYMLINK,
                    };
                    assert_eq!(ftype, want, "file type of {name:?}");
                    entries.insert(name, tree);
                }
            }
        }
        assert_eq!(entries.len() + 2, names.len(), "a directory holds . and ..");
        entries
    }
}

/// xorshift64, so the tests need no dependencies.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }

    fn name(&mut self) -> Vec<u8> {
        let len = match self.below(4) {
            0 => 255,
            1 => 1 + self.below(3) as usize,
            _ => 1 + self.below(40) as usize,
        };
        loop {
            let name: Vec<u8> = (0..len)
                .map(|_| match self.below(3) {
                    // Bytes that sort before and after '.'.
                    0 => b"!-.+_ ~"[self.below(7) as usize],
                    1 => b'a' + self.below(26) as u8,
                    _ => loop {
                        let b = self.next() as u8;
                        if b != 0 && b != b'/' {
                            break b;
                        }
                    },
                })
                .collect();
            if name != b"." && name != b".." {
                return name;
            }
        }
    }

    fn mode(&mut self) -> u16 {
        self.below(0o10000) as u16
    }

    fn tree(&mut self, depth: u32) -> Tree {
        let mut entries = BTreeMap::new();
        let count = match self.below(8) {
            0 => 0,
            // Only where no subdirectory can follow, to keep trees small.
            1 if depth == 3 => 100 + self.below(200),
            _ => self.below(8),
        };
        for _ in 0..count {
            let node = match self.below(if depth < 3 { 4 } else { 3 }) {
                0 => {
                    let len = 1 + self.below(4095) as usize;
                    Tree::Symlink(self.mode(), self.name_bytes(len))
                }
                3 => self.tree(depth + 1),
                _ => {
                    let size = match self.below(6) {
                        0 => 0,
                        1 => 4096,
                        2 => 8192,
                        3 => 4095,
                        _ => self.below(20_000) as usize,
                    };
                    Tree::File(self.mode(), self.bytes(size))
                }
            };
            entries.insert(self.name(), node);
        }
        Tree::Dir(self.mode(), entries)
    }

    fn name_bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| 1 + self.below(255) as u8).collect()
    }
}

#[test]
fn seeded_random_trees_round_trip() {
    let mut total = Cover::default();
    for seed in 1..=400u64 {
        let tree = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15)).tree(0);
        let img = image(&tree);
        let (read, cover) = Reader::read_covering(&img);
        assert_eq!(read, tree, "seed {seed}");
        reads_each_file(&img, &read);
        total.empty_files += cover.empty_files;
        total.block_files += cover.block_files;
        total.multi_block_dirs += cover.multi_block_dirs;
        total.longest_name = total.longest_name.max(cover.longest_name);
        total.deepest = total.deepest.max(cover.deepest);
    }
    assert!(total.empty_files > 0, "empty files");
    assert!(total.block_files > 0, "files that end on a block boundary");
    assert!(
        total.multi_block_dirs > 0,
        "directories of more than one block"
    );
    assert_eq!(total.longest_name, 255, "the longest names");
    assert!(total.deepest >= 3, "nested directories");
}

#[test]
fn the_same_tree_gives_the_same_bytes() {
    for seed in 1..=10u64 {
        let tree = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03)).tree(0);
        assert_eq!(image(&tree), image(&tree), "seed {seed}");
    }
}

#[test]
fn edge_cases_round_trip() {
    let mut big = BTreeMap::new();
    for n in 0..400u32 {
        let name = format!("{n:0>40}").into_bytes();
        big.insert(name, Tree::File(0o644, n.to_le_bytes().to_vec()));
    }
    let entries = BTreeMap::from([
        (b"empty".to_vec(), Tree::File(0o600, Vec::new())),
        (b"one-block".to_vec(), Tree::File(0o644, vec![7; 4096])),
        (b"two-blocks".to_vec(), Tree::File(0o755, vec![9; 8192])),
        (
            b"link".to_vec(),
            Tree::Symlink(0o777, b"one-block".to_vec()),
        ),
        (
            b"long-link".to_vec(),
            Tree::Symlink(0o777, vec![b'x'; 4095]),
        ),
        (b"big".to_vec(), Tree::Dir(0o700, big)),
        (b"empty-dir".to_vec(), Tree::Dir(0o1777, BTreeMap::new())),
        (vec![b'n'; 255], Tree::File(0o4755, b"setuid".to_vec())),
    ]);
    let tree = Tree::Dir(0o755, entries);
    let img = image(&tree);
    let read = Reader::read(&img);
    assert_eq!(read, tree);
    reads_each_file(&img, &read);
}

/// `erofs::walk` gives each path in `tree` once, a directory first, with
/// what it holds, but for a symlink's mode, and gives what is beneath a path
/// as it gives the root.
fn walks_the_tree(img: &[u8], tree: &Tree) {
    fn walk(img: &[u8], path: &[u8]) -> Option<Tree> {
        let mut found: Vec<(Vec<u8>, Tree)> = Vec::new();
        let there = erofs::walk(&mut Cursor::new(img), path, &mut |path, entry| {
            let entry = match entry {
                Entry::Dir { mode } => Tree::Dir(mode, BTreeMap::new()),
                Entry::File {
                    mode,
                    size,
                    content,
                } => {
                    let mut data = Vec::new();
                    content.read_to_end(&mut data)?;
                    assert_eq!(data.len(), size as usize);
                    Tree::File(mode, data)
                }
                Entry::Symlink { target } => Tree::Symlink(0o777, target),
            };
            found.push((path.to_vec(), entry));
            Ok(true)
        });
        if !there.unwrap() {
            assert!(found.is_empty());
            return None;
        }
        // What is in a directory comes after it, so from the last one back
        // each is whole before it goes in the one above.
        while found.len() > 1 {
            let (path, entry) = found.pop().unwrap();
            let slash = path.iter().rposition(|&byte| byte == b'/');
            let (dir, name) = match slash {
                Some(at) => (&path[..at], &path[at + 1..]),
                None => (&b""[..], &path[..]),
            };
            let above = found.iter_mut().rev().find(|(above, _)| above == dir);
            let Some((_, Tree::Dir(_, entries))) = above else {
                panic!("{path:?} has no directory before it");
            };
            assert!(entries.insert(name.to_vec(), entry).is_none(), "{path:?}");
        }
        let (path, root) = found.pop().unwrap();
        assert_eq!(path, b"");
        Some(root)
    }
    fn same(walked: &Tree, tree: &Tree) -> bool {
        match (walked, tree) {
            (Tree::Dir(mode, walked), Tree::Dir(expected, tree)) => {
                mode == expected
                    && walked.keys().eq(tree.keys())
                    && (walked.values().zip(tree.values())).all(|(walked, tree)| same(walked, tree))
            }
            (Tree::Symlink(_, walked), Tree::Symlink(_, tree)) => walked == tree,
            _ => walked == tree,
        }
    }
    assert!(walk(img, b"/").is_some_and(|walked| same(&walked, tree)));
    if let Tree::Dir(_, entries) = tree {
        for (name, entry) in entries {
            let walked = walk(img, name).expect("it is there");
            assert!(same(&walked, entry), "{name:?}");
        }
        assert_eq!(walk(img, b"\0"), None);
        // It goes into no directory that is refused.
        let mut count = 0;
        erofs::walk(&mut Cursor::new(img), b"", &mut |path, _| {
            count += 1;
            Ok(path.is_empty())
        })
        .unwrap();
        assert_eq!(count, 1 + entries.len());
    }
    let refused = erofs::walk(&mut Cursor::new(b"not erofs"), b"", &mut |_, _| Ok(true));
    assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::InvalidData);
}

/// `erofs::read_file` gives each regular file's bytes as the reader here
/// reads them, and nothing for a directory, a link, or a missing name, and
/// `erofs::read_dir` gives each directory's names, and nothing for the rest.
fn reads_each_file(img: &[u8], tree: &Tree) {
    fn file(img: &[u8], path: &[u8]) -> Option<Vec<u8>> {
        erofs::read_file(&mut Cursor::new(img), path).unwrap()
    }
    fn names(img: &[u8], path: &[u8]) -> Option<Vec<Vec<u8>>> {
        erofs::read_dir(&mut Cursor::new(img), path).unwrap()
    }
    fn walk(img: &[u8], tree: &Tree, path: &mut Vec<u8>) {
        let read = file(img, path);
        let listed = match tree {
            Tree::Dir(_, entries) => Some(entries.keys().cloned().collect()),
            _ => None,
        };
        assert_eq!(names(img, path), listed, "{path:?}");
        match tree {
            Tree::File(_, data) => assert_eq!(read.as_ref(), Some(data), "{path:?}"),
            Tree::Symlink(..) => assert_eq!(read, None, "{path:?}"),
            Tree::Dir(_, entries) => {
                assert_eq!(read, None, "{path:?}");
                let len = path.len();
                path.extend_from_slice(b"/\0");
                assert_eq!(file(img, path), None, "{path:?}");
                assert_eq!(names(img, path), None, "{path:?}");
                path.truncate(len);
                for (name, entry) in entries {
                    let len = path.len();
                    path.push(b'/');
                    path.extend_from_slice(name);
                    walk(img, entry, path);
                    path.truncate(len);
                }
            }
        }
    }
    walk(img, tree, &mut Vec::new());
    walks_the_tree(img, tree);
    assert_eq!(file(b"not erofs", b"/a"), None);
    assert_eq!(names(b"not erofs", b"/"), None);
}

#[test]
fn an_empty_root_round_trips() {
    let tree = Tree::Dir(0o755, BTreeMap::new());
    assert_eq!(Reader::read(&image(&tree)), tree);
}

#[test]
fn each_inode_has_the_owner_its_path_is_given() {
    let tree = Tree::Dir(
        0o755,
        BTreeMap::from([(
            b"home".to_vec(),
            Tree::Dir(
                0o755,
                BTreeMap::from([
                    (b"file".to_vec(), Tree::File(0o600, b"data".to_vec())),
                    (b"link".to_vec(), Tree::Symlink(0o777, b"file".to_vec())),
                    (b"dir".to_vec(), Tree::Dir(0o700, BTreeMap::new())),
                ]),
            ),
        )]),
    );
    let Node::Dir(root) = to_node(&tree) else {
        panic!("the root is a directory");
    };
    let owner = |path: &[u8]| match path {
        b"" => Owner { uid: 0, gid: 0 },
        b"home" => Owner { uid: 7, gid: 0 },
        b"home/file" => Owner {
            uid: 1000,
            gid: 1000,
        },
        b"home/link" => Owner { uid: 0, gid: 1000 },
        b"home/dir" => Owner {
            uid: u16::MAX,
            gid: 2,
        },
        other => panic!("no owner asked for {other:?}"),
    };
    let mut img = Vec::new();
    erofs::write_owned(root, &owner, &mut img).expect("write the image");
    let (read, _, owners) = Reader::read_all(&img);
    assert_eq!(read, tree);
    let want = [
        ("", (0, 0)),
        ("home", (7, 0)),
        ("home/file", (1000, 1000)),
        ("home/link", (0, 1000)),
        ("home/dir", (u16::MAX, 2)),
    ];
    let want = want.map(|(path, ids)| (path.as_bytes().to_vec(), ids));
    assert_eq!(owners, BTreeMap::from(want));
}

#[test]
fn the_checksum_seed_is_the_magic_and_a_zero_checksum() {
    // super.c skips .magic and .checksum, and starts from their CRC.
    let mut head = MAGIC.to_le_bytes().to_vec();
    head.extend([0; 4]);
    assert_eq!(crc32c(!0, &head), 0x5045_B54A);
}

#[test]
fn a_path_is_made_below_a_directory_and_never_below_a_file() {
    let node = |data: &[u8]| Node::File(file(0o644, data.to_vec()));
    let mut root = Dir::empty();
    assert!(root.put("/a//b/one", node(b"old")).unwrap().is_none());
    let old = root.put("a/b/one/", node(b"new")).unwrap();
    assert!(matches!(old, Some(Node::File(File { size: 3, .. }))));
    root.make("/a/c//d/").unwrap();
    root.make("").unwrap().mode = 0o700;
    for path in ["a/b/one", "a/b/one/two"] {
        let error = root.make(path).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{path}");
    }
    assert!(root.put("a/b/one/two", node(b"two")).is_err());

    let mut image = Vec::new();
    erofs::write(root, &mut image).unwrap();
    let b = dir(0o755, [("one", text(0o644, "new"))]);
    let c = dir(0o755, [("d", dir(0o755, []))]);
    let a = dir(0o755, [("b", b), ("c", c)]);
    assert_eq!(Reader::read(&image), dir(0o700, [("a", a)]));
}

fn root_with(name: &[u8], node: Node) -> Dir {
    Dir {
        mode: 0o755,
        entries: BTreeMap::from([(name.to_vec(), node)]),
    }
}

/// Writes into a sink that can't grow past one write, so a tree the writer
/// wrongly accepts fails the test instead of filling memory.
fn refused(root: Dir) -> Error {
    let mut out = FirstBlock(Vec::new());
    let err = erofs::write(root, &mut out).expect_err("the writer refuses");
    assert!(
        out.0.is_empty(),
        "nothing is written before a refusal: {err}"
    );
    err
}

#[test]
fn a_file_too_large_for_compact_inodes_is_refused() {
    let size = u64::from(u32::MAX) + 1;
    let root = root_with(
        b"huge",
        Node::File(File {
            mode: 0o644,
            size,
            content: Box::new(io::repeat(0).take(size)),
        }),
    );
    let err = refused(root);
    assert!(matches!(err, Error::TooLarge { .. }), "{err}");
    assert_eq!(
        err.to_string(),
        "huge: 4294967296 bytes is more than the image format holds"
    );
}

#[test]
fn an_image_with_more_blocks_than_the_format_counts_is_refused() {
    let size = u64::from(u32::MAX);
    let entries = (0..4097u32)
        .map(|n| {
            let content: Box<dyn Read> = Box::new(io::repeat(0).take(size));
            let file = File {
                mode: 0o644,
                size,
                content,
            };
            (n.to_string().into_bytes(), Node::File(file))
        })
        .collect();
    let err = refused(Dir {
        mode: 0o755,
        entries,
    });
    assert!(matches!(err, Error::ImageTooLarge { .. }), "{err}");
}

/// Keeps the first block, then fails, so a test can read the superblock of
/// an image too large to write.
struct FirstBlock(Vec<u8>);

impl io::Write for FirstBlock {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.0.is_empty() {
            return Err(io::Error::other("only the first block"));
        }
        self.0.extend(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn an_image_of_exactly_the_most_blocks_is_written() {
    let huge = u64::from(u32::MAX);
    let tree = |last: u64| {
        let entries = (0..4096u64)
            .map(|n| {
                let size = if n == 0 { last } else { huge };
                let content: Box<dyn Read> = Box::new(io::repeat(0).take(size));
                let file = File {
                    mode: 0o644,
                    size,
                    content,
                };
                (n.to_string().into_bytes(), Node::File(file))
            })
            .collect();
        Dir {
            mode: 0o755,
            entries,
        }
    };
    let Error::ImageTooLarge { blocks } = refused(tree(huge)) else {
        panic!("the image is too large");
    };
    let over = (blocks - u64::from(u32::MAX)) * 4096;
    // The largest size that keeps the image at exactly `u32::MAX` blocks.
    let fits = huge + 1 - over;
    let err = refused(tree(fits + 1));
    assert!(
        matches!(err, Error::ImageTooLarge { blocks } if blocks == u64::from(u32::MAX) + 1),
        "{err}"
    );
    let mut out = FirstBlock(Vec::new());
    let err = erofs::write(tree(fits), &mut out).expect_err("the sink fails");
    assert!(matches!(err, Error::Io(_)), "{err}");
    assert_eq!(u32_at(&out.0[SUPER_OFFSET..], 36), u32::MAX, "blocks count");
}

#[test]
fn bad_names_modes_and_targets_are_refused() {
    let f = || Node::File(file(0o644, Vec::new()));
    for name in [&b""[..], b".", b"..", b"a/b", b"a\0b", &[b'n'; 256]] {
        refused(root_with(name, f()));
    }
    refused(root_with(b"f", Node::File(file(0o10644, Vec::new()))));
    refused(Dir {
        mode: 0o40755,
        entries: BTreeMap::new(),
    });
    for target in [&b""[..], b"a\0b", &[b'x'; 4096]] {
        let link = Symlink {
            mode: 0o777,
            target: target.to_vec(),
        };
        refused(root_with(b"l", Node::Symlink(link)));
    }
}

#[test]
fn a_refused_path_prints_with_its_control_characters_escaped() {
    // A name that sets your clipboard when a terminal prints it.
    let link = Symlink {
        mode: 0o777,
        target: Vec::new(),
    };
    let err = refused(root_with(b"\x1b]52;c;eA==\x07", Node::Symlink(link)));
    let shown = err.to_string();
    assert!(!shown.contains(char::is_control), "{shown:?}");
    assert!(shown.starts_with("\\u{1b}]52;c;eA==\\u{7}: "), "{shown:?}");
}

#[test]
fn content_of_the_wrong_length_is_an_error() {
    for (size, data) in [(5, vec![1; 4]), (5, vec![1; 6])] {
        let root = root_with(
            b"f",
            Node::File(File {
                mode: 0o644,
                size,
                content: Box::new(Cursor::new(data)),
            }),
        );
        let mut out = Vec::new();
        let err = erofs::write(root, &mut out).expect_err("wrong length");
        assert!(matches!(err, Error::Content { .. }), "{err}");
    }
}

/// The permission bits of what `path` names, not following a symlink.
fn mode(path: &Path) -> u16 {
    let meta = fs::symlink_metadata(path).expect("metadata");
    (meta.permissions().mode() & 0o7777) as u16
}

/// What `dir` holds on disk, read with `std::fs` alone.
fn on_disk(dir: &Path) -> Tree {
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(dir).expect("read a directory") {
        let path = entry.expect("an entry").path();
        let kind = fs::symlink_metadata(&path).expect("metadata").file_type();
        let tree = if kind.is_dir() {
            on_disk(&path)
        } else if kind.is_symlink() {
            let target = fs::read_link(&path).expect("a link target");
            Tree::Symlink(mode(&path), target.into_os_string().into_vec())
        } else {
            assert!(kind.is_file(), "{} is a regular file", path.display());
            Tree::File(mode(&path), fs::read(&path).expect("read a file"))
        };
        let name = path.file_name().expect("a name").as_bytes().to_vec();
        entries.insert(name, tree);
    }
    Tree::Dir(mode(dir), entries)
}

/// A new, empty directory for one test, under Cargo's scratch directory.
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if dir.exists() {
        fs::remove_dir_all(&dir).expect("clear the scratch directory");
    }
    fs::create_dir_all(&dir).expect("make the scratch directory");
    dir
}

fn mkerofs(args: &[&OsStr]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mkerofs"))
        .args(args)
        .output()
        .expect("run mkerofs")
}

#[test]
fn mkerofs_writes_a_directory_as_it_is_on_disk() {
    let scratch = scratch("mkerofs-tree");
    let tree = scratch.join("tree");
    let put = |path: &str, data: &[u8], mode: u32| {
        let path = tree.join(path);
        fs::write(&path, data).expect("write a file");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod");
    };
    fs::create_dir_all(tree.join("usr/bin")).expect("mkdir");
    fs::create_dir(tree.join("tmp")).expect("mkdir");
    fs::create_dir(tree.join("empty")).expect("mkdir");
    put("usr/bin/su", b"setuid", 0o4755);
    put("usr/bin/empty", b"", 0o644);
    put("usr/bin/two-blocks", &[3; 8193], 0o755);
    put("secret", b"only the owner", 0o600);
    fs::hard_link(tree.join("usr/bin/su"), tree.join("usr/bin/su-again")).expect("hard link");
    std::os::unix::fs::symlink("usr/bin", tree.join("bin")).expect("symlink");
    std::os::unix::fs::symlink("/nowhere", tree.join("dangling")).expect("symlink");
    // APFS refuses a name that isn't UTF-8.
    #[cfg(target_os = "linux")]
    fs::write(
        tree.join(std::ffi::OsStr::from_bytes(b"\xffname")),
        b"not UTF-8",
    )
    .expect("write");
    fs::set_permissions(tree.join("tmp"), fs::Permissions::from_mode(0o1777)).expect("chmod");
    fs::set_permissions(tree.join("empty"), fs::Permissions::from_mode(0o700)).expect("chmod");

    let image = scratch.join("image");
    let run = mkerofs(&[tree.as_os_str(), image.as_os_str()]);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let read = Reader::read(&fs::read(&image).expect("read the image"));
    assert_eq!(read, on_disk(&tree));
    let Tree::Dir(_, root) = &read else {
        panic!("the root is a directory")
    };
    let Some(Tree::Dir(_, bin)) = root.get(&b"usr"[..]).and_then(|usr| match usr {
        Tree::Dir(_, usr) => usr.get(&b"bin"[..]),
        _ => None,
    }) else {
        panic!("usr/bin is a directory")
    };
    assert_eq!(
        bin.get(&b"su-again"[..]),
        Some(&Tree::File(0o4755, b"setuid".to_vec())),
        "a hard link is a copy"
    );
}

#[test]
fn mkerofs_refuses_a_fifo() {
    let scratch = scratch("mkerofs-fifo");
    let tree = scratch.join("tree");
    fs::create_dir(&tree).expect("mkdir");
    let made = Command::new("mkfifo")
        .arg(tree.join("fifo"))
        .status()
        .expect("run mkfifo");
    assert!(made.success(), "mkfifo");
    let run = mkerofs(&[tree.as_os_str(), scratch.join("image").as_os_str()]);
    assert!(!run.status.success(), "a FIFO is refused");
    assert_eq!(
        String::from_utf8_lossy(&run.stderr),
        "mkerofs: fifo: a device, FIFO, or socket can't go in an image\n"
    );
}

/// Writes `tree` at `path`, which must not exist yet.
fn put_tree(path: &Path, tree: &Tree) {
    match tree {
        Tree::Dir(mode, entries) => {
            fs::create_dir(path).expect("mkdir");
            for (name, entry) in entries {
                put_tree(&path.join(std::ffi::OsStr::from_bytes(name)), entry);
            }
            fs::set_permissions(path, fs::Permissions::from_mode(u32::from(*mode))).expect("chmod");
        }
        Tree::File(mode, data) => {
            fs::write(path, data).expect("write a file");
            fs::set_permissions(path, fs::Permissions::from_mode(u32::from(*mode))).expect("chmod");
        }
        Tree::Symlink(_, target) => {
            std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), path).expect("symlink");
        }
    }
}

/// What overlayfs shows with `upper` above `lower`: a directory in both
/// holds both, and anything else in `upper` hides what `lower` has there.
fn overlay(lower: Tree, upper: Tree) -> Tree {
    match (lower, upper) {
        (Tree::Dir(_, mut below), Tree::Dir(mode, above)) => {
            for (name, entry) in above {
                let merged = match below.remove(&name) {
                    Some(under) => overlay(under, entry),
                    None => entry,
                };
                below.insert(name, merged);
            }
            Tree::Dir(mode, below)
        }
        (_, upper) => upper,
    }
}

fn dir<const N: usize>(mode: u16, entries: [(&str, Tree); N]) -> Tree {
    let entries = entries.map(|(name, tree)| (name.as_bytes().to_vec(), tree));
    Tree::Dir(mode, BTreeMap::from(entries))
}

fn text(mode: u16, data: &str) -> Tree {
    Tree::File(mode, data.as_bytes().to_vec())
}

fn link(target: &str) -> Tree {
    Tree::Symlink(0o777, target.as_bytes().to_vec())
}

#[test]
fn mkerofs_writes_only_what_differs_from_the_lower_tree() {
    let scratch = scratch("mkerofs-lower");
    let lower = dir(
        0o755,
        [
            ("same", text(0o644, "same")),
            ("content", text(0o644, "old")),
            ("length", text(0o644, "short")),
            ("mode", text(0o644, "mode")),
            ("link", link("same")),
            ("relink", link("same")),
            ("kept", dir(0o755, [("inner", text(0o644, "inner"))])),
            ("grown", dir(0o755, [("inner", text(0o644, "inner"))])),
            ("moded", dir(0o755, [("inner", text(0o644, "inner"))])),
            ("typed", text(0o644, "a file")),
            ("untyped", dir(0o755, [])),
        ],
    );
    let upper = dir(
        0o755,
        [
            ("same", text(0o644, "same")),
            ("content", text(0o644, "new")),
            ("length", text(0o644, "longer")),
            ("mode", text(0o600, "mode")),
            ("link", link("same")),
            ("relink", link("content")),
            ("kept", dir(0o755, [("inner", text(0o644, "inner"))])),
            (
                "grown",
                dir(
                    0o755,
                    [("inner", text(0o644, "inner")), ("new", text(0o644, "new"))],
                ),
            ),
            ("moded", dir(0o700, [("inner", text(0o644, "inner"))])),
            ("typed", dir(0o755, [("inner", text(0o644, "inner"))])),
            ("untyped", text(0o644, "a file")),
            ("fresh", dir(0o755, [])),
        ],
    );
    let (below, above) = (scratch.join("lower"), scratch.join("upper"));
    put_tree(&below, &lower);
    put_tree(&above, &upper);

    let image = scratch.join("image");
    let run = mkerofs(&[
        "--lower".as_ref(),
        below.as_os_str(),
        above.as_os_str(),
        image.as_os_str(),
    ]);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let read = Reader::read(&fs::read(&image).expect("read the image"));
    let want = dir(
        0o755,
        [
            ("content", text(0o644, "new")),
            ("length", text(0o644, "longer")),
            ("mode", text(0o600, "mode")),
            // macOS gives a symlink the mode that the umask leaves.
            (
                "relink",
                Tree::Symlink(mode(&above.join("relink")), b"content".to_vec()),
            ),
            ("grown", dir(0o755, [("new", text(0o644, "new"))])),
            ("moded", dir(0o700, [])),
            ("typed", dir(0o755, [("inner", text(0o644, "inner"))])),
            ("untyped", text(0o644, "a file")),
            ("fresh", dir(0o755, [])),
        ],
    );
    assert_eq!(read, want);
    assert_eq!(overlay(on_disk(&below), read), on_disk(&above));
}

#[test]
fn mkerofs_refuses_a_path_only_the_lower_tree_has() {
    let scratch = scratch("mkerofs-removed");
    let kept = || ("kept", text(0o644, "kept"));
    let lower = dir(
        0o755,
        [("dir", dir(0o755, [kept(), ("gone", text(0o644, "x"))]))],
    );
    put_tree(&scratch.join("lower"), &lower);
    put_tree(
        &scratch.join("upper"),
        &dir(0o755, [("dir", dir(0o755, [kept()]))]),
    );
    let run = mkerofs(&[
        "--lower".as_ref(),
        scratch.join("lower").as_os_str(),
        scratch.join("upper").as_os_str(),
        scratch.join("image").as_os_str(),
    ]);
    assert!(!run.status.success(), "a removed path is refused");
    assert_eq!(
        String::from_utf8_lossy(&run.stderr),
        "mkerofs: dir/gone: only the lower tree has it, and a layer can't remove it\n"
    );
}

#[test]
fn mkerofs_gives_a_path_and_what_is_under_it_to_its_owner() {
    let scratch = scratch("mkerofs-owner");
    let file = || text(0o644, "x");
    let tree = dir(
        0o755,
        [
            (
                "home",
                dir(
                    0o755,
                    [
                        (
                            "agent",
                            dir(0o755, [("dir", dir(0o755, [("file", file())]))]),
                        ),
                        ("agents", file()),
                    ],
                ),
            ),
            ("etc", file()),
        ],
    );
    let (root, image) = (scratch.join("tree"), scratch.join("image"));
    let owned = |rule: &str| {
        mkerofs(&[
            "--owner".as_ref(),
            rule.as_ref(),
            root.as_os_str(),
            image.as_os_str(),
        ])
    };
    put_tree(&root, &tree);
    let run = owned("/home/agent=1000:1001");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let (read, _, owners) = Reader::read_all(&fs::read(&image).expect("read"));
    assert_eq!(read, tree);
    let want = [
        ("", (0, 0)),
        ("etc", (0, 0)),
        ("home", (0, 0)),
        ("home/agent", (1000, 1001)),
        ("home/agent/dir", (1000, 1001)),
        ("home/agent/dir/file", (1000, 1001)),
        ("home/agents", (0, 0)),
    ];
    let want = want.map(|(path, ids)| (path.as_bytes().to_vec(), ids));
    assert_eq!(owners, BTreeMap::from(want));

    for bad in [
        "home/agent",
        "home/agent=1000",
        "home/agent=x:1",
        "home/agent=65536:1",
    ] {
        let run = owned(bad);
        assert_eq!(run.status.code(), Some(2), "{bad}");
    }
}

fn var(name: &str) -> std::ffi::OsString {
    std::env::var_os(name).unwrap_or_else(|| panic!("{name:?} is set"))
}

/// The OS layer that `AP_OS_IMAGE` names, above the ones that `AP_OS_LOWER`
/// names, lowest first and split by `:`, as the guest sees them, and each
/// inode's owner in the layer.
fn os_layers() -> (Tree, BTreeMap<Vec<u8>, (u16, u16)>) {
    let read = |path: &OsStr| Reader::read_all(&fs::read(path).expect("read an image"));
    let (tree, _, owners) = read(&var("AP_OS_IMAGE"));
    let lower = std::env::var_os("AP_OS_LOWER").unwrap_or_default();
    let lower = lower
        .as_bytes()
        .split(|b| *b == b':')
        .filter(|path| !path.is_empty())
        .map(|path| read(OsStr::from_bytes(path)).0)
        .reduce(overlay);
    match lower {
        Some(lower) => (overlay(lower, tree), owners),
        None => (tree, owners),
    }
}

/// `guest/os/build.sh` runs this on the tree it made and the image of it.
#[test]
#[ignore = "needs AP_OS_TREE and AP_OS_IMAGE, which guest/os/build.sh sets"]
fn the_os_layer_holds_its_tree() {
    let tree = PathBuf::from(var("AP_OS_TREE"));
    if let Some(path) = difference(&os_layers().0, &on_disk(&tree)) {
        panic!("the image and the tree differ at {path}");
    }
}

/// What `path` names in `root`, after any symlinks on the way, or `None`
/// when nothing is there or the symlinks go round.
fn resolve<'a>(root: &'a Tree, path: &str) -> Option<&'a Tree> {
    let mut todo: VecDeque<Vec<u8>> = path.split('/').map(|n| n.as_bytes().to_vec()).collect();
    // The directories walked through, and what the path names last.
    let mut walked = vec![root];
    let mut hops = 0;
    while let Some(name) = todo.pop_front() {
        match &name[..] {
            b"" | b"." => continue,
            b".." => {
                if walked.len() > 1 {
                    walked.pop();
                }
                continue;
            }
            _ => {}
        }
        let Tree::Dir(_, entries) = walked.last()? else {
            return None;
        };
        match entries.get(&name)? {
            Tree::Symlink(_, target) => {
                hops += 1;
                if hops > 40 {
                    return None;
                }
                if target.starts_with(b"/") {
                    walked.truncate(1);
                }
                for name in target.split(|b| *b == b'/').rev() {
                    todo.push_front(name.to_vec());
                }
            }
            next => walked.push(next),
        }
    }
    walked.last().copied()
}

/// Whether `path` in `root` is a program that runs.
fn runs(root: &Tree, path: &str) -> bool {
    matches!(resolve(root, path), Some(Tree::File(mode, _)) if mode & 0o111 != 0)
}

/// The architecture that `AP_OS_ARCH` names, as an ELF header's `e_machine`
/// holds it, from Linux's `elf-em.h`, and as Debian names its libraries'
/// directory.
fn os_arch() -> (u16, &'static str) {
    match var("AP_OS_ARCH").to_str() {
        Some("x86_64") => (62, "x86_64-linux-gnu"),
        Some("arm64") => (183, "aarch64-linux-gnu"),
        other => panic!("AP_OS_ARCH is x86_64 or arm64, and not {other:?}"),
    }
}

/// `guest/os/build.sh` runs this on each layer, above the ones below it, and on
/// the compositor's alone. Every program there, and every library, is for the
/// architecture that `AP_OS_ARCH` names, and what else can be run is a script
/// or text. Go's source is left out, because it holds objects for each
/// architecture that Go builds for, and its tests read programs for others.
#[test]
#[ignore = "needs AP_OS_IMAGE and AP_OS_ARCH, which guest/os/build.sh sets"]
fn the_os_layer_holds_programs_of_its_architecture() {
    let (root, _) = os_layers();
    let (machine, _) = os_arch();
    let mut elf = Vec::new();
    let mut wrong = Vec::new();
    let mut todo = vec![(String::new(), &root)];
    while let Some((path, tree)) = todo.pop() {
        match tree {
            Tree::Dir(..) if path == "/usr/local/go/src" => {}
            Tree::Dir(_, entries) => todo.extend(entries.iter().map(|(name, tree)| {
                let name = String::from_utf8_lossy(name);
                (format!("{path}/{name}"), tree)
            })),
            Tree::File(_, data) if data.starts_with(b"\x7fELF") => {
                if u16_at(data, 18) != machine {
                    wrong.push(path.clone());
                }
                elf.push(path);
            }
            Tree::File(mode, data) if mode & 0o111 != 0 => {
                if !data.starts_with(b"#!") && str::from_utf8(data).is_err() {
                    wrong.push(path);
                }
            }
            Tree::File(..) | Tree::Symlink(..) => {}
        }
    }
    assert!(wrong.is_empty(), "these aren't programs for it: {wrong:?}");
    let programs = match resolve(&root, "usr/lib/ap/compositor") {
        Some(_) => &["/usr/lib/ap/compositor"][..],
        None => &["/usr/bin/bash", "/usr/bin/git", "/usr/bin/ls"],
    };
    for program in programs {
        assert!(elf.iter().any(|path| path == program), "{program}");
    }
}

/// The quoted value that follows `key` in a configuration file at `path`.
fn setting(root: &Tree, path: &str, key: &str) -> String {
    let Some(Tree::File(_, data)) = resolve(root, path) else {
        panic!("{path} is a file");
    };
    let text = String::from_utf8_lossy(data);
    let (_, rest) = text
        .split_once(key)
        .unwrap_or_else(|| panic!("{path} sets {key}"));
    let value = rest.trim_start_matches([' ', '=', ':', '"']);
    value.split('"').next().unwrap_or_default().to_string()
}

/// `guest/os/build.sh` runs this on the standard layer above minimal. Each
/// program is where the PATH that `guest/os/standard.sh` names finds it, and
/// the ones whose downloads hold no license have theirs beside Debian's, with
/// the notices of the crates in them. A Rust program has the paths of some of
/// its crates in it, and those say what its notices must have.
#[test]
#[ignore = "needs AP_OS_IMAGE and AP_OS_LOWER, which guest/os/build.sh sets"]
fn the_standard_layer_holds_each_toolchain() {
    let (root, _) = os_layers();
    let home = "home/agent";
    let rust = setting(
        &root,
        &format!("{home}/.rustup/settings.toml"),
        "default_toolchain",
    );
    let node = setting(
        &root,
        &format!("{home}/.config/vite-plus/config.json"),
        "\"defaultNodeVersion\"",
    );
    let vp = format!("{home}/.local/share/vite-plus");
    let programs = [
        "usr/bin/git".to_string(),
        "usr/bin/bash".to_string(),
        "usr/bin/ls".to_string(),
        "usr/bin/curl".to_string(),
        "usr/bin/rg".to_string(),
        "usr/bin/gcc".to_string(),
        "usr/bin/cc".to_string(),
        "usr/bin/make".to_string(),
        "usr/bin/pkg-config".to_string(),
        format!("{home}/.cargo/bin/rustup"),
        format!("{home}/.cargo/bin/cargo"),
        format!("{home}/.cargo/bin/rustc"),
        format!("{home}/.rustup/toolchains/{rust}/bin/cargo"),
        format!("{home}/.rustup/toolchains/{rust}/bin/rustc"),
        "usr/local/go/bin/go".to_string(),
        format!("{home}/.local/bin/uv"),
        format!("{home}/.local/bin/python"),
        format!("{home}/.local/bin/python3"),
        format!("{vp}/bin/vp"),
        format!("{vp}/bin/node"),
        format!("{vp}/bin/npm"),
        format!("{vp}/js_runtime/node/{node}/bin/node"),
    ];
    let missing: Vec<_> = programs.iter().filter(|path| !runs(&root, path)).collect();
    assert!(missing.is_empty(), "these don't run: {missing:?}");
    for (path, words) in [
        ("rustup/LICENSE-APACHE", "Apache License"),
        ("rustup/LICENSE-MIT", "The Rust Project Developers"),
        ("uv/LICENSE-APACHE", "Apache License"),
        ("uv/LICENSE-MIT", "Astral Software Inc."),
    ] {
        holds_text(&root, &format!("usr/share/doc/{path}"), words);
    }
    for (path, programs) in [
        ("rustup", &[".cargo/bin/rustup"][..]),
        ("uv", &[".local/bin/uv", ".local/bin/uvx"]),
    ] {
        let path = format!("usr/share/doc/{path}/NOTICES");
        let library = "the Rust standard library, and the crates in it\n";
        let notices = holds_text(&root, &path, library);
        // A text covers `<name> <version> (<file>)`.
        let covered: BTreeSet<_> = notices
            .lines()
            .filter_map(|line| Some(line.split_once(" (")?.0.replace(' ', "-")))
            .collect();
        let mut named = BTreeSet::new();
        for program in programs {
            let Some(Tree::File(_, data)) = resolve(&root, &format!("{home}/{program}")) else {
                panic!("{program} is a file");
            };
            named.append(&mut crates_named_in(data));
        }
        assert!(named.len() > 50, "{path} is for {named:?}");
        named.retain(|name| !covered.contains(name));
        assert!(named.is_empty(), "{path} leaves out {named:?}");
    }
}

/// The `<name>-<version>` of each crate from crates.io whose path is in
/// `program`, a Rust program, where a panic says where it is from. It is after
/// `registry/`, or after the directory there of crates.io's index.
fn crates_named_in(program: &[u8]) -> BTreeSet<String> {
    let after = b"registry/";
    let starts = (0..program.len()).filter(|&at| program[at..].starts_with(after));
    starts
        .filter_map(|at| {
            let path = &program[at + after.len()..];
            let string = path[..path.len().min(200)].split(|b| *b == 0).next()?;
            let path = String::from_utf8_lossy(string);
            let path = path.strip_prefix("src/").unwrap_or(&path);
            let mut names = path.split('/');
            let name = names.next()?;
            let name = if name.starts_with("index.crates.io-") {
                names.next()?
            } else {
                name
            };
            // What has no more path after it isn't a crate's directory.
            names.next()?;
            let (_, version) = name.rsplit_once('-')?;
            let is_version =
                version.split('.').count() > 2 && version.starts_with(|c: char| c.is_ascii_digit());
            is_version.then(|| name.to_string())
        })
        .collect()
}

/// The text of the file at `path` in `root`. Fails unless anyone can read it,
/// and it has `words` in it.
fn holds_text(root: &Tree, path: &str, words: &str) -> String {
    let Some(Tree::File(0o644, data)) = resolve(root, path) else {
        panic!("{path} is a file with mode 644");
    };
    let text = String::from_utf8_lossy(data);
    assert!(text.contains(words), "{path} says {words:?}");
    text.into_owned()
}

/// `guest/os/build.sh` runs this on the standard layer, whose files in the
/// home of `agent` are its own, as in the layers that `ap build` writes.
#[test]
#[ignore = "needs AP_OS_IMAGE, which guest/os/build.sh sets"]
fn the_standard_layer_gives_agent_its_home() {
    let (_, owners) = os_layers();
    for (path, owner) in owners {
        let home = path == b"home/agent" || path.starts_with(b"home/agent/");
        let want = if home { (1000, 1000) } else { (0, 0) };
        assert_eq!(owner, want, "{}", String::from_utf8_lossy(&path));
    }
}

/// `guest/os/build.sh` runs this on the desktop layer above standard and
/// minimal. Each program runs, and each script has a font with its glyphs.
#[test]
#[ignore = "needs AP_OS_IMAGE, AP_OS_LOWER, and AP_OS_ARCH, which guest/os/build.sh sets"]
fn the_desktop_layer_holds_chromium_xwayland_keymaps_and_fonts() {
    let (root, _) = os_layers();
    let (_, libraries) = os_arch();
    let programs = [
        "usr/bin/chromium",
        "usr/lib/chromium/chromium",
        "usr/bin/Xwayland",
    ];
    let missing: Vec<_> = programs.iter().filter(|path| !runs(&root, path)).collect();
    assert!(missing.is_empty(), "these don't run: {missing:?}");
    let xkb = "usr/share/X11/xkb";
    for path in [
        format!("usr/lib/{libraries}/libxkbcommon.so.0"),
        format!("{xkb}/rules/evdev"),
        format!("{xkb}/keycodes/evdev"),
        format!("{xkb}/symbols/us"),
        format!("{xkb}/symbols/de"),
    ] {
        assert!(
            matches!(resolve(&root, &path), Some(Tree::File(..))),
            "{path} is a file"
        );
    }
    // A letter of each script, and the font that must draw it.
    let fonts = [
        (
            "Latin",
            'Å',
            "truetype/liberation/LiberationSans-Regular.ttf",
        ),
        (
            "Greek",
            'Ω',
            "truetype/liberation/LiberationSans-Regular.ttf",
        ),
        (
            "Cyrillic",
            'Ж',
            "truetype/liberation/LiberationSans-Regular.ttf",
        ),
        ("Han", '漢', "opentype/noto/NotoSansCJK-Regular.ttc"),
        ("Hiragana", 'あ', "opentype/noto/NotoSansCJK-Regular.ttc"),
        ("Hangul", '한', "opentype/noto/NotoSansCJK-Regular.ttc"),
        ("emoji", '😀', "truetype/noto/NotoColorEmoji.ttf"),
    ];
    for (script, letter, font) in fonts {
        let path = format!("usr/share/fonts/{font}");
        let Some(Tree::File(_, data)) = resolve(&root, &path) else {
            panic!("{path} is a file, for {script}");
        };
        assert!(has_glyph(data, letter), "{path} draws {script} {letter}");
    }
    // The reader can say no, too, from a format 4 and a format 12 subtable.
    let path = "usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf";
    let Some(Tree::File(_, latin)) = resolve(&root, path) else {
        panic!("{path} is a file");
    };
    assert!(!has_glyph(latin, '漢'), "{path} draws no Han");
    let path = "usr/share/fonts/truetype/noto/NotoColorEmoji.ttf";
    let Some(Tree::File(_, emoji)) = resolve(&root, path) else {
        panic!("{path} is a file");
    };
    assert!(
        !has_glyph(emoji, '𠀀'),
        "{path} draws no Han beyond the BMP"
    );
    // fontconfig's install logs the font directories in the order the build
    // host's filesystem lists them, so another host would build other bytes.
    let log = "var/log/fontconfig.log";
    assert!(resolve(&root, log).is_none(), "the layer leaves out {log}");
}

/// `guest/os/build.sh` runs this on the compositor's layer, alone. It holds
/// the compositor, where `ap` tells the init to find it, its license and
/// notices, and nothing else, as directories that the root owns and anyone can
/// read.
#[test]
#[ignore = "needs AP_OS_IMAGE, which guest/os/build.sh sets"]
fn the_compositor_layer_holds_only_the_compositor() {
    let (root, owners) = os_layers();
    let program = "usr/lib/ap/compositor";
    let Some(Tree::File(0o755, data)) = resolve(&root, program) else {
        panic!("{program} is a program that runs");
    };
    assert_eq!(&data[..4], b"\x7fELF", "{program} is an ELF file");
    let documents = "usr/share/doc/ap-compositor";
    holds_text(&root, &format!("{documents}/LICENSE"), "Apache License");
    for words in [
        "\nsmithay ",
        "the Rust standard library, and the crates in it\n",
    ] {
        holds_text(&root, &format!("{documents}/NOTICES"), words);
    }
    for (directory, holds) in [
        ("", &["usr"][..]),
        ("usr", &["lib", "share"]),
        ("usr/lib", &["ap"]),
        ("usr/lib/ap", &["compositor"]),
        ("usr/share", &["doc"]),
        ("usr/share/doc", &["ap-compositor"]),
        (documents, &["LICENSE", "NOTICES"]),
    ] {
        let Some(Tree::Dir(0o755, entries)) = resolve(&root, directory) else {
            panic!("/{directory} is a directory with mode 755");
        };
        let names: Vec<_> = entries
            .keys()
            .map(|name| String::from_utf8_lossy(name))
            .collect();
        assert_eq!(names, holds, "what /{directory} holds");
    }
    assert!(owners.values().all(|owner| *owner == (0, 0)), "{owners:?}");
}

/// The scripts in `guest/os/` that build `layer`, an OS layer as the pin names
/// it. `rust.sh` installs Rust for the script after it.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn os_scripts(layer: &str) -> &'static [&'static str] {
    match layer.trim_end_matches("_arm64") {
        "minimal" => &["build.sh", "debian.sh"],
        "compositor" => &["build.sh", "debian.sh", "rust.sh", "compositor.sh"],
        _ => &["build.sh", "debian.sh", "rust.sh", "standard.sh"],
    }
}

/// The guest runs the OS layers that `guest/os/pin.toml` pins, not ones built
/// here. Its `[scripts]` table has the digest of the scripts that built each
/// layer but the compositor's, which the layer's release holds, so a change to
/// one here fails until each layer it builds is published again with it. The
/// `sources` of the compositor's layers cover its scripts.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn each_pinned_os_layer_was_built_by_the_scripts_here() {
    let root = workspace();
    let mut pins = os_pins(&root);
    let built_by = pins.remove("scripts").expect("the pin has a scripts table");

    let mut found: Vec<_> = fs::read_dir(root.join("guest/os"))
        .expect("list guest/os")
        .map(|entry| entry.expect("read guest/os").file_name())
        .filter(|name| name.as_bytes().ends_with(b".sh"))
        .collect();
    found.sort();
    let layers = pins.keys();
    let mut known: Vec<_> = layers.flat_map(|l| os_scripts(l).iter().copied()).collect();
    known.sort();
    known.dedup();
    assert_eq!(found, known, "os_scripts has each script in guest/os/");

    let mut stale = String::new();
    pins.retain(|layer, _| !layer.starts_with("compositor"));
    for (layer, table) in pins {
        let scripts = os_scripts(&layer).iter();
        let files = scripts.map(|name| Path::new("guest/os").join(name));
        let here = digest(&root, Vec::new(), files);
        if here != pinned(&built_by, &layer) {
            let tag = layer.replace('_', "-");
            let version = pinned(&table, "version");
            stale += &format!("\n  os-{tag}-{version}, with `{layer} = \"{here}\"`");
        }
    }
    assert!(
        stale.is_empty(),
        "a script in guest/os/ differs from the one that built an OS layer that \
         guest/os/pin.toml pins. Copy the scripts to the repository that publishes the \
         layers, publish each of these again, and pin it, with its digest in the \
         [scripts] table:{stale}"
    );
}

/// The guest runs the compositor from its own OS layer, not the one this
/// workspace builds. The `sources` of the layer for each architecture in
/// `guest/os/pin.toml` is what `compositor_sources` gives at the Agent+ commit
/// that the layer's `source.txt` names, so a change to what the compositor is
/// built from fails here until both layers are published again with it, at one
/// version. It runs only on x86-64 Linux, because Cargo picks the packages
/// that build scripts and proc macros use for the machine it runs on.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn the_pinned_compositor_layer_holds_the_compositor_built_here() {
    let root = workspace();
    let pins = os_pins(&root);
    let here = compositor_sources(&root);
    let version = pinned(&pins["compositor"], "version");
    for layer in ["compositor", "compositor_arm64"] {
        let table = &pins[layer];
        assert!(
            here == pinned(table, "sources") && version == pinned(table, "version"),
            "the compositor, a package it is built from, or a script in guest/os/ differs \
             from what the OS layer that [{layer}] pins was built from, or the two \
             architectures' versions differ. Publish the compositor's layer again for \
             both, at one version, from a commit that has this change, with its scripts, \
             and pin them in guest/os/pin.toml, with `sources = \"{here}\"`"
        );
    }
}

/// A change to any crate here that the compositor is built from makes a merge
/// publish its layer again. So it is built from `desktop` alone, which holds
/// only what the compositor shares with the other crates.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn the_compositor_is_built_from_no_crate_here_but_desktop() {
    let (_, dirs) = compositor_packages(&workspace());
    let expected = ["crates/compositor", "crates/desktop"].map(PathBuf::from);
    assert_eq!(dirs, BTreeSet::from(expected));
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn workspace() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    root.canonicalize().expect("find the workspace")
}

/// Each table in `guest/os/pin.toml`, by its name. The top-level keys are the
/// table of `minimal`.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn os_pins(root: &Path) -> BTreeMap<String, String> {
    let pin = fs::read_to_string(root.join("guest/os/pin.toml")).expect("read the pin");
    format!("minimal]\n{pin}")
        .split("\n[")
        .map(|table| {
            let (name, keys) = table.split_once("]\n").expect("a table has a name");
            (name.to_string(), keys.to_string())
        })
        .collect()
}

/// The value of `key` in a `table` of `guest/os/pin.toml`.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn pinned<'a>(table: &'a str, key: &str) -> &'a str {
    table
        .lines()
        .find_map(|line| {
            let value = line.strip_prefix(key)?.strip_prefix(" = \"")?;
            value.strip_suffix('"')
        })
        .unwrap_or_else(|| panic!("a table in guest/os/pin.toml has no {key}"))
}

/// The SHA-256 of what the compositor's layer is built from: its scripts,
/// because a rebase can take a layer that others built, each
/// package that Cargo builds the compositor from, by name, version, and
/// features, and each file of the packages that the workspace at `root` holds,
/// apart from their tests, by path and contents. A Rust file's contents leave
/// out what only a test build compiles, as `without_test_items` says.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn compositor_sources(root: &Path) -> String {
    let (packages, dirs) = compositor_packages(root);
    let packages = (packages.into_iter())
        .flat_map(|p| (p + "\n").into_bytes())
        .collect();
    let scripts = os_scripts("compositor").iter();
    let mut files: Vec<_> = scripts
        .map(|name| Path::new("guest/os").join(name))
        .collect();
    for package in dirs {
        let mut todo = vec![package.clone()];
        while let Some(dir) = todo.pop() {
            for entry in fs::read_dir(root.join(&dir)).expect("read a package") {
                let entry = entry.expect("read a package");
                let path = dir.join(entry.file_name());
                if path == package.join("tests") {
                    continue;
                }
                if entry.file_type().expect("read a package").is_dir() {
                    todo.push(path);
                } else {
                    files.push(path);
                }
            }
        }
    }
    files.sort();
    digest(root, packages, files)
}

/// Each package that Cargo builds the compositor from, by name, version, and
/// features, and the directory of each that the workspace at `root` holds.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn compositor_packages(root: &Path) -> (BTreeSet<String>, BTreeSet<PathBuf>) {
    let tree = Command::new(var("CARGO"))
        .current_dir(root)
        .args(["tree", "--frozen", "--package", "compositor"])
        .args(["--edges", "normal,build"])
        .args(["--target", "x86_64-unknown-linux-gnu"])
        .args(["--target", "aarch64-unknown-linux-gnu"])
        .args(["--prefix", "none", "--format", "{p} [{f}]"])
        .output()
        .expect("run cargo tree");
    assert!(
        tree.status.success(),
        "{}",
        String::from_utf8_lossy(&tree.stderr)
    );
    // A package of the workspace is printed with its directory.
    let ours = format!(" ({}/", root.display());
    let mut packages = BTreeSet::new();
    let mut dirs = BTreeSet::new();
    let text = String::from_utf8_lossy(&tree.stdout);
    // An empty line is between the two architectures' trees.
    for line in text.lines().filter(|line| !line.is_empty()) {
        let line = line.trim_end_matches(" (*)").replace(" (proc-macro)", "");
        match line.split_once(&ours) {
            Some((package, rest)) => {
                let (dir, features) = rest.split_once(')').expect("a directory in brackets");
                packages.insert(format!("{package} ({dir}){features}"));
                dirs.insert(PathBuf::from(dir));
            }
            None => {
                packages.insert(line);
            }
        }
    }
    (packages, dirs)
}

/// The SHA-256 of `sources`, and then each of `files` in `root`, by path and
/// contents. A Rust file is read `without_test_items`.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn digest(root: &Path, mut sources: Vec<u8>, files: impl IntoIterator<Item = PathBuf>) -> String {
    use std::io::Write;
    use std::process::Stdio;

    for path in files {
        let mut data = fs::read(root.join(&path)).expect("read a source");
        if path.extension() == Some(OsStr::new("rs")) {
            let text = String::from_utf8(data).expect("a Rust source is UTF-8");
            data = without_test_items(&text)
                .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
                .into_bytes();
        }
        sources.extend_from_slice(path.as_os_str().as_bytes());
        sources.extend_from_slice(format!("\n{}\n", data.len()).as_bytes());
        sources.extend_from_slice(&data);
    }
    let mut sha256sum = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run sha256sum");
    let mut stdin = sha256sum.stdin.take().expect("sha256sum's input");
    stdin
        .write_all(&sources)
        .expect("give sha256sum the sources");
    drop(stdin);
    let output = sha256sum.wait_with_output().expect("read sha256sum");
    assert!(output.status.success(), "sha256sum fails");
    let text = String::from_utf8_lossy(&output.stdout);
    text.split(' ').next().unwrap_or_default().to_string()
}

/// The Rust source `text` without the items that only a test build
/// compiles, which a `cfg` of `test`, or of `all` with `test`, marks. An item
/// leaves its lines empty, so the code after it keeps its line numbers, which
/// a panic's message holds, and the file's last empty lines go.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn without_test_items(text: &str) -> syn::Result<String> {
    use std::ops::Range;
    use syn::punctuated::Punctuated;
    use syn::spanned::Spanned;
    use syn::visit::{self, Visit};
    use syn::{Attribute, ImplItem, Item, Meta, Token, TraitItem};

    fn only_in_tests(attribute: &Attribute) -> bool {
        let test = |meta: &Meta| matches!(meta, Meta::Path(path) if path.is_ident("test"));
        let Meta::List(cfg) = &attribute.meta else {
            return false;
        };
        if !cfg.path.is_ident("cfg") {
            return false;
        }
        match cfg.parse_args::<Meta>() {
            Ok(Meta::List(all)) if all.path.is_ident("all") => all
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .is_ok_and(|metas| metas.iter().any(test)),
            Ok(meta) => test(&meta),
            Err(_) => false,
        }
    }

    /// The bytes of each test item, in order.
    struct TestItems(Vec<Range<usize>>);
    impl TestItems {
        /// Whether `item`, with its attributes, is a test item, which it
        /// takes when it is.
        fn take(&mut self, attributes: &[Attribute], item: &impl Spanned) -> bool {
            let test = attributes.iter().any(only_in_tests);
            if test {
                self.0.push(item.span().byte_range());
            }
            test
        }
    }
    impl Visit<'_> for TestItems {
        fn visit_item(&mut self, item: &Item) {
            let attributes = match item {
                Item::Const(item) => &item.attrs,
                Item::Enum(item) => &item.attrs,
                Item::ExternCrate(item) => &item.attrs,
                Item::Fn(item) => &item.attrs,
                Item::ForeignMod(item) => &item.attrs,
                Item::Impl(item) => &item.attrs,
                Item::Macro(item) => &item.attrs,
                Item::Mod(item) => &item.attrs,
                Item::Static(item) => &item.attrs,
                Item::Struct(item) => &item.attrs,
                Item::Trait(item) => &item.attrs,
                Item::TraitAlias(item) => &item.attrs,
                Item::Type(item) => &item.attrs,
                Item::Union(item) => &item.attrs,
                Item::Use(item) => &item.attrs,
                _ => &Vec::new(),
            };
            if !self.take(attributes, item) {
                visit::visit_item(self, item);
            }
        }
        fn visit_impl_item(&mut self, item: &ImplItem) {
            let attributes = match item {
                ImplItem::Const(item) => &item.attrs,
                ImplItem::Fn(item) => &item.attrs,
                ImplItem::Type(item) => &item.attrs,
                ImplItem::Macro(item) => &item.attrs,
                _ => &Vec::new(),
            };
            if !self.take(attributes, item) {
                visit::visit_impl_item(self, item);
            }
        }
        fn visit_trait_item(&mut self, item: &TraitItem) {
            let attributes = match item {
                TraitItem::Const(item) => &item.attrs,
                TraitItem::Fn(item) => &item.attrs,
                TraitItem::Type(item) => &item.attrs,
                TraitItem::Macro(item) => &item.attrs,
                _ => &Vec::new(),
            };
            if !self.take(attributes, item) {
                visit::visit_trait_item(self, item);
            }
        }
    }

    let mut items = TestItems(Vec::new());
    items.visit_file(&syn::parse_str(text)?);
    items.0.sort_by_key(|item| item.start);
    let mut kept = String::new();
    let mut at = 0;
    for item in items.0 {
        kept.push_str(&text[at..item.start]);
        kept.extend(text[item.clone()].matches('\n'));
        at = item.end;
    }
    kept.push_str(&text[at..]);
    kept.truncate(kept.trim_end().len());
    Ok(kept)
}

/// A change to an item that only a test build compiles leaves the
/// compositor's binary as it is, so `compositor_sources` reads a Rust file
/// without one. The code around it keeps its lines, and the text of a string
/// or a comment stays, so that a change to what the build compiles still
/// changes the digest.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn the_compositor_sources_leave_out_only_the_test_items() {
    let none = "\
fn render() -> &'static str {
    let s = r#\"
#[cfg(test)]
mod tests {
}\"#;
    /*
#[cfg(test)]
mod comment {
    */
    s
}

#[cfg(not(test))]
const A: u8 = 1;
#[cfg(any(test, unix))]
const B: u8 = 2;
";
    assert_eq!(without_test_items(none).unwrap(), none.trim_end());

    let source = "\
impl Vm {
    #[cfg(test)]
    fn peek(&self) -> u8 {
        self.0
    }

    fn run(&self) {}
}

#[cfg(all(test, unix))]
const C: u8 = 3;
const D: u8 = 4;

/// Unit tests.
#[cfg(test)]
#[expect(dead_code)]
mod tests {
    const JSON: &str = r#\"{
}
\"#;
}
";
    let kept = "\
impl Vm {
   \x20




    fn run(&self) {}
}



const D: u8 = 4;";
    assert_eq!(without_test_items(source).unwrap(), kept);

    // `syn` reaches a `where` clause before the parameters ahead of it.
    let source = "fn f(_: [u8; { #[cfg(test)] const A: usize = 1; 1 }]) \
                  where [u8; { #[cfg(test)] const B: usize = 1; 1 }]: Sized {}";
    let kept = "fn f(_: [u8; {  1 }]) where [u8; {  1 }]: Sized {}";
    assert_eq!(without_test_items(source).unwrap(), kept);

    // `syn::parse_file` would leave out the first line, and so move each
    // item's bytes.
    assert!(without_test_items("#!/usr/bin/env run\nfn a() {}\n").is_err());
}

/// Whether the font, or the first font of a collection, maps `letter` to a
/// glyph, read from its `cmap` table's format 4 or 12 subtable for Unicode.
/// The layout is in the OpenType specification's `cmap` chapter.
fn has_glyph(font: &[u8], letter: char) -> bool {
    let be16 = |at: usize| u16::from_be_bytes([font[at], font[at + 1]]);
    let be32 = |at: usize| u32::from_be_bytes(font[at..at + 4].try_into().unwrap());
    let start = if &font[..4] == b"ttcf" {
        be32(12) as usize
    } else {
        0
    };
    let mut tables = (0..usize::from(be16(start + 4))).map(|i| start + 12 + 16 * i);
    let Some(cmap) = tables
        .find(|at| &font[*at..*at + 4] == b"cmap")
        .map(|at| be32(at + 8) as usize)
    else {
        return false;
    };
    let code = u32::from(letter);
    (0..usize::from(be16(cmap + 2))).any(|i| {
        let record = cmap + 4 + 8 * i;
        let (platform, encoding) = (be16(record), be16(record + 2));
        let unicode = platform == 0 || (platform == 3 && (encoding == 1 || encoding == 10));
        let at = cmap + be32(record + 4) as usize;
        unicode
            && match be16(at) {
                4 if code <= 0xFFFF => {
                    let segments = usize::from(be16(at + 6)) / 2;
                    let ends = at + 14;
                    let starts = ends + 2 * segments + 2;
                    let deltas = starts + 2 * segments;
                    let offsets = deltas + 2 * segments;
                    (0..segments).any(|s| {
                        let (first, last) = (be16(starts + 2 * s), be16(ends + 2 * s));
                        if !(u32::from(first)..=u32::from(last)).contains(&code) {
                            return false;
                        }
                        let offset = usize::from(be16(offsets + 2 * s));
                        let glyph = if offset == 0 {
                            code as u16
                        } else {
                            let at =
                                offsets + 2 * s + offset + 2 * (code as usize - usize::from(first));
                            be16(at)
                        };
                        let glyph = if offset == 0 || glyph != 0 {
                            glyph.wrapping_add(be16(deltas + 2 * s))
                        } else {
                            0
                        };
                        glyph != 0
                    })
                }
                12 => (0..be32(at + 12) as usize).any(|g| {
                    let group = at + 16 + 12 * g;
                    (be32(group)..=be32(group + 4)).contains(&code)
                        && be32(group + 8) + (code - be32(group)) != 0
                }),
                _ => false,
            }
    })
}

/// The first path where two trees differ, so that a large tree's failure
/// doesn't print both trees.
fn difference(a: &Tree, b: &Tree) -> Option<String> {
    let (Tree::Dir(a_mode, a), Tree::Dir(b_mode, b)) = (a, b) else {
        return (a != b).then(String::new);
    };
    if a_mode != b_mode || a.len() != b.len() || a.keys().ne(b.keys()) {
        return Some(String::new());
    }
    a.iter().zip(b.values()).find_map(|((name, a), b)| {
        let below = difference(a, b)?;
        Some(format!("/{}{below}", String::from_utf8_lossy(name)))
    })
}

#[test]
fn an_image_written_without_a_file_has_a_gap_where_its_blocks_go() {
    let big = vec![7; 2 * 4096 + 1];
    let tree = Tree::Dir(
        0o755,
        BTreeMap::from([
            (b"a".to_vec(), Tree::File(0o644, b"before".to_vec())),
            (b"b".to_vec(), Tree::File(0o755, big.clone())),
            (b"c".to_vec(), Tree::File(0o644, b"after".to_vec())),
            (b"empty".to_vec(), Tree::File(0o644, Vec::new())),
        ]),
    );
    let whole = image(&tree);
    let without = |path: &[u8]| {
        let Node::Dir(root) = to_node(&tree) else {
            panic!("the root is a directory");
        };
        let mut out = Vec::new();
        let gap = erofs::write_without(root, path, &mut out).unwrap();
        (out, gap)
    };

    let (mut out, gap) = without(b"b");
    let gap = gap.unwrap();
    assert_eq!(gap.end - gap.start, 3 * 4096);
    assert_eq!(out.len() as u64 + 3 * 4096, whole.len() as u64);
    let mut blocks = big;
    blocks.resize(3 * 4096, 0);
    let start = gap.start as usize;
    out.splice(start..start, blocks);
    assert!(out == whole, "the image with its gap filled isn't the same");

    for path in [&b"empty"[..], b"absent"] {
        assert_eq!(without(path), (whole.clone(), None));
    }
}
