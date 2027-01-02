//! The branch import of `ap apply`, and the count of commits that `ap diff`
//! prints, for a share whose root holds a `.git` directory, from SPEC.md's
//! `SHARE` section.
//!
//! The agent's `.git` is what it wrote, in the share's records and tree,
//! over `git`, the copy of yours that the share server made when the run
//! started, and over your objects, which it read live. `ap` reads the
//! agent's refs and objects with `crates/git`. It runs your host's `git`
//! only on your repository, and on the agent's objects once it has written
//! them to a quarantine directory.

use agentfile::printable;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Read;
use std::ops::Bound;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use git::{Content, Id, Kind, Object, Refs, Repository, Target};

use super::*;

/// The commit `HEAD` named when the run started, in hex, or `none`, and
/// the copy of your `.git` that the share server made then.
const HEAD: &str = "head";
const GIT: &str = "git";
/// The commit `ap apply` makes the branch name, in hex, which it writes
/// first, so that the next one knows the branch as the import if this one
/// is stopped before it rewrites the records.
const BRANCH: &str = "branch";
/// Where `ap apply` writes the agent's objects before `git fsck` checks
/// them, in the share's pending directory.
const QUARANTINE: &str = "quarantine";
const GITLINK: u32 = 0o160000;
const SYMLINK: u32 = 0o120000;
const TREE: u32 = 0o40000;
/// How many paths of the tree of the agent's `HEAD` `ap` reads, at most,
/// and how many bytes of them. What it does with a path takes time, and
/// more time the longer it is.
const MAX_PATHS: usize = 1_000_000;
const MAX_READ: usize = 64 << 20;
/// How long a path of that tree may be, in bytes, at most. Each path is
/// then cheap to read, and a walk of the tree goes no more than 512 deep,
/// which the stack holds.
const MAX_PATH: usize = 1024;
/// How large an object of the agent's, a pack index, all its pack
/// indexes, a file of its refs, a file it wrote, or a file of yours that
/// is compared with one it wrote may be, in bytes, at most. Zlib inflates
/// about 1000 to 1, and a sparse file costs almost nothing, so a small
/// file can say it holds far more than this. It is git's
/// `core.bigFileThreshold`, above which git stores a blob whole.
pub(super) const MAX_OBJECT: usize = 512 << 20;
/// How many bytes of the agent's objects `ap` reads, at most, to walk its
/// history, and again to read the tree of its `HEAD`. A small pack can hold
/// a chain of deltas that copies far more than the agent wrote. This is
/// five times what the 80,000 objects of Agent+'s own history take.
pub(super) const MAX_OBJECTS: u64 = 64 << 30;
/// How many objects a walk of its history could read within that, at most,
/// since each counts as at least `git::LEAST`.
const MAX_OTHERS: u64 = MAX_OBJECTS / git::LEAST;
/// The author and committer of the last commit.
const IDENTITY: &str = "Agent+ <ap@localhost>";

/// Takes an object of the last commit, and returns its name.
type Keep<'a> = dyn FnMut(Object) -> Result<Id, git::Error> + 'a;

/// The agent's git directory, as the agent's git sees it.
struct Agent<'a> {
    records: &'a Records,
    /// The share's pending directory.
    dir: &'a Path,
    /// The objects the agent wrote, in the tree.
    written: Repository,
    yours: Repository,
    /// What the last commit leaves out where git-ignored files and
    /// submodules stay.
    replacing: Replacing,
    /// How many paths of the tree of its `HEAD` have been read, and how
    /// many bytes of them.
    read: Cell<(usize, usize)>,
    /// The entries of each tree of its `HEAD` that has been read, so that
    /// one it names many times is read once.
    trees: RefCell<HashMap<Id, Rc<[git::TreeEntry]>>>,
}

