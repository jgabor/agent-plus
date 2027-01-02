//! What the share server takes: each share's root, and what it allows. It
//! also holds how the names git finds a repository by match, for the server
//! and for `ap apply`.

use agentfile::ignorable;
#[cfg(target_os = "linux")]
use std::collections::BTreeSet;
use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use unicase::UniCase;
use unicode_normalization::UnicodeNormalization;
#[cfg(not(target_os = "macos"))]
use unicode_normalization::char::decompose_canonical;

/// What a share allows. A copy-on-write share keeps the agent's changes
/// in a directory of its own, `P`. A share of kept state shows only what
/// the guest wrote to it, kept in its directory as a copy-on-write share
/// keeps its changes, so the next run's server shows it again. A share of
/// [`Names`] is one that keeps only the names it lists. An overlay's is one
/// that holds an overlay's upper layer in one directory, and names the
/// other, which the guest's overlayfs works in.
#[derive(Debug)]
pub enum Mode<P = OwnedFd> {
    ReadOnly,
    ReadWrite,
    CopyOnWrite(P),
    State,
    Overlay(CString),
    Names(Names<P>),
}

impl<P> Mode<P> {
    /// Whether this is a share of kept state.
    pub fn keeps(&self) -> bool {
        matches!(self, Mode::State | Mode::Overlay(_) | Mode::Names(_))
    }
}

/// The names at its root that a share of kept state keeps, each with
/// everything beneath it, and the run's directory, `P`, which holds every
/// other name the guest makes there, as the share's directory holds the
/// names it keeps. The run removes its directory when it ends. Both
/// directories are on one filesystem, or a rename from one to the other
/// fails with `EXDEV`.
#[derive(Debug)]
pub struct Names<P = OwnedFd> {
    names: Vec<CString>,
    run: P,
}

impl<P> Names<P> {
    /// Refuses a name that isn't one entry of a directory: an empty one,
    /// `.`, `..`, or one with a `/`.
    pub fn new(names: Vec<CString>, run: P) -> io::Result<Self> {
        for name in &names {
            if matches!(name.as_bytes(), b"" | b"." | b"..") || name.as_bytes().contains(&b'/') {
                return Err(io::Error::other(format!(
                    "{name:?} isn't a name in a directory"
                )));
            }
        }
        Ok(Self { names, run })
    }

    pub fn names(&self) -> &[CString] {
        &self.names
    }

    pub fn run(&self) -> &P {
        &self.run
    }

    /// The names, and the run's directory.
    pub fn into_parts(self) -> (Vec<CString>, P) {
        (self.names, self.run)
    }
}

/// One of SPEC.md's `PERMISSIONS` rules, as a share's server takes it. It
/// covers `path`, a path beneath the share's root with its names joined by
/// `/`, and everything beneath it. An empty path is the root. `rank` is how
/// many names the rule's guest path has, so that of two rules that cover a
/// file, the one written for the longer guest path wins, even when both
/// cover the whole share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub allow: bool,
    /// `write`, or else `read`.
    pub write: bool,
    pub rank: usize,
    pub path: CString,
}

impl Rule {
    /// The rule's sign, access, and rank, as the server reads them before its
    /// path: `+read:3`, say.
    pub fn argument(&self) -> String {
        let sign = if self.allow { '+' } else { '-' };
        let access = if self.write { "write" } else { "read" };
        format!("{sign}{access}:{}", self.rank)
    }

    /// `rules`, as the server reads them: the [`Rule::argument`] and the path
    /// of each, with a NUL, which neither holds, after both.
    pub fn list(rules: &[Rule]) -> Vec<u8> {
        let mut list = Vec::new();
        for rule in rules {
            list.extend(rule.argument().into_bytes());
            list.push(0);
            list.extend(rule.path.as_bytes_with_nul());
        }
        list
    }

    /// The rules in `list`, as [`Rule::list`] has them, or `None` if it
    /// holds anything else.
    pub(crate) fn read_list(mut list: &[u8]) -> Option<Vec<Rule>> {
        let mut rules = Vec::new();
        while !list.is_empty() {
            let argument = CStr::from_bytes_until_nul(list).ok()?;
            let path = CStr::from_bytes_until_nul(&list[argument.count_bytes() + 1..]).ok()?;
            list = &list[argument.count_bytes() + path.count_bytes() + 2..];
            rules.push(Rule::read(argument.to_str().ok()?, path.to_owned())?);
        }
        Some(rules)
    }

    /// The rule that [`Rule::argument`] and `path` describe, or `None`. A
    /// path can't start or end with `/`, or hold an empty name, `.`, or
    /// `..`.
    pub fn read(argument: &str, path: CString) -> Option<Rule> {
        let (allow, rest) = match argument.split_at_checked(1)? {
            ("+", rest) => (true, rest),
            ("-", rest) => (false, rest),
            _ => return None,
        };
        let (access, rank) = rest.split_once(':')?;
        let write = match access {
            "read" => false,
            "write" => true,
            _ => return None,
        };
        let names = path.to_bytes();
        let bad = |name: &[u8]| matches!(name, b"" | b"." | b"..");
        if !names.is_empty() && names.split(|&byte| byte == b'/').any(bad) {
            return None;
        }
        Some(Rule {
            allow,
            write,
            rank: rank.parse().ok()?,
            path,
        })
    }
}

/// A share's root, as the server takes it: a directory, and what the share
/// allows. A file share shows one `file` in the directory, by its name, and
/// nothing else of it. Its `rules` are the `PERMISSIONS` rules that cover
/// any of it.
#[derive(Debug)]
pub struct Root<F = OwnedFd> {
    pub directory: F,
    pub file: Option<CString>,
    pub mode: Mode<F>,
    pub rules: Vec<Rule>,
}

