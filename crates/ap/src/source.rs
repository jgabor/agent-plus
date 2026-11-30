//! Reads a remote source, by SPEC.md's Sources section, and turns a `REPO`
//! of one into a layer, by its `### REPO`.
//!
//! The `git` on your host does what touches the network. [`resolve`] asks
//! the remote which commit a ref names with `git ls-remote`, and [`fetch`]
//! runs `git fetch` for that commit into an empty bare repository in the
//! download cache, under `git/<commit>`, or `git/<commit>.history` for the
//! whole history. A fetch with your credentials adds `.<digest>`, the
//! SHA-256 of the URL, so that only a source you approved them for finds
//! what they fetched. Each runs with the [`Credentials`] it is given. With them
//! off, `git` has no configuration but its defaults, no credential helper, no
//! `.netrc`, no ssh key or agent, and no prompt, and a remote that asks for
//! credentials fails it with an error that [`needs_credentials`] tells
//! apart. With yours, it also has your home and your global configuration,
//! so its credential helpers find what they keep, and your ssh-agent. Either
//! way `git` may use only the `https` and `ssh` transports, checks every
//! object it receives, checks nothing out, and runs no hook.
//!
//! [`Repo::image`] reads the fetched objects with `crates/git`, and writes
//! the clone: the commit's tree, and a `.git` that holds the fetched packs,
//! the refs, and an index that the host's `git read-tree` writes. The
//! clone is held in memory, so what the remote sends is bounded: it reads
//! no object larger than [`MAX_OBJECT`], and a clone takes at most
//! [`MAX_BLOCKS`] blocks.
//!
//! [`Skills::read`] finds the skills that a `SKILL` with a remote source
//! installs, in the commit's tree below its subdirectory, by SPEC.md's
//! `### SKILL`, and [`Skills::image`] writes them, and nothing else from the
//! commit, into the harness's skills directory.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, Cursor, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use git::{Id, Kind, Repository};
use graviola::hashing::sha2::Sha256Context;

use crate::printable;

/// The ref a source without one names: the remote's default branch.
pub const DEFAULT: &str = "HEAD";

/// How deep a tree may nest, as git's default `core.maxTreeDepth`.
const MAX_DEPTH: usize = 2048;

/// The largest object a `REPO` reads, 512 MiB.
const MAX_OBJECT: usize = 512 << 20;

/// A block of a layer, where each file, directory, and symlink takes whole
/// blocks of its own.
const BLOCK: u64 = 4096;

/// The most blocks a clone takes, 4 GiB. `torvalds/linux` at depth 1
/// took 2.1 GiB in November 2026, and `ap build` peaked at 3.7 GiB of
/// memory for it.
const MAX_BLOCKS: u64 = (4 << 30) / BLOCK;

/// Which credentials `git` may use, by SPEC.md's Sources section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Credentials {
    Off,
    /// Your ssh-agent, and your global git configuration, with its
    /// credential helpers, and your `.netrc`.
    Yours,
}

/// Whether `error` says that the remote asked for credentials that `git`
/// didn't have.
pub fn needs_credentials(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<Asked>())
}

/// What `git` said when the remote asked for credentials it didn't have.
#[derive(Debug)]
struct Asked(String);

impl fmt::Display for Asked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Asked {}

/// What `git` says, in English, when the remote asks for credentials it
/// doesn't have: over `https`, that it can't prompt for them, and over
/// `ssh`, what `ssh` says when no key signs in. What the remote itself says
/// comes on lines that start with `remote:` or hold `remote error:`, and
/// doesn't count.
const ASKED: [&str; 2] = ["terminal prompts disabled", "Permission denied ("];

/// What a ref resolved to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    /// The full name of the ref it resolved through, such as
    /// `refs/heads/main`, or `None` for a commit.
    pub name: Option<String>,
    pub commit: Id,
}

