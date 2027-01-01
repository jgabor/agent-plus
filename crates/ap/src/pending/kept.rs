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
//! Overlayfs makes a new directory of the agent's opaque too, which would
//! hide a new repository beneath it, and so would a whiteout. [`Opening`]
//! makes either show that alone.
//!
//! Like `ap diff`, this runs no git, follows no symlink of the agent's, and
//! bounds what it reads. It reads at most [`MAX_OBJECT`] of the agent's
//! files in a copy, but for the objects, and for a file as long as the
//! layer's.

use std::cell::Cell;
use std::collections::HashMap;
use std::os::unix::fs::DirBuilderExt;
use std::time::SystemTime;

use git::{IndexEntry, Repository};
use guest::agent::HOME;
use guest::share::{MADE, UPPER};
use store::{Agents, Layers, Repositories};

use super::branch::{MAX_OBJECT, MAX_OBJECTS, Quarantine, below, read_within};
use super::*;
use crate::paths;

/// The attribute that makes an upper directory hide the lower ones.
const OPAQUE: &[u8] = b"trusted.overlay.opaque";
/// Where the home's tree has a directory that is to replace a whiteout. No
/// record names it, so the next server removes one that is left there.
const OPENING: &[u8] = b"opening";
/// How long the home's [`MADE`] may be. Each run starts it again, with a few
/// paths for each share.
const MAX_MADE: usize = 4 << 20;
/// How long what a copy ignores may be in all. The patterns take far more
/// than that in memory.
const MAX_IGNORE: usize = 4 << 20;
/// How long a pattern may be. No path is longer.
const MAX_PATTERN: usize = 4096;
/// How many steps matching the patterns may take, which is about a second.
const MAX_STEPS: u64 = 1 << 28;

/// Makes the home that the store at `root` keeps for `agent` ready for a run
/// that shows each repository of `shown`, a guest path, from the layer with
/// its digest. The caller holds the home, with no run active in it, and
/// holds the agent's layers. If this is killed, each repository is whole, as
/// it was or as it becomes, and the next call does the rest.
pub fn settle(root: &Path, agent: &str, mut shown: BTreeMap<String, String>) -> io::Result<()> {
    shown.retain(|path, _| beneath(path.as_bytes(), HOME.as_bytes()));
    let state = store::state(root, agent);
    // A call that was killed can have left it, with links to the agent's
    // files.
    drop(Quarantine::new(&state)?);
    let mut kept = Repositories::read(&state)?;
    if kept.shown == shown {
        return Ok(());
    }
    let home = crate::store::home(root, agent)?;
    let made = read_made(&home)?;
    // A new repository can be above the last one's path, or beneath it, so
    // the last ones are settled first, and each sees what the others left.
    let new = shown.keys().filter(|path| !kept.shown.contains_key(*path));
    for path in kept.shown.keys().chain(new) {
        let last = kept.shown.get(path);
        if last == shown.get(path) {
            continue;
        }
        let (mut records, lost) = read_home(&home)?;
        drop_made(&mut records, &home, &made);
        let upper = in_upper(path.as_bytes());
        // Any other copy shows nothing of a layer already, and with no entry
        // it shows the layer alone. Overlayfs makes a new directory of the
        // agent's opaque too, and that one is no copy.
        match view(&records, &upper) {
            (View::Agent(_), Above::Open) => {}
            (View::Agent(Entry::Dir { .. }), Above::Opaque)
                if last.is_none() && view(&records, split(&upper).0).1 == Above::Open => {}
            _ => continue,
        }
        // The copy can take a file of the layer to a lost path, so the
        // records lose the path first. What they said of it, such as its
        // attributes, would come back with that file, even if this is
        // killed before the file has a record. The `DELETE` of a directory
        // covers what was in it.
        let lines: Vec<_> = (lost.range(below(&upper)))
            .filter(|path| !parents(path).any(|above| lost.contains(above)))
            .map(|path| line(path, &Entry::Deleted))
            .collect();
        if !lines.is_empty() {
            records::add(&home, &upper, &lines)?;
            step()?;
        }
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
            left: Cell::new(MAX_OBJECT),
        };
        copy.settle()?;
        step()?;
    }
    if shown.keys().any(|path| !kept.shown.contains_key(path)) {
        open_above(root, agent, &home, &made, [&kept.shown, &shown])?;
    }
    forget_made(&home, &made)?;
    step()?;
    let last = std::mem::replace(&mut kept.shown, shown);
    kept.left.extend(last.into_values());
    kept.left
        .retain(|digest| !kept.shown.values().any(|shown| shown == digest));
    kept.write(&state)?;
    step()
}

/// Makes each repository that is in `shown`, and not in `last`, show where the
/// home hides it, as [`Opening`] does.
fn open_above(
    root: &Path,
    agent: &str,
    home: &Path,
    made: &BTreeSet<Vec<u8>>,
    [last, shown]: [&BTreeMap<String, String>; 2],
) -> io::Result<()> {
    let (mut records, lost) = read_home(home)?;
    drop_made(&mut records, home, made);
    let (mut new, mut tops) = (BTreeSet::new(), BTreeSet::new());
    for path in shown.keys().filter(|path| !last.contains_key(*path)) {
        let path = in_upper(path.as_bytes());
        if let Some(top) = hidden_by(&records, &path) {
            tops.insert(top.to_vec());
            new.insert(path);
        }
    }
    if tops.is_empty() {
        return Ok(());
    }
    let image = Image::open(root, agent)?;
    for top in tops {
        let mut opening = Opening {
            records: &records,
            lost: &lost,
            image: &image,
            new: &new,
            stale: Vec::new(),
            made: Vec::new(),
            attributes: Vec::new(),
        };
        if !new.contains(&top) {
            opening.open(&top)?;
        }
        opening.write(home, &top)?;
    }
    Ok(())
}

/// The topmost path that hides the image at `path`, where a new repository is:
/// an opaque directory above it, or what is deleted, there or above it. `None`
/// if nothing does, or if something else is in the repository's way: a file of
/// the agent's, there or above it, or a directory with a `.git` above it.
fn hidden_by<'p>(records: &Records, path: &'p [u8]) -> Option<&'p [u8]> {
    let entry = |path: &[u8]| records.entries.get(path);
    let mut top = None;
    for dir in parents(path) {
        match entry(dir) {
            Some(Entry::Dir { opaque, .. }) => {
                top = top.or(opaque.then_some(dir));
                let git = entry(&[dir, b"/.git"].concat());
                if top.is_some() && !matches!(git, None | Some(Entry::Deleted)) {
                    return None;
                }
            }
            None => {}
            Some(Entry::Deleted) => top = top.or(Some(dir)),
            Some(_) => return None,
        }
    }
    let mut beneath = records.entries.range(below(path));
    match entry(path) {
        None => top,
        Some(Entry::Deleted) => top.or(Some(path)),
        Some(Entry::Dir { .. }) => top.filter(|_| {
            beneath.all(|(_, entry)| matches!(entry, Entry::Dir { .. } | Entry::Deleted))
        }),
        Some(_) => None,
    }
}

