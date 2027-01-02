//! SPEC.md's `PERMISSIONS`, for one share: each request the rules deny is
//! refused with `EACCES` before the share sees it, so it changes nothing. In an
//! `ro` or `rw` share, the server answers with the share's own error if `SHARE`
//! refuses it too.
//!
//! A rule names a path, and a request names a node, so this keeps the path
//! of each node the guest holds, from the entries the share answers with,
//! and forgets it as the guest does. The guest resolves symlinks itself, so
//! a path here is always a file's real one. A node this doesn't know is
//! refused, because the guest can only name one it was given.
//!
//! Of each path, this keeps only as many names as the longest rule's path
//! has, except in an overlay's share. Every rule treats what is beneath
//! those as it treats them, and the guest can nest directories without end,
//! which would make each request take longer. So a path here says what the
//! rules decide, and not where the file is.
//!
//! `read` covers opening a file to read or run it, reading a symlink, and
//! listing a directory. `write` covers opening a file to change it, and
//! creating, changing, renaming, and removing an entry. Looking a file up,
//! and reading its attributes, are neither.
//!
//! Renaming, hard-linking, and making a symlink are refused, too, when the
//! rules deny reading or changing anything at or beneath the path of the
//! file renamed or linked, or the path made. So a file can't leave its rule
//! behind, and no other file can take its place. Whatever a rename moves,
//! then, the rules allow everything at its old path and at its new one, so
//! a node can keep the path it was given. The guest looks each name up
//! again before it uses it, so one that its init moved while no rule bound
//! it gets its new path then.
//!
//! In a [`Mode::Overlay`](crate::Mode::Overlay) share, the guest's overlayfs
//! makes what it adds to its upper layer in a directory of its own, and
//! renames it into place. No rule covers that directory, so such a rename is
//! judged by what it changes at its new path alone, as
//! [`Rules::refuse_placed`] says, and a node takes the path it moved to.
//! Both need whole paths, so this keeps them whole there.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::io;
use std::ops::ControlFlow;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use unicode_normalization::UnicodeNormalization;

use super::cow::{Cow, Layer};
use super::paths::{Paths, Place, names};
use super::{
    Answer, BATCH_FORGET, CREATE, FORGET, Held, LINK, LOOKUP, MKDIR, MKNOD, MSDOS, OPEN, OPENDIR,
    READLINK, REMOVEXATTR, RENAME, RENAME2, RMDIR, ROOT, Request, SETATTR, SETXATTR, SYMLINK,
    UNLINK, VFAT, VfatName, aliased, beneath, entry_name, errno, filesystem, fold_bytes, forgets,
    join, two_names, u32_at, u64_at, visit_entries, writes,
};
use crate::root::{cut_dots, fold_undotted, msdos_name, msdos_opens};
use crate::{Rule, abi, sys};

thread_local! {
    /// What runs each time the rules on this thread have looked up a name in a
    /// request's path, and look up one of theirs to compare with it.
    static COMPARING: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
}

/// Runs `hook` each time the rules on this thread have looked up a name in a
/// request's path, before they look up one of theirs to compare with it, until
/// it is set again. A test replaces a file with it.
#[doc(hidden)]
pub fn when_a_rule_compares(hook: Option<Box<dyn FnMut()>>) {
    COMPARING.with(|comparing| *comparing.borrow_mut() = hook);
}

/// The filesystem type of exFAT, from `<linux/magic.h>`.
const EXFAT_SUPER_MAGIC: u32 = 0x2011_bab0;

/// Types of [`filesystem`] that are case-insensitive across the whole mount,
/// used when a directory has no entries to probe. exFAT has a [`Match`] of its
/// own.
const CASE_INSENSITIVE_FS: [u32; 6] = [
    VFAT,
    MSDOS,
    0x517b,      // SMB_SUPER_MAGIC
    0xff53_4d42, // CIFS_SUPER_MAGIC
    0xfe53_4d42, // SMB2_SUPER_MAGIC
    0x4244,      // HFS_SUPER_MAGIC
];

/// The attribute overlayfs sets on a directory of its upper layer before it
/// puts a copy of a lower file in it, as its name is in a request. The copy
/// fails without it. The guest sees nothing of it, and a rule can allow
/// changing a file in a directory that it doesn't let the agent change.
const IMPURE: &[u8] = b"trusted.overlay.impure\0";

/// How the names in a directory match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Match {
    /// Byte for byte.
    Exact,
    /// Case-insensitively.
    Folded,
    /// Case-insensitively, and without the dots at their end, which exFAT cuts
    /// off. Mounted with `keep_last_dots`, it makes no name that has them. Each
    /// drive has a table of which letters outside ASCII have two cases. So a
    /// rule that denies a path also covers each new name that Unicode folds to
    /// the same one, and a rule that allows its path covers only one that every
    /// table makes the same.
    Exfat,
    /// As vfat's do, which are case-insensitive if it `folds` them, as it
    /// doesn't when mounted with `iocharset=utf8`.
    Vfat { folds: bool },
    /// As [`msdos_name`] keeps them, which is case-insensitively if it `folds`
    /// them, as msdos doesn't when mounted with `nocase`.
    Msdos { folds: bool },
    /// As macOS's do, case-insensitively if it `folds` them. Each of its
    /// filesystems has a table of its own for letters outside ASCII, and for
    /// which names with accents are the same, and only one that `composes`
    /// them takes all that Unicode does. So a rule that denies a path also
    /// covers each new name that any of them could open as it, and one that
    /// allows its path covers only one that the filesystem surely does.
    Mac { folds: bool, composes: bool },
    /// In a way that the server can't tell when it starts, because it can't
    /// search the directory, or can't list it and finds nothing there that
    /// shows it. The agent could open it later, so a rule that denies its path
    /// also covers each name that could open as it on any filesystem, and one
    /// that allows its path covers no other new name.
    Unknown,
}