/// The commit that `reference` names in the repository at `url`: the
/// default branch for [`DEFAULT`], the commit itself for 40 hex digits,
/// and otherwise the first of `refs/<ref>`, `refs/tags/<ref>`, and
/// `refs/heads/<ref>` that the remote has, or `<ref>` alone when it starts
/// with `refs/`, as `git fetch` picks. A tag resolves to the commit it
/// names. `cache` is the download cache, which holds what `git` works in.
pub fn resolve(
    url: &str,
    reference: &str,
    cache: &Path,
    credentials: Credentials,
) -> io::Result<Resolved> {
    if let Some(commit) = Id::from_hex(reference) {
        return Ok(Resolved { name: None, commit });
    }
    let work = Work::new(cache)?;
    let mut command = work.git(credentials);
    // An annotated tag is listed again, peeled, as `<tag>^{}`, which only
    // its own pattern matches.
    let peeled = format!("{reference}^{{}}");
    command.args(["ls-remote", "--symref", "--", url, reference, &peeled]);
    let output = run(command, "ls-remote")?;
    let listed = String::from_utf8_lossy(&output.stdout);
    let mut symbolic = None;
    let mut refs = BTreeMap::new();
    for line in listed.lines() {
        let Some((value, name)) = line.split_once('\t') else {
            continue;
        };
        match value.strip_prefix("ref: ") {
            Some(target) if name == DEFAULT => symbolic = Some(target.to_string()),
            Some(_) => {}
            None => {
                if let Some(id) = Id::from_hex(value) {
                    refs.insert(name.to_string(), id);
                }
            }
        }
    }
    let candidates = match reference {
        DEFAULT => vec![DEFAULT.to_string()],
        _ if reference.starts_with("refs/") => vec![reference.to_string()],
        _ => ["refs/", "refs/tags/", "refs/heads/"]
            .iter()
            .map(|prefix| format!("{prefix}{reference}"))
            .collect(),
    };
    for candidate in candidates {
        let Some(id) = refs.get(&candidate) else {
            continue;
        };
        let commit = *refs.get(&format!("{candidate}^{{}}")).unwrap_or(id);
        let name = match candidate.as_str() {
            DEFAULT => symbolic.clone().filter(|name| git::is_ref_name(name)),
            _ => Some(candidate).filter(|name| git::is_ref_name(name)),
        };
        return Ok(Resolved { name, commit });
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("`{}` names no branch, tag, or commit", printable(reference)),
    ))
}

/// The bare repository in the download cache `cache` that holds `commit`
/// from the repository at `url`, with its whole history if `history`, as
/// `credentials` fetched it. One that the cache doesn't hold yet is fetched.
pub fn fetch(
    url: &str,
    commit: &Id,
    history: bool,
    cache: &Path,
    credentials: Credentials,
) -> io::Result<PathBuf> {
    let fetched = fetched(url, commit, history, cache, credentials);
    if fs::symlink_metadata(&fetched).is_ok() {
        return Ok(fetched);
    }
    let work = Work::new(cache)?;
    let repository = work.dir.join("repository");
    let mut init = work.git(Credentials::Off);
    init.args(["init", "--quiet", "--bare", "--template="])
        .arg(&repository);
    run(init, "init")?;
    let mut command = work.git(credentials);
    command
        .arg("--git-dir")
        .arg(&repository)
        // Everything stays in packs, so a clone can copy them as they are.
        .args(["-c", "fetch.unpackLimit=1", "-c", "transfer.unpackLimit=1"])
        .args(["fetch", "--quiet", "--no-tags", "--no-write-fetch-head"])
        .arg("--no-recurse-submodules");
    if !history {
        command.arg("--depth=1");
    }
    command.args(["--", url, &commit.to_string()]);
    run(command, "fetch")?;
    match Repository::at(&repository).kind(commit) {
        Ok(Some(Kind::Commit)) => {}
        Ok(Some(kind)) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{commit} in {} is a {kind}, not a commit", printable(url)),
            ));
        }
        Ok(None) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} didn't send {commit}", printable(url)),
            ));
        }
        Err(error) => return Err(read_failed(error)),
    }
    match fs::rename(&repository, &fetched) {
        Ok(()) => Ok(fetched),
        // Another `ap` fetched it first.
        Err(_) if fs::symlink_metadata(&fetched).is_ok() => Ok(fetched),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("{}: {error}", fetched.display()),
        )),
    }
}

