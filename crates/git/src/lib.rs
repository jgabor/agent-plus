//! Reads a git repository the way `git` does: loose and packed objects,
//! refs with `packed-refs`, and the index, and its alternates' objects where
//! it is told to. It writes loose objects, packs, and the index of a tree. It
//! reads and writes only SHA-1 repositories.

#![forbid(unsafe_code)]

mod alternates;
mod crc;
mod index;
mod pack;
mod reftable;
mod stream;
mod write;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use miniz_oxide::deflate;

pub use crc::crc32;
pub use index::{IndexEntry, index};
use pack::{Held, Index, Opened, Pack};
use reftable::Reftable;
pub use stream::LEAST;
use stream::{CHUNK, Stream, Total, Why, piece};
pub use write::Packed;

/// An object's SHA-1 name.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Id(pub [u8; 20]);

impl Id {
    /// Parses 40 hex digits, in either case.
    pub fn from_hex(hex: &str) -> Option<Id> {
        let hex = hex.as_bytes();
        if hex.len() != 40 {
            return None;
        }
        let mut id = [0; 20];
        for (byte, pair) in id.iter_mut().zip(hex.chunks(2)) {
            *byte = (digit(pair[0])? << 4) | digit(pair[1])?;
        }
        Some(Id(id))
    }
}

fn hex_id(bytes: &[u8]) -> Option<Id> {
    Id::from_hex(std::str::from_utf8(bytes).ok()?)
}

fn digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// An object's type.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Commit,
    Tree,
    Blob,
    Tag,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Kind::Commit => "commit",
            Kind::Tree => "tree",
            Kind::Blob => "blob",
            Kind::Tag => "tag",
        })
    }
}

/// An object's type and contents.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Object {
    pub kind: Kind,
    pub data: Vec<u8>,
}

impl Object {
    /// The object's name, the SHA-1 of its header and contents.
    pub fn id(&self) -> Id {
        let mut hash = sha1_smol::Sha1::new();
        hash.update(&self.header());
        hash.update(&self.data);
        Id(hash.digest().bytes())
    }

    /// Fails unless its name is `id`.
    fn check(&self, id: &Id) -> Result<(), Error> {
        match self.id() == *id {
            true => Ok(()),
            false => Err(corrupt(format!(
                "object {id} doesn't hold what its name says"
            ))),
        }
    }

    /// `<type> <size>\0`, which comes before the contents.
    fn header(&self) -> Vec<u8> {
        format!("{} {}\0", self.kind, self.data.len()).into_bytes()
    }

    /// The tree and parents a commit names, from the lines that start it,
    /// as git's `parse_commit_buffer` reads them.
    pub fn commit(&self) -> Result<Commit, Error> {
        let bad = || corrupt("a commit has a bad header");
        if self.kind != Kind::Commit {
            return Err(corrupt(format!("a {} isn't a commit", self.kind)));
        }
        let mut lines = self.data.split(|&b| b == b'\n');
        let tree = (lines.next().and_then(|line| line.strip_prefix(b"tree ")))
            .and_then(hex_id)
            .ok_or_else(bad)?;
        let mut parents = Vec::new();
        for line in lines {
            match line.strip_prefix(b"parent ") {
                Some(hex) => parents.push(hex_id(hex).ok_or_else(bad)?),
                None => break,
            }
        }
        Ok(Commit { tree, parents })
    }

    /// The entries of a tree, in its order.
    pub fn entries(&self) -> Result<Vec<TreeEntry>, Error> {
        let bad = || corrupt("a tree has a bad entry");
        if self.kind != Kind::Tree {
            return Err(corrupt(format!("a {} isn't a tree", self.kind)));
        }
        let mut entries = Vec::new();
        let mut rest = &self.data[..];
        while !rest.is_empty() {
            let space = rest.iter().position(|&b| b == b' ').ok_or_else(bad)?;
            let mode = &rest[..space];
            if mode.is_empty() || !mode.iter().all(|b| (b'0'..=b'7').contains(b)) {
                return Err(bad());
            }
            let mode = u32::from_str_radix(std::str::from_utf8(mode).map_err(|_| bad())?, 8)
                .map_err(|_| bad())?;
            rest = &rest[space + 1..];
            let nul = rest.iter().position(|&b| b == 0).ok_or_else(bad)?;
            let name = rest[..nul].to_vec();
            let id = rest.get(nul + 1..nul + 21).ok_or_else(bad)?;
            entries.push(TreeEntry {
                mode,
                name,
                id: Id(id.try_into().map_err(|_| bad())?),
            });
            rest = &rest[nul + 21..];
        }
        Ok(entries)
    }

    /// A tree of `entries`, in the order git keeps them: by name, where a
    /// tree's name ends in `/`.
    pub fn tree(mut entries: Vec<TreeEntry>) -> Object {
        entries.sort_by_cached_key(|entry| {
            let mut key = entry.name.clone();
            if entry.mode == 0o40000 {
                key.push(b'/');
            }
            key
        });
        let mut data = Vec::new();
        for entry in entries {
            data.extend(format!("{:o} ", entry.mode).bytes());
            data.extend(&entry.name);
            data.push(0);
            data.extend(entry.id.0);
        }
        Object {
            kind: Kind::Tree,
            data,
        }
    }

    /// A commit of `tree` with `parents`, whose author and committer are
    /// both `identity`, a name and an email in `<>`, at `time`, in seconds
    /// since the epoch in UTC, with `message`.
    pub fn new_commit(
        tree: Id,
        parents: &[Id],
        identity: &str,
        time: i64,
        message: &str,
    ) -> Object {
        let mut data = format!("tree {tree}\n");
        for parent in parents {
            data.push_str(&format!("parent {parent}\n"));
        }
        data.push_str(&format!("author {identity} {time} +0000\n"));
        data.push_str(&format!("committer {identity} {time} +0000\n\n{message}"));
        Object {
            kind: Kind::Commit,
            data: data.into_bytes(),
        }
    }
}

