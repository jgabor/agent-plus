//! The repositories from `REPO` in the home that `PERSIST home` keeps, from
//! SPEC.md's `REPO` section.
//!
//! The home is an overlay's upper layer, so it holds what the agent changed
//! of a repository, over the layer of the commit that the agent was built
//! at. A rebuild can put another commit's layer under it, and two commits'
//! files must never mix. So before a run shows a repository from another
//! layer than the last run did, `settle` compares the agent's copy with the
//! last layer. A copy with no work in it leaves the home, so the run starts
//! from the new layer. Any other takes what it still needs of the last
//! layer into the home, as an opaque directory, which shows nothing of any
//! layer. The store's [`Repositories`] says which layer that was.
//!
//! Like `ap diff`, this runs no git, follows no symlink of the agent's, and
//! reads no file of the agent's past [`MAX_OBJECT`].

use std::collections::HashMap;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::time::SystemTime;

use git::{IndexEntry, Repository};
use guest::agent::HOME;
use guest::share::UPPER;
use store::{Layers, Repositories};

use super::branch::{MAX_OBJECT, MAX_OBJECTS, Quarantine, below, read_at_most};
use super::*;

/// The attribute that makes an upper directory hide the lower ones.
const OPAQUE: &[u8] = b"trusted.overlay.opaque";

/// Makes the home that the store at `root` keeps for `agent` ready for a run
/// that shows each repository of `shown`, a guest path, from the layer with
/// its digest. The caller holds the home, with no run active in it, and
/// holds the store's layers. If this is killed, each repository is whole, as
/// it was or as it becomes, and the next call does the rest.
pub fn settle(root: &Path, agent: &str, mut shown: BTreeMap<String, String>) -> io::Result<()> {
    shown.retain(|path, _| beneath(path.as_bytes(), HOME.as_bytes()));
    let state = store::state(root, agent);
    let mut kept = Repositories::read(&state)?;
    if kept.shown == shown {
        return Ok(());
    }
    let home = crate::store::home(root, agent)?;
    let records = read_upper(&records::read(&home)?).map_err(io::Error::other)?;
    let paths: BTreeSet<&String> = kept.shown.keys().chain(shown.keys()).collect();
    for path in paths {
        let last = kept.shown.get(path);
        if last == shown.get(path) {
            continue;
        }
        let upper = [UPPER.as_bytes(), &path.as_bytes()[HOME.len()..]].concat();
        let above =
            parents(&upper).fold(Above::Open, |above, dir| records.view_under(above, dir).1);
        // Any other copy shows nothing of a layer already, and with no entry
        // it shows the layer alone.
        let (View::Agent(_), Above::Open) = records.view_under(above, &upper) else {
            continue;
        };
        let layer = match last {
            Some(digest) => Some(Layer::open(root, digest, path)?),
            None => None,
        };
        let copy = Copy {
            state: &state,
            home: &home,
            records: &records,
            path: upper,
            layer,
        };
        copy.settle()?;
        step()?;
    }
    let last = std::mem::replace(&mut kept.shown, shown);
    kept.left.extend(last.into_values());
    kept.left
        .retain(|digest| !kept.shown.values().any(|shown| shown == digest));
    kept.write(&state)?;
    step()
}

/// Reads `text`, the records of a home. An overlay's upper layer says with
/// an attribute that a directory is opaque, and with a device numbered 0 0,
/// a whiteout, that a path is deleted. A `DELETE` removes only what the
/// upper layer had there, so what is beneath shows again.
fn read_upper(text: &[u8]) -> Result<Records, String> {
    let mut read = Records::default();
    for line in text.split_inclusive(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        read_upper_line(&mut read, line)
            .ok_or_else(|| format!("bad record {:?}", String::from_utf8_lossy(line)))?;
    }
    Ok(read)
}