/// The bare repository that [`fetch`] would return, if the download cache
/// `cache` holds it, without fetching anything.
pub fn cached(
    url: &str,
    commit: &Id,
    history: bool,
    cache: &Path,
    credentials: Credentials,
) -> Option<PathBuf> {
    let fetched = fetched(url, commit, history, cache, credentials);
    fs::symlink_metadata(&fetched).is_ok().then_some(fetched)
}

/// Where [`fetch`] keeps what it fetched, as this module says.
fn fetched(
    url: &str,
    commit: &Id,
    history: bool,
    cache: &Path,
    credentials: Credentials,
) -> PathBuf {
    let mut name = match history {
        true => format!("{commit}.history"),
        false => commit.to_string(),
    };
    if credentials == Credentials::Yours {
        name.push('.');
        name.push_str(&sha256_hex(url.as_bytes()));
    }
    cache.join("git").join(name)
}

/// A directory of its own in the download cache, which holds what `git`
/// works in and an empty home for it, and which goes when this does.
struct Work {
    dir: PathBuf,
}

impl Work {
    fn new(cache: &Path) -> io::Result<Work> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let parent = cache.join("git");
        let failed = |error: io::Error| {
            io::Error::new(error.kind(), format!("{}: {error}", parent.display()))
        };
        fs::create_dir_all(&parent).map_err(failed)?;
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!(".partial.{}.{id}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    fs::create_dir(dir.join("home")).map_err(failed)?;
                    return Ok(Work { dir });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(failed(error)),
            }
        }
    }

    /// `git`, with `credentials`, as this module says. Of the environment
    /// that names git, only `GIT_SSL_CAINFO`, the certificates you trust,
    /// stays. It speaks English, so that [`ASKED`] reads what it says.
    fn git(&self, credentials: Credentials) -> Command {
        let mut command = Command::new("git");
        for (name, _) in std::env::vars_os() {
            let bytes = name.as_bytes();
            if bytes.starts_with(b"GIT_") && bytes != b"GIT_SSL_CAINFO" {
                command.env_remove(&name);
            }
        }
        command.env_remove("SSH_ASKPASS");
        let config = [
            // Your global configuration can't allow another transport, or
            // stop the checks.
            "protocol.allow=never",
            "protocol.ext.allow=never",
            "protocol.file.allow=never",
            "protocol.git.allow=never",
            "protocol.http.allow=never",
            "protocol.https.allow=always",
            "protocol.ssh.allow=always",
            "transfer.fsckObjects=true",
            "fetch.fsckObjects=true",
            "core.hooksPath=/dev/null",
            "core.fsmonitor=false",
            "gc.auto=0",
            "maintenance.auto=false",
            "fetch.writeCommitGraph=false",
            "init.defaultBranch=main",
        ];
        for setting in config {
            command.args(["-c", setting]);
        }
        // Neither kind lets `ssh` read a password, a key file, or your
        // configuration. Yours lets it use your agent.
        let ssh = "ssh -F /dev/null -o BatchMode=yes -o PasswordAuthentication=no \
                   -o KbdInteractiveAuthentication=no -o GSSAPIAuthentication=no \
                   -o HostbasedAuthentication=no";
        match credentials {
            Credentials::Off => {
                command
                    .args(["-c", "credential.helper="])
                    .env_remove("SSH_AUTH_SOCK")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env(
                        "GIT_SSH_COMMAND",
                        format!("{ssh} -o IdentityAgent=none -o PubkeyAuthentication=no"),
                    )
                    // An empty home, so no `.netrc` gives git a password.
                    .env("HOME", self.dir.join("home"));
            }
            Credentials::Yours => {
                command.env("GIT_SSH_COMMAND", format!("{ssh} -o IdentityFile=none"));
            }
        }
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_SSH_VARIANT", "ssh")
            .env("LC_ALL", "C")
            // No repository around the directory it works in, such as your
            // project's, gives git its configuration.
            .env(
                "GIT_CEILING_DIRECTORIES",
                self.dir.parent().unwrap_or(&self.dir),
            )
            .current_dir(&self.dir)
            .stdin(Stdio::null());
        command
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// What `git <what>` printed, once it succeeded.
fn run(mut command: Command, what: &str) -> io::Result<Output> {
    let output = match command.output() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::new(
                error.kind(),
                "`ap build` needs `git` on your host to fetch a remote source, and there is none",
            ));
        }
        output => output?,
    };
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        let message = format!("git {what} failed: {}", printable(said.trim_end()));
        let asked = (said.lines())
            .filter(|line| !line.starts_with("remote:") && !line.contains("remote error:"))
            .any(|line| ASKED.iter().any(|asked| line.contains(asked)));
        if asked {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                Asked(message),
            ));
        }
        return Err(io::Error::other(message));
    }
    Ok(output)
}