/// The layers of an agent's image, the top one first.
struct Image(Vec<File>);

impl Image {
    fn open(root: &Path, agent: &str) -> io::Result<Image> {
        let agent = (Agents::new(root).get(agent)?).ok_or(io::ErrorKind::NotFound)?;
        let layers = Layers::new(root);
        let images = agent.layers.iter().rev();
        let images = images.map(|layer| layers.open(&layer.digest));
        Ok(Image(images.collect::<io::Result<_>>()?))
    }

    /// The names in the image's directory at `dir`, a path in the home's
    /// records, each with its mode if it is a directory, and 0 if not.
    fn names(&self, dir: &[u8]) -> io::Result<BTreeMap<Vec<u8>, u32>> {
        let dir = [HOME.as_bytes(), &dir[UPPER.len()..]].concat();
        let mut names = BTreeMap::new();
        for mut image in &self.0 {
            erofs::walk(&mut image, &dir, &mut |name, entry| {
                if name.is_empty() {
                    return Ok(true);
                }
                let mode = match entry {
                    erofs::Entry::Dir { mode } => u32::from(mode),
                    _ => 0,
                };
                names.entry(name.to_vec()).or_insert(mode);
                Ok(false)
            })?;
        }
        Ok(names)
    }
}

/// What makes an opaque directory or a whiteout show the new repositories
/// there, and nothing else of the image that it hid: a directory that isn't
/// opaque takes its place, where a whiteout hides each other name that the
/// image has in it.
struct Opening<'a> {
    records: &'a Records,
    /// What the tree lost, which the records still name.
    lost: &'a BTreeSet<Vec<u8>>,
    image: &'a Image,
    /// Where each new repository is that is to show.
    new: &'a BTreeSet<Vec<u8>>,
    /// What is in the way, and nothing of the agent's.
    stale: Vec<Vec<u8>>,
    /// Each directory and whiteout that the home gets, in order.
    made: Vec<(Vec<u8>, Entry)>,
    /// The records of the attributes that change.
    attributes: Vec<Vec<u8>>,
}

impl Opening<'_> {
    /// Adds what the directory `dir` needs. Where the home has none, it gets
    /// one, with the image's mode, only to hide something.
    fn open(&mut self, dir: &[u8]) -> io::Result<()> {
        let records = self.records;
        let new = self.new;
        let leads = |path: &[u8]| new.range(below(path)).next().is_some();
        // Overlayfs would have made each opaque in a directory that shows
        // the image.
        for (path, entry) in records.entries.range(below(dir)) {
            let plain = matches!(entry, Entry::Dir { opaque: false, .. });
            if plain && split(path).0 == dir && !new.contains(path) && !leads(path) {
                self.attributes.push(xattr(path, OPAQUE, Some(b"y")));
            }
        }
        let first = self.made.len();
        for name in self.image.names(dir)?.into_keys() {
            let mut path = dir.to_vec();
            join(&mut path, &name);
            let entry = records.entries.get(&path);
            let is_new = new.contains(&path);
            let is_agents = !is_new && !matches!(entry, None | Some(Entry::Deleted));
            if !is_agents && (entry.is_some() || self.lost.contains(&path)) {
                self.stale.push(path.clone());
            }
            if is_new {
                continue;
            }
            if leads(&path) {
                self.open(&path)?;
            } else if !is_agents {
                self.made.push((path, whiteout()));
            }
        }
        match records.entries.get(dir) {
            Some(Entry::Dir { opaque, .. }) => {
                if *opaque {
                    self.attributes.push(xattr(dir, OPAQUE, None));
                }
            }
            _ if self.made.len() > first => {
                let (above, name) = split(dir);
                let entry = Entry::Dir {
                    mode: self.image.names(above)?[name],
                    opaque: false,
                };
                self.made.insert(first, (dir.to_vec(), entry));
            }
            _ => {}
        }
        Ok(())
    }

    /// Writes it to `home`, where all of it is beneath `top`, or is `top`. One
    /// group of records shows it all, so wherever this is killed, `top` hides
    /// the image as it did, or is done.
    fn write(&self, home: &Path, top: &[u8]) -> io::Result<()> {
        let delete = |path: &[u8]| line(path, &Entry::Deleted);
        let is_agents = matches!(self.records.entries.get(top), Some(Entry::Dir { .. }));
        let mut lines = Vec::new();
        if !is_agents {
            lines.push(delete(top));
            if self.made.is_empty() {
                records::add(home, split(top).0, &lines)?;
                step()?;
                return remove(home, top);
            }
        }
        lines.extend(self.made.iter().map(|(path, entry)| line(path, entry)));
        lines.extend(self.attributes.iter().cloned());

        // What is stale goes first, while `top` still hides the image. What
        // the guest made at `top`, over a whiteout, becomes a directory with
        // nothing in it, or a whiteout again, as the tree has it.
        let tree = home.join("tree");
        let there = fs::symlink_metadata(tree.join(bytes_path(top)));
        let is_dir = there.as_ref().is_ok_and(|there| there.is_dir());
        let mut first: Vec<_> = self.stale.iter().map(|path| delete(path)).collect();
        if !is_agents && is_dir {
            let opaque = xattr(top, OPAQUE, Some(b"y"));
            first.extend([delete(top), line(top, &self.made[0].1), opaque]);
        } else if !is_agents && there.is_ok() {
            first.extend([delete(top), line(top, &whiteout())]);
        }
        if !first.is_empty() {
            records::add(home, top, &first)?;
            step()?;
        }
        // A directory made elsewhere replaces a whiteout.
        let base = if is_dir { top } else { OPENING };
        let made = self.made.iter().map(|(path, entry)| (path, Some(entry)));
        let made = made.filter(|(path, _)| !(is_dir && path.as_slice() == top));
        let stale = self.stale.iter().map(|path| (path, None));
        for (path, entry) in stale.chain(made) {
            let path = [base, &path[top.len()..]].concat();
            // One can be there that no record names, as in `Copy::take`.
            remove(home, &path)?;
            let to = tree.join(bytes_path(&path));
            match entry {
                Some(Entry::Dir { .. }) => fs::DirBuilder::new().mode(0o700).create(to)?,
                Some(_) => drop(new_file(&to)?),
                None => {}
            }
            step()?;
        }
        match is_dir {
            true => records::add(home, top, &lines)?,
            false => records::replace_whiteout(home, top, OPENING, &lines)?,
        }
        step()
    }
}

