//! The refs of a repository that keeps them in reftable, as git 2.45 and
//! later can, instead of in loose files and `packed-refs`.
//! `reftable/tables.list` names the tables, oldest first, and a ref is what
//! the last table that holds it says. This reads each table from its start,
//! so it needs no index or restart point, and it skips the reflogs.

use std::collections::{BTreeMap, BTreeSet};
use std::slice::Iter;

use crate::pack::varint;
use crate::{Content, Error, Files, Id, Target, check_name, corrupt, format_ok, is_safe};

/// What `HEAD` holds when no ref is in a loose file, so that a git that
/// doesn't know the format finds none.
const STUB: &[u8] = b"ref: refs/heads/.invalid";

/// The length of a table's header, and of its footer, which starts with a
/// copy of the header.
const HEADER: usize = 24;
const FOOTER: usize = 68;

/// How many times the list is read when git keeps replacing the tables it
/// names.
const READS: usize = 5;

/// The tables, oldest first.
pub(crate) struct Reftable {
    tables: Vec<Vec<u8>>,
    limit: usize,
}

/// What a record says of a ref.
#[derive(Clone, Copy)]
enum Value<'t> {
    /// No older table's record of the ref counts.
    Deleted,
    Object(Id),
    Symbolic(&'t [u8]),
}

impl Value<'_> {
    fn target(self, name: &str) -> Result<Option<Target>, Error> {
        match self {
            Value::Deleted => Ok(None),
            Value::Object(id) => Ok(Some(Target::Object(id))),
            Value::Symbolic(target) => {
                let target = std::str::from_utf8(target)
                    .map_err(|_| corrupt(format!("{name} isn't a ref")))?;
                check_name(target)?;
                Ok(Some(Target::Symbolic(target.to_string())))
            }
        }
    }
}

impl Reftable {
    /// The tables of a git directory, or `None` if it keeps its refs in
    /// loose files. Tables longer than `limit` in all are refused.
    pub(crate) fn open(files: &Files, limit: usize) -> Result<Option<Reftable>, Error> {
        match files("HEAD")? {
            Some(Content::File(head)) if head.trim_ascii_end() == STUB => {}
            _ => return Ok(None),
        }
        // Git replaces tables with one that merges them, and then the list,
        // so a table can go once the list is read.
        let mut gone = None;
        for _ in 0..READS {
            // Git reads no list as no refs. That would lose refs that
            // are kept where this doesn't look.
            let Some(Content::File(list)) = files("reftable/tables.list")? else {
                return Err(corrupt(
                    "HEAD says the refs aren't in files, and there is no reftable/tables.list",
                ));
            };
            if gone.as_ref() == Some(&list) {
                break;
            }
            if let Some(tables) = tables(&list, files, limit)? {
                return Ok(Some(Reftable { tables, limit }));
            }
            gone = Some(list);
        }
        Err(corrupt(
            "reftable/tables.list names a table that isn't there",
        ))
    }

    /// The ref named `name`.
    pub(crate) fn find(&self, name: &str) -> Result<Option<Target>, Error> {
        let mut found = Value::Deleted;
        self.each(&mut |record, value| {
            if record == name.as_bytes() {
                found = value;
            }
        })?;
        found.target(name)
    }

    /// Every ref under `refs/`, by name. A broken one, or one with a bad
    /// name, is left out, but a name git calls dangerous refuses them all.
    pub(crate) fn refs(&self) -> Result<BTreeMap<String, Target>, Error> {
        let mut found = BTreeMap::new();
        self.each(&mut |name, value| {
            found.insert(name.to_vec(), value);
        })?;
        let mut refs = BTreeMap::new();
        for (name, value) in found {
            if matches!(value, Value::Deleted) || !name.starts_with(b"refs/") {
                continue;
            }
            if !format_ok(&name) && !is_safe(&name) {
                return Err(corrupt("reftable holds a dangerous name"));
            }
            if let Ok(name) = String::from_utf8(name)
                && format_ok(name.as_bytes())
                && let Ok(Some(target)) = value.target(&name)
            {
                refs.insert(name, target);
            }
        }
        Ok(refs)
    }

    /// Gives `each` every record, so that the last one of a name counts.
    fn each<'t>(&'t self, each: &mut dyn FnMut(&[u8], Value<'t>)) -> Result<(), Error> {
        // A record holds only what its name doesn't share with the one
        // before it, so a small table can hold far more than its length.
        let mut left = self.limit;
        for table in &self.tables {
            let bad = || corrupt("reftable holds a table that git wouldn't write");
            let mut blocks = Blocks::of(table).ok_or_else(bad)?;
            let mut name = Vec::new();
            while let Some(mut records) = blocks.next().ok_or_else(bad)? {
                let mut shares = false;
                while !records.as_slice().is_empty() {
                    let value = record(&mut records, &mut name, shares).ok_or_else(bad)?;
                    shares = true;
                    left = left.checked_sub(name.len()).ok_or_else(|| {
                        corrupt("the names in reftable are larger than the limit in all")
                    })?;
                    each(&name, value);
                }
            }
        }
        Ok(())
    }
}