impl<'a> Agent<'a> {
    fn new(share: &'a Share, records: &'a Records) -> Agent<'a> {
        Agent {
            records,
            dir: share.dir,
            written: Repository::at(share.dir.join("tree").join(".git"))
                .with_limit(MAX_OBJECT)
                .with_total(MAX_OBJECTS),
            yours: Repository::at(share.root.join(".git")).with_alternates(),
            replacing: Replacing::default(),
            read: Cell::new((0, 0)),
            trees: RefCell::default(),
        }
    }

    /// The agent's file at `path` in its `.git`, or `None` if it has no
    /// regular file or symlink there. Nothing on the way is a symlink, and
    /// a file longer than `MAX_OBJECT` is refused.
    fn file(&self, path: &str) -> Result<Option<Content>, git::Error> {
        let inner = format!(".git/{path}");
        let written = || read_beneath(&self.dir.join("tree"), &inner);
        let read = match self.records.view(inner.as_bytes()) {
            View::Agent(Entry::File { .. }) => written(),
            View::Agent(Entry::Symlink { target }) => Ok(Some(Content::Link(target.clone()))),
            View::Agent(_) => return Ok(None),
            View::Absent => Ok(None),
            View::Yours => read_beneath(&self.dir.join(GIT), path),
        };
        // The agent's git lists a table once it has written it, so the list
        // can name one that it wrote since the records were read. Git gives
        // no two tables one name, and changes none, so the tree holds it.
        let read = match read {
            Ok(None) if path.starts_with("reftable/") => written(),
            read => read,
        };
        read.map_err(|error| match error.kind() {
            io::ErrorKind::FileTooLarge => {
                git::Error::Corrupt(format!("the agent's {inner} is larger than the limit"))
            }
            _ => git::Error::Io(error),
        })
    }

    /// The commit the agent's `HEAD` names, if it names one, and the path in
    /// the share of each file looked for on the way.
    fn head(&self) -> (Result<Option<Id>, git::Error>, Vec<String>) {
        let looked = RefCell::new(Vec::new());
        let files = |path: &str| {
            looked.borrow_mut().push(format!(".git/{path}"));
            self.file(path)
        };
        let head = Refs::open(&files, MAX_OBJECT).and_then(|refs| refs.resolve("HEAD"));
        (head, looked.take())
    }

    /// The object named `id`, from the agent's objects or yours. Its
    /// contents must have that name.
    fn object(&self, id: &Id) -> Result<Object, git::Error> {
        let object = match self.written.object(id)? {
            Some(object) => Some(object),
            None => self.yours.object(id)?,
        };
        let object = object.ok_or_else(|| {
            git::Error::Corrupt(format!("the agent's history is missing object {id}"))
        })?;
        if object.id() != *id {
            return Err(git::Error::Corrupt(format!(
                "the agent's object {id} doesn't hold what its name says"
            )));
        }
        Ok(object)
    }

    /// The entries of the tree `tree`, at `path` in the tree of the agent's
    /// `HEAD`. Each is a path read, which may be no longer than `MAX_PATH`,
    /// and its name one that `git fsck` takes.
    fn entries(&self, path: &[u8], tree: &Id) -> Result<Rc<[git::TreeEntry]>, git::Error> {
        let cached = self.trees.borrow().get(tree).cloned();
        let entries = match &cached {
            Some(entries) => entries.clone(),
            None => {
                let entries: Rc<[git::TreeEntry]> = self.object(tree)?.entries()?.into();
                let named =
                    |name: &[u8]| !matches!(name, b"" | b"." | b"..") && !name.contains(&b'/');
                if !entries.iter().all(|entry| named(&entry.name)) {
                    return Err(git::Error::Corrupt(
                        "the agent's HEAD holds a tree entry with a name that git refuses"
                            .to_owned(),
                    ));
                }
                entries
            }
        };
        let above = path.len() + usize::from(!path.is_empty());
        let bytes: usize = (entries.iter()).map(|entry| above + entry.name.len()).sum();
        let (paths, read) = self.read.get();
        let (paths, read) = (paths + entries.len(), read + bytes);
        if paths > MAX_PATHS {
            return Err(git::Error::Corrupt(
                "the agent's HEAD holds more than the million paths that `ap` reads".to_owned(),
            ));
        }
        if read > MAX_READ {
            return Err(git::Error::Corrupt(
                "the agent's HEAD holds more than the 64 MiB of paths that `ap` reads".to_owned(),
            ));
        }
        self.read.set((paths, read));
        if (entries.iter()).any(|entry| above + entry.name.len() > MAX_PATH) {
            return Err(git::Error::Corrupt(format!(
                "the agent's HEAD holds a path longer than the {MAX_PATH} bytes that `ap` reads"
            )));
        }
        if cached.is_none() {
            self.trees.borrow_mut().insert(*tree, entries.clone());
        }
        Ok(entries)
    }

    /// Walks from `head` to the objects your repository already has, and
    /// gives each other object to `found`, once. Each object must be of the
    /// type that names it, yours too, because `git fsck` doesn't look at
    /// yours. Returns how many of the others are commits.
    fn walk(
        &self,
        head: Id,
        found: &mut dyn FnMut(&Object) -> Result<(), git::Error>,
    ) -> Result<usize, git::Error> {
        let mut named = Named {
            yours: &self.yours,
            kinds: HashMap::new(),
            others: 0,
            unread: Vec::new(),
        };
        named.add(head, Kind::Commit)?;
        let mut commits = 0;
        while let Some((id, kind)) = named.unread.pop() {
            let object = self.object(&id)?;
            check_kind(&id, kind, object.kind)?;
            match object.kind {
                Kind::Commit => {
                    let commit = object.commit()?;
                    named.add(commit.tree, Kind::Tree)?;
                    for parent in commit.parents {
                        named.add(parent, Kind::Commit)?;
                    }
                    commits += 1;
                }
                Kind::Tree => {
                    for entry in object.entries()? {
                        match entry.mode {
                            // A submodule's commit is in its own repository.
                            GITLINK => {}
                            TREE => named.add(entry.id, Kind::Tree)?,
                            _ => named.add(entry.id, Kind::Blob)?,
                        }
                    }
                }
                // No tag gets here, because no commit or tree names one, so
                // `check_kind` refused it.
                Kind::Blob | Kind::Tag => {}
            }
            found(&object)?;
        }
        Ok(commits)
    }

    /// Puts in `found` each file and symlink of the agent's beneath `path`,
    /// where its `HEAD` holds `tree`, that would replace a directory with a
    /// git-ignored file in it, and each directory in the share that would
    /// replace a git-ignored file. Git can't hold both, and that file stays.
    /// It also puts there each git-ignored file of that `HEAD` the agent
    /// deleted, which stays too, and each submodule that stays. `above` is what `path`, and the
    /// directories above it, say of each path in `path`, as the records
    /// show them. The agent deleted `path`, or a directory above it, if
    /// `removed`, and git ignores one of them if `ignored`. Says whether
    /// `tree` holds a git-ignored file, or submodule.
    #[expect(
        clippy::too_many_arguments,
        reason = "each but `found` is what the walk carries down"
    )]
    fn replacing(
        &self,
        ignore: &Gitignore,
        path: &[u8],
        tree: Id,
        above: Above,
        removed: bool,
        ignored: bool,
        found: &mut Replacing,
    ) -> Result<bool, git::Error> {
        let mut holds = false;
        for entry in self.entries(path, &tree)?.iter() {
            let mut inner = path.to_vec();
            join(&mut inner, &entry.name);
            let removed = removed || self.records.deleted.contains(&inner);
            // As `left_at` does, this walks down from the root, so a path
            // costs time in its length, not its depth squared. As `verdict`
            // and `left_at` read it, a submodule is a file.
            let ignored = ignored || ignore.is_ignored_below(&inner, entry.mode == TREE);
            let (view, within) = self.records.view_under(above, &inner);
            if entry.mode != TREE {
                holds |= ignored;
                // `left_at` keeps a submodule as that `HEAD` holds it, unless
                // the agent deleted it or put a file in its place. Below, a
                // directory is there, as `left_at` reads it, where the agent
                // made one, or wrote in one of yours, and gone from the share
                // where the agent deleted it, even where it made a directory
                // there again.
                if entry.mode == GITLINK {
                    if matches!(view, View::Yours | View::Agent(Entry::Dir { .. })) {
                        found.submodules.insert(inner);
                    }
                    continue;
                }
                let stays = match view {
                    View::Agent(Entry::Dir { .. }) => Some(&mut found.dirs),
                    View::Yours if self.recorded_beneath(&inner).next().is_some() => {
                        Some(&mut found.dirs)
                    }
                    View::Absent => Some(&mut found.deleted),
                    View::Yours if removed => Some(&mut found.deleted),
                    _ => None,
                };
                if let Some(stays) = stays
                    && ignored
                {
                    stays.insert(inner);
                }
                continue;
            }
            holds |= match view {
                // What that `HEAD` holds beneath the agent's file is gone
                // from the share.
                View::Agent(Entry::File { .. } | Entry::Symlink { .. }) => {
                    let holds =
                        self.replacing(ignore, &inner, entry.id, within, true, ignored, found)?;
                    if holds {
                        found.files.insert(inner);
                    }
                    holds
                }
                // A directory the agent deleted, or made in place of yours,
                // hides what that `HEAD` holds in it, with nothing recorded
                // beneath it.
                View::Absent | View::Agent(Entry::Dir { opaque: true, .. }) => {
                    self.replacing(ignore, &inner, entry.id, within, removed, ignored, found)?
                }
                View::Yours | View::Agent(Entry::Dir { opaque: false, .. })
                    if removed || self.recorded_beneath(&inner).next().is_some() =>
                {
                    self.replacing(ignore, &inner, entry.id, within, removed, ignored, found)?
                }
                _ => false,
            };
        }
        Ok(holds)
    }

    /// What the import leaves out where `tree`, the tree of its `HEAD`,
    /// holds git-ignored files and submodules.
    fn replacing_in(&self, ignore: &Gitignore, tree: Option<Id>) -> Result<Replacing, git::Error> {
        let mut found = Replacing {
            git_dirs: self.records.submodule_git_dirs(),
            ..Replacing::default()
        };
        if let Some(tree) = tree {
            self.replacing(ignore, b"", tree, Above::Open, false, false, &mut found)?;
        }
        Ok(found)
    }

    /// The tree of the files as the agent left them: the tree of its `HEAD`,
    /// `tree`, with every file put in, changed, or removed that lands. Gives
    /// each blob and tree it makes to `keep`, which returns its name, before
    /// it reads the next file, so it holds one file at a time.
    fn left(
        &self,
        host: &Host,
        ignore: &Gitignore,
        tree: Option<Id>,
        keep: &mut Keep,
    ) -> Result<Id, git::Error> {
        let head = tree.map(|tree| (TREE, tree));
        match self.left_at(host, ignore, b"", Above::Open, head, false, keep)? {
            Some((_, tree)) => Ok(tree),
            None => keep(Object::tree(Vec::new())),
        }
    }

    /// Each path the records hold beneath `path`, or beneath the root when
    /// `path` is empty, in order.
    fn recorded_beneath<'b>(&'b self, path: &[u8]) -> impl Iterator<Item = &'b Vec<u8>> {
        self.records
            .entries
            .range(below(path))
            .map(|(path, _)| path)
    }

    /// The mode and object at `path` as the agent left it, if it left
    /// anything there that git keeps, where `head` is what its `HEAD` tree
    /// holds there. A file that doesn't land is as `head` holds it, and so
    /// is one of yours the agent never changed. One the agent deleted, or
    /// deleted a directory above, is there only if you have it now, as the
    /// agent sees it. That is `removed`. `above` is what the records say of
    /// `path`, as the directories above it show them.
    #[expect(
        clippy::too_many_arguments,
        reason = "each but `keep` is what the walk carries down"
    )]
    fn left_at(
        &self,
        host: &Host,
        ignore: &Gitignore,
        path: &[u8],
        above: Above,
        head: Option<(u32, Id)>,
        removed: bool,
        keep: &mut Keep,
    ) -> Result<Option<(u32, Id)>, git::Error> {
        let root = path.is_empty();
        let (view, within) = match root {
            true => (View::Yours, Above::Open),
            false => self.records.view_under(above, path),
        };
        let removed = removed || self.records.deleted.contains(path);
        let yours = matches!(view, View::Yours);
        // Only what is yours goes by these, so nothing else looks.
        let recorded = yours && self.recorded_beneath(path).next().is_some();
        // Something the agent deleted beneath it may be one of `head`'s.
        let swept = yours && self.records.deleted.range(below(path)).next().is_some();
        // A directory in the share doesn't land where it would replace a
        // git-ignored file, so that file is as `head` holds it.
        if self.replacing.dirs.contains(path) {
            return Ok(head);
        }
        // Nothing lands there, and the walk goes no deeper, which the stack
        // couldn't hold.
        if head.is_none() && host.too_long(self.dir, path) {
            return Ok(None);
        }
        // Git keeps no `.git`, and the agent's history comes as commits.
        // Only what the agent touched is looked up among your files. One in a
        // directory you can't search is no second name of a `.git` that `ap`
        // can find, and `git fsck` refuses those that git knows.
        let untouched = yours && !recorded && !swept && !removed;
        if !root && (untouched || allowed(host.is_git(path))?.unwrap_or(false)) {
            return Ok(head);
        }
        let head_tree = matches!(head, Some((TREE, _)));
        let dir = root
            || match view {
                View::Agent(Entry::Dir { .. }) => true,
                View::Yours => recorded || head_tree,
                View::Absent => head_tree,
                // The agent's file doesn't land where it would replace a
                // directory with a git-ignored file in it, so the directory
                // is as if the agent deleted it.
                View::Agent(_) => self.replacing.files.contains(path),
            };
        if !dir {
            let there = match view {
                // The walk from the root found no directory above `path`
                // that git ignores.
                View::Yours if !removed || ignore.is_ignored_below(path, false) => {
                    return Ok(head);
                }
                View::Yours => {
                    let found = allowed(host.stat(path))?.flatten();
                    match head {
                        Some((GITLINK, _)) => found.is_some_and(|m| m.is_dir()),
                        _ => found.is_some(),
                    }
                }
                // What `verdict` says of a path the agent removed, which is
                // under no `.git`, because the walk goes into none.
                View::Absent if ignore.is_ignored_below(path, false) => return Ok(head),
                View::Absent => true,
                _ => match verdict(
                    self.records,
                    host,
                    ignore,
                    Landing::Branch(&self.replacing),
                    self.dir,
                    path,
                    None,
                )? {
                    Verdict::Change => true,
                    _ => return Ok(head),
                },
            };
            let mut blob = |data| {
                keep(Object {
                    kind: Kind::Blob,
                    data,
                })
            };
            return Ok(match view {
                View::Yours => head.filter(|_| there),
                View::Agent(Entry::File { mode }) => {
                    let data = File::open(tree_file(self.dir, path)).and_then(read_at_most)?;
                    Some((git_mode(*mode), blob(data)?))
                }
                View::Agent(Entry::Symlink { target }) => Some((SYMLINK, blob(target.clone())?)),
                _ => None,
            });
        }
        // A tree holds only a submodule's commit, so `verdict` skips what
        // the agent did beneath its directory.
        if !root && matches!(head, Some((GITLINK, _))) && !matches!(view, View::Absent) {
            return Ok(head);
        }
        if !root && ignore.is_ignored_below(path, true) {
            return Ok(head);
        }
        let mut entries: BTreeMap<Vec<u8>, Option<(u32, Id)>> = BTreeMap::new();
        if let Some((TREE, tree)) = head {
            for entry in self.entries(path, &tree)?.iter() {
                entries.insert(entry.name.clone(), Some((entry.mode, entry.id)));
            }
        }
        let start = path.len() + usize::from(!root);
        for other in self.recorded_beneath(path) {
            let name = other[start..].split(|&b| b == b'/').next();
            entries
                .entry(name.unwrap_or_default().to_vec())
                .or_insert(None);
        }
        let mut tree = Vec::new();
        for (name, head) in entries {
            let mut inner = path.to_vec();
            join(&mut inner, &name);
            let left = self.left_at(host, ignore, &inner, within, head, removed, keep)?;
            if let Some((mode, id)) = left {
                tree.push(git::TreeEntry { mode, name, id });
            }
        }
        if tree.is_empty() {
            return Ok(None);
        }
        let tree = Object::tree(tree);
        if head == Some((TREE, tree.id())) {
            return Ok(head);
        }
        Ok(Some((TREE, keep(tree)?)))
    }
}