/// What a commit names in the lines that start it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Commit {
    pub tree: Id,
    pub parents: Vec<Id>,
}

/// One entry of a tree.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TreeEntry {
    /// Its mode, such as `0o100644`, `0o40000` for a tree, or `0o160000`
    /// for a submodule's commit.
    pub mode: u32,
    pub name: Vec<u8>,
    pub id: Id,
}

/// What a ref points at.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Target {
    Object(Id),
    /// Another ref, by its full name.
    Symbolic(String),
}

/// Why a read or a write failed.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The repository holds something git wouldn't read, or an object or a
    /// file larger than the limit.
    Corrupt(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Io(error) => error.fmt(f),
            Error::Corrupt(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Error {
        Error::Io(error)
    }
}

/// How a repository's git directory is read. Each path is beneath it, and can
/// be longer than one call takes. So [`io::ErrorKind::InvalidFilename`] says
/// that a name in it is too long for the host, and never that the path is.
pub trait Reader: Send + Sync {
    /// Opens what is at `path`.
    fn open(&self, path: &Path) -> io::Result<fs::File>;
    /// The names in the directory at `path`.
    fn names(&self, path: &Path) -> io::Result<Vec<OsString>>;
    /// The target of what is at `path`, or `None` if it isn't a symlink.
    fn link(&self, path: &Path) -> io::Result<Option<Vec<u8>>>;
}

/// Reads a git directory by its path, and follows each symlink on the way,
/// as git does.
pub struct ByPath;

impl Reader for ByPath {
    fn open(&self, path: &Path) -> io::Result<fs::File> {
        reach(path, |path| fs::File::open(path))
    }

    fn names(&self, path: &Path) -> io::Result<Vec<OsString>> {
        reach(path, |path| fs::read_dir(path))?
            .map(|entry| Ok(entry?.file_name()))
            .collect()
    }

    fn link(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        reach(path, |path| {
            match fs::symlink_metadata(path)?.is_symlink() {
                true => Ok(Some(fs::read_link(path)?.into_os_string().into_vec())),
                false => Ok(None),
            }
        })
    }
}

/// The length at which a path is too long for one call on Linux.
const PATH_MAX: usize = 4096;

/// The longest name a macOS file system takes.
const NAME_MAX: usize = 255;

/// What `read` gives for `path`. Where that is too long for one call, `read`
/// gets a shorter path to the same place, through a directory that is opened
/// part of the way. Only Linux can do that. Elsewhere, a path that is too long
/// fails with an error that doesn't say that a name in it is.
fn reach<T>(path: &Path, read: impl Fn(&Path) -> io::Result<T>) -> io::Result<T> {
    if !cfg!(target_os = "linux") {
        // macOS counts the targets of the symlinks on the way too, so the
        // length of `path` doesn't tell.
        let is_long = |name: Component| name.as_os_str().len() > NAME_MAX;
        return read(path).map_err(|error| match error.kind() {
            io::ErrorKind::InvalidFilename if !path.components().any(is_long) => {
                io::Error::other("a path is too long to open")
            }
            _ => error,
        });
    }
    if path.as_os_str().len() < PATH_MAX {
        return read(path);
    }
    let mut above = None;
    let mut at = PathBuf::new();
    for name in path.components() {
        let next = at.join(name);
        // The slash that ends it makes anything but a directory fail, where
        // opening a FIFO would wait.
        if next.as_os_str().len() + 1 < PATH_MAX {
            at = next;
            continue;
        }
        let dir = fs::File::open(at.join(""))?;
        at = Path::new("/proc/self/fd").join(dir.as_raw_fd().to_string());
        at.push(name);
        above = Some(dir);
    }
    let found = read(&at);
    drop(above);
    found
}

/// A repository, by its git directory.
pub struct Repository {
    git_dir: PathBuf,
    /// Its own objects.
    own: Store,
    /// Its alternates, found when an object is first looked for, or `None`
    /// if it isn't to follow them.
    alternates: Option<OnceLock<Vec<Store>>>,
    reader: Arc<dyn Reader>,
    /// Whether an object must hold what its name says.
    checked: bool,
    /// The most bytes of contents an object may hold, and the longest that a
    /// pack index, or a file read whole, may be.
    limit: usize,
    total: Total,
    held: Held,
}

/// An object directory, such as `.git/objects`.
struct Store {
    dir: PathBuf,
    /// The packs, found when an object is first looked for in one.
    packs: OnceLock<Found>,
    /// The packs, found again when one of those was first gone, or when an
    /// object was first in none of them and another had been written.
    again: OnceLock<Found>,
}

impl Store {
    fn at(dir: PathBuf) -> Store {
        Store {
            dir,
            packs: OnceLock::new(),
            again: OnceLock::new(),
        }
    }

    /// Where the object named `hex` is, if it is loose.
    fn loose(&self, hex: &str) -> PathBuf {
        self.dir.join(&hex[..2]).join(&hex[2..])
    }
}

/// What a look for the packs found.
struct Found {
    /// When the directory of the packs had last changed before it was last
    /// listed.
    changed: Mutex<Option<(i64, i64)>>,
    /// Every index that was listed, in order.
    indexes: Vec<PathBuf>,
    /// The packs, by the order of their names.
    packs: Vec<Pack>,
    /// An index that was gone before it was read, so that what its pack held
    /// can be in one written since.
    gone: Option<PathBuf>,
}

/// How many symbolic refs `resolve` follows, as git's `SYMREF_MAXDEPTH`.
const MAX_DEPTH: usize = 5;

/// The most that a repository holds of the objects it read last from packs,
/// 96 MiB, as git's `core.deltaBaseCacheLimit`.
const MAX_HELD: usize = 96 << 20;

/// The longest header a loose object can have: `commit `, 20 digits, and NUL.
const MAX_HEADER: usize = 28;

fn corrupt(why: impl Into<String>) -> Error {
    Error::Corrupt(why.into())
}

/// Whether an error opening a path means nothing is there. Nothing can have a
/// name too long for the host.
fn is_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::IsADirectory
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::InvalidFilename
    )
}