impl<F> Root<F> {
    /// The share of the directory `directory`.
    pub fn new(directory: F, mode: Mode<F>) -> Self {
        Self {
            directory,
            file: None,
            mode,
            rules: Vec::new(),
        }
    }

    /// The share of the file `name` in `directory`.
    pub fn file(directory: F, name: CString, mode: Mode<F>) -> Self {
        Self {
            directory,
            file: Some(name),
            mode,
            rules: Vec::new(),
        }
    }
}

impl<F: AsFd> Root<F> {
    /// The same root, borrowing its descriptors.
    pub fn as_fd(&self) -> Root<BorrowedFd<'_>> {
        Root {
            directory: self.directory.as_fd(),
            file: self.file.clone(),
            mode: match &self.mode {
                Mode::ReadOnly => Mode::ReadOnly,
                Mode::ReadWrite => Mode::ReadWrite,
                Mode::CopyOnWrite(pending) => Mode::CopyOnWrite(pending.as_fd()),
                Mode::State => Mode::State,
                Mode::Overlay(work) => Mode::Overlay(work.clone()),
                Mode::Names(names) => Mode::Names(Names {
                    names: names.names.clone(),
                    run: names.run.as_fd(),
                }),
            },
            rules: self.rules.clone(),
        }
    }
}

pub(crate) const DOT_GIT: &str = ".git";
/// The entries git finds a bare repository by.
const BARE: [&str; 4] = ["HEAD", "objects", "refs", "commondir"];
/// The entries of a git directory that git reads to run hooks and
/// configured commands.
const GIT_FILES: [&str; 5] = ["config", "config.worktree", "commondir", "gitdir", "hooks"];
/// The entries of a git directory that hold other git directories.
pub(crate) const HOLDERS: [&str; 2] = ["modules", "worktrees"];
const AGENTFILES: [&str; 2] = ["Agentfile", "Agentfile.lock"];

/// Which of `names` the name that folds to `folded` is.
fn among(names: &[&'static str], folded: &str) -> Option<&'static str> {
    (names.iter().copied()).find(|name| name.eq_ignore_ascii_case(folded))
}

/// Where a file sits, for what an `rw` share protects. It follows from the
/// place of the directory above, and the file's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    Plain,
    /// A git directory. A `nested` one is beneath `modules` or `worktrees`,
    /// where git keeps other git directories, possibly under names with
    /// several parts, so every directory beneath it counts as one too.
    Git {
        nested: bool,
    },
    /// A git directory by what it holds, as git finds a bare repository.
    Bare,
    /// `modules` or `worktrees` in a git directory.
    Holder,
    /// Read-only, with everything beneath it.
    Fixed,
}

impl Place {
    /// The place of `name` in a directory at this place.
    pub(crate) fn of(self, name: &[u8]) -> Place {
        let folded = fold(name);
        match (self, folded.as_deref()) {
            (Place::Fixed, _) => Place::Fixed,
            (_, Some(name)) if among(&AGENTFILES, name).is_some() => Place::Fixed,
            (_, Some(DOT_GIT)) => Place::Git { nested: false },
            (Place::Git { .. } | Place::Bare, Some(name)) if among(&GIT_FILES, name).is_some() => {
                Place::Fixed
            }
            (Place::Git { .. } | Place::Bare, Some(name)) if among(&HOLDERS, name).is_some() => {
                Place::Holder
            }
            (Place::Holder | Place::Git { nested: true }, _) => Place::Git { nested: true },
            _ => Place::Plain,
        }
    }

    /// The names that a directory at this place protects, or whose place
    /// says what is protected beneath them, as git and `ap` spell them.
    #[cfg(target_os = "linux")]
    pub(crate) fn names(self) -> impl Iterator<Item = &'static str> {
        let (everywhere, git, bare) = match self {
            Place::Fixed => (false, false, false),
            Place::Plain | Place::Holder => (true, false, false),
            Place::Git { .. } => (true, true, false),
            Place::Bare => (true, true, true),
        };
        let of = |here: bool, names: &'static [&'static str]| match here {
            true => names,
            false => &[],
        };
        (of(everywhere, &AGENTFILES).iter())
            .chain(of(everywhere, &[DOT_GIT]))
            .chain(of(git, &GIT_FILES))
            .chain(of(git, &HOLDERS))
            .chain(of(bare, &BARE))
            .copied()
    }

    /// Whether the entry `name` in a directory at this place can't be made,
    /// removed, or renamed.
    pub(crate) fn fixes(self, name: &[u8]) -> bool {
        self.of(name) == Place::Fixed || is_dot_git(name)
    }

    /// The place of a directory at the host `path`, from the names along it,
    /// so that a directory inside a git directory, a bare repository, or a
    /// protected path keeps its place.
    pub(crate) fn at_path(path: &Path) -> Place {
        let mut at = if path.is_absolute() {
            PathBuf::from("/")
        } else {
            PathBuf::new()
        };
        path.components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .fold(Place::Plain, |place, name| {
                at.push(name);
                match place.of(name.as_bytes()) {
                    Place::Plain if is_bare_dir(&at) => Place::Bare,
                    place => place,
                }
            })
    }
}

/// Whether `dir` (already confirmed to be a real directory) holds what git
/// finds a bare repository by.
fn dir_holds_bare(dir: &Path) -> bool {
    bare(|entry| {
        let entry = OsStr::from_bytes(entry.to_bytes());
        dir.join(entry).symlink_metadata().is_ok()
    })
}

