//! Reftables planted from raw records, for the tests and the fuzzer.

use std::fs;
use std::path::Path;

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
