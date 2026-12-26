//! Writes a pack with its version 2 index, by git's `gitformat-pack(5)`, and
//! the index of a tree, by its `gitformat-index(5)`, for a clone that no
//! `git` makes.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use miniz_oxide::deflate;

use crate::crc::crc32;
use crate::pack::INDEX_MAGIC;
use crate::{Error, Id, Kind, Object, Repository, corrupt};

/// The type of an entry that is a delta against the object it names.
const REF_DELTA: u8 = 7;

/// A pack, and the index of it.
pub struct Packed {
    /// The pack's checksum, which git names both files after.
    pub checksum: Id,
    pub pack: Vec<u8>,
    pub index: Vec<u8>,
}

impl Repository {
    /// A pack of the objects that `ids` names, and no other, or `None` once
    /// it would be longer than `most` bytes. Each object is read, and must
    /// hold what its name says. One that a pack here holds as a delta
    /// against another of them stays that delta, byte for byte, and any
    /// other is compressed whole.
    pub fn pack(&self, ids: &BTreeSet<Id>, most: u64) -> Result<Option<Packed>, Error> {
        let packs = &self.find(&self.own, &self.own.packs)?.packs;
        // Where the packs hold each of them, so that a delta finds its base.
        let mut names: HashMap<(usize, u64), Id> = HashMap::new();
        let mut places: Vec<_> = ids.iter().map(|id| (None, *id)).collect();
        for (n, pack) in packs.iter().enumerate() {
            let mut left = places.iter().filter(|(place, _)| place.is_none());
            if !left.any(|(_, id)| pack.may_hold(id)) {
                continue;
            }
            let Some(mut index) = pack.index()? else {
                continue;
            };
            for (place, id) in places.iter_mut().filter(|(place, _)| place.is_none()) {
                if let Some(offset) = index.find(id)? {
                    *place = Some((n, offset));
                    names.insert((n, offset), *id);
                }
            }
        }
        // In the order of a pack, most deltas come soon after their base.
        places.sort_unstable();
        let count = u32::try_from(ids.len()).map_err(|_| corrupt("a pack can't hold as many"))?;
        let mut pack = b"PACK\0\0\0\x02".to_vec();
        pack.extend(count.to_be_bytes());
        let mut entries = Vec::with_capacity(ids.len());
        // The pack read last, which stays open until another is read.
        let mut last = None;
        for (place, id) in places {
            let start = pack.len();
            if let Some((n, _)) = place
                && last.as_ref().is_none_or(|(last, _)| *last != n)
            {
                last = packs[n].opened()?.map(|opened| (n, opened));
            }
            let (object, delta) = match place.zip(last.as_ref()) {
                Some(((n, offset), (_, opened))) => {
                    let (object, delta) =
                        opened.read_stored(offset, self.limit, &self.total, &self.held)?;
                    let delta = delta.and_then(|delta| {
                        let base = names.get(&(n, delta.base))?;
                        Some((*base, delta.size, delta.data))
                    });
                    (object, delta)
                }
                // It is loose, or git has packed it again since.
                None => {
                    let object = self.object(&id)?.ok_or_else(|| missing(&id))?;
                    (Arc::new(object), None)
                }
            };
            object.check(&id)?;
            match delta {
                Some((base, size, data)) => {
                    entry_header(&mut pack, REF_DELTA, size);
                    pack.extend(base.0);
                    pack.extend(data);
                }
                None => whole(&mut pack, &object),
            }
            if pack.len() as u64 > most {
                return Ok(None);
            }
            entries.push((id, !crc32(!0, &pack[start..]), start as u64));
        }
        entries.sort_unstable();
        let checksum = sha1(&pack);
        pack.extend(checksum.0);
        let index = pack_index(&entries, &checksum);
        Ok(Some(Packed {
            checksum,
            pack,
            index,
        }))
    }

    /// The index of the tree `tree`, as `git read-tree` writes it: version 2,
    /// with an entry for each file, symlink, and submodule that knows nothing
    /// of a file on disk, and the cache-tree extension. A tree whose entries
    /// aren't in git's order is refused as corrupt. It goes as deep as the
    /// tree does.
    pub fn tree_index(&self, tree: &Id) -> Result<Vec<u8>, Error> {
        let mut index = b"DIRC\0\0\0\x02\0\0\0\0".to_vec();
        let mut last = Vec::new();
        let (count, lines) =
            self.index_entries(tree, b"", &mut Vec::new(), &mut last, &mut index)?;
        index[8..12].copy_from_slice(&count.to_be_bytes());
        index.extend(b"TREE");
        index.extend((lines.len() as u32).to_be_bytes());
        index.extend(lines);
        let checksum = sha1(&index);
        index.extend(checksum.0);
        Ok(index)
    }

