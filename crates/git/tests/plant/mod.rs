//! Packs and reftables planted from raw entries, for the tests that read
//! them.

use std::fs;
use std::path::Path;

use git::Id;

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

/// A reftable of blocks that each hold some records, which says that each
/// is padded to `padded` bytes, unless that is 0. `fill` pads them.
pub fn reftable(padded: usize, fill: bool, blocks: &[Vec<u8>]) -> Vec<u8> {
    let be24 = |number: usize| (number as u32).to_be_bytes()[1..].to_vec();
    let header = [b"REFT\x01", &be24(padded)[..], &[0; 16]].concat();
    let mut table = header.clone();
    for (n, records) in blocks.iter().enumerate() {
        // The first block counts the header.
        let start = if n == 0 { 0 } else { table.len() };
        let first = table.len() - start + 4;
        table.push(b'r');
        table.extend(be24(first + records.len() + 5));
        table.extend(records);
        // One record is a place to start from: the first.
        table.extend(be24(first));
        table.extend([0, 1]);
        if fill && n + 1 < blocks.len() {
            table.resize(start + padded, 0);
        }
    }
    let footer = [header, vec![0; 40]].concat();
    let mut crc = !0u32;
    for &byte in &footer {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = crc >> 1 ^ if crc & 1 == 1 { 0xedb8_8320 } else { 0 };
        }
    }
    [table, footer, (!crc).to_be_bytes().to_vec()].concat()
}

/// Writes `tables` as the reftable of the repository at `root`, oldest
/// first.
pub fn plant_reftable(root: &Path, tables: &[Vec<u8>]) {
    let dir = root.join(".git/reftable");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut list = String::new();
    for (n, table) in tables.iter().enumerate() {
        fs::write(dir.join(format!("{n}.ref")), table).unwrap();
        list.push_str(&format!("{n}.ref\n"));
    }
    fs::write(dir.join("tables.list"), list).unwrap();
    fs::write(root.join(".git/HEAD"), "ref: refs/heads/.invalid\n").unwrap();
}