/// What a name is in a directory whose names don't match byte for byte. Two
/// names that are the same `Part` there are one entry's.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    /// An existing, unaliased entry, identified by the host filesystem's
    /// `(st_dev, st_ino)`.
    Inode(u64, u64),
    /// The name of a missing or hard-linked entry, as [`spelled`] gives it.
    Named(Vec<u8>),
}

/// The rule that wins at a path for one access: its rank, and whether it
/// denies. The greater of two wins, so the rule for the longest guest path
/// does, and a `-` wins over a `+` for the same one.
type Winner = Option<(usize, bool)>;

/// The rules at a path, and at each path beneath it, by its next name. So a
/// request looks only at the rules in the directories on its way, however
/// many there are.
#[derive(Default)]
struct Tree {
    /// Which of the rules for this very path wins, for `read` and for
    /// `write`.
    winners: [Winner; 2],
    beneath: BTreeMap<Vec<u8>, Tree>,
    /// How the names in this directory match, or `None` if they match as those
    /// in the one above it do.
    matching: Option<Match>,
}

impl Tree {
    fn new(rules: &[Rule]) -> Self {
        let mut tree = Self::default();
        for rule in rules {
            let at = names(rule.path.to_bytes()).fold(&mut tree, |tree, name| {
                tree.beneath.entry(name.to_vec()).or_default()
            });
            let winner = &mut at.winners[usize::from(rule.write)];
            *winner = (*winner).max(Some((rule.rank, !rule.allow)));
        }
        tree
    }

    /// Finds how names match in the directories in which rules name something,
    /// from this one, `dir`, down, and returns whether any doesn't match them
    /// byte for byte. `dir` is the error that opening it gave, if it gave one.
    /// `above` is the device of the one above it, if names there don't match
    /// byte for byte. A file share has `only` one file.
    fn find_matches(
        &mut self,
        dir: Result<BorrowedFd, i32>,
        above: Option<u64>,
        only: Option<&CStr>,
    ) -> bool {
        if self.beneath.is_empty() {
            return false;
        }
        // Opening `.` tells whether `dir` can be searched.
        let dir = dir.and_then(|dir| {
            open_dir(dir, b"")?;
            Ok((dir, sys::fstat(dir).map_err(errno)?.st_dev))
        });
        self.matching = match dir {
            Err(_) => Some(Match::Unknown),
            // The agent can replace any directory but a mount, and names in the
            // new one match as those in the one above it do.
            Ok((_, device)) if above == Some(device) => None,
            Ok((dir, _)) => {
                let mac = sys::folds_case(dir).map(|folds| Match::Mac {
                    folds,
                    composes: sys::composes(dir),
                });
                let folds = || is_case_insensitive(dir, only, self.beneath.keys());
                Some(mac.unwrap_or_else(|| match (filesystem(dir), folds()) {
                    (Some(EXFAT_SUPER_MAGIC), _) => Match::Exfat,
                    (_, None) => Match::Unknown,
                    (Some(VFAT), Some(folds)) => Match::Vfat { folds },
                    (Some(MSDOS), Some(folds)) => Match::Msdos { folds },
                    (_, Some(true)) => Match::Folded,
                    // Names can match there in a way the probe doesn't try.
                    (_, Some(false)) if cfg!(target_os = "macos") => Match::Unknown,
                    (_, Some(false)) => Match::Exact,
                }))
            }
        };
        let Ok((dir, device)) = dir else { return true };
        let mut found = self.matching != Some(Match::Exact);
        if only.is_some() {
            return found;
        }
        let above = found.then_some(device);
        for (name, tree) in &mut self.beneath {
            if !tree.beneath.is_empty()
                && let Some(dir) = open_dir(dir, name).transpose()
            {
                let dir = dir.as_ref().map(AsFd::as_fd).map_err(|&error| error);
                found |= tree.find_matches(dir, above, None);
            }
        }
        found
    }
}

/// A part of the rules' [`Tree`] that covers a path.
#[derive(Clone, Copy)]
struct Covers<'a> {
    tree: &'a Tree,
    /// Whether it is for a path that this one, which is new, could only open
    /// as. So its rules can deny this one, and allow nothing more.
    maybe: bool,
}

impl Covers<'_> {
    fn winner(&self, access: usize) -> Winner {
        self.tree.winners[access].filter(|(_, denies)| *denies || !self.maybe)
    }
}

/// The entry at a path, `None` if there is none, or the error that opening it
/// gave. So a request fails with the error only if it needs a name there. An
/// entry that is no directory has no names beneath it.
type Directory = Result<Option<Rc<OwnedFd>>, i32>;

/// What the rules have at a path.
struct At<'a> {
    /// Its part of the rules' [`Tree`], if it has one. A path in a directory
    /// whose names don't match byte for byte has one for each spelling of it
    /// that the rules use.
    trees: Vec<Covers<'a>>,
    /// Which rule wins there, for `read` and for `write`.
    winners: [Winner; 2],
    /// How the names in it match, if it is a directory.
    matching: Match,
    /// The entry there, unless `matching` is `Exact`.
    dir: Directory,
}

