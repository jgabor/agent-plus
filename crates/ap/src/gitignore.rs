//! Which files git ignores, from the `.gitignore` files in a directory.
//!
//! This follows gitignore(5), and where the page is silent it follows git's
//! own `dir.c` and `wildmatch.c`, so the answer is the one `git check-ignore`
//! gives. Only `.gitignore` files inside the directory count: not
//! `.git/info/exclude`, `core.excludesFile`, or files above the directory.
//! Names are compared as bytes, and case matters.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Component, Path};
use std::rc::Rc;

/// Flag that opens a directory to traverse or stat its entries without
/// requiring read permission (`O_PATH` on Linux, `O_SEARCH` on macOS).
#[cfg(target_os = "linux")]
const DIR_SEARCH: libc::c_int = libc::O_PATH;
#[cfg(target_os = "macos")]
const DIR_SEARCH: libc::c_int = libc::O_SEARCH;

/// The `.gitignore` files under one directory.
pub struct Gitignore {
    /// Each `.gitignore` that was read, by the directory that holds it. A
    /// directory is its path relative to the root, as bytes, with a trailing
    /// `/`, and the root is empty.
    files: Vec<(Vec<u8>, Vec<Pattern>)>,
    /// How many more steps matching may take. A few short patterns can take
    /// longer than anyone waits.
    steps: Cell<u64>,
    /// How many paths `matches` has checked.
    #[cfg(test)]
    matched: Cell<usize>,
}

impl Default for Gitignore {
    fn default() -> Self {
        Gitignore::within(u64::MAX)
    }
}

struct Pattern {
    /// The pattern, without its `!`, its trailing `/`, or a leading `/`.
    glob: Vec<u8>,
    negated: bool,
    dir_only: bool,
    /// A pattern with no `/` but a trailing one matches a name at any depth.
    /// Any other is matched against the path below its directory.
    anywhere: bool,
}

impl Gitignore {
    /// One that takes at most this many steps to match paths, for patterns
    /// that an agent wrote.
    pub fn within(steps: u64) -> Self {
        Gitignore {
            files: Vec::new(),
            steps: Cell::new(steps),
            #[cfg(test)]
            matched: Cell::default(),
        }
    }

    /// Whether matching took more steps than it may, so that what this says
    /// of a path means nothing.
    pub fn is_spent(&self) -> bool {
        self.steps.get() == 0
    }