/// Whether `dir` on the host is a real directory (not a symlink) holding what
/// git finds a bare repository by.
fn is_bare_dir(dir: &Path) -> bool {
    dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) && dir_holds_bare(dir)
}

impl Root {
    /// Whether `SHARE` keeps `relative` (a path beneath an `rw` share at
    /// `host`, which is a directory when `directory` is true) read-only, by
    /// the rules the `rw` share server enforces, but by each name alone. The
    /// server also protects a second name of a protected entry.
    pub fn read_only_in_rw(host: Option<&Path>, directory: bool, relative: &Path) -> bool {
        if !directory {
            let Some(host) = host else {
                return false;
            };
            let parent = host.parent().map_or(Place::Plain, Place::at_path);
            return host
                .file_name()
                .is_some_and(|name| parent.fixes(name.as_bytes()));
        }
        let mut place = host.map_or(Place::Plain, Place::at_path);
        let names: Vec<&OsStr> = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect();
        let Some((last, parents)) = names.split_last() else {
            return place == Place::Fixed;
        };
        let mut at = host.map(Path::to_path_buf);
        for name in parents {
            place = place.of(name.as_bytes());
            if let Some(dir) = &mut at {
                dir.push(name);
                if dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                    if place == Place::Plain && dir_holds_bare(dir) {
                        place = Place::Bare;
                    }
                } else {
                    at = None;
                }
            }
        }
        place.fixes(last.as_bytes())
    }
}

/// Whether `name` is `.git`, folded.
pub fn is_dot_git(name: &[u8]) -> bool {
    fold(name).as_deref() == Some(DOT_GIT)
}

/// Which of the entries git finds a bare repository by `name` matches, once
/// folded, as git spells it.
pub fn bare_entry(name: &[u8]) -> Option<&'static str> {
    among(&BARE, &fold(name)?)
}

/// `name` as vfat reads it when mounted with `uni_xlate`, where `:` and four
/// hex digits are one UTF-16 unit. Without that option, vfat makes no name
/// with a `:`.
#[cfg(target_os = "linux")]
fn vfat_unescaped(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len());
    let mut rest = name;
    while let [first, after @ ..] = rest {
        let digits = after.first_chunk::<4>().filter(|_| *first == b':');
        let unit = digits.and_then(|digits| {
            (digits.iter()).try_fold(0, |unit, &digit| {
                Some(unit << 4 | char::from(digit).to_digit(16)?)
            })
        });
        let Some(unit) = unit else {
            out.push(*first);
            rest = after;
            continue;
        };
        // No code page has half of a surrogate pair.
        let c = char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER);
        out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        rest = &after[4..];
    }
    out
}

/// `name` as vfat reads the name of a new entry.
#[cfg(target_os = "linux")]
fn vfat_read(name: &[u8]) -> Vec<u8> {
    // vfat cuts the dots off the end before it reads the escapes.
    vfat_unescaped(cut_dots(name))
}

/// `name` without the dots at its end, which vfat and exFAT cut off.
#[cfg(target_os = "linux")]
pub(crate) fn cut_dots(name: &[u8]) -> &[u8] {
    let end = name.iter().rposition(|&byte| byte != b'.');
    &name[..end.map_or(0, |last| last + 1)]
}

/// The name of a new entry on vfat, to tell which names the entry can open as.
#[cfg(target_os = "linux")]
pub(crate) struct VfatName {
    long: Vec<u8>,
    /// What a short name is cut from: the long one without spaces, and with a
    /// `_` for each character that it can't have. There are two if it has a
    /// `₩`.
    shorts: Vec<Vec<u8>>,
    /// Whether these are UTF-8, and no escape names a letter of another
    /// character set.
    utf8: bool,
}

#[cfg(target_os = "linux")]
impl VfatName {
    pub(crate) fn new(name: &[u8]) -> Self {
        let long = vfat_read(name);
        let short = long.iter().filter(|&&byte| byte != b' ');
        let short = short.map(|&byte| match byte {
            b'+' | b',' | b';' | b'=' | b'[' | b']' => b'_',
            byte => byte,
        });
        let short: Vec<u8> = short.collect();
        // In code page 949, a `₩` starts with a zero byte, which ends the base
        // or the extension that it is in.
        let dot = short.iter().rposition(|&byte| byte == b'.');
        let (base, extension) = short.split_at(dot.unwrap_or(short.len()));
        let ended = [base, extension].map(|part| {
            let won = part.windows("₩".len()).position(|c| c == "₩".as_bytes());
            &part[..won.unwrap_or(part.len())]
        });
        let mut shorts = vec![ended.concat()];
        if shorts[0] != short {
            shorts.push(short);
        }
        let utf8 = str::from_utf8(&long).is_ok() && !name.contains(&b':');
        Self { long, shorts, utf8 }
    }