impl<'a> At<'a> {
    fn allows(&self, write: bool) -> bool {
        self.winners[usize::from(write)].is_none_or(|(_, denies)| !denies)
    }

    /// Each name that the rules have right beneath it, with what is there.
    fn names(&self) -> impl Iterator<Item = (&'a [u8], Covers<'a>)> {
        self.trees.iter().flat_map(|&Covers { tree, maybe }| {
            let beneath = tree.beneath.iter();
            beneath.map(move |(name, tree)| (name.as_slice(), Covers { tree, maybe }))
        })
    }

    /// What the rules have at `name` in this directory, whose names don't match
    /// byte for byte, and the entry there.
    fn covers(&self, name: &[u8]) -> Result<(Vec<Covers<'a>>, Option<Held>), i32> {
        // You can replace the file while its name is compared with those of the
        // rules, so that it seems to be another file than theirs.
        for _ in 0..3 {
            let (this, entry) = part(self.matching, &self.dir, name)?;
            let trees = self.same(name, &this)?;
            if part(self.matching, &self.dir, name)?.0 == this {
                return Ok((trees, entry));
            }
        }
        Err(libc::EACCES)
    }

    /// What the rules have at `name`, which is `this` in this directory. The
    /// entry there has to be open, so that `this` stays its own.
    fn same(&self, name: &[u8], this: &Part) -> Result<Vec<Covers<'a>>, i32> {
        // How vfat reads a new name, and whether msdos folds it, if this could
        // be either.
        let (vfat, msdos) = match self.matching {
            Match::Msdos { folds } => (false, Some(folds)),
            Match::Unknown => (true, Some(true)),
            matching => (matches!(matching, Match::Vfat { .. }), None),
        };
        let new = matches!(this, Part::Named(_)).then(|| {
            (
                folded(self.matching, name),
                vfat.then(|| VfatName::new(name)),
            )
        });
        let opens = |other| {
            new.as_ref().is_some_and(|(spelling, vfat)| {
                folded(self.matching, other) == *spelling
                    || vfat.as_ref().is_some_and(|new| new.opens(other))
                    || msdos.is_some_and(|folds| msdos_opens(name, other, folds))
            })
        };
        let mut trees = Vec::new();
        for (other, mut covers) in self.names() {
            let same = other == name || {
                COMPARING.with_borrow_mut(|hook| hook.as_mut().map(|hook| hook()));
                part(self.matching, &self.dir, other)?.0 == *this
            };
            covers.maybe |= !same;
            if same || opens(other) {
                trees.push(covers);
            }
        }
        Ok(trees)
    }
}

