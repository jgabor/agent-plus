//! Turns what an `ADD` copies into a layer, by SPEC.md's `### ADD`: the
//! layer's key, and its EROFS image. A local `SKILL`, `MCP`, or `PLUGIN`
//! source is captured the same way, by SPEC.md's `### SKILL`, `### MCP`, and
//! `### PLUGIN`.
//!
//! The key and the image come from the same bytes. Files stay in memory while
//! they fit in [`MAX_HELD`] in all. Any other file is a [`HostFile`],
//! which is read once for the key, and again when its bytes are needed, and
//! has to be the same then. A directory is walked through the handles it
//! opens, one name at a time, and a symlink inside it is never followed.
//!
//! A `PLUGIN` or an `MCP` with a remote source is read the same way from the
//! commit's tree, which [`crate::source`] reads. A file of it that nothing
//! here looks at stays the name of its blob, which the key takes in place of
//! its bytes, and is read only as the image is written. So is a plugin in
//! another repository, which an entry of a marketplace names.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, OsStr};
use std::fmt;
use std::fs::File;
use std::io::{self, Cursor, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use agentfile::{Add, Harness};
use extensions::plugin::{Body, CLAUDE_CODE, Plugin};
use graviola::hashing::sha2::Sha256Context;

use crate::adapter::plugin::Places;
use crate::gitignore::Gitignore;
use crate::paths::HostPath;
use crate::pending::{beneath, join};
use crate::source::{self, Blobs, Budget, Fetched, Tree};

/// The mode of a directory the guest path needs above the content.
const PARENT: u16 = 0o755;
/// The permission bits a layer keeps. A setuid or setgid bit would give the
/// file's owner or group to whoever runs it, and a sticky bit isn't asked for.
const PERMISSIONS: u16 = 0o777;

/// The most bytes of files on the host that a layer holds in memory from
/// when they are read until it is written.
const MAX_HELD: u64 = 16 << 20;

/// The most bytes in all of the files on the host that have to be in memory
/// whole: each `.gitignore`, and each file that `ap` may change for the
/// harness.
const MAX_WHOLE: u64 = 16 << 20;

/// The most bytes of one file that an EROFS image holds.
const MAX_FILE: u64 = u32::MAX as u64;

/// The guest user `agent`, who owns what a layer puts in its home.
pub const AGENT: erofs::Owner = erofs::Owner {
    uid: guest::agent::ID as u16,
    gid: guest::agent::ID as u16,
};

/// Who owns what a layer puts at `path`, which is relative to the root of
/// the image: `agent` in its home, and root elsewhere.
pub fn owner(path: &[u8]) -> erofs::Owner {
    let home = guest::agent::HOME.trim_start_matches('/').as_bytes();
    if within(path, home) {
        AGENT
    } else {
        erofs::Owner::ROOT
    }
}

/// Whether `path` is `dir` or inside it.
fn within(path: &[u8], dir: &[u8]) -> bool {
    path == dir || beneath(path, dir)
}

/// A file or object that was longer than the byte limit passed to a read.
#[derive(Debug)]
struct PastSize(String);

impl fmt::Display for PastSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PastSize {}

/// The `not checked` reason (without its `not checked: ` prefix) carried by
/// `error`, if `error` means a file or object exceeded the byte limit.
pub fn past_size(error: &io::Error) -> Option<&str> {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<PastSize>())
        .map(|past| past.0.as_str())
}

/// An error for a file or object that exceeded the byte limit, carrying
/// `message` as its `not checked` reason (without its `not checked: ` prefix).
pub(crate) fn past_size_error(message: String) -> io::Error {
    io::Error::other(PastSize(message))
}

/// What a `not checked` warning says when `what` is longer than `limit` bytes.
pub fn over_limit(what: &str, limit: usize) -> String {
    format!(
        "{what} is over {} MiB, the most that `ap lint` reads",
        limit >> 20
    )
}

/// What one `ADD`, `SKILL`, `MCP`, or `PLUGIN` puts in the image.
pub struct Layer {
    /// Where the content lands, relative to the root of the image.
    content: Vec<u8>,
    /// The SHA-256 of the instruction, its arguments as written, the guest
    /// path, every name, mode, symlink target, and file hash it read, every
    /// `.gitignore` it read, and the owner each entry gets, in lowercase
    /// hex. Times and owners on the host don't count.
    pub key: String,
    /// One line for each special file that was skipped.
    pub warnings: Vec<String>,
    /// The name of each skill that a `SKILL` layer installs, in the order
    /// they were found, with as much of its `SKILL.md` as `ap lint` reads.
    pub texts: Vec<(String, Vec<u8>)>,
    root: BTreeMap<Vec<u8>, Entry>,
    /// What reads the [`Data::Blob`]s of a `PLUGIN` or an `MCP`, when it has
    /// any.
    blobs: Option<Blobs>,
}

#[derive(Clone)]
pub(crate) enum Entry {
    Dir(u16, BTreeMap<Vec<u8>, Entry>),
    File(u16, Data),
    Symlink(Data),
}

/// What a file holds, or a symlink names.
#[derive(Clone)]
pub(crate) enum Data {
    Read(Vec<u8>),
    /// A file that is too large for the layer to hold beside its others.
    Host(Rc<HostFile>),
    /// The blob that has the bytes, in a repository that a `PLUGIN` or an
    /// `MCP` reads.
    Blob(Rc<Fetched>, git::Id),
}

impl Data {
    /// How many bytes a file on the host has.
    fn size(&self) -> u64 {
        match self {
            Data::Read(bytes) => bytes.len() as u64,
            Data::Host(file) => file.size,
            Data::Blob(..) => unreachable!("only a commit's tree has blobs"),
        }
    }
}

/// A regular file on the host whose bytes aren't in memory.
pub(crate) struct HostFile {
    root: Rc<Root>,
    /// Its path below `root`.
    path: Vec<u8>,
    size: u64,
    sha256: [u8; 32],
}

/// An open directory that a [`Walk`] started from, with its canonical path,
/// which is for messages.
struct Root {
    dir: File,
    path: PathBuf,
}

impl HostFile {
    fn open(&self) -> io::Result<File> {
        open_below(&self.root.dir, &self.path)
    }

    /// `error`, from reading it, after its path.
    fn error(&self, error: io::Error) -> io::Error {
        let path = self.root.path.join(OsStr::from_bytes(&self.path));
        io::Error::new(error.kind(), format!("{}: {error}", path.display()))
    }

    /// Its first bytes, up to `max` of them. It is read to its end, because
    /// it is an error if it isn't what the key covers.
    fn front(&self, max: usize) -> io::Result<Vec<u8>> {
        let mut front = Vec::new();
        let sha256 = digest(self.open()?, self.size, |bytes| {
            let len = bytes.len().min(max - front.len());
            front.extend_from_slice(&bytes[..len]);
        })?;
        match sha256 == self.sha256 {
            true => Ok(front),
            false => Err(changed()),
        }
    }
}

/// Reads a [`HostFile`] into the image. The file is opened at the first read,
/// so that a layer doesn't have all of its files open at once. The read at
/// its end fails if it isn't what the key covers.
struct Again {
    host: Rc<HostFile>,
    open: Option<(File, Sha256Context)>,
    left: u64,
}

impl Again {
    fn new(host: Rc<HostFile>) -> Again {
        let left = host.size;
        Again {
            host,
            open: None,
            left,
        }
    }

    fn next(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let (file, hash) = match &mut self.open {
            Some(open) => open,
            None => (self.open).insert((self.host.open()?, Sha256Context::new())),
        };
        let read = file.read(buf)?;
        hash.update(&buf[..read]);
        self.left = (self.left.checked_sub(read as u64)).ok_or_else(changed)?;
        let is_end = read == 0 && !buf.is_empty();
        if is_end && (self.left > 0 || hash.clone().finish() != self.host.sha256) {
            return Err(changed());
        }
        Ok(read)
    }
}

impl Read for Again {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.next(buf).map_err(|error| self.host.error(error))
    }
}

/// A plugin that [`Layer::plugins_limited`] or [`Layer::remote_plugins`]
/// read.
pub struct ReadPlugin {
    pub plugin: Plugin,
    /// The name of each of its skills, in the order they were found, with as
    /// much of its `SKILL.md` as `ap lint` reads.
    pub texts: Vec<(String, Vec<u8>)>,
    /// The file of each of its commands and subagents, by its path in the
    /// plugin, for `ap lint`, and so only with a limit.
    pub files: BTreeMap<String, Vec<u8>>,
}

/// What the lock pins for another repository that a marketplace's entry
/// names, and the fetch of its commit in the download cache. `None` when
/// there is no such pin or fetch, so that the `PLUGIN` can't be read yet.
pub type Elsewhere<'a, 'l> =
    dyn FnMut(&agentfile::Remote) -> Option<(&'l crate::lock::Source, PathBuf)> + 'a;

/// What a `PLUGIN` line's plugins put in the image.
#[derive(Default)]
struct Plugins {
    /// What the adapter's plugins directory holds.
    children: BTreeMap<Vec<u8>, Entry>,
    /// What goes outside it, from the root.
    outside: BTreeMap<Vec<u8>, Entry>,
    warnings: Vec<String>,
    read: Vec<ReadPlugin>,
    /// How many entries the plugins have.
    placed: u64,
    /// Each other repository that a plugin is from, and whether your
    /// credentials fetched it.
    elsewhere: Vec<(Tree, bool)>,
    /// Whether any plugin can hold a blob of a repository.
    is_remote: bool,
}

/// A tree that plugins are read from, whose top has the mode `mode`.
#[derive(Clone, Copy)]
struct Top<'a> {
    origin: Origin<'a>,
    mode: u16,
    entries: &'a BTreeMap<Vec<u8>, Entry>,
}

/// A plugin to install.
struct Pick {
    /// The other repository that it is in, by its place in the list of them.
    elsewhere: Option<usize>,
    /// Its directory in the tree.
    dir: String,
    /// The name it takes without a manifest.
    name: String,
    /// What its marketplace's entry adds to it.
    components: Option<extensions::plugin::Components>,
}

impl Layer {
    /// Reads what `add` copies, from `host`, which the caller resolved from
    /// `add.source`, to land at `guest`, which the parser resolved. Only the
    /// handle that `host` opens is read, so a symlink swapped in after the
    /// check fails instead of being followed.
    pub fn read(add: &Add, host: &HostPath, guest: &str) -> io::Result<Layer> {
        Layer::read_limited(add, host, guest, None)
    }