/// The tables `list` names, or `None` if one isn't there.
fn tables(list: &[u8], files: &Files, limit: usize) -> Result<Option<Vec<Vec<u8>>>, Error> {
    let mut left = limit;
    let mut names = BTreeSet::new();
    let mut tables = Vec::new();
    for name in list.split(|&b| b == b'\n').filter(|name| !name.is_empty()) {
        let name = (std::str::from_utf8(name).ok())
            .filter(|name| !name.contains(['/', '\0']) && names.insert(*name))
            .ok_or_else(|| corrupt("reftable/tables.list is one that git wouldn't write"))?;
        let Some(Content::File(table)) = files(&format!("reftable/{name}"))? else {
            return Ok(None);
        };
        left = (left.checked_sub(table.len()))
            .ok_or_else(|| corrupt("the tables in reftable are larger than the limit in all"))?;
        tables.push(table);
    }
    Ok(Some(tables))
}

/// The blocks of a table that hold refs, which come before any others.
struct Blocks<'t> {
    /// The table, without its footer.
    table: &'t [u8],
    at: usize,
    /// The length each block is padded to, or 0 if none is.
    padded: usize,
}

impl<'t> Blocks<'t> {
    /// `None` if `table` isn't a table of version 1, which every one is in
    /// a SHA-1 repository. The footer's checksum isn't computed: past the
    /// copy of the header, it covers only where the indexes are.
    fn of(table: &'t [u8]) -> Option<Blocks<'t>> {
        let (table, footer) = table.split_at_checked(table.len().checked_sub(FOOTER)?)?;
        let header = table.get(..HEADER)?;
        (header.starts_with(b"REFT\x01") && footer.starts_with(header)).then(|| Blocks {
            table,
            at: 0,
            padded: be24(&header[5..]),
        })
    }

    /// The records of the next block, or `Some(None)` after the last one.
    /// `None` if the block is malformed.
    fn next(&mut self) -> Option<Option<Iter<'t, u8>>> {
        // The first block counts the table's header as its own.
        let start = if self.at == 0 { HEADER } else { 0 };
        let block = self.table.get(self.at..).unwrap_or_default();
        match block.get(start) {
            Some(b'r') => {}
            None | Some(b'g' | b'i' | b'o') => return Some(None),
            Some(_) => return None,
        }
        let len = be24(block.get(start + 1..start + 4)?);
        if self.padded != 0 && len > self.padded {
            return None;
        }
        let (block, rest) = block.split_at_checked(len)?;
        // The block ends with where some records start, 3 bytes each, and
        // how many of those there are.
        let (block, count) = block.split_last_chunk()?;
        let end = (block.len()).checked_sub(3 * usize::from(u16::from_be_bytes(*count)))?;
        let records = (block.get(start + 4..end)).filter(|records| !records.is_empty())?;
        // A block that isn't padded ends where the next one starts.
        let padded = self.padded != 0 && matches!(rest.first(), None | Some(0));
        self.at += if padded { self.padded } else { len };
        Some(Some(records.iter()))
    }
}

/// Reads the next record from `bytes`: what it says, and its name, in place
/// of the one before it in `name`. It `shares` the start of that name,
/// unless it is the first in its block. `None` if it is malformed, or its
/// name isn't past the one before it.
fn record<'t>(bytes: &mut Iter<'t, u8>, name: &mut Vec<u8>, shares: bool) -> Option<Value<'t>> {
    let shared = usize::try_from(varint(&mut bytes.by_ref().copied())?).ok()?;
    let more = varint(&mut bytes.by_ref().copied())?;
    let suffix = take(bytes, more >> 3)?;
    if (shared != 0 && !shares) || name.get(shared..)? >= suffix || suffix.contains(&0) {
        return None;
    }
    name.truncate(shared);
    name.extend_from_slice(suffix);
    // When the ref last changed, which the order of the tables says too.
    varint(&mut bytes.by_ref().copied())?;
    let mut id = || Some(Id(take(bytes, 20)?.try_into().ok()?));
    match more & 7 {
        0 => Some(Value::Deleted),
        1 => id().map(Value::Object),
        // A tag, and what it names.
        2 => id().and_then(|tag| id().map(|_| Value::Object(tag))),
        3 => {
            let len = varint(&mut bytes.by_ref().copied())?;
            take(bytes, len).map(Value::Symbolic)
        }
        _ => None,
    }
}

/// Takes the next `len` of `bytes`.
fn take<'t>(bytes: &mut Iter<'t, u8>, len: u64) -> Option<&'t [u8]> {
    let (taken, rest) = (bytes.as_slice()).split_at_checked(usize::try_from(len).ok()?)?;
    *bytes = rest.iter();
    Some(taken)
}

fn be24(bytes: &[u8]) -> usize {
    (bytes[..3].iter()).fold(0, |value, &byte| value << 8 | usize::from(byte))
}