/// The bounds of the paths beneath `path`, or beneath the root when `path`
/// is empty. The paths beneath `a` sort after `a/` and before `a0`.
pub(super) fn below(path: &[u8]) -> (Bound<Vec<u8>>, Bound<Vec<u8>>) {
    match path.is_empty() {
        true => (Bound::Excluded(Vec::new()), Bound::Unbounded),
        false => (
            Bound::Excluded([path, b"/"].concat()),
            Bound::Excluded([path, b"0"].concat()),
        ),
    }
}

/// The objects that a walk of the agent's history has named, each once, so
/// that what it holds doesn't grow with how often a tree names one.
struct Named<'a> {
    yours: &'a Repository,
    /// The type that the first object to name each says it is.
    kinds: HashMap<Id, Kind>,
    /// How many of them your repository doesn't have.
    others: u64,
    /// The ones of those that the walk has yet to read.
    unread: Vec<(Id, Kind)>,
}

impl Named<'_> {
    /// Adds the object `id`, which another one names as a `kind`. The walk
    /// reads it unless it is yours, and refuses more than it could read.
    fn add(&mut self, id: Id, kind: Kind) -> Result<(), git::Error> {
        if let Some(&before) = self.kinds.get(&id) {
            return match before == kind {
                true => Ok(()),
                false => Err(git::Error::Corrupt(format!(
                    "the agent's history names object {id} as a {before}, and as a {kind}"
                ))),
            };
        }
        self.kinds.insert(id, kind);
        if let Some(yours) = self.yours.kind(&id)? {
            return check_kind(&id, kind, yours);
        }
        self.others += 1;
        if self.others > MAX_OTHERS {
            return Err(git::Error::Corrupt(
                "the objects take more than the limit in all to read".to_owned(),
            ));
        }
        self.unread.push((id, kind));
        Ok(())
    }
}