    /// Reads every `.gitignore` under `root`. Like git, it doesn't look
    /// inside an ignored directory or `.git`, and doesn't follow symlinks,
    /// including a `.gitignore` that is one. In a directory you can't list,
    /// it looks only in the directories at or above one of `changed`, paths
    /// relative to `root`, because someone who can search it can still reach
    /// what it holds by name. A `.gitignore` you can't read fails this if
    /// one of `changed` is beneath its directory. Otherwise nothing asks what
    /// is ignored there, so this doesn't look any deeper.
    pub fn load<'a>(
        root: &Path,
        changed: impl Iterator<Item = &'a [u8]> + Clone,
    ) -> io::Result<Self> {
        let mut ignore = Gitignore::default();
        // The directories still to read: the open anchor directory (`None`
        // for `AT_FDCWD` at `root`), the path relative to that anchor, and
        // the path relative to `root`. It is a list, because yours can be
        // deeper than the stack is.
        let mut left = vec![(
            None::<Rc<File>>,
            root.as_os_str().as_encoded_bytes().to_vec(),
            Vec::new(),
        )];
        while let Some((anchor, rel, dir)) = left.pop() {
            let name = c_path(&rel)?;
            let (base, extra) = match &anchor {
                Some(anchor) => (anchor.as_raw_fd(), libc::O_NOFOLLOW),
                None => (libc::AT_FDCWD, 0),
            };
            let Some((fd, readable)) = open_dir(base, &name, extra)? else {
                continue;
            };
            let here = Rc::new(fd);
            let mut below = changed
                .clone()
                .filter_map(|path| path.strip_prefix(&dir[..]))
                .filter(|path| !path.is_empty());
            if crate::add::stat_at(&here, c".gitignore")
                .is_ok_and(|stat| is_kind(&stat, libc::S_IFREG))
            {
                let mut content = Vec::new();
                let read = open_at(
                    here.as_raw_fd(),
                    c".gitignore",
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY,
                )
                .and_then(|mut file| file.read_to_end(&mut content));
                match read {
                    Ok(_) => ignore.push(dir.clone(), &content),
                    Err(error) if below.next().is_some() => {
                        let mut file = Vec::new();
                        crate::pending::quote(&mut file, &dir, b".gitignore");
                        let why = format!(
                            "can't read {}, which may name files the agent changed: {error}",
                            String::from_utf8_lossy(&file)
                        );
                        return Err(io::Error::new(error.kind(), why));
                    }
                    Err(_) => continue,
                }
            }
            let names = if readable {
                directories(&here)?
            } else {
                let names: BTreeSet<Vec<u8>> = below
                    .filter_map(|path| path.split(|&b| b == b'/').next())
                    .map(<[u8]>::to_vec)
                    .collect();
                names
                    .into_iter()
                    .filter(|name| {
                        CString::new(name.as_slice()).is_ok_and(|name| {
                            crate::add::stat_at(&here, &name)
                                .is_ok_and(|stat| is_kind(&stat, libc::S_IFDIR))
                        })
                    })
                    .collect()
            };
            let mut children = Vec::new();
            for name in names {
                let mut sub = dir.clone();
                sub.extend_from_slice(&name);
                if name != b".git" && !ignore.matches(&sub, true) {
                    sub.push(b'/');
                    children.push((name, sub));
                }
            }
            // Reuse `anchor` while every child's `rel/name` plus its NUL still
            // fits in `PATH_MAX`; otherwise anchor all children at `here` so
            // every `openat` path fits regardless of name byte length (e.g.
            // 255-character multibyte APFS names on macOS) and `here` is not
            // pinned open by a single long sibling.
            let reuse = anchor.as_ref().filter(|_| {
                children
                    .iter()
                    .all(|(name, _)| rel.len() + 1 + name.len() < libc::PATH_MAX as usize)
            });
            for (name, sub) in children {
                let next = match reuse {
                    Some(anchor) => {
                        let mut child_rel = rel.clone();
                        crate::pending::join(&mut child_rel, &name);
                        (Some(Rc::clone(anchor)), child_rel, sub)
                    }
                    None => (Some(Rc::clone(&here)), name, sub),
                };
                left.push(next);
            }
        }
        Ok(ignore)
    }

    /// Adds the content of the `.gitignore` in `dir`, which is relative to
    /// the root, for a caller that walks the directory itself. Add a
    /// directory's file before any file below it, skip directories that are
    /// ignored or named `.git`, and don't follow symlinks, as `load` does.
    pub fn add(&mut self, dir: &Path, content: &[u8]) {
        let mut dir = relative(dir);
        if !dir.is_empty() {
            dir.push(b'/');
        }
        self.push(dir, content);
    }

    fn push(&mut self, dir: Vec<u8>, content: &[u8]) {
        let patterns = parse(content);
        if !patterns.is_empty() {
            self.files.push((dir, patterns));
        }
    }

    /// Whether git ignores `path`, which is relative to the root and names a
    /// directory when `is_dir` is set. A path inside an ignored directory is
    /// ignored too, whatever a later pattern says.
    pub fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        let rel = relative(path);
        let parents = rel.iter().enumerate().filter(|&(_, &b)| b == b'/');
        for (end, _) in parents {
            if self.matches(&rel[..end], true) {
                return true;
            }
        }
        self.matches(&rel, is_dir)
    }

    /// Whether git ignores `path`, as `is_ignored` says, for a caller that
    /// walks down from the root and found none of its parents ignored.
    /// `path` holds no `.` or `..` and no empty name.
    pub fn is_ignored_below(&self, path: &[u8], is_dir: bool) -> bool {
        self.matches(path, is_dir)
    }

    /// How many paths `matches` has checked.
    #[cfg(test)]
    pub(crate) fn matched(&self) -> usize {
        self.matched.get()
    }

    /// Whether the patterns alone ignore `path`, without its parents. The
    /// deepest `.gitignore` with a matching pattern decides, and within one
    /// file the last matching pattern does.
    fn matches(&self, path: &[u8], is_dir: bool) -> bool {
        #[cfg(test)]
        self.matched.set(self.matched.get() + 1);
        let name = match path.iter().rposition(|&b| b == b'/') {
            Some(slash) => &path[slash + 1..],
            None => path,
        };
        spend(&self.steps, self.files.len());
        let applies = self
            .files
            .iter()
            .rev()
            .filter(|(dir, _)| path.len() > dir.len() && path.starts_with(dir));
        for (dir, patterns) in applies {
            spend(&self.steps, patterns.len());
            let below = &path[dir.len()..];
            let hit = patterns.iter().rev().find(|p| {
                // A name holds no `/`, and neither does a pattern that
                // matches anywhere, so it matches the name as a path.
                let text = if p.anywhere { name } else { below };
                (is_dir || !p.dir_only) && wildmatch(&p.glob, text, &self.steps) == Match::Yes
            });
            if let Some(p) = hit {
                return !p.negated;
            }
        }
        false
    }
}