/// The SHA-256 of `data`, in lowercase hex.
fn sha256_hex(data: &[u8]) -> String {
    let mut hash = Sha256Context::new();
    hash.update(data);
    hex(&hash.finish())
}

/// The SHA-256 of `fields`, each after its length, so that none can run
/// into the next, in lowercase hex.
fn key<'a>(fields: impl IntoIterator<Item = &'a [u8]>) -> String {
    let mut hash = Sha256Context::new();
    for field in fields {
        crate::add::field(&mut hash, field);
    }
    hex(&hash.finish())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn read_failed(error: git::Error) -> io::Error {
    match error {
        git::Error::Io(error) => error,
        git::Error::Corrupt(why) => io::Error::new(io::ErrorKind::InvalidData, printable(&why)),
    }
}

/// One `REPO` line, resolved, which [`Repo::image`] turns into a layer.
#[derive(Clone, Debug)]
pub struct Repo {
    /// The URL it was fetched from, which the clone's `origin` names.
    pub url: String,
    pub resolved: Resolved,
    /// The absolute guest path it lands at.
    pub guest: String,
    pub history: bool,
    /// Whether fetching it needs your git credentials, which keeps its
    /// layer apart from one that a fetch without them made.
    pub credentials: bool,
}

impl Repo {
    /// The layer's key: the SHA-256 of everything the image is made from,
    /// in lowercase hex.
    pub fn key(&self) -> String {
        key([
            &b"REPO"[..],
            self.url.as_bytes(),
            &self.resolved.commit.0,
            self.resolved.name.as_deref().unwrap_or("").as_bytes(),
            self.guest.as_bytes(),
            &[u8::from(self.history)],
            &[u8::from(self.credentials)],
        ])
    }

    /// The layer as an uncompressed EROFS image, from the bare repository
    /// `fetched`: the commit's tree at the guest path, with a `.git` beside
    /// it, all owned by `agent`.
    /// `cache` is the download cache, where `git` writes the index.
    /// It reads no object larger than [`MAX_OBJECT`], and fails when the
    /// clone would take more than [`MAX_BLOCKS`].
    pub fn image(&self, fetched: &Path, cache: &Path) -> io::Result<Vec<u8>> {
        let repository = Repository::at(fetched).with_limit(MAX_OBJECT);
        let commit = self.resolved.commit;
        let tree = (repository.object(&commit).map_err(read_failed)?)
            .ok_or_else(|| missing(&commit))?
            .commit()
            .map_err(read_failed)?
            .tree;
        let mut layer = Layer::new(MAX_BLOCKS);
        let mut root = worktree(&repository, &tree, 0, &mut layer)?;
        layer.take(0)?;
        root.entries.insert(
            b".git".to_vec(),
            erofs::Node::Dir(self.git_dir(fetched, cache, &mut layer)?),
        );
        if self.guest.split('/').all(str::is_empty) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a `REPO` can't land at `/`",
            ));
        }
        image_at(&self.guest, root)
    }

    /// The clone's `.git`: `HEAD`, a branch for a branch and a detached
    /// `HEAD` otherwise, `origin` at the URL, the fetched packs, `shallow`
    /// as the fetch wrote it, and the commit's index.
    fn git_dir(&self, fetched: &Path, cache: &Path, layer: &mut Layer) -> io::Result<erofs::Dir> {
        let commit = self.resolved.commit;
        let branch =
            (self.resolved.name.as_deref()).and_then(|name| name.strip_prefix("refs/heads/"));
        let mut config = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\
                          \tbare = false\n\tlogallrefupdates = true\n"
            .to_string();
        config.push_str(&format!(
            "[remote \"origin\"]\n\turl = {}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
            quoted(&self.url)
        ));
        let (head, refs) = match branch {
            Some(branch) => {
                config.push_str(&format!(
                    "[branch {}]\n\tremote = origin\n\tmerge = {}\n",
                    quoted(branch),
                    quoted(&format!("refs/heads/{branch}"))
                ));
                (
                    format!("ref: refs/heads/{branch}\n"),
                    format!(
                        "# pack-refs with: peeled fully-peeled sorted \n\
                         {commit} refs/heads/{branch}\n{commit} refs/remotes/origin/{branch}\n"
                    ),
                )
            }
            None => (format!("{commit}\n"), String::new()),
        };
        let mut files = vec![("HEAD", head.into_bytes()), ("config", config.into_bytes())];
        if !refs.is_empty() {
            files.push(("packed-refs", refs.into_bytes()));
        }
        for (_, data) in &files {
            layer.take(data.len() as u64)?;
        }
        match read(&fetched.join("shallow"), layer) {
            Ok(shallow) => files.push(("shallow", shallow)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        files.push(("index", index(fetched, &commit, cache, layer)?));
        let mut git = dir(BTreeMap::new());
        for (name, data) in files {
            git.entries
                .insert(name.as_bytes().to_vec(), file(0o644, data));
        }
        // `refs`, `refs/heads`, `refs/tags`, and `objects`.
        for _ in 0..4 {
            layer.take(0)?;
        }
        let refs = BTreeMap::from([
            (b"heads".to_vec(), erofs::Node::Dir(dir(BTreeMap::new()))),
            (b"tags".to_vec(), erofs::Node::Dir(dir(BTreeMap::new()))),
        ]);
        git.entries
            .insert(b"refs".to_vec(), erofs::Node::Dir(dir(refs)));
        git.entries.insert(
            b"objects".to_vec(),
            erofs::Node::Dir(objects(&fetched.join("objects"), 0, layer)?),
        );
        Ok(git)
    }
}

/// An uncompressed EROFS image that holds `content` at the absolute `guest`
/// path, which isn't `/`, owned by `agent`, with the directories above it
/// owned as [`crate::add::owner`] says.
fn image_at(guest: &str, content: erofs::Dir) -> io::Result<Vec<u8>> {
    let names: Vec<&str> = guest.split('/').filter(|name| !name.is_empty()).collect();
    let mut top = erofs::Node::Dir(content);
    for name in names.iter().rev() {
        top = erofs::Node::Dir(dir(BTreeMap::from([(name.as_bytes().to_vec(), top)])));
    }
    let erofs::Node::Dir(root) = top else {
        unreachable!("only directories nest");
    };
    let content = names.join("/").into_bytes();
    let owner = |path: &[u8]| crate::add::entry_owner(&content, path);
    let mut image = Vec::new();
    erofs::write_owned(root, &owner, &mut image).map_err(|error| match error {
        erofs::Error::Io(error) => error,
        error => io::Error::new(io::ErrorKind::InvalidData, error.to_string()),
    })?;
    Ok(image)
}

/// One `SKILL` line with a remote source, read from its fetch, which
/// [`Skills::image`] turns into a layer.
pub struct Skills {
    /// The skills it installs, in the order of their directories.
    pub found: Vec<extensions::skill::Skill>,
    /// The tree of each skill's directory, in the same order.
    trees: Vec<Id>,
    /// The bare repository the fetch wrote.
    fetched: PathBuf,
    /// The harness's skills directory, where the layer puts them.
    skills: String,
    /// What the layer is keyed by: the URL, the commit, the subdirectory,
    /// the names, and whether your credentials fetched it.
    key: String,
}

impl Skills {
    /// Reads the skills that `SKILL <source> <names>` installs, where
    /// `source` is `remote` and resolved to `commit`, from the bare
    /// repository `fetched`, which your credentials fetched if
    /// `credentials`. They go in `skills`, the harness's skills directory.
    /// Only the tree below the source's subdirectory is read, and a
    /// subdirectory the commit doesn't have is an error that names it. The
    /// skills are found as SPEC.md's `SKILL` says, and two with one name are
    /// an error.
    pub fn read(
        remote: &agentfile::Remote,
        commit: &Id,
        names: &[String],
        credentials: bool,
        fetched: &Path,
        skills: &str,
    ) -> io::Result<Skills> {
        let repository = Repository::at(fetched);
        let mut tree = (repository.object(commit).map_err(read_failed)?)
            .ok_or_else(|| missing(commit))?
            .commit()
            .map_err(read_failed)?
            .tree;
        let subdirectory = remote.subdirectory.as_deref().unwrap_or("");
        tree = subtree(&repository, &tree, subdirectory)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{commit} has no directory `{}`", printable(subdirectory)),
            )
        })?;
        let mut files = BTreeMap::new();
        list(&repository, &tree, &mut String::new(), 0, &mut files)?;
        let root = match subdirectory.rsplit_once('/') {
            Some((_, last)) => last,
            None if subdirectory.is_empty() => remote.name(),
            None => subdirectory,
        };
        let asked: Vec<&str> = names.iter().map(String::as_str).collect();
        let at = |path: &str| match subdirectory {
            "" => path.to_string(),
            subdirectory => format!("{subdirectory}/{path}"),
        };
        let found =
            extensions::skill::find(root, files.keys().map(String::as_str), &asked, |path| {
                match files.get(path) {
                    Some((0o120000, _)) => Err(io::Error::other("it is a symlink")),
                    Some((_, id)) => blob(&repository, id),
                    None => Err(io::ErrorKind::NotFound.into()),
                }
            });
        let found = crate::add::found_skills(found, &format!("{commit}"), at)?;
        let mut trees = Vec::new();
        for one in &found {
            let id = subtree(&repository, &tree, &one.directory)?;
            trees.push(id.ok_or_else(|| missing(&tree))?);
        }
        let credentials = [u8::from(credentials)];
        let count = (names.len() as u64).to_le_bytes();
        let fields: [&[u8]; 7] = [
            b"SKILL",
            remote.repository.as_bytes(),
            &commit.0,
            subdirectory.as_bytes(),
            skills.as_bytes(),
            &credentials,
            &count,
        ];
        let fields = fields.into_iter().chain(names.iter().map(String::as_bytes));
        Ok(Skills {
            found,
            trees,
            fetched: fetched.to_path_buf(),
            skills: skills.to_string(),
            key: key(fields),
        })
    }

    /// The layer's key.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The layer as an uncompressed EROFS image: each skill's directory, as
    /// `git checkout` writes it, under its name in the skills directory, all
    /// owned by `agent`.
    pub fn image(&self) -> io::Result<Vec<u8>> {
        let repository = Repository::at(&self.fetched);
        let mut placed = BTreeMap::new();
        // A `SKILL`'s layer has no bound.
        let mut layer = Layer::new(u64::MAX);
        for (one, tree) in self.found.iter().zip(&self.trees) {
            let node = erofs::Node::Dir(worktree(&repository, tree, 0, &mut layer)?);
            placed.insert(one.name.as_bytes().to_vec(), node);
        }
        image_at(&self.skills, dir(placed))
    }
}