/// Fails unless `kind`, the type of the object `id`, is `named`, the type
/// that the object that names it says.
fn check_kind(id: &Id, named: Kind, kind: Kind) -> Result<(), git::Error> {
    match named == kind {
        true => Ok(()),
        false => Err(git::Error::Corrupt(format!(
            "the agent's history names object {id} as a {named}, but it is a {kind}"
        ))),
    }
}

/// The regular file or symlink at `path` beneath `dir`, reached with no
/// symlink on the way from `dir`, or `None` if there is neither there. A file
/// longer than `MAX_OBJECT` is refused, as `read_at_most` says.
pub(super) fn read_beneath(dir: &Path, path: &str) -> io::Result<Option<Content>> {
    let Some(dir) = open_dir(dir)? else {
        return Ok(None);
    };
    Ok(match look_in(&dir, path.as_bytes())? {
        Looked::Symlink(target) => Some(Content::Link(target)),
        Looked::File { file, .. } => Some(Content::File(read_at_most(file)?)),
        Looked::None | Looked::Dir | Looked::Special => None,
    })
}

/// What `file` holds, unless it is longer than `MAX_OBJECT`.
pub(super) fn read_at_most(file: File) -> io::Result<Vec<u8>> {
    read_within(file, MAX_OBJECT)
}

/// What `file` holds, unless it is longer than `limit`, which is refused
/// before it is read, since a sparse file can say it is any length.
pub(super) fn read_within(file: File, limit: usize) -> io::Result<Vec<u8>> {
    let larger = || io::Error::from(io::ErrorKind::FileTooLarge);
    let len = file.metadata()?.len();
    if len > limit as u64 {
        return Err(larger());
    }
    // A byte more, so that the read finds the end without growing it.
    let mut contents = Vec::with_capacity(len as usize + 1);
    // It may have grown since.
    file.take(limit as u64 + 1).read_to_end(&mut contents)?;
    if contents.len() > limit {
        return Err(larger());
    }
    Ok(contents)
}

/// Why a branch import failed, which keeps everything pending.
fn refused(why: impl fmt::Display) -> io::Error {
    io::Error::other(format!("{why}, so everything stays pending"))
}

/// Syncs the file or directory at `path`, if there is one.
fn sync_at(path: &Path) -> io::Result<()> {
    use io::ErrorKind::{NotADirectory, NotFound};
    match File::open(path) {
        Err(error) if matches!(error.kind(), NotFound | NotADirectory) => Ok(()),
        file => sync(&file?),
    }
}

fn read_failed(error: git::Error) -> io::Error {
    match error {
        git::Error::Io(error) => error,
        git::Error::Corrupt(why) => refused(printable(&why)),
    }
}

/// What was read, or why the agent's history can't be, as the first line of
/// `ap diff` says it.
pub(super) fn or_why<T>(read: Result<T, git::Error>) -> io::Result<Result<T, String>> {
    match read {
        Ok(read) => Ok(Ok(read)),
        Err(git::Error::Io(error)) => Err(error),
        Err(git::Error::Corrupt(why)) => Ok(Err(printable(&why))),
    }
}

/// `git` on your repository at `root`, with nothing from the environment
/// that would point it elsewhere, or translate what it prints, which `fsck`
/// reads.
fn your_git(root: &Path) -> Command {
    let mut command = Command::new("git");
    crate::unblock_signals(&mut command);
    for (name, _) in std::env::vars_os() {
        if name.as_bytes().starts_with(b"GIT_") {
            command.env_remove(name);
        }
    }
    command
        .env("LC_ALL", "C")
        .arg("--git-dir")
        .arg(root.join(".git"))
        .stdin(Stdio::null());
    command
}

/// What `command` printed, once it succeeded.
fn output(mut command: Command) -> io::Result<std::process::Output> {
    let output = match command.output() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(refused(
                "`ap apply` needs git on your host to import a branch, and there is none",
            ));
        }
        output => output?,
    };
    Ok(output)
}

fn failed_git(what: &str, output: &std::process::Output) -> io::Error {
    refused(git_failure(what, output))
}

/// What `git <what>` said when it failed.
fn git_failure(what: &str, output: &std::process::Output) -> String {
    let said = String::from_utf8_lossy(&output.stderr);
    format!("git {what} failed: {}", printable(said.trim_end()))
}

/// Writes `path` as an entry of `GIT_ALTERNATE_OBJECT_DIRECTORIES`, quoted
/// as git unquotes it, so a `:` in it doesn't split it.
fn alternate(path: &Path) -> std::ffi::OsString {
    let mut out = vec![b'"'];
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b'"' | b'\\' => out.extend([b'\\', byte]),
            0x20..0x7f => out.push(byte),
            _ => out.extend(format!("\\{byte:03o}").bytes()),
        }
    }
    out.push(b'"');
    OsStr::from_bytes(&out).to_owned()
}

/// The line of `ap diff` that says how many commits the branch would
/// carry, or why they can't be counted.
pub fn commits_line(agent: &str, run: &str, commits: &Result<usize, String>) -> String {
    match commits {
        Ok(1) => format!("branch ap/{agent}/{run} would carry 1 commit\n"),
        Ok(n) => format!("branch ap/{agent}/{run} would carry {n} commits\n"),
        Err(why) => format!("branch ap/{agent}/{run}: its commits can't be counted: {why}\n"),
    }
}