    /// As [`Layer::read`], except that with `limit` set, each `.gitignore` is
    /// read up to `limit` bytes (failing with [`past_size`] if longer), and
    /// regular files are opened and checked without reading their bytes.
    pub fn read_limited(
        add: &Add,
        host: &HostPath,
        guest: &str,
        limit: Option<usize>,
    ) -> io::Result<Layer> {
        if guest.split('/').all(str::is_empty) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an `ADD` can't land at `/`",
            ));
        }
        let mut walk = Walk::new(host, limit, true);
        let content = walk.top()?;
        Ok(Layer::new(walk, guest, content, |hash| {
            field(hash, b"ADD");
            field(hash, add.source.as_bytes());
            match &add.destination {
                Some(destination) => {
                    hash.update(&[1]);
                    field(hash, destination.as_bytes());
                }
                None => hash.update(&[0]),
            }
        }))
    }

    /// Reads the skills that `SKILL <source> <names>` installs, from the
    /// directory `host`, which the caller resolved from the local `source`
    /// as written, and puts each one in the skills directory of `harness`,
    /// under its name. The directory is captured as [`Layer::read`] captures
    /// one for `ADD`, and its skills are found as SPEC.md's `SKILL` says. When
    /// [`crate::adapter::nested_skills`] says so, each `SKILL.md` file that
    /// Codex lists inside one is read as a skill too, after the ones it
    /// installs. Two skills in it with one name are an error.
    pub fn skills(
        source: &str,
        names: &[String],
        host: &HostPath,
        harness: Harness,
    ) -> io::Result<(Layer, Vec<extensions::skill::Skill>)> {
        Layer::skills_limited(source, names, host, harness, None)
    }

    /// As [`Layer::skills`], except that with `limit` set, only `.gitignore`
    /// files and `SKILL.md` files are read, each up to `limit + 1` bytes. A
    /// `.gitignore` longer than `limit` fails with [`past_size`]. A `SKILL.md`
    /// longer than `limit` is kept in `layer.texts` for `ap lint`, and left
    /// out of the returned skills and the duplicate-name check. Its only
    /// warning is that it is too long for the harness.
    pub fn skills_limited(
        source: &str,
        names: &[String],
        host: &HostPath,
        harness: Harness,
        limit: Option<usize>,
    ) -> io::Result<(Layer, Vec<extensions::skill::Skill>)> {
        let shown = host.path().display().to_string();
        let at = |path: &str| host.path().join(path).display().to_string();
        let (walk, mode, mut entries) = source_dir(host, limit)?;
        let (found, installed, texts, warnings) = {
            let mut files = BTreeMap::new();
            list_files(&entries, &mut Vec::new(), &mut files);
            let reader = Reader::new(&files, Origin::Host(&walk));
            let root = (host.path().file_name())
                .map_or(String::new(), |name| name.to_string_lossy().into_owned());
            let asked: Vec<&str> = names.iter().map(String::as_str).collect();
            let paths = files.keys().map(String::as_str);
            let open = |path: &str| reader.open(path, true);
            let past = |path: &str| reader.past_size(path);
            let found =
                extensions::skill::find_for(harness, None, &root, paths, &asked, open, &past);
            let mut found = read_skills(found, &shown, at)?;
            let installed = found.len();
            if crate::adapter::nested_skills(harness) {
                for index in 0..installed {
                    let directory = found[index].directory.clone();
                    found.extend(nested_skills(
                        &root, &files, &directory, &shown, at, open, &past,
                    )?);
                }
            }
            let texts = texts(&found, |path| reader.bytes(path, true));
            let size = |path: &str| reader.size(path);
            let warnings = skill_warnings(&mut found, None, harness, at, size);
            let mut kept = Vec::with_capacity(found.len());
            let mut kept_installed = 0;
            for (index, one) in found.into_iter().enumerate() {
                if !past(&extensions::skill::skill_md(&one.directory)) {
                    if index < installed {
                        kept_installed += 1;
                    }
                    kept.push(one);
                }
            }
            one_name_each(&kept, &shown)?;
            (kept, kept_installed, texts, warnings)
        };
        let skills = crate::adapter::skills(harness);
        let mut placed = BTreeMap::new();
        for one in &found[..installed] {
            let mut entry = match one.directory.as_str() {
                "" => Entry::Dir(mode, std::mem::take(&mut entries)),
                directory => take(&mut entries, directory.as_bytes())
                    .expect("a skill's directory is in the tree it was found in"),
            };
            if crate::adapter::names_skills(harness)
                && let Entry::Dir(_, skill) = &mut entry
                && let Some(Entry::File(_, text)) = skill.get_mut(&b"SKILL.md"[..])
            {
                let origin = Origin::Host(&walk);
                origin.changes(text, &extensions::skill::skill_md(&one.directory))?;
                let text = origin.load(text)?;
                let folder = format!("{skills}/{}", one.name);
                if let Some(named) = crate::adapter::name_skill(&folder, text) {
                    *text = named;
                }
            }
            placed.insert(one.name.as_bytes().to_vec(), entry);
        }
        let mut layer = Layer::new(walk, skills, Some(Entry::Dir(PARENT, placed)), |hash| {
            field(hash, b"SKILL");
            field(hash, source.as_bytes());
            field_each(hash, names);
        });
        layer.warnings.extend(warnings);
        layer.texts = texts;
        Ok((layer, found))
    }

    /// Reads the MCP servers that `MCP <source>` registers, from the
    /// directory `host`, which the caller resolved from the local `source`
    /// as written, and captures the directory at `guest`, as [`Layer::read`]
    /// captures one for `ADD`. The servers are in the source's `.mcp.json`
    /// or `mcp.json`, read from the one in `prefer` when it has both.
    pub fn mcp(
        source: &str,
        host: &HostPath,
        guest: &str,
        prefer: extensions::mcp::Format,
    ) -> io::Result<(Layer, Vec<extensions::mcp::Server>)> {
        Layer::mcp_limited(source, host, guest, prefer, None)
    }

    /// As [`Layer::mcp`], except that with `limit` set, only `.gitignore`
    /// files and the MCP file are read, each up to `limit + 1` bytes, and any
    /// longer than `limit` fails with [`past_size`].
    pub fn mcp_limited(
        source: &str,
        host: &HostPath,
        guest: &str,
        prefer: extensions::mcp::Format,
        limit: Option<usize>,
    ) -> io::Result<(Layer, Vec<extensions::mcp::Server>)> {
        let (walk, mode, entries) = source_dir(host, limit)?;
        let servers = read_servers(Origin::Host(&walk), &entries, prefer)?;
        let layer = Layer::new(walk, guest, Some(Entry::Dir(mode, entries)), |hash| {
            field(hash, b"MCP");
            field(hash, source.as_bytes());
        });
        Ok((layer, servers))
    }

    /// As [`Layer::mcp_limited`], for an `MCP` whose source is `remote`, which
    /// the lock pins as `locked`, read from the bare repository `fetched`, as
    /// [`Layer::remote_plugins`] reads one.
    pub fn remote_mcp(
        remote: &agentfile::Remote,
        locked: &crate::lock::Source,
        fetched: &Path,
        guest: &str,
        prefer: extensions::mcp::Format,
        limit: Option<usize>,
    ) -> io::Result<(Layer, Vec<extensions::mcp::Server>)> {
        let (tree, entries) = remote_tree(remote, locked, fetched, limit, &Budget::new())?;
        let servers = read_servers(Origin::Commit(&tree), &entries, prefer)?;
        let content = Some(Entry::Dir(PARENT, entries));
        let head = |hash: &mut Sha256Context| {
            field(hash, b"remote MCP");
            tree_fields(hash, &tree, locked.credentials);
        };
        let mut layer = Layer::with_outside(&[], guest, content, BTreeMap::new(), head);
        layer.blobs = Some(Blobs::new(tree.url()));
        Ok((layer, servers))
    }

    /// Reads the plugins that `PLUGIN <source> <names>` installs for
    /// `harness`, from the directory `host`, which the caller resolved from
    /// the local `source` as written, and puts each one in the adapter's
    /// plugins directory. The directory is captured as [`Layer::read`]
    /// captures one for `ADD`. Without names, the source is one plugin.
    /// With names, it is a marketplace, read from the harness's own manifest
    /// first, and the names pick its entries, each a directory in it, or in
    /// another repository, which fails here. A plugin in the harness's own
    /// format is put there as it is, with the
    /// manifest the adapter gives one that needs it, and one in another
    /// format as [`crate::adapter::plugin::translate`] renders it, as
    /// SPEC.md's `PLUGIN` says, which can put a component outside the plugins
    /// directory, and can give the plugin the servers for the file that the
    /// adapter writes. A symlink where a plugin in the harness's
    /// own format keeps a component is an error. The layer's warnings name
    /// each component the harness has no equivalent for.
    pub fn plugins(
        source: &str,
        names: &[String],
        host: &HostPath,
        harness: Harness,
    ) -> io::Result<(Layer, Vec<Plugin>)> {
        let elsewhere = &mut |_: &_| None;
        let read = Layer::plugins_limited(source, names, host, harness, None, elsewhere)?;
        let missing = || io::Error::other("a plugin is in another repository");
        let (layer, read) = read.ok_or_else(missing)?;
        Ok((layer, read.into_iter().map(|one| one.plugin).collect()))
    }

    /// As [`Layer::plugins`], except that with `limit` set, only `.gitignore`
    /// files and the files the plugin and marketplace readers ask for are read,
    /// each up to `limit + 1` bytes. Any file other than a `SKILL.md` longer
    /// than `limit` fails with [`past_size`]. A `SKILL.md` longer than `limit`
    /// is kept in the plugin's `texts` for `ap lint`, and left out of its
    /// `skills`, and its only warning is that it is too long for the harness.
    /// A plugin that an entry names in another repository is read
    /// from where `elsewhere`, which is asked about each, has it. It is `None`
    /// when `elsewhere` doesn't have them all.
    pub fn plugins_limited(
        source: &str,
        names: &[String],
        host: &HostPath,
        harness: Harness,
        limit: Option<usize>,
        elsewhere: &mut Elsewhere,
    ) -> io::Result<Option<(Layer, Vec<ReadPlugin>)>> {
        let (walk, mode, entries) = source_dir(host, limit)?;
        let top = Top {
            origin: Origin::Host(&walk),
            mode,
            entries: &entries,
        };
        let budget = Budget::new();
        let Some(plugins) = read_plugins(top, &budget, names, harness, elsewhere)? else {
            return Ok(None);
        };
        let head = |hash: &mut Sha256Context| {
            field(hash, b"PLUGIN");
            field(hash, source.as_bytes());
            field_each(hash, names);
        };
        let (mut layer, read) = Layer::of_plugins(plugins, &walk.ignores, harness, source, head);
        layer.warnings.splice(..0, walk.warnings);
        Ok(Some((layer, read)))
    }

    /// As [`Layer::plugins_limited`], for a `PLUGIN` whose source is `remote`,
    /// which the lock pins as `locked`, read from the bare repository
    /// `fetched`, which holds its commit. The plugins are read from the
    /// commit's tree below the source's subdirectory, as [`source::Tree`]
    /// reads it, which bounds what the remote sends. An error names the
    /// repository that it is about.
    pub fn remote_plugins(
        remote: &agentfile::Remote,
        locked: &crate::lock::Source,
        names: &[String],
        fetched: &Path,
        harness: Harness,
        limit: Option<usize>,
        elsewhere: &mut Elsewhere,
    ) -> io::Result<Option<(Layer, Vec<ReadPlugin>)>> {
        let budget = Budget::new();
        let (tree, entries) = remote_tree(remote, locked, fetched, limit, &budget)?;
        // One of its own is past the limit only if the tree wasn't read.
        (budget.indexes(fetched)).map_err(|error| about(tree.url(), error))?;
        let top = Top {
            origin: Origin::Commit(&tree),
            mode: PARENT,
            entries: &entries,
        };
        let Some(plugins) = read_plugins(top, &budget, names, harness, elsewhere)? else {
            return Ok(None);
        };
        let head = |hash: &mut Sha256Context| {
            field(hash, b"remote PLUGIN");
            tree_fields(hash, &tree, locked.credentials);
            field_each(hash, names);
        };
        Ok(Some(Layer::of_plugins(
            plugins,
            &[],
            harness,
            tree.url(),
            head,
        )))
    }

    /// The other repositories that the plugins `names` of the marketplace at
    /// `remote` are in, which the lock pins as `locked`, read from the bare
    /// repository `fetched`. What stops the marketplace from being read, or a
    /// name from being found, is an error of [`Layer::remote_plugins`], and
    /// gives none here.
    pub fn elsewhere(
        remote: &agentfile::Remote,
        locked: &crate::lock::Source,
        names: &[String],
        fetched: &Path,
        harness: Harness,
    ) -> Vec<agentfile::Remote> {
        let mut found = Vec::new();
        if let Ok((tree, entries)) = remote_tree(remote, locked, fetched, None, &Budget::new()) {
            let mut files = BTreeMap::new();
            list_files(&entries, &mut Vec::new(), &mut files);
            let top = Top {
                origin: Origin::Commit(&tree),
                mode: PARENT,
                entries: &entries,
            };
            let reader = Reader::new(&files, top.origin);
            let _ = pick_plugins(top, &reader, names, harness, &mut |remote| {
                found.push(remote.clone());
                None
            });
        }
        found
    }

    /// The layer that puts `plugins` where `harness` keeps them, from a
    /// `PLUGIN` whose source is shown as `source`. Its key starts with what
    /// `head` adds.
    fn of_plugins(
        plugins: Plugins,
        ignores: &[(Vec<u8>, Vec<u8>)],
        harness: Harness,
        source: &str,
        head: impl FnOnce(&mut Sha256Context),
    ) -> (Layer, Vec<ReadPlugin>) {
        let elsewhere = plugins.elsewhere;
        let mut layer = Layer::with_outside(
            ignores,
            crate::adapter::plugins(harness),
            Some(Entry::Dir(PARENT, plugins.children)),
            plugins.outside,
            |hash| {
                head(hash);
                hash.update(&(elsewhere.len() as u64).to_le_bytes());
                for (tree, credentials) in &elsewhere {
                    tree_fields(hash, tree, *credentials);
                }
            },
        );
        layer.warnings = plugins.warnings;
        layer.blobs = plugins.is_remote.then(|| Blobs::new(source));
        (layer, plugins.read)
    }

    /// Whether the content has a file or a symlink at `path`, which is
    /// relative to it. A `.` or `..` in `path` names nothing.
    pub fn has_file(&self, path: &str) -> bool {
        let content = self.content.split(|&byte| byte == b'/');
        let mut names = content.chain(path.as_bytes().split(|&byte| byte == b'/'));
        let mut entries = &self.root;
        while let Some(name) = names.next() {
            match entries.get(name) {
                Some(Entry::Dir(_, inner)) => entries = inner,
                Some(Entry::File(..) | Entry::Symlink(_)) => return names.next().is_none(),
                None => return false,
            }
        }
        false
    }

    /// The layer that puts `content` at `guest`, which isn't `/`, from what
    /// `walk` read. Its key starts with what `head` adds.
    fn new(
        walk: Walk,
        guest: &str,
        content: Option<Entry>,
        head: impl FnOnce(&mut Sha256Context),
    ) -> Layer {
        let mut layer = Layer::with_outside(&walk.ignores, guest, content, BTreeMap::new(), head);
        layer.warnings = walk.warnings;
        layer
    }

    /// As [`Layer::new`], with the entries in `outside`, from the root, too,
    /// which have no top-level directory in common with `guest`, for content
    /// that was read by the `.gitignore` files `ignores`.
    fn with_outside(
        ignores: &[(Vec<u8>, Vec<u8>)],
        guest: &str,
        content: Option<Entry>,
        outside: BTreeMap<Vec<u8>, Entry>,
        head: impl FnOnce(&mut Sha256Context),
    ) -> Layer {
        let names: Vec<&str> = guest.split('/').filter(|name| !name.is_empty()).collect();
        let (last, parents) = names.split_last().expect("a layer lands below `/`");
        let content_at = names.join("/").into_bytes();
        let mut root = BTreeMap::new();
        if let Some(content) = content {
            root.insert(last.as_bytes().to_vec(), content);
        }
        for name in parents.iter().rev() {
            let dir = Entry::Dir(PARENT, root);
            root = BTreeMap::from([(name.as_bytes().to_vec(), dir)]);
        }
        root.extend(outside);

        let mut hash = Sha256Context::new();
        head(&mut hash);
        field(&mut hash, guest.as_bytes());
        manifest(&mut hash, &root, &mut Vec::new(), &content_at);
        hash.update(&(ignores.len() as u64).to_le_bytes());
        for (dir, content) in ignores {
            field(&mut hash, dir);
            field(&mut hash, content);
        }
        let key = ::store::hex(hash.finish());

        Layer {
            content: content_at,
            key,
            warnings: Vec::new(),
            texts: Vec::new(),
            root,
            blobs: None,
        }
    }

    /// Writes the layer to `out` as an uncompressed EROFS image. One that reads
    /// a repository fails when it would take more than [`source::Blobs`] says,
    /// with an error that names the source. One with a [`HostFile`] that
    /// changed since it was read fails too, and names the file. What was
    /// written by then must be thrown away.
    pub fn write(mut self, out: &mut dyn Write) -> io::Result<()> {
        let content = self.content;
        let owner = |path: &[u8]| entry_owner(&content, path);
        let root = dir(PARENT, self.root, self.blobs.as_mut())?;
        erofs::write_owned(root, &owner, out).map_err(|error| {
            let error = match error {
                erofs::Error::Io(error) => error,
                error => io::Error::new(io::ErrorKind::InvalidData, error.to_string()),
            };
            match &self.blobs {
                Some(blobs) => blobs.named(error),
                None => error,
            }
        })
    }
}