/// The entries of the tree `id`.
fn entries(repository: &Repository, id: &Id) -> io::Result<Vec<git::TreeEntry>> {
    (repository.object(id).map_err(read_failed)?)
        .ok_or_else(|| missing(id))?
        .entries()
        .map_err(read_failed)
}

/// The tree at `path`, relative to the tree `id`, with `/` between its
/// parts, or `None` if there is no directory there.
fn subtree(repository: &Repository, id: &Id, path: &str) -> io::Result<Option<Id>> {
    let mut id = *id;
    for part in path.split('/').filter(|part| !part.is_empty()) {
        let found = entries(repository, &id)?
            .into_iter()
            .find(|entry| entry.mode == 0o40000 && entry.name == part.as_bytes());
        match found {
            Some(entry) => id = entry.id,
            None => return Ok(None),
        }
    }
    Ok(Some(id))
}

/// The bytes of the blob `id`.
fn blob(repository: &Repository, id: &Id) -> io::Result<Vec<u8>> {
    let object = (repository.object(id).map_err(read_failed)?).ok_or_else(|| missing(id))?;
    if object.kind != Kind::Blob {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{id} is a {}, not a blob", object.kind),
        ));
    }
    Ok(object.data)
}

/// Adds each file and symlink in the tree `id`, which is `rel` below the
/// top, to `files` by its path, with its mode and blob. A path that isn't
/// UTF-8 can't be a skill's, and is left out, as is a submodule.
fn list(
    repository: &Repository,
    id: &Id,
    rel: &mut String,
    depth: usize,
    files: &mut BTreeMap<String, (u32, Id)>,
) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(too_deep());
    }
    for entry in entries(repository, id)? {
        let Ok(name) = std::str::from_utf8(&entry.name) else {
            continue;
        };
        let len = rel.len();
        if !rel.is_empty() {
            rel.push('/');
        }
        rel.push_str(name);
        match entry.mode {
            0o40000 => list(repository, &entry.id, rel, depth + 1, files)?,
            0o160000 => {}
            mode => {
                files.insert(rel.clone(), (mode, entry.id));
            }
        }
        rel.truncate(len);
    }
    Ok(())
}