    /// Whether the entry can open as `name`, by its long name or its short one.
    pub(crate) fn opens(&self, name: &[u8]) -> bool {
        let name = vfat_read(name);
        if let [Ok(long), Ok(name)] = [&self.long, &name].map(|name| str::from_utf8(name)) {
            let folded = |name: &str| {
                let name: String = name.chars().map(vfat_ascii).collect();
                fold_undotted(name.as_bytes())
            };
            let mut shorts = self.shorts.iter().flat_map(|short| str::from_utf8(short));
            let opens =
                folded(long) == folded(name) || shorts.any(|short| vfat_shortens(short, name));
            // In another character set, two names outside ASCII that differ
            // here can be one, but most mounts read UTF-8.
            if opens || self.utf8 && (long.is_ascii() || !name.is_ascii()) {
                return opens;
            }
        }
        // In another character set, each byte outside ASCII is a letter, or a
        // part of one.
        let letter = |&byte: &u8| match byte {
            ..0x80 => char::from(byte),
            _ if self.utf8 && !VFAT_I_BYTES.contains(&byte) => VFAT_BYTE,
            _ => VFAT_I_BYTE,
        };
        let letters = |name: &[u8]| name.iter().map(letter).collect::<String>();
        let [long, name] = [&self.long, &name].map(|name| letters(name));
        let [whole, other] = [&long, &name].map(|name| name.trim_end_matches('.'));
        vfat_cuts(whole, other, usize::MAX)
            || (self.shorts.iter()).any(|short| vfat_shortens(&letters(short), &name))
    }
}

/// The character in ASCII that vfat can take `c` for. In code pages 850 and
/// 857, the capital of a dotless `i` is `I`, and in 857, a dotted `I` in
/// lowercase is `i`. The kernel's `iso8859-6` reads the digits in ASCII as
/// Arabic ones, and its `cp864` does so with `%`.
#[cfg(target_os = "linux")]
fn vfat_ascii(c: char) -> char {
    match c {
        '\u{130}' | '\u{131}' => 'i',
        '\u{660}'..='\u{669}' => char::from_digit(c as u32 - 0x660, 10).unwrap_or(c),
        '\u{66a}' => '%',
        _ => c,
    }
}

/// The bytes that a dotted `I` or a dotless `i` starts with in a character set
/// of the kernel's.
#[cfg(target_os = "linux")]
const VFAT_I_BYTES: [u8; 7] = [0x8d, 0x98, 0xa9, 0xb9, 0xd5, 0xdd, 0xfd];

/// A byte outside ASCII, in a name that is read byte by byte: one that can be
/// an `i`, and one that can't. No name on vfat has these characters.
#[cfg(target_os = "linux")]
const VFAT_I_BYTE: char = '\0';
#[cfg(target_os = "linux")]
const VFAT_BYTE: char = '\x01';

/// Whether vfat can cut `long` to the short name `short`, as the kernel's
/// `vfat_create_shortname` does. Unless vfat is mounted with `nonumtail`, or
/// when the name is taken, it cuts a name further and ends it in `~1`, up to
/// `~9`, and then in four hex digits and such a tail.
#[cfg(target_os = "linux")]
fn vfat_shortens(long: &str, short: &str) -> bool {
    // A name that ends in a dot has no extension, and nor has one with only
    // dots before its last one.
    let (base, extension) = (long.rsplit_once('.'))
        .filter(|(base, extension)| !extension.is_empty() && !base.trim_matches('.').is_empty())
        .unwrap_or((long, ""));
    let base = &base.replace('.', "");
    let (short, short_extension) = short.split_once('.').unwrap_or((short, ""));
    let tailed = |(kept, tail): (&str, &str)| {
        let at = kept.len().checked_sub(4);
        let hashed = at.and_then(|at| kept.split_at_checked(at));
        let hashed = hashed.is_some_and(|(kept, hash)| {
            hash.bytes().all(|byte| byte.is_ascii_hexdigit()) && vfat_cuts(base, kept, 2)
        });
        matches!(tail.as_bytes(), [b'1'..=b'9']) && (hashed || vfat_cuts(base, kept, 6))
    };
    !short.is_empty()
        && vfat_cuts(extension, short_extension, 3)
        && (vfat_cuts(base, short, 8) || short.rsplit_once('~').is_some_and(tailed))
}

/// Whether `short` is what fits of `long` in `room` bytes of a short name, or
/// is the whole of it, if `room` is `usize::MAX`. In a short name, a letter
/// outside ASCII takes one byte or two in a code page, and is a `_` if the code
/// page lacks it, or one for each of its bytes in a character set that isn't
/// UTF-8. Code page 864 lacks `%`, and the kernel's `iso8859-6` has digits that
/// the code pages lack. In a name that is read byte by byte, a byte outside
/// ASCII can have another case. It can also be one letter with the byte after
/// it, which can be in ASCII. The kernel takes no letter but an `i` for one in
/// ASCII, except in its Mac character sets, which tell no two letters apart.
#[cfg(target_os = "linux")]
fn vfat_cuts(long: &str, short: &str, room: usize) -> bool {
    let short: Vec<char> = short.chars().collect();
    let width = short.iter().map(|c| if c.is_ascii() { 1 } else { 2 });
    let width: usize = width.sum();
    let lower = |c| vfat_ascii(c).to_lowercase();
    let is_byte = |c| matches!(c, VFAT_BYTE | VFAT_I_BYTE);
    let same = |from, to| match to {
        '_' if is_byte(from) || from == '%' || from.is_ascii_digit() => room < usize::MAX,
        'i' | 'I' if from == VFAT_I_BYTE => true,
        _ if is_byte(from) => is_byte(to),
        _ => lower(from).eq(lower(to)),
    };
    // Where in `short` the letters so far can end.
    let mut ends = BTreeSet::from([0]);
    let mut last = None;
    for from in long.chars() {
        // The 8 bytes of a whole base take half of a letter that doesn't fit.
        let wide = room != 8 && (is_byte(from) || !from.is_ascii());
        if ends.contains(&short.len()) && width + if wide { 2 } else { 1 } > room {
            break;
        }
        let bytes = if from.is_ascii() { 0 } else { from.len_utf8() };
        let mut next = BTreeSet::new();
        for &end in &ends {
            if short.get(end).is_some_and(|&to| same(from, to)) {
                next.insert(end + 1);
            }
            let lacks = short[end..].iter().take(bytes).take_while(|&&to| to == '_');
            next.extend((1..=lacks.count()).map(|count| end + count));
            let trails = is_byte(from) || from >= '@' && short[..end].ends_with(&['_']);
            if last.is_some_and(is_byte) && trails {
                next.insert(end);
            }
        }
        if next.is_empty() {
            return false;
        }
        ends = next;
        last = Some(from);
    }
    // How many bytes of a short name these take isn't known.
    let least = short.iter().filter(|&&c| !is_byte(c)).count();
    least <= room && ends.contains(&short.len())
}

