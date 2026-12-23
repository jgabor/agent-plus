//! Packs and reftables planted from raw entries, for the tests that read
//! them.

pub mod reftable;

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use git::{Id, Repository};

/// Reads a git directory by its path. The tests plant no symlink in one.
struct Plain;

impl git::Reader for Plain {
    fn open(&self, path: &Path) -> io::Result<fs::File> {
        fs::File::open(path)
    }

    fn names(&self, path: &Path) -> io::Result<Vec<OsString>> {
        fs::read_dir(path)?
            .map(|entry| Ok(entry?.file_name()))
            .collect()
    }

    fn link(&self, _: &Path) -> io::Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

/// The repository at `git_dir`, which holds the objects it read last.
#[allow(dead_code, reason = "only the tests of `git` hold objects")]
pub fn holding(git_dir: impl AsRef<Path>) -> Repository {
    Repository::at(git_dir.as_ref()).read_by(Arc::new(Plain))
}

/// An entry's header: its type and size, as a pack writes them.
pub fn entry_header(kind: u8, size: usize) -> Vec<u8> {
    let mut bytes = vec![(kind << 4) | (size & 15) as u8];
    let mut size = size >> 4;
    while size > 0 {
        *bytes.last_mut().unwrap() |= 0x80;
        bytes.push((size & 0x7f) as u8);
        size >>= 7;
    }
    bytes
}

/// A pack entry of a whole object.
pub fn whole(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut entry = entry_header(kind, data.len());
    entry.extend(miniz_oxide::deflate::compress_to_vec_zlib(data, 6));
    entry
}

/// A pack entry of a delta against the object named `base`.
pub fn ref_delta(base: &Id, delta: &[u8]) -> Vec<u8> {
    let mut entry = entry_header(7, delta.len());
    entry.extend(base.0);
    entry.extend(miniz_oxide::deflate::compress_to_vec_zlib(delta, 6));
    entry
}

/// Writes a pack of `entries`, each with the name given, and its version 2
/// index. Neither is checked against its contents, as `git` doesn't check
/// them when it reads an object.
pub fn plant_pack(root: &Path, entries: &[(Id, Vec<u8>)]) {
    let mut pack = b"PACK\0\0\0\x02".to_vec();
    pack.extend((entries.len() as u32).to_be_bytes());
    let mut offsets = Vec::new();
    for (id, entry) in entries {
        offsets.push((*id, pack.len() as u32));
        pack.extend(entry);
    }
    let checksum = [0x5a; 20];
    pack.extend(checksum);
    offsets.sort();
    let mut idx = b"\xfftOc\0\0\0\x02".to_vec();
    for first in 0..=255u8 {
        let below = offsets.iter().filter(|(id, _)| id.0[0] <= first).count();
        idx.extend((below as u32).to_be_bytes());
    }
    for (id, _) in &offsets {
        idx.extend(id.0);
    }
    for _ in &offsets {
        idx.extend([0; 4]);
    }
    for (_, offset) in &offsets {
        idx.extend(offset.to_be_bytes());
    }
    idx.extend(checksum);
    idx.extend([0; 20]);
    let dir = root.join(".git/objects/pack");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("pack-planted.pack"), pack).unwrap();
    fs::write(dir.join("pack-planted.idx"), idx).unwrap();
}

/// A delta's header: the base's size, then the result's.
pub fn delta_header(base: usize, result: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    for mut size in [base, result] {
        loop {
            let more = if size >= 0x80 { 0x80 } else { 0 };
            bytes.push((size & 0x7f) as u8 | more);
            size >>= 7;
            if more == 0 {
                break;
            }
        }
    }
    bytes
}

/// A number as a reftable writes it: big-endian, 7 bits a byte, with one
/// taken from each byte but the last.
fn varint(mut number: usize) -> Vec<u8> {
    let mut bytes = vec![(number & 0x7f) as u8];
    while number >= 0x80 {
        number = (number >> 7) - 1;
        bytes.push(0x80 | (number & 0x7f) as u8);
    }
    bytes.reverse();
    bytes
}

/// A record in a reftable: the name, which shares its first `shared` bytes
/// with the one before it, and a value of type `kind`.
pub fn ref_record(shared: usize, rest: &str, kind: u8, value: &[u8]) -> Vec<u8> {
    let more = varint(rest.len() << 3 | usize::from(kind));
    [&varint(shared), &more, rest.as_bytes(), &[0], value].concat()
}

/// A record of the symbolic ref `name`, which points at `target`.
pub fn symbolic_record(name: &str, target: &str) -> Vec<u8> {
    let target = [&varint(target.len()), target.as_bytes()].concat();
    ref_record(0, name, 3, &target)
}

/// The entries of a pack where `tip` is at the end of a chain of `deltas`
/// that each make 512 MiB, by copying a block of 64 KiB again and again.
#[allow(dead_code, reason = "only the tests of `ap` plant one")]
pub fn chain(tip: Id, deltas: u32) -> Vec<(Id, Vec<u8>)> {
    const BASE: usize = 64 << 10;
    const RESULT: usize = 512 << 20;
    let id = |n: u32| {
        let mut id = [0; 20];
        id[16..].copy_from_slice(&n.to_be_bytes());
        if n == deltas { tip } else { Id(id) }
    };
    let copies = vec![0x80; RESULT / BASE];
    let delta = |n| {
        let from = if n == 1 { BASE } else { RESULT };
        let delta = [delta_header(from, RESULT), copies.clone()].concat();
        (id(n), ref_delta(&id(n - 1), &delta))
    };
    let base = (id(0), whole(3, &[0; BASE]));
    std::iter::once(base)
        .chain((1..=deltas).map(delta))
        .collect()
}