/// What `opened` has, or `None` if its error says that there is no such entry,
/// or that the filesystem takes no such name. It fails with any other error,
/// because a path that only seems to be missing could be one that the rules
/// deny.
fn found<T>(opened: io::Result<T>) -> Result<Option<T>, i32> {
    match opened.map_err(|error| error.raw_os_error().unwrap_or(libc::EIO)) {
        Ok(opened) => Ok(Some(opened)),
        // A file or a symlink is no directory on the way to an entry.
        Err(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => Ok(None),
        Err(libc::ENAMETOOLONG | libc::EINVAL | libc::EILSEQ) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The directory `path` beneath `dir`, or `dir` itself for an empty path.
fn open_dir(dir: BorrowedFd, path: &[u8]) -> Directory {
    let path = match path {
        b"" => c".".to_owned(),
        path => CString::new(path).map_err(|_| libc::EINVAL)?,
    };
    found(sys::open_beneath(dir, &path, sys::BASE)).map(|dir| dir.map(Rc::new))
}

/// `name` as a directory keeps it whose names match as `matching` says. Names
/// that differ here can still be one entry's, which has a short name too on
/// vfat.
fn spelled(matching: Match, name: &[u8]) -> Vec<u8> {
    match matching {
        Match::Folded | Match::Vfat { folds: true } => fold_bytes(name),
        Match::Exfat => cut_dots(name).to_ascii_lowercase(),
        Match::Msdos { folds } => msdos_name(name, folds),
        Match::Mac { folds, composes } => {
            let mut name = if composes {
                composed(name)
            } else {
                name.to_vec()
            };
            if folds {
                name.make_ascii_lowercase();
            }
            name
        }
        Match::Exact | Match::Vfat { folds: false } | Match::Unknown => name.to_vec(),
    }
}

/// `name` as [`spelled`] gives it, but the same for each new name that could
/// open as it. Where the server can't tell, a casefolded directory could fold
/// it.
fn folded(matching: Match, name: &[u8]) -> Vec<u8> {
    match matching {
        Match::Exfat => fold_undotted(name),
        Match::Unknown | Match::Mac { folds: true, .. } => fold_bytes(name),
        Match::Mac { folds: false, .. } => composed(name),
        matching => spelled(matching, name),
    }
}

/// `name` with each letter and its accents as one character, if there is one.
fn composed(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len());
    for chunk in name.utf8_chunks() {
        out.extend(chunk.valid().nfc().collect::<String>().into_bytes());
        out.extend(chunk.invalid());
    }
    out
}

/// What `name` is in `dir`, whose names match as `matching` says, and the entry
/// there. While that is open, the filesystem gives its number to no other, and
/// it no other number, as vfat and exFAT do once the kernel forgets it.
fn part(matching: Match, dir: &Directory, name: &[u8]) -> Result<(Part, Option<Held>), i32> {
    #[cfg(test)]
    super::tests::COMPARED.set(super::tests::COMPARED.get() + 1);
    let named = || (Part::Named(spelled(matching, name)), None);
    let dir = dir.as_ref().map_err(|&error| error)?;
    let (Some(dir), Ok(path)) = (dir, CString::new(name)) else {
        return Ok(named());
    };
    Ok(match found(sys::hold(dir.as_fd(), &path))? {
        Some((entry, stat)) if !aliased(&stat) => {
            (Part::Inode(stat.st_dev, stat.st_ino), Some(entry))
        }
        _ => named(),
    })
}

/// One share's rules, and the path of each node the guest holds.
pub(super) struct Rules {
    tree: Tree,
    /// How many names, from the root down, `nodes` keeps of a path: all of
    /// them in a share that holds an overlay's upper layer.
    depth: usize,
    /// Each node's place in `nodes`, and how many times the guest was given
    /// it.
    paths: BTreeMap<u64, (Place, u64)>,
    /// The nodes at each path beneath the root, but for the root's own, up to
    /// `depth` names of it, so that a rename visits only those it moves. A
    /// path has more than one while the guest holds a node whose file is
    /// gone, or once it leaves out names.
    nodes: Paths<BTreeSet<u64>>,
    /// The share's root, held only when `tree` has a directory whose names
    /// don't match byte for byte, so existing paths resolve through the host
    /// filesystem.
    root: Option<OwnedFd>,
    /// The directory that the guest's overlayfs works in, in a share that
    /// holds an overlay's upper layer.
    work: Option<Vec<u8>>,
}

/// The new name a request makes or removes in the directory it names, and
/// where that name starts in its body.
pub(super) fn named_at(opcode: u32) -> Option<usize> {
    match opcode {
        LOOKUP | SYMLINK | UNLINK | RMDIR => Some(0),
        MKDIR | LINK => Some(8),
        CREATE | MKNOD => Some(16),
        _ => None,
    }
}

/// Whether a rename trades its two names.
fn exchanges(request: &Request) -> bool {
    let flags = u32_at(request.body, 8).filter(|_| request.opcode == RENAME2);
    flags.is_some_and(|flags| flags & abi::RENAME_EXCHANGE != 0)
}

/// Probes whether `dir` resolves `name` with its ASCII case flipped to the
/// same entry. Returns `None` if `name` has no ASCII letter, isn't UTF-8, which
/// a casefolded directory compares byte for byte, is a hard link, or can't be
/// opened.
fn probe_entry(dir: BorrowedFd, name: &CStr) -> Option<bool> {
    let bytes = name.to_bytes();
    if str::from_utf8(bytes).is_err() || !bytes.iter().any(u8::is_ascii_alphabetic) {
        return None;
    }
    let flipped: Vec<u8> = bytes
        .iter()
        .map(|&byte| match byte {
            b'a'..=b'z' => byte.to_ascii_uppercase(),
            b'A'..=b'Z' => byte.to_ascii_lowercase(),
            byte => byte,
        })
        .collect();
    let flipped = CString::new(flipped).ok()?;
    let (_held, first) = sys::hold(dir, name).ok()?;
    if aliased(&first) {
        return None;
    }
    match sys::hold(dir, &flipped) {
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Some(false),
        Ok((_held, second)) => {
            if (second.st_dev, second.st_ino) != (first.st_dev, first.st_ino) {
                return Some(false);
            }
            (!aliased(&second)).then_some(true)
        }
        Err(_) => None,
    }
}

/// Probes `dir`'s case sensitivity using `only` (for a file share) or its
/// entries.
fn probe_dir(dir: BorrowedFd, only: Option<&CStr>) -> Option<bool> {
    if let Some(name) = only {
        return probe_entry(dir, name);
    }
    visit_entries(dir, 8192, Some(4), |name| {
        if !matches!(name.to_bytes(), b"." | b"..")
            && let Some(found) = probe_entry(dir, name)
        {
            return ControlFlow::Break(found);
        }
        ControlFlow::Continue(())
    })?
}

fn case_insensitive_fs(dir: BorrowedFd) -> bool {
    filesystem(dir).is_some_and(|magic| CASE_INSENSITIVE_FS.contains(&magic))
}

/// Whether entries inside `dir` match case-insensitively on the host, or
/// `None` if the server can't list `dir` and nothing else tells. Of the entries
/// there, it then finds only those with one of the `names` that rules have.
fn is_case_insensitive<'a>(
    dir: BorrowedFd,
    only: Option<&CStr>,
    mut names: impl Iterator<Item = &'a Vec<u8>>,
) -> Option<bool> {
    if let Ok(opened) = sys::open_beneath(dir, c".", libc::O_RDONLY | libc::O_DIRECTORY) {
        if sys::casefold_flag(opened.as_fd()) {
            return Some(true);
        }
        let probed = probe_dir(opened.as_fd(), only);
        return Some(probed.unwrap_or_else(|| case_insensitive_fs(dir)));
    }
    let probed = names.find_map(|name| probe_entry(dir, &CString::new(&name[..]).ok()?));
    probed.or_else(|| case_insensitive_fs(dir).then_some(true))
}

impl Rules {
    /// The rules for a share, or `None` when it has none, so that it pays
    /// for nothing. `work` is the directory overlayfs works in, in a share
    /// that holds an overlay's upper layer.
    pub(super) fn new(
        rules: Vec<Rule>,
        root: BorrowedFd,
        only: Option<&CStr>,
        work: Option<Vec<u8>>,
    ) -> io::Result<Option<Self>> {
        if rules.is_empty() {
            return Ok(None);
        }
        let mut tree = Tree::new(&rules);
        let root = match tree.find_matches(Ok(root), None, only) {
            false => None,
            true => Some(root.try_clone_to_owned()?),
        };
        let longest = rules
            .iter()
            .map(|rule| names(rule.path.to_bytes()).count())
            .max();
        let depth = match work {
            Some(_) => usize::MAX,
            None => longest.unwrap_or(0),
        };
        Ok(Some(Self {
            tree,
            depth,
            paths: BTreeMap::from([(ROOT, (Place::root(), 1))]),
            nodes: Paths::default(),
            root,
            work,
        }))
    }

    /// What the rules have at `path`, right beneath `above`: `trees`, and
    /// what they have above it. `dir` is the entry there, unless the names in
    /// `above` match byte for byte.
    fn step<'a>(
        &self,
        above: &At,
        path: &[u8],
        trees: Vec<Covers<'a>>,
        dir: Option<Held>,
    ) -> At<'a> {
        let winners = [0, 1].map(|access| {
            let own = trees.iter().map(|covers| covers.winner(access));
            own.fold(above.winners[access], Winner::max)
        });
        // A path that could only open as another is a new one.
        let mut own = trees.iter().filter(|covers| !covers.maybe);
        let own = own.find_map(|covers| covers.tree.matching);
        let matching = own.unwrap_or(above.matching);
        let dir = match (&self.root, above.matching, matching) {
            (_, _, Match::Exact) => Ok(None),
            (Some(root), Match::Exact, _) => open_dir(root.as_fd(), path),
            _ => match dir {
                Some(dir) => found(sys::directory(&Rc::new(dir))),
                None => Ok(None),
            },
        };
        At {
            trees,
            winners,
            matching,
            dir,
        }
    }

    /// What the rules have at `path`. In a directory whose names don't match
    /// byte for byte, a name of theirs is one of `path`'s when both are the
    /// same [`Part`]. A new name of `path`'s is also one that it could open as.
    fn at(&self, path: &[u8]) -> Result<At<'_>, i32> {
        let root = Covers {
            tree: &self.tree,
            maybe: false,
        };
        let above = At {
            trees: Vec::new(),
            winners: [None; 2],
            matching: Match::Exact,
            dir: Ok(None),
        };
        let mut at = self.step(&above, b"", vec![root], None);
        let mut end = 0;
        for name in names(path) {
            // No rule is for anything further down.
            if at.names().next().is_none() {
                break;
            }
            end += usize::from(end > 0) + name.len();
            let (trees, dir) = match at.matching {
                Match::Exact => {
                    let found = at.trees.iter().filter_map(|&Covers { tree, maybe }| {
                        let tree = tree.beneath.get(name)?;
                        Some(Covers { tree, maybe })
                    });
                    (found.collect(), None)
                }
                _ => at.covers(name)?,
            };
            at = self.step(&at, &path[..end], trees, dir);
        }
        Ok(at)
    }

    /// Refuses `at`, whose path is `path`, if the rules deny anything there or
    /// beneath it.
    fn check_in(&self, at: &At, path: &[u8]) -> Result<(), i32> {
        if !at.allows(false) || !at.allows(true) {
            return Err(libc::EACCES);
        }
        // In a directory that can't be searched, each name is taken for one that
        // is missing. That hides no denial, because names that are taken apart
        // can only be refused more often.
        let part = |name| match part(at.matching, &at.dir, name) {
            Err(libc::EACCES) => part(at.matching, &Ok(None), name),
            part => part,
        };
        // The rules of each name that is one entry's are all for that entry.
        let mut entries: BTreeMap<Part, (&[u8], Vec<Covers>)> = BTreeMap::new();
        for (name, covers) in at.names() {
            let entry = entries.entry(part(name)?.0);
            let (_, trees) = entry.or_insert_with(|| (name, Vec::new()));
            trees.push(covers);
        }
        entries.into_values().try_for_each(|(name, trees)| {
            // Opened again, so that the server never holds one for each name.
            let dir = match trees.iter().all(|covers| covers.tree.beneath.is_empty()) {
                true => None,
                false => part(name)?.1,
            };
            let path = join(path, name);
            self.check_in(&self.step(at, &path, trees, dir), &path)
        })
    }

    fn path(&self, node: u64) -> Result<Vec<u8>, i32> {
        let (at, _) = self.paths.get(&node).ok_or(libc::EACCES)?;
        Ok(self.nodes.path(at))
    }

    /// Refuses `path` unless the rules allow reading it, if `read`, and
    /// changing it, if `write`.
    fn check(&self, path: &[u8], read: bool, write: bool) -> Result<(), i32> {
        let at = self.at(path)?;
        match (!read || at.allows(false)) && (!write || at.allows(true)) {
            true => Ok(()),
            false => Err(libc::EACCES),
        }
    }

    /// Refuses `path` unless the rules allow reading and changing it, and
    /// everything beneath it.
    fn check_tree(&self, path: &[u8]) -> Result<(), i32> {
        self.check_in(&self.at(path)?, path)
    }

    /// Refuses a rename by overlayfs, from the directory it works in to
    /// `new` in its upper layer, that does what the rules deny there. The
    /// guest asked for one change to one path:
    ///
    /// - An empty directory where the layer has nothing is the copy of a
    ///   lower one. The guest sees no change, so it is always allowed, even
    ///   above a path the rules deny.
    /// - A file, or a whiteout, creates, changes, or removes the file there.
    /// - Directories with nothing in them trade places with one another, or
    ///   with a whiteout, when one is made or removed.
    ///
    /// Anything else could put a file where a rule denies it, as a rename by
    /// the agent could, and so could a symlink.
    fn refuse_placed(&self, old: &[u8], new: &[u8], trade: bool, share: &Cow) -> Result<(), i32> {
        let bare = |layer| {
            matches!(
                layer,
                Layer::Nothing | Layer::Whiteout | Layer::EmptyDirectory
            )
        };
        match (share.layer(old), share.layer(new)) {
            (Layer::EmptyDirectory, Layer::Nothing) if !trade => Ok(()),
            (Layer::File | Layer::Whiteout, _) if !trade => self.check(new, false, true),
            (from, to) if trade && bare(from) && bare(to) => self.check(new, false, true),
            _ => self.check_tree(new),
        }
    }

    /// Refuses a request the rules deny, before `share`, for a share that
    /// keeps the agent's changes, answers it.
    pub(super) fn refuse(&self, request: &Request, share: Option<&Cow>) -> Result<(), i32> {
        let Request {
            opcode, node, body, ..
        } = *request;
        match opcode {
            OPEN => {
                let flags = u32_at(body, 0).ok_or(libc::EINVAL)? as i32;
                let read = flags & abi::O_ACCMODE != abi::O_WRONLY;
                self.check(&self.path(node)?, read, writes(flags))
            }
            OPENDIR | READLINK => self.check(&self.path(node)?, true, false),
            SETXATTR
                if self.work.is_some()
                    && body.get(8..).is_some_and(|name| name.starts_with(IMPURE)) =>
            {
                Ok(())
            }
            SETATTR | SETXATTR | REMOVEXATTR => self.check(&self.path(node)?, false, true),
            CREATE => {
                let flags = u32_at(body, 0).ok_or(libc::EINVAL)? as i32;
                let read = flags & abi::O_ACCMODE != abi::O_WRONLY;
                self.check(&self.named(request)?, read, true)
            }
            MKDIR | MKNOD | UNLINK | RMDIR => self.check(&self.named(request)?, false, true),
            SYMLINK => self.check_tree(&self.named(request)?),
            LINK => {
                let linked = u64_at(body, 0).ok_or(libc::EINVAL)?;
                self.check_tree(&self.path(linked)?)?;
                self.check_tree(&self.named(request)?)
            }
            RENAME | RENAME2 => {
                let (old, new) = self.renamed(request)?;
                match (&self.work, share) {
                    (Some(work), Some(share)) if beneath(&old, work) => {
                        self.refuse_placed(&old, &new, exchanges(request), share)
                    }
                    _ => {
                        self.check_tree(&old)?;
                        self.check_tree(&new)
                    }
                }
            }
            _ => Ok(()),
        }
    }

    /// The path of the name a request makes or removes, beneath what this
    /// keeps of its directory's.
    fn named(&self, request: &Request) -> Result<Vec<u8>, i32> {
        let at = named_at(request.opcode).ok_or(libc::EINVAL)?;
        let name = entry_name(request.body.get(at..).ok_or(libc::EINVAL)?)?;
        Ok(join(&self.path(request.node)?, name.to_bytes()))
    }

    /// The old path and the new one of a rename, each beneath what this
    /// keeps of its directory's.
    fn renamed(&self, request: &Request) -> Result<(Vec<u8>, Vec<u8>), i32> {
        let body = request.body;
        let to = u64_at(body, 0).ok_or(libc::EINVAL)?;
        let names = match request.opcode {
            RENAME2 => body.get(16..),
            _ => body.get(8..),
        };
        let (old, new) = two_names(names.ok_or(libc::EINVAL)?)?;
        let old = join(&self.path(request.node)?, old.to_bytes());
        Ok((old, join(&self.path(to)?, new.to_bytes())))
    }

    /// Learns from the share's answer to `request`, or from the lack of
    /// one: the path of each node the guest is given, where overlayfs moves
    /// it, and the nodes it forgets.
    pub(super) fn learn(&mut self, request: &Request, answer: Option<&Answer>) {
        let Request {
            opcode, node, body, ..
        } = *request;
        match (opcode, answer) {
            (FORGET, _) => self.forget(node, u64_at(body, 0).unwrap_or(0)),
            (BATCH_FORGET, _) => {
                for (node, lookups) in forgets(body) {
                    self.forget(node, lookups);
                }
            }
            (RENAME | RENAME2, Some(Ok(_))) if self.work.is_some() => {
                if let Ok((old, new)) = self.renamed(request) {
                    self.moved(&old, &new, exchanges(request));
                }
            }
            (opcode, Some(Ok(entry))) => {
                let (Some(at), Some(given)) = (named_at(opcode), u64_at(entry, 0)) else {
                    return;
                };
                let name = body.get(at..).and_then(|name| entry_name(name).ok());
                let (Some(name), Ok(parent)) = (name, self.path(node)) else {
                    return;
                };
                if given == 0 {
                    return;
                }
                let path = match names(&parent).count() < self.depth {
                    true => join(&parent, name.to_bytes()),
                    false => parent,
                };
                let mut lookups = 0;
                if let Some((old, held)) = self.paths.remove(&given) {
                    self.leave(&old, given);
                    lookups = held;
                }
                let (at, nodes) = self.nodes.entry(&path);
                nodes.get_or_insert_default().insert(given);
                self.paths.insert(given, (at, lookups.saturating_add(1)));
            }
            _ => {}
        }
    }

    /// Gives each node at `old`, and beneath it, the same place at `new`,
    /// and with `trade`, the other way too.
    fn moved(&mut self, old: &[u8], new: &[u8], trade: bool) {
        let there = self.nodes.take(old);
        let back = match trade {
            true => self.nodes.take(new),
            false => Paths::default(),
        };
        for (taken, to) in [(there, new), (back, old)] {
            self.nodes.put(to, taken, |at, held, mut nodes| {
                for node in &nodes {
                    if let Some(known) = self.paths.get_mut(node) {
                        known.0 = at.clone();
                    }
                }
                nodes.extend(held.unwrap_or_default());
                Some(nodes)
            });
        }
    }

    /// Takes `node` from those at the place `at`.
    fn leave(&mut self, at: &Place, node: u64) {
        if let Some(nodes) = self.nodes.at_mut(at) {
            nodes.remove(&node);
            if nodes.is_empty() {
                self.nodes.remove_at(at);
            }
        }
    }

    fn forget(&mut self, node: u64, count: u64) {
        if node == ROOT {
            return;
        }
        if let Some((_, lookups)) = self.paths.get_mut(&node) {
            *lookups = lookups.saturating_sub(count);
            if *lookups == 0
                && let Some((at, _)) = self.paths.remove(&node)
            {
                self.leave(&at, node);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::serve_as;
    use super::super::tests::{compared, outside};
    use super::*;
    use std::fs::File;

    /// Rules for a share, each a [`Rule::argument`] and a path beneath its
    /// root.
    fn rules(rules: &[(&str, &str)]) -> Rules {
        ruled(rules, None)
    }

    /// The same, for a share that overlayfs works in `work` of, if any.
    fn ruled(rules: &[(&str, &str)], work: Option<&[u8]>) -> Rules {
        let rules = (rules.iter())
            .map(|(argument, path)| Rule::read(argument, CString::new(*path).unwrap()).unwrap())
            .collect();
        let root = File::open(env!("CARGO_MANIFEST_DIR")).unwrap();
        Rules::new(rules, root.as_fd(), None, work.map(<[u8]>::to_vec))
            .unwrap()
            .unwrap()
    }

    /// Learns that the share answered an `MKDIR` of `name` in `parent` with
    /// the node `given`.
    fn mkdir(rules: &mut Rules, parent: u64, name: &[u8], given: u64) {
        let body = [&[0; 8], name, b"\0"].concat();
        let request = Request {
            opcode: MKDIR,
            unique: 1,
            node: parent,
            pid: 2,
            body: &body,
        };
        rules.learn(&request, Some(&Ok(given.to_le_bytes().to_vec())));
    }

    /// Learns that the share renamed `old` in the root to `new` there.
    fn rename(rules: &mut Rules, old: &[u8], new: &[u8], flags: u32) {
        let to = ROOT.to_le_bytes();
        let flags = flags.to_le_bytes();
        let body = [&to[..], &flags, &[0; 4], old, b"\0", new, b"\0"].concat();
        let request = Request {
            opcode: RENAME2,
            unique: 1,
            node: ROOT,
            pid: 2,
            body: &body,
        };
        rules.learn(&request, Some(&Ok(Vec::new())));
    }

    #[test]
    fn a_rename_compares_only_the_paths_beneath_its_two() {
        let mut rules = ruled(&[("-read:1", "c")], Some(b"work"));
        let mut parents = BTreeMap::new();
        for (name, node) in [(&b"Z"[..], 2), (b"a", 3), (b"b", 4), (b"c", 5)] {
            mkdir(&mut rules, ROOT, name, node);
            parents.insert(name[0], node);
        }
        for (path, node) in outside().zip(1 << 32..) {
            mkdir(&mut rules, parents[&path[0]], &path[2..], node);
        }
        mkdir(&mut rules, 3, b"in-a", 6);
        mkdir(&mut rules, 5, b"in-c", 7);
        // The guest can hold a node whose file is gone, and the one that
        // took its place.
        mkdir(&mut rules, 3, b"in-a", 8);
        // A node that the guest looks up at another path moves there.
        mkdir(&mut rules, 3, b"left", 9);
        mkdir(&mut rules, 5, b"found", 9);
        let paths = |rules: &Rules| {
            [3, 5, 6, 7, 8, 9].map(|node| match rules.path(node) {
                Ok(path) => String::from_utf8(path).unwrap(),
                Err(_) => "none".into(),
            })
        };

        let trade = compared(|| rename(&mut rules, b"a", b"c", abi::RENAME_EXCHANGE));
        assert_eq!(
            paths(&rules),
            ["c", "a", "c/in-a", "a/in-c", "c/in-a", "a/found"]
        );
        rules.forget(6, 1);
        // What was at the new path keeps it until the guest forgets it.
        let plain = compared(|| rename(&mut rules, b"a", b"c", 0));
        assert_eq!(
            paths(&rules),
            ["c", "c", "none", "c/in-c", "c/in-a", "c/found"]
        );
        let again = compared(|| rename(&mut rules, b"c", b"d", 0));
        assert_eq!(
            paths(&rules),
            ["d", "d", "none", "d/in-c", "d/in-a", "d/found"]
        );
        assert_eq!(rules.paths.len(), 100_008);
        // The index holds what `paths` does, but for the root, and no more.
        assert!(rules.nodes.tree(b"").all(|(_, nodes)| !nodes.is_empty()));
        let indexed: BTreeSet<_> = (rules.nodes.tree(b""))
            .flat_map(|(path, nodes)| nodes.iter().map(move |node| (*node, path.clone())))
            .collect();
        let held: BTreeSet<_> = (rules.paths.keys())
            .filter(|node| **node != ROOT)
            .map(|node| (*node, rules.path(*node).unwrap()))
            .collect();
        assert!(indexed == held);
        for (what, count) in [("exchange", trade), ("rename", plain), ("next", again)] {
            assert!(count <= 36, "the {what} compared {count} paths");
        }
    }

    #[test]
    fn the_paths_of_nested_directories_take_memory_linear_in_their_number() {
        for work in [None, Some(&b"work"[..])] {
            let mut rules = ruled(&[("-read:3", ".env")], work);
            let ((), held) = counting_alloc::peak(|| {
                for depth in 0..64 {
                    mkdir(&mut rules, ROOT + depth, &[b'd'; 255], ROOT + depth + 1);
                }
            });
            assert_eq!(rules.paths.len(), 65);
            let overlay = work.is_some();
            assert!(
                held <= 64 * 2 * 1024,
                "{held} bytes, in an overlay: {overlay}"
            );
        }
    }

    #[test]
    fn only_an_error_that_says_so_means_that_an_entry_is_missing() {
        let opened = |error| found::<()>(Err(io::Error::from_raw_os_error(error)));
        for error in [
            libc::ENOENT,
            libc::ENOTDIR,
            libc::ELOOP,
            libc::ENAMETOOLONG,
            libc::EINVAL,
            libc::EILSEQ,
        ] {
            assert_eq!(opened(error), Ok(None), "{error}");
        }
        for error in [
            libc::EACCES,
            libc::EPERM,
            libc::EINTR,
            libc::EIO,
            libc::ESTALE,
            libc::ENOTCONN,
            libc::ETIMEDOUT,
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOMEM,
        ] {
            assert_eq!(opened(error), Err(error), "{error}");
        }
    }

    #[test]
    fn a_request_opens_the_names_of_only_the_rules_in_the_directories_on_its_way() {
        let paths: Vec<_> = (0..10_000)
            .map(|index| format!("elsewhere/{index}"))
            .chain(["src/server/kept".to_owned()])
            .collect();
        let paths: Vec<_> = paths.iter().map(|path| ("-write:3", &path[..])).collect();
        // Its names match case-insensitively.
        serve_as(|_| Some(EXFAT_SUPER_MAGIC));
        let rules = rules(&paths);
        serve_as(|_| None);
        for (path, allowed) in [
            ("src/server/rules.rs", true),
            ("src/SERVER/kept", false),
            ("src/server/KEPT", false),
            ("other/1", true),
        ] {
            let opened = compared(|| {
                let checked = rules.check(path.as_bytes(), false, true);
                assert_eq!(checked.is_ok(), allowed, "{path}");
                let tree = rules.check_tree(path.as_bytes());
                assert_eq!(tree.is_ok(), allowed, "{path}");
            });
            assert!(opened <= 20, "{path} opened {opened} names");
        }
    }

    #[test]
    fn a_node_s_path_decides_as_its_full_path_does_however_deep_it_is() {
        let mut rules = rules(&[
            ("-read:1", "a"),
            ("+read:3", "a/bb/a"),
            ("-write:2", "bb/a"),
            ("-write:3", "bb/bb/bb"),
        ]);
        let mut nodes = vec![(ROOT, Vec::new())];
        let mut at = 0;
        while nodes.len() < 127 {
            let (parent, path) = nodes[at].clone();
            at += 1;
            for name in [&b"a"[..], b"bb"] {
                let given = ROOT + nodes.len() as u64;
                mkdir(&mut rules, parent, name, given);
                nodes.push((given, join(&path, name)));
            }
        }
        for (node, full) in &nodes {
            let decide = |path: &[u8]| {
                let read = rules.check(path, true, false);
                let write = rules.check(path, false, true);
                (read, write, rules.check_tree(path))
            };
            let kept = rules.path(*node).unwrap();
            let name = String::from_utf8_lossy(full);
            let first: Vec<_> = full.split(|&byte| byte == b'/').take(3).collect();
            assert_eq!(kept, first.join(&b'/'), "{name}");
            assert_eq!(decide(&kept), decide(full), "{name}");
            for entry in [&b"a"[..], b"bb"] {
                let (kept, full) = (join(&kept, entry), join(full, entry));
                assert_eq!(decide(&kept), decide(&full), "an entry of {name}");
            }
        }
    }

    // spec(PERMISSIONS): Paths in a share match the way your host's filesystem does, so on macOS, `-read:.env` also covers `.ENV`.
    #[test]
    fn a_mac_s_volume_takes_two_forms_of_a_name_for_one_only_if_it_composes_them() {
        let same = |as_kept: fn(Match, &[u8]) -> Vec<u8>, matching, name: &str, other: &str| {
            as_kept(matching, name.as_bytes()) == as_kept(matching, other.as_bytes())
        };
        for folds in [false, true] {
            let [apfs, other_volume] = [true, false].map(|composes| Match::Mac { folds, composes });
            // HFS+ and exFAT don't take the Kelvin sign for a `K`.
            for (name, other) in [("\u{e9}", "e\u{301}"), ("K", "\u{212a}")] {
                assert!(same(spelled, apfs, name, other), "{name}");
                assert!(!same(spelled, other_volume, name, other), "{name}");
                // A rule that denies one covers the other wherever it is.
                assert!(same(folded, apfs, name, other), "{name}");
                assert!(same(folded, other_volume, name, other), "{name}");
            }
            for as_kept in [spelled, folded] {
                assert_eq!(same(as_kept, other_volume, ".env", ".ENV"), folds);
            }
        }
    }
}