/// `name` as msdos keeps it: the 8 bytes before its first dot, and the 3 after
/// that. A dot before these marks a hidden file, which msdos makes only when
/// mounted with `dotsOK=yes`. Only letters in ASCII have two cases, if msdos
/// `folds` them.
#[cfg(target_os = "linux")]
pub(crate) fn msdos_name(name: &[u8], folds: bool) -> Vec<u8> {
    let named = undotted(name);
    let mut parts = named.split(|&byte| byte == b'.');
    let [base, extension] = [8, 3].map(|room| {
        let part = parts.next().unwrap_or_default();
        &part[..part.len().min(room)]
    });
    let hidden = &name[..name.len() - named.len()];
    let mut kept = [hidden, base, b".", extension].concat();
    if folds {
        kept.make_ascii_lowercase();
    }
    kept
}

/// Whether msdos can open a new entry `new` as `name`. While the kernel
/// remembers a hidden file, it opens it by its name without the dot too, and
/// the other way round.
#[cfg(target_os = "linux")]
pub(crate) fn msdos_opens(new: &[u8], name: &[u8], folds: bool) -> bool {
    msdos_name(undotted(new), folds) == msdos_name(undotted(name), folds)
}

/// `name` without the dot that marks a hidden file on msdos.
#[cfg(target_os = "linux")]
fn undotted(name: &[u8]) -> &[u8] {
    name.strip_prefix(b".").unwrap_or(name)
}

/// The protected entry that a new entry `name` can open as on vfat, as git
/// and `ap` spell it.
#[cfg(target_os = "linux")]
pub fn vfat_name(name: &[u8]) -> Option<&'static str> {
    let new = VfatName::new(name);
    // A bare repository protects every name that any place does.
    Place::Bare.names().find(|name| new.opens(name.as_bytes()))
}

/// The protected entry that a new entry `name` can open as on msdos, as git
/// and `ap` spell it.
#[cfg(target_os = "linux")]
pub(crate) fn msdos_entry(name: &[u8]) -> Option<&'static str> {
    (Place::Bare.names()).find(|entry| msdos_opens(name, entry.as_bytes(), true))
}

/// Whether a directory holds what git finds a bare repository by: `HEAD`,
/// and either `commondir` or both `objects` and `refs`. `holds` says
/// whether it holds an entry, and is asked no more than the answer needs.
pub fn bare(mut holds: impl FnMut(&CStr) -> bool) -> bool {
    holds(c"HEAD") && (holds(c"commondir") || holds(c"objects") && holds(c"refs"))
}

/// Appends `name` as a case-insensitive filesystem compares it: without the
/// code points that HFS+ and Linux casefold ignore (Unicode's
/// `Default_Ignorable_Code_Point`s), decomposed, case folded in full, and its
/// marks in canonical order. U+0345 is a mark that folds to a letter, and no
/// mark moves past a letter. On Linux, case folding comes before ordering; on
/// macOS, APFS keeps U+0345's combining class when it orders marks and keeps
/// ignorable code points as boundaries, so canonical ordering and case
/// folding run before ignorable code points are dropped.
fn fold_str(name: &str, out: &mut Vec<u8>) {
    if name.is_ascii() {
        out.extend(name.bytes().map(|byte| byte.to_ascii_lowercase()));
        return;
    }
    let mut letters = String::with_capacity(name.len());
    #[cfg(target_os = "macos")]
    letters.extend(name.nfd());
    #[cfg(not(target_os = "macos"))]
    for c in name.chars().filter(|&c| !ignorable(c)) {
        decompose_canonical(c, |c| letters.push(c));
    }
    let folded = UniCase::unicode(letters).to_folded_case();
    #[cfg(target_os = "macos")]
    let folded = folded.chars().filter(|&c| !ignorable(c));
    let mut utf8 = [0; 4];
    folded
        .nfd()
        .for_each(|c| out.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes()));
}

/// `name` folded for case-insensitive comparison, keeping any non-UTF-8
/// bytes as they are.
pub(crate) fn fold_bytes(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len());
    for chunk in name.utf8_chunks() {
        fold_str(chunk.valid(), &mut out);
        out.extend_from_slice(chunk.invalid());
    }
    out
}

/// `name`, folded, without trailing dots, which vfat and exFAT ignore.
pub(crate) fn fold_undotted(name: &[u8]) -> Vec<u8> {
    let mut out = fold_bytes(name);
    while out.last() == Some(&b'.') {
        out.pop();
    }
    out
}

/// A name as a case-insensitive filesystem compares it, as far as the names
/// protected here go. `None` for a name that isn't UTF-8, which is none of
/// them, except on vfat, where `vfat_name` finds it.
pub(crate) fn fold(name: &[u8]) -> Option<String> {
    std::str::from_utf8(name).ok()?;
    String::from_utf8(fold_undotted(name)).ok()
}