/// The file at `path` and its length, or `None` if there is none.
fn open(reader: &dyn Reader, path: &Path) -> Result<Option<(fs::File, u64)>, Error> {
    // A directory where a ref would be, such as `refs/heads/a` beside
    // `refs/heads/a/b`, or a file above one, means there is no such ref.
    let file = match reader.open(path) {
        Ok(file) => file,
        Err(e) if is_missing(&e) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let metadata = file.metadata()?;
    if metadata.is_dir() {
        return Ok(None);
    }
    Ok(Some((file, metadata.len())))
}

/// The file at `path`, or `None` if there is none. A file longer than
/// `limit` is refused before it is read, since a sparse file can say it is
/// any length.
fn read(reader: &dyn Reader, path: &Path, limit: usize) -> Result<Option<Vec<u8>>, Error> {
    let Some((file, len)) = open(reader, path)? else {
        return Ok(None);
    };
    if len > limit as u64 {
        return Err(larger(path));
    }
    // It may have grown since.
    let mut bytes = Vec::with_capacity(len as usize);
    match file
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)
    {
        Ok(_) if bytes.len() > limit => Err(larger(path)),
        Ok(_) => Ok(Some(bytes)),
        Err(e) if is_missing(&e) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The names in the directory `dir` that are UTF-8, or none if there is no
/// such directory.
fn names(dir: &Path) -> Result<Vec<String>, Error> {
    let names = match ByPath.names(dir) {
        Err(e) if is_missing(&e) => return Ok(Vec::new()),
        names => names?,
    };
    let names = names.into_iter().filter_map(|name| name.into_string().ok());
    Ok(names.collect())
}

/// Why the file at `path` is refused.
fn larger(path: &Path) -> Error {
    corrupt(format!("{} is larger than the limit", path.display()))
}

/// A loose object's zlib stream, inflated as far as its header. It is
/// inflated a piece at a time, so it holds one piece of the file, and never
/// more of the object than its header says.
struct Loose<'a> {
    stream: Stream<'a>,
    kind: Kind,
    size: usize,
    /// What was inflated past the header.
    rest: Vec<u8>,
    ended: bool,
}

impl<'a> Loose<'a> {
    /// Inflates `file`, `len` bytes long, which holds the object named
    /// `hex`, as far as its header.
    fn header(
        file: &'a fs::File,
        len: u64,
        hex: &str,
        total: &'a Total,
    ) -> Result<Loose<'a>, Error> {
        let mut stream = Stream::new(file, 0, len, len.min(CHUNK) as usize, total);
        let mut head = [0; MAX_HEADER];
        let mut filled = 0;
        loop {
            let (written, ended) = stream.next(&mut head[filled..]).map_err(|why| match why {
                Why::Other(error) => error,
                Why::Short => corrupt(format!("{hex} has a bad header")),
                Why::NotZlib => corrupt(format!("{hex} isn't zlib")),
            })?;
            filled += written;
            if let Some((kind, size, header)) = parse_header(&head[..filled]) {
                return Ok(Loose {
                    stream,
                    kind,
                    size,
                    rest: head[header..filled].to_vec(),
                    ended,
                });
            }
            if ended || filled == MAX_HEADER {
                return Err(corrupt(format!("{hex} has a bad header")));
            }
        }
    }

    /// The first `len` bytes of the contents, or all of them, which must then
    /// be as long as the header says. It inflates no more than it takes to have
    /// those.
    fn contents(self, hex: &str, len: usize) -> Result<Vec<u8>, Error> {
        let Loose {
            mut stream,
            size,
            rest,
            mut ended,
            ..
        } = self;
        let longer = || corrupt(format!("{hex} is longer than its header says"));
        if rest.len() > size {
            return Err(longer());
        }
        // The size bounds the output, but isn't trusted with an allocation.
        let mut data = Vec::with_capacity(size.min(len).min(1 << 20));
        data.extend_from_slice(&rest);
        let mut output = vec![0; piece(size)];
        while !ended && data.len() < len {
            let written;
            (written, ended) = stream.next(&mut output).map_err(|why| match why {
                Why::Other(error) => error,
                Why::Short => corrupt(format!("{hex} is shorter than its header says")),
                Why::NotZlib => corrupt(format!("{hex} isn't zlib")),
            })?;
            // Checked before the contents grow, so they never hold more.
            if written > size - data.len() {
                return Err(longer());
            }
            data.extend_from_slice(&output[..written]);
        }
        if data.len() < size.min(len) {
            return Err(corrupt(format!("{hex} is shorter than its header says")));
        }
        data.truncate(len);
        Ok(data)
    }
}

impl Repository {
    /// The repository whose git directory is `git_dir`, such as `.git`.
    pub fn at(git_dir: impl Into<PathBuf>) -> Repository {
        let git_dir = git_dir.into();
        Repository {
            own: Store::at(git_dir.join("objects")),
            git_dir,
            alternates: None,
            reader: Arc::new(ByPath),
            checked: false,
            limit: usize::MAX,
            total: Total::new(u64::MAX),
            held: Held::default(),
        }
    }