/// The MCP servers that the source whose tree is `entries`, from `origin`,
/// declares, read from the file in `prefer` when it has both. An error names
/// the repository that it is about, if one.
fn read_servers(
    origin: Origin,
    entries: &BTreeMap<Vec<u8>, Entry>,
    prefer: extensions::mcp::Format,
) -> io::Result<Vec<extensions::mcp::Server>> {
    let mut files = BTreeMap::new();
    list_files(entries, &mut Vec::new(), &mut files);
    let reader = Reader::new(&files, origin);
    let found = extensions::mcp::find(files.keys().map(String::as_str), prefer, |path| {
        reader.open(path, false)
    });
    match found {
        Ok((_, servers)) => Ok(servers),
        Err(error) => {
            let error = mcp_error(error, |path| origin.at(path), &origin.shown());
            Err(origin.about(error))
        }
    }
}

/// The plugins to install, and where `elsewhere` has each other repository
/// that one is in.
type Picks<'l> = (
    Vec<Pick>,
    Vec<(agentfile::Remote, &'l crate::lock::Source, PathBuf)>,
);

/// The files that make a directory a plugin, wherever they lead.
const MANIFESTS: [&str; 5] = [
    CLAUDE_CODE,
    extensions::plugin::ROOT,
    extensions::plugin::CODEX,
    extensions::plugin::ANTIGRAVITY,
    extensions::plugin::GEMINI,
];

/// Reads the plugins that `names` pick from the tree `top`, or the one plugin
/// that it is without names, and puts each one where [`Layer::plugins`] says
/// for `harness`. Every tree is read within `budget`. An error names the
/// repository that it is about, if one, and `None` is as
/// [`Layer::plugins_limited`] says.
fn read_plugins(
    top: Top,
    budget: &Rc<Budget>,
    names: &[String],
    harness: Harness,
    elsewhere: &mut Elsewhere,
) -> io::Result<Option<Plugins>> {
    let mut files = BTreeMap::new();
    list_files(top.entries, &mut Vec::new(), &mut files);
    let reader = Reader::new(&files, top.origin);
    let picked = pick_plugins(top, &reader, names, harness, elsewhere);
    let Some((picks, found)) = picked.map_err(|error| top.origin.about(error))? else {
        return Ok(None);
    };
    for (remote, _, fetched) in &found {
        (budget.indexes(fetched)).map_err(|error| about(&remote.repository, error))?;
    }
    let limit = top.origin.limit();
    let mut trees = Vec::new();
    for (remote, locked, fetched) in &found {
        trees.push(remote_tree(remote, locked, fetched, limit, budget)?);
    }
    let mut plugins = Plugins::default();
    for pick in &picks {
        let Some((tree, entries)) = pick.elsewhere.map(|at| &trees[at]) else {
            let placed = place_plugin(top, &reader, pick, harness, &mut plugins);
            placed.map_err(|error| top.origin.about(error))?;
            continue;
        };
        let mut files = BTreeMap::new();
        list_files(entries, &mut Vec::new(), &mut files);
        let top = Top {
            origin: Origin::Commit(tree),
            mode: PARENT,
            entries,
        };
        let reader = Reader::new(&files, top.origin);
        let placed = place_plugin(top, &reader, pick, harness, &mut plugins);
        placed.map_err(|error| top.origin.about(error))?;
    }
    plugins.is_remote = matches!(top.origin, Origin::Commit(_)) || !trees.is_empty();
    plugins.elsewhere = (trees.into_iter().zip(&found))
        .map(|((tree, _), (_, locked, _))| (tree, locked.credentials))
        .collect();
    Ok(Some(plugins))
}

/// The tree of `remote`, which the lock pins as `locked`, from the bare
/// repository `fetched`, as [`Tree::read`] reads it.
fn remote_tree(
    remote: &agentfile::Remote,
    locked: &crate::lock::Source,
    fetched: &Path,
    limit: Option<usize>,
    budget: &Rc<Budget>,
) -> io::Result<(Tree, BTreeMap<Vec<u8>, Entry>)> {
    Tree::read(remote, &locked.resolved.commit, fetched, limit, budget)
        .map_err(|error| about(&remote.repository, error))
}

/// `error` after the repository that it is about, unless a limited read stops
/// with it, which [`past_size`] tells apart, and which names the repository
/// itself.
pub(crate) fn about(repository: &str, error: io::Error) -> io::Error {
    match past_size(&error) {
        Some(_) => error,
        None => source::named(repository, error),
    }
}

/// The plugins that `names` pick from the tree `top`, whose files `reader`
/// has, or the one plugin that it is without names. `None` is as
/// [`Layer::plugins_limited`] says.
fn pick_plugins<'l>(
    top: Top,
    reader: &Reader,
    names: &[String],
    harness: Harness,
    elsewhere: &mut Elsewhere<'_, 'l>,
) -> io::Result<Option<Picks<'l>>> {
    use extensions::marketplace::{self, Source};
    let Top {
        origin, entries, ..
    } = top;
    let files = reader.files;
    let shown = origin.shown();
    let fail = |message: String| io::Error::other(format!("{shown}: {message}"));
    let at = |path: &str| origin.at(path);
    let found = crate::adapter::marketplace_formats(harness)
        .into_iter()
        .find(|format| files.contains_key(format.file()));
    let read_marketplace = |format: marketplace::Format| {
        marketplace::read(format, |path| {
            reader.bytes(path, false).map(Cow::into_owned)
        })
        .map_err(|error| match error {
            marketplace::Error::Read { error, .. } if past_size(&error).is_some() => error,
            marketplace::Error::Read { path, error } => {
                io::Error::other(format!("couldn't read {}: {error}", at(&path)))
            }
            marketplace::Error::Invalid { path, problem } => {
                io::Error::other(format!("{}: {problem}", at(&path)))
            }
        })
    };
    let listed = |entries: &[marketplace::Entry]| {
        let names: Vec<String> = (entries.iter())
            .map(|entry| format!("`{}`", entry.name))
            .collect();
        match names.is_empty() {
            true => "it lists none".to_string(),
            false => format!("it lists {}", names.join(", ")),
        }
    };
    let mut picks = Vec::new();
    let mut found_elsewhere = Vec::new();
    let mut is_missing = false;
    // Whether a manifest is a symlink, or in a folder that is one, where
    // the walk doesn't look but a harness could.
    let has = |path: &&str| files.contains_key(*path) || symlink_at(entries, path, 0).is_some();
    match (names.is_empty(), found) {
        (true, Some(format)) if !MANIFESTS.iter().any(has) => {
            let entries = read_marketplace(format)?;
            return Err(fail(format!(
                "this is a marketplace, not a plugin, so name the plugins to install from \
                 it, and {}",
                listed(&entries)
            )));
        }
        (true, _) => {
            picks.push(Pick {
                elsewhere: None,
                dir: String::new(),
                name: origin.name(),
                components: None,
            });
        }
        (false, None) => {
            return Err(fail(
                "this isn't a marketplace, so `PLUGIN` can't take plugin names from it".to_string(),
            ));
        }
        (false, Some(found)) => {
            let entries = read_marketplace(found)?;
            for name in names {
                let Some(entry) = entries.iter().find(|entry| entry.name == *name) else {
                    return Err(fail(format!(
                        "the marketplace has no plugin named `{name}`, and {}",
                        listed(&entries)
                    )));
                };
                let (elsewhere, dir) = match &entry.source {
                    Source::Path(dir) => (None, dir.clone()),
                    Source::Git(remote) => {
                        match elsewhere(remote) {
                            Some((locked, fetched)) => {
                                found_elsewhere.push((remote.clone(), locked, fetched));
                            }
                            None => is_missing = true,
                        }
                        (found_elsewhere.len().checked_sub(1), String::new())
                    }
                    Source::Broken(problem) => {
                        let problem = marketplace::Problem::Entry(name.clone(), problem.clone());
                        return Err(io::Error::other(format!("{}: {problem}", at(found.file()))));
                    }
                    Source::Other(kind) => {
                        return Err(fail(format!(
                            "the source of the plugin `{name}` is of the kind `{kind}`, and `ap` \
                             builds a marketplace's plugin only from a directory in it or a git \
                             repository"
                        )));
                    }
                };
                picks.push(Pick {
                    elsewhere,
                    dir,
                    name: name.clone(),
                    components: entry.components.clone(),
                });
            }
        }
    }
    Ok((!is_missing).then_some((picks, found_elsewhere)))
}