fn too_deep() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the tree nests deeper than {MAX_DEPTH} directories"),
    )
}

/// The index of `commit`'s tree, as the host's `git read-tree` writes it
/// from the bare repository `fetched`, in the download cache `cache`, once
/// `layer` has taken it.
fn index(fetched: &Path, commit: &Id, cache: &Path, layer: &mut Layer) -> io::Result<Vec<u8>> {
    let work = Work::new(cache)?;
    let output = work.dir.join("index");
    let mut command = work.git(Credentials::Off);
    command
        .arg("--git-dir")
        .arg(fetched)
        .arg("read-tree")
        .arg(OsStr::from_bytes(
            &[b"--index-output=", output.as_os_str().as_bytes()].concat(),
        ))
        .arg(commit.to_string());
    run(command, "read-tree")?;
    read(&output, layer)
}

/// The objects the fetch wrote under `dir`, its packs and any loose
/// object, as git can't change them, once `layer` has taken each.
fn objects(at: &Path, depth: usize, layer: &mut Layer) -> io::Result<erofs::Dir> {
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(at)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name().as_bytes().to_vec();
        if kind.is_dir() && depth == 0 {
            layer.take(0)?;
            let node = erofs::Node::Dir(objects(&entry.path(), 1, layer)?);
            entries.insert(name, node);
        } else if kind.is_file() {
            entries.insert(name, file(0o444, read(&entry.path(), layer)?));
        }
    }
    Ok(dir(entries))
}