    /// The same repository, whose objects, packs, and refs `reader` reads.
    /// [`Repository::commits`], [`Repository::contains`], and what lists the
    /// refs still look for loose files by their paths, and follow symlinks
    /// there. An object whose contents don't have its name is refused as
    /// corrupt. The objects it read last from packs are held, up to 96 MiB,
    /// so that a delta against one of them doesn't read the chain beneath it
    /// again.
    pub fn read_by(self, reader: Arc<dyn Reader>) -> Repository {
        Repository {
            reader,
            checked: true,
            held: Held::new(MAX_HELD),
            ..self
        }
    }

    /// The same repository, refusing as corrupt an object whose contents are
    /// larger than `limit` bytes. A loose object or a pack entry larger than
    /// that is refused before it is inflated past its header, and a delta
    /// whose result is larger is refused before it is applied. A chain of
    /// deltas is applied one delta at a time, so reading an object holds no
    /// more than a piece of its file, its base, one delta, and itself, besides
    /// what [`Repository::read_by`] holds. A pack index, or a file read whole,
    /// `packed-refs` or a loose ref, is refused as corrupt when it is longer
    /// than `limit` too, and so are the pack indexes, before any is read, when
    /// they are longer than that in all. Without a limit, an object can be as
    /// large as its header says, and a file as long as it says.
    pub fn with_limit(self, limit: usize) -> Repository {
        Repository { limit, ..self }
    }

    /// The same repository, refusing as corrupt a read of an object that would
    /// take what its reads take from now on past `total` bytes. An object
    /// takes its size. One that a pack holds as a delta also takes the size of
    /// each delta in its chain, and of what each is applied to, down to the
    /// first of those that [`Repository::read_by`] holds. Each of these takes
    /// at least 16 KiB, and 4 KiB more for each block of its zlib stream after
    /// the first. The sizes that start a delta are read before the rest of it,
    /// so the blocks up to them take that twice. An object is refused for its
    /// sizes before any of it is applied, or inflated past the first 32 KiB of
    /// each of its deltas, where those are.
    pub fn with_total(self, total: u64) -> Repository {
        let total = Total::new(total);
        Repository { total, ..self }
    }

    /// The same repository, with the objects of its alternates too, as git
    /// finds them. An alternate can be anywhere on the host, so this is only
    /// for a repository that no agent wrote. The alternates are found once,
    /// and [`Repository::with_limit`] limits the pack indexes of each apart.
    pub fn with_alternates(self) -> Repository {
        Repository {
            alternates: Some(OnceLock::new()),
            ..self
        }
    }

    /// Where its objects are: its own, and then its alternates.
    fn stores(&self) -> impl Iterator<Item = &Store> {
        let found = self.alternates.as_ref().map(|found| {
            found.get_or_init(|| {
                let found = alternates::alternates(&*self.reader, &self.own.dir);
                found.into_iter().map(Store::at).collect()
            })
        });
        std::iter::once(&self.own).chain(found.into_iter().flatten())
    }

    /// The directories its objects are in: its own, and then its alternates.
    pub fn object_dirs(&self) -> impl Iterator<Item = &Path> {
        self.stores().map(|store| &*store.dir)
    }

    /// The object named `id`, loose or packed, or `None` if there is none.
    pub fn object(&self, id: &Id) -> Result<Option<Object>, Error> {
        let object = match self.loose_object(id)? {
            Some(object) => Some(object),
            None => self.packed_object(id)?,
        };
        if let Some(object) = object.as_ref().filter(|_| self.checked) {
            object.check(id)?;
        }
        Ok(object)
    }

    /// The object named `id` from the first pack that holds it, or `None`
    /// if no pack does. It finds the packs once, and once more when one is
    /// gone, or when none holds the object and another has been written. A
    /// pack written after that needs a new `Repository`. A bad index or pack
    /// is an error, where git would skip it.
    pub fn packed_object(&self, id: &Id) -> Result<Option<Object>, Error> {
        self.packed(id, |pack, offset| {
            pack.read(offset, self.limit, &self.total, &self.held)
        })
    }

    /// What `read` gives for the object named `id`, from the first pack that
    /// holds it and its offset there, or `None` if no pack does.
    fn packed<T>(
        &self,
        id: &Id,
        read: impl Fn(&Opened, u64) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        self.look_up(id, |index, offset| match index.opened()? {
            Some(opened) => read(&opened, offset).map(Some),
            None => Ok(None),
        })
    }

