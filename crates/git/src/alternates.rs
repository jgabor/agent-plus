//! Finds the alternates of an object directory: the others that git reads
//! objects from too, by git's `gitrepository-layout(5)`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use crate::{Reader, digit, read};

/// How many alternates of alternates git follows, one after the other.
const MAX_DEPTH: usize = 5;

/// The alternates of the object directory `objects`, and theirs, each once.
/// As git does, it skips one that isn't there, and a list that it can't read.
pub(crate) fn alternates(reader: &dyn Reader, objects: &Path) -> Vec<PathBuf> {
    let Ok(objects) = objects.canonicalize() else {
        return Vec::new();
    };
    let mut found = vec![objects];
    follow(reader, 0, 0, &mut found);
    found.split_off(1)
}

/// Adds to `found` the alternates of the one at `at` in it, which is `depth`
/// alternates away from the first.
fn follow(reader: &dyn Reader, at: usize, depth: usize, found: &mut Vec<PathBuf>) {
    let list = found[at].join("info").join("alternates");
    let Ok(Some(list)) = read(reader, &list, usize::MAX) else {
        return;
    };
    for path in listed(&list) {
        // A relative path starts at the object directory that names it.
        if let Ok(path) = found[at].join(path).canonicalize()
            && path.is_dir()
            && !found.contains(&path)
        {
            found.push(path);
            if depth < MAX_DEPTH {
                follow(reader, found.len() - 1, depth + 1, found);
            }
        }
    }
}

/// The paths that `list` names, one to a line. A line that starts with `#`
/// is a comment, and a path that starts with `"` is quoted as C quotes it,
/// unless its quoting is broken.
fn listed(mut list: &[u8]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    while !list.is_empty() {
        let line = list.split(|&b| b == b'\n').next().unwrap_or_default();
        let (path, len) = match line.first() {
            Some(b'#') => (Vec::new(), line.len()),
            Some(b'"') => unquote(list).unwrap_or_else(|| (line.to_vec(), line.len())),
            _ => (line.to_vec(), line.len()),
        };
        if !path.is_empty() {
            paths.push(OsString::from_vec(path).into());
        }
        // Git skips the byte after a path, whatever it is.
        list = list.get(len + 1..).unwrap_or_default();
    }
    paths
}

/// What the quoted string that `text` starts with holds, and how long it is
/// with its quotes, or `None` if git wouldn't unquote it.
fn unquote(text: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut out = Vec::new();
    let mut at = 1;
    loop {
        let byte = *text.get(at)?;
        at += 1;
        if byte == b'"' {
            return Some((out, at));
        }
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        let escape = *text.get(at)?;
        at += 1;
        out.push(match escape {
            b'a' => 0x07,
            b'b' => 0x08,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 0x0b,
            b'f' => 0x0c,
            b'r' => b'\r',
            b'\\' | b'"' => escape,
            b'0'..=b'3' => {
                let octal = |at: usize| digit(*text.get(at)?).filter(|digit| *digit < 8);
                let (middle, low) = (octal(at)?, octal(at + 1)?);
                at += 2;
                ((escape - b'0') << 6) | (middle << 3) | low
            }
            _ => return None,
        });
    }
}