    /// Adds the entries of the tree `id`, which `path` leads to, to `index`,
    /// and returns how many there are, with the tree's line for the
    /// cache-tree extension, by its `name`, and those of the trees in it.
    /// `last` is the path of the last entry.
    fn index_entries(
        &self,
        id: &Id,
        name: &[u8],
        path: &mut Vec<u8>,
        last: &mut Vec<u8>,
        index: &mut Vec<u8>,
    ) -> Result<(u32, Vec<u8>), Error> {
        let tree = self.object(id)?.ok_or_else(|| missing(id))?;
        let mut count = 0;
        let mut trees = Vec::new();
        for entry in tree.entries()? {
            let above = path.len();
            path.extend(&entry.name);
            if entry.mode == 0o40000 {
                path.push(b'/');
                let (below, lines) =
                    self.index_entries(&entry.id, &entry.name, path, last, index)?;
                count += below;
                trees.push((entry.name, lines));
            } else {
                if *path <= *last {
                    return Err(corrupt(format!(
                        "the entries of tree {id} are out of order"
                    )));
                }
                last.clone_from(path);
                index_entry(index, entry.mode, &entry.id, path);
                count += 1;
            }
            path.truncate(above);
        }
        // Git keeps a shorter name first here.
        trees.sort_by(|(a, _), (b, _)| (a.len(), a).cmp(&(b.len(), b)));
        let mut lines = name.to_vec();
        lines.extend(format!("\0{count} {}\n", trees.len()).bytes());
        lines.extend(id.0);
        for (_, below) in trees {
            lines.extend(below);
        }
        Ok((count, lines))
    }
}

/// Adds the entry of the file at `path` to `index`.
fn index_entry(index: &mut Vec<u8>, mode: u32, id: &Id, path: &[u8]) {
    let start = index.len();
    let mode: u32 = match mode {
        0o120000 | 0o160000 => mode,
        _ if mode & 0o100 != 0 => 0o100755,
        _ => 0o100644,
    };
    // Its times, device, and inode come before the mode, and its owner and
    // size after.
    index.extend([0; 24]);
    index.extend(mode.to_be_bytes());
    index.extend([0; 12]);
    index.extend(id.0);
    index.extend((path.len().min(0xfff) as u16).to_be_bytes());
    index.extend(path);
    // One to eight NULs end it where the next can be aligned.
    let len = (index.len() - start + 8) & !7;
    index.resize(start + len, 0);
}

/// Adds the entry of an object, compressed whole, to `pack`.
fn whole(pack: &mut Vec<u8>, object: &Object) {
    let kind = match object.kind {
        Kind::Commit => 1,
        Kind::Tree => 2,
        Kind::Blob => 3,
        Kind::Tag => 4,
    };
    entry_header(pack, kind, object.data.len());
    // As for a loose object.
    pack.extend(deflate::compress_to_vec_zlib(&object.data, 1));
}

/// Adds the header of an entry of type `kind` that inflates to `size` bytes.
fn entry_header(pack: &mut Vec<u8>, kind: u8, size: usize) {
    let mut byte = kind << 4 | (size & 15) as u8;
    let mut size = size >> 4;
    while size > 0 {
        pack.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    pack.push(byte);
}

/// The version 2 index of a pack with this checksum. `entries` has each
/// object's name, the CRC-32 of its entry, and where that starts, by name.
fn pack_index(entries: &[(Id, u32, u64)], checksum: &Id) -> Vec<u8> {
    let mut index = INDEX_MAGIC.to_vec();
    for first in 0..=255 {
        let count = entries.partition_point(|(id, ..)| id.0[0] <= first);
        index.extend((count as u32).to_be_bytes());
    }
    for (id, ..) in entries {
        index.extend(id.0);
    }
    for (_, crc, _) in entries {
        index.extend(crc.to_be_bytes());
    }
    // An offset past 31 bits goes in a table of its own.
    let mut large: Vec<u8> = Vec::new();
    for &(.., offset) in entries {
        let small = match offset < 1 << 31 {
            true => offset as u32,
            false => {
                large.extend(offset.to_be_bytes());
                1 << 31 | (large.len() / 8 - 1) as u32
            }
        };
        index.extend(small.to_be_bytes());
    }
    index.extend(large);
    index.extend(checksum.0);
    let own = sha1(&index);
    index.extend(own.0);
    index
}

fn sha1(bytes: &[u8]) -> Id {
    Id(sha1_smol::Sha1::from(bytes).digest().bytes())
}

fn missing(id: &Id) -> Error {
    corrupt(format!("the repository has no object {id}"))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use super::*;

    /// `git show-index` is the oracle: it reads each offset, those past 31
    /// bits too, and each CRC-32 as they went in.
    #[test]
    fn an_index_of_a_pack_past_31_bits_reads_as_git_reads_it() {
        let entries: Vec<(Id, u32, u64)> = [12, (1 << 31) - 1, 1 << 31, (1 << 32) + 5]
            .into_iter()
            .zip([0u8, 7, 7, 255])
            .enumerate()
            .map(|(n, (offset, first))| {
                let mut id = [n as u8; 20];
                id[0] = first;
                (Id(id), 0xdead_0000 + n as u32, offset)
            })
            .collect();
        let index = pack_index(&entries, &Id([0x5a; 20]));

        let mut git = Command::new("git")
            .args(["show-index", "--object-format=sha1"])
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        git.stdin.take().unwrap().write_all(&index).unwrap();
        let output = git.wait_with_output().unwrap();
        assert!(output.status.success());
        let expected: String = (entries.iter())
            .map(|(id, crc, offset)| format!("{offset} {id} ({crc:08x})\n"))
            .collect();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
}