/// The patterns in a `.gitignore`.
fn parse(text: &[u8]) -> Vec<Pattern> {
    let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
    let mut patterns = Vec::new();
    let mut lines: Vec<&[u8]> = text.split(|&b| b == b'\n').collect();
    // Git reads a line only once its newline is seen, or at the end of the
    // file, so a final empty piece is no line.
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    for line in lines {
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        // Git keeps a pattern as a C string, so a NUL ends it.
        let line = line.split(|&b| b == 0).next().unwrap_or(line);
        let mut p = trim_trailing_spaces(line);
        let negated = p.first() == Some(&b'!');
        if negated {
            p = &p[1..];
        }
        let dir_only = p.last() == Some(&b'/');
        if dir_only {
            p = &p[..p.len() - 1];
        }
        let anywhere = !p.contains(&b'/');
        if !anywhere && p.first() == Some(&b'/') {
            p = &p[1..];
        }
        patterns.push(Pattern {
            glob: p.to_vec(),
            negated,
            dir_only,
            anywhere,
        });
    }
    patterns
}

/// Removes trailing spaces, but not one escaped with a backslash.
fn trim_trailing_spaces(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    let mut space = None;
    let mut i = 0;
    while i < line.len() {
        match line[i] {
            b' ' => {
                space.get_or_insert(i);
            }
            b'\\' => {
                i += 1;
                if i == line.len() {
                    return line;
                }
                space = None;
            }
            _ => space = None,
        }
        i += 1;
    }
    if let Some(s) = space {
        end = s;
    }
    &line[..end]
}

#[derive(PartialEq)]
enum Match {
    Yes,
    No,
    /// No later starting point can match either, so a `*` stops trying.
    AbortAll,
    /// Only a `**` may try a later starting point.
    AbortToStarStar,
}

/// Git's `wildmatch` with `WM_PATHNAME`: `*`, `?`, and brackets don't match
/// `/`, and `**` between slashes matches any number of directories. It
/// matches nothing once it has spent `steps`.
fn wildmatch(glob: &[u8], text: &[u8], steps: &Cell<u64>) -> Match {
    let (mut p, mut t) = (0, 0);
    while p < glob.len() {
        if !spend(steps, 1) {
            return Match::AbortAll;
        }
        let mut pc = glob[p];
        let tc = text.get(t).copied();
        if tc.is_none() && pc != b'*' {
            return Match::AbortAll;
        }
        let tc = tc.unwrap_or(0);
        match pc {
            b'?' => {
                if tc == b'/' {
                    return Match::No;
                }
            }
            b'*' => return star(glob, p, text, t, steps),
            b'[' => match bracket(glob, p, tc, steps) {
                Some((matched, end)) => {
                    spend(steps, end - p);
                    if !matched {
                        return Match::No;
                    }
                    p = end;
                }
                None => {
                    spend(steps, glob.len() - p);
                    return Match::AbortAll;
                }
            },
            _ => {
                if pc == b'\\' {
                    p += 1;
                    pc = glob.get(p).copied().unwrap_or(0);
                }
                if tc != pc {
                    return Match::No;
                }
            }
        }
        p += 1;
        t += 1;
    }
    if t == text.len() {
        Match::Yes
    } else {
        Match::No
    }
}