/// Reads `pick` from the tree `top`, whose files `reader` has, and puts it in
/// `plugins`, where the adapter keeps the next plugin of the instruction.
fn place_plugin(
    top: Top,
    reader: &Reader,
    pick: &Pick,
    harness: Harness,
    plugins: &mut Plugins,
) -> io::Result<()> {
    let Top {
        origin,
        mode,
        entries,
    } = top;
    let files = reader.files;
    let (dir, name) = (&pick.dir, &pick.name);
    let shown = origin.shown();
    let fail = |message: String| io::Error::other(format!("{shown}: {message}"));
    let limited = origin.limit().is_some();
    let at = |path: &str| origin.at(path);
    let placed = plugins.placed;
    let (dir_mode, tree) = match dir.as_str() {
        "" => (mode, entries),
        dir => match find(entries, dir) {
            Some(Entry::Dir(mode, inside)) => (*mode, inside),
            _ => {
                return Err(fail(format!(
                    "the plugin `{name}` is at `./{dir}`, which isn't a directory in it"
                )));
            }
        },
    };
    origin.holds(placed + count(tree))?;
    let mut tree = tree.clone();
    let inside = |path: &str| match dir.as_str() {
        "" => path.to_string(),
        dir => format!("{dir}/{path}"),
    };
    let prefix = match dir.as_str() {
        "" => String::new(),
        dir => format!("{dir}/"),
    };
    let paths = (files.keys()).filter_map(|path| path.strip_prefix(prefix.as_str()));
    let linked = |path: &&str| symlink_at(&tree, path, 0).is_some();
    let paths: BTreeSet<&str> = paths.chain(MANIFESTS.into_iter().filter(linked)).collect();
    // A manifest that is the plugin's own and its entry's has both names.
    let shown_at = |path: &str, merged: Option<&str>| match merged == Some(path) {
        true => format!("{}, with its marketplace entry", at(&inside(path))),
        false => at(&inside(path)),
    };
    let merged = match &pick.components {
        Some(components) => components
            .merge(harness, paths.iter().copied(), |path| {
                reader.open(&inside(path), false)
            })
            .map_err(|error| {
                plugin_error(error, |path| shown_at(path, Some(CLAUDE_CODE)), &shown)
            })?,
        None => None,
    };
    if let Some(merged) = &merged {
        for path in &merged.removed {
            clear(&mut tree, path);
        }
        let manifest = Data::Read(merged.manifest.clone());
        put(&mut tree, merged.file, Entry::File(0o644, manifest));
    }
    let merged_file = merged.as_ref().map(|merged| merged.file);
    let bytes = |path: &str, allow_past_size| match &merged {
        Some(merged) if path == merged.file => Ok(Cow::Borrowed(merged.manifest.as_slice())),
        _ => reader.bytes(&inside(path), allow_past_size),
    };
    let open = |path: &str| {
        let is_skill = extensions::skill::holder(&inside(path)).is_some();
        // Claude Code names some skills by their front matter, which the
        // warning of one that it never loads for its size has to give.
        match is_skill && harness == Harness::Claude {
            true => reader.front(&inside(path)),
            false => bytes(path, is_skill),
        }
        .map(Cursor::new)
    };
    let past = |path: &str| reader.past_size(&inside(path));
    let mut plugin =
        extensions::plugin::read_limited(merged.as_ref(), name, paths, harness, open, &past)
            .map_err(|error| plugin_error(error, |path| shown_at(path, merged_file), &shown))?;
    let within =
        |one: &extensions::skill::Skill| !past(&extensions::skill::skill_md(&one.directory));
    let as_written = |path: &str| bytes(path, true);
    plugins.warnings.extend(skill_warnings(
        &mut plugin.skills,
        Some(&plugin.name),
        harness,
        |path| at(&inside(path)),
        |path| reader.size(&inside(path)),
    ));
    let long = take_long_parts(&mut plugin, harness, |path| reader.size(&inside(path)));
    plugins.warnings.extend(
        (long.iter())
            // A limited read says nothing of a file past the limit.
            .filter(|(file, _)| !past(file))
            .map(|(file, why)| format!("{}: {why}", at(&inside(file)))),
    );
    let mut plugin_texts = texts(&plugin.skills, as_written);
    let mut component_files = BTreeMap::new();
    if limited {
        let commands = plugin
            .commands
            .iter()
            .map(extensions::plugin::Command::file);
        for file in commands.chain(plugin.agents.iter().map(|one| one.file.as_str())) {
            if let Ok(text) = as_written(file) {
                component_files.insert(file.to_string(), text.into_owned());
            }
        }
    }
    if crate::adapter::plugin::own(harness, plugin.format) {
        // The plugin goes in as it is, so the harness could read a
        // component through a symlink that the reader didn't follow.
        let link = crate::adapter::plugin::own_places(harness)
            .find_map(|(place, depth)| symlink_at(&tree, place, depth))
            .or_else(|| named_symlink(&tree, &plugin));
        if let Some(link) = link {
            return Err(io::Error::other(format!(
                "{}: the plugin `{}` keeps components here, and `ap` reads none \
                 through a symlink",
                at(&inside(&String::from_utf8_lossy(&link))),
                plugin.name
            )));
        }
        let has_one = merged.is_some() || files.contains_key(&inside(CLAUDE_CODE));
        if let Some((path, manifest)) =
            crate::adapter::plugin_manifest(harness, &plugin.name, has_one)
        {
            put(&mut tree, path, Entry::File(0o644, Data::Read(manifest)));
        }
        plugins
            .warnings
            .extend(crate::adapter::plugin::own_warnings(harness, &plugin));
        plugin.skills.retain(within);
    } else {
        let rendering = crate::adapter::plugin::translate(harness, &plugin).map_err(fail)?;
        let mut copied = Vec::new();
        let mut copies = placed;
        for (from, to) in rendering.copied {
            let entry = match from.as_str() {
                "" => {
                    copies += 1 + count(&tree);
                    origin.holds(copies)?;
                    Entry::Dir(dir_mode, tree.clone())
                }
                from => {
                    let Some(entry) = find(&tree, from) else {
                        continue;
                    };
                    copies += match entry {
                        Entry::Dir(_, inside) => 1 + count(inside),
                        _ => 1,
                    };
                    origin.holds(copies)?;
                    entry.clone()
                }
            };
            copied.push((from, to, entry));
        }
        for path in rendering.removed {
            clear(&mut tree, path);
        }
        // `ap lint` writes no layer, so it doesn't read what it keeps or copies.
        for folder in rendering.sifted.into_iter().filter(|_| !limited) {
            match tree.get_mut(folder.as_bytes()) {
                Some(Entry::Dir(_, entries)) => sift(origin, entries, folder, 1)?,
                Some(Entry::Symlink(_)) => clear(&mut tree, folder),
                _ => {}
            }
        }
        for (from, path, entry) in copied.iter_mut().filter(|_| !limited) {
            let places = rendering.places.as_ref();
            let names_skill =
                crate::adapter::names_skills(harness) && matches!(entry, Entry::Dir(..));
            // Where a skill's folder leaves the plugin, for a path from it.
            let left = places.filter(|_| path.starts_with('/'));
            let (front, file, text, left) = match entry {
                Entry::File(_, text) => (
                    rendering.fronts.iter().find(|(to, ..)| to == path),
                    from.clone(),
                    text,
                    None,
                ),
                Entry::Dir(_, skill) => {
                    if let Some(places) = left {
                        relink(origin, skill, places, from, from)?;
                    }
                    match skill.get_mut(&b"SKILL.md"[..]) {
                        Some(Entry::File(_, text)) => {
                            (None, extensions::skill::skill_md(from), text, left)
                        }
                        _ => continue,
                    }
                }
                Entry::Symlink(_) => continue,
            };
            if front.is_none() && places.is_none() {
                continue;
            }
            origin.changes(text, &inside(&file))?;
            let text = origin.load(text)?;
            if let Some((_, front, rest)) = front {
                text.splice(..*rest, front.bytes());
            }
            if let Some(places) = places {
                places.name_in(text);
                if names_skill {
                    // A path from the skill's folder can name the plugin's other
                    // files, which aren't beside a copy that leaves the plugin.
                    let folder = places.path(if left.is_some() { from } else { path });
                    if let Some(named) = crate::adapter::name_skill(&folder, text) {
                        *text = named;
                    }
                }
            }
            if let Some(places) = left {
                places.name_outside(text, from, |path| {
                    find(&tree, path).is_some() || symlink_at(&tree, path, 0).is_some()
                });
            }
        }
        if rendering.nested {
            // The harness lists each `SKILL.md` inside a copied skill as a
            // skill, found where it is in the plugin as written. Each copy is
            // listed alone, because two can go to one folder when a `SKILL.md`
            // is past the limit.
            (plugin.skills).retain(|one| copied.iter().any(|(from, ..)| *from == one.directory));
            plugin_texts = texts(&plugin.skills, as_written);
            plugin.skills.retain(within);
            for (from, to, entry) in &copied {
                let Entry::Dir(_, skill) = entry else {
                    continue;
                };
                origin.lists(skill, to.len())?;
                let mut rendered = BTreeMap::new();
                list_files(skill, &mut to.clone().into_bytes(), &mut rendered);
                let original = |path: &str| match (from.as_str(), &path[to.len() + 1..]) {
                    ("", rest) => inside(rest),
                    (from, rest) => inside(&format!("{from}/{rest}")),
                };
                let written = |path: &str| at(&original(path));
                let open = |path: &str| reader.open(&original(path), true);
                let past = |path: &str| reader.past_size(&original(path));
                let mut nested =
                    nested_skills(&plugin.name, &rendered, to, &shown, written, open, &past)?;
                plugin_texts.extend(texts(&nested, |path| reader.bytes(&original(path), true)));
                nested.retain(|one| !past(&extensions::skill::skill_md(&one.directory)));
                plugin.skills.extend(nested);
            }
        } else {
            plugin.skills.retain(within);
        }
        let mut place = |path: &str, entry| match path.strip_prefix('/') {
            Some(path) => put(&mut plugins.outside, path, entry),
            None => put(&mut tree, path, entry),
        };
        for (_, path, entry) in copied {
            place(&path, entry);
        }
        for (path, content) in rendering.written {
            place(&path, Entry::File(0o644, Data::Read(content)));
        }
        if let Some(servers) = rendering.registered {
            plugin.servers = servers;
        }
        plugins.warnings.extend(rendering.warnings);
    }
    let number = plugins.read.len() + 1;
    let place = crate::adapter::plugin_dir(harness, number, &plugin.name);
    plugins.placed += 1 + count(&tree);
    origin.holds(plugins.placed + count(&plugins.outside))?;
    put(&mut plugins.children, &place, Entry::Dir(dir_mode, tree));
    plugins.read.push(ReadPlugin {
        plugin,
        texts: plugin_texts,
        files: component_files,
    });
    Ok(())
}

/// What the directory `host`, a local `SKILL`, `MCP`, or `PLUGIN` source,
/// holds, read as [`Layer::read`] reads one for `ADD`: the walk that read it,
/// its mode, and its entries.
fn source_dir(
    host: &HostPath,
    limit: Option<usize>,
) -> io::Result<(Walk<'_>, u16, BTreeMap<Vec<u8>, Entry>)> {
    let mut walk = Walk::new(host, limit, false);
    match walk.top()? {
        Some(Entry::Dir(mode, entries)) => Ok((walk, mode, entries)),
        _ => Err(io::Error::other(format!(
            "{} isn't a directory",
            host.path().display()
        ))),
    }
}

/// Where the tree that a [`Reader`] reads came from.
#[derive(Clone, Copy)]
enum Origin<'a> {
    /// A directory on the host.
    Host(&'a Walk<'a>),
    /// A commit that a `PLUGIN` or an `MCP` reads.
    Commit(&'a Tree),
}