/// A directory's `path` beneath a share's root, to compare it with another:
/// each name folded, without trailing dots, and followed by `/`, so that
/// only the root is empty, and not a name that is all dots.
pub fn fold_dir(path: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len() + 1);
    for name in path.split(|&byte| byte == b'/').filter(|n| !n.is_empty()) {
        out.extend(fold_undotted(name));
        out.push(b'/');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_of_rules_reads_back_and_a_malformed_one_does_not() {
        for list in [&b""[..], b"-read:0\0\0", b"-write:3\0a\0+read:12\0b/\xff\0"] {
            let rules = Rule::read_list(list).unwrap();
            assert_eq!(Rule::list(&rules), list);
        }
        for list in [
            &b"\0"[..],
            b"-read:3",
            b"-read:3\0",
            b"-read:3\0a",
            b"-read:3\0a\0\0",
            b"-read:3\0a\0-write:3\0",
            b"-read:3\0../a\0",
            b"-open:3\0a\0",
            b"-read:\xff\0a\0",
        ] {
            assert!(Rule::read_list(list).is_none(), "{}", list.escape_ascii());
        }
    }

    #[test]
    fn a_directory_folds_name_by_name() {
        for (path, folded) in [
            (&b""[..], &b""[..]),
            (b"...", b"/"),
            (b"Lib./X", b"lib/x/"),
            ("li\u{200c}b/X.\u{200c}".as_bytes(), b"lib/x/"),
            (b"\xffX/A.b.", b"\xffx/a.b/"),
            ("Caf\u{e9}".as_bytes(), "cafe\u{301}/".as_bytes()),
            ("\u{b5}/\u{149}".as_bytes(), "\u{3bc}/\u{2bc}n/".as_bytes()),
            (
                "\u{a7ce}/\u{16ea0}".as_bytes(),
                "\u{a7cf}/\u{16ebb}/".as_bytes(),
            ),
            #[cfg(target_os = "macos")]
            (
                "\u{3b1}\u{345}\u{301}".as_bytes(),
                "\u{3b1}\u{301}\u{3b9}/".as_bytes(),
            ),
            #[cfg(not(target_os = "macos"))]
            (
                "\u{3b1}\u{345}\u{301}".as_bytes(),
                "\u{3b1}\u{3b9}\u{301}/".as_bytes(),
            ),
            (
                "\u{3b1}\u{345}\u{200d}\u{301}".as_bytes(),
                "\u{3b1}\u{3b9}\u{301}/".as_bytes(),
            ),
        ] {
            assert_eq!(fold_dir(path), folded, "{path:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_opens_as_vfat_opens_it() {
        for (name, opens) in [
            (&b"co nfig"[..], Some("config")),
            (b" CONFIG", Some("config")),
            (b".config", Some("config")),
            (b". .config", Some("config")),
            (b"co nfig..", Some("config")),
            // Some code pages take these letters for an `i`. In another
            // character set, bytes that aren't UTF-8 can be such a letter.
            ("conf\u{131}g".as_bytes(), Some("config")),
            ("conf\u{130}g".as_bytes(), Some("config")),
            (b"g\xfdtd\x98r", Some("gitdir")),
            (b"conf\xa9\xa5g", Some("config")),
            // The long name is read so too, whatever its length.
            (b".g\xddt", Some(".git")),
            (b".G\xa9T..", Some(".git")),
            (".g\u{130}t".as_bytes(), Some(".git")),
            (b"Agentf\xddle", Some("Agentfile")),
            (b"agentf\x98le.LOCK", Some("Agentfile.lock")),
            (b"commond\xddr", Some("commondir")),
            (b"conf\xddg.worktree", Some("config.worktree")),
            (b"g\xddt", None),
            (b"Agentf\xddle2", None),
            (b"caf\xe9", None),
            (b"\x80config", None),
            (b"mod ules", Some("modules")),
            (b"H EAD", Some("HEAD")),
            // A dot after a name starts an extension.
            (b"con.fig", None),
            (b"co nfig.x", None),
            (b"config 2", None),
            ("c\u{f3}nfig".as_bytes(), None),
            // A short name has no more than 8 characters before its dot.
            (b"common dir", None),
            (b"config .worktree", None),
            (b"", None),
            // Mounted with `uni_xlate`, vfat reads an escape first, in the
            // long name and the short one, and an escape's digits just once.
            (b"c:006fnfig", Some("config")),
            (b":0043ONFI:0047", Some("config")),
            (b":002egit", Some(".git")),
            (b".git:002E", Some(".git")),
            (b"A:0067entfile", Some("Agentfile")),
            (b"config:002Eworktree", Some("config.worktree")),
            (b"co:0020nfig", Some("config")),
            (b"conf:0131g", Some("config")),
            (b".g:0130t", Some(".git")),
            (b"Agentf\xddle:002eloc:006b", Some("Agentfile.lock")),
            // Only a dot that isn't escaped is cut from the end, so this name
            // ends in a dot, and has no extension.
            (b"con.fig:002e", Some("config")),
            (b"HE.AD:002E:002e..", Some("HEAD")),
            (b"con.fig..", None),
            (b"H:0045AD", Some("HEAD")),
            (b"c:006f", None),
            (b"c:006fnfig:002ex", None),
            (b"c:06fnfig", None),
            (b"c:+06fnfig", None),
            (b"c:003a006fnfig", None),
            (b"c:d83dnfig", None),
            (b"config:", None),
        ] {
            assert_eq!(vfat_name(name), opens, "{name:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_name_on_vfat_opens_by_its_long_name_or_its_short_one() {
        for (new, name, opens) in [
            ("se cret", "secret", true),
            ("SE CRET.T XT", "secret.txt", true),
            ("secret.txt", "secret", false),
            ("se cret", "se cret2", false),
            // A name that isn't made by it, but that it is cut to.
            ("passwords", "password", true),
            ("password", "passwords", false),
            ("password\u{5bc6}", "password", true),
            ("passwor\u{5bc6}", "passwor", false),
            ("page.ht\u{5bc6}", "page.ht", true),
            ("page.html", "page.htm", true),
            ("page.html", "page.ht", false),
            ("my secrets.d", "mysecret.d", true),
            ("my+[key]", "my__key_", true),
            ("my-key", "my_key", false),
            // vfat compares a letter outside ASCII in both cases, and has a
            // `_` for one that its code page lacks.
            ("caf\u{e9} s", "CAF\u{c9}S", true),
            ("caf\u{e9}", "caf_", true),
            ("k\u{1f600}y", "k__y", true),
            ("k\u{131}n g", "king", true),
            ("k\u{131}ng", "k_ng", true),
            ("king", "k_ng", false),
            // Each of these takes two bytes of a short name, or one.
            (
                "\u{79d8}\u{5bc6}\u{79d8}\u{5bc6}x",
                "\u{79d8}\u{5bc6}\u{79d8}\u{5bc6}",
                true,
            ),
            (
                "\u{79d8}\u{5bc6}\u{79d8}x",
                "\u{79d8}\u{5bc6}\u{79d8}",
                false,
            ),
            // The tails that a short name can end in.
            ("secret", "secret~1", true),
            ("secret plans.txt", "secret~9.txt", true),
            ("secret plans", "secretp~1", false),
            ("secret plans", "secre~1", false),
            ("se cr", "secr~2", true),
            ("secret", "secret~0", false),
            ("secret plans", "se0A1b~3", true),
            ("secret plans", "se0g1b~3", false),
            ("secret plans", "sec0A1b~3", false),
            ("s", "s0A1b~3", true),
            ("~1", "~1", true),
            ("x", "~1", false),
            (".secret", "secret", true),
            ("secret", ".secret", false),
        ] {
            let read = VfatName::new(new.as_bytes());
            assert_eq!(read.opens(name.as_bytes()), opens, "{new:?} as {name:?}");
        }
        // In a character set such as `iso8859-1`, each byte is a letter, and
        // its other case makes the name one that isn't UTF-8.
        for (new, name, opens) in [
            (&b"caf\xe3\xa9"[..], "caf\u{e9}", true),
            (b"\xe3\xa9\xc3\xa9", "\u{e9}\u{e9}", true),
            (b"CAF\xc1", "caf_", true),
            (b"caf\xe3\xa9", "caf", false),
            (b"caf\xe3\xa9", "cafe", false),
            (b"caf\xe3\xa9.", "caf\u{e9}", true),
            (b"caf\xe3 \xa9.t xt", "caf\u{e9}.txt", true),
            (b"my;key.\xc1", "my_key._", true),
            // What is cut off a name counts each letter of the part that isn't.
            (b"api_keys\xc0", "api_keys", true),
            (b"api_key\xc0", "api_key", false),
            (b"skiing12\xc0", "skiing~1", true),
            (b"sec.ii1\xc0", "sec.ii1", true),
            (b"ii123\xc0", "ii0001~1", true),
            // In such a set, a letter of UTF-8 is more than one, which an
            // escape can name.
            (b"caf:00c3:00a9", "caf\u{e9}", true),
            (b"caf:00c3:00a9", "caf", false),
            ("caf\u{e9}".as_bytes(), "caf__~1", true),
            ("a\u{e9}bcdefg".as_bytes(), "a__bcdef", true),
            ("caf\u{e9}".as_bytes(), "caf\u{f3}", false),
            ("caf\u{e9}_b".as_bytes(), "caf___b", true),
            // A letter of UTF-8 is an `i` or a `_` for no other reason.
            ("my_d\u{fc}r".as_bytes(), "my_dir", false),
            ("ap\u{e9}key".as_bytes(), "api_key", false),
            // A letter of two bytes that doesn't fit is cut off whole, but for
            // the last byte of a base.
            ("my_ke\u{5bc6}".as_bytes(), "my_ke~1", true),
            ("abc_i\u{5bc6}x".as_bytes(), "abc_i~1", true),
            ("_\u{5bc6}x".as_bytes(), "_0000~1", true),
            ("abcde\u{21041}".as_bytes(), "abcde~1", true),
            (b"abcde:ac00", "abcde~1", true),
            (b"abcde\xb0\xa1", "abcde~1", true),
            (b"sec.ab\xb0\xa1", "sec.ab", true),
            (b"abcd\xb0\xa1", "abcd~1", false),
            // In `cp949`, 0x81 and an `A` are one letter.
            (b"api\x81Akeys", "api_keys", true),
            (b"api\x81Akeys", "api_ke~1", true),
            (b"confi\x80g", "config", false),
            // In code page 949, a `₩` ends what it is in.
            ("secret₩".as_bytes(), "secret", true),
            (b"secret:20a9", "secret", true),
            ("key₩long.txt".as_bytes(), "key.txt", true),
            ("page.h₩".as_bytes(), "page.h", true),
            ("page.₩".as_bytes(), "page", true),
            ("a.b₩c.t₩".as_bytes(), "ab.t", true),
            ("config₩".as_bytes(), "config", true),
            ("₩secret".as_bytes(), "secret", false),
            ("toolongname₩".as_bytes(), "toolongname", false),
            // `iso8859-6` and code page 864 have their own digits and `%`.
            (b"id_rsa:0661", "id_rsa1", true),
            (b"a:066ab", "a%b", true),
            (b"my1key", "my_key", true),
            (b"a%b", "a_b", true),
            (b"my_key", "my1key", false),
            (b"my1longkey", "my_longkey", false),
            // In a character set with letters of two bytes, such a letter can
            // start or end in a letter of UTF-8, and it can be a dotless `i`.
            ("\u{5bc6}xinit\u{5bc6}x.py".as_bytes(), "__init__.py", true),
            ("api\u{5bc6}xkeys".as_bytes(), "api__k~1", true),
            ("secret.in\u{540}".as_bytes(), "secret.ini", true),
            ("my_ap\u{540}".as_bytes(), "my_api~1", true),
            ("ap\u{740}key".as_bytes(), "api_key", true),
            ("a\u{5bc6}\u{2a65}b".as_bytes(), "a__ib~1", true),
            (
                "my\u{e9}long\u{e9}key\u{e9}name".as_bytes(),
                "my_long_key_name",
                false,
            ),
        ] {
            let read = VfatName::new(new);
            assert_eq!(read.opens(name.as_bytes()), opens, "{new:?} as {name:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn msdos_keeps_the_start_of_a_name_and_of_its_extension() {
        for (name, kept) in [
            (&b"secret"[..], &b"secret."[..]),
            (b"secret.", b"secret."),
            (b"secret..txt", b"secret."),
            (b"SecretLonger", b"secretlo."),
            (b"secretlonger.json.x", b"secretlo.jso"),
            (b"se cret.t", b"se cret.t"),
            (b".secretlonger.txt", b".secretlo.txt"),
            // Only a letter in ASCII has two cases, and a name is cut anywhere.
            ("abcdefg\u{c9}".as_bytes(), b"abcdefg\xc3."),
        ] {
            assert_eq!(msdos_name(name, true), kept, "{}", name.escape_ascii());
        }
        assert_eq!(msdos_name(b"Secret.Text", false), b"Secret.Tex");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_place_names_each_entry_it_protects() {
        let all = (AGENTFILES.iter().chain(&[DOT_GIT]))
            .chain(&GIT_FILES)
            .chain(&HOLDERS)
            .chain(&BARE);
        for place in [
            Place::Plain,
            Place::Git { nested: false },
            Place::Git { nested: true },
            Place::Bare,
            Place::Holder,
            Place::Fixed,
        ] {
            for name in all.clone() {
                let bytes = name.as_bytes();
                let differs = place.of(bytes) != place.of(b"other")
                    || place == Place::Bare && bare_entry(bytes).is_some();
                let named = place.names().any(|one| one == *name);
                assert_eq!(named, differs, "{name} in {place:?}");
            }
        }
    }

    #[test]
    fn read_only_in_rw_matches_protected_paths_and_allows_writable_ones() {
        let dir = std::env::temp_dir().join(format!("share-root-rw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bare.git/objects")).unwrap();
        std::fs::create_dir_all(dir.join("bare.git/refs")).unwrap();
        std::fs::write(dir.join("bare.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(dir.join(".git/hooks")).unwrap();
        std::fs::write(dir.join("Agentfile"), "AGENT claude\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "ok\n").unwrap();
        std::os::unix::fs::symlink(dir.join("bare.git"), dir.join("link-bare")).unwrap();

        for protected in [
            "Agentfile",
            "Agentfile.lock",
            "sub/AGENTFILE.",
            "sub/agentfile.lock..",
            "agent\u{fb01}le",
            ".git",
            "sub/.GIT.",
            ".git/config",
            ".git/CONFIG.",
            ".git/config.worktree",
            ".git/commondir",
            ".git/gitdir",
            ".git/hooks",
            ".git/hooks/pre-commit",
            ".git/modules/sub/config",
            ".git/modules/a/b/hooks/post-checkout",
            ".git/worktrees/wt/gitdir",
            "bare.git/config",
            "bare.git/hooks/pre-receive",
            "bare.git/commondir",
        ] {
            assert!(
                Root::read_only_in_rw(Some(&dir), true, Path::new(protected)),
                "expected protected: {protected}"
            );
        }

        for writable in [
            "",
            "src/lib.rs",
            "config",
            "hooks/pre-commit",
            ".git/index",
            ".git/objects",
            ".git/refs/heads/main",
            ".git/modules/sub/index",
            "bare.git/HEAD",
            "bare.git/objects",
            // Symlink to bare repo is not followed.
            "link-bare/config",
        ] {
            assert!(
                !Root::read_only_in_rw(Some(&dir), true, Path::new(writable)),
                "expected writable: {writable}"
            );
        }

        // File shares: protected file vs writable file.
        assert!(Root::read_only_in_rw(
            Some(&dir.join("Agentfile")),
            false,
            Path::new("")
        ));
        assert!(!Root::read_only_in_rw(
            Some(&dir.join("notes.txt")),
            false,
            Path::new("")
        ));
        // Directory share rooted directly inside `.git/hooks` protects its root.
        assert!(Root::read_only_in_rw(
            Some(&dir.join(".git/hooks")),
            true,
            Path::new("")
        ));
        // Directory share rooted at `.git` protects `config` but not its root or `index`.
        assert!(!Root::read_only_in_rw(
            Some(&dir.join(".git")),
            true,
            Path::new("")
        ));
        assert!(Root::read_only_in_rw(
            Some(&dir.join(".git")),
            true,
            Path::new("config")
        ));
        assert!(!Root::read_only_in_rw(
            Some(&dir.join(".git")),
            true,
            Path::new("index")
        ));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