    /// What `read` gives for the object named `id`, from the index of the
    /// first pack that holds it and its offset there, or `None` if no pack
    /// does.
    fn look_up<T>(
        &self,
        id: &Id,
        read: impl Fn(Index, u64) -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        for store in self.stores() {
            if let Some(found) = self.look_up_in(store, id, &read)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// What [`Repository::look_up`] gives from the packs of `store`. `read`
    /// gives `None` if the pack is gone. Git removes a pack and its index once
    /// another holds its objects, and a loose object once a pack holds it. So
    /// when a pack or its index is gone, or no pack holds the object and there
    /// is an index that wasn't listed, the packs are found again. That is done
    /// once, so an agent that keeps packing can't keep the read going.
    fn look_up_in<T>(
        &self,
        store: &Store,
        id: &Id,
        read: impl Fn(Index, u64) -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        // The last pack that held it and is gone, and the last index that is
        // gone, whose pack may have. Only the packs found last tell whether
        // one of those still matters.
        let mut gone = None;
        let mut unread = None;
        for found in [&store.packs, &store.again] {
            let found = self.find(store, found)?;
            unread = found.gone.as_ref();
            for pack in &found.packs {
                if !pack.may_hold(id) {
                    continue;
                }
                let Some(mut index) = pack.index()? else {
                    unread = Some(&pack.path);
                    continue;
                };
                if let Some(offset) = index.find(id)? {
                    match read(index, offset)? {
                        Some(read) => return Ok(Some(read)),
                        None => gone = Some(&pack.path),
                    }
                }
            }
            if gone.or(unread).is_none()
                && store.again.get().is_none()
                && !self.has_new_index(store, found)?
            {
                break;
            }
        }
        match unread.or(gone) {
            Some(path) => Err(corrupt(format!("{} is gone", path.display()))),
            None => Ok(None),
        }
    }

    /// The type of the object named `id`, loose or packed, or `None` if
    /// there is none. It reads only a loose object's header, and only the
    /// headers of a packed object's chain of deltas.
    pub fn kind(&self, id: &Id) -> Result<Option<Kind>, Error> {
        let hex = id.to_string();
        if let Some((file, len)) = self.open_loose(&hex)? {
            return Loose::header(&file, len, &hex, &self.total).map(|loose| Some(loose.kind));
        }
        self.packed(id, |pack, offset| pack.kind(offset))
    }

    /// The name of every commit, loose or packed, whether or not a ref
    /// leads to it. It reads what [`Repository::kind`] reads of each object.
    pub fn commits(&self) -> Result<BTreeSet<Id>, Error> {
        let mut commits = BTreeSet::new();
        let gone = |path: &Path| corrupt(format!("{} is gone", path.display()));
        for store in self.stores() {
            let found = self.find(store, &store.packs)?;
            if let Some(index) = &found.gone {
                return Err(gone(index));
            }
            for pack in &found.packs {
                let opened = pack.opened()?.ok_or_else(|| gone(&pack.path))?;
                commits.extend(opened.commits()?);
            }
            for dir in names(&store.dir)? {
                // `pack` and `info` hold no loose object.
                if dir.len() != 2 {
                    continue;
                }
                for name in names(&store.dir.join(&dir))? {
                    if let Some(id) = Id::from_hex(&format!("{dir}{name}"))
                        && self.kind(&id)? == Some(Kind::Commit)
                    {
                        commits.insert(id);
                    }
                }
            }
        }
        Ok(commits)
    }

    /// Whether the repository has the object named `id`, loose or packed,
    /// without reading it.
    pub fn contains(&self, id: &Id) -> Result<bool, Error> {
        let hex = id.to_string();
        let mut stores = self.stores();
        if stores.any(|store| fs::symlink_metadata(store.loose(&hex)).is_ok()) {
            return Ok(true);
        }
        Ok(self.look_up(id, |_, _| Ok(Some(())))?.is_some())
    }

    /// What `found` holds of the packs of `store`, which are found now if they
    /// weren't before.
    fn find<'a>(&self, store: &Store, found: &'a OnceLock<Found>) -> Result<&'a Found, Error> {
        if let Some(found) = found.get() {
            return Ok(found);
        }
        let packs = self.find_packs(&store.dir.join("pack"))?;
        Ok(found.get_or_init(|| packs))
    }