/// The file at `path`, which `layer` takes before it is read.
fn read(path: &Path, layer: &mut Layer) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    layer.take(len)?;
    // It may have grown since.
    let mut data = Vec::with_capacity(len as usize);
    file.take(len).read_to_end(&mut data)?;
    Ok(data)
}

/// A layer as it is read: the blocks it may still take, and its blobs.
struct Layer {
    left: u64,
    /// Each blob read so far, which every entry that names it shares, so
    /// that a tree named many times costs blocks, but not memory.
    blobs: HashMap<Id, Rc<[u8]>>,
}

impl Layer {
    /// A layer that may take `blocks`.
    fn new(blocks: u64) -> Layer {
        Layer {
            left: blocks,
            blobs: HashMap::new(),
        }
    }

    /// Takes what a file or symlink of `len` bytes takes, or a directory
    /// with `len` 0: its size in whole blocks, and at least one.
    fn take(&mut self, len: u64) -> io::Result<()> {
        let blocks = len.div_ceil(BLOCK).max(1);
        self.left = self.left.checked_sub(blocks).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the clone would take more than {} GiB",
                    (MAX_BLOCKS * BLOCK) >> 30
                ),
            )
        })?;
        Ok(())
    }

    /// The bytes of the blob `id`, read once.
    fn blob(&mut self, repository: &Repository, id: &Id) -> io::Result<Rc<[u8]>> {
        if let Some(data) = self.blobs.get(id) {
            return Ok(data.clone());
        }
        let data: Rc<[u8]> = blob(repository, id)?.into();
        self.blobs.insert(*id, data.clone());
        Ok(data)
    }
}