/// A branch import, checked and ready to move in.
pub struct Import<'a> {
    share: &'a Share<'a>,
    records: Records,
    branch: String,
    /// The commit the branch names, and the objects it brings, unless the
    /// agent's history is still where it started.
    head: Option<Id>,
    objects: Vec<Id>,
    applied: Applied,
    /// Where the objects wait until they move in.
    quarantine: Option<Quarantine>,
}

/// The quarantine directory, which goes once nothing needs it.
pub(super) struct Quarantine(pub(super) PathBuf);

impl Quarantine {
    /// An empty quarantine directory in `dir`, such as a share's pending
    /// directory, in place of any that an `ap` that stopped left there. It is
    /// made with the first thing put in it.
    pub(super) fn new(dir: &Path) -> io::Result<Quarantine> {
        let quarantine = Quarantine(dir.join(QUARANTINE));
        quarantine.remove()?;
        Ok(quarantine)
    }

    fn remove(&self) -> io::Result<()> {
        match store::remove_tree(&self.0) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

impl Drop for Quarantine {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

impl Share<'_> {
    /// The share's records, and the commit the agent's `HEAD` names, or why
    /// it can't be read, in a share whose root holds a `.git` directory.
    ///
    /// While the run is active, the agent can make, move, or pack a branch
    /// after the records are read, or between reading two files of its
    /// `.git`. Those then don't go together, and the tree alone can't say,
    /// where a stopped `ap apply` can leave an old one. Git changes its refs
    /// by a rename or a removal, which is in the records before the tree
    /// shows it. So what `HEAD` names is right once records read after it say
    /// nothing new of each file looked for.
    pub(super) fn read_with_head(&self) -> io::Result<(Records, Result<Option<Id>, String>)> {
        again(PATIENCE, || {
            let text = self.counted()?;
            let records = Records::read(&text).map_err(io::Error::other)?;
            let (head, looked) = Agent::new(self, &records).head();
            let head = or_why(head)?;
            // A rename at their end doesn't count if what it moved is
            // replaced before they are held against the tree. More follows
            // it by then, so it counts in the next read. Both reads start
            // with what the tree showed, but for such a rename, so the
            // greater of them holds all of it.
            let now = self.counted()?.max(self.counted()?);
            let since = match now.strip_prefix(text.as_slice()) {
                Some(since) => Records::read(since).map_err(io::Error::other)?,
                None => return Ok(Err(KEPT_CHANGING.to_owned())),
            };
            // A directory that was deleted and made again hides that what
            // it held is gone.
            let changed = |path: &String| {
                let path = path.as_bytes();
                let mut above = parents(path);
                !matches!(since.view(path), View::Yours)
                    || above.any(|dir| since.deleted.contains(dir))
            };
            if looked.iter().any(changed) {
                return Ok(Err(KEPT_CHANGING.to_owned()));
            }
            Ok(Ok((records, head)))
        })
    }

    /// How many commits the agent's branch would carry, in a share whose
    /// root holds a `.git` directory: the commits its `head` reaches that
    /// your repository doesn't have.
    pub(super) fn commits(&self, records: &Records, head: Option<Id>) -> Result<usize, git::Error> {
        match head {
            Some(head) => Agent::new(self, records).walk(head, &mut |_| Ok(())),
            None => Ok(0),
        }
    }

    /// What a branch import leaves out where the agent's `head` holds
    /// git-ignored files and submodules.
    pub(super) fn replacing(
        &self,
        records: &Records,
        ignore: &Gitignore,
        head: Option<Id>,
    ) -> Result<Replacing, git::Error> {
        let agent = Agent::new(self, records);
        let tree = match head {
            Some(head) => Some(agent.object(&head)?.commit()?.tree),
            None => None,
        };
        agent.replacing_in(ignore, tree)
    }

    /// The commit that the file `name` in the share's pending directory
    /// names in hex, if it names one.
    fn commit_in(&self, name: &str) -> io::Result<Option<Id>> {
        let text = match read_beneath(self.dir, name)? {
            Some(Content::File(text)) => text,
            _ => Vec::new(),
        };
        Ok(std::str::from_utf8(&text)
            .ok()
            .and_then(|text| Id::from_hex(text.trim_end())))
    }

    /// Checks a branch import of this share, `ap/<agent_name>/<run>`, while
    /// the run isn't active, and writes its objects to quarantine, where
    /// `git fsck` checks them. The files the agent didn't commit come as
    /// one last commit. Nothing of yours changes but what an `ap apply`
    /// killed before the share was a repository left, which goes before
    /// anything looks at yours. Nothing stays pending once it moves in.
    pub fn import<'a>(&'a self, agent_name: &str, run: &str) -> io::Result<Import<'a>> {
        let branch = &format!("ap/{agent_name}/{run}");
        let root = self.root;
        let mut check = your_git(root);
        check.args(["rev-parse", "--show-object-format"]);
        let format = output(check)?;
        if !format.status.success() {
            return Err(failed_git("rev-parse", &format));
        }
        let format = String::from_utf8_lossy(&format.stdout).trim().to_owned();
        if format != "sha1" {
            return Err(refused(format!(
                "the repository's object format is {format}, and `ap apply` imports a branch only into a SHA-1 repository"
            )));
        }
        let records = self.read()?;
        self.remove_temps().map_err(refused)?;
        let host = Host::new(root)?;
        let ignore = records.gitignore(root)?;
        // After a power loss, the next `ap apply` makes the branch from the
        // agent's files again, so they are on disk before the branch is.
        self.sync_copies(&records, &ignore)?;
        let mut agent = Agent::new(self, &records);
        let head = agent.head().0.map_err(read_failed)?;
        // The agent's history, checked as it is walked, then the files it
        // didn't commit, as one last commit on it.
        let quarantine = Quarantine::new(self.dir)?;
        let held = Repository::at(&quarantine.0);
        let mut objects = Vec::new();
        // The root tree of each commit that would move in.
        let mut roots = BTreeSet::new();
        let mut write = |object: &Object| {
            no_vfat_git(&host, object)?;
            if object.kind == Kind::Commit {
                roots.insert(object.commit()?.tree);
            }
            objects.push(held.write(object)?);
            Ok(())
        };
        let mut tree = None;
        if let Some(head) = head {
            agent.walk(head, &mut write).map_err(read_failed)?;
            // As `ap diff` does, the rest reads within a total of its own.
            agent.written = agent.written.with_total(MAX_OBJECTS);
            tree = Some(
                agent
                    .object(&head)
                    .and_then(|commit| commit.commit())
                    .map_err(read_failed)?
                    .tree,
            );
        }
        agent.replacing = agent.replacing_in(&ignore, tree).map_err(read_failed)?;
        let mut applied = Applied {
            text: Vec::new(),
            ignored: 0,
            pending: 0,
        };
        // What the agent left differs from its `HEAD` only where it wrote,
        // and where that hides your files, as `changed` reads them. A
        // directory it made or deleted is no file, unless a git-ignored
        // file its `HEAD` holds stays there, as `ap diff` counts it.
        let Changed {
            mut paths, closed, ..
        } = changed(&records, &Records::default(), &host)?;
        paths.extend(agent.replacing.stays(&records));
        for path in paths {
            match verdict(
                &records,
                &host,
                &ignore,
                Landing::Branch(&agent.replacing),
                self.dir,
                &path,
                closed.get(&path).copied(),
            )? {
                Verdict::History | Verdict::Landed => {}
                Verdict::Ignored => applied.ignored += 1,
                Verdict::Skipped { why, .. } => line(&mut applied.text, "skipped", &path, &why),
                Verdict::Change => {}
            }
        }
        // `left` reads what `replacing_in` read again, and has the same
        // limit to itself.
        agent.read.set((0, 0));
        let mut keep = |object: Object| {
            let id = object.id();
            if !agent.yours.contains(&id)? && !held.contains(&id)? {
                write(&object)?;
            }
            Ok(id)
        };
        let left = (agent.left(&host, &ignore, tree, &mut keep)).map_err(read_failed)?;
        let empty = Object::tree(Vec::new()).id();
        let mut last = None;
        if tree.unwrap_or(empty) != left {
            let time = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let time = i64::try_from(time.as_secs()).unwrap_or(i64::MAX);
            let message = format!("Uncommitted changes from {agent_name}/{run}\n");
            let parents: Vec<Id> = head.into_iter().collect();
            let commit = Object::new_commit(left, &parents, IDENTITY, time, &message);
            last = Some(keep(commit).map_err(read_failed)?);
        }
        let mut import = Import {
            share: self,
            records: Records::default(),
            branch: branch.to_owned(),
            head: None,
            objects: Vec::new(),
            applied,
            quarantine: None,
        };
        let start = self.commit_in(HEAD)?;
        if let Some(tip) = last.or(head.filter(|&head| Some(head) != start)) {
            let name = format!("refs/heads/{branch}");
            match agent.yours.find_ref(&name).map_err(read_failed)? {
                // An `ap apply` that was stopped wrote it, and nothing more
                // moves in.
                Some(Target::Object(id)) if Some(id) == self.commit_in(BRANCH)? => {}
                Some(_) => return Err(refused(format!("the branch {branch} already exists"))),
                None => {
                    if !objects.is_empty() {
                        fsck(root, &quarantine.0, tip, &agent.yours)?;
                    }
                    no_second_git(&host, roots, &held, &agent).map_err(read_failed)?;
                    import.head = Some(tip);
                    import.objects = objects;
                    import.quarantine = Some(quarantine);
                }
            }
        }
        drop(agent);
        import.records = records;
        Ok(import)
    }
}