fn read_upper_line(read: &mut Records, line: &[u8]) -> Option<()> {
    let mut words = Words::new(line);
    let word = words.bare()?;
    let path = words.quoted()?;
    match word {
        b"XATTR" => {
            let name = words.quoted()?;
            // `none` isn't quoted, and removes it.
            let value = words.quoted();
            if let Some(Entry::Dir { opaque, .. }) = read.entries.get_mut(&path)
                && name == OPAQUE
            {
                *opaque = value.as_deref() == Some(b"y");
            }
        }
        b"DELETE" => {
            let gone: Vec<_> = (read.entries.range(below(&path)))
                .map(|(path, _)| path.clone())
                .collect();
            for path in gone.iter().chain([&path]) {
                read.entries.remove(path);
            }
        }
        _ => {
            let was_opaque = matches!(
                read.entries.get(&path),
                Some(Entry::Dir { opaque: true, .. })
            );
            read.read_line(line)?;
            match read.entries.get_mut(&path) {
                Some(Entry::Dir { opaque, .. }) => *opaque = was_opaque,
                Some(entry @ Entry::Special { .. }) if word == b"CHAR" => {
                    words.bare()?;
                    if (words.bare()?, words.bare()?) == (b"0", b"0") {
                        *entry = Entry::Deleted;
                    }
                }
                _ => {}
            }
        }
    }
    Some(())
}

/// The layer that a repository was last shown from.
struct Layer {
    image: File,
    /// The repository's path in it.
    path: Vec<u8>,
    /// What it holds beneath that, by path.
    held: BTreeMap<Vec<u8>, Held>,
}

/// What a layer holds at a path.
enum Held {
    Dir,
    File { mode: u16, size: u32 },
    Symlink { target: Vec<u8> },
}

impl Layer {
    /// The layer with this digest, with the repository at the guest path
    /// `path`.
    fn open(root: &Path, digest: &str, path: &str) -> io::Result<Layer> {
        let mut layer = Layer {
            image: Layers::new(root).open(digest)?,
            path: path.as_bytes().to_vec(),
            held: BTreeMap::new(),
        };
        erofs::walk(&mut &layer.image, &layer.path, &mut |path, entry| {
            let held = match entry {
                erofs::Entry::Dir { .. } => Held::Dir,
                erofs::Entry::File { mode, size, .. } => Held::File { mode, size },
                erofs::Entry::Symlink { target } => Held::Symlink { target },
            };
            layer.held.insert(path.to_vec(), held);
            Ok(true)
        })?;
        layer.held.remove(&b""[..]);
        Ok(layer)
    }

    /// The path in the image of `path`, which is beneath the repository.
    fn at(&self, path: &[u8]) -> Vec<u8> {
        let mut at = self.path.clone();
        join(&mut at, path);
        at
    }
}

/// What the agent sees at a path beneath a repository.
#[derive(Clone, Copy)]
enum Seen<'a> {
    Agent(&'a Entry),
    Layer(&'a Held),
}

/// The agent's copy of a repository, which shows the layer beneath it.
struct Copy<'a> {
    /// The directory of the agent's persisted state, and of its home.
    state: &'a Path,
    home: &'a Path,
    records: &'a Records,
    /// The repository's path in the home's records and tree.
    path: Vec<u8>,
    /// `None` if the last run showed no repository here, so the agent made
    /// the directory itself.
    layer: Option<Layer>,
}