impl Origin<'_> {
    fn limit(self) -> Option<usize> {
        match self {
            Origin::Host(walk) => walk.limit,
            Origin::Commit(tree) => tree.limit(),
        }
    }

    /// The tree, as messages show it.
    fn shown(self) -> String {
        match self {
            Origin::Host(walk) => walk.host.path().display().to_string(),
            Origin::Commit(tree) => tree.commit().to_string(),
        }
    }

    /// The file at `path` in the tree, as messages show it.
    fn at(self, path: &str) -> String {
        match self {
            Origin::Host(walk) => walk.host.path().join(path).display().to_string(),
            Origin::Commit(tree) => match tree.subdirectory() {
                "" => path.to_string(),
                subdirectory => format!("{subdirectory}/{path}"),
            },
        }
    }

    /// The name of the directory that it is the tree of.
    fn name(self) -> String {
        match self {
            Origin::Host(walk) => (walk.host.path().file_name())
                .map_or(String::new(), |name| name.to_string_lossy().into_owned()),
            Origin::Commit(tree) => tree.name().to_string(),
        }
    }

    /// `error` as [`about`] gives it, when the tree is a repository's.
    fn about(self, error: io::Error) -> io::Error {
        match self {
            Origin::Host(_) => error,
            Origin::Commit(tree) => about(tree.url(), error),
        }
    }

    /// Fails when `data`, the file at `path` in a tree on the host, is past
    /// what `ap` may load of one to change it. [`Tree::whole`] bounds a
    /// commit's.
    fn changes(self, data: &Data, path: &str) -> io::Result<()> {
        let Origin::Host(walk) = self else {
            return Ok(());
        };
        walk.take_whole(data.size())
            .map_err(|error| walk.error(path.as_bytes(), error))
    }

    /// What `data` holds, read whole, to change it.
    fn load(self, data: &mut Data) -> io::Result<&mut Vec<u8>> {
        match (self, &*data) {
            (Origin::Commit(tree), Data::Blob(_, id)) => *data = Data::Read(tree.whole(id)?),
            (_, Data::Host(file)) => {
                let read = file.front(usize::MAX);
                *data = Data::Read(read.map_err(|error| file.error(error))?);
            }
            _ => {}
        }
        match data {
            Data::Read(bytes) => Ok(bytes),
            Data::Host(_) => unreachable!("it was read above"),
            Data::Blob(..) => unreachable!("only a commit's tree has blobs"),
        }
    }

    /// As much of `data` as a reader of its front matter looks at.
    fn front(self, data: &Data) -> io::Result<Vec<u8>> {
        match (self, data) {
            (_, Data::Read(bytes)) => {
                let len = bytes.len().min(extensions::skill::MAX_FRONT_MATTER + 1);
                Ok(bytes[..len].to_vec())
            }
            (_, Data::Host(file)) => file
                .front(extensions::skill::MAX_FRONT_MATTER + 1)
                .map_err(|error| file.error(error)),
            (Origin::Commit(tree), Data::Blob(_, id)) => tree.front(id),
            (Origin::Host(_), Data::Blob(..)) => unreachable!("only a commit's tree has blobs"),
        }
    }

    /// Fails when a layer from a remote source can't hold `entries` files,
    /// directories, and symlinks.
    fn holds(self, entries: u64) -> io::Result<()> {
        match self {
            Origin::Host(_) => Ok(()),
            Origin::Commit(tree) => tree.holds(entries),
        }
    }

    /// Fails when listing `entries`, whose directory has a path `rel` bytes
    /// long, takes more than may be read of a remote source's tree.
    fn lists(self, entries: &BTreeMap<Vec<u8>, Entry>, rel: usize) -> io::Result<()> {
        let Origin::Commit(tree) = self else {
            return Ok(());
        };
        for (name, entry) in entries {
            let len = source::path_len(rel, name.len());
            tree.finds(len)?;
            if let Entry::Dir(_, inside) = entry {
                self.lists(inside, len)?;
            }
        }
        Ok(())
    }
}

/// Reads files from a source tree: from the bytes already in `files`, or on
/// demand from where the tree came from, once each, when `files` doesn't have
/// them, and then no more than a reader looks at. A walk with a limit leaves
/// each file empty, so with one, a file is read through the opened root
/// directory, up to `limit + 1` bytes.
struct Reader<'a> {
    files: &'a BTreeMap<String, Option<&'a Data>>,
    origin: Origin<'a>,
    /// What was read of each file, and the file's size, up to a byte past the
    /// limit if there is one.
    cache: RefCell<BTreeMap<String, (Vec<u8>, usize)>>,
}

impl<'a> Reader<'a> {
    fn new(files: &'a BTreeMap<String, Option<&'a Data>>, origin: Origin<'a>) -> Reader<'a> {
        Reader {
            files,
            origin,
            cache: RefCell::new(BTreeMap::new()),
        }
    }

    fn bytes(&self, path: &str, allow_past_size: bool) -> io::Result<Cow<'a, [u8]>> {
        let listed = read_listed(self.files, path)?;
        let limit = self.origin.limit();
        if let (Data::Read(data), None) = (listed, limit) {
            return Ok(Cow::Borrowed(data));
        }
        let mut cache = self.cache.borrow_mut();
        let (data, _) = match cache.get(path) {
            Some(read) => read,
            None => {
                let whole = |data: Vec<u8>| {
                    let size = data.len();
                    (data, size)
                };
                let read = match (self.origin, listed) {
                    (Origin::Commit(tree), Data::Blob(_, id)) => tree.component(id)?,
                    (Origin::Commit(_), Data::Read(data)) => whole(data.clone()),
                    (_, Data::Host(file)) => {
                        (file.front(source::MAX_COMPONENT + 1)?, file.size as usize)
                    }
                    (Origin::Host(walk), _) => {
                        let limit = limit.expect("a walk without a limit reads all");
                        let file = open_below(&walk.root().dir, path.as_bytes())?;
                        whole(read_bounded(file, limit)?)
                    }
                };
                cache.entry(path.to_string()).or_insert(read)
            }
        };
        if let Some(max) = limit
            && !allow_past_size
            && data.len() > max
        {
            let shown = match self.origin {
                Origin::Host(_) => self.origin.at(path),
                Origin::Commit(tree) => format!("{} in {}", self.origin.at(path), tree.url()),
            };
            return Err(past_size_error(over_limit(&shown, max)));
        }
        Ok(Cow::Owned(data.clone()))
    }

    fn open(&self, path: &str, allow_past_size: bool) -> io::Result<Cursor<Cow<'a, [u8]>>> {
        self.bytes(path, allow_past_size).map(Cursor::new)
    }

    /// As much of the `SKILL.md` at `path` as a reader looks at, or all of it,
    /// from the file itself even where it is longer than the limit.
    fn front(&self, path: &str) -> io::Result<Cow<'a, [u8]>> {
        match (self.origin, read_listed(self.files, path)?) {
            (Origin::Commit(tree), Data::Blob(_, id)) if self.past_size(path) => {
                tree.front(id).map(Cow::Owned)
            }
            _ => self.bytes(path, true),
        }
    }

    /// Whether the file at `path` is longer than the limit.
    fn past_size(&self, path: &str) -> bool {
        (self.origin.limit()).is_some_and(|max| self.size(path) > max)
    }

    /// How many bytes the file at `path` has, or 0 if it can't be read. With a
    /// limit, it is at most a byte past that.
    fn size(&self, path: &str) -> usize {
        let cached = || self.cache.borrow().get(path).map(|(_, size)| *size);
        cached()
            .or_else(|| {
                let read = self.bytes(path, true).ok()?.len();
                Some(cached().unwrap_or(read))
            })
            .unwrap_or(0)
    }
}

/// What the file at `path` in `files`, which [`list_files`] made, holds, for
/// a reader in `extensions`.
fn read_listed<'a>(files: &BTreeMap<String, Option<&'a Data>>, path: &str) -> io::Result<&'a Data> {
    match files.get(path) {
        Some(Some(data)) => Ok(data),
        Some(None) => Err(io::Error::other("it is a symlink")),
        None if (path.match_indices('/'))
            .any(|(at, _)| matches!(files.get(&path[..at]), Some(None))) =>
        {
            Err(io::Error::other("it is in a folder that is a symlink"))
        }
        None => Err(io::ErrorKind::NotFound.into()),
    }
}

/// The name of each skill in `found`, with as much of its `SKILL.md`, which
/// `read` gives by its path, as `ap lint` reads.
fn texts<'a>(
    found: &[extensions::skill::Skill],
    read: impl Fn(&str) -> io::Result<Cow<'a, [u8]>>,
) -> Vec<(String, Vec<u8>)> {
    (found.iter())
        .filter_map(|one| {
            let text = read(&extensions::skill::skill_md(&one.directory)).ok()?;
            Some((one.name.clone(), lint::head(&text).to_vec()))
        })
        .collect()
}

/// The skills that [`extensions::skill::find_for`] found in the tree shown as
/// `shown`, or its error, with each path in the tree as `at` shows it.
pub fn read_skills(
    found: Result<Vec<extensions::skill::Skill>, extensions::skill::Error>,
    shown: &str,
    at: impl Fn(&str) -> String,
) -> io::Result<Vec<extensions::skill::Skill>> {
    use extensions::skill::Error;
    found.map_err(|error| match error {
        Error::Read { error, .. } if past_size(&error).is_some() => error,
        Error::Read { path, error } => {
            io::Error::other(format!("couldn't read {}: {error}", at(&path)))
        }
        Error::Invalid { path, problem } => io::Error::other(format!("{}: {problem}", at(&path))),
        error => io::Error::other(format!("{shown}: {error}")),
    })
}

/// The most bytes of a skill's, a command's, or a subagent's file that
/// `harness` loads, from a plugin if `in_plugin`, when it has a limit.
fn longest(harness: Harness, in_plugin: bool) -> Option<usize> {
    match harness {
        Harness::Claude => Some(crate::adapter::claude::longest_component(in_plugin)),
        Harness::Codex | Harness::Antigravity | Harness::OpenCode => None,
    }
}

/// The most bytes of a `SKILL.md` that `harness` loads, if a skill whose own
/// has `size` bytes is past that, in a plugin if `in_plugin`.
pub fn too_long(harness: Harness, in_plugin: bool, size: usize) -> Option<usize> {
    longest(harness, in_plugin).filter(|&most| size > most)
}

/// Why `harness`, which loads `most` bytes of a file, never loads `what`.
fn never_loaded(most: usize, harness: Harness, what: &str) -> String {
    let harness = crate::adapter::name(harness);
    format!("it is over {most} bytes, so {harness} never loads the {what}")
}

/// Each command's and subagent's file in `plugin` that is too long for
/// `harness` to load, and why it isn't loaded, with `size` as
/// [`skill_warnings`] takes it. A command is left with no tools, as a skill is
/// there, and a subagent is taken out of `plugin`, so nothing checks its tools.
/// A plugin in the harness's own format keeps the files of both, and one that
/// `ap` translates is installed without the subagent.
fn take_long_parts(
    plugin: &mut Plugin,
    harness: Harness,
    size: impl Fn(&str) -> usize,
) -> Vec<(String, String)> {
    // Without a limit, no file is read for its size.
    let Some(most) = longest(harness, true) else {
        return Vec::new();
    };
    let what = |kind: &str, name: &str| format!("{kind} `{name}` of the plugin `{}`", plugin.name);
    let mut long = Vec::new();
    for command in &mut plugin.commands {
        if let Body::File(file, _) = &command.body
            && size(file) > most
        {
            command.allowed_tools = None;
            let why = never_loaded(most, harness, &what("command", &command.name));
            long.push((file.clone(), why));
        }
    }
    let mut kept = Vec::new();
    for agent in std::mem::take(&mut plugin.agents) {
        let size = size(&agent.file);
        if crate::adapter::plugin::agent_size(harness, plugin, &agent, size) <= most {
            kept.push(agent);
            continue;
        }
        let what = what("subagent", &agent.name);
        let why = match crate::adapter::plugin::own(harness, plugin.format) {
            true => never_loaded(most, harness, &what),
            false => format!(
                "`ap` leaves out the {what}, because its file for {} would be over {most} bytes, \
                 and is never loaded",
                crate::adapter::name(harness)
            ),
        };
        long.push((agent.file, why));
    }
    plugin.agents = kept;
    long
}

