//! The words of a share's records, in the Agentfile's line syntax, which the
//! server writes and `ap` reads back. The `cow` module of the server says
//! what each record means.

use std::collections::BTreeSet;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io::{self, BufRead, Read};
use std::mem::MaybeUninit;
#[cfg(target_os = "linux")]
use std::os::fd::AsFd;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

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
pub fn counted(mut text: impl BufRead, holds: impl Fn(&[u8], u64) -> bool) -> io::Result<u64> {
    let mut counted = 0;
    // The last group, where it starts and what it moves, while nothing
    // follows it.
    let mut last = None;
    // How many records of the group that is being read are still to come.
    let mut left = 0;
    let mut start = 0;
    let mut line = Vec::new();
    while next_line(&mut text, &mut line)? {
        let end = start + line.len() as u64 + 1;
        match (left, moved(&line)) {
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
    Ok(match last {
        Some((start, path, ino)) if counted > start && !holds(&path, ino) => start,
        _ => counted,
    })
}

/// Reads the next line of `text` into `line`, without its newline. Returns
/// whether there was one. The last line of a file may have no newline, and
/// then a server stopped writing it, so it is none.
pub(crate) fn next_line(text: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<bool> {
    line.clear();
    text.read_until(b'\n', line)?;
    Ok(line.pop_if(|byte| *byte == b'\n').is_some())
}

/// How much of `text`, the records of the tree in the directory `tree`,
/// counts, as [`counted`] says.
pub fn counted_in(text: &[u8], tree: &Path) -> io::Result<usize> {
    let counted = counted(text, |path, ino| {
        inode_beneath(tree, path).is_ok_and(|copy| copy == ino)
    })?;
    Ok(counted as usize)
}

/// The inode of what is at `path` beneath the directory `tree`.
fn inode_beneath(tree: &Path, path: &[u8]) -> io::Result<u64> {
    let (dir, name) = directory_beneath(tree, path)?;
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the descriptor is open, the name is a C string, and `stat` has
    // room for the result.
    let done = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if done != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so it wrote the whole struct.
    Ok(unsafe { stat.assume_init() }.st_ino)
}

/// The directory that `path` is in beneath the directory `tree`, opened to
/// look names up, and the name of `path` there. Each name is looked up in the
/// one before it, following no symlink, as the server does, so the path can
/// be longer than one call takes.
fn directory_beneath(tree: &Path, path: &[u8]) -> io::Result<(File, CString)> {
    #[cfg(target_os = "linux")]
    const SEARCH: libc::c_int = libc::O_PATH | libc::O_DIRECTORY;
    #[cfg(target_os = "macos")]
    const SEARCH: libc::c_int = libc::O_SEARCH;
    let mut dir = File::open(tree)?;
    let mut names = path.split(|&byte| byte == b'/');
    let last = CString::new(names.next_back().unwrap_or_default())?;
    for name in names {
        dir = open_in(&dir, &CString::new(name)?, SEARCH)?;
    }
    Ok((dir, last))
}

/// Opens `name` in the directory `dir`, following no symlink.
fn open_in(dir: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: the descriptor is open, and the name is a C string.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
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
/// holds the records' `flock` meanwhile, as a server does. As the next server
/// would, it first drops what of the records doesn't count, and syncs what a
/// server that stopped inside a move may not have.
pub fn forget(state: &Path, paths: &[&[u8]]) -> io::Result<()> {
    let tree = state.join("tree");
    let at = |path: &[u8]| tree.join(OsStr::from_bytes(path));
    let there: Vec<&[u8]> = (paths.iter().copied())
        .filter(|path| valid_path(path) && fs::symlink_metadata(at(path)).is_ok())
        .collect();
    if there.is_empty() {
        return Ok(());
    }
    let (records, text) = hold(state)?;
    // The first `DELETE` makes the last move count, whatever the tree holds.
    sync_moves(&tree, &text)?;
    let mut lines = Vec::new();
    for path in &there {
        lines.extend(b"DELETE");
        quote(&mut lines, path);
        lines.push(b'\n');
    }
    records.write_all_at(&lines, text.len() as u64)?;
    records.sync_data()?;
    for path in there {
        let path = at(path);
        match fs::symlink_metadata(&path)?.is_dir() {
            true => store::remove_tree_in(&tree, &path)?,
            false => fs::remove_file(&path)?,
        }
    }
    Ok(())
}

/// Opens the records of the share of kept state in the directory `state`
/// with their `flock` held, as a server holds it, and drops what of them
/// doesn't count, as the next server would. Returns them with what they hold.
fn hold(state: &Path) -> io::Result<(File, Vec<u8>)> {
    let records = File::options()
        .read(true)
        .write(true)
        .open(state.join("records"))?;
    records.lock()?;
    let text = read_held(&records, state)?;
    records.set_len(text.len() as u64)?;
    Ok((records, text))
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
    text.truncate(counted_in(&text, &state.join("tree"))?);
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
    add_group(state, path, path, lines)
}

/// As [`add`] does, puts a directory at `path`, where a whiteout is, and adds
/// `lines`, which say so. The tree holds the directory at `from`, where no
/// record names it, with every copy that they name. They count once it is at
/// `path`, and the whiteout is there until then.
pub fn replace_whiteout(
    state: &Path,
    path: &[u8],
    from: &[u8],
    lines: &[Vec<u8>],
) -> io::Result<()> {
    add_group(state, path, from, lines)
}

/// Adds `lines` as [`add`] does, and moves the copy that is at `from` in the
/// tree to `path`, if that is another path.
fn add_group(state: &Path, path: &[u8], from: &[u8], lines: &[Vec<u8>]) -> io::Result<()> {
    let tree = state.join("tree");
    let at = |path: &[u8]| tree.join(OsStr::from_bytes(path));
    let ino = fs::symlink_metadata(at(from))?.ino();
    let (records, text) = hold(state)?;
    if sync_filesystem(&records).is_err() {
        // It also fails when the disk lost what another program wrote, so
        // the copies themselves say whether this may go on.
        sync_copies(lines, |named| match named.strip_prefix(path) {
            Some(rest) if rest.is_empty() || rest[0] == b'/' => at(&[from, rest].concat()),
            _ => at(named),
        })?;
        sync_moves(&tree, &text)?;
    }
    let mut group = b"MOVE".to_vec();
    quote(&mut group, path);
    group.extend(format!(" {ino} {}\n", lines.len()).bytes());
    group.extend(lines.iter().flatten());
    if from != path {
        records.write_all_at(&group, text.len() as u64)?;
        records.sync_data()?;
        // The next server makes the whiteout's file again if this stops here.
        match fs::remove_file(at(path)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            removed => removed?,
        }
        fs::rename(at(from), at(path))?;
        File::open(at(path).parent().expect("it is in the tree"))?.sync_all()?;
    }
    group.extend(b"MOVED");
    quote(&mut group, path);
    group.push(b'\n');
    records.write_all_at(&group, text.len() as u64)?;
    records.sync_data()
}

/// Syncs each copy that `lines`, whole records, name, which is where `at` says,
/// and the directory that names it. A `DELETE` names none.
fn sync_copies(lines: &[Vec<u8>], at: impl Fn(&[u8]) -> PathBuf) -> io::Result<()> {
    let mut copies = BTreeSet::new();
    for line in lines {
        let mut words = Words::new(line.strip_suffix(b"\n").unwrap_or(line));
        if words.bare() != Some(b"DELETE")
            && let Some(path) = words.quoted()
        {
            let copy = at(&path);
            copies.extend(copy.parent().map(Path::to_owned));
            copies.insert(copy);
        }
    }
    for copy in copies {
        File::open(copy)?.sync_all()?;
    }
    Ok(())
}

/// Syncs each directory in `tree` where a move in `text`, the records that
/// count, gave a copy a name, if the move has no `MOVED`. The server that made
/// it may have stopped before it synced the directory.
fn sync_moves(tree: &Path, text: &[u8]) -> io::Result<()> {
    let mut paths = BTreeSet::new();
    unfinished(text, |path| {
        paths.insert(path);
    })?;
    for path in paths {
        let dir = directory_beneath(tree, &path)
            .and_then(|(dir, _)| open_in(&dir, c".", libc::O_RDONLY | libc::O_DIRECTORY));
        match dir {
            // The agent has removed the directory since, or put something
            // else in its place.
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                ) => {}
            dir => dir?.sync_all()?,
        }
    }
    Ok(())
}

/// Calls `found` with each path where a move in `text`, whole groups of
/// records, gave a copy a name, if no `MOVED` follows the move's group: where
/// its `MOVE` says, and the other path of an exchange, which its group deletes
/// and then names. A whiteout at an old name is in no need of a sync, because
/// the next server makes one that the tree lacks.
pub(crate) fn unfinished(mut text: impl BufRead, mut found: impl FnMut(Vec<u8>)) -> io::Result<()> {
    let mut line = Vec::new();
    let mut more = next_line(&mut text, &mut line)?;
    while more {
        let Some((to, _, count)) = moved(&line) else {
            more = next_line(&mut text, &mut line)?;
            continue;
        };
        let mut done = b"MOVED".to_vec();
        quote(&mut done, &to);
        let mut named = vec![to];
        let mut deleted = None;
        for _ in 0..count {
            next_line(&mut text, &mut line)?;
            let mut words = Words::new(&line);
            let word = words.bare();
            let path = words.quoted().filter(|path| valid_path(path));
            if word == Some(b"DELETE") {
                deleted = path;
            } else if path == deleted && (word, words.rest) != (Some(b"CHAR"), b"0 0 0") {
                // Its attributes, which follow, name it again.
                named.extend(deleted.take());
            }
        }
        more = next_line(&mut text, &mut line)?;
        if !more || line != done {
            named.into_iter().for_each(&mut found);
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
            let counted = counted(text.as_bytes(), holds).unwrap();
            assert_eq!(counted, len as u64, "{text:?}");
        }
        // Only a last group may be one whose move didn't happen.
        assert!(!asked.get());
    }

    #[test]
    fn a_directory_counts_once_it_has_the_whiteouts_place() {
        let state = std::env::temp_dir().join(format!("ap-records-place-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        let (new, top) = (state.join("tree/new"), state.join("tree/a/top"));
        fs::create_dir_all(new.join("in")).unwrap();
        // It can't replace this, so it stops once the group is written.
        fs::create_dir_all(top.join("other")).unwrap();
        let before = b"DIR \"a\" 755\nCHAR \"a/top\" 0 0 0\n".to_vec();
        fs::write(state.join("records"), &before).unwrap();
        let lines = [
            "DELETE \"a/top\"\n",
            "DIR \"a/top\" 755\n",
            "DIR \"a/top/in\" 755\n",
        ];
        let replace = || {
            let lines = lines.map(|line| line.as_bytes().to_vec());
            replace_whiteout(&state, b"a/top", b"new", &lines)
        };
        replace().unwrap_err();
        assert!(fs::read(state.join("records")).unwrap().len() > before.len());
        assert_eq!(read(&state).unwrap(), before);

        // With the whiteout's file there, or lost, it does.
        for file in [true, false] {
            fs::create_dir_all(new.join("in")).unwrap();
            fs::remove_dir_all(&top).unwrap();
            fs::write(state.join("records"), &before).unwrap();
            if file {
                fs::write(&top, "").unwrap();
            }
            replace().unwrap();
            assert!(top.join("in").is_dir() && !new.exists());
            let after = String::from_utf8(read(&state).unwrap()).unwrap();
            assert!(after.contains(&lines.concat()), "{after}");
            assert!(after.ends_with("MOVED \"a/top\"\n"), "{after}");
        }
        fs::remove_dir_all(&state).unwrap();
    }

    // A share server reaches a path one name at a time, so the agent can move
    // a file to one that is too long for the host to look up at once.
    #[test]
    fn a_last_move_to_a_path_too_long_to_look_up_counts_while_the_tree_holds_it() {
        let state = std::env::temp_dir().join(format!("ap-records-long-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        let tree = state.join("tree");
        let half = |name: &str| vec![name.repeat(100); libc::PATH_MAX as usize / 200 + 1].join("/");
        let (above, beneath) = (half("a"), half("b"));
        let first = "b".repeat(100);
        fs::create_dir_all(tree.join(&above)).unwrap();
        fs::create_dir_all(tree.join(&beneath)).unwrap();
        let copy = tree.join(&beneath).join("x");
        fs::write(&copy, "").unwrap();
        let ino = fs::symlink_metadata(&copy).unwrap().ino();
        let path = format!("{above}/{beneath}/x");
        let before = "FILE \"a\" 644\n";
        let text = |ino| format!("{before}MOVE \"{path}\" {ino} 1\nFILE \"{path}\" 644\n");
        let (held, other) = (text(ino), text(ino + 1));
        // Each half can be looked up, so the lower one is made, and loses the
        // copy, before it moves into place.
        let moved = tree.join(&above).join(&first);
        fs::rename(tree.join(&first), &moved).unwrap();
        let whole = fs::symlink_metadata(tree.join(&path)).map_err(|error| error.kind());
        let there = [&held, &other].map(|text| counted_in(text.as_bytes(), &tree).unwrap());
        fs::rename(&moved, tree.join(&first)).unwrap();
        fs::remove_file(&copy).unwrap();
        fs::rename(tree.join(&first), &moved).unwrap();
        let gone = counted_in(held.as_bytes(), &tree).unwrap();
        fs::remove_dir_all(&state).unwrap();
        assert_eq!(whole.unwrap_err(), io::ErrorKind::InvalidFilename);
        assert_eq!(there, [held.len(), before.len()]);
        assert_eq!(gone, before.len());
    }
}