/// Takes `count` from `steps`, and returns whether any are left.
fn spend(steps: &Cell<u64>, count: usize) -> bool {
    steps.set(steps.get().saturating_sub(count as u64));
    steps.get() > 0
}

/// Matches a run of `*` at `glob[p]` and the rest of the glob.
fn star(glob: &[u8], mut p: usize, text: &[u8], mut t: usize, steps: &Cell<u64>) -> Match {
    let start = p;
    while glob.get(p) == Some(&b'*') {
        p += 1;
    }
    spend(steps, p - start);
    let mut any_depth = false;
    if p - start >= 2 {
        let after_slash = start == 0 || glob[start - 1] == b'/';
        let rest = &glob[p..];
        let before_slash = rest.is_empty() || rest[0] == b'/' || rest.starts_with(b"\\/");
        if after_slash && before_slash {
            // `/**/` also matches no directory at all.
            if rest.first() == Some(&b'/')
                && wildmatch(&glob[p + 1..], &text[t..], steps) == Match::Yes
            {
                return Match::Yes;
            }
            any_depth = true;
        }
    }
    if p == glob.len() {
        if !any_depth && text[t..].contains(&b'/') {
            return Match::No;
        }
        return Match::Yes;
    }
    if !any_depth && glob[p] == b'/' {
        return match text[t..].iter().position(|&b| b == b'/') {
            Some(slash) => wildmatch(&glob[p..], &text[t + slash..], steps),
            None => Match::No,
        };
    }
    while t < text.len() {
        let m = wildmatch(&glob[p..], &text[t..], steps);
        if m != Match::No && (!any_depth || m != Match::AbortToStarStar) {
            return m;
        }
        if m == Match::No && !any_depth && text[t] == b'/' {
            return Match::AbortToStarStar;
        }
        t += 1;
    }
    Match::AbortAll
}

/// Matches `c` against the bracket expression at `glob[p]`. It returns
/// whether it matched and the index of the closing `]`, or nothing when the
/// expression is malformed.
fn bracket(glob: &[u8], mut p: usize, c: u8, steps: &Cell<u64>) -> Option<(bool, usize)> {
    let at = |i: usize| glob.get(i).copied().unwrap_or(0);
    p += 1;
    let mut pc = at(p);
    let negated = pc == b'!' || pc == b'^';
    if negated {
        p += 1;
        pc = at(p);
    }
    let mut prev = 0u8;
    let mut matched = false;
    loop {
        if pc == 0 {
            return None;
        }
        if pc == b'\\' {
            p += 1;
            pc = at(p);
            if pc == 0 {
                return None;
            }
            matched |= c == pc;
        } else if pc == b'-' && prev != 0 && at(p + 1) != 0 && at(p + 1) != b']' {
            p += 1;
            pc = at(p);
            if pc == b'\\' {
                p += 1;
                pc = at(p);
                if pc == 0 {
                    return None;
                }
            }
            matched |= prev <= c && c <= pc;
            pc = 0;
        } else if pc == b'[' && at(p + 1) == b':' {
            let s = p + 2;
            let mut e = s;
            while at(e) != 0 && at(e) != b']' {
                e += 1;
            }
            spend(steps, e - s);
            if at(e) == 0 {
                return None;
            }
            if e == s || at(e - 1) != b':' {
                // No `:]`, so the `[` is an ordinary member.
                matched |= c == b'[';
            } else {
                matched |= class(&glob[s..e - 1], c)?;
                p = e;
                pc = 0;
            }
        } else {
            matched |= c == pc;
        }
        prev = pc;
        p += 1;
        pc = at(p);
        if pc == b']' {
            break;
        }
    }
    Some((matched != negated && c != b'/', p))
}