/// The warning for each of `skills`, those of `plugin` if it names one, whose
/// `SKILL.md` is too long for `harness` to load, or that breaks the Agent
/// Skills specification, and that `harness` loads all the same. `at` shows a
/// path in the tree they were found in, and `size` gives the length of the
/// file there, or as much of it as was read. One that is too long is left with
/// no allowed tools, because nothing checks those of a skill that the harness
/// doesn't take.
pub fn skill_warnings<'a>(
    skills: impl IntoIterator<Item = &'a mut extensions::skill::Skill>,
    plugin: Option<&str>,
    harness: Harness,
    at: impl Fn(&str) -> String,
    size: impl Fn(&str) -> usize,
) -> Vec<String> {
    let of = plugin.map_or(String::new(), |plugin| format!(" of the plugin `{plugin}`"));
    let harness_name = crate::adapter::name(harness);
    let warning = |skill: &mut extensions::skill::Skill| {
        // The caller warns about a skill that the harness skips for its name.
        if plugin.is_none() && crate::adapter::unloaded(harness, &skill.name).is_some() {
            return None;
        }
        let file = extensions::skill::skill_md(&skill.directory);
        let name = &skill.name;
        let size = size(&file);
        if let Some(most) = too_long(harness, plugin.is_some(), size) {
            skill.allowed_tools = None;
            let what = format!("skill `{name}`{of}");
            let why = never_loaded(most, harness, &what);
            return Some(format!("{}: {why}", at(&file)));
        }
        let fault = skill.fault.as_ref()?;
        Some(format!(
            "{}: {fault}. `ap` installs the skill `{name}`{of}, because {harness_name} loads it",
            at(&file)
        ))
    };
    skills.into_iter().filter_map(warning).collect()
}

/// An error when two of the skills `found` in the tree shown as `shown`
/// have one name.
pub fn one_name_each(found: &[extensions::skill::Skill], shown: &str) -> io::Result<()> {
    let directory = |one: &extensions::skill::Skill| match one.directory.as_str() {
        "" => ".".to_string(),
        directory => directory.to_string(),
    };
    for (index, one) in found.iter().enumerate() {
        if let Some(other) = found[..index].iter().find(|other| other.name == one.name) {
            return Err(io::Error::other(format!(
                "{shown}: two skills are named `{}`, in `{}` and `{}`",
                one.name,
                directory(other),
                directory(one)
            )));
        }
    }
    Ok(())
}

/// The skills in the tree whose files are `files` that Codex lists inside
/// the skill in `directory`, one folder below its skills directory, as
/// [`extensions::skill::codex_find`] reads them, with each path as `at`
/// shows it, and `past` as its `unchecked`. A symlink is no `SKILL.md` to the
/// harness.
fn nested_skills<R: Read>(
    root: &str,
    files: &BTreeMap<String, Option<&Data>>,
    directory: &str,
    shown: &str,
    at: impl Fn(&str) -> String,
    open: impl FnMut(&str) -> io::Result<R>,
    past: &dyn Fn(&str) -> bool,
) -> io::Result<Vec<extensions::skill::Skill>> {
    let inside = (files.iter())
        .filter(|(path, data)| data.is_some() && extensions::skill::holder(path) != Some(directory))
        .map(|(path, _)| path.as_str());
    let found = extensions::skill::codex_find(root, inside, directory, 1, open, past);
    read_skills(found, shown, at)
}

/// The directory of an image that holds `entries`. `blobs` reads each blob
/// they name, and takes what each entry takes in the layer.
fn dir(
    mode: u16,
    entries: BTreeMap<Vec<u8>, Entry>,
    mut blobs: Option<&mut Blobs>,
) -> io::Result<erofs::Dir> {
    let mut nodes = BTreeMap::new();
    for (name, entry) in entries {
        let mut take = |len: usize| match blobs.as_deref_mut() {
            Some(blobs) => blobs.take(len),
            None => Ok(()),
        };
        let node = match entry {
            Entry::Dir(mode, entries) => {
                take(0)?;
                erofs::Node::Dir(dir(mode, entries, blobs.as_deref_mut())?)
            }
            Entry::File(mode, Data::Read(bytes)) => {
                take(bytes.len())?;
                source::file(mode, bytes)
            }
            Entry::File(mode, Data::Host(file)) => {
                take(file.size as usize)?;
                erofs::Node::File(erofs::File {
                    mode,
                    size: file.size,
                    content: Box::new(Again::new(file)),
                })
            }
            Entry::File(mode, Data::Blob(fetched, id)) => {
                source::file(mode, blob(&mut blobs, &fetched, &id)?)
            }
            Entry::Symlink(target) => {
                let target = match target {
                    Data::Read(target) => {
                        take(target.len())?;
                        target
                    }
                    Data::Host(_) => unreachable!("a symlink isn't a regular file"),
                    Data::Blob(fetched, id) => blob(&mut blobs, &fetched, &id)?.to_vec(),
                };
                erofs::Node::Symlink(erofs::Symlink {
                    mode: 0o777,
                    target,
                })
            }
        };
        nodes.insert(name, node);
    }
    Ok(erofs::Dir {
        mode,
        entries: nodes,
    })
}

/// The bytes of the blob `id` in `fetched`, once the layer has taken them.
fn blob(blobs: &mut Option<&mut Blobs>, fetched: &Fetched, id: &git::Id) -> io::Result<Rc<[u8]>> {
    let blobs = blobs.as_deref_mut();
    let blobs = blobs.expect("only a layer that reads a repository has blobs");
    blobs.blob(fetched, id)
}

/// How many files, directories, and symlinks are under `entries`.
fn count(entries: &BTreeMap<Vec<u8>, Entry>) -> u64 {
    (entries.values())
        .map(|entry| match entry {
            Entry::Dir(_, inside) => 1 + count(inside),
            Entry::File(..) | Entry::Symlink(_) => 1,
        })
        .sum()
}

/// Adds each file and symlink under `entries`, which is `rel` below the
/// top, to `files` by its path, with what a file holds. A path that isn't
/// UTF-8 can't be a skill's, and is left out.
fn list_files<'a>(
    entries: &'a BTreeMap<Vec<u8>, Entry>,
    rel: &mut Vec<u8>,
    files: &mut BTreeMap<String, Option<&'a Data>>,
) {
    for (name, entry) in entries {
        let len = rel.len();
        join(rel, name);
        let path = || String::from_utf8(rel.clone()).ok();
        match entry {
            Entry::Dir(_, entries) => list_files(entries, rel, files),
            Entry::File(_, data) => {
                if let Some(path) = path() {
                    files.insert(path, Some(data));
                }
            }
            Entry::Symlink(_) => {
                if let Some(path) = path() {
                    files.insert(path, None);
                }
            }
        }
        rel.truncate(len);
    }
}

/// The entry at `path`, relative to `entries`.
fn find<'a>(entries: &'a BTreeMap<Vec<u8>, Entry>, path: &str) -> Option<&'a Entry> {
    let (name, rest) = match path.split_once('/') {
        Some((name, rest)) => (name, Some(rest)),
        None => (path, None),
    };
    match (entries.get(name.as_bytes())?, rest) {
        (entry, None) => Some(entry),
        (Entry::Dir(_, inside), Some(rest)) => find(inside, rest),
        _ => None,
    }
}

/// Puts `entry` at `name` in `entries`, as [`put`] does.
fn lay(entries: &mut BTreeMap<Vec<u8>, Entry>, name: Vec<u8>, entry: Entry) {
    match (entries.get_mut(&name), entry) {
        (Some(Entry::Dir(mode, inside)), Entry::Dir(new, laid)) => {
            *mode = new;
            for (name, entry) in laid {
                lay(inside, name, entry);
            }
        }
        (_, entry) => {
            entries.insert(name, entry);
        }
    }
}

/// Puts `entry` at `path`, relative to `entries`, in place of what is
/// there, with a directory of mode [`PARENT`] for each folder above it
/// that isn't one. A directory keeps what the one there has beside it.
fn put(entries: &mut BTreeMap<Vec<u8>, Entry>, path: &str, entry: Entry) {
    match path.split_once('/') {
        None => lay(entries, path.as_bytes().to_vec(), entry),
        Some((name, rest)) => {
            let folder = (entries.entry(name.as_bytes().to_vec()))
                .and_modify(|it| {
                    if !matches!(it, Entry::Dir(..)) {
                        *it = Entry::Dir(PARENT, BTreeMap::new());
                    }
                })
                .or_insert_with(|| Entry::Dir(PARENT, BTreeMap::new()));
            if let Entry::Dir(_, inside) = folder {
                put(inside, rest, entry);
            }
        }
    }
}

/// Points each symlink in `entries`, which are in `folder` in a plugin, at the
/// path that [`Places::outside`] says, if any.
fn relink(
    origin: Origin,
    entries: &mut BTreeMap<Vec<u8>, Entry>,
    places: &Places,
    skill: &str,
    folder: &str,
) -> io::Result<()> {
    for (name, entry) in entries {
        match entry {
            Entry::Dir(_, inside) => {
                let folder = format!("{folder}/{}", String::from_utf8_lossy(name));
                relink(origin, inside, places, skill, &folder)?;
            }
            Entry::Symlink(target) => {
                let target = origin.load(target)?;
                let path = (str::from_utf8(target).ok())
                    .and_then(|target| places.outside(skill, folder, target));
                if let Some(path) = path {
                    *target = path.into_bytes();
                }
            }
            Entry::File(..) => {}
        }
    }
    Ok(())
}

/// `error`, from reading the plugin shown as `shown`, with each path in it
/// as `at` shows it.
fn plugin_error(
    error: extensions::plugin::Error,
    at: impl Fn(&str) -> String,
    shown: &str,
) -> io::Error {
    use extensions::{plugin::Error, skill};
    match error {
        Error::Read { error, .. } | Error::Skill(skill::Error::Read { error, .. })
            if past_size(&error).is_some() =>
        {
            error
        }
        Error::Read { path, error } | Error::Skill(skill::Error::Read { path, error }) => {
            io::Error::other(format!("couldn't read {}: {error}", at(&path)))
        }
        Error::Invalid { path, problem } => io::Error::other(format!("{}: {problem}", at(&path))),
        Error::Skill(skill::Error::Invalid { path, problem }) => {
            io::Error::other(format!("{}: {problem}", at(&path)))
        }
        Error::Mcp(error) => mcp_error(error, at, shown),
        error => io::Error::other(format!("{shown}: {error}")),
    }
}

/// What `error`, from reading the MCP servers in the source shown as
/// `shown`, says, with each path in it as `at` shows it.
fn mcp_error(error: extensions::mcp::Error, at: impl Fn(&str) -> String, shown: &str) -> io::Error {
    use extensions::mcp::Error;
    match error {
        Error::Read { error, .. } if past_size(&error).is_some() => error,
        Error::NoFile => io::Error::other(format!("{shown}: {error}")),
        Error::Read { path, error } => {
            io::Error::other(format!("couldn't read {}: {error}", at(&path)))
        }
        Error::Invalid {
            path,
            server,
            problem,
        } => io::Error::other(
            Error::Invalid {
                path: at(&path),
                server,
                problem,
            }
            .to_string(),
        ),
    }
}

/// Takes the entry at `path`, relative to `entries`, out of the tree, or
/// the first symlink above it, so that nothing is left that a reader of
/// `path` could reach.
fn clear(entries: &mut BTreeMap<Vec<u8>, Entry>, path: &str) {
    let path = symlink_at(entries, path, 0).unwrap_or_else(|| path.as_bytes().to_vec());
    take(entries, &path);
}