/// What a home's records name a whiteout with.
fn whiteout() -> Entry {
    Entry::Special {
        kind: "CHAR".to_owned(),
    }
}

/// Where the home's records and tree have `path`, a guest path in the home.
fn in_upper(path: &[u8]) -> Vec<u8> {
    [UPPER.as_bytes(), &path[HOME.len()..]].concat()
}

/// What the records of the kept state `home` say, as the next server reads
/// them, and the paths that it drops from them.
fn read_home(home: &Path) -> io::Result<(Records, BTreeSet<Vec<u8>>)> {
    let mut records = read_upper(&records::read(home)?).map_err(io::Error::other)?;
    let lost = drop_lost(&mut records, home)?;
    Ok((records, lost))
}

/// The guest paths in the home's [`MADE`]: what the last run's guest made in
/// the home for shares to mount on, which the next one removes before the
/// agent sees the home.
fn read_made(home: &Path) -> io::Result<BTreeSet<Vec<u8>>> {
    // The next server removes one that the records don't hold.
    if !read_home(home)?.0.written(MADE.as_bytes()) {
        return Ok(BTreeSet::new());
    }
    let made = read_within(File::open(home.join("tree").join(MADE))?, MAX_MADE)?;
    Ok((made.split(|&byte| byte == 0))
        .filter(|path| beneath(path, HOME.as_bytes()))
        .map(<[u8]>::to_vec)
        .collect())
}

/// Takes from `records` what the next guest removes of `made`: all but what
/// the agent has put something in. Each is `Deleted` then, because the guest
/// made it where the home hides the image, and that stays hidden.
fn drop_made(records: &mut Records, home: &Path, made: &BTreeSet<Vec<u8>>) {
    // What is in a directory goes before it.
    for path in made.iter().rev().map(|path| in_upper(path)) {
        let empty = match view(records, &path) {
            // Any other directory can show some of the image.
            (View::Agent(Entry::Dir { .. }), Above::Opaque) => (records.entries)
                .range(below(&path))
                .all(|(_, entry)| matches!(entry, Entry::Deleted)),
            (View::Agent(Entry::File { .. }), _) => {
                let file = home.join("tree").join(bytes_path(&path));
                fs::symlink_metadata(file).is_ok_and(|file| file.len() == 0)
            }
            _ => false,
        };
        if empty {
            remove_records(records, &path);
            records.entries.insert(path, Entry::Deleted);
        }
    }
}

/// Drops from the home's [`MADE`], which held `made`, each path that the home
/// has nothing at now. The next guest would remove an empty file there, and it
/// can be a repository's own.
fn forget_made(home: &Path, made: &BTreeSet<Vec<u8>>) -> io::Result<()> {
    if made.is_empty() {
        return Ok(());
    }
    let (records, _) = read_home(home)?;
    let there = |path: &&Vec<u8>| records.entries.contains_key(&in_upper(path));
    let left: Vec<_> = made.iter().filter(there).collect();
    let Some(file) = (records.entries.get(MADE.as_bytes())).filter(|_| left.len() < made.len())
    else {
        return Ok(());
    };
    // A move that gave the last file its name could still need its inode, but
    // not once another record follows.
    records::add(home, MADE.as_bytes(), &[line(MADE.as_bytes(), file)])?;
    let tree = home.join("tree");
    store::replace(&tree.join(MADE), 0o600, |file| {
        (left.iter()).try_for_each(|path| file.write_all(&[path, &b"\0"[..]].concat()))
    })?;
    File::open(tree)?.sync_all()
}

/// What the agent sees at `path`, and what is said of the paths beneath it.
fn view<'a>(records: &'a Records, path: &[u8]) -> (View<'a>, Above) {
    let above = parents(path).fold(Above::Open, |above, dir| records.view_under(above, dir).1);
    records.view_under(above, path)
}

/// Reads `text`, the records of a home. An overlay's upper layer says with
/// an attribute that a directory is opaque, and with a device numbered 0 0,
/// a whiteout, that a path is deleted. A `DELETE` removes only what the
/// upper layer had there, so what is beneath shows again.
pub(super) fn read_upper(text: &[u8]) -> Result<Records, String> {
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
        b"DELETE" => remove_records(read, &path),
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

/// Removes what `records` say of `path` and of what is beneath it.
fn remove_records(records: &mut Records, path: &[u8]) {
    let beneath: Vec<_> = (records.entries.range(below(path)))
        .map(|(path, _)| path.clone())
        .collect();
    for path in beneath {
        records.entries.remove(&path);
    }
    records.entries.remove(path);
}

/// Whether the tree of the share of kept state in the directory `state` holds
/// a file for the agent, by its path there. The next server removes any other
/// file: one that a server recorded as deleted, or made and never recorded,
/// before it was killed.
pub fn keeps(state: &Path) -> io::Result<impl Fn(&Path) -> bool + use<>> {
    let records = read_upper(&records::read(state)?).map_err(io::Error::other)?;
    Ok(move |path: &Path| records.written(path.as_os_str().as_bytes()))
}

/// Drops from `records` each path that the tree in the directory `state`
/// lacks, as after a power loss, and returns them, because the next server
/// drops them too. A whiteout stays while its directory is there, where that
/// server makes its empty file again.
pub(super) fn drop_lost(records: &mut Records, state: &Path) -> io::Result<BTreeSet<Vec<u8>>> {
    let tree = state.join("tree");
    let mut lost = BTreeSet::new();
    for (path, entry) in &records.entries {
        let at = bytes_path(match entry {
            Entry::Deleted => split(path).0,
            _ => path,
        });
        let found = match fs::symlink_metadata(tree.join(at)) {
            // The agent can make a path too long to look up at once.
            Err(error) if error.kind() == io::ErrorKind::InvalidFilename => {
                paths::find_beneath(&File::open(&tree)?, at)
            }
            found => found.map(drop),
        };
        match found {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                lost.insert(path.clone());
            }
            Err(error) => return Err(error),
        }
    }
    records.entries.retain(|path, _| !lost.contains(path));
    Ok(lost)
}