    /// The path of every index in `dir`, in order.
    fn indexes(&self, dir: &Path) -> Result<Vec<PathBuf>, Error> {
        let names = match self.reader.names(dir) {
            Ok(names) => names,
            Err(e) if is_missing(&e) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut indexes = Vec::new();
        for name in names {
            let path = dir.join(name);
            if path.extension().is_some_and(|e| e == "idx") {
                indexes.push(path);
            }
        }
        indexes.sort();
        Ok(indexes)
    }

    /// Whether `store` has an index that wasn't listed when `found` was. Most
    /// objects that aren't in one repository are in another, so a lookup that
    /// finds nothing doesn't alone mean that git has packed anything. An agent
    /// can fill the directory with files that no limit counts, so it is listed
    /// once each time it changes.
    fn has_new_index(&self, store: &Store, found: &Found) -> Result<bool, Error> {
        let dir = store.dir.join("pack");
        let mut last = found.changed.lock().expect("no holder panics");
        let changed = self.changed(&dir);
        if changed == *last {
            return Ok(false);
        }
        let now = self.indexes(&dir)?;
        let is_new = |index: &PathBuf| found.indexes.binary_search(index).is_err();
        if now.iter().any(is_new) {
            return Ok(true);
        }
        *last = changed;
        Ok(false)
    }

    /// When what is in `dir` last changed, or `None` if there is no `dir`. An
    /// agent can't set this time, as it can the time of the last write.
    fn changed(&self, dir: &Path) -> Option<(i64, i64)> {
        let metadata = self.reader.open(dir).ok()?.metadata().ok()?;
        Some((metadata.ctime(), metadata.ctime_nsec()))
    }

    /// Every pack with an index in `dir`. An index with no pack is left out,
    /// as git leaves it out.
    fn find_packs(&self, dir: &Path) -> Result<Found, Error> {
        // Every index with a pack is measured before any is read, since a
        // sparse file can say it is any length.
        let mut all: u64 = 0;
        let mut measured = Vec::new();
        let mut left_out = Vec::new();
        let changed = self.changed(dir);
        let indexes = self.indexes(dir)?;
        for index in &indexes {
            if open(&*self.reader, &index.with_extension("pack"))?.is_some()
                && let Some((_, len)) = open(&*self.reader, index)?
            {
                if len > self.limit as u64 {
                    return Err(larger(index));
                }
                all = all.saturating_add(len);
                measured.push(index);
            } else {
                left_out.push(index);
            }
        }
        if all > self.limit as u64 {
            let why = "are larger than the limit in all";
            return Err(corrupt(format!(
                "the pack indexes in {} {why}",
                dir.display()
            )));
        }
        // An index may have grown since, so each is read within what the
        // ones before it left.
        let mut left = self.limit;
        let mut packs = Vec::new();
        for index in measured {
            match Pack::open(index, left, &self.reader)? {
                Some(pack) => {
                    left -= pack.len as usize;
                    packs.push(pack);
                }
                None => left_out.push(index),
            }
        }
        // Git removes an index before its pack, so one with no pack is still
        // there, unless both were removed since they were listed.
        let gone = match left_out.is_empty() {
            true => None,
            false => {
                let now = self.indexes(dir)?;
                let is_gone = |index: &&PathBuf| now.binary_search(index).is_err();
                left_out.into_iter().rfind(is_gone).cloned()
            }
        };
        Ok(Found {
            changed: Mutex::new(changed),
            indexes,
            packs,
            gone,
        })
    }

    /// The file of the loose object named `hex` and its length, or `None` if
    /// there is no loose object.
    fn open_loose(&self, hex: &str) -> Result<Option<(fs::File, u64)>, Error> {
        for store in self.stores() {
            if let Some(found) = open(&*self.reader, &store.loose(hex))? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// The loose object named `id`, or `None` if there is no loose object.
    pub fn loose_object(&self, id: &Id) -> Result<Option<Object>, Error> {
        self.loose_start(id, usize::MAX, self.limit)
    }

    /// The loose object named `id`, cut to the first `len` bytes of its
    /// contents, or `None` if there is no loose object. One larger than `limit`
    /// is refused.
    fn loose_start(&self, id: &Id, len: usize, limit: usize) -> Result<Option<Object>, Error> {
        let hex = id.to_string();
        let Some((file, file_len)) = self.open_loose(&hex)? else {
            return Ok(None);
        };
        let loose = Loose::header(&file, file_len, &hex, &self.total)?;
        if loose.size > limit {
            return Err(corrupt(format!("{hex} is larger than the limit")));
        }
        self.total.take(loose.size)?;
        let kind = loose.kind;
        let data = loose.contents(&hex, len)?;
        Ok(Some(Object { kind, data }))
    }

    /// The object named `id`, loose or packed, cut to the first `len` bytes of
    /// its contents, or `None` if there is none. It reads one that is larger
    /// than [`Repository::with_limit`] allows, because it holds no more of it,
    /// or of what a delta is applied to, than those bytes need. What they don't
    /// need isn't read, so nothing checks it, or that the object holds what
    /// its name says.
    pub fn object_start(&self, id: &Id, len: usize) -> Result<Option<Object>, Error> {
        match self.loose_start(id, len, usize::MAX)? {
            Some(object) => Ok(Some(object)),
            None => self.packed(id, |pack, offset| pack.start(offset, len, &self.total)),
        }
    }

    /// Writes `object` as a loose object, and returns its name. It writes a
    /// temporary file beside the object and links it into place, as git does,
    /// so a reader never sees half an object. An object that already exists,
    /// loose or packed, is left as it was, even one another writer puts there
    /// first.
    pub fn write(&self, object: &Object) -> Result<Id, Error> {
        let id = object.id();
        if self.contains(&id)? {
            return Ok(id);
        }
        let hex = id.to_string();
        let dir = self.own.dir.join(&hex[..2]);
        fs::create_dir_all(&dir)?;
        let mut raw = object.header();
        raw.extend_from_slice(&object.data);
        // As git does, because some contents take ten times as long at the
        // usual level.
        let compressed = deflate::compress_to_vec_zlib(&raw, 1);
        let (temp, mut file) = temp_file(&dir)?;
        let written = file
            .write_all(&compressed)
            .and_then(|()| file.sync_all())
            .and_then(|()| match fs::hard_link(&temp, dir.join(&hex[2..])) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                linked => linked,
            });
        let removed = fs::remove_file(&temp);
        written.and(removed)?;
        Ok(id)
    }

    /// The ref named `name`, as [`Refs::find`] finds it.
    pub fn find_ref(&self, name: &str) -> Result<Option<Target>, Error> {
        Refs::open(&|path| self.file(path), self.limit)?.find(name)
    }

    /// The object that `name` points at, through any symbolic refs.
    pub fn resolve(&self, name: &str) -> Result<Option<Id>, Error> {
        Refs::open(&|path| self.file(path), self.limit)?.resolve(name)
    }

    /// Every ref under `refs/`, wherever it is kept, sorted by name, each once.
    /// Like `git for-each-ref`, it leaves out a ref it can't read. A ref
    /// whose name isn't UTF-8 is left out too. Git writes `packed-refs`
    /// sorted and with each name once; given one that isn't, git lists it in
    /// file order, and this lists the last record of each name, in order.
    pub fn refs(&self) -> Result<Vec<(String, Target)>, Error> {
        let files = |path: &str| self.file(path);
        let refs = Refs::open(&files, self.limit)?;
        let found = match &refs.tables {
            Some(tables) => tables.refs()?,
            None => self.refs_in_files(&refs, false)?,
        };
        // A ref that leads nowhere, or to the null id, is left out, as git
        // leaves it out.
        let mut listed = Vec::new();
        for (name, target) in found {
            let id = match &target {
                Target::Object(id) => *id,
                Target::Symbolic(_) => match refs.resolve(&name) {
                    Ok(Some(id)) => id,
                    Ok(None) | Err(Error::Corrupt(_)) => continue,
                    Err(error) => return Err(error),
                },
            };
            if id != Id([0; 20]) {
                listed.push((name, target));
            }
        }
        Ok(listed)
    }

    /// Every ref under `refs/`, by name, as [`Repository::refs`] finds them,
    /// with those that lead nowhere too. It follows none, so it reads each
    /// file once, and a broken loose ref is an error.
    pub fn stored_refs(&self) -> Result<BTreeMap<String, Target>, Error> {
        let files = |path: &str| self.file(path);
        let refs = Refs::open(&files, self.limit)?;
        match &refs.tables {
            Some(tables) => tables.refs(),
            None => self.refs_in_files(&refs, true),
        }
    }

    /// Every ref that `refs` finds under `refs/`, loose and packed, by name.
    /// A broken loose one is an error if `strict`, and left out otherwise.
    fn refs_in_files(&self, refs: &Refs, strict: bool) -> Result<BTreeMap<String, Target>, Error> {
        let mut found: BTreeMap<String, Target> = (refs.packed()?.into_iter())
            .map(|(name, id)| (name, Target::Object(id)))
            .collect();
        let mut loose = Vec::new();
        self.loose_refs("refs", &mut loose)?;
        for name in loose {
            match refs.find(&name) {
                Ok(Some(target)) => {
                    found.insert(name, target);
                }
                Err(error) if strict => return Err(error),
                // A broken loose ref still hides the packed one.
                Ok(None) | Err(Error::Corrupt(_)) => {
                    found.remove(&name);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(found)
    }

    /// What the git directory holds at `path`. Only where a loose ref would
    /// be is a symlink read as itself. Git follows any other.
    fn file(&self, path: &str) -> Result<Option<Content>, Error> {
        let at = self.git_dir.join(path);
        if check_name(path).is_ok() {
            match self.reader.link(&at) {
                Ok(Some(target)) => return Ok(Some(Content::Link(target))),
                Ok(None) => {}
                Err(e) if is_missing(&e) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(read(&*self.reader, &at, self.limit)?.map(Content::File))
    }

    /// The name of every loose ref under `dir`. A file whose name git
    /// wouldn't take as a ref, such as a lock, isn't one.
    fn loose_refs(&self, dir: &str, out: &mut Vec<String>) -> Result<(), Error> {
        let entries = match fs::read_dir(self.git_dir.join(dir)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            let Some(file) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let name = format!("{dir}/{file}");
            if entry.file_type()?.is_dir() {
                self.loose_refs(&name, out)?;
            } else if entry.file_type()?.is_file() && check_name(&name).is_ok() {
                // Like `git for-each-ref`, it lists no symlink.
                out.push(name);
            }
        }
        Ok(())
    }
}

/// What a git directory holds at a path: a regular file's contents, or a
/// symlink's target.
pub enum Content {
    File(Vec<u8>),
    Link(Vec<u8>),
}

/// Gives what a git directory holds at a path in it, or `None` if there is
/// neither a regular file nor a symlink there.
pub type Files<'a> = dyn Fn(&str) -> Result<Option<Content>, Error> + 'a;

/// The refs of a git directory, from its loose files and `packed-refs`, or
/// from its reftable.
pub struct Refs<'a> {
    files: &'a Files<'a>,
    tables: Option<Reftable>,
}

impl<'a> Refs<'a> {
    /// The refs of the git directory that `files` reads. A reftable is
    /// refused as corrupt when its tables are longer than `limit` bytes in
    /// all, and so are the names in it, each in full.
    pub fn open(files: &'a Files<'a>, limit: usize) -> Result<Refs<'a>, Error> {
        let tables = Reftable::open(files, limit)?;
        Ok(Refs { files, tables })
    }

    /// The ref named `name`, which is `HEAD` or a full name under `refs/`.
    /// A symlink in place of a loose ref is a symbolic ref, as git once
    /// wrote them, and must point under `refs/`.
    pub fn find(&self, name: &str) -> Result<Option<Target>, Error> {
        check_name(name)?;
        if let Some(tables) = &self.tables {
            return tables.find(name);
        }
        match (self.files)(name)? {
            Some(Content::File(contents)) => parse_loose_ref(name, &contents).map(Some),
            Some(Content::Link(target)) => match String::from_utf8(target) {
                Ok(target) if is_ref_name(&target) => Ok(Some(Target::Symbolic(target))),
                _ => Err(corrupt(format!("{name} links outside refs/"))),
            },
            None => Ok(self.packed()?.remove(name).map(Target::Object)),
        }
    }

    /// The object that `name` points at, through any symbolic refs.
    pub fn resolve(&self, name: &str) -> Result<Option<Id>, Error> {
        let mut next = name.to_string();
        for _ in 0..MAX_DEPTH {
            match self.find(&next)? {
                None => return Ok(None),
                Some(Target::Object(id)) => return Ok(Some(id)),
                Some(Target::Symbolic(target)) => next = target,
            }
        }
        Err(corrupt(format!(
            "{name} is too deep a chain of symbolic refs"
        )))
    }

    /// The refs in `packed-refs` under `refs/`, by name.
    fn packed(&self) -> Result<BTreeMap<String, Id>, Error> {
        match (self.files)("packed-refs")? {
            Some(Content::File(contents)) => parse_packed_refs(&contents),
            _ => Ok(BTreeMap::new()),
        }
    }
}

/// The refs under `refs/` that `contents`, a `packed-refs` file, holds, by
/// name. It parses records as git's `next_record` does: an id, one
/// whitespace byte other than a newline, and a name up to a newline, with an
/// optional `^` line that peels it. A name git calls dangerous refuses the
/// file, and any other bad name is left out.
fn parse_packed_refs(contents: &[u8]) -> Result<BTreeMap<String, Id>, Error> {
    let mut refs = BTreeMap::new();
    let mut rest = contents;
    let mut sorted = false;
    if let Some(traits) = rest.strip_prefix(b"# pack-refs with: ") {
        let eol = traits.iter().position(|&b| b == b'\n');
        let eol = eol.ok_or_else(|| corrupt("packed-refs has an unterminated header"))?;
        sorted = traits[..eol].split(|&b| b == b' ').any(|t| t == b"sorted");
        rest = &traits[eol + 1..];
    }
    // A file that doesn't say it is sorted, git sorts first, and that
    // takes every line but a `^` one to be long enough for a record.
    if !sorted {
        let mut lines = rest.split(|&b| b == b'\n');
        while let Some(line) = lines.next() {
            if line.is_empty() && lines.clone().next().is_none() {
                break;
            }
            if line.len() < 42 {
                return Err(corrupt("packed-refs has a short line"));
            }
            if lines
                .clone()
                .next()
                .is_some_and(|next| next.starts_with(b"^"))
            {
                lines.next();
            }
        }
    }
    while !rest.is_empty() {
        let bad = || corrupt("packed-refs has a bad line");
        // Git finds records by line, so the space can't be a newline.
        if rest.len() < 42 || !is_git_space(rest[40]) || rest[40] == b'\n' {
            return Err(bad());
        }
        let id = hex_id(&rest[..40]).ok_or_else(bad)?;
        rest = &rest[41..];
        let eol = rest.iter().position(|&b| b == b'\n');
        let eol = eol.ok_or_else(|| corrupt("packed-refs ends without a newline"))?;
        let name = &rest[..eol];
        rest = &rest[eol + 1..];
        if name.contains(&0) || (!format_ok(name) && !is_safe(name)) {
            return Err(corrupt("packed-refs holds a dangerous name"));
        }
        if let Some(peeled) = rest.strip_prefix(b"^") {
            if peeled.len() < 41 || hex_id(&peeled[..40]).is_none() || peeled[40] != b'\n' {
                return Err(bad());
            }
            rest = &peeled[41..];
        }
        // A name that isn't UTF-8 can't be asked for, so it is left out.
        if let Ok(name) = std::str::from_utf8(name)
            && name.starts_with("refs/")
            && format_ok(name.as_bytes())
        {
            refs.insert(name.to_string(), id);
        }
    }
    Ok(refs)
}

/// A new file in `dir`, named as git names its temporary objects, and
/// read-only once closed, as git leaves an object.
fn temp_file(dir: &Path) -> io::Result<(PathBuf, fs::File)> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("tmp_obj_{}_{n}", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// The type, the declared size, and the header's length, NUL included, of
/// `<type> <size>\0`. Like git, it takes no leading zero in the size.
fn parse_header(bytes: &[u8]) -> Option<(Kind, usize, usize)> {
    let nul = bytes.iter().position(|&b| b == 0)?;
    let header = std::str::from_utf8(&bytes[..nul]).ok()?;
    let (kind, size) = header.split_once(' ')?;
    let kind = match kind {
        "commit" => Kind::Commit,
        "tree" => Kind::Tree,
        "blob" => Kind::Blob,
        "tag" => Kind::Tag,
        _ => return None,
    };
    if size.is_empty() || !size.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if size.len() > 1 && size.starts_with('0') {
        return None;
    }
    Some((kind, size.parse().ok()?, nul + 1))
}

/// Whether git's `refname_is_safe` takes `name`: under `refs/` with no
/// empty, `.`, or `..` component, or else only capitals and underscores.
fn is_safe(name: &[u8]) -> bool {
    match name.strip_prefix(b"refs/") {
        Some(rest) => rest
            .split(|&b| b == b'/')
            .all(|component| !matches!(component, b"" | b"." | b"..")),
        None => !name.is_empty() && name.iter().all(|&b| b.is_ascii_uppercase() || b == b'_'),
    }
}

/// The bytes git's `isspace` takes as whitespace.
fn is_git_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// What a loose ref file says: 40 hex digits, or `ref:` and another ref.
fn parse_loose_ref(name: &str, contents: &[u8]) -> Result<Target, Error> {
    let bad = || corrupt(format!("{name} isn't a ref"));
    // As git's `refs_read_raw_ref` does: trim whitespace from the end of
    // the file, then read what is left as a C string, to its first NUL.
    let end = contents.iter().rposition(|&b| !is_git_space(b));
    let contents = &contents[..end.map_or(0, |end| end + 1)];
    let contents = match contents.iter().position(|&b| b == 0) {
        Some(nul) => &contents[..nul],
        None => contents,
    };
    if let Some(target) = contents.strip_prefix(b"ref:") {
        let start = target.iter().position(|&b| !is_git_space(b));
        let target = &target[start.unwrap_or(target.len())..];
        let target = std::str::from_utf8(target).map_err(|_| bad())?;
        check_name(target)?;
        return Ok(Target::Symbolic(target.to_string()));
    }
    // Git reads the id, and takes anything after it that starts with
    // whitespace.
    let id = contents.get(..40).and_then(hex_id).ok_or_else(bad)?;
    match contents.get(40) {
        None => Ok(Target::Object(id)),
        Some(&b) if is_git_space(b) => Ok(Target::Object(id)),
        Some(_) => Err(bad()),
    }
}

/// Whether `name` is a full name under `refs/` that `git check-ref-format`
/// accepts, so that it reaches nowhere outside a git directory.
pub fn is_ref_name(name: &str) -> bool {
    name.starts_with("refs/") && format_ok(name.as_bytes())
}

/// Refuses a name that isn't `HEAD` or a [`is_ref_name`], so no name reaches
/// outside the git directory.
fn check_name(name: &str) -> Result<(), Error> {
    if name == "HEAD" || is_ref_name(name) {
        return Ok(());
    }
    Err(corrupt(format!("{name:?} isn't a ref name")))
}

/// Whether git's `check_refname_format` takes `name`, allowing one level.
fn format_ok(name: &[u8]) -> bool {
    if name == b"@" || name.ends_with(b".") {
        return false;
    }
    if name.windows(2).any(|pair| pair == b".." || pair == b"@{") {
        return false;
    }
    let forbidden = |b: u8| b < 0x20 || b == 0x7f || b" ~^:?*[\\".contains(&b);
    if name.iter().any(|&b| forbidden(b)) {
        return false;
    }
    name.split(|&b| b == b'/').all(|component| {
        !component.is_empty() && !component.starts_with(b".") && !component.ends_with(b".lock")
    })
}