/// Takes each file and symlink that Antigravity reads a component from out of
/// `entries`, which are at `folder` in a plugin, and of the folders up to
/// `depth` below it.
fn sift(
    origin: Origin,
    entries: &mut BTreeMap<Vec<u8>, Entry>,
    folder: &str,
    depth: usize,
) -> io::Result<()> {
    let mut loaded = Vec::new();
    for (bytes, entry) in entries.iter_mut() {
        let name = String::from_utf8_lossy(bytes);
        let (is_symlink, data) = match entry {
            Entry::Dir(_, inside) if depth > 0 => {
                sift(origin, inside, &format!("{folder}/{name}"), depth - 1)?;
                continue;
            }
            Entry::Dir(..) => continue,
            Entry::File(_, data) => (false, data),
            Entry::Symlink(target) => (true, target),
        };
        let text = || origin.front(data);
        if crate::adapter::plugin::antigravity_loads(folder, &name, is_symlink, text)? {
            loaded.push(bytes.clone());
        }
    }
    loaded.iter().for_each(|name| drop(entries.remove(name)));
    Ok(())
}

/// The path of the first symlink that a reader of `place`, relative to
/// `entries`, would follow: one at or above it, or, when it is a folder,
/// one no more than `depth` folders below it.
fn symlink_at(entries: &BTreeMap<Vec<u8>, Entry>, place: &str, depth: usize) -> Option<Vec<u8>> {
    symlink_in(entries, place, depth, &|_, _| false)
}

/// The path of the first symlink in `entries` that a harness would follow to
/// look for a skill or a command in a folder that the manifest of `plugin`
/// names. Each folder of commands is looked at once, however many nested ones
/// the manifest names.
fn named_symlink(entries: &BTreeMap<Vec<u8>, Entry>, plugin: &Plugin) -> Option<Vec<u8>> {
    let folders = &plugin.command_folders;
    let in_commands = |folder: &String| {
        symlink_in(entries, folder, usize::MAX, &|path, inside| {
            let is_named = || str::from_utf8(path).is_ok_and(|path| folders.contains(path));
            (path != folder.as_bytes() && is_named())
                || (inside.iter()).any(|(name, entry)| {
                    matches!(entry, Entry::File(..))
                        && str::from_utf8(name).is_ok_and(extensions::plugin::is_skill_md)
                })
        })
    };
    let mut skills = plugin.skill_folders.iter();
    (skills.find_map(|folder| symlink_at(entries, folder, 1)))
        .or_else(|| folders.iter().find_map(in_commands))
}

/// Whether to look for no symlink in the folder at a path, which holds these
/// entries.
type Passes<'a> = dyn Fn(&[u8], &BTreeMap<Vec<u8>, Entry>) -> bool + 'a;

/// What [`symlink_at`] finds, without looking in each folder that `passes`
/// picks by its path and what it holds. An empty `place` is the top.
fn symlink_in(
    entries: &BTreeMap<Vec<u8>, Entry>,
    place: &str,
    depth: usize,
    passes: &Passes<'_>,
) -> Option<Vec<u8>> {
    let mut path = Vec::new();
    let mut entries = entries;
    for name in place.split('/').filter(|name| !name.is_empty()) {
        join(&mut path, name.as_bytes());
        match entries.get(name.as_bytes())? {
            Entry::Symlink(_) => return Some(path),
            Entry::Dir(_, inside) => entries = inside,
            Entry::File(..) => return None,
        }
    }
    symlink_below(entries, &mut path, depth, passes)
}

/// The path of the first symlink in `entries`, which are at `path`, no
/// more than `depth` folders below it, as [`symlink_in`] looks for it.
fn symlink_below(
    entries: &BTreeMap<Vec<u8>, Entry>,
    path: &mut Vec<u8>,
    depth: usize,
    passes: &Passes<'_>,
) -> Option<Vec<u8>> {
    if depth == 0 || passes(path, entries) {
        return None;
    }
    for (name, entry) in entries {
        let len = path.len();
        join(path, name);
        let found = match entry {
            Entry::Symlink(_) => Some(path.clone()),
            Entry::Dir(_, inside) => symlink_below(inside, path, depth - 1, passes),
            Entry::File(..) => None,
        };
        if found.is_some() {
            return found;
        }
        path.truncate(len);
    }
    None
}

/// Takes the entry at `path`, relative to `entries`, out of the tree.
fn take(entries: &mut BTreeMap<Vec<u8>, Entry>, path: &[u8]) -> Option<Entry> {
    match path.iter().position(|byte| *byte == b'/') {
        None => entries.remove(path),
        Some(at) => match entries.get_mut(&path[..at])? {
            Entry::Dir(_, inside) => take(inside, &path[at + 1..]),
            _ => None,
        },
    }
}

/// Who owns the entry at `path` in a layer whose content lands at
/// `content`: `agent` for the content and what is in it, and as [`owner`]
/// says for the directories above it.
pub fn entry_owner(content: &[u8], path: &[u8]) -> erofs::Owner {
    if within(path, content) {
        AGENT
    } else {
        owner(path)
    }
}

/// Adds a field that can't run into the next one.
pub(crate) fn field(hash: &mut Sha256Context, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

/// Adds how many `names` there are, and each.
fn field_each(hash: &mut Sha256Context, names: &[String]) {
    hash.update(&(names.len() as u64).to_le_bytes());
    for name in names {
        field(hash, name.as_bytes());
    }
}

/// Adds the entries of the directory at `path`, and who owns each. A blob's
/// name stands for its bytes.
fn manifest(
    hash: &mut Sha256Context,
    entries: &BTreeMap<Vec<u8>, Entry>,
    path: &mut Vec<u8>,
    content: &[u8],
) {
    hash.update(&(entries.len() as u64).to_le_bytes());
    for (name, entry) in entries {
        field(hash, name);
        let len = path.len();
        join(path, name);
        let owner = entry_owner(content, path);
        hash.update(&owner.uid.to_le_bytes());
        hash.update(&owner.gid.to_le_bytes());
        match entry {
            Entry::Dir(mode, entries) => {
                hash.update(b"d");
                hash.update(&mode.to_le_bytes());
                manifest(hash, entries, path, content);
            }
            Entry::File(mode, data) => {
                hash.update(match data {
                    Data::Read(_) | Data::Host(_) => b"f",
                    Data::Blob(..) => b"F",
                });
                hash.update(&mode.to_le_bytes());
                match data {
                    Data::Read(bytes) => {
                        let mut file = Sha256Context::new();
                        file.update(bytes);
                        hash.update(&file.finish());
                    }
                    Data::Host(file) => hash.update(&file.sha256),
                    Data::Blob(_, id) => hash.update(&id.0),
                }
            }
            Entry::Symlink(Data::Read(target)) => {
                hash.update(b"l");
                field(hash, target);
            }
            Entry::Symlink(Data::Host(_)) => unreachable!("a symlink isn't a regular file"),
            Entry::Symlink(Data::Blob(_, id)) => {
                hash.update(b"L");
                hash.update(&id.0);
            }
        }
        path.truncate(len);
    }
}

/// Adds which tree a `PLUGIN` or an `MCP` reads, and whether your credentials
/// fetched it.
fn tree_fields(hash: &mut Sha256Context, tree: &Tree, credentials: bool) {
    field(hash, tree.url().as_bytes());
    field(hash, &tree.commit().0);
    field(hash, tree.subdirectory().as_bytes());
    hash.update(&[u8::from(credentials)]);
}

struct Walk<'a> {
    /// The `<src>`, whose canonical path is also for messages.
    host: &'a HostPath,
    /// When set, regular files aren't read whole: each `.gitignore` is read up
    /// to `limit` bytes (failing with [`PastSize`] if longer), and regular
    /// files are left empty in the tree (still opened when `check_files`, for
    /// `ADD`).
    limit: Option<usize>,
    check_files: bool,
    /// What `top` opened, so that a file can be opened again without
    /// resolving `host` again: the `<src>`, or its directory when it is a file.
    root: Option<Rc<Root>>,
    /// How much more of the files the layer may hold, of [`MAX_HELD`].
    hold: u64,
    /// How much more of the files may be read whole, of [`MAX_WHOLE`].
    whole: Cell<u64>,
    ignore: Option<Gitignore>,
    /// Each `.gitignore` read, by the directory that holds it, so the key
    /// covers one that ignores itself.
    ignores: Vec<(Vec<u8>, Vec<u8>)>,
    warnings: Vec<String>,
}

impl Walk<'_> {
    fn new(host: &HostPath, limit: Option<usize>, check_files: bool) -> Walk<'_> {
        Walk {
            host,
            limit,
            check_files,
            root: None,
            hold: MAX_HELD,
            whole: Cell::new(MAX_WHOLE),
            ignore: None,
            ignores: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// What the `<src>` itself holds. It is looked at through the handle of
    /// its directory before it is opened, so a special file is skipped
    /// without opening it, and a symlink swapped in for it is refused.
    fn top(&mut self) -> io::Result<Option<Entry>> {
        let (parent, name) = self.host.open_parent()?;
        let stat = stat_at(&parent, &name).map_err(|error| self.error(b"", error))?;
        match stat.st_mode & libc::S_IFMT {
            libc::S_IFREG => {
                let above = self.host.path().parent().unwrap_or(Path::new("/"));
                let root = self.start(parent, above);
                self.file(&root.dir, &name, &stat, name.to_bytes())
                    .map(Some)
                    .map_err(|error| self.error(b"", error))
            }
            libc::S_IFDIR => {
                let dir = open_at(&parent, &name, libc::O_DIRECTORY)
                    .and_then(|dir| Ok((same(&dir, &stat)?, dir)));
                let (stat, dir) = dir.map_err(|error| self.error(b"", error))?;
                // A file named explicitly is copied, so only a directory
                // reads the `.gitignore` files.
                self.ignore = Some(Gitignore::default());
                let in_git = name.to_bytes() == b".git";
                let root = self.start(dir, self.host.path());
                self.dir(&root.dir, permissions(&stat), &mut Vec::new(), in_git)
                    .map(Some)
            }
            libc::S_IFLNK => Err(self.error(
                b"",
                io::Error::other("it changed after it was checked, to a symlink"),
            )),
            _ => {
                self.skip(b"");
                Ok(None)
            }
        }
    }

    /// Keeps `dir`, whose path is `path`, as what the files are below.
    fn start(&mut self, dir: File, path: &Path) -> Rc<Root> {
        let path = path.to_path_buf();
        self.root.insert(Rc::new(Root { dir, path })).clone()
    }

    fn root(&self) -> &Rc<Root> {
        self.root.as_ref().expect("a walk reads its top first")
    }

    /// Takes the `size` of a file that has to be in memory whole from what
    /// [`MAX_WHOLE`] leaves.
    fn take_whole(&self, size: u64) -> io::Result<()> {
        let left = self.whole.get().checked_sub(size).ok_or_else(|| {
            io::Error::other(format!(
                "with it, the `.gitignore` files and the files that `ap` may change are over {} \
                 MiB in all, the most that a build reads",
                MAX_WHOLE >> 20
            ))
        })?;
        self.whole.set(left);
        Ok(())
    }

    /// The regular file `name` in `dir`, which `stat` describes, and whose
    /// path below the root is `path`.
    fn file(
        &mut self,
        dir: &File,
        name: &CStr,
        stat: &libc::stat,
        path: &[u8],
    ) -> io::Result<Entry> {
        if self.limit.is_some() && !self.check_files {
            return Ok(Entry::File(permissions(stat), Data::Read(Vec::new())));
        }
        let file = open_file(dir, name)?;
        let stat = same(&file, stat)?;
        let size = stat.st_size as u64;
        if size > MAX_FILE {
            return Err(io::Error::other(
                "it is 4 GiB or larger, and a layer holds no file that large",
            ));
        }
        let data = if self.limit.is_some() {
            Data::Read(Vec::new())
        } else if size <= self.hold {
            self.hold -= size;
            Data::Read(read_all(file, &stat)?)
        } else {
            Data::Host(Rc::new(HostFile {
                root: self.root().clone(),
                path: path.to_vec(),
                size,
                sha256: digest(file, size, |_| ())?,
            }))
        };
        Ok(Entry::File(permissions(&stat), data))
    }

    /// The entries of the directory open as `dir`, which is `rel` below the
    /// top. Like git, it reads no `.gitignore` inside a `.git`.
    fn dir(&mut self, dir: &File, mode: u16, rel: &mut Vec<u8>, in_git: bool) -> io::Result<Entry> {
        if !in_git && self.ignore.is_some() {
            self.gitignore(dir, rel)?;
        }
        let mut entries = BTreeMap::new();
        for name in list(dir).map_err(|error| self.error(rel, error))? {
            let len = rel.len();
            join(rel, name.to_bytes());
            // An error carries the path where it happened.
            let entry = self.entry(dir, &name, rel, in_git);
            rel.truncate(len);
            if let Some(entry) = entry? {
                entries.insert(name.to_bytes().to_vec(), entry);
            }
        }
        Ok(Entry::Dir(mode, entries))
    }

    fn entry(
        &mut self,
        dir: &File,
        name: &CStr,
        rel: &mut Vec<u8>,
        in_git: bool,
    ) -> io::Result<Option<Entry>> {
        let stat = stat_at(dir, name).map_err(|error| self.error(rel, error))?;
        let kind = stat.st_mode & libc::S_IFMT;
        let is_dir = kind == libc::S_IFDIR;
        // Git ignores nothing in a `.git`, whatever a pattern matches.
        let in_git = in_git || name.to_bytes() == b".git";
        if !in_git
            && let Some(ignore) = &self.ignore
            && ignore.is_ignored(Path::new(OsStr::from_bytes(rel)), is_dir)
        {
            return Ok(None);
        }
        match kind {
            libc::S_IFDIR => {
                let child = open_at(dir, name, libc::O_DIRECTORY)
                    .and_then(|child| Ok((same(&child, &stat)?, child)));
                let (stat, child) = child.map_err(|error| self.error(rel, error))?;
                self.dir(&child, permissions(&stat), rel, in_git).map(Some)
            }
            libc::S_IFREG => self
                .file(dir, name, &stat, rel)
                .map(Some)
                .map_err(|error| self.error(rel, error)),
            libc::S_IFLNK => read_link(dir, name, &stat)
                .map(|target| Some(Entry::Symlink(Data::Read(target))))
                .map_err(|error| self.error(rel, error)),
            _ => {
                self.skip(rel);
                Ok(None)
            }
        }
    }

    /// Reads the `.gitignore` in `dir`, if it is a regular file.
    fn gitignore(&mut self, dir: &File, rel: &[u8]) -> io::Result<()> {
        let name = c".gitignore";
        let mut path = rel.to_vec();
        join(&mut path, name.to_bytes());
        let read = || {
            let stat = match stat_at(dir, name) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                stat => stat?,
            };
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
                return Ok(None);
            }
            let file = open_file(dir, name)?;
            let stat = same(&file, &stat)?;
            if let Some(max) = self.limit
                && stat.st_size as u64 > max as u64
            {
                return Err(past_size_error(over_limit(&self.show(&path), max)));
            }
            self.take_whole(stat.st_size as u64)?;
            read_all(file, &stat).map(Some)
        };
        let content = read().map_err(|error| match past_size(&error) {
            Some(_) => error,
            None => self.error(&path, error),
        })?;
        if let Some(content) = content {
            if let Some(ignore) = &mut self.ignore {
                ignore.add(Path::new(OsStr::from_bytes(rel)), &content);
            }
            self.ignores.push((rel.to_vec(), content));
        }
        Ok(())
    }

    fn skip(&mut self, rel: &[u8]) {
        self.warnings.push(format!(
            "skipped {}, which is a special file",
            self.show(rel)
        ));
    }

    fn error(&self, rel: &[u8], error: io::Error) -> io::Error {
        io::Error::new(error.kind(), format!("{}: {error}", self.show(rel)))
    }

    fn show(&self, rel: &[u8]) -> String {
        if rel.is_empty() {
            self.host.path().display().to_string()
        } else {
            self.host
                .path()
                .join(OsStr::from_bytes(rel))
                .display()
                .to_string()
        }
    }
}