/// The record that `path` is `entry`, with its newline.
fn line(path: &[u8], entry: &Entry) -> Vec<u8> {
    let mut line = Vec::new();
    entry_record(&mut line, path, entry);
    line
}

/// The record that gives `path` the attribute `name` with `value`, or takes
/// it away, with its newline.
fn xattr(path: &[u8], name: &[u8], value: Option<&[u8]>) -> Vec<u8> {
    let mut line = b"XATTR".to_vec();
    records::quote(&mut line, path);
    records::quote(&mut line, name);
    match value {
        Some(value) => records::quote(&mut line, value),
        None => line.extend(b" none"),
    }
    line.push(b'\n');
    line
}

/// Makes the file at `to`, in a home's tree.
fn new_file(to: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.write(true).create_new(true).mode(0o600).open(to)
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
    /// How much more of the agent's files `contents` may read.
    left: Cell<usize>,
}

impl Copy<'_> {
    /// Removes the copy, or moves the layer's part of it into the home.
    fn settle(&self) -> io::Result<()> {
        let seen = self.seen();
        let work = match &self.layer {
            // What can't be read could be work, and keeping it loses nothing.
            Some(layer) => self.has_work(layer, &seen).unwrap_or(true),
            // Git makes nothing of a directory with no file in it either.
            None => seen.values().any(|seen| !is_dir(*seen)),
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
        // The files of a linked worktree can be anywhere, and those of a
        // submodule can be where git ignores the rest. Each has a `HEAD` of
        // its own here.
        let other =
            |path: &[u8]| beneath(path, b".git/worktrees") || beneath(path, b".git/modules");
        if (seen.iter()).any(|(path, seen)| other(path) && !is_dir(*seen)) {
            return Ok(true);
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
        let had = base.stored_refs()?;
        let new = |(name, target): (&String, &git::Target)| {
            !name.starts_with("refs/remotes/") && had.get(name) != Some(target)
        };
        if ours.stored_refs()?.iter().any(new) {
            return Ok(true);
        }

        const INDEX: &[u8] = b".git/index";
        let index = |seen: Option<Seen>| -> Result<Option<Vec<IndexEntry>>, git::Error> {
            let index =
                seen.map(|seen| git::index(&self.contents(layer, INDEX, seen)?, MAX_OBJECT));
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
    /// the ones `found` gives. A name of the agent's that isn't UTF-8 is
    /// refused, because `crates/git` leaves such a ref out.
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
                let contents = self.contents(layer, path, seen)?;
                let names = match name {
                    b"packed-refs" => &contents,
                    name => name,
                };
                if matches!(seen, Seen::Agent(_)) && std::str::from_utf8(names).is_err() {
                    let why = "a ref's name isn't UTF-8";
                    return Err(git::Error::Corrupt(why.to_owned()));
                }
                let to = to.join(bytes_path(name));
                fs::create_dir_all(to.parent().expect("it is beneath `to`"))?;
                fs::write(to, contents)?;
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
                (Held::File { mode, size }, Some(Seen::Agent(Entry::File { mode: theirs }))) => {
                    let ours = File::open(self.tree(path))?;
                    git_mode(u32::from(*mode)) == git_mode(*theirs)
                        && ours.metadata()?.len() == u64::from(*size)
                        && read_within(ours, *size as usize)?
                            == self.contents(layer, path, Seen::Layer(held))?
                }
                _ => false,
            };
            if !same {
                return Ok(true);
            }
        }
        let is_new = |path: &[u8], seen: Seen| {
            let file = matches!(
                seen,
                Seen::Agent(Entry::File { .. } | Entry::Symlink { .. })
            );
            file && !in_git(path) && !layer.held.contains_key(path)
        };
        if !seen.iter().any(|(path, seen)| is_new(path, *seen)) {
            return Ok(false);
        }
        let mut ignore = Ignore::default();
        // What the agent's own git ignores everywhere, then in this
        // repository, and then beneath each directory. The last decides.
        let upper = [UPPER.as_bytes(), b"/.config/git/ignore"].concat();
        if let (View::Agent(Entry::File { .. }), _) = view(self.records, &upper) {
            ignore.add(
                b"",
                &self.read(&self.home.join("tree").join(bytes_path(&upper)))?,
            )?;
        }
        let add = |ignore: &mut Ignore, dir: &[u8], path: &[u8]| {
            match seen.get(path) {
                // Git follows no symlink to a `.gitignore` either.
                Some(file @ (Seen::Layer(Held::File { .. }) | Seen::Agent(Entry::File { .. }))) => {
                    ignore.add(dir, &self.contents(layer, path, *file)?)
                }
                _ => Ok(()),
            }
        };
        const EXCLUDE: &[u8] = b".git/info/exclude";
        // Git follows this one, and it can take back what others ignore.
        if let Some(Seen::Agent(Entry::Symlink { .. })) = seen.get(EXCLUDE) {
            return Ok(true);
        }
        add(&mut ignore, b"", EXCLUDE)?;
        add(&mut ignore, b"", b".gitignore")?;
        // Whether git ignores each directory. It looks at nothing in one
        // that it does.
        let mut dirs = HashMap::from([(&b""[..], false)]);
        for (path, here) in seen.iter().filter(|(path, _)| !in_git(path)) {
            let (dir, _) = split(path);
            let above = dirs.get(dir).copied().unwrap_or(false);
            if is_dir(*here) {
                let ignored = above || ignore.found.is_ignored_below(path, true);
                if !ignored {
                    // Git shows a repository in this one as untracked,
                    // whatever that one's own files ignore.
                    if seen.contains_key(&[*path, b"/.git"].concat()[..]) {
                        return Ok(true);
                    }
                    add(&mut ignore, path, &[*path, b"/.gitignore"].concat())?;
                }
                dirs.insert(path, ignored);
            } else if is_new(path, *here) && !above && !ignore.found.is_ignored_below(path, false) {
                return Ok(true);
            }
            if ignore.found.is_spent() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// What the file at `path`, which `seen` says is there, holds. Anything
    /// but a regular file is refused.
    fn contents(&self, layer: &Layer, path: &[u8], seen: Seen) -> Result<Vec<u8>, git::Error> {
        let refused = || git::Error::Corrupt(format!("{} isn't a file", path.escape_ascii()));
        match seen {
            Seen::Agent(Entry::File { .. }) => Ok(self.read(&self.tree(path))?),
            Seen::Layer(Held::File { .. }) => {
                erofs::read_file(&mut &layer.image, &layer.at(path))?.ok_or_else(refused)
            }
            _ => Err(refused()),
        }
    }

    /// What the file at `path`, in the home's tree, holds, if that is no
    /// more than may still be read.
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let contents = read_within(File::open(path)?, self.left.get())?;
        self.left.set(self.left.get() - contents.len());
        Ok(contents)
    }

    /// Moves what the agent still sees of the layer into the home, and makes
    /// the directory opaque. The files come first, where nothing names them
    /// yet, and then one group of records shows them all, so that a kill
    /// before it leaves the layer's, and one after it the home's.
    fn keep(&self, seen: &BTreeMap<&[u8], Seen>) -> io::Result<()> {
        let mut lines = vec![xattr(&self.path, OPAQUE, Some(b"y"))];
        if let Some(layer) = &self.layer {
            erofs::walk(&mut &layer.image, &layer.path, &mut |path, entry| {
                match seen.get(path) {
                    Some(Seen::Layer(_)) => {}
                    Some(Seen::Agent(Entry::Dir { .. })) => return Ok(true),
                    _ => return Ok(path.is_empty()),
                }
                let entry = self.take(path, entry)?;
                lines.push(line(&self.at(path), &entry));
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
        lines.extend((whiteouts.iter()).map(|path| line(path, &Entry::Deleted)));
        records::add(self.home, &self.path, &lines)?;
        step()?;
        for path in whiteouts {
            remove(self.home, path)?;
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
            remove(self.home, &self.at(path))?;
        }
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
                let mut file = new_file(&to)?;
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
                new_file(&to)?;
                Entry::Symlink { target }
            }
        })
    }
}

/// The patterns for what git ignores in a copy.
struct Ignore {
    found: Gitignore,
    /// How much longer they may be.
    left: usize,
}

impl Default for Ignore {
    fn default() -> Ignore {
        Ignore {
            found: Gitignore::within(MAX_STEPS),
            left: MAX_IGNORE,
        }
    }
}

impl Ignore {
    /// Adds the patterns in `contents`, for what is beneath `dir`.
    fn add(&mut self, dir: &[u8], contents: &[u8]) -> Result<(), git::Error> {
        let long = || git::Error::Corrupt("what git ignores is too long".to_owned());
        self.left = self.left.checked_sub(contents.len()).ok_or_else(long)?;
        // A match goes as deep as its pattern is long.
        if (contents.split(|&byte| byte == b'\n')).any(|line| line.len() > MAX_PATTERN) {
            return Err(long());
        }
        self.found.add(bytes_path(dir), contents);
        Ok(())
    }
}

fn is_dir(seen: Seen) -> bool {
    matches!(
        seen,
        Seen::Layer(Held::Dir) | Seen::Agent(Entry::Dir { .. })
    )
}

/// Removes what the tree of the kept state `home` has at `path`, if anything.
fn remove(home: &Path, path: &[u8]) -> io::Result<()> {
    let tree = home.join("tree");
    let path = &tree.join(bytes_path(path));
    let removed = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => store::remove_tree_in(&tree, path),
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
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("HOME", "/dev/null")
            .env("XDG_CONFIG_HOME", "/dev/null")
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
    /// at `path`, and returns its digest.
    fn layer(root: &Path, repo: &Path, path: &str) -> String {
        let mut held = directory(repo);
        for name in path.rsplit('/').filter(|name| !name.is_empty()) {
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
            left: Cell::new(MAX_OBJECT),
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
        let old = layer(&root, &repo, PATH);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let new = layer(&root, &repo, PATH);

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

    // A power loss can take a file or a directory from the tree, and leave
    // the records of it.
    // spec(REPO): When a rebuild moves a `REPO` to a new commit, the next run starts from the new commit, unless the agent left work in its copy.
    #[test]
    fn a_file_that_the_tree_lost_is_no_work() {
        let scratch = std::env::temp_dir().join(format!("ap-kept-gone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        let (root, repo) = (scratch.join("store"), scratch.join("repo"));
        fs::create_dir_all(repo.join("src")).unwrap();
        for name in ["src/a", "src/b"] {
            fs::write(repo.join(name), name).unwrap();
        }
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        let old = layer(&root, &repo, PATH);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let new = layer(&root, &repo, PATH);
        let kept = crate::store::home(&root, AGENT).unwrap();
        let tree = kept.join("tree/upper/git/tools");

        // The same file is work while the tree holds it.
        for lost in [false, true] {
            home(&root, &old, "new", false);
            if lost {
                fs::remove_file(tree.join("new")).unwrap();
            }
            settle(&root, AGENT, shown(&new)).unwrap();
            assert_eq!(recorded(&root).1, (!lost).then_some(true), "{lost}");
        }

        // The agent changed `src/a`, and deleted `src/b`. With their
        // directory lost, a copy with other work has the layer's again, with
        // nothing that the records said of the agent's, wherever `settle`
        // stops before a later call does the rest.
        for steps in 0.. {
            home(&root, &old, "new", true);
            let mut records = fs::read_to_string(kept.join("records")).unwrap();
            records += "XATTR \"upper/git/tools/src/a\" \"user.note\" \"y\"\n";
            fs::write(kept.join("records"), &records).unwrap();
            fs::remove_dir_all(tree.join("src")).unwrap();
            STEPS.set(steps);
            let stopped = settle(&root, AGENT, shown(&new));
            STEPS.set(usize::MAX);
            if let Err(error) = &stopped {
                assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}");
                settle(&root, AGENT, shown(&new)).unwrap();
            }
            assert_eq!(recorded(&root).1, Some(true));
            let held = seen(&root, &new);
            for path in ["src/a", "src/b", "new"] {
                // Each one there holds its own path.
                let holds = Some(path.as_bytes().to_vec());
                assert_eq!(held.get(path.as_bytes()), Some(&holds), "{steps} {path}");
            }
            let after = String::from_utf8(records::read(&kept).unwrap()).unwrap();
            let after = after.strip_prefix(&records).unwrap();
            let deleted = after.find("DELETE \"upper/git/tools/src\"\n");
            let taken = after.find("DIR \"upper/git/tools/src\" ");
            assert!(deleted.is_some() && deleted < taken, "{steps} {after}");
            if stopped.is_ok() {
                break;
            }
        }
        fs::remove_dir_all(&scratch).unwrap();
    }

    // The guest makes what a share mounts on in the home, where the home hides
    // the image, and only the next one removes it.
    // spec(PERSIST): A share isn't part of a persisted home: its destination always shows the share, and its changes follow [SHARE](#share).
    #[test]
    fn what_a_guest_made_for_a_share_is_no_file_of_the_agent_s() {
        let scratch = std::env::temp_dir().join(format!("ap-kept-made-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        let (root, repo) = (scratch.join("store"), scratch.join("repo"));
        fs::create_dir_all(repo.join("src")).unwrap();
        for name in ["src/a", "src/b"] {
            fs::write(repo.join(name), name).unwrap();
        }
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        let old = layer(&root, &repo, PATH);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let new = layer(&root, &repo, PATH);
        let kept = crate::store::home(&root, AGENT).unwrap();
        let (tree, made) = (kept.join("tree/upper/git/tools"), kept.join("tree/made"));
        let names = |names: &[&str]| {
            let names = names.iter().map(|name| format!("/home/agent/{name}\0"));
            names.collect::<String>()
        };

        // In a repository, it is no work, but a file that the agent wrote
        // there since is, and so is the file that the agent deleted there.
        for (file, holds, work) in [
            ("new", "", false),
            ("new", "own", true),
            ("src/b", "", true),
        ] {
            home(&root, &old, file, false);
            fs::write(tree.join(file), holds).unwrap();
            let path = format!("git/tools/{file}");
            fs::write(&made, names(&[&path])).unwrap();
            let records = fs::read_to_string(kept.join("records")).unwrap();
            fs::write(kept.join("records"), records + "FILE \"made\" 644\n").unwrap();
            settle(&root, AGENT, shown(&new)).unwrap();
            assert_eq!(recorded(&root).1, work.then_some(true), "{file} {holds:?}");
            let there = tree.join(file).exists();
            assert_eq!(there, !holds.is_empty(), "{file} {holds:?}");
            let left = if there {
                names(&[&path])
            } else {
                String::new()
            };
            assert_eq!(fs::read_to_string(&made).unwrap(), left, "{file} {holds:?}");
        }

        // At a new repository's path, where overlayfs made the agent's
        // directory opaque.
        let inside = ["git/tools/deep/cfg", "git/tools/deep", "other"];
        let start = |own: bool| {
            fs::remove_dir_all(store::state(&root, AGENT)).unwrap();
            crate::store::home(&root, AGENT).unwrap();
            fs::create_dir_all(tree.join("deep")).unwrap();
            let mut records = "DIR \"upper\" 755\nDIR \"upper/git\" 755\n\
                                   DIR \"upper/git/tools\" 755\n\
                                   XATTR \"upper/git/tools\" \"trusted.overlay.opaque\" \"y\"\n\
                                   DIR \"upper/git/tools/deep\" 755\n\
                                   FILE \"upper/git/tools/deep/cfg\" 644\n\
                                   FILE \"upper/other\" 644\n"
                .to_owned();
            fs::write(kept.join("tree/upper/other"), "").unwrap();
            fs::write(tree.join("deep/cfg"), "").unwrap();
            if own {
                fs::write(tree.join("deep/own"), "own").unwrap();
                records += "FILE \"upper/git/tools/deep/own\" 644\n";
            }
            fs::write(&made, names(&inside)).unwrap();
            // The guest gave the file its name, and its server was killed.
            let ino = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&made).unwrap());
            records += &format!("MOVE \"made\" {ino} 1\nFILE \"made\" 644\n");
            fs::write(kept.join("records"), records).unwrap();
        };
        // Wherever `settle` stops, what is elsewhere stays for the guest to
        // remove.
        for own in [false, true] {
            for steps in 0.. {
                start(own);
                STEPS.set(steps);
                let stopped = settle(&root, AGENT, shown(&new));
                STEPS.set(usize::MAX);
                if let Err(error) = &stopped {
                    assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}");
                    settle(&root, AGENT, shown(&new)).unwrap();
                }
                let (records, opaque) = recorded(&root);
                assert_eq!(opaque, own.then_some(true), "{steps}");
                let has = |path: &[u8]| records.entries.contains_key(path);
                assert!(!has(b"upper/git/tools/deep/cfg"), "{own} {steps}");
                assert_eq!(has(b"upper/git/tools/deep/own"), own, "{steps}");
                assert!(has(b"upper/other"), "{own} {steps}");
                let left = names(if own { &inside[1..] } else { &inside[2..] });
                assert_eq!(fs::read_to_string(&made).unwrap(), left, "{own} {steps}");
                if stopped.is_ok() {
                    break;
                }
            }
        }

        // The tree lost the directory, so the next guest would find the
        // repository's own files at those paths.
        start(false);
        fs::remove_dir_all(&tree).unwrap();
        settle(&root, AGENT, shown(&new)).unwrap();
        assert_eq!(fs::read_to_string(&made).unwrap(), names(&inside[2..]));
        assert!(recorded(&root).0.written(b"made"));
        fs::remove_dir_all(&scratch).unwrap();
    }

    // spec(REPO): A `REPO` is new when the agent's last run didn't have it.
    // spec(REPO): A new one shows beneath a directory that the agent made, and where the agent deleted what the image had.
    // spec(REPO): Whatever else that build's image has there stays hidden, such as a file that the agent deleted.
    // spec(REPO): A directory that the agent made, and that has a `.git` in it, can still hide a new repository beneath it.
    // spec(REPO): Files that the agent itself made at a new `REPO`'s path stay in the repository's place.
    #[test]
    fn a_new_repository_shows_where_the_home_hides_the_image() {
        let scratch = std::env::temp_dir().join(format!("ap-kept-beneath-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        let (root, files) = (scratch.join("store"), scratch.join("files"));
        let at = ["deep/tools", "made", "tools"];
        // What the image has in `~/git`, in two layers.
        let others = ["deep/old", "old", "src/own", "src/theirs"];
        let repositories = at.map(|at| format!("{at}/README"));
        let mut layers = Vec::new();
        for (name, held) in [
            ("others", others.map(str::to_owned).to_vec()),
            ("repositories", repositories.to_vec()),
        ] {
            let dir = files.join(name);
            for path in held {
                fs::create_dir_all(dir.join(&path).parent().unwrap()).unwrap();
                fs::write(dir.join(&path), "image").unwrap();
            }
            layers.push(store::Layer {
                digest: layer(&root, &dir, "/home/agent/git"),
                instruction: name.to_owned(),
                key: name.to_owned(),
            });
        }
        let digest = layers[1].digest.clone();
        let agent = store::Agent {
            name: AGENT.to_owned(),
            edition: store::DEFAULT_EDITION,
            directory: "/".to_owned(),
            directory_id: None,
            agentfile: "/Agentfile".to_owned(),
            layers,
            sealed: Vec::new(),
            kinds: Vec::new(),
            declared: Vec::new(),
        };
        Agents::new(&root).record(&agent, false).unwrap();
        let new: BTreeMap<String, String> = (at.iter())
            .map(|at| (format!("/home/agent/git/{at}"), digest.clone()))
            .collect();
        let home = crate::store::home(&root, AGENT).unwrap();
        let (git, made) = (home.join("tree/upper/git"), home.join("tree/made"));

        // The home of an agent with `src/own` in `~/git`, and `more`, each a
        // file, a directory if it ends in `/`, or a whiteout if it ends in
        // `!`. The guest made `made/cfg` and `guest_made` there for shares.
        let start = |before: &str, more: &[&str], guest_made: &[&str]| {
            fs::remove_dir_all(store::state(&root, AGENT)).unwrap();
            crate::store::home(&root, AGENT).unwrap();
            fs::create_dir_all(&git).unwrap();
            let mut records = format!("DIR \"upper\" 755\nDIR \"upper/git\" 755\n{before}");
            for path in ["src/", "src/own", "made/", "made/cfg"].iter().chain(more) {
                let name = path.trim_end_matches(['/', '!']);
                let (word, rest) = match &path[name.len()..] {
                    "/" => ("DIR", "755"),
                    "!" => ("CHAR", "0 0 0"),
                    _ => ("FILE", "644"),
                };
                records += &format!("{word} \"upper/git/{name}\" {rest}\n");
                match word {
                    "DIR" => fs::create_dir(git.join(name)).unwrap(),
                    _ => fs::write(git.join(name), "").unwrap(),
                }
            }
            fs::write(git.join("src/own"), "own").unwrap();
            let names = ["made/cfg", "made"].iter().chain(guest_made);
            let names: String = names
                .map(|name| format!("/home/agent/git/{name}\0"))
                .collect();
            fs::write(&made, names).unwrap();
            fs::write(home.join("records"), records + "FILE \"made\" 644\n").unwrap();
        };
        let opaque = |path: &str| format!("XATTR \"{path}\" \"trusted.overlay.opaque\" \"y\"\n");
        // The agent made `~/git`, where the tree lost `deep`.
        let lost = "DIR \"upper/git/deep\" 700\nXATTR \"upper/git/deep\" \"user.note\" \"y\"\n";
        let all = opaque("upper/git") + lost;
        // The agent deleted `made` too, before the guest made it.
        let made_opaque = |names: &[&str]| -> String {
            let paths = names.iter().map(|name| format!("upper/git/{name}"));
            paths
                .map(|path| format!("DIR \"{path}\" 755\n{}", opaque(&path)))
                .collect()
        };
        let some = made_opaque(&["src", "made"]);
        // And `deep`.
        let more_made = made_opaque(&["src", "made", "deep"]);
        // What the next run's agent sees of the image in `~/git`.
        let image = || -> Vec<&str> {
            let (records, _) = read_home(&home).unwrap();
            assert!(records.written(b"upper/git/src/own"));
            (others.into_iter())
                .chain(repositories.iter().map(String::as_str))
                .filter(|path| {
                    let path = [b"upper/git/", path.as_bytes()].concat();
                    matches!(view(&records, &path).0, View::Yours)
                })
                .collect()
        };

        // Wherever it stops, nothing else of the image shows.
        let whiteouts = ["old!", "deep!", "tools!"];
        for (before, more, guest_made) in [
            (&all, &[][..], &[][..]),
            (&some, &whiteouts, &[]),
            (&some, &["old!", "deep", "tools!"], &["deep"]),
            (
                &more_made,
                &["old!", "deep/", "deep/old/", "tools!"],
                &["deep/old", "deep"],
            ),
        ] {
            for steps in 0.. {
                start(before, more, guest_made);
                STEPS.set(steps);
                let stopped = settle(&root, AGENT, new.clone());
                STEPS.set(usize::MAX);
                if let Err(error) = &stopped {
                    assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}");
                    let seen = image();
                    let is_new = |path: &&str| repositories.iter().any(|new| new == path);
                    assert!(seen.iter().all(is_new), "{steps} {seen:?}");
                    // The next server can go on with the tree.
                    for (path, entry) in &read_home(&home).unwrap().0.entries {
                        let there = fs::symlink_metadata(home.join("tree").join(bytes_path(path)));
                        let is_dir = there.is_ok_and(|there| there.is_dir());
                        let named = matches!(entry, Entry::Dir { .. });
                        assert_eq!(is_dir, named, "{steps} {}", path.escape_ascii());
                    }
                    settle(&root, AGENT, new.clone()).unwrap();
                }
                assert_eq!(image(), repositories, "{steps}");
                // The next guest would remove a repository's file here.
                let left = fs::read_to_string(&made).unwrap();
                assert!(!left.contains("made"), "{steps} {left}");
                let (held, _) = read_home(&home).unwrap();
                assert!(
                    !held.entries.contains_key(&b"upper/git/made"[..]),
                    "{steps}"
                );
                // What the records said of the directory before is gone.
                let records = String::from_utf8(records::read(&home).unwrap()).unwrap();
                let deleted = records.find("DELETE \"upper/git/deep\"\n");
                let again = records.rfind("DIR \"upper/git/deep\" 755\n");
                assert!(deleted.is_some() && deleted < again, "{steps} {records}");
                if stopped.is_ok() {
                    assert!(steps > 5, "{steps}");
                    break;
                }
            }
        }

        // What the agent has in the way of each.
        let [deep, guest_s, tools] = repositories.each_ref().map(String::as_str);
        for (more, shows) in [
            (&["tools/", "tools/empty/"][..], &[deep, guest_s, tools][..]),
            (&["tools/", "tools/own"], &[deep, guest_s]),
            (&["tools"], &[deep, guest_s]),
            (&["deep/", "deep/own"], &[deep, guest_s, tools]),
            (&["deep/", "deep/.git/"], &[guest_s, tools]),
            (&["deep"], &[guest_s, tools]),
            (&[".git/"], &[]),
        ] {
            start(&all, more, &[]);
            settle(&root, AGENT, new.clone()).unwrap();
            assert_eq!(image(), shows, "{more:?}");
            let own = more.iter().filter(|path| path.ends_with("own"));
            for path in own {
                assert!(git.join(path).exists(), "{path}");
            }
        }

        // One that the last run had isn't new, so it stays deleted.
        start(&some, &whiteouts, &[]);
        let last = Repositories {
            shown: BTreeMap::from([(PATH.to_owned(), digest)]),
            left: BTreeSet::new(),
        };
        last.write(&store::state(&root, AGENT)).unwrap();
        settle(&root, AGENT, new).unwrap();
        assert_eq!(image(), [deep, guest_s]);
        fs::remove_dir_all(&scratch).unwrap();
    }

    /// Not a check of its own: the next test runs it, with a limit of 256
    /// open files.
    #[test]
    #[ignore = "another test runs this one"]
    fn settle_over_nested_directories() {
        let scratch = std::env::temp_dir().join(format!("ap-kept-nested-{}", std::process::id()));
        let _ = store::remove_tree(&scratch);
        let (root, repo) = (scratch.join("store"), scratch.join("repo"));
        fs::create_dir_all(repo.join("src")).unwrap();
        for name in ["src/a", "src/b", "src/c"] {
            fs::write(repo.join(name), name).unwrap();
        }
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        let old = layer(&root, &repo, PATH);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let new = layer(&root, &repo, PATH);
        home(&root, &old, "new", true);
        let nested = vec!["d"; 300].join("/");
        // No record names it, so the agent sees the layer's file there.
        let left = (crate::store::home(&root, AGENT).unwrap()).join("tree/upper/git/tools/src/c");
        fs::create_dir_all(left.join(&nested)).unwrap();
        let quarantine = store::state(&root, AGENT).join("quarantine");
        fs::create_dir_all(quarantine.join("agent/refs").join(&nested)).unwrap();

        settle(&root, AGENT, shown(&new)).unwrap();

        assert_eq!(fs::read_to_string(&left).unwrap(), "src/c");
        assert!(!quarantine.exists());
        fs::remove_dir_all(&scratch).unwrap();
    }

    // From #3570: directories of the agent's can be deeper than the limit on
    // open files. A server that was killed can leave some in the home that no
    // record names, where a file of the last layer goes, and a call that was
    // killed can leave copies of those that held the agent's refs.
    #[test]
    fn a_move_into_the_home_removes_directories_deeper_than_the_limit_on_open_files() {
        let output = Command::new("sh")
            .args(["-c", "ulimit -n 256 && exec \"$0\" \"$@\""])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "--ignored", "--nocapture"])
            .arg("pending::kept::tests::settle_over_nested_directories")
            .output()
            .unwrap();
        let said = [output.stdout, output.stderr].concat();
        let said = String::from_utf8_lossy(&said);
        assert!(output.status.success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
    }

    // `syncfs` also fails when the disk lost what another program wrote to
    // the same file system, which says nothing of the repository.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_move_into_the_home_goes_on_when_another_program_s_write_was_lost() {
        let trace = std::env::temp_dir().join(format!("ap-kept-lost-{}", std::process::id()));
        let output = Command::new("strace")
            .args(["-f", "-qq", "-e", "trace=syncfs"])
            .args(["-e", "inject=syncfs:error=EIO", "-o"])
            .arg(&trace)
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .args([
                "pending::kept::tests::a_repository_is_whole_wherever_the_move_into_the_home_stops",
                "pending::kept::tests::a_new_repository_shows_where_the_home_hides_the_image",
            ])
            .output()
            .expect("this test runs another under strace, which must be on PATH");
        let traced = fs::read_to_string(&trace);
        let _ = fs::remove_file(&trace);
        let said = [output.stdout, output.stderr].concat();
        let said = String::from_utf8_lossy(&said);
        assert!(output.status.success(), "{said}");
        assert!(said.contains("2 passed"), "{said}");
        let traced = traced.unwrap();
        assert!(traced.contains("EIO"), "{traced}");
    }

    // A destination can move above the last one, or beneath it, where the
    // agent's files are in the way of the new repository.
    // spec(REPO): A repository that the agent keeps hides a new one beneath it.
    #[test]
    fn a_repository_whose_destination_moved_leaves_the_last_one() {
        let scratch = std::env::temp_dir().join(format!("ap-kept-moved-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        let (root, repo) = (scratch.join("store"), scratch.join("repo"));
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join(".gitignore"), "*.log\n").unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        let (above, below) = ("/home/agent/src", "/home/agent/src/tools");
        for (old, new) in [(above, below), (below, above)] {
            for work in [false, true] {
                let digest = layer(&root, &repo, old);
                let state = store::state(&root, AGENT);
                let _ = fs::remove_dir_all(&state);
                let home = crate::store::home(&root, AGENT).unwrap();
                let upper = old.replace("/home/agent", "upper");
                let mut records = String::new();
                for dir in parents(upper.as_bytes()).chain([upper.as_bytes()]) {
                    records += &format!("DIR \"{}\" 755\n", str::from_utf8(dir).unwrap());
                }
                fs::create_dir_all(home.join("tree").join(&upper)).unwrap();
                let file = format!("{upper}/{}", if work { "new" } else { "new.log" });
                fs::write(home.join("tree").join(&file), "new").unwrap();
                records += &format!("FILE \"{file}\" 644\n");
                fs::write(home.join("records"), records).unwrap();
                let at = |path: &str| BTreeMap::from([(path.to_owned(), digest.clone())]);
                let kept = Repositories {
                    shown: at(old),
                    left: BTreeSet::new(),
                };
                kept.write(&state).unwrap();

                settle(&root, AGENT, at(new)).unwrap();
                let records = read_upper(&records::read(&home).unwrap()).unwrap();
                let is_opaque = |path: &str| {
                    let path = path.replace("/home/agent", "upper");
                    let entry = records.entries.get(path.as_bytes());
                    entry.map(|entry| matches!(entry, Entry::Dir { opaque: true, .. }))
                };
                // With no work, nothing of the agent's is at the new path or
                // the last one. With work, the last one is the home's alone,
                // and hides the new one.
                let there = work.then_some(true);
                assert_eq!(is_opaque(old), there, "{old} {new} {work}");
                let hides = (new == above).then_some(there).flatten();
                assert_eq!(is_opaque(new), hides, "{old} {new} {work}");
                if work && new == below {
                    let (seen, _) = view(&records, b"upper/src/tools");
                    assert!(matches!(seen, View::Absent));
                }
            }
        }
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