impl Copy<'_> {
    /// Removes the copy, or moves the layer's part of it into the home.
    fn settle(&self) -> io::Result<()> {
        let seen = self.seen();
        let work = match &self.layer {
            Some(layer) => match self.has_work(layer, &seen) {
                // What can't be read could be work.
                Err(git::Error::Corrupt(_)) => true,
                Err(git::Error::Io(error)) if error.kind() == io::ErrorKind::FileTooLarge => true,
                Err(git::Error::Io(error)) => return Err(error),
                Ok(work) => work,
            },
            None => !seen.is_empty(),
        };
        match work {
            true => self.keep(&seen),
            false => records::forget(self.home, &[&self.path]),
        }
    }

    /// Each path beneath the repository where the agent sees something.
    fn seen(&self) -> BTreeMap<&[u8], Seen<'_>> {
        let held = self.layer.as_ref().map(|layer| &layer.held);
        let written = (self.records.entries.range(below(&self.path)))
            .map(|(path, _)| &path[self.path.len() + 1..]);
        let paths: BTreeSet<&[u8]> = (held.into_iter().flatten())
            .map(|(path, _)| path.as_slice())
            .chain(written)
            .collect();
        let mut seen = BTreeMap::new();
        // Each directory comes before what is in it.
        let root = self.records.view_under(Above::Open, &self.path).1;
        let mut within: HashMap<&[u8], Above> = HashMap::new();
        for path in paths {
            let dir = path.iter().rposition(|&byte| byte == b'/');
            let above = dir.and_then(|end| within.get(&path[..end]));
            let above = above.copied().unwrap_or(root);
            let (view, above) = self.records.view_under(above, &self.at(path));
            within.insert(path, above);
            let entry = match view {
                View::Agent(entry) => Some(Seen::Agent(entry)),
                View::Yours => held.and_then(|held| held.get(path)).map(Seen::Layer),
                View::Absent => None,
            };
            if let Some(entry) = entry {
                seen.insert(path, entry);
            }
        }
        seen
    }

    /// The path in the home of `path`, which is beneath the repository.
    fn at(&self, path: &[u8]) -> Vec<u8> {
        let mut at = self.path.clone();
        join(&mut at, path);
        at
    }

    /// Where the home's tree has `path`, which is beneath the repository.
    fn tree(&self, path: &[u8]) -> PathBuf {
        self.home.join("tree").join(bytes_path(&self.at(path)))
    }

    /// Whether the agent left work, by SPEC.md's `REPO`.
    fn has_work(&self, layer: &Layer, seen: &BTreeMap<&[u8], Seen>) -> Result<bool, git::Error> {
        Ok(self.has_git_work(layer, seen)? || self.has_changed_files(layer, seen)?)
    }

    /// Whether `HEAD` moved, the index changed, or there is a new branch,
    /// tag, stash, or commit.
    fn has_git_work(
        &self,
        layer: &Layer,
        seen: &BTreeMap<&[u8], Seen>,
    ) -> Result<bool, git::Error> {
        match seen.get(&b".git"[..]) {
            Some(Seen::Layer(_)) => return Ok(false),
            Some(Seen::Agent(Entry::Dir { .. })) => {}
            _ => return Ok(true),
        }
        let scratch = Quarantine::new(self.state)?;
        let (ours, base) = (scratch.0.join("agent"), scratch.0.join("layer"));
        self.copy_refs(layer, seen.iter().map(|(path, seen)| (*path, *seen)), &ours)?;
        let held = layer.held.iter();
        let held = held.map(|(path, held)| (path.as_slice(), Seen::Layer(held)));
        self.copy_refs(layer, held, &base)?;
        let open = |dir: &Path| Repository::at(dir).with_limit(MAX_OBJECT);
        let (ours, base) = (open(&ours).with_total(MAX_OBJECTS), open(&base));
        let head = |repository: &Repository| -> Result<_, git::Error> {
            Ok((repository.find_ref("HEAD")?, repository.resolve("HEAD")?))
        };
        if head(&ours)? != head(&base)? {
            return Ok(true);
        }
        let had: BTreeMap<_, _> = base.refs()?.into_iter().collect();
        let new = |(name, target): &(String, git::Target)| {
            !name.starts_with("refs/remotes/") && had.get(name) != Some(target)
        };
        if ours.refs()?.iter().any(new) {
            return Ok(true);
        }

        const INDEX: &[u8] = b".git/index";
        let index = |seen: Option<Seen>| -> Result<Option<Vec<IndexEntry>>, git::Error> {
            let index = seen.map(|seen| git::index(&self.contents(layer, INDEX, seen)?));
            index.transpose()
        };
        let theirs = seen.get(INDEX).copied();
        if !matches!(theirs, Some(Seen::Layer(_)))
            && index(theirs)? != index(layer.held.get(INDEX).map(Seen::Layer))?
        {
            return Ok(true);
        }

        // The tree holds an empty file for a pack that the agent removed, so
        // only the files that the agent sees are linked, and none is copied.
        for (path, seen) in seen {
            let Some(name) = path.strip_prefix(b".git/") else {
                continue;
            };
            match seen {
                Seen::Agent(Entry::File { .. }) if beneath(name, b"objects") => {
                    let to = scratch.0.join("agent").join(bytes_path(name));
                    fs::create_dir_all(to.parent().expect("it is beneath the scratch"))?;
                    fs::hard_link(self.tree(path), to)?;
                }
                _ => {}
            }
        }
        let mut commits = ours.commits()?;
        if !commits.is_empty() {
            // The agent's git may have packed the layer's commits again.
            let objects = &layer.at(b".git/objects");
            let to = scratch.0.join("layer/objects");
            erofs::walk(&mut &layer.image, objects, &mut |path, entry| {
                let to = to.join(bytes_path(path));
                match entry {
                    erofs::Entry::Dir { .. } => fs::create_dir_all(to)?,
                    erofs::Entry::File { content, .. } => {
                        io::copy(content, &mut File::create(to)?)?;
                    }
                    erofs::Entry::Symlink { .. } => {}
                }
                Ok(true)
            })?;
            for commit in base.commits()? {
                commits.remove(&commit);
            }
        }
        Ok(!commits.is_empty())
    }

    /// Copies the files of `.git` that say what its refs are to `to`, from
    /// the ones `found` gives.
    fn copy_refs<'s>(
        &self,
        layer: &Layer,
        found: impl Iterator<Item = (&'s [u8], Seen<'s>)>,
        to: &Path,
    ) -> Result<(), git::Error> {
        for (path, seen) in found {
            let Some(name) = path.strip_prefix(b".git/") else {
                continue;
            };
            let refs = matches!(name, b"HEAD" | b"packed-refs")
                || beneath(name, b"refs")
                || beneath(name, b"reftable");
            let special = matches!(seen, Seen::Agent(Entry::Special { .. }));
            if refs && !is_dir(seen) && !special {
                let to = to.join(bytes_path(name));
                fs::create_dir_all(to.parent().expect("it is beneath `to`"))?;
                fs::write(to, self.contents(layer, path, seen)?)?;
            }
        }
        Ok(())
    }

    /// Whether a file differs from the layer's, or is new and not one that
    /// git ignores.
    fn has_changed_files(
        &self,
        layer: &Layer,
        seen: &BTreeMap<&[u8], Seen>,
    ) -> Result<bool, git::Error> {
        for (path, held) in &layer.held {
            if in_git(path) {
                continue;
            }
            let same = match (held, seen.get(path.as_slice())) {
                (_, Some(Seen::Layer(_))) => true,
                (Held::Dir, Some(Seen::Agent(Entry::Dir { .. }))) => true,
                (
                    Held::Symlink { target },
                    Some(Seen::Agent(Entry::Symlink { target: theirs })),
                ) => target == theirs,
                (
                    Held::File { mode, size },
                    Some(Seen::Agent(entry @ Entry::File { mode: theirs })),
                ) => {
                    git_mode(u32::from(*mode)) == git_mode(*theirs)
                        && fs::symlink_metadata(self.tree(path))?.len() == u64::from(*size)
                        && self.contents(layer, path, Seen::Agent(entry))?
                            == self.contents(layer, path, Seen::Layer(held))?
                }
                _ => false,
            };
            if !same {
                return Ok(true);
            }
        }
        let new = (seen.iter()).filter(|(path, seen)| {
            let file = matches!(
                seen,
                Seen::Agent(Entry::File { .. } | Entry::Symlink { .. })
            );
            file && !in_git(path) && !layer.held.contains_key(**path)
        });
        let mut ignore = None;
        for (path, _) in new {
            let (ignore, dirs) = match &mut ignore {
                Some(ignore) => ignore,
                none => none.insert((self.gitignore(layer, seen)?, HashMap::new())),
            };
            let above = parents(path).any(|dir| {
                *(dirs.entry(dir)).or_insert_with(|| ignore.is_ignored_below(dir, true))
            });
            if !above && !ignore.is_ignored_below(path, false) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// What git ignores, from the repository's own files.
    fn gitignore(
        &self,
        layer: &Layer,
        seen: &BTreeMap<&[u8], Seen>,
    ) -> Result<Gitignore, git::Error> {
        const EXCLUDE: &[u8] = b".git/info/exclude";
        let mut ignore = Gitignore::default();
        let mut add = |dir: &[u8], path: &[u8], seen: Seen| -> Result<(), git::Error> {
            // Git follows no symlink here either.
            if matches!(
                seen,
                Seen::Layer(Held::File { .. }) | Seen::Agent(Entry::File { .. })
            ) {
                ignore.add(bytes_path(dir), &self.contents(layer, path, seen)?);
            }
            Ok(())
        };
        if let Some(seen) = seen.get(EXCLUDE) {
            add(b"", EXCLUDE, *seen)?;
        }
        let mut files: Vec<_> = (seen.iter())
            .map(|(path, seen)| (split(path), path, seen))
            .filter(|((_, name), path, _)| *name == b".gitignore" && !in_git(path))
            .collect();
        // A deeper file overrides one above it.
        files.sort_by_key(|(_, path, _)| parents(path).count());
        for ((dir, _), path, seen) in files {
            add(dir, path, *seen)?;
        }
        Ok(ignore)
    }

    /// What the file at `path`, which `seen` says is there, holds. Anything
    /// but a regular file is refused.
    fn contents(&self, layer: &Layer, path: &[u8], seen: Seen) -> Result<Vec<u8>, git::Error> {
        let refused = || git::Error::Corrupt(format!("{} isn't a file", path.escape_ascii()));
        match seen {
            Seen::Agent(Entry::File { .. }) => Ok(read_at_most(File::open(self.tree(path))?)?),
            Seen::Layer(Held::File { .. }) => {
                erofs::read_file(&mut &layer.image, &layer.at(path))?.ok_or_else(refused)
            }
            _ => Err(refused()),
        }
    }

    /// Moves what the agent still sees of the layer into the home, and makes
    /// the directory opaque. The files come first, where nothing names them
    /// yet, and then one group of records shows them all, so that a kill
    /// before it leaves the layer's, and one after it the home's.
    fn keep(&self, seen: &BTreeMap<&[u8], Seen>) -> io::Result<()> {
        let mut opaque = b"XATTR".to_vec();
        for word in [&self.path, OPAQUE, b"y"] {
            records::quote(&mut opaque, word);
        }
        opaque.push(b'\n');
        let mut lines = vec![opaque];
        if let Some(layer) = &self.layer {
            erofs::walk(&mut &layer.image, &layer.path, &mut |path, entry| {
                match seen.get(path) {
                    Some(Seen::Layer(_)) => {}
                    Some(Seen::Agent(Entry::Dir { .. })) => return Ok(true),
                    _ => return Ok(path.is_empty()),
                }
                let entry = self.take(path, entry)?;
                let mut line = Vec::new();
                entry_record(&mut line, &self.at(path), &entry);
                lines.push(line);
                step()?;
                Ok(true)
            })?;
        }
        // A whiteout hides nothing in an opaque directory, and overlayfs
        // makes none there.
        let whiteouts: Vec<&Vec<u8>> = (self.records.entries.range(below(&self.path)))
            .filter(|(_, entry)| matches!(entry, Entry::Deleted))
            .map(|(path, _)| path)
            .collect();
        for path in &whiteouts {
            let mut line = Vec::new();
            entry_record(&mut line, path, &Entry::Deleted);
            lines.push(line);
        }
        records::add(self.home, &self.path, &lines)?;
        step()?;
        for path in whiteouts {
            remove(&self.home.join("tree").join(bytes_path(path)))?;
        }
        Ok(())
    }

    /// Puts `entry`, the layer's at `path`, in the home's tree, and returns
    /// what its record says.
    fn take(&self, path: &[u8], entry: erofs::Entry) -> io::Result<Entry> {
        let to = self.tree(path);
        // One can be there that no record names, from a call before this, or
        // a server, that was killed.
        let there = fs::symlink_metadata(&to).is_ok_and(|to| to.is_dir());
        let dir = matches!(entry, erofs::Entry::Dir { .. });
        if !(dir && there) {
            remove(&to)?;
        }
        let file = || {
            let mut options = File::options();
            options.write(true).create_new(true).mode(0o600).open(&to)
        };
        Ok(match entry {
            erofs::Entry::Dir { mode } => {
                if !there {
                    fs::DirBuilder::new().mode(0o700).create(&to)?;
                }
                Entry::Dir {
                    mode: u32::from(mode),
                    opaque: false,
                }
            }
            erofs::Entry::File {
                mode,
                size,
                content,
            } => {
                let mut file = file()?;
                if io::copy(content, &mut file)? != u64::from(size) {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                // Every file of a layer has this time.
                file.set_modified(SystemTime::UNIX_EPOCH)?;
                Entry::File {
                    mode: u32::from(mode),
                }
            }
            erofs::Entry::Symlink { target } => {
                file()?;
                Entry::Symlink { target }
            }
        })
    }
}

/// Whether `path`, beneath a repository, is its `.git` or beneath it.
fn in_git(path: &[u8]) -> bool {
    path == b".git" || beneath(path, b".git")
}

fn is_dir(seen: Seen) -> bool {
    matches!(
        seen,
        Seen::Layer(Held::Dir) | Seen::Agent(Entry::Dir { .. })
    )
}

/// Removes what is at `path`, if anything is.
fn remove(path: &Path) -> io::Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

#[cfg(test)]
thread_local! {
    /// How many more steps [`settle`] takes before it stops, as a kill
    /// would stop it.
    static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

/// Where a test can stop [`settle`].
fn step() -> io::Result<()> {
    #[cfg(test)]
    {
        let left = STEPS.get();
        if left == 0 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        STEPS.set(left - 1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    const PATH: &str = "/home/agent/git/tools";
    const AGENT: &str = "kept";

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "maintenance.auto=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .env("HOME", "/dev/null")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@example.com")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@example.com")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    /// What `dir` holds, as a layer's directory.
    fn directory(dir: &Path) -> erofs::Dir {
        let mut held = erofs::Dir {
            mode: 0o755,
            entries: BTreeMap::new(),
        };
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            let node = if kind.is_dir() {
                erofs::Node::Dir(directory(&entry.path()))
            } else if kind.is_symlink() {
                let target = fs::read_link(entry.path()).unwrap();
                erofs::Node::Symlink(erofs::Symlink {
                    mode: 0o777,
                    target: target.as_os_str().as_bytes().to_vec(),
                })
            } else {
                let data = fs::read(entry.path()).unwrap();
                erofs::Node::File(erofs::File {
                    mode: 0o644,
                    size: data.len() as u64,
                    content: Box::new(io::Cursor::new(data)),
                })
            };
            let name = entry.file_name().as_bytes().to_vec();
            held.entries.insert(name, node);
        }
        held
    }

    /// Puts a layer in the store at `root` that holds the repository `repo`
    /// at `PATH`, and returns its digest.
    fn layer(root: &Path, repo: &Path) -> String {
        let mut held = directory(repo);
        for name in PATH.rsplit('/').filter(|name| !name.is_empty()) {
            held = erofs::Dir {
                mode: 0o755,
                entries: BTreeMap::from([(name.into(), erofs::Node::Dir(held))]),
            };
        }
        let mut image = Vec::new();
        erofs::write(held, &mut image).unwrap();
        Layers::new(root).put(&image, 1).unwrap()
    }

    /// Makes the agent's home, over the layer `digest`: a new file, `new`,
    /// and with `work`, a changed file and a deleted one.
    fn home(root: &Path, digest: &str, new: &str, work: bool) {
        let state = store::state(root, AGENT);
        let _ = fs::remove_dir_all(&state);
        let home = crate::store::home(root, AGENT).unwrap();
        let tree = home.join("tree/upper/git/tools");
        fs::create_dir_all(tree.join("src")).unwrap();
        fs::write(tree.join(new), "new").unwrap();
        let mut records = String::from(
            "DIR \"upper\" 755\nDIR \"upper/git\" 755\nDIR \"upper/git/tools\" 755\n\
             DIR \"upper/git/tools/src\" 755\n",
        );
        records += &format!("FILE \"upper/git/tools/{new}\" 644\n");
        if work {
            fs::write(tree.join("src/a"), "changed").unwrap();
            fs::write(tree.join("src/b"), "").unwrap();
            records += "FILE \"upper/git/tools/src/a\" 644\nCHAR \"upper/git/tools/src/b\" 0 0 0\n";
        }
        fs::write(home.join("records"), records).unwrap();
        let shown = Repositories {
            shown: shown(digest),
            left: BTreeSet::new(),
        };
        shown.write(&state).unwrap();
    }

    fn shown(digest: &str) -> BTreeMap<String, String> {
        BTreeMap::from([(PATH.to_owned(), digest.to_owned())])
    }

    /// The records of the agent's home, with what they say of the
    /// repository.
    fn recorded(root: &Path) -> (Records, Option<bool>) {
        let home = crate::store::home(root, AGENT).unwrap();
        let records = read_upper(&records::read(&home).unwrap()).unwrap();
        let opaque = match records.entries.get(&b"upper/git/tools"[..]) {
            Some(Entry::Dir { opaque, .. }) => Some(*opaque),
            None => None,
            other => panic!("{other:?}"),
        };
        (records, opaque)
    }

    /// What the agent sees at each path of its repository over the layer
    /// `digest`: `None` for a directory, or what a file or a link holds.
    fn seen(root: &Path, digest: &str) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        let (records, _) = recorded(root);
        let copy = Copy {
            state: &store::state(root, AGENT),
            home: &crate::store::home(root, AGENT).unwrap(),
            records: &records,
            path: b"upper/git/tools".to_vec(),
            layer: Some(Layer::open(root, digest, PATH).unwrap()),
        };
        let layer = copy.layer.as_ref().unwrap();
        (copy.seen().into_iter())
            .map(|(path, seen)| {
                let held = match seen {
                    Seen::Agent(Entry::Symlink { target }) => Some(target.clone()),
                    Seen::Layer(Held::Symlink { target }) => Some(target.clone()),
                    seen if is_dir(seen) => None,
                    seen => Some(copy.contents(layer, path, seen).unwrap()),
                };
                (path.to_vec(), held)
            })
            .collect()
    }

    /// Stops `settle` at each of its steps in turn, from the first, and
    /// calls `check` each time, and again once a later call has done the
    /// rest. Returns how many steps it takes.
    fn stop_at_each_step(
        root: &Path,
        [old, new]: [&str; 2],
        (file, work): (&str, bool),
        check: impl Fn(bool),
    ) -> usize {
        for steps in 0.. {
            home(root, old, file, work);
            STEPS.set(steps);
            let stopped = settle(root, AGENT, shown(new));
            STEPS.set(usize::MAX);
            if let Err(error) = &stopped {
                assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}");
                check(false);
                settle(root, AGENT, shown(new)).unwrap();
            }
            check(true);
            let kept = Repositories::read(&store::state(root, AGENT)).unwrap();
            assert_eq!(kept.shown, shown(new));
            assert_eq!(kept.left, BTreeSet::from([old.to_owned()]));
            if stopped.is_ok() {
                return steps;
            }
        }
        unreachable!()
    }

    // spec(REPO): With `PERSIST home`, a persisted repository is replaced or kept whole, never file by file.
    #[test]
    fn a_repository_is_whole_wherever_the_move_into_the_home_stops() {
        let scratch = std::env::temp_dir().join(format!("ap-kept-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        let (root, repo) = (scratch.join("store"), scratch.join("repo"));
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join(".gitignore"), "*.log\n").unwrap();
        for name in ["README", "src/a", "src/b", "src/c"] {
            fs::write(repo.join(name), name).unwrap();
        }
        std::os::unix::fs::symlink("src/a", repo.join("link")).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        let old = layer(&root, &repo);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let new = layer(&root, &repo);

        // With work, the agent sees the same files wherever it stops.
        home(&root, &old, "new", true);
        let before = seen(&root, &old);
        assert_eq!(before.get(&b"src/a"[..]), Some(&Some(b"changed".to_vec())));
        assert_eq!(before.get(&b"src/b"[..]), None);
        assert_eq!(before.get(&b"new"[..]), Some(&Some(b"new".to_vec())));
        let layers = [old.as_str(), new.as_str()];
        let steps = stop_at_each_step(&root, layers, ("new", true), |done| {
            assert!(seen(&root, &old) == before);
            if done {
                assert_eq!(recorded(&root).1, Some(true));
                // It shows nothing of the new layer.
                assert!(seen(&root, &new) == before);
            }
        });
        // It writes each file and directory that the agent didn't, and the
        // group, and then moves on.
        assert!(steps > before.len() - 3, "{steps} of {}", before.len());

        // With none, it is the agent's, or gone.
        home(&root, &old, "new.log", false);
        let before = seen(&root, &old);
        stop_at_each_step(&root, layers, ("new.log", false), |done| {
            match recorded(&root).1 {
                None => {}
                Some(opaque) => {
                    assert!(!opaque && !done);
                    assert!(seen(&root, &old) == before);
                }
            }
        });
        fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn an_upper_layer_s_records_say_what_it_hides() {
        let records = |text: &str| read_upper(text.as_bytes()).unwrap().entries;
        let dir = |opaque| Entry::Dir {
            mode: 0o755,
            opaque,
        };
        let made = "DIR \"d\" 755\nXATTR \"d\" \"trusted.overlay.opaque\" \"y\"\n";
        // A change of its mode leaves it opaque.
        let read = records(&format!("{made}DIR \"d\" 755\n"));
        assert_eq!(read, BTreeMap::from([(b"d".to_vec(), dir(true))]));
        for more in [
            "XATTR \"d\" \"trusted.overlay.opaque\" none\n",
            "DELETE \"d\"\nDIR \"d\" 755\n",
        ] {
            let read = records(&format!("{made}{more}"));
            assert_eq!(read, BTreeMap::from([(b"d".to_vec(), dir(false))]));
        }
        let read = records(
            "XATTR \"\" \"user.a\" \"y\"\nDIR \"d\" 755\nFILE \"d/a\" 644\nCHAR \"e\" 0 0 0\nCHAR \"n\" 666 1 3\nDELETE \"d\"\n",
        );
        let null = Entry::Special {
            kind: "CHAR".to_owned(),
        };
        let expected = [(b"e".to_vec(), Entry::Deleted), (b"n".to_vec(), null)];
        assert_eq!(read, BTreeMap::from(expected));
        for bad in ["XATTR \"d\"\n", "BOGUS \"d\"\n", "FILE \"../d\" 644\n"] {
            assert!(read_upper(bad.as_bytes()).is_err(), "{bad}");
        }
    }
}
