//! The words of a share's records, in the Agentfile's line syntax, which the
//! server writes and `ap` reads back. The `cow` module of the server says
//! what each record means.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
#[cfg(target_os = "linux")]
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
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

/// How much of `text`, a share's records, counts, as each reader reads
/// them. A last line with no newline is one a server stopped writing. The
/// records of a move come as one group, after a `MOVE` record that says
/// where the move puts a copy in the tree, the copy's inode, and how many
/// records follow. A server writes the group before it moves the copy, and
/// `MOVED` after. [`add`] writes one too, for a copy that is there already.
/// So a group counts once it is whole, and a last group, which nothing
/// follows, only once `holds` says that the tree holds that inode at that
/// path. A server that stopped before it moved the copy leaves the records
/// as they were.
pub fn counted(text: &[u8], holds: impl Fn(&[u8], u64) -> bool) -> usize {
    let mut counted = 0;
    // The last group, where it starts and what it moves, while nothing
    // follows it.
    let mut last = None;
    // How many records of the group that is being read are still to come.
    let mut left = 0;
    let mut start = 0;
    for line in text.split_inclusive(|&byte| byte == b'\n') {
        let end = start + line.len();
        let Some(line) = line.strip_suffix(b"\n") else {
            break;
        };
        match (left, moved(line)) {
            (0, Some((path, ino, count))) => {
                last = Some((start, path, ino));
                left = count;
            }
            (0, None) => last = None,
            _ => left -= 1,
        }
        if left == 0 {
            counted = end;
        }
        start = end;
    }
    match last {
        Some((start, path, ino)) if counted > start && !holds(&path, ino) => start,
        _ => counted,
    }
}

/// How much of `text`, the records of the tree in the directory `tree`,
/// counts, as [`counted`] says.
pub fn counted_in(text: &[u8], tree: &Path) -> usize {
    counted(text, |path, ino| {
        let copy = fs::symlink_metadata(tree.join(OsStr::from_bytes(path)));
        copy.is_ok_and(|copy| copy.ino() == ino)
    })
}