/// Whether `c` is in the POSIX class `name`, or nothing if there is no such
/// class.
fn class(name: &[u8], c: u8) -> Option<bool> {
    Some(match name {
        b"alnum" => c.is_ascii_alphanumeric(),
        b"alpha" => c.is_ascii_alphabetic(),
        b"blank" => c == b' ' || c == b'\t',
        b"cntrl" => c.is_ascii_control(),
        b"digit" => c.is_ascii_digit(),
        b"graph" => c.is_ascii_graphic(),
        b"lower" => c.is_ascii_lowercase(),
        b"print" => c.is_ascii_graphic() || c == b' ',
        b"punct" => c.is_ascii_punctuation(),
        // Git's own `isspace`, which leaves out vertical tab and form feed.
        b"space" => matches!(c, b' ' | b'\t' | b'\n' | b'\r'),
        b"upper" => c.is_ascii_uppercase(),
        b"xdigit" => c.is_ascii_hexdigit(),
        _ => return None,
    })
}

fn is_kind(stat: &libc::stat, kind: libc::mode_t) -> bool {
    stat.st_mode & libc::S_IFMT == kind
}

fn c_path(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path has NUL"))
}

/// Opens the directory `name` relative to `base`, returning it and whether it
/// can be listed, or `None` if opening it with `DIR_SEARCH` also fails with
/// `PermissionDenied`.
fn open_dir(
    base: libc::c_int,
    name: &CStr,
    extra: libc::c_int,
) -> io::Result<Option<(File, bool)>> {
    let common = extra | libc::O_DIRECTORY;
    match open_at(base, name, libc::O_RDONLY | common) {
        Ok(dir) => Ok(Some((dir, true))),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            match open_at(base, name, DIR_SEARCH | common) {
                Ok(dir) => Ok(Some((dir, false))),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(None),
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

fn open_at(base: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: `base` is either `AT_FDCWD` or an open directory descriptor,
    // and `name` is a NUL-terminated C string that outlives the call.
    let fd = unsafe { libc::openat(base, name.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// The names of the directories in `dir`.
fn directories(dir: &File) -> io::Result<Vec<Vec<u8>>> {
    let mut names = Vec::new();
    for (name, kind) in crate::add::entries(dir)? {
        let is_dir = match kind {
            libc::DT_DIR => true,
            libc::DT_UNKNOWN => is_kind(&crate::add::stat_at(dir, &name)?, libc::S_IFDIR),
            _ => false,
        };
        if is_dir {
            names.push(name.into_bytes());
        }
    }
    Ok(names)
}

/// `path` as bytes, with `/` between its names and no `.`.
fn relative(path: &Path) -> Vec<u8> {
    let mut rel = Vec::new();
    for part in path.components() {
        if part == Component::CurDir {
            continue;
        }
        crate::pending::join(&mut rel, part.as_os_str().as_encoded_bytes());
    }
    rel
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    /// A temporary directory that restores permissions on any locked directory
    /// handles before removing itself on drop.
    struct TempDir {
        root: PathBuf,
        restore: Vec<File>,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("ap-gitignore-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            TempDir {
                root,
                restore: Vec::new(),
            }
        }

        fn chmod(&mut self, dir: &Path, mode: u32) {
            let handle = File::open(dir).unwrap();
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
            self.restore.push(handle);
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            for handle in self.restore.drain(..).rev() {
                // SAFETY: `handle` is an open directory descriptor.
                unsafe { libc::fchmod(handle.as_raw_fd(), 0o755) };
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// Moves `from` to `path` beneath `dir` from the innermost directory up,
    /// so `path` can be longer than `PATH_MAX`.
    fn move_deep(from: &Path, dir: &Path, path: &str) {
        let (inner, outer) = (dir.join(".inner"), dir.join(".outer"));
        fs::rename(from, &inner).unwrap();
        let (first, below) = path.split_once('/').unwrap();
        for name in below.rsplit('/') {
            fs::create_dir(&outer).unwrap();
            fs::rename(&inner, outer.join(name)).unwrap();
            fs::rename(&outer, &inner).unwrap();
        }
        fs::rename(&inner, dir.join(first)).unwrap();
    }

    #[test]
    fn loads_gitignore_inside_deep_unlistable_directory_past_path_max() {
        let mut temp = TempDir::new("deep-unlistable");
        let leaf = temp.root.join("leaf");
        fs::create_dir_all(leaf.join("sub")).unwrap();
        fs::write(leaf.join(".gitignore"), "*.tmp\n").unwrap();
        fs::write(leaf.join("sub/.gitignore"), "*.log\n").unwrap();
        temp.chmod(&leaf, 0o311);

        let deep = vec!["d".repeat(200); libc::PATH_MAX as usize / 200 + 1].join("/");
        move_deep(&leaf, &temp.root, &deep);

        let changed_file = format!("{deep}/sub/a.log");
        let ignore = Gitignore::load(&temp.root, std::iter::once(changed_file.as_bytes())).unwrap();

        assert!(ignore.is_ignored(Path::new(&format!("{deep}/a.tmp")), false));
        assert!(ignore.is_ignored(Path::new(&changed_file), false));
        assert!(!ignore.is_ignored(Path::new(&format!("{deep}/sub/keep.txt")), false));
        assert_eq!(ignore.files.len(), 2);
    }

    #[test]
    fn loads_gitignore_across_exact_path_max_boundary() {
        for target in [libc::PATH_MAX as usize - 1, libc::PATH_MAX as usize] {
            let temp = TempDir::new(&format!("path-max-{target}"));
            let leaf = temp.root.join("leaf");
            fs::create_dir(&leaf).unwrap();
            fs::write(leaf.join(".gitignore"), "*.log\n").unwrap();

            let mut parts = Vec::new();
            let mut len = 0usize;
            while target - len > 256 {
                parts.push("a".repeat(200));
                len += if parts.len() == 1 { 200 } else { 201 };
            }
            parts.push("b".repeat(target - len - 1));
            let exact = parts.join("/");
            assert_eq!(exact.len(), target);
            move_deep(&leaf, &temp.root, &exact);

            let ignore = Gitignore::load(&temp.root, std::iter::empty()).unwrap();
            assert!(ignore.is_ignored(Path::new(&format!("{exact}/a.log")), false));
            assert!(!ignore.is_ignored(Path::new(&format!("{exact}/a.txt")), false));
        }
    }

    /// APFS limits names to 255 characters rather than 255 bytes, so a single
    /// multibyte name can be 765 bytes and push a shorter relative path past
    /// macOS's 1024-byte `PATH_MAX`.
    #[cfg(target_os = "macos")]
    #[test]
    fn loads_gitignore_inside_long_multibyte_names_past_path_max() {
        for (name, parts) in [
            (
                "ascii-then-cjk",
                vec!["a".repeat(200), "a".repeat(200), "漢".repeat(255)],
            ),
            ("two-cjk", vec!["漢".repeat(150), "漢".repeat(200)]),
        ] {
            let temp = TempDir::new(name);
            let leaf = temp.root.join("leaf");
            fs::create_dir(&leaf).unwrap();
            fs::write(leaf.join(".gitignore"), "*.log\n").unwrap();

            let deep = parts.join("/");
            assert!(deep.len() > libc::PATH_MAX as usize);
            move_deep(&leaf, &temp.root, &deep);

            let ignore = Gitignore::load(&temp.root, std::iter::empty()).unwrap();
            assert!(ignore.is_ignored(Path::new(&format!("{deep}/a.log")), false));
            assert!(!ignore.is_ignored(Path::new(&format!("{deep}/a.txt")), false));
        }
    }

    #[test]
    fn skips_unsearchable_directories_and_fails_on_unreadable_gitignore() {
        let mut temp = TempDir::new("unsearchable");
        fs::create_dir_all(temp.root.join("locked/child")).unwrap();
        fs::create_dir_all(temp.root.join("listonly/child")).unwrap();
        fs::write(temp.root.join(".gitignore"), "*.tmp\n").unwrap();
        temp.chmod(&temp.root.join("locked"), 0o000);
        temp.chmod(&temp.root.join("listonly"), 0o444);

        let changed = [&b"locked/child/a"[..], b"listonly/child/b"];
        let ignore = Gitignore::load(&temp.root, changed.into_iter()).unwrap();
        assert!(ignore.is_ignored(Path::new("a.tmp"), false));

        fs::set_permissions(
            temp.root.join(".gitignore"),
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        assert!(Gitignore::load(&temp.root, std::iter::empty()).is_ok());
        let error = Gitignore::load(&temp.root, changed.into_iter())
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