/// Fails if `object` is a tree that holds a name that vfat can open as
/// `.git`, and your repository is on vfat. `git fsck` knows only the names
/// that NTFS and HFS+ take for it. A name that you have too is refused,
/// because a checkout can make it anew. `git fsck` hasn't checked the names
/// yet, so none of them is taken for a path, and one too long for any path,
/// which no checkout can open, isn't read or printed.
fn no_vfat_git(host: &Host, object: &Object) -> Result<(), git::Error> {
    if object.kind != Kind::Tree || !host.on_vfat(b"") {
        return Ok(());
    }
    for entry in object.entries()? {
        if entry.name.len() < PATH_MAX && vfat_name(&entry.name) == Some(".git") {
            let why = "which vfat can open as `.git`";
            return Err(holds_git(&object.id(), &entry.name, why));
        }
    }
    Ok(())
}

/// Fails if a commit whose root tree is one of `roots` holds a second name of
/// your `.git`, such as `GIT~2` on vfat, in any directory where you have one.
/// A tree that isn't in the quarantine `held` is yours already, maybe as
/// another directory of a commit of yours. `git fsck` has checked the names,
/// and one too long for any path opens nothing.
fn no_second_git(
    host: &Host,
    roots: BTreeSet<Id>,
    held: &Repository,
    agent: &Agent,
) -> Result<(), git::Error> {
    // Your directories left to look in, each with the trees that a checkout
    // would write there.
    let mut dirs: Vec<(Vec<u8>, BTreeSet<Id>)> = vec![(Vec::new(), roots)];
    while let Some((path, trees)) = dirs.pop() {
        let at = |name: &[u8]| {
            let mut inner = path.clone();
            join(&mut inner, name);
            inner
        };
        let yours = at(b".git");
        let git = opened(host.stat(&yours))?.is_some();
        // The trees share most of their names, so each is looked up once,
        // unless there are too many to hold.
        let (mut looked_up, mut bytes) = (HashSet::new(), 0);
        // The place in `dirs` of each name that opens a directory of yours,
        // and of each such directory. Your filesystem can take many names for
        // one, such as `SUB` and `sub`, and each is looked in once.
        let mut names: HashMap<_, usize> = HashMap::new();
        let mut numbers: HashMap<_, usize> = HashMap::new();
        for id in trees {
            let entries = match held.object(&id)? {
                Some(tree) => tree.entries()?,
                None => agent.object(&id)?.entries()?,
            };
            for entry in entries {
                let is_dir = entry.mode == TREE;
                let name = (entry.name, is_dir);
                if !git && !is_dir || name.0.len() >= PATH_MAX || looked_up.contains(&name) {
                    continue;
                }
                if let Some(&index) = names.get(&name) {
                    dirs[index].1.insert(entry.id);
                    continue;
                }
                let inner = at(&name.0);
                if git && opened(host.opens_git(&inner).map(Some))? == Some(true) {
                    let mut quoted = Vec::new();
                    quote(&mut quoted, b"", &yours);
                    let yours = String::from_utf8_lossy(&quoted);
                    let why = format!("which is a second name of your `{yours}`");
                    return Err(holds_git(&id, &name.0, &why));
                }
                let number = |path: &[u8]| {
                    opened(host.stat(path)).map(|stat| stat.map(|stat| (stat.dev(), stat.ino())))
                };
                // `dir` stays open while the numbers are compared, as in
                // [`Host::opens_git`].
                let dir = match is_dir {
                    true => opened(host.dir(&inner, DIR_SEARCH))?,
                    false => None,
                };
                let found = match dir {
                    Some(_) => number(&inner)?,
                    None => None,
                };
                let Some(found) = found else {
                    if looked_up.len() >= MAX_PATHS || bytes >= MAX_READ {
                        looked_up.clear();
                        bytes = 0;
                    }
                    bytes += name.0.len();
                    looked_up.insert(name);
                    continue;
                };
                let index = match numbers.get(&found) {
                    Some(&index) if number(&dirs[index].0)? == Some(found) => index,
                    _ => {
                        dirs.push((inner, BTreeSet::new()));
                        dirs.len() - 1
                    }
                };
                dirs[index].1.insert(entry.id);
                numbers.insert(found, index);
                names.insert(name, index);
            }
        }
    }
    Ok(())
}

