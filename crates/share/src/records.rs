//! The words of a share's records, in the Agentfile's line syntax, which the
//! server writes and `ap` reads back. The `cow` module of the server says
//! what each record means.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Adds a space, then `bytes` quoted, with `\"`, `\\`, and `\xNN` for a
/// control character or a byte that isn't UTF-8.
pub fn quote(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b' ');
    out.push(b'"');
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '"' => out.extend(b"\\\""),
                '\\' => out.extend(b"\\\\"),
                c if c.is_ascii_control() => out.extend(format!("\\x{:02x}", c as u8).bytes()),
                c => out.extend(c.encode_utf8(&mut [0; 4]).bytes()),
            }
        }
        for byte in chunk.invalid() {
            out.extend(format!("\\x{byte:02x}").bytes());
        }
    }
    out.push(b'"');
}

/// The words of a record: bare ones, split at a space, and quoted ones.
pub struct Words<'a> {
    rest: &'a [u8],
}

impl<'a> Words<'a> {
    pub fn new(line: &'a [u8]) -> Self {
        Self { rest: line }
    }

    pub fn bare(&mut self) -> Option<&'a [u8]> {
        if self.rest.is_empty() || self.rest.first() == Some(&b'"') {
            return None;
        }
        let end = (self.rest.iter())
            .position(|&byte| byte == b' ')
            .unwrap_or(self.rest.len());
        let word = &self.rest[..end];
        self.rest = self.rest.get(end + 1..).unwrap_or_default();
        (!word.is_empty()).then_some(word)
    }

    /// A quoted word, with `\"`, `\\`, and `\xNN` read back.
    pub fn quoted(&mut self) -> Option<Vec<u8>> {
        let mut bytes = self.rest.strip_prefix(b"\"")?.iter();
        let mut word = Vec::new();
        loop {
            match *bytes.next()? {
                b'"' => break,
                b'\\' => match *bytes.next()? {
                    b'x' => {
                        let high = (*bytes.next()? as char).to_digit(16)?;
                        let low = (*bytes.next()? as char).to_digit(16)?;
                        word.push((high * 16 + low) as u8);
                    }
                    byte @ (b'"' | b'\\') => word.push(byte),
                    _ => return None,
                },
                byte => word.push(byte),
            }
        }
        let rest = bytes.as_slice();
        self.rest = match rest.first() {
            None => rest,
            Some(b' ') => &rest[1..],
            Some(_) => return None,
        };
        Some(word)
    }

    /// Whether the record has no words left.
    pub fn end(&self) -> Option<()> {
        self.rest.is_empty().then_some(())
    }
}

/// A decimal number.
pub fn number(word: &[u8]) -> Option<u64> {
    std::str::from_utf8(word).ok()?.parse().ok()
}

/// A mode's permissions, in octal.
pub fn mode(word: &[u8]) -> Option<u32> {
    u32::from_str_radix(std::str::from_utf8(word).ok()?, 8)
        .ok()
        .filter(|mode| mode & !0o7777 == 0)
}

/// How much of `text`, a share's records, counts: each whole line. A last
/// line with no newline is one a server stopped writing.
pub fn counted(text: &[u8], _holds: impl Fn(&[u8], u64) -> bool) -> usize {
    text.iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |end| end + 1)
}

/// Whether `path` names something beneath a share's root: names joined by
/// `/`, none of them empty, `.`, or `..`.
pub fn valid_path(path: &[u8]) -> bool {
    !path.is_empty()
        && !path.contains(&0)
        && path
            .split(|&byte| byte == b'/')
            .all(|name| !matches!(name, b"" | b"." | b".."))
}

/// Removes each of `paths` that is there, with everything beneath it, from
/// the share of kept state in the directory `state`, for every server that
/// starts after this: from its tree, after a `DELETE` record for it. It
/// holds the records' `flock` meanwhile, as a server does, and drops a last
/// record that a server stopped writing first, as the next server would.
pub fn forget(state: &Path, paths: &[&[u8]]) -> io::Result<()> {
    let tree = state.join("tree");
    let at = |path: &[u8]| tree.join(OsStr::from_bytes(path));
    let there: Vec<&[u8]> = (paths.iter().copied())
        .filter(|path| valid_path(path) && fs::symlink_metadata(at(path)).is_ok())
        .collect();
    if there.is_empty() {
        return Ok(());
    }
    let records = File::options()
        .read(true)
        .write(true)
        .open(state.join("records"))?;
    records.lock()?;
    let text = fs::read(state.join("records"))?;
    let whole = text
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |end| end + 1);
    records.set_len(whole as u64)?;
    let mut lines = Vec::new();
    for path in &there {
        lines.extend(b"DELETE");
        quote(&mut lines, path);
        lines.push(b'\n');
    }
    records.write_all_at(&lines, whole as u64)?;
    records.sync_data()?;
    for path in there {
        let path = at(path);
        match fs::symlink_metadata(&path)?.is_dir() {
            true => fs::remove_dir_all(&path)?,
            false => fs::remove_file(&path)?,
        }
    }
    Ok(())
}