/// The path, the inode, and the count of a `MOVE` record.
fn moved(line: &[u8]) -> Option<(Vec<u8>, u64, u64)> {
    let mut words = Words::new(line);
    if words.bare()? != b"MOVE" {
        return None;
    }
    let path = words.quoted().filter(|path| valid_path(path))?;
    let ino = number(words.bare()?)?;
    let count = number(words.bare()?)?;
    words.end()?;
    Some((path, ino, count))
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
/// holds the records' `flock` meanwhile, as a server does, and first drops
/// what of the records doesn't count, as the next server would.
pub fn forget(state: &Path, paths: &[&[u8]]) -> io::Result<()> {
    let tree = state.join("tree");
    let at = |path: &[u8]| tree.join(OsStr::from_bytes(path));
    let there: Vec<&[u8]> = (paths.iter().copied())
        .filter(|path| valid_path(path) && fs::symlink_metadata(at(path)).is_ok())
        .collect();
    if there.is_empty() {
        return Ok(());
    }
    let (records, whole) = hold(state)?;
    let mut lines = Vec::new();
    for path in &there {
        lines.extend(b"DELETE");
        quote(&mut lines, path);
        lines.push(b'\n');
    }
    records.write_all_at(&lines, whole)?;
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

/// Opens the records of the share of kept state in the directory `state`
/// with their `flock` held, as a server holds it, and drops what of them
/// doesn't count, as the next server would. Returns them with how long they
/// are.
fn hold(state: &Path) -> io::Result<(File, u64)> {
    let records = File::options()
        .read(true)
        .write(true)
        .open(state.join("records"))?;
    records.lock()?;
    let whole = read_held(&records, state)?.len() as u64;
    records.set_len(whole)?;
    Ok((records, whole))
}

/// What counts of the records of the share of kept state in the directory
/// `state`, or nothing where no server has served it.
pub fn read(state: &Path) -> io::Result<Vec<u8>> {
    match hold_shared(state)? {
        Some(records) => read_held(&records, state),
        None => Ok(Vec::new()),
    }
}

/// Opens the records of the share of kept state in the directory `state`, if
/// a server has served it, and shares their `flock`, because another run's
/// server can change them, and take back what it wrote.
fn hold_shared(state: &Path) -> io::Result<Option<File>> {
    let records = match File::open(state.join("records")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        records => records?,
    };
    records.lock_shared()?;
    Ok(Some(records))
}

/// What counts of `records`, those of the share of kept state in the
/// directory `state`, whose `flock` the caller holds.
fn read_held(mut records: &File, state: &Path) -> io::Result<Vec<u8>> {
    let mut text = Vec::new();
    records.read_to_end(&mut text)?;
    text.truncate(counted_in(&text, &state.join("tree")));
    Ok(text)
}

/// Adds `lines`, each a record with its newline, to the share of kept state
/// in the directory `state`, for every server that starts after this. They
/// are a group, as a move's are, so all of them count or none do, even if
/// this is killed. Each is of something beneath `path` or of `path` itself,
/// which the tree holds already, with every copy that they name. It syncs
/// the tree first, because a power loss can keep the records and lose a
/// copy.
pub fn add(state: &Path, path: &[u8], lines: &[Vec<u8>]) -> io::Result<()> {
    let ino = fs::symlink_metadata(state.join("tree").join(OsStr::from_bytes(path)))?.ino();
    let (records, whole) = hold(state)?;
    if sync_filesystem(&records).is_err() {
        // It also fails when the disk lost what another program wrote, so
        // the copies themselves say whether this may go on.
        sync_copies(&state.join("tree"), lines)?;
    }
    let mut group = b"MOVE".to_vec();
    quote(&mut group, path);
    group.extend(format!(" {ino} {}\n", lines.len()).bytes());
    group.extend(lines.iter().flatten());
    group.extend(b"MOVED");
    quote(&mut group, path);
    group.push(b'\n');
    records.write_all_at(&group, whole)?;
    records.sync_data()
}

/// Syncs each copy in the directory `tree` that `lines`, whole records, name,
/// and the directory that names it. A record of a deletion can name one that
/// isn't there.
fn sync_copies(tree: &Path, lines: &[Vec<u8>]) -> io::Result<()> {
    let mut copies = BTreeSet::new();
    for line in lines {
        let mut words = Words::new(line.strip_suffix(b"\n").unwrap_or(line));
        words.bare();
        if let Some(path) = words.quoted() {
            let copy = tree.join(OsStr::from_bytes(&path));
            copies.extend(copy.parent().map(Path::to_owned));
            copies.insert(copy);
        }
    }
    for copy in copies {
        match File::open(copy) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            copy => copy?.sync_all()?,
        }
    }
    Ok(())
}

/// Syncs all that the filesystem of `file` holds, which takes one call for
/// any number of files.
fn sync_filesystem(file: &File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        crate::sys::syncfs(file.as_fd())
    }
    // macOS has no call for one filesystem. Its `sync` may return before the
    // files are on the disk, so there a power cut can still lose them.
    #[cfg(not(target_os = "linux"))]
    {
        let _ = file;
        // SAFETY: `sync` takes nothing, and can't fail.
        unsafe { libc::sync() };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs::TryLockError;

    use super::*;

    #[test]
    fn no_server_changes_records_while_they_are_read() {
        let state = std::env::temp_dir().join(format!("ap-records-read-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        fs::create_dir_all(&state).unwrap();
        assert!(hold_shared(&state).unwrap().is_none());
        let server = File::create(state.join("records")).unwrap();
        let read = hold_shared(&state).unwrap();
        assert!(matches!(server.try_lock(), Err(TryLockError::WouldBlock)));
        // Another run can read them too.
        server.try_lock_shared().unwrap();
        drop((read, server));
        fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn a_move_counts_once_its_group_is_whole_and_the_tree_shows_it() {
        let before = "FILE \"a\" 644\n";
        let group = "MOVE \"b\" 7 2\nFILE \"b\" 644\nDELETE \"a\"\n";
        let moved = |path: &[u8], ino| path == b"b" && ino == 7;
        let unmoved = |_: &[u8], _| false;
        let asked = std::cell::Cell::new(false);
        let asking = |_: &[u8], _| {
            asked.set(true);
            false
        };
        type Holds<'a> = &'a dyn Fn(&[u8], u64) -> bool;
        let cases: [(String, Holds, usize); 7] = [
            (format!("{before}FILE \"half"), &moved, before.len()),
            (
                format!("{before}{group}"),
                &moved,
                before.len() + group.len(),
            ),
            (format!("{before}{group}"), &unmoved, before.len()),
            (
                format!("{before}MOVE \"b\" 7 2\nFILE \"b\" 644\n"),
                &moved,
                before.len(),
            ),
            (
                format!("{before}MOVE \"b\" 7 2\nFILE \"b\" 6"),
                &moved,
                before.len(),
            ),
            (
                format!("{group}{before}"),
                &asking,
                group.len() + before.len(),
            ),
            (
                format!("{group}MOVED \"b\"\n"),
                &asking,
                group.len() + "MOVED \"b\"\n".len(),
            ),
        ];
        for (text, holds, len) in cases {
            assert_eq!(counted(text.as_bytes(), holds), len, "{text:?}");
        }
        // Only a last group may be one whose move didn't happen.
        assert!(!asked.get());
    }
}
