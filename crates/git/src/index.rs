//! Reads an index, by git's `gitformat-index(5)`: versions 2, 3, and 4.

use crate::pack::{be32, varint};
use crate::{Error, Id, corrupt};

/// The length of an index's header: `DIRC`, a version, and a count.
const HEADER: usize = 12;
/// Where an entry's mode, its id, and its flags are.
const MODE: usize = 24;
const ID: usize = 40;
const FLAGS: usize = 60;
/// The flag that says two more bytes of flags follow, from version 3.
const EXTENDED: u32 = 0x4000;
/// The length of the checksum that ends an index.
const CHECKSUM: usize = 20;

/// What an index holds of a path.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IndexEntry {
    pub path: Vec<u8>,
    /// As in a tree, such as `0o100644`.
    pub mode: u32,
    pub id: Id,
    /// 0, or 1 to 3 for a side of a conflict.
    pub stage: u8,
}

/// The entries of the index file that holds `contents`, in its order. Its
/// checksum isn't computed. One that keeps entries in another file, or a
/// directory as one entry, is refused as corrupt. So is one whose paths are
/// longer than `limit` bytes in all, each in full, because version 4 holds
/// only what a path doesn't share with the one before it.
pub fn index(contents: &[u8], limit: usize) -> Result<Vec<IndexEntry>, Error> {
    let bad = || corrupt("the index is cut short");
    let long = || corrupt("the index holds paths longer than the limit");
    let end = contents.len().checked_sub(CHECKSUM).ok_or_else(bad)?;
    let contents = &contents[..end];
    if contents.len() < HEADER || !contents.starts_with(b"DIRC") {
        return Err(corrupt("the index has a bad header"));
    }
    let version = be32(contents, 4);
    if !(2..=4).contains(&version) {
        return Err(corrupt(format!("the index has version {version}")));
    }
    let mut entries: Vec<IndexEntry> = Vec::new();
    let mut at = HEADER;
    let mut left = limit;
    for _ in 0..be32(contents, 8) {
        let entry = &contents[at..];
        let fixed = entry.get(..FLAGS + 2).ok_or_else(bad)?;
        let flags = u32::from(fixed[FLAGS]) << 8 | u32::from(fixed[FLAGS + 1]);
        let mut start = FLAGS + 2;
        if version > 2 && flags & EXTENDED != 0 {
            start += 2;
        }
        let mut path = Vec::new();
        if version == 4 {
            // How much of the last path to take off, before what to add.
            let mut bytes = entry.get(start..).ok_or_else(bad)?.iter().copied();
            let rest = bytes.len();
            let off = varint(&mut bytes).ok_or_else(bad)?;
            start += rest - bytes.len();
            let last = entries.last().map_or(&[][..], |last| &last.path);
            let kept = usize::try_from(off).ok();
            let kept = kept.and_then(|off| last.len().checked_sub(off));
            let kept = kept.ok_or_else(bad)?;
            left = left.checked_sub(kept).ok_or_else(long)?;
            path.extend(&last[..kept]);
        }
        let name = entry.get(start..).ok_or_else(bad)?;
        let len = name.iter().position(|&b| b == 0).ok_or_else(bad)?;
        left = left.checked_sub(len).ok_or_else(long)?;
        path.extend(&name[..len]);
        entries.push(IndexEntry {
            path,
            mode: be32(fixed, MODE),
            id: Id(fixed[ID..FLAGS].try_into().expect("20 bytes")),
            stage: (flags >> 12 & 3) as u8,
        });
        at += match version {
            4 => start + len + 1,
            // One to eight NULs end it where the next can be aligned.
            _ => (start + len + 8) & !7,
        };
        if at > contents.len() {
            return Err(bad());
        }
    }
    while at < contents.len() {
        let extension = contents.get(at..at + 8).ok_or_else(bad)?;
        // One whose name starts with a capital changes no entry.
        if !extension[0].is_ascii_uppercase() {
            return Err(corrupt("the index doesn't hold each file's entry"));
        }
        at = (at + 8).saturating_add(be32(extension, 4) as usize);
    }
    Ok(entries)
}