/// Quotes a value of git's configuration, so that it reads back as it is.
fn quoted(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn missing(id: &Id) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the fetched repository has no object {id}"),
    )
}

fn dir(entries: BTreeMap<Vec<u8>, erofs::Node>) -> erofs::Dir {
    erofs::Dir {
        mode: 0o755,
        entries,
    }
}

fn file(mode: u16, data: impl AsRef<[u8]> + 'static) -> erofs::Node {
    erofs::Node::File(erofs::File {
        mode,
        size: data.as_ref().len() as u64,
        content: Box::new(Cursor::new(data)),
    })
}

/// The working tree of the tree `id`, as `git checkout` writes it. A
/// submodule is an empty directory, as git leaves one it doesn't fetch. A
/// name that git wouldn't check out, such as `.git`, is an error. `layer`
/// takes each entry once it is read.
fn worktree(
    repository: &Repository,
    id: &Id,
    depth: usize,
    layer: &mut Layer,
) -> io::Result<erofs::Dir> {
    if depth > MAX_DEPTH {
        return Err(too_deep());
    }
    let mut placed = BTreeMap::new();
    for entry in entries(repository, id)? {
        let name = entry.name;
        if matches!(&name[..], b"" | b"." | b"..")
            || name.eq_ignore_ascii_case(b".git")
            || name.contains(&b'/')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the tree has an entry git won't check out, `{}`",
                    printable(&String::from_utf8_lossy(&name))
                ),
            ));
        }
        let node = match entry.mode {
            0o40000 => erofs::Node::Dir(worktree(repository, &entry.id, depth + 1, layer)?),
            0o160000 => erofs::Node::Dir(dir(BTreeMap::new())),
            0o120000 => erofs::Node::Symlink(erofs::Symlink {
                mode: 0o777,
                target: layer.blob(repository, &entry.id)?.to_vec(),
            }),
            0o100755 => file(0o755, layer.blob(repository, &entry.id)?),
            0o100644 | 0o100664 => file(0o644, layer.blob(repository, &entry.id)?),
            mode => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("the tree has an entry with mode {mode:o}"),
                ));
            }
        };
        layer.take(match &node {
            erofs::Node::File(file) => file.size,
            erofs::Node::Symlink(symlink) => symlink.target.len() as u64,
            erofs::Node::Dir(_) => 0,
        })?;
        placed.insert(name, node);
    }
    Ok(dir(placed))
}