fn permissions(stat: &libc::stat) -> u16 {
    // `st_mode` is a `u32` on Linux, and already a `u16` on macOS.
    #[cfg(target_os = "linux")]
    let mode = stat.st_mode as u16;
    #[cfg(target_os = "macos")]
    let mode = stat.st_mode;
    mode & PERMISSIONS
}

/// Opens the file at `name`, which a stat found to be a regular file. If a
/// FIFO is swapped in for it, the open doesn't wait for a writer, and a
/// terminal doesn't become the controlling one, so [`same`] can refuse it.
fn open_file(dir: &File, name: &CStr) -> io::Result<File> {
    open_at(dir, name, libc::O_NONBLOCK | libc::O_NOCTTY)
}

/// Opens `name` in `dir` for reading, refusing a symlink.
fn open_at(dir: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let flags = flags | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: the descriptor is open, and the name is a C string.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(crate) fn stat_at(dir: &File, name: &CStr) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the descriptor is open, the name is a C string, and `stat`
    // has room for the result.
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
    // SAFETY: `fstatat` succeeded, so it filled `stat`.
    Ok(unsafe { stat.assume_init() })
}

fn fstat(file: &File) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the descriptor is open, and `stat` has room for the result.
    if unsafe { libc::fstat(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded, so it filled `stat`.
    Ok(unsafe { stat.assume_init() })
}

/// The status of `file`, if it is still the entry `before` described.
fn same(file: &File, before: &libc::stat) -> io::Result<libc::stat> {
    let stat = fstat(file)?;
    if (stat.st_dev, stat.st_ino) != (before.st_dev, before.st_ino) {
        return Err(changed());
    }
    Ok(stat)
}

/// The whole content of a regular file, which must not change size while
/// it is read.
fn read_all(file: File, stat: &libc::stat) -> io::Result<Vec<u8>> {
    // A file in `/proc` can say that it is empty, and never end.
    let data = read_bounded(file, stat.st_size as usize)?;
    if data.len() as u64 != stat.st_size as u64 {
        return Err(changed());
    }
    Ok(data)
}

/// The SHA-256 of a regular file of `size` bytes, which must not change size
/// while it is read. Each part of it goes to `each`, in order.
fn digest(file: File, size: u64, mut each: impl FnMut(&[u8])) -> io::Result<[u8; 32]> {
    let mut hash = Sha256Context::new();
    let mut file = file.take(size + 1);
    let mut part = vec![0; 64 << 10];
    loop {
        match file.read(&mut part) {
            Ok(0) => break,
            Ok(len) => {
                hash.update(&part[..len]);
                each(&part[..len]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    // It could have read one byte more than there should be.
    if file.limit() != 1 {
        return Err(changed());
    }
    Ok(hash.finish())
}

fn changed() -> io::Error {
    io::Error::other("it changed while it was read")
}

/// Reads at most `max + 1` bytes from `file`.
pub fn read_bounded(file: File, max: usize) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut data)?;
    Ok(data)
}

/// Opens the regular file `rel`, relative to `root`, without following any
/// symlink.
fn open_below(root: &File, rel: &[u8]) -> io::Result<File> {
    let mut parts = rel.split(|&byte| byte == b'/').peekable();
    let mut current: Option<File> = None;
    while let Some(part) = parts.next() {
        let dir = current.as_ref().unwrap_or(root);
        let name = CString::new(part)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid path"))?;
        if parts.peek().is_some() {
            current = Some(open_at(dir, &name, libc::O_DIRECTORY)?);
        } else {
            let stat = stat_at(dir, &name)?;
            match stat.st_mode & libc::S_IFMT {
                libc::S_IFLNK => return Err(io::Error::other("it is a symlink")),
                libc::S_IFREG => {
                    let file = open_file(dir, &name)?;
                    same(&file, &stat)?;
                    return Ok(file);
                }
                _ => return Err(io::Error::other("it isn't a regular file")),
            }
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

fn read_link(dir: &File, name: &CStr, stat: &libc::stat) -> io::Result<Vec<u8>> {
    // One byte more than the size, to tell a target that grew.
    let mut target = vec![0u8; stat.st_size as usize + 1];
    // SAFETY: the descriptor is open, the name is a C string, and the
    // buffer holds `target.len()` bytes.
    let len = unsafe {
        libc::readlinkat(
            dir.as_raw_fd(),
            name.as_ptr(),
            target.as_mut_ptr().cast(),
            target.len(),
        )
    };
    if len < 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != stat.st_size as usize {
        return Err(changed());
    }
    target.truncate(len as usize);
    Ok(target)
}

/// The names in `dir`, without `.` and `..`.
pub(crate) fn list(dir: &File) -> io::Result<Vec<CString>> {
    Ok(entries(dir)?.into_iter().map(|(name, _)| name).collect())
}

/// The names in `dir`, without `.` and `..`, each with its kind as `readdir`
/// gives it, such as `DT_LNK`, or `DT_UNKNOWN` where the file system doesn't
/// say.
pub(crate) fn entries(dir: &File) -> io::Result<Vec<(CString, u8)>> {
    let copy = copy(dir)?;
    // SAFETY: `copy` is a directory's descriptor that nothing else owns.
    let stream = unsafe { libc::fdopendir(copy.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error());
    }
    // The stream owns it now, and `closedir` below closes it.
    let _ = copy.into_raw_fd();
    let mut names = Vec::new();
    let result = loop {
        // SAFETY: `errno` is this thread's, and `readdir` sets it only on
        // an error.
        unsafe { *errno() = 0 };
        // SAFETY: `stream` is open until `closedir` below.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            // SAFETY: as above.
            let code = unsafe { *errno() };
            break if code == 0 {
                Ok(names)
            } else {
                Err(io::Error::from_raw_os_error(code))
            };
        }
        // SAFETY: `readdir` returned an entry with a NUL-terminated name,
        // valid until the next call.
        let (name, kind) = unsafe { (CStr::from_ptr((*entry).d_name.as_ptr()), (*entry).d_type) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            names.push((name.to_owned(), kind));
        }
    };
    // SAFETY: `stream` is open, and isn't used again.
    unsafe { libc::closedir(stream) };
    // In name order, so the walk, its warnings, and the key don't depend on
    // the order the file system lists them.
    result.map(|mut names| {
        names.sort();
        names
    })
}

/// A copy of `dir`'s descriptor for `fdopendir` to take. It closes on
/// exec, so a program that another thread starts doesn't inherit it.
fn copy(dir: &File) -> io::Result<OwnedFd> {
    // SAFETY: `F_DUPFD_CLOEXEC` takes an open descriptor and returns a new
    // one.
    let fd = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new, and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
unsafe fn errno() -> *mut libc::c_int {
    // SAFETY: always safe to call.
    unsafe { libc::__errno_location() }
}

#[cfg(target_os = "macos")]
unsafe fn errno() -> *mut libc::c_int {
    // SAFETY: always safe to call.
    unsafe { libc::__error() }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::process::Command;

    /// A FIFO swapped in for a file doesn't hold the open until a writer
    /// comes. A test can't time that swap, but it can see the flag.
    #[test]
    fn a_file_is_opened_without_blocking() {
        let dir = File::open(env!("CARGO_MANIFEST_DIR")).unwrap();
        let file = super::open_file(&dir, c"Cargo.toml").unwrap();
        // SAFETY: the descriptor is open.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(flags & libc::O_NONBLOCK, 0);
    }

    /// A program that starts while `list` holds its copy of the directory,
    /// as one that another thread starts would, doesn't inherit it.
    #[test]
    fn a_program_started_while_a_directory_is_listed_does_not_inherit_it() {
        let dir = std::env::temp_dir();
        let copy = super::copy(&File::open(&dir).unwrap()).unwrap();
        // Each shell checks once it runs, so its exec has closed what closes
        // on exec. `$PPID` is this process, which holds the copy.
        let check = |whose: &str| {
            let script = format!("test /proc/{whose}/fd/{} -ef \"$0\"", copy.as_raw_fd());
            let mut command = Command::new("sh");
            command.env("LC_ALL", "C").arg("-c").arg(script).arg(&dir);
            command.status().unwrap().success()
        };

        let ours = check("$PPID");
        let its = check("self");
        drop(copy);

        assert_eq!((ours, its), (true, false));
    }
}