/// What `looked` found. A name that your filesystem doesn't take opens
/// nothing, and git writes nothing in a directory that you can't search.
fn opened<T>(looked: io::Result<Option<T>>) -> io::Result<Option<T>> {
    // What filesystems say of a name that they don't take, such as one that
    // isn't UTF-8. On Linux, exFAT says `EOVERFLOW`.
    const NO_NAME: [i32; 3] = [libc::EINVAL, libc::EILSEQ, libc::EOVERFLOW];
    match looked {
        Err(error) if error.raw_os_error().is_some_and(|e| NO_NAME.contains(&e)) => Ok(None),
        looked => Ok(allowed(looked)?.flatten()),
    }
}

/// Why no branch with `tree` in it lands: the entry `name`, and what it is.
fn holds_git(tree: &Id, name: &[u8], why: &str) -> git::Error {
    let mut quoted = Vec::new();
    quote(&mut quoted, b"", name);
    git::Error::Corrupt(format!(
        "the branch's tree {tree} holds {}, {why}",
        String::from_utf8_lossy(&quoted)
    ))
}

/// Runs `git fsck --strict` on the objects in `quarantine`, against your
/// repository at `root`, from `head`. With `--no-full`, it checks only
/// those objects, and stops at yours. It reports a loose one of yours that
/// they name as missing, because it doesn't look for loose objects in an
/// alternate. The walk already found each object they name, so a missing
/// object that you have is no failure. Git gets each directory of your
/// objects, because it follows alternates one fewer from the quarantine than
/// from your repository.
fn fsck(root: &Path, quarantine: &Path, head: Id, yours: &Repository) -> io::Result<()> {
    let mut fsck = your_git(root);
    let dirs: Vec<_> = yours.object_dirs().map(alternate).collect();
    fsck.args(["fsck", "--strict", "--no-full", "--no-dangling"])
        .args(["--no-reflogs", "--no-progress"])
        .arg(head.to_string())
        .env("GIT_OBJECT_DIRECTORY", quarantine.join("objects"))
        .env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            dirs.join(OsStr::new(":")),
        );
    let output = output(fsck)?;
    let yours_missing = |line: &str| {
        let words: Vec<&str> = line.split(' ').collect();
        matches!(words[..], ["missing", _, hex] if Id::from_hex(hex)
            .is_some_and(|id| yours.contains(&id).unwrap_or(false)))
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let passed = match output.status.code() {
        Some(0) => true,
        // Only missing objects, each of which it names on standard output. An
        // error in an object gives another status. Standard error may hold
        // its warnings, and what it says of an alternate of yours.
        Some(2) => !stdout.is_empty() && stdout.lines().all(yours_missing),
        _ => false,
    };
    if passed {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let said = (said.lines().chain(stdout.lines()))
        .filter(|line| !yours_missing(line))
        .map(printable)
        .collect::<Vec<_>>()
        .join("\n");
    Err(io::Error::other(format!(
        "git fsck --strict refused the agent's objects, so everything stays pending:\n{said}"
    )))
}

/// Moves the agent's objects and each branch into your repositories, and
/// then keeps nothing of their shares pending. If a branch can't be
/// written, the ones written before it go again, so everything stays
/// pending. One that an earlier `ap apply` wrote stays. Returns what each
/// import skipped, or which one failed, and why.
pub fn land(imports: Vec<Import<'_>>) -> Result<Vec<Applied>, (usize, io::Error)> {
    for (at, import) in imports.iter().enumerate() {
        import.move_objects().map_err(|error| (at, error))?;
    }
    for (at, import) in imports.iter().enumerate() {
        if let Err(mut why) = import.write_ref() {
            for written in &imports[..at] {
                if let Err(cause) = written.remove_ref() {
                    why.push_str(&format!(
                        ", and the branch {} stays in {}, because git update-ref couldn't remove it: {cause}",
                        written.branch,
                        written.share.root.display()
                    ));
                }
            }
            return Err((at, refused(why)));
        }
    }
    let mut applied = Vec::new();
    for (at, import) in imports.into_iter().enumerate() {
        let share = import.share;
        import.sync_ref().map_err(|error| (at, error))?;
        let landed = share.landed().map_err(|error| (at, error))?;
        (share.keep(&import.records, &landed.bases, &BTreeMap::new(), &[]))
            .map_err(|error| (at, error))?;
        applied.push(import.applied);
    }
    Ok(applied)
}

impl Import<'_> {
    /// Moves the agent's objects into your repository as one pack, where
    /// nothing names them until the branch does. A commit there without its
    /// tree would keep the next walk from ever reading that tree.
    fn move_objects(&self) -> io::Result<()> {
        let Some(quarantine) = &self.quarantine else {
            return Ok(());
        };
        let packs = self.share.root.join(".git").join("objects").join("pack");
        if !self.objects.is_empty() {
            self.pack(quarantine, &packs)?;
        }
        // An `ap apply` that was stopped may have moved them, and not synced
        // their names.
        (packs.ancestors().take(2)).try_for_each(sync_at)
    }

    /// Writes the objects in `quarantine` as a pack in `packs`. Git syncs it,
    /// and puts its index in place last, so `packs` has all of them or none,
    /// whatever stops this. Git looks for deltas, because a later `git gc`
    /// looks for none within a pack. It looks for none in large files, which
    /// could take minutes and gigabytes.
    fn pack(&self, quarantine: &Quarantine, packs: &Path) -> io::Result<()> {
        let names = quarantine.0.join("names");
        let lines: String = self.objects.iter().map(|id| format!("{id}\n")).collect();
        fs::write(&names, lines)?;
        let mut pack = your_git(self.share.root);
        pack.args(["-c", "core.fsync=pack,pack-metadata"])
            .args(["-c", "core.fsyncMethod=fsync"])
            .args(["-c", "core.bigFileThreshold=16m"])
            .args(["-c", "pack.packSizeLimit=0"])
            .args(["pack-objects", "--index-version=2"])
            .args(["--window=10", "--window-memory=64m"])
            .arg(packs.join("pack"))
            .env(
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                alternate(&quarantine.0.join("objects")),
            )
            .stdin(File::open(&names)?);
        let packed = output(pack)?;
        match packed.status.success() {
            true => Ok(()),
            false => Err(failed_git("pack-objects", &packed)),
        }
    }

    /// Syncs the branch, as an older git can't, and each directory where git
    /// may have written it, for this `ap apply` or one that was stopped, so
    /// that a crash can't undo it.
    fn sync_ref(&self) -> io::Result<()> {
        let git = self.share.root.join(".git");
        let branch = git.join("refs").join("heads").join(&self.branch);
        (branch.ancestors())
            .take_while(|path| *path != git)
            .try_for_each(sync_at)?;
        sync_at(&git.join("reftable"))
    }

    /// Makes the branch, which mustn't exist, or says why it couldn't. It
    /// notes the commit first, so the next `ap apply` knows the branch. Git
    /// syncs a ref only when it is told to.
    fn write_ref(&self) -> Result<(), String> {
        let Some(head) = self.head else {
            return Ok(());
        };
        (self.share.replace(BRANCH, format!("{head}\n").as_bytes()))
            .map_err(|error| error.to_string())?;
        let mut update = your_git(self.share.root);
        update
            .args(["-c", "core.fsync=reference"])
            .args(["update-ref", "-m", "ap apply"])
            .arg(format!("refs/heads/{}", self.branch))
            .arg(head.to_string())
            .arg("");
        let updated = update.output().map_err(|error| error.to_string())?;
        match updated.status.success() {
            true => Ok(()),
            false => Err(git_failure("update-ref", &updated)),
        }
    }

    /// Removes the branch this made, if it still names what this made it
    /// name, or says why it couldn't.
    fn remove_ref(&self) -> Result<(), String> {
        let Some(head) = self.head else {
            return Ok(());
        };
        let mut update = your_git(self.share.root);
        update
            .args(["update-ref", "-d"])
            .arg(format!("refs/heads/{}", self.branch))
            .arg(head.to_string());
        let updated = update.output().map_err(|error| error.to_string())?;
        match updated.status.success() {
            true => Ok(()),
            false => Err(printable(
                String::from_utf8_lossy(&updated.stderr).trim_end(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn your_git_ends_by_a_signal_that_its_starter_blocks() {
        crate::assert_ends_by_a_signal(your_git(Path::new("/nonexistent")));
    }

    /// `d` and 40 directories below it, then 2, 4, 8, and 16 branching
    /// directories, and 16 files.
    const DEEP_ABOVE: usize = 1 + 40;
    const DEEP_PATHS: usize = DEEP_ABOVE + 30 + 16;

    /// Walks a tree `d` of 40 chained trees above 4 that each name the one
    /// below twice, through `replacing_in` and `left`, with `record` and
    /// `ignore`. Returns `(paths_read, records_looked_up)`.
    fn walk_deep_head(record: &str, ignore: &Gitignore) -> (usize, usize) {
        let records = Records::read(record.as_bytes()).unwrap();
        let nowhere = Path::new("/nonexistent");
        let share = Share {
            root: nowhere,
            dir: nowhere,
        };
        let mut agent = Agent::new(&share, &records);
        let tree = |names: &[&str], mode, id| {
            let entries = names.iter().map(|name| git::TreeEntry {
                mode,
                name: name.as_bytes().to_vec(),
                id,
            });
            let entries: Vec<_> = entries.collect();
            let id = Object::tree(entries.clone()).id();
            agent.trees.borrow_mut().insert(id, entries.into());
            id
        };
        let file = Object::tree(Vec::new()).id();
        let mut head = tree(&["f"], 0o100644, file);
        for depth in 0..44 {
            let names: &[&str] = if depth < 4 { &["a", "b"] } else { &["a"] };
            head = tree(names, TREE, head);
        }
        head = tree(&["d"], TREE, head);
        let host = Host::default();

        agent.replacing = agent.replacing_in(ignore, Some(head)).unwrap();
        (agent.left(&host, ignore, Some(head), &mut |object| Ok(object.id()))).unwrap();

        (agent.read.get().0, records.looked_up.get())
    }

    /// From #819: the agent's `HEAD` holds `d`, a chain of 40 trees above 4
    /// that each name the one below twice. The agent deleted `d/a/.../a`,
    /// the directory 40 below `d`, or made its own in its place. Each walk
    /// of that `HEAD` reads every path beneath it, and looks up each
    /// once with `view_under`, or not at all beneath a deleted directory. So
    /// a path costs time in its length, not its depth squared.
    #[test]
    fn a_walk_of_the_agent_s_head_looks_up_each_path_once() {
        let deep = format!("d{}", "/a".repeat(40));
        for (record, looked_up) in [
            (format!("DELETE \"{deep}\"\n"), DEEP_ABOVE),
            (format!("DIR \"{deep}\" 755 opaque\n"), DEEP_PATHS),
        ] {
            let ignore = Gitignore::default();
            let (read, lookups) = walk_deep_head(&record, &ignore);

            assert_eq!(read, 2 * DEEP_PATHS, "{record}");
            assert_eq!(lookups, 2 * looked_up, "{record}");
        }
    }

    /// From #820: the agent's `HEAD` holds `d`, a chain of 40 trees above 4
    /// that each name the one below twice. Your `.gitignore` has patterns that
    /// match none of those paths. Each walk of `HEAD` matches each path it
    /// visits against the gitignore once with `is_ignored_below`, and not once
    /// for each of its parents.
    #[test]
    fn a_walk_of_the_agent_s_head_matches_each_path_against_gitignore_once() {
        for (record, read, matched) in [
            ("DELETE \"d\"\n", 2 * DEEP_PATHS, 2 * DEEP_PATHS),
            (
                "DELETE \"d\"\nSYMLINK \"d\" \"target\"\n",
                DEEP_PATHS + 1,
                DEEP_PATHS + 1,
            ),
            (
                "DELETE \"d\"\nDIR \"d\" 755\n",
                2 * DEEP_PATHS,
                2 * DEEP_PATHS,
            ),
        ] {
            let mut ignore = Gitignore::default();
            ignore.add(Path::new(""), b"*.tmp\n/build/\n**/cache/**\n");
            let (paths_read, _) = walk_deep_head(record, &ignore);

            assert_eq!(paths_read, read, "{record}");
            assert_eq!(ignore.matched(), matched, "{record}");
        }
    }

    /// From #1844: the walk of the agent's history holds the name of no more
    /// objects than it could read within 64 GiB, and says so at the next
    /// one. One named again counts once.
    // spec(SHARE): | All the objects read to walk the history of `HEAD`, and then all those read for its tree | 64 GiB for each of the two |
    // spec(SHARE): Each object, with its delta, counts as at least 16 KiB.
    #[test]
    fn a_history_that_names_more_objects_than_the_limit_holds_is_refused() {
        let yours = Repository::at("/nonexistent");
        let mut named = Named {
            yours: &yours,
            kinds: HashMap::new(),
            others: (64 << 30) / (16 << 10) - 1,
            unread: Vec::new(),
        };
        let id = |byte| Id([byte; 20]);

        named.add(id(1), Kind::Blob).unwrap();
        named.add(id(1), Kind::Blob).unwrap();
        let refused = named.add(id(2), Kind::Blob).unwrap_err();

        assert_eq!(named.unread, [(id(1), Kind::Blob)]);
        let why = "the objects take more than the limit in all to read";
        assert_eq!(refused.to_string(), why);
    }
}
