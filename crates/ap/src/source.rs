//! Reads a remote source, by SPEC.md's Sources section, and turns a `REPO`
//! into a layer, by its `### REPO`.
//!
//! The `git` on your host does what touches the network. [`resolve`] asks
//! the remote which commit a ref names with `git ls-remote`, and with a `git
//! fetch` that fetches nothing where that would list every ref, and [`fetch`]
//! runs `git fetch` for that commit into an empty bare repository in the
//! download cache, under `git/<commit>`, or `git/<commit>.history` for the
//! whole history. A fetch with your credentials adds `.<digest>`, the
//! SHA-256 of the URL, so that only a source you approved them for finds
//! what they fetched. Each runs with the [`Credentials`] it is given. With
//! them off, `git` has no configuration but its defaults, no credential
//! helper, no `.netrc` or file that `NETRC` names, no Kerberos ticket, no
//! NTLM login that your host has stored, no ssh key or agent, and no prompt,
//! and a remote that asks for credentials fails it with an error that
//! [`needs_credentials`] tells apart. With yours, it also has your home and
//! your system and global configuration, so their credential helpers find
//! what they keep, and your ssh-agent, and it follows no redirect, and
//! downloads no pack from a URI that the remote names. Either way `git` may
//! use only the `https` and `ssh` transports, asks no other remote for an
//! object, checks every object it receives, checks nothing out, runs no
//! hook, and holds no object larger than [`MAX_OBJECT`] in memory, and no
//! `git` holds more than [`MAX_DATA`] in all. Of what `git` writes, `ap`
//! holds the last [`MAX_SAID`] of its messages, and at most [`MAX_PRINTED`]
//! of the rest.
//!
//! [`Repo::image`] reads the fetched objects with `crates/git`, and writes
//! the clone: the commit's tree, and a `.git` that holds the fetched packs,
//! the refs, and the tree's index. The clone is held in memory, so what the
//! remote sends is bounded: it reads no object larger than [`MAX_OBJECT`],
//! and a clone takes at most [`MAX_BLOCKS`] blocks.
//!
//! A [`Local`] is a repository on your host. No `git` reads it, because
//! what an agent wrote there can name programs for `git` to run. `crates/git`
//! reads its `HEAD` and its objects through the directory's open handle, and
//! follows no symlink in it. The clone has one pack, of the objects that the
//! commit reaches and no other.
//!
//! [`Skills::read`] finds the skills that a `SKILL` with a remote source
//! installs, in the commit's tree below its subdirectory, by SPEC.md's
//! `### SKILL`, and [`Skills::image`] writes them, and nothing else from the
//! commit, into the harness's skills directory. What the remote sends is
//! bounded the same way: neither reads an object larger than
//! [`MAX_OBJECT`], finding the skills reads at most [`MAX_BLOCKS`] of the
//! tree, at most [`MAX_SKILLS`] are read, and their layer takes at most
//! [`MAX_BLOCKS`].
//!
//! [`Tree`] is the same part of a commit for a `PLUGIN` or an `MCP` with a
//! remote source, which [`crate::add::Layer::remote_plugins`] and
//! [`crate::add::Layer::remote_mcp`] read as they do a local one. It holds
//! the name of each blob, and reads one only when a reader asks for it, or,
//! through [`Blobs`], when the layer is written. It reads no object larger
//! than [`MAX_OBJECT`], at most [`MAX_TREE`] of the tree, and
//! [`MAX_COMPONENTS`] of manifests and components, which an `MCP` can't
//! reach, and the layer takes at most [`MAX_BLOCKS`]. An entry
//! of a marketplace can name a plugin in another repository, whose tree takes
//! its part of the same [`Budget`].

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Cursor, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use ::store::FileLock;
use agentfile::{Harness, printable};
use git::{Id, Kind, Repository, Target};
use graviola::hashing::sha2::Sha256Context;

use crate::add::{Data, Entry};
use crate::paths::{self, HostPath};

/// The ref a source without one names: the remote's default branch.
pub const DEFAULT: &str = "HEAD";

/// How deep a tree may nest, as git's default `core.maxTreeDepth`.
const MAX_DEPTH: usize = 2048;

/// The largest object that `ap build` reads of a remote source, or of a
/// local `REPO`, 512 MiB.
const MAX_OBJECT: usize = 512 << 20;

/// The most bytes of objects that a local `REPO` may take to read, 1 TiB, as
/// [`Repository::with_total`] counts them. In December 2026, the history of
/// python/cpython took 437 GiB, with 980,800 objects.
const MAX_READ: u64 = 1 << 40;

/// The most bytes of a `git`'s messages that [`run`] keeps, which are its
/// last. `git` passes on any text that the remote sends for you to read.
const MAX_SAID: usize = 64 << 10;

/// The most bytes that [`run`] reads of what a `git` prints, 16 MiB. `git
/// ls-remote` prints each ref of the remote's that ends in the one asked for.
const MAX_PRINTED: usize = 16 << 20;

/// The most bytes of data that a `git`, or a program that it starts, holds in
/// memory, 3 GiB. `git` keeps each ref that a remote lists, even one that
/// `ap` didn't ask for. In December 2026, chromium/src listed 10.4 million,
/// and `git ls-remote` peaked at 2.2 GiB for them. A `git fetch` of a commit
/// lists no refs, unless the server speaks only git's first protocol, and
/// then each takes twice as much. The limit also covers an object of
/// [`MAX_OBJECT`], its base, and its delta.
const MAX_DATA: u64 = 3 << 30;

/// How often macOS checks the physical memory footprint of `git` and the
/// programs that it starts.
#[cfg(target_os = "macos")]
const WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

/// The least that an object takes in a clone: 28 bytes in the pack's index,
/// and in the pack a byte before a zlib stream, which is at least 8.
const LEAST_OBJECT: u64 = 28 + 1 + 8;

/// A block of a layer, where each file, directory, and symlink takes whole
/// blocks of its own.
const BLOCK: u64 = 4096;

/// The most blocks a clone takes, 4 GiB. `torvalds/linux` at depth 1
/// took 2.1 GiB in November 2026, and `ap build` peaked at 3.7 GiB of
/// memory for it.
const MAX_BLOCKS: u64 = (4 << 30) / BLOCK;

/// The most skills a `SKILL` installs. A skill's front matter holds at
/// most 64 KiB, which takes up to 1.2 MB once it is read.
const MAX_SKILLS: usize = 256;

/// The most blocks of its tree that a `PLUGIN` or an `MCP` reads, 1 GiB, as
/// the paths are held in memory.
const MAX_TREE: u64 = (1 << 30) / BLOCK;

/// The most blocks of manifests and components that a `PLUGIN` reads, 16
/// MiB. Each is held in memory, and what a reader makes of it takes more.
const MAX_COMPONENTS: u64 = (16 << 20) / BLOCK;

/// The most bytes of a manifest or a component that a reader looks at.
const MAX_COMPONENT: usize = extensions::mcp::MAX_FILE;

/// What the layer of a [`Tree`]'s files would do past [`MAX_BLOCKS`].
const LAYER: &str = "the layer would take";

/// What listing a [`Tree`]'s files would do past [`MAX_TREE`].
const LISTING: &str = "listing the files would read";

/// What a `PLUGIN`'s pack indexes would do past [`MAX_OBJECT`] in all.
const INDEXES: &str = "the pack indexes would take";

/// The file whose directory is a skill.
const SKILL_MD: &str = "SKILL.md";

/// Which credentials `git` may use, by SPEC.md's Sources section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Credentials {
    Off,
    /// Your ssh-agent, and your system and global git configuration, with
    /// their credential helpers, and your `.netrc` or the file that `NETRC`
    /// names.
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

/// What `git` says, in English, before the status code, when the remote
/// redirects a request that it doesn't follow. What the remote itself says
/// doesn't count, as for [`ASKED`].
const REDIRECTED: &str = "The requested URL returned error: 3";

/// What `git`, or a program that it starts, says, in English and in either
/// case, when it can't have the memory it asks for. What the remote itself
/// says doesn't count, as for [`ASKED`].
const NO_MEMORY: &str = "out of memory";

/// What `git fetch` says, in English, when the remote doesn't have the ref it
/// asks for. What the remote itself says doesn't count, as for [`ASKED`].
const NO_REF: &str = "couldn't find remote ref ";

/// How macOS's `sandbox-exec` says that there is no `git`.
const NO_GIT: &str = "sandbox-exec: execvp() of 'git' failed: No such file";

/// The program that runs in place of `git http-fetch`.
const NO_HTTP_FETCH: &str = "#!/bin/sh
echo 'the source left out objects, and named a URI to download them from' >&2
exit 1
";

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
///
/// A remote can have millions of refs that are neither branches nor tags, so
/// it lists every ref only for [`DEFAULT`], which `git ls-remote` can't
/// narrow, and for a ref that is, or could be, of another kind.
pub fn resolve(
    url: &str,
    reference: &str,
    cache: &Path,
    credentials: Credentials,
) -> io::Result<Resolved> {
    if let Some(commit) = Id::from_hex(reference) {
        return Ok(Resolved { name: None, commit });
    }
    let list = |kinds: &[&str]| list_refs(url, reference, kinds, cache, credentials);
    let below = reference.strip_prefix("refs/").unwrap_or(reference);
    let (symbolic, refs) = if below.starts_with("heads/") || below.starts_with("tags/") {
        list(&BRANCHES_AND_TAGS)?
    } else if reference == DEFAULT || reference.starts_with("refs/") {
        list(&[])?
    } else {
        let listed = list(&BRANCHES_AND_TAGS)?;
        match lacks(url, &format!("refs/{reference}"), cache, credentials)? {
            true => listed,
            false => list(&[])?,
        }
    };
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

/// Makes `git ls-remote` ask for no ref but the branches and the tags. A git
/// older than 2.46 doesn't know `--branches`, the newer name of `--heads`.
const BRANCHES_AND_TAGS: [&str; 2] = ["--heads", "--tags"];

/// What `HEAD` names in the repository at `url`, if it is listed, and each
/// ref there that ends in `reference`, of the `kinds` that these options of
/// `git ls-remote` name, or of every kind without any.
fn list_refs(
    url: &str,
    reference: &str,
    kinds: &[&str],
    cache: &Path,
    credentials: Credentials,
) -> io::Result<(Option<String>, BTreeMap<String, Id>)> {
    let work = Work::new(cache)?;
    let mut command = work.remote(credentials, url)?;
    // An annotated tag is listed again, peeled, as `<tag>^{}`, which only
    // its own pattern matches.
    let peeled = format!("{reference}^{{}}");
    command.args(["ls-remote", "--symref"]).args(kinds);
    command.args(["--", url, reference, &peeled]);
    let printed = run(command, "ls-remote")?;
    let mut symbolic = None;
    let mut refs = BTreeMap::new();
    for line in String::from_utf8_lossy(&printed).lines() {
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
    Ok((symbolic, refs))
}

/// Whether `git` says that the repository at `url` has no ref with the full
/// name `name`. It doesn't when it fails in any other way.
///
/// `git ls-remote` can't ask for one ref, and `git fetch` does. This fetch
/// always fails, before it asks for an object: `git` first looks for the ref,
/// and then refuses to fetch it into the branch that a repository is on.
fn lacks(url: &str, name: &str, cache: &Path, credentials: Credentials) -> io::Result<bool> {
    let work = Work::new(cache)?;
    let repository = work.init(&[])?;
    let mut command = work.fetch(credentials, url, &repository.join(".git"))?;
    let into = format!("{name}:refs/heads/main");
    command.args(["--depth=1", "--", url, &into]);
    Ok(run(command, "fetch").is_err_and(|error| error.kind() == io::ErrorKind::NotFound))
}

/// The bare repository in the download cache `cache` that holds `commit`
/// from the repository at `url`, with its whole history if `history`, as
/// `credentials` fetched it. One that the cache doesn't hold whole is
/// fetched, and fails when its pack indexes are larger than [`MAX_OBJECT`],
/// alone or in all. It gets its final name once it is on disk.
pub fn fetch(
    url: &str,
    commit: &Id,
    history: bool,
    cache: &Path,
    credentials: Credentials,
) -> io::Result<PathBuf> {
    let fetched = fetched(url, commit, history, cache, credentials);
    if is_whole(&fetched) {
        return Ok(fetched);
    }
    let work = Work::new(cache)?;
    let repository = work.init(&["--bare"])?;
    let mut command = work.fetch(credentials, url, &repository)?;
    if !history {
        command.arg("--depth=1");
    }
    command.args(["--", url, &commit.to_string()]);
    run(command, "fetch")?;
    match Repository::at(&repository)
        .with_limit(MAX_OBJECT)
        .kind(commit)
    {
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
    let failed =
        |error: io::Error| io::Error::new(error.kind(), format!("{}: {error}", fetched.display()));
    // `git` syncs its packs, and not the rest.
    sync_tree(&repository).map_err(failed)?;
    match fs::rename(&repository, &fetched) {
        Ok(()) => sync(fetched.parent().unwrap_or(cache)).map_err(failed)?,
        // Another `ap` fetched it first.
        Err(_) if is_whole(&fetched) => {}
        // A power loss broke the one there. Only its `shallow` is replaced,
        // which is the same for each fetch of the commit, so that whatever
        // another `ap` reads there stays.
        Err(error) => fs::rename(repository.join("shallow"), fetched.join("shallow"))
            .map_err(|_| failed(error))
            .and_then(|()| sync(&fetched).map_err(failed))?,
    }
    Ok(fetched)
}

/// Whether the repository `fetched` is in the download cache, and a power
/// loss didn't break it. An `ap` that didn't sync what it fetched could leave
/// its `shallow` empty, which `git` never writes.
fn is_whole(fetched: &Path) -> bool {
    fs::symlink_metadata(fetched).is_ok()
        && !fs::symlink_metadata(fetched.join("shallow")).is_ok_and(|shallow| shallow.len() == 0)
}

/// Syncs each file and directory below the directory `dir`, and then `dir`.
fn sync_tree(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        match entry.file_type()?.is_dir() {
            true => sync_tree(&entry.path())?,
            false => sync(&entry.path())?,
        }
    }
    sync(dir)
}

/// Syncs the file or directory at `path`.
fn sync(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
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
    is_whole(&fetched).then_some(fetched)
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
        name.push_str(&::store::sha256(url.as_bytes()));
    }
    cache.join("git").join(name)
}

/// The service that keeps your stored logins on macOS: NTLM ones, such as
/// that of a file server, and Kerberos tickets.
#[cfg(target_os = "macos")]
const STORED_LOGINS: &std::ffi::CStr = c"com.apple.GSSCred";

/// A sandbox that keeps a process from [`STORED_LOGINS`], and from nothing
/// else.
#[cfg(target_os = "macos")]
const NO_STORED_LOGINS: &str =
    "(version 1)(allow default)(deny mach-lookup (global-name \"com.apple.GSSCred\"))";

/// `git`, which finds no login that macOS has stored. There, a remote that
/// asks for `Negotiate` gets any NTLM one, whoever it is for, when the URL
/// names a user. No setting of `git` turns that off, and Apple's library
/// reads none from the environment. So `git` runs in a sandbox, unless `ap`
/// is already in one that does the same, because macOS starts none inside
/// another.
fn without_stored_logins() -> Command {
    #[cfg(target_os = "macos")]
    if !is_kept_from(std::process::id(), STORED_LOGINS) {
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command.args(["-p", NO_STORED_LOGINS, "git"]);
        return command;
    }
    Command::new("git")
}

/// Whether the sandbox of the process `pid`, if it has one, keeps it from
/// looking up `service`.
#[cfg(target_os = "macos")]
fn is_kept_from(pid: u32, service: &std::ffi::CStr) -> bool {
    use std::ffi::{c_char, c_int};

    // From libSystem, which the SDK gives no header for this. WebKit and
    // Chromium declare it the same way.
    unsafe extern "C" {
        fn sandbox_check(pid: libc::pid_t, operation: *const c_char, filter: c_int, ...) -> c_int;
    }
    // A global name, with no report in the log when it is denied.
    const GLOBAL_NAME: c_int = 2 | 0x4000_0000;
    let operation = c"mach-lookup".as_ptr();
    // SAFETY: both strings end in a NUL and outlive the call, and this
    // filter takes one string.
    unsafe { sandbox_check(pid as _, operation, GLOBAL_NAME, service.as_ptr()) == 1 }
}

/// How the name of each [`Work`]'s directory starts.
const PARTIAL: &str = ".partial.";

/// The extension that names the lock of a [`Work`]'s directory, beside it.
const LOCK: &str = "lock";

/// Removes the directory of each [`Work`] that a killed process left in the
/// download cache `cache`, and its lock. What it can't remove stays.
pub(crate) fn clean(cache: &Path) {
    let entries = fs::read_dir(cache.join("git")).into_iter().flatten();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.as_bytes().starts_with(PARTIAL.as_bytes()) {
            continue;
        }
        // The lock can be all that a killed process left.
        let mut dir = entry.path();
        if dir.extension() == Some(OsStr::new(LOCK)) {
            dir.set_extension("");
        }
        if let Ok(Some(_lock)) = lock(&dir) {
            let _ = ::store::remove_tree(&dir);
        }
    }
}

/// Takes the lock of the directory `dir` of a [`Work`], unless another holds
/// it.
fn lock(dir: &Path) -> io::Result<Option<FileLock>> {
    FileLock::try_take(dir.with_added_extension(LOCK))
}

/// A directory of its own in the download cache, which holds what `git`
/// works in and an empty home for it, and which goes when this does.
struct Work {
    dir: PathBuf,
    /// Taken before the directory is made, and let go once it is gone, so that
    /// [`clean`] removes the directory only if this process was killed.
    _lock: FileLock,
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
            let dir = parent.join(format!("{PARTIAL}{}.{id}", std::process::id()));
            // A process of another container can have the same id.
            let Some(lock) = lock(&dir).map_err(failed)? else {
                continue;
            };
            match fs::create_dir(&dir) {
                Ok(()) => {
                    let work = Work { dir, _lock: lock };
                    fs::create_dir(work.dir.join("home")).map_err(failed)?;
                    return Ok(work);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(failed(error)),
            }
        }
    }

    /// `git`, with `credentials`, for what asks no remote.
    fn git(&self, credentials: Credentials) -> Command {
        self.with(Command::new("git"), credentials)
    }

    /// `command`, which starts `git`, with `credentials`, as this module
    /// says. Of the environment that names git, only `GIT_SSL_CAINFO`, the
    /// certificates you trust, stays. It speaks English, so that [`ASKED`],
    /// [`REDIRECTED`], and [`NO_MEMORY`] read what it says, and holds no more
    /// than an object of [`MAX_OBJECT`], its base, and its delta at once,
    /// beside a cache of 96 MiB, and holds at most [`MAX_DATA`] in all.
    fn with(&self, mut command: Command, credentials: Credentials) -> Command {
        crate::unblock_signals(&mut command);
        #[cfg(target_os = "linux")]
        limit_data(&mut command);
        for (name, _) in std::env::vars_os() {
            let bytes = name.as_bytes();
            if bytes.starts_with(b"GIT_") && bytes != b"GIT_SSL_CAINFO" {
                command.env_remove(&name);
            }
        }
        command.env_remove("SSH_ASKPASS");
        let config = [
            // Your system and global configuration can't allow another
            // transport, or stop the checks.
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
            // It asks for no URI to download a pack from, so the remote
            // sends everything itself.
            "fetch.uriProtocols=",
            "init.defaultBranch=main",
            // It resolves one delta at a time, and keeps the bases of
            // others in no more than git's default cache, whatever your
            // configuration says.
            "pack.threads=1",
            "core.deltaBaseCacheLimit=96m",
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
                    // By default, `git` tries your Kerberos ticket when the
                    // remote asks for one. For a URL that names a user, and
                    // a redirect can lead to one, it does so whatever this
                    // setting says. So it gets an empty ticket cache, and an
                    // empty keytab, which could otherwise fill the cache. A
                    // proxy that asks for a ticket gets none either, because
                    // one cache serves both. On macOS, a principal that
                    // `KRB5CCPRINCIPAL` names is found in your other caches,
                    // whatever cache `KRB5CCNAME` names.
                    .args(["-c", "http.emptyAuth=false"])
                    .env_remove("KRB5CCPRINCIPAL")
                    .env("KRB5CCNAME", "MEMORY:none")
                    .env("KRB5_CLIENT_KTNAME", "FILE:/dev/null")
                    // `Negotiate` can also carry NTLM, when Kerberos loads a
                    // plugin for it. That one sends the login in the file
                    // that `NTLM_USER_FILE` names, or one that winbind
                    // keeps. So Kerberos reads an empty list of plugins in
                    // place of the system's. MIT Kerberos before 1.18 and
                    // Heimdal 7 don't read this list, so the file goes too.
                    .env("GSS_MECH_CONFIG", "/dev/null")
                    .env_remove("NTLM_USER_FILE")
                    .env_remove("SSH_AUTH_SOCK")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    // A git older than 2.32 doesn't know the one above, and
                    // reads your global configuration from here.
                    .env_remove("XDG_CONFIG_HOME")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env(
                        "GIT_SSH_COMMAND",
                        format!("{ssh} -o IdentityAgent=none -o PubkeyAuthentication=no"),
                    )
                    // An empty home, so no `.netrc` gives git a password, and
                    // an older git finds no configuration there either.
                    // `NETRC` can name such a file anywhere.
                    .env_remove("NETRC")
                    .env("HOME", self.dir.join("home"));
            }
            Credentials::Yours => {
                command.env("GIT_SSH_COMMAND", format!("{ssh} -o IdentityFile=none"));
            }
        }
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            // Your configuration can accept another remote that the remote
            // names, and no setting here can undo that. This keeps `git`
            // from asking it for the objects that the remote leaves out.
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_SSH_VARIANT", "ssh")
            .env("LC_ALL", "C")
            // No allocation holds an object larger than one `ap` reads,
            // with the NUL git adds after it, whatever the remote sends.
            .env("GIT_ALLOC_LIMIT", (MAX_OBJECT + 1).to_string())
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

    /// A new repository, which `git init` makes with `options`.
    fn init(&self, options: &[&str]) -> io::Result<PathBuf> {
        let repository = self.dir.join("repository");
        let mut init = self.git(Credentials::Off);
        init.args(["init", "--quiet", "--template="])
            .args(options)
            .arg(&repository);
        run(init, "init")?;
        Ok(repository)
    }

    /// A `git fetch` from the remote at `url`, with `credentials`, into the
    /// repository whose git directory is `git_dir`, for the caller to say
    /// what it fetches.
    fn fetch(&self, credentials: Credentials, url: &str, git_dir: &Path) -> io::Result<Command> {
        let mut command = self.remote(credentials, url)?;
        command
            .arg("--git-dir")
            .arg(git_dir)
            // Everything stays in packs, so a clone can copy them as they are.
            .args(["-c", "fetch.unpackLimit=1", "-c", "transfer.unpackLimit=1"])
            .args(["fetch", "--quiet", "--no-tags", "--no-write-fetch-head"])
            .arg("--no-recurse-submodules");
        Ok(command)
    }

    /// `git`, with `credentials`, for the remote at `url`. Without yours, it
    /// is [`without_stored_logins`]. With your credentials it follows no
    /// redirect, which would ask your credential helpers for another host.
    /// Your configuration can set that for the URL that `git` asks, which it
    /// can also rewrite from `url`, and which is more specific than a
    /// setting for every URL, so this sets both. The one for every URL is an
    /// argument, as the rest are, so that a `git` older than 2.31, which
    /// reads no configuration from the environment, still has it. The one
    /// for that URL is in the environment, where an `=` in it can't end the
    /// name.
    ///
    /// With your credentials it also downloads no pack from a URI that the
    /// remote names, even one that it didn't ask for. Git does that only in
    /// `git http-fetch`, with no setting to stop it, so it finds a program
    /// that fails in its place. The rest of git's programs it finds on
    /// `PATH`. Git puts the directory of that program on `PATH` as it is, so
    /// a `:` in it would hide the program, and is an error.
    fn remote(&self, credentials: Credentials, url: &str) -> io::Result<Command> {
        if credentials == Credentials::Off {
            return Ok(self.with(without_stored_logins(), credentials));
        }
        let mut command = self.git(credentials);
        let line = |args: &[&str], what: &str| {
            let mut command = self.git(credentials);
            command.args(args);
            let mut line = run(command, what)?;
            line.truncate(line.trim_ascii_end().len());
            Ok::<_, io::Error>(OsString::from_vec(line))
        };
        let asked = line(&["ls-remote", "--get-url", "--", url], "ls-remote")?;
        let mut key = OsString::from("http.");
        key.push(asked);
        key.push(".followRedirects");

        let programs = self.dir.join("programs");
        if programs.as_os_str().as_bytes().contains(&b':') {
            // This is `<cache>/git/.partial.<pid>.<id>`, and goes.
            let cache = self.dir.ancestors().nth(2).unwrap_or(&self.dir);
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "your git credentials can't be used while the path of the cache directory {} contains a `:`",
                    printable(&cache.to_string_lossy())
                ),
            ));
        }
        fs::create_dir(&programs)?;
        let refuses = programs.join("git-http-fetch");
        fs::write(&refuses, NO_HTTP_FETCH)?;
        fs::set_permissions(&refuses, fs::Permissions::from_mode(0o755))?;
        let mut path = std::env::var_os("PATH").unwrap_or_default();
        path.push(":");
        path.push(line(&["--exec-path"], "--exec-path")?);
        command
            .args(["-c", "http.followRedirects=false"])
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", key)
            .env("GIT_CONFIG_VALUE_0", "false")
            .env("GIT_EXEC_PATH", programs)
            .env("PATH", path);
        Ok(command)
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Limits the data that the process `command` starts, and each that it starts
/// in turn, holds in memory to [`MAX_DATA`], or to less if `ap` has a lower
/// limit. A limit on the address space would also count what a credential
/// helper's runtime reserves and never uses. macOS counts that in both, so
/// [`watch`] limits it there instead.
#[cfg(target_os = "linux")]
fn limit_data(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: both calls are async-signal-safe, and take only `limit`.
    unsafe {
        command.pre_exec(|| {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_DATA, &raw mut limit) != 0 {
                return Err(io::Error::last_os_error());
            }
            limit.rlim_cur = limit.rlim_cur.min(MAX_DATA);
            limit.rlim_max = limit.rlim_max.min(MAX_DATA);
            match libc::setrlimit(libc::RLIMIT_DATA, &raw const limit) {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        });
    }
}

/// Calls one of `libproc`'s PID-listing functions (`proc_listpgrppids` or
/// `proc_listchildpids`), which returns the number of `pid_t` values written,
/// growing the buffer if it fills.
#[cfg(target_os = "macos")]
fn list_pids(call: impl Fn(*mut libc::c_void, libc::c_int) -> libc::c_int) -> Vec<libc::pid_t> {
    const MAX_PIDS: usize = 1 << 16;
    let mut pids = vec![0 as libc::pid_t; 64];
    loop {
        let Ok(bytes) = libc::c_int::try_from(
            pids.len()
                .saturating_mul(std::mem::size_of::<libc::pid_t>()),
        ) else {
            return Vec::new();
        };
        let count = call(pids.as_mut_ptr().cast(), bytes);
        if count <= 0 {
            return Vec::new();
        }
        let count = count as usize;
        if count < pids.len() || pids.len() >= MAX_PIDS {
            pids.truncate(count.min(pids.len()));
            pids.retain(|&pid| pid > 0);
            return pids;
        }
        pids.resize(pids.len().saturating_mul(2).min(MAX_PIDS), 0);
    }
}

/// Lists the PIDs in process group `group`.
#[cfg(target_os = "macos")]
fn group_pids(group: libc::pid_t) -> Vec<libc::pid_t> {
    // SAFETY: `list_pids` passes a valid writable buffer of `bytes` bytes.
    list_pids(|buf, bytes| unsafe { libc::proc_listpgrppids(group, buf, bytes) })
}

/// Lists the direct children of `parent`.
#[cfg(target_os = "macos")]
fn child_pids(parent: libc::pid_t) -> Vec<libc::pid_t> {
    // SAFETY: `list_pids` passes a valid writable buffer of `bytes` bytes.
    list_pids(|buf, bytes| unsafe { libc::proc_listchildpids(parent, buf, bytes) })
}

/// The physical memory footprint and start timestamp of `pid`.
#[cfg(target_os = "macos")]
fn usage(pid: libc::pid_t) -> io::Result<(u64, u64)> {
    // SAFETY: `rusage_info_v0` is a plain C struct of integers.
    let mut info: libc::rusage_info_v0 = unsafe { std::mem::zeroed() };
    let buffer = (&raw mut info).cast::<libc::rusage_info_t>();
    // SAFETY: `info` matches `RUSAGE_INFO_V0` and outlives the call.
    match unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V0, buffer) } {
        0 => Ok((info.ri_phys_footprint, info.ri_proc_start_abstime)),
        _ => Err(io::Error::last_os_error()),
    }
}

/// `root`, every descendant started by it (including ones seen earlier whose
/// parent has since exited), and every member of any process group a
/// descendant created apart from `own_group`. `known` keeps each non-`root`
/// PID with its `ri_proc_start_abstime` so reparented descendants stay tracked
/// and recycled PIDs are pruned.
#[cfg(target_os = "macos")]
fn tracked_pids(
    root: libc::pid_t,
    own_pid: libc::pid_t,
    own_group: libc::pid_t,
    groups: &mut BTreeSet<libc::pid_t>,
    known: &mut BTreeMap<libc::pid_t, u64>,
) -> Vec<libc::pid_t> {
    fn push(
        found: &mut Vec<libc::pid_t>,
        seen: &mut BTreeSet<libc::pid_t>,
        own_pid: libc::pid_t,
        pid: libc::pid_t,
    ) {
        if pid > 0 && pid != own_pid && seen.insert(pid) {
            found.push(pid);
        }
    }
    known.retain(|&pid, &mut started| usage(pid).is_ok_and(|(_, current)| current == started));
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    push(&mut found, &mut seen, own_pid, root);
    for &pid in known.keys() {
        push(&mut found, &mut seen, own_pid, pid);
    }
    groups.retain(|&group| {
        let members = group_pids(group);
        for &pid in &members {
            push(&mut found, &mut seen, own_pid, pid);
        }
        !members.is_empty()
    });
    let mut index = 0;
    while index < found.len() {
        let parent = found[index];
        index += 1;
        if parent != root
            && !known.contains_key(&parent)
            && let Ok((_, started)) = usage(parent)
        {
            known.insert(parent, started);
        }
        // SAFETY: `getpgid` takes any pid and returns -1 on error.
        let group = unsafe { libc::getpgid(parent) };
        if group > 0 && group != own_group && groups.insert(group) {
            for pid in group_pids(group) {
                push(&mut found, &mut seen, own_pid, pid);
            }
        }
        for child in child_pids(parent) {
            push(&mut found, &mut seen, own_pid, child);
        }
    }
    found
}

/// Stops `root`, every descendant started by it, and every process group in
/// `groups` (all distinct from `own_group`).
///
/// Holding every tracked process and group still with `SIGSTOP` first keeps a
/// shell from seeing a child die and starting another before its own kill,
/// without ever signaling `own_group`. Non-`root` PIDs are signaled only while
/// their start timestamp still matches `known`.
#[cfg(target_os = "macos")]
fn stop_all(
    root: libc::pid_t,
    own_pid: libc::pid_t,
    own_group: libc::pid_t,
    groups: &mut BTreeSet<libc::pid_t>,
    known: &mut BTreeMap<libc::pid_t, u64>,
) {
    let signal_pid = |pid: libc::pid_t, signal: libc::c_int, known: &BTreeMap<libc::pid_t, u64>| {
        if pid != root {
            let Some(&started) = known.get(&pid) else {
                return;
            };
            if !usage(pid).is_ok_and(|(_, current)| current == started) {
                return;
            }
        }
        // SAFETY: `pid` is positive, never `own_pid`, and matches `root` or
        // its recorded start timestamp.
        unsafe { libc::kill(pid, signal) };
    };
    let mut stopped = BTreeSet::new();
    let mut pids = Vec::new();
    for _ in 0..16 {
        pids = tracked_pids(root, own_pid, own_group, groups, known);
        let mut added = false;
        for &group in groups.iter() {
            // SAFETY: `group` is positive and never `own_group`.
            unsafe { libc::killpg(group, libc::SIGSTOP) };
        }
        for &pid in &pids {
            if stopped.insert(pid) {
                added = true;
            }
            signal_pid(pid, libc::SIGSTOP, known);
        }
        if !added {
            break;
        }
    }
    for &pid in &pids {
        signal_pid(pid, libc::SIGKILL, known);
    }
    for &group in groups.iter() {
        for _ in 0..64 {
            // SAFETY: `group` is positive and never `own_group`.
            if unsafe { libc::killpg(group, libc::SIGKILL) } != 0 {
                break;
            }
            thread::yield_now();
        }
    }
}

/// What [`watch`] saw while `git` ran on macOS.
#[cfg(target_os = "macos")]
enum WatchOutcome {
    WithinLimit,
    Exceeded,
    Unreadable(io::Error),
}

/// Watches the physical memory footprint of `root` and every program it starts,
/// stopping them all if any goes past `limit` or if `root`'s footprint can't
/// be read.
///
/// Checks run every [`WATCH_INTERVAL`], so a process can briefly exceed
/// `limit` between checks. A descendant that double-forks between checks can
/// escape before it is seen, and one that outlives `root` after closing its
/// pipes is no longer watched once `run` returns.
#[cfg(target_os = "macos")]
fn watch(
    root: libc::pid_t,
    limit: u64,
    stop: std::sync::mpsc::Receiver<()>,
    on_poll: impl Fn(&BTreeMap<libc::pid_t, u64>),
) -> WatchOutcome {
    let own_pid = std::process::id() as libc::pid_t;
    // SAFETY: `getpgrp` has no preconditions.
    let own_group = unsafe { libc::getpgrp() };
    let mut groups = BTreeSet::new();
    let mut known = BTreeMap::new();
    loop {
        let pids = tracked_pids(root, own_pid, own_group, &mut groups, &mut known);
        on_poll(&known);
        match usage(root) {
            Ok((used, _)) if used > limit => {
                stop_all(root, own_pid, own_group, &mut groups, &mut known);
                return WatchOutcome::Exceeded;
            }
            Ok(_) => {}
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => {
                stop_all(root, own_pid, own_group, &mut groups, &mut known);
                return WatchOutcome::Unreadable(error);
            }
        }
        if pids.iter().filter(|&&pid| pid != root).any(|&pid| {
            known.get(&pid).is_some_and(|&started| {
                usage(pid).is_ok_and(|(used, s)| s == started && used > limit)
            })
        }) {
            stop_all(root, own_pid, own_group, &mut groups, &mut known);
            return WatchOutcome::Exceeded;
        }
        match stop.recv_timeout(WATCH_INTERVAL) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return WatchOutcome::WithinLimit;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// What `git <what>` printed, once it succeeded. More than [`MAX_PRINTED`]
/// is an error, and an error holds the last [`MAX_SAID`] of its messages. A
/// ref that the remote doesn't have is a `NotFound` error.
fn run(command: Command, what: &str) -> io::Result<Vec<u8>> {
    run_with_limit(command, what, MAX_DATA)
}

/// [`run`], enforcing `limit` bytes of physical memory per process on macOS.
fn run_with_limit(command: Command, what: &str, limit: u64) -> io::Result<Vec<u8>> {
    #[cfg(target_os = "macos")]
    {
        run_watched(command, what, limit, |_| {})
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = limit;
        run_watched(command, what)
    }
}

fn run_watched(
    mut command: Command,
    what: &str,
    #[cfg(target_os = "macos")] limit: u64,
    #[cfg(target_os = "macos")] on_poll: impl Fn(&BTreeMap<libc::pid_t, u64>) + Send,
) -> io::Result<Vec<u8>> {
    let none = || {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "`ap build` needs `git` on your host to fetch a remote source, and there is none",
        ))
    };
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut git = match command.spawn() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return none(),
        git => git?,
    };
    let (Some(stdout), Some(stderr)) = (git.stdout.take(), git.stderr.take()) else {
        return Err(io::Error::other("git has no output to read"));
    };
    #[cfg(target_os = "macos")]
    let pid = git.id();
    let mut printed = Vec::new();
    let (read, said, exited, watched) = thread::scope(|scope| {
        let said = scope.spawn(|| last(stderr, MAX_SAID));
        #[cfg(target_os = "macos")]
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        #[cfg(target_os = "macos")]
        let watcher = scope.spawn(move || watch(pid as libc::pid_t, limit, stop_rx, on_poll));
        // This closes the pipe, so a `git` with more to print ends.
        let read = stdout
            .take(MAX_PRINTED as u64 + 1)
            .read_to_end(&mut printed);
        let said = said.join();
        #[cfg(target_os = "macos")]
        let (exited, watched) = {
            // Wait without reaping so `pid` stays reserved until `watch` stops.
            let exited = crate::runs::wait_for_exit(pid, None);
            drop(stop_tx);
            let watched = watcher
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            (exited, watched)
        };
        #[cfg(not(target_os = "macos"))]
        let (exited, watched): (io::Result<bool>, ()) = (Ok(true), ());
        (read, said, exited, watched)
    });
    let status = git.wait()?;
    exited?;
    read?;
    let (said, cut) = said.unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
    if printed.len() > MAX_PRINTED {
        return Err(io::Error::other(format!(
            "git {what} printed more than {} MiB, the most that `ap` reads",
            MAX_PRINTED >> 20
        )));
    }
    #[cfg(target_os = "macos")]
    match watched {
        WatchOutcome::WithinLimit => {}
        WatchOutcome::Exceeded => {
            return Err(io::Error::other(format!(
                "git {what} used more than {} GiB of memory, the most that `ap` allows",
                MAX_DATA >> 30
            )));
        }
        WatchOutcome::Unreadable(error) => {
            return Err(io::Error::other(format!(
                "couldn't read the memory used by git {what}: {error}"
            )));
        }
    }
    #[cfg(not(target_os = "macos"))]
    let () = watched;
    if !status.success() {
        let said = String::from_utf8_lossy(&said);
        // [`without_stored_logins`] starts what says this on macOS, and it
        // says nothing else. The start of a cut line may be the remote's.
        if !cut && said.starts_with(NO_GIT) {
            return none();
        }
        let own = || {
            (said.lines().skip(usize::from(cut)))
                .filter(|line| !line.starts_with("remote:") && !line.contains("remote error:"))
        };
        let because = if own().any(|line| line.contains(REDIRECTED)) {
            ", because the source redirected".to_string()
        } else if own().any(|line| line.to_ascii_lowercase().contains(NO_MEMORY)) {
            // `ap` may itself have a lower limit, or the host less left.
            let most = MAX_DATA >> 30;
            format!(", because it ran out of memory, and may have at most {most} GiB")
        } else {
            String::new()
        };
        let message = format!("git {what} failed{because}: {}", printable(said.trim_end()));
        if own().any(|line| ASKED.iter().any(|asked| line.contains(asked))) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                Asked(message),
            ));
        }
        let kind = match own().any(|line| line.contains(NO_REF)) {
            true => io::ErrorKind::NotFound,
            false => io::ErrorKind::Other,
        };
        return Err(io::Error::new(kind, message));
    }
    Ok(printed)
}

/// The last `max` bytes that `from` gives until it ends, and whether it gave
/// more. It holds little more than that at once.
fn last(mut from: impl Read, max: usize) -> io::Result<(Vec<u8>, bool)> {
    let (mut kept, mut cut) = (Vec::new(), false);
    while from.by_ref().take(8 << 10).read_to_end(&mut kept)? > 0 {
        if kept.len() > max {
            kept.drain(..kept.len() - max);
            cut = true;
        }
    }
    Ok((kept, cut))
}

/// The SHA-256 of `fields`, each after its length, so that none can run
/// into the next, in lowercase hex.
fn key<'a>(fields: impl IntoIterator<Item = &'a [u8]>) -> String {
    let mut hash = Sha256Context::new();
    for field in fields {
        crate::add::field(&mut hash, field);
    }
    ::store::hex(hash.finish())
}

fn read_failed(error: git::Error) -> io::Error {
    match error {
        git::Error::Io(error) => error,
        git::Error::Corrupt(why) => io::Error::new(io::ErrorKind::InvalidData, printable(&why)),
    }
}

/// Whether `error` is a `git` size-limit refusal.
fn is_past_limit(error: &git::Error) -> bool {
    matches!(error, git::Error::Corrupt(why) if why.contains("larger than the limit"))
}

/// Converts a `git` error from a read that had `limit` (`max` bytes, for
/// `remote`), turning a size-limit refusal into [`crate::add::past_size`].
fn read_failed_limited(error: git::Error, limit: Option<(usize, &str)>) -> io::Error {
    if let (Some((max, remote)), git::Error::Corrupt(why)) = (limit, &error)
        && why.contains("larger than the limit")
    {
        let message = if let Some(path) = why.strip_suffix(" is larger than the limit")
            // Alone, it is a file's path, and otherwise an object's name, or
            // what a pack has. No file that git writes has a space in its name.
            && path.starts_with('/')
            && !path.rsplit('/').next().unwrap_or(path).contains(' ')
        {
            crate::add::over_limit(path, max)
        } else if why.ends_with(" are larger than the limit in all") {
            format!(
                "the pack indexes of {remote} are over {} MiB in all, the most that `ap lint` reads",
                max >> 20
            )
        } else {
            crate::add::over_limit(&format!("an object in {remote}"), max)
        };
        return crate::add::past_size_error(message);
    }
    read_failed(error)
}

/// A repository on your host, which a `REPO` with a local path names.
#[derive(Clone, Debug)]
pub struct Local {
    /// Its canonical path.
    path: PathBuf,
    /// The directory there, open since it was checked.
    dir: Arc<fs::File>,
    /// Where its git directory is: `.git`, or nothing for a bare repository.
    git: &'static str,
    /// For a clone with its history, the commits whose parents the
    /// repository leaves out itself.
    shallow: Option<BTreeSet<Id>>,
}

impl Local {
    /// The repository at `host`, and what its `HEAD` names: the commit, and
    /// the branch unless it is detached. A path that isn't the top of a
    /// repository is an error, and so is a repository whose git directory is
    /// elsewhere, or that isn't a SHA-1 one. `history` says whether the clone
    /// has its history. No file longer than `limit` is read when it is set,
    /// and one that is fails with [`crate::add::past_size`].
    pub fn read(
        host: &HostPath,
        history: bool,
        limit: Option<usize>,
    ) -> io::Result<(Local, Resolved)> {
        let (path, dir) = (host.path().to_path_buf(), Arc::new(host.open()?));
        let shown = path.to_string_lossy().into_owned();
        let read = || {
            let mut local = Local::open(path, dir)?;
            let head = (local.head(limit)).map_err(|error| match local.is_sha256() {
                true => io::Error::other(
                    "its object format is SHA-256, and `REPO` clones only a SHA-1 repository",
                ),
                false => error,
            })?;
            if history {
                local.shallow = Some(local.boundary(limit)?);
            }
            Ok((local, head))
        };
        read().map_err(|error| crate::add::about(&shown, error))
    }

    fn open(path: PathBuf, dir: Arc<fs::File>) -> io::Result<Local> {
        if !dir.metadata()?.is_dir() {
            return Err(not_a_repository());
        }
        let git = match paths::symlink_beneath(&dir, Path::new(".git")) {
            Some(_) => ".git",
            None => match paths::open_beneath(&dir, Path::new(".git")) {
                Ok(file) if file.metadata()?.is_dir() => ".git",
                Ok(_) => {
                    return Err(io::Error::other(
                        "its git directory is elsewhere, because its `.git` is a file, as in a linked worktree or a submodule. Use a repository whose `.git` is a directory",
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => "",
                Err(error) => return Err(error),
            },
        };
        let local = Local {
            path,
            dir,
            git,
            shallow: None,
        };
        let git_dir = local.git_dir();
        for needed in ["objects", "refs"] {
            match git::Reader::names(&local, &git_dir.join(needed)) {
                Ok(_) => {}
                Err(error) => match error.kind() {
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
                        return Err(not_a_repository());
                    }
                    _ => return Err(error),
                },
            }
        }
        Ok(local)
    }

    /// What `HEAD` names, as [`Local::read`] says.
    fn head(&self, limit: Option<usize>) -> io::Result<Resolved> {
        let shown = self.path.to_string_lossy();
        let failed = |error| read_failed_limited(error, limit.map(|max| (max, &*shown)));
        let repository = self.repository(limit.unwrap_or(MAX_OBJECT));
        let head = repository.find_ref("HEAD").map_err(failed)?;
        let (name, commit) = match head.ok_or_else(not_a_repository)? {
            Target::Object(commit) => (None, Some(commit)),
            Target::Symbolic(name) => {
                let commit = repository.resolve(&name).map_err(failed)?;
                (Some(name), commit)
            }
        };
        let commit = commit.ok_or_else(|| io::Error::other("its `HEAD` names no commit"))?;
        Ok(Resolved { name, commit })
    }

    fn git_dir(&self) -> PathBuf {
        self.path.join(self.git)
    }

    /// Its refs and objects, none larger than `limit`, and no more than
    /// [`MAX_READ`] in all.
    fn repository(&self, limit: usize) -> Repository {
        Repository::at(self.git_dir())
            .with_limit(limit)
            .with_total(MAX_READ)
            .read_by(Arc::new(self.clone()))
    }

    /// `path`, which is beneath its own, from there.
    fn below<'a>(&self, path: &'a Path) -> io::Result<&'a Path> {
        path.strip_prefix(&self.path).map_err(io::Error::other)
    }

    /// The start of the file `name` in its git directory, at most `most`
    /// bytes of it, or nothing if there is none.
    fn text(&self, name: &str, most: u64) -> io::Result<String> {
        let mut text = Vec::new();
        match git::Reader::open(self, &self.git_dir().join(name)) {
            Ok(file) => file.take(most).read_to_end(&mut text)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error),
        };
        Ok(String::from_utf8_lossy(&text).into_owned())
    }

    /// What its `shallow` lists. Longer than `limit`, it fails with
    /// [`crate::add::past_size`], and otherwise longer than [`MAX_OBJECT`].
    fn boundary(&self, limit: Option<usize>) -> io::Result<BTreeSet<Id>> {
        let most = limit.unwrap_or(MAX_OBJECT);
        let text = self.text("shallow", most as u64 + 1)?;
        if text.len() > most {
            let path = self.git_dir().join("shallow");
            let why = format!("{} is larger than the limit", path.display());
            let limit = limit.map(|max| (max, ""));
            return Err(read_failed_limited(git::Error::Corrupt(why), limit));
        }
        Ok(text.lines().filter_map(Id::from_hex).collect())
    }

    /// Whether its configuration says that its objects have SHA-256 names,
    /// which only explains why nothing here could read it.
    fn is_sha256(&self) -> bool {
        let config = self.text("config", 1 << 20).unwrap_or_default();
        config.to_ascii_lowercase().lines().any(|line| {
            let mut words = line.split(['=', ' ', '\t']).filter(|word| !word.is_empty());
            words.next() == Some("objectformat") && words.next() == Some("sha256")
        })
    }
}

impl git::Reader for Local {
    fn open(&self, path: &Path) -> io::Result<fs::File> {
        let below = self.below(path)?;
        paths::open_beneath(&self.dir, below).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                return error;
            }
            let is_symlink = |at: &&Path| paths::symlink_beneath(&self.dir, at).is_some();
            match below.ancestors().find(is_symlink) {
                Some(at) => io::Error::other(format!(
                    "its `{}` is a symlink, which `ap` doesn't follow in a repository",
                    at.display()
                )),
                None => error,
            }
        })
    }

    fn names(&self, path: &Path) -> io::Result<Vec<OsString>> {
        let names = crate::add::list(&self.open(path)?)?;
        Ok((names.into_iter())
            .map(|name| OsString::from_vec(name.into_bytes()))
            .collect())
    }

    fn link(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        let target = paths::symlink_beneath(&self.dir, self.below(path)?);
        Ok(target.map(|target| target.into_os_string().into_vec()))
    }
}

fn not_a_repository() -> io::Error {
    io::Error::other("it isn't a git repository")
}

/// Where a `REPO` clones from.
#[derive(Clone, Debug)]
pub enum Upstream {
    Remote {
        /// The URL it was fetched from, which the clone's `origin` names.
        url: String,
        /// Whether fetching it needs your git credentials, which keeps its
        /// layer apart from one that a fetch without them made.
        credentials: bool,
    },
    Local(Local),
}

impl fmt::Display for Upstream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Upstream::Remote { url, .. } => f.write_str(url),
            Upstream::Local(local) => local.path.display().fmt(f),
        }
    }
}

/// One `REPO` line, resolved, which [`Repo::image`] turns into a layer.
#[derive(Clone, Debug)]
pub struct Repo {
    pub upstream: Upstream,
    pub resolved: Resolved,
    /// The absolute guest path it lands at.
    pub guest: String,
    pub history: bool,
}

impl Repo {
    /// The layer's key: the SHA-256 of everything the image is made from,
    /// in lowercase hex. A local repository counts by its path, so that
    /// another one can't name its commit to get its layer, and with its
    /// history by where that ends.
    pub fn key(&self) -> String {
        let (kind, from, rest) = match &self.upstream {
            Upstream::Remote { url, credentials } => {
                (&b"REPO"[..], url.as_bytes(), vec![u8::from(*credentials)])
            }
            Upstream::Local(local) => {
                let shallow = local.shallow.iter().flatten();
                let path = local.path.as_os_str().as_bytes();
                (
                    &b"REPO local"[..],
                    path,
                    shallow.flat_map(|id| id.0).collect(),
                )
            }
        };
        key([
            kind,
            from,
            &self.resolved.commit.0,
            self.resolved.name.as_deref().unwrap_or("").as_bytes(),
            self.guest.as_bytes(),
            &[u8::from(self.history)],
            &rest,
        ])
    }

    /// The layer as an uncompressed EROFS image: the commit's tree at the
    /// guest path, with a `.git` beside it, all owned by `agent`. A remote
    /// source is read from `fetched`, its bare repository, and a local one,
    /// which has no fetch, from where it is. It reads no object larger than
    /// [`MAX_OBJECT`], and fails when the clone would take more than
    /// [`MAX_BLOCKS`].
    pub fn image(&self, fetched: &Path) -> io::Result<Vec<u8>> {
        let repository = match &self.upstream {
            Upstream::Remote { .. } => Repository::at(fetched).with_limit(MAX_OBJECT),
            Upstream::Local(local) => local.repository(MAX_OBJECT),
        };
        let commit = self.resolved.commit;
        let tree = (repository.object(&commit).map_err(read_failed)?)
            .ok_or_else(|| missing(&commit))?
            .commit()
            .map_err(read_failed)?
            .tree;
        let mut layer = Layer::new(MAX_BLOCKS, "the clone would take");
        let mut root = worktree(&repository, &tree, 0, 0, &mut layer)?;
        layer.take(0)?;
        // Taken before it is made, and then it takes its own size.
        let most = layer.index;
        layer.take(most)?;
        let index = repository.tree_index(&tree).map_err(read_failed)?;
        layer.left += blocks(most) - blocks(index.len() as u64);
        let mut git = self.git_dir(&mut layer)?;
        let (objects, shallow) = match &self.upstream {
            Upstream::Remote { .. } => {
                let shallow = match read(&fetched.join("shallow"), |len| layer.take(len)) {
                    Ok(shallow) => Some(shallow),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error),
                };
                (objects(&fetched.join("objects"), 0, &mut layer)?, shallow)
            }
            Upstream::Local(local) => self.local_objects(local, &repository, &mut layer)?,
        };
        if let Some(shallow) = shallow {
            (git.entries).insert(b"shallow".to_vec(), file(0o644, shallow));
        }
        (git.entries).insert(b"index".to_vec(), file(0o644, index));
        (git.entries).insert(b"objects".to_vec(), erofs::Node::Dir(objects));
        root.entries.insert(b".git".to_vec(), erofs::Node::Dir(git));
        if self.guest.split('/').all(str::is_empty) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a `REPO` can't land at `/`",
            ));
        }
        image_at(&self.guest, root)
    }

    /// The clone's `.git` without its index and its objects: `HEAD`, a branch
    /// for a branch and a detached `HEAD` otherwise, and for a remote source
    /// `origin` at the URL.
    fn git_dir(&self, layer: &mut Layer) -> io::Result<erofs::Dir> {
        let commit = self.resolved.commit;
        let branch =
            (self.resolved.name.as_deref()).and_then(|name| name.strip_prefix("refs/heads/"));
        let mut config = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\
                          \tbare = false\n\tlogallrefupdates = true\n"
            .to_string();
        let mut refs = String::new();
        if let Some(branch) = branch {
            refs = format!(
                "# pack-refs with: peeled fully-peeled sorted \n{commit} refs/heads/{branch}\n"
            );
        }
        if let Upstream::Remote { url, .. } = &self.upstream {
            config.push_str(&format!(
                "[remote \"origin\"]\n\turl = {}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
                quoted(url)
            ));
            if let Some(branch) = branch {
                config.push_str(&format!(
                    "[branch {}]\n\tremote = origin\n\tmerge = {}\n",
                    quoted(branch),
                    quoted(&format!("refs/heads/{branch}"))
                ));
                refs.push_str(&format!("{commit} refs/remotes/origin/{branch}\n"));
            }
        }
        let head = match branch {
            Some(branch) => format!("ref: refs/heads/{branch}\n"),
            None => format!("{commit}\n"),
        };
        let mut files = vec![("HEAD", head), ("config", config)];
        if !refs.is_empty() {
            files.push(("packed-refs", refs));
        }
        let mut git = dir(BTreeMap::new());
        for (name, data) in files {
            layer.take(data.len() as u64)?;
            let data = file(0o644, data.into_bytes());
            git.entries.insert(name.as_bytes().to_vec(), data);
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
        Ok(git)
    }

    /// The clone's `objects`, one pack of what the commit reaches in
    /// `repository`, which is `local`'s, and its `shallow`, or `None` when
    /// it has the whole history.
    fn local_objects(
        &self,
        local: &Local,
        repository: &Repository,
        layer: &mut Layer,
    ) -> io::Result<(erofs::Dir, Option<Vec<u8>>)> {
        let commit = &self.resolved.commit;
        let (ids, cut) = reachable(repository, commit, local.shallow.as_ref(), layer)?;
        let cut: String = cut.iter().map(|id| format!("{id}\n")).collect();
        let shallow = (!cut.is_empty()).then(|| cut.into_bytes());
        if let Some(shallow) = &shallow {
            layer.take(shallow.len() as u64)?;
        }
        // The directory of the packs.
        layer.take(0)?;
        let packed = (repository.pack(&ids, layer.left * BLOCK))
            .map_err(read_failed)?
            .ok_or_else(|| layer.past())?;
        let mut pack = BTreeMap::new();
        for (extension, data) in [("pack", packed.pack), ("idx", packed.index)] {
            layer.take(data.len() as u64)?;
            let name = format!("pack-{}.{extension}", packed.checksum);
            pack.insert(name.into_bytes(), file(0o444, data));
        }
        let pack = erofs::Node::Dir(dir(pack));
        Ok((dir(BTreeMap::from([(b"pack".to_vec(), pack)])), shallow))
    }
}

/// The objects that a clone of `head` has, and the commits in it whose
/// parents it leaves out. That is `head` alone without `shallow`, and
/// otherwise the whole history, but for the parents of a commit in `shallow`,
/// which `repository` leaves out too. It fails once there are more objects
/// than what is left of `layer` can hold, whether or not they exist.
fn reachable(
    repository: &Repository,
    head: &Id,
    shallow: Option<&BTreeSet<Id>>,
    layer: &Layer,
) -> io::Result<(BTreeSet<Id>, BTreeSet<Id>)> {
    let mut ids = BTreeSet::from([*head]);
    let mut cut = BTreeSet::new();
    let mut next = vec![(*head, Kind::Commit)];
    while let Some((id, kind)) = next.pop() {
        let object = (repository.object(&id).map_err(read_failed)?).ok_or_else(|| missing(&id))?;
        if kind == Kind::Commit {
            let commit = object.commit().map_err(read_failed)?;
            if ids.insert(commit.tree) {
                next.push((commit.tree, Kind::Tree));
            }
            if shallow.is_some_and(|shallow| !shallow.contains(&id)) {
                let parents = commit.parents.into_iter().filter(|id| ids.insert(*id));
                next.extend(parents.map(|id| (id, Kind::Commit)));
            } else if !commit.parents.is_empty() {
                cut.insert(id);
            }
        } else {
            for entry in object.entries().map_err(read_failed)? {
                // A submodule's commit is in another repository.
                if entry.mode != 0o160000 && ids.insert(entry.id) && entry.mode == 0o40000 {
                    next.push((entry.id, Kind::Tree));
                }
            }
        }
        if ids.len() as u64 > layer.left * BLOCK / LEAST_OBJECT {
            return Err(layer.past());
        }
    }
    Ok((ids, cut))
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
    /// The source's repository, which an error from [`Skills::image`]
    /// names.
    repository: String,
    /// The name of each skill it installs, its `SKILL.md`, and the tree of its
    /// directory, in the order of their directories.
    found: Vec<(String, Id, Id)>,
    /// The name of each skill the harness lists inside them.
    inner: Vec<String>,
    /// The name of each skill, those inside the others last, with as much
    /// of its `SKILL.md` as `ap lint` reads.
    texts: Vec<(String, Vec<u8>)>,
    /// Each skill with `allowed-tools`: its name, the path of its `SKILL.md`
    /// in the repository, and the tools it allows.
    allowed_tools: Vec<(String, String, Vec<String>)>,
    /// What [`crate::add::skill_warnings`] says of the skills.
    warnings: Vec<String>,
    /// The bare repository the fetch wrote.
    fetched: PathBuf,
    /// The harness, whose skills directory the layer puts them in.
    harness: Harness,
    /// What the layer is keyed by: the URL, the commit, the subdirectory,
    /// the names, and whether your credentials fetched it.
    key: String,
}

impl Skills {
    /// Reads the skills that `SKILL <source> <names>` installs, where
    /// `source` is `remote` and resolved to `commit`, from the bare
    /// repository `fetched`, which your credentials fetched if
    /// `credentials`. They go in the skills directory of `harness`.
    /// Only the tree below the source's subdirectory is read, and a
    /// subdirectory the commit doesn't have is an error that names it. The
    /// skills are found as SPEC.md's `SKILL` says. When
    /// [`crate::adapter::nested_skills`] says so, each `SKILL.md` file that
    /// Codex lists inside one is read as a skill too, after the ones it
    /// installs. Two skills with one name are an error. It reads no object
    /// larger than [`MAX_OBJECT`], and fails when finding the skills would
    /// read more than [`MAX_BLOCKS`] of the tree, or before it reads more
    /// than [`MAX_SKILLS`] of them.
    pub fn read(
        remote: &agentfile::Remote,
        commit: &Id,
        names: &[String],
        credentials: bool,
        fetched: &Path,
        harness: Harness,
    ) -> io::Result<Skills> {
        Skills::read_limited(remote, commit, names, credentials, fetched, harness, None)
    }

    /// As [`Skills::read`], except that with `limit` set, no object or pack
    /// index larger than `limit` bytes is read. A `SKILL.md` blob past `limit`
    /// is recorded as past the size in [`Skills::texts`] for `ap lint` without
    /// inflating it, and left out of [`Skills::names`] and the duplicate-name
    /// check, and its only warning is that it is too long for the harness; any
    /// other object or pack index past `limit` fails with
    /// [`crate::add::past_size`].
    pub fn read_limited(
        remote: &agentfile::Remote,
        commit: &Id,
        names: &[String],
        credentials: bool,
        fetched: &Path,
        harness: Harness,
        limit: Option<usize>,
    ) -> io::Result<Skills> {
        let bounded = limit.map(|max| (max, remote.repository.as_str()));
        let repository = Repository::at(fetched).with_limit(limit.unwrap_or(MAX_OBJECT));
        let tree = source_tree(&repository, remote, commit, bounded)?;
        let subdirectory = remote.subdirectory.as_deref().unwrap_or("");
        let mut files = BTreeMap::new();
        let mut read = Layer::new(MAX_BLOCKS, "finding the skills would read");
        list(
            &repository,
            &tree,
            &mut String::new(),
            0,
            &mut read,
            &mut files,
            bounded,
        )?;
        let root = root_name(remote);
        // Each `SKILL.md` is a skill's, as none is listed below another. One
        // that isn't asked for is kept, so that a name no skill has is the
        // error.
        let mut other = false;
        files.retain(|path, _| {
            let name = path.rsplit('/').nth(1).unwrap_or(root);
            names.is_empty()
                || names.iter().any(|asked| asked == name)
                || !std::mem::replace(&mut other, true)
        });
        let too_many = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("it would install more than {MAX_SKILLS} skills"),
            )
        };
        if files.len() - usize::from(other) > MAX_SKILLS {
            return Err(too_many());
        }
        let asked: Vec<&str> = names.iter().map(String::as_str).collect();
        // What `ap lint` reads of each `SKILL.md` the skills are found by, and
        // the size of the file, by its path.
        let read_mds = std::cell::RefCell::new(BTreeMap::new());
        let read_md = |path: &str, id: &Id| -> io::Result<io::Cursor<Vec<u8>>> {
            let data = blob_limited(&repository, id, bounded)?
                .unwrap_or_else(|| stand_in(path, root, limit));
            let head = lint::head(&data).to_vec();
            (read_mds.borrow_mut()).insert(path.to_string(), (head, data.len()));
            Ok(io::Cursor::new(data))
        };
        let at = |path: &str| match subdirectory {
            "" => path.to_string(),
            subdirectory => format!("{subdirectory}/{path}"),
        };
        let paths = files.keys().map(String::as_str);
        let found = extensions::skill::find_for(harness, None, root, paths, &asked, |path| {
            match files.get(path) {
                Some((0o120000, ..)) => Err(io::Error::other("it is a symlink")),
                Some((_, id, _)) => read_md(path, id),
                None => Err(io::ErrorKind::NotFound.into()),
            }
        });
        let shown = commit.to_string();
        let mut found = crate::add::read_skills(found, &shown, at)?;
        let ids = |directory: &str| {
            let (_, md, tree) = files[&extensions::skill::skill_md(directory)];
            (md, tree)
        };
        let installed = found.len();
        if crate::adapter::nested_skills(harness) {
            // Codex lists each one as a skill, so each counts toward
            // `MAX_SKILLS`.
            let mut inner = Vec::new();
            for one in &found {
                let skill = one.directory.clone();
                let mut listed = BTreeMap::new();
                let rel = &mut skill.clone();
                inside(
                    &repository,
                    &ids(&skill).1,
                    rel,
                    &skill,
                    &mut read,
                    &mut listed,
                    bounded,
                )?;
                inner.push((skill, listed));
            }
            let count: usize = inner.iter().map(|(_, listed)| listed.len()).sum();
            if installed + count > MAX_SKILLS {
                return Err(too_many());
            }
            for (skill, listed) in &inner {
                let paths = listed.keys().map(String::as_str);
                let one = extensions::skill::codex_find(root, paths, skill, 1, |path| {
                    read_md(path, &listed[path])
                });
                found.extend(crate::add::read_skills(one, &shown, at)?);
            }
        }
        let mut read_mds = read_mds.into_inner();
        let size = |path: &str| read_mds[path].1;
        let warnings = crate::add::skill_warnings(&mut found, None, harness, at, size, limit);
        let mut texts = Vec::with_capacity(found.len());
        let mut kept = Vec::with_capacity(found.len());
        let mut kept_installed = 0;
        for (index, one) in found.into_iter().enumerate() {
            let text = (read_mds.get_mut(&extensions::skill::skill_md(&one.directory)))
                .map(|(text, _)| std::mem::take(text));
            let past = limit.is_some_and(|max| text.as_ref().is_some_and(|data| data.len() > max));
            if let Some(text) = text {
                texts.push((one.name.clone(), text));
            }
            if !past {
                if index < installed {
                    kept_installed += 1;
                }
                kept.push(one);
            }
        }
        crate::add::one_name_each(&kept, &shown)?;
        let allowed_tools = kept
            .iter()
            .filter_map(|one| {
                let tools = one.allowed_tools();
                (!tools.is_empty()).then(|| {
                    (
                        one.name.clone(),
                        at(&extensions::skill::skill_md(&one.directory)),
                        tools,
                    )
                })
            })
            .collect();
        let inner = (kept.split_off(kept_installed).into_iter())
            .map(|one| one.name)
            .collect();
        let found = (kept.into_iter())
            .map(|one| {
                let (md, tree) = ids(&one.directory);
                (one.name, md, tree)
            })
            .collect();
        let skills = crate::adapter::skills(harness);
        let credentials = [u8::from(credentials)];
        let count = (names.len() as u64).to_le_bytes();
        // The layer isn't what the commit has when `ap` changes a skill's text.
        let kind: &[u8] = match crate::adapter::names_skills(harness) {
            true => b"SKILL with its folder",
            false => b"SKILL",
        };
        let fields: [&[u8]; 7] = [
            kind,
            remote.repository.as_bytes(),
            &commit.0,
            subdirectory.as_bytes(),
            skills.as_bytes(),
            &credentials,
            &count,
        ];
        let fields = fields.into_iter().chain(names.iter().map(String::as_bytes));
        Ok(Skills {
            repository: remote.repository.clone(),
            found,
            inner,
            texts,
            allowed_tools,
            warnings,
            fetched: fetched.to_path_buf(),
            harness,
            key: key(fields),
        })
    }

    /// The layer's key.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The name of each skill, those inside the others last, with as much
    /// of its `SKILL.md` as `ap lint` reads.
    pub fn texts(&self) -> &[(String, Vec<u8>)] {
        &self.texts
    }

    /// Each skill with `allowed-tools`: its name, the path of its `SKILL.md`
    /// in the repository, and the tools it allows.
    pub fn allowed_tools(&self) -> &[(String, String, Vec<String>)] {
        &self.allowed_tools
    }

    /// The warning for each skill that is too long for the harness to load, or
    /// that is broken, and that the harness loads all the same.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// The name of each skill it installs, in the order of their
    /// directories, and then of each one the harness lists inside them.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        let found = self.found.iter().map(|(name, ..)| name.as_str());
        found.chain(self.inner.iter().map(String::as_str))
    }

    /// The layer as an uncompressed EROFS image: each skill's directory, as
    /// `git checkout` writes it, but for what [`crate::adapter::name_skill`]
    /// does, under its name in the skills directory, all owned by `agent`. It
    /// reads no object larger than [`MAX_OBJECT`], and fails when the layer
    /// would take more than [`MAX_BLOCKS`], with an error that names the
    /// source's repository.
    pub fn image(&self) -> io::Result<Vec<u8>> {
        let repository = Repository::at(&self.fetched).with_limit(MAX_OBJECT);
        let skills = crate::adapter::skills(self.harness);
        let mut placed = BTreeMap::new();
        let mut layer = Layer::new(MAX_BLOCKS, "the skills would take");
        let place = || {
            for (name, md, tree) in &self.found {
                layer.take(0)?;
                let mut skill = worktree(&repository, tree, 0, 0, &mut layer)?;
                if crate::adapter::names_skills(self.harness) {
                    let folder = format!("{skills}/{name}");
                    name_skill(&repository, md, &folder, &mut skill, &mut layer)?;
                }
                placed.insert(name.as_bytes().to_vec(), erofs::Node::Dir(skill));
            }
            image_at(skills, dir(placed))
        };
        place()
            .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", self.repository)))
    }
}

/// Puts `folder` in the `SKILL.md` of `skill`, the blob `md`, as
/// [`crate::adapter::name_skill`] does. It takes what that adds from `layer`
/// before it makes the text, and leaves one that doesn't change shared.
fn name_skill(
    repository: &Repository,
    md: &Id,
    folder: &str,
    skill: &mut erofs::Dir,
    layer: &mut Layer,
) -> io::Result<()> {
    let text = layer.blob(repository, md)?;
    let Some(len) = crate::adapter::named_len(folder, &text) else {
        return Ok(());
    };
    layer.take_blocks(blocks(len as u64).saturating_sub(blocks(text.len() as u64)))?;
    if let Some(node) = skill.entries.get_mut(&b"SKILL.md"[..])
        && let erofs::Node::File(written) = node
        && let Some(named) = crate::adapter::name_skill(folder, &text)
    {
        *node = file(written.mode, named);
    }
    Ok(())
}

/// The tree below the subdirectory of `remote`, a `SKILL`, `PLUGIN`, or `MCP`
/// source that resolved to `commit`. A subdirectory that the commit doesn't
/// have is an error that names it.
fn source_tree(
    repository: &Repository,
    remote: &agentfile::Remote,
    commit: &Id,
    limit: Option<(usize, &str)>,
) -> io::Result<Id> {
    let tree = (repository
        .object(commit)
        .map_err(|error| read_failed_limited(error, limit))?)
    .ok_or_else(|| missing(commit))?
    .commit()
    .map_err(read_failed)?
    .tree;
    let subdirectory = remote.subdirectory.as_deref().unwrap_or("");
    subtree(repository, &tree, subdirectory, limit)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{commit} has no directory `{}`", printable(subdirectory)),
        )
    })
}

/// The name of the directory that a `SKILL`, `PLUGIN`, or `MCP` source
/// `remote` names: the last part of its subdirectory, or else the repository's name.
fn root_name(remote: &agentfile::Remote) -> &str {
    match remote.subdirectory.as_deref() {
        None | Some("") => remote.name(),
        Some(subdirectory) => subdirectory.rsplit('/').next().unwrap_or(subdirectory),
    }
}

/// What `ap lint` reads in place of the `SKILL.md` at `path` that is larger
/// than its `limit`: a byte more than that, with the name of the skill's
/// directory, which is `root` for one at the top.
fn stand_in(path: &str, root: &str, limit: Option<usize>) -> Vec<u8> {
    let max = limit.expect("only a limited read leaves out a large blob");
    let name = yaml_quoted(path.rsplit('/').nth(1).unwrap_or(root));
    let mut text = format!("---\nname: {name}\ndescription: x\n---\n").into_bytes();
    text.resize(text.len().max(max + 1), b'\n');
    text
}

/// What the trees that one `PLUGIN` or `MCP` line reads may still take.
pub(crate) struct Budget {
    /// What listing the files may still read of the trees.
    listing: RefCell<Layer>,
    /// What the manifests and components may still take.
    components: RefCell<Layer>,
    /// What the pack indexes may still take.
    indexes: RefCell<Layer>,
}

impl Budget {
    pub(crate) fn new() -> Rc<Budget> {
        Rc::new(Budget {
            listing: RefCell::new(Layer::new(MAX_TREE, LISTING)),
            components: RefCell::new(Layer::new(
                MAX_COMPONENTS,
                "the manifests and components would take",
            )),
            indexes: RefCell::new(Layer::new(MAX_OBJECT as u64 / BLOCK, INDEXES)),
        })
    }

    /// Takes the size of each pack index in the bare repository `fetched`,
    /// which every tree of a `PLUGIN` with several holds in memory at once.
    pub(crate) fn indexes(&self, fetched: &Path) -> io::Result<()> {
        for entry in fs::read_dir(fetched.join("objects/pack"))? {
            let entry = entry?;
            if entry.path().extension().is_some_and(|it| it == "idx") {
                self.indexes.borrow_mut().take(entry.metadata()?.len())?;
            }
        }
        Ok(())
    }
}

/// A repository that a `PLUGIN` or an `MCP` reads, which its blobs are read
/// from.
pub(crate) struct Fetched {
    repository: Repository,
    /// Its URL, as the line or a marketplace's entry names it.
    url: String,
}

/// The tree of a `PLUGIN` or `MCP` line's remote source below its
/// subdirectory, or of one that an entry of a `PLUGIN`'s marketplace names, as
/// this module says.
pub(crate) struct Tree {
    fetched: Rc<Fetched>,
    commit: Id,
    subdirectory: String,
    name: String,
    limit: Option<usize>,
    budget: Rc<Budget>,
}

impl Tree {
    /// Reads the names, the modes, and the blobs' names of the tree below
    /// the subdirectory of `remote`, which resolved to `commit`, from the
    /// bare repository `fetched`, within `budget`. With `limit` set, no
    /// object or pack index larger than `limit` bytes is read, and one that is
    /// needed fails with [`crate::add::past_size`].
    pub(crate) fn read(
        remote: &agentfile::Remote,
        commit: &Id,
        fetched: &Path,
        limit: Option<usize>,
        budget: &Rc<Budget>,
    ) -> io::Result<(Tree, BTreeMap<Vec<u8>, Entry>)> {
        let tree = Tree {
            fetched: Rc::new(Fetched {
                repository: Repository::at(fetched).with_limit(limit.unwrap_or(MAX_OBJECT)),
                url: remote.repository.clone(),
            }),
            commit: *commit,
            subdirectory: remote.subdirectory.clone().unwrap_or_default(),
            name: root_name(remote).to_string(),
            limit,
            budget: budget.clone(),
        };
        let id = source_tree(&tree.fetched.repository, remote, commit, tree.bounded())?;
        let entries = tree.entries(&id, 0, 0)?;
        Ok((tree, entries))
    }

    /// The limit, with the repository that its error names.
    fn bounded(&self) -> Option<(usize, &str)> {
        self.limit.map(|max| (max, self.url()))
    }

    /// The entries of the tree `id`, whose path is `rel` bytes long, as `git
    /// checkout` would write them.
    fn entries(&self, id: &Id, rel: usize, depth: usize) -> io::Result<BTreeMap<Vec<u8>, Entry>> {
        if depth > MAX_DEPTH {
            return Err(too_deep());
        }
        let read = {
            let mut listing = self.budget.listing.borrow_mut();
            let repository = &self.fetched.repository;
            read_tree(repository, id, rel, &mut listing, self.bounded())?
        };
        let blob = |id| Data::Blob(self.fetched.clone(), id);
        let mut placed = BTreeMap::new();
        for entry in read {
            check_name(&entry.name)?;
            let placed_entry = match entry.mode {
                0o40000 => {
                    let rel = path_len(rel, entry.name.len());
                    Entry::Dir(0o755, self.entries(&entry.id, rel, depth + 1)?)
                }
                0o160000 => Entry::Dir(0o755, BTreeMap::new()),
                0o120000 => Entry::Symlink(blob(entry.id)),
                0o100755 => Entry::File(0o755, blob(entry.id)),
                0o100644 | 0o100664 => Entry::File(0o644, blob(entry.id)),
                mode => return Err(unknown_mode(mode)),
            };
            placed.insert(entry.name, placed_entry);
        }
        Ok(placed)
    }

    pub(crate) fn limit(&self) -> Option<usize> {
        self.limit
    }

    /// The repository's URL, as the line or the entry names it.
    pub(crate) fn url(&self) -> &str {
        &self.fetched.url
    }

    pub(crate) fn commit(&self) -> &Id {
        &self.commit
    }

    /// The subdirectory that the source names, or an empty string.
    pub(crate) fn subdirectory(&self) -> &str {
        &self.subdirectory
    }

    /// The name of the directory it is the tree of.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// As much as a reader looks at of the manifest or component at `path`,
    /// whose blob is `id`: a byte more than [`MAX_COMPONENT`], or all of it
    /// with a limit, past which a [`stand_in`] takes its place. The size of
    /// the whole of it, or of its stand-in, comes after. It takes its size up
    /// to [`MAX_COMPONENT`] of [`MAX_COMPONENTS`].
    pub(crate) fn component(&self, path: &str, id: &Id) -> io::Result<(Vec<u8>, usize)> {
        let mut data = blob_limited(&self.fetched.repository, id, self.bounded())?
            .unwrap_or_else(|| stand_in(path, &self.name, self.limit));
        let size = data.len();
        let len = size.min(MAX_COMPONENT);
        self.budget.components.borrow_mut().take(len as u64)?;
        if self.limit.is_none() {
            data.truncate(MAX_COMPONENT + 1);
            data.shrink_to_fit();
        }
        Ok((data, size))
    }

    /// As much of the `SKILL.md` whose blob is `id` as a reader looks at,
    /// however large the blob is.
    pub(crate) fn front(&self, id: &Id) -> io::Result<Vec<u8>> {
        let len = extensions::skill::MAX_FRONT_MATTER + 1;
        let start = self.fetched.repository.object_start(id, len);
        let start = start.map_err(|error| read_failed_limited(error, self.bounded()))?;
        Ok(start.ok_or_else(|| missing(id))?.data)
    }

    /// All of the blob `id`, for a component that `ap` changes for the
    /// harness, which can make it longer. It takes its size of
    /// [`MAX_COMPONENTS`].
    pub(crate) fn whole(&self, id: &Id) -> io::Result<Vec<u8>> {
        let data = blob(&self.fetched.repository, id)?;
        self.budget
            .components
            .borrow_mut()
            .take(data.len() as u64)?;
        Ok(data)
    }

    /// Fails when a layer of `entries` files, directories, and symlinks
    /// would take more than [`MAX_BLOCKS`], as each takes at least one.
    pub(crate) fn holds(&self, entries: u64) -> io::Result<()> {
        Layer::new(MAX_BLOCKS, LAYER).take_blocks(entries)
    }

    /// Takes the path of an entry, `len` bytes long, before it is listed
    /// where the plugins put it.
    pub(crate) fn finds(&self, len: usize) -> io::Result<()> {
        self.budget.listing.borrow_mut().take(len as u64)
    }
}

/// The blobs that a `PLUGIN` or `MCP` layer holds, which are read as it is
/// written.
pub(crate) struct Blobs {
    /// The line's source, which an error about the layer names.
    source: String,
    layer: Layer,
}

impl Blobs {
    /// The blobs in the layer of a line whose source is shown as `source`.
    pub(crate) fn new(source: &str) -> Blobs {
        Blobs {
            source: source.to_string(),
            layer: Layer::new(MAX_BLOCKS, LAYER),
        }
    }

    /// The bytes of the blob `id` in `fetched`, read once, for a file or
    /// symlink that takes them in the layer. An error from reading it names
    /// the repository.
    pub(crate) fn blob(&mut self, fetched: &Fetched, id: &Id) -> io::Result<Rc<[u8]>> {
        let data = self.layer.blob(&fetched.repository, id);
        let data = data.map_err(|error| named(&fetched.url, error))?;
        self.take(data.len())?;
        Ok(data)
    }

    /// Takes what a file or symlink of `len` bytes takes in the layer, or a
    /// directory with `len` 0.
    pub(crate) fn take(&mut self, len: usize) -> io::Result<()> {
        let taken = self.layer.take(len as u64);
        taken.map_err(|error| self.named(error))
    }

    /// `error`, from writing the layer, after the source that it names.
    pub(crate) fn named(&self, error: io::Error) -> io::Error {
        named(&self.source, error)
    }
}

/// `error` after the source that it is about.
pub fn named(source: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{source}: {error}"))
}

/// The entries of the tree `id`.
fn entries(
    repository: &Repository,
    id: &Id,
    limit: Option<(usize, &str)>,
) -> io::Result<Vec<git::TreeEntry>> {
    (repository
        .object(id)
        .map_err(|error| read_failed_limited(error, limit))?)
    .ok_or_else(|| missing(id))?
    .entries()
    .map_err(read_failed)
}

/// The tree at `path`, relative to the tree `id`, with `/` between its
/// parts, or `None` if there is no directory there.
fn subtree(
    repository: &Repository,
    id: &Id,
    path: &str,
    limit: Option<(usize, &str)>,
) -> io::Result<Option<Id>> {
    let mut id = *id;
    for part in path.split('/').filter(|part| !part.is_empty()) {
        let found = entries(repository, &id, limit)?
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
    Ok(blob_limited(repository, id, None)?.expect("an unlimited blob read returns its bytes"))
}

/// The bytes of the blob `id`, or `None` when `limit` is set and the blob
/// itself is larger than `limit`. A pack index larger than `limit` still
/// fails with [`crate::add::past_size`].
fn blob_limited(
    repository: &Repository,
    id: &Id,
    limit: Option<(usize, &str)>,
) -> io::Result<Option<Vec<u8>>> {
    if limit.is_some() {
        // Checks that the pack indexes fit and that `id` is a blob, reading
        // only headers, before `object` can fail on the blob's own size.
        let kind = repository
            .kind(id)
            .map_err(|error| read_failed_limited(error, limit))?
            .ok_or_else(|| missing(id))?;
        if kind != Kind::Blob {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{id} is a {kind}, not a blob"),
            ));
        }
    }
    match repository.object(id) {
        Ok(Some(object)) => {
            if object.kind != Kind::Blob {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{id} is a {}, not a blob", object.kind),
                ));
            }
            Ok(Some(object.data))
        }
        Ok(None) => Err(missing(id)),
        Err(error) if limit.is_some() && is_past_limit(&error) => Ok(None),
        Err(error) => Err(read_failed(error)),
    }
}

/// Quotes `value` as a YAML double-quoted scalar.
fn yaml_quoted(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\x7f' => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Adds the `SKILL.md` of each directory in the tree `id`, which is `rel`
/// below the top, to `files` by its path, with its mode, its blob, and the
/// directory's tree, where it is a file or a symlink. Below a directory
/// that has one, it reads no further, as no skill is found there. A path
/// that isn't UTF-8 can't be a skill's, and is left out. `read` takes the
/// length of each entry's path before any directory is followed.
fn list(
    repository: &Repository,
    id: &Id,
    rel: &mut String,
    depth: usize,
    read: &mut Layer,
    files: &mut BTreeMap<String, (u32, Id, Id)>,
    limit: Option<(usize, &str)>,
) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(too_deep());
    }
    let entries = read_tree(repository, id, rel.len(), read, limit)?;
    let skill = (entries.iter()).find(|entry| {
        entry.name == SKILL_MD.as_bytes() && !matches!(entry.mode, 0o40000 | 0o160000)
    });
    let at = rel.len();
    if let Some(entry) = skill {
        if !rel.is_empty() {
            rel.push('/');
        }
        rel.push_str(SKILL_MD);
        files.insert(rel.clone(), (entry.mode, entry.id, *id));
        rel.truncate(at);
        return Ok(());
    }
    for entry in entries {
        let Ok(name) = std::str::from_utf8(&entry.name) else {
            continue;
        };
        if entry.mode != 0o40000 {
            continue;
        }
        if !rel.is_empty() {
            rel.push('/');
        }
        rel.push_str(name);
        list(repository, &entry.id, rel, depth + 1, read, files, limit)?;
        rel.truncate(at);
    }
    Ok(())
}

/// Adds each `SKILL.md` file inside the skill in `skill`, one folder below
/// the skills directory, in a directory that
/// [`extensions::skill::codex_lists`] says Codex lists, to `files` by its
/// path, with its blob. The tree `id` is the skill's directory, or one
/// listed inside it, which is `rel` below the top. A symlink is no
/// `SKILL.md` to the harness. `read` takes the length of each entry's path,
/// as [`list`] says.
fn inside(
    repository: &Repository,
    id: &Id,
    rel: &mut String,
    skill: &str,
    read: &mut Layer,
    files: &mut BTreeMap<String, Id>,
    limit: Option<(usize, &str)>,
) -> io::Result<()> {
    let entries = read_tree(repository, id, rel.len(), read, limit)?;
    let own = rel.as_str() == skill;
    let at = rel.len();
    for entry in entries {
        let Ok(name) = std::str::from_utf8(&entry.name) else {
            continue;
        };
        if !rel.is_empty() {
            rel.push('/');
        }
        rel.push_str(name);
        match entry.mode {
            0o40000 if extensions::skill::codex_lists(rel, skill, 1) => {
                inside(repository, &entry.id, rel, skill, read, files, limit)?;
            }
            0o40000 | 0o120000 | 0o160000 => {}
            _ if name == SKILL_MD && !own => {
                files.insert(rel.clone(), entry.id);
            }
            _ => {}
        }
        rel.truncate(at);
    }
    Ok(())
}

/// The entries of the tree `id`, whose path is `rel` bytes long, once `read`
/// has taken the length of each one's path.
fn read_tree(
    repository: &Repository,
    id: &Id,
    rel: usize,
    read: &mut Layer,
    limit: Option<(usize, &str)>,
) -> io::Result<Vec<git::TreeEntry>> {
    let entries = entries(repository, id, limit)?;
    for entry in &entries {
        read.take(path_len(rel, entry.name.len()) as u64)?;
    }
    Ok(entries)
}

/// The length of the path of an entry whose name is `name` bytes long, in a
/// directory whose path is `rel` bytes long, and empty at the top.
pub(crate) fn path_len(rel: usize, name: usize) -> usize {
    rel + usize::from(rel > 0) + name
}

fn too_deep() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the tree nests deeper than {MAX_DEPTH} directories"),
    )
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
            let data = read(&entry.path(), |len| layer.take(len))?;
            entries.insert(name, file(0o444, data));
        }
    }
    Ok(dir(entries))
}

/// The file at `path`, once `take` accepts its length, before it is read.
fn read(path: &Path, take: impl FnOnce(u64) -> io::Result<()>) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    take(len)?;
    // It may have grown since.
    let mut data = Vec::with_capacity(len as usize);
    file.take(len).read_to_end(&mut data)?;
    Ok(data)
}

/// A layer as it is read: the blocks it may still take, and its blobs.
struct Layer {
    left: u64,
    /// The blocks that it may take in all.
    most: u64,
    /// What would take more blocks than are left, such as "the clone would
    /// take", which the error says before how many.
    exceeded: &'static str,
    /// The most bytes the index of the trees read so far can take. Each
    /// file, symlink, and submodule has an entry of 62 bytes, its path, and
    /// 1 to 8 NULs. Each tree has a line in the cache-tree extension: its
    /// name, a NUL, two counts of at most 20 digits with a space and a
    /// newline, and its id. The header, the extension's header, and the
    /// checksum take 40 bytes.
    index: u64,
    /// Each blob read so far, which every entry that names it shares, so
    /// that a tree named many times costs blocks, but not memory.
    blobs: HashMap<Id, Rc<[u8]>>,
}

impl Layer {
    /// A layer that may take `blocks`, and fails with `exceeded` past them.
    fn new(blocks: u64, exceeded: &'static str) -> Layer {
        Layer {
            left: blocks,
            most: blocks,
            exceeded,
            // The root tree's line too.
            index: 40 + 63,
            blobs: HashMap::new(),
        }
    }

    /// Takes what a file or symlink of `len` bytes takes, or a directory
    /// with `len` 0: its size in whole blocks, and at least one.
    fn take(&mut self, len: u64) -> io::Result<()> {
        self.take_blocks(blocks(len))
    }

    /// Takes `blocks`, or fails when fewer are left.
    fn take_blocks(&mut self, blocks: u64) -> io::Result<()> {
        self.left = (self.left.checked_sub(blocks)).ok_or_else(|| self.past())?;
        Ok(())
    }

    /// The error for more blocks than are left.
    fn past(&self) -> io::Error {
        let most = self.most * BLOCK;
        let most = match most >> 30 {
            0 => format!("{} MiB", most >> 20),
            gib => format!("{gib} GiB"),
        };
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} more than {most}", self.exceeded),
        )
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

/// The blocks that `len` bytes take, and at least one.
fn blocks(len: u64) -> u64 {
    len.div_ceil(BLOCK).max(1)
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
        format!("the repository has no object {id}"),
    )
}

fn dir(entries: BTreeMap<Vec<u8>, erofs::Node>) -> erofs::Dir {
    erofs::Dir {
        mode: 0o755,
        entries,
    }
}

pub(crate) fn file(mode: u16, data: impl AsRef<[u8]> + 'static) -> erofs::Node {
    erofs::Node::File(erofs::File {
        mode,
        size: data.as_ref().len() as u64,
        content: Box::new(Cursor::new(data)),
    })
}

/// An error for a `name` in a tree that git wouldn't check out, such as
/// `.git`, or that a layer can't hold.
fn check_name(name: &[u8]) -> io::Result<()> {
    let refused = |why: String| Err(io::Error::new(io::ErrorKind::InvalidData, why));
    if matches!(name, b"" | b"." | b"..")
        || name.eq_ignore_ascii_case(b".git")
        || name.contains(&b'/')
    {
        return refused(format!(
            "the tree has an entry git won't check out, `{}`",
            printable(&String::from_utf8_lossy(name))
        ));
    }
    if name.len() > 255 {
        return refused("the tree has an entry with a name longer than 255 bytes".to_string());
    }
    Ok(())
}

fn unknown_mode(mode: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the tree has an entry with mode {mode:o}"),
    )
}

/// The working tree of the tree `id`, as `git checkout` writes it. A
/// submodule is an empty directory, as git leaves one it doesn't fetch. A
/// name that git wouldn't check out, such as `.git`, is an error. The
/// tree is `prefix` bytes below the top, with a `/` after its path.
/// `layer` takes a block for each entry before any is read, so that the
/// trees above the one being read hold no more than they took, and the
/// rest of a file or symlink once it is read.
fn worktree(
    repository: &Repository,
    id: &Id,
    depth: usize,
    prefix: u64,
    layer: &mut Layer,
) -> io::Result<erofs::Dir> {
    if depth > MAX_DEPTH {
        return Err(too_deep());
    }
    let entries = entries(repository, id, None)?;
    layer.take_blocks(entries.len() as u64)?;
    let mut placed = BTreeMap::new();
    for entry in entries {
        let name = entry.name;
        let len = name.len() as u64;
        layer.index += match entry.mode {
            0o40000 => len + 63,
            _ => 62 + prefix + len + 8,
        };
        check_name(&name)?;
        let node = match entry.mode {
            0o40000 => {
                let below = prefix + len + 1;
                erofs::Node::Dir(worktree(repository, &entry.id, depth + 1, below, layer)?)
            }
            0o160000 => erofs::Node::Dir(dir(BTreeMap::new())),
            0o120000 => erofs::Node::Symlink(erofs::Symlink {
                mode: 0o777,
                target: layer.blob(repository, &entry.id)?.to_vec(),
            }),
            0o100755 => file(0o755, layer.blob(repository, &entry.id)?),
            0o100644 | 0o100664 => file(0o644, layer.blob(repository, &entry.id)?),
            mode => return Err(unknown_mode(mode)),
        };
        layer.take_blocks(match &node {
            erofs::Node::File(file) => blocks(file.size) - 1,
            erofs::Node::Symlink(symlink) => blocks(symlink.target.len() as u64) - 1,
            erofs::Node::Dir(_) => 0,
        })?;
        placed.insert(name, node);
    }
    Ok(dir(placed))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use git::{Object, TreeEntry};

    use super::*;

    /// An empty bare repository of the test's own, which host `git` makes.
    fn bare(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ap-source-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let status = Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success());
        dir
    }

    /// What [`run`] makes of a `git` that runs the shell script `script`.
    fn run_fake(script: &str) -> io::Result<()> {
        let mut fake = Command::new("sh");
        fake.args(["-c", script]).stdin(Stdio::null());
        run(fake, "ls-remote").map(drop)
    }

    /// What [`run`] says of a `git ls-remote` that prints more than it reads.
    const PRINTED_TOO_MUCH: &str =
        "git ls-remote printed more than 16 MiB, the most that `ap` reads";

    /// A `git` that prints 768 MiB, of messages or of refs, runs while `ap`
    /// has 512 MiB of address space.
    // spec(Sources): `ap` keeps only the last 64 KiB of the messages that `git` writes, which can hold text that the source sends, and an error shows no more of them than that.
    // spec(Sources): When `git` lists more than 16 MiB of refs for a source, the build fails with an error that says so.
    #[cfg(target_os = "linux")]
    #[test]
    fn what_git_prints_can_t_use_up_the_memory() {
        const INSIDE: &str = "AP_SOURCE_LIMITED";
        if std::env::var_os(INSIDE).is_none() {
            let output = Command::new("sh")
                .args(["-c", "ulimit -v 524288 && exec \"$@\"", "sh"])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg("source::tests::what_git_prints_can_t_use_up_the_memory")
                .env(INSIDE, "1")
                .output()
                .unwrap();
            let said = [output.stdout, output.stderr].concat();
            let said = String::from_utf8_lossy(&said);
            assert!(output.status.success(), "{said}");
            assert!(said.contains("1 passed"), "{said}");
            return;
        }
        let much = "yes 'remote: noise' | head -c 805306368";
        run_fake(&format!("{much} >&2")).unwrap();
        let failed = run_fake(&format!("{much} >&2; echo 'fatal: the end' >&2; exit 128"));
        let message = failed.unwrap_err().to_string();
        assert!(
            message.ends_with("fatal: the end"),
            "{} bytes",
            message.len()
        );
        let message = run_fake(much).unwrap_err().to_string();
        assert_eq!(message, PRINTED_TOO_MUCH);
    }

    // spec(Sources): When `git` lists more than 16 MiB of refs for a source, the build fails with an error that says so.
    #[test]
    fn git_may_print_16_mib_and_no_more() {
        run_fake("head -c 16777216 /dev/zero").unwrap();
        let message = run_fake("head -c 16777217 /dev/zero").unwrap_err();
        assert_eq!(message.to_string(), PRINTED_TOO_MUCH);
    }

    /// After 100 KB from the remote, `ap` still shows what `git` said last,
    /// and still tells a remote that asked for credentials, or redirected, or
    /// took too much memory, from one that only says so itself, on a line that
    /// starts before what `ap` keeps.
    // spec(Sources): `ap` keeps only the last 64 KiB of the messages that `git` writes, which can hold text that the source sends, and an error shows no more of them than that.
    #[test]
    fn what_git_says_after_a_long_message_still_counts() {
        const ASKS: &str = "could not read Username: terminal prompts disabled";
        const REDIRECTS: &str = "The requested URL returned error: 302";
        const ELSEWHERE: &str = ", because the source redirected";
        const TAKES: &str = "fatal: Out of memory, calloc failed";
        const TOOK: &str = ", because it ran out of memory, and may have at most 3 GiB";
        let lines = "yes 'remote: noise' | head -c 100000; echo";
        let line = "printf 'remote: '; head -c 100000 /dev/zero | tr '\\0' x";
        for (long, last, asks, because) in [
            (lines, ASKS, true, ""),
            (lines, REDIRECTS, false, ELSEWHERE),
            (lines, TAKES, false, TOOK),
            (lines, "xmalloc: out of memory", false, TOOK),
            (line, ASKS, false, ""),
            (line, REDIRECTS, false, ""),
            (line, TAKES, false, ""),
        ] {
            let error = run_fake(&format!("{{ {long}; echo '{last}'; }} >&2; exit 128"));
            let error = error.unwrap_err();
            let message = error.to_string();
            assert!(message.ends_with(last), "{message}");
            assert_eq!(needs_credentials(&error), asks, "{message}");
            let (failed, shown) = message.split_once(": ").unwrap();
            assert_eq!(failed, format!("git ls-remote failed{because}"));
            // `printable` escapes each newline. The last one goes.
            let shown = shown.replace("\\u{a}", "\n");
            assert_eq!(shown.len(), MAX_SAID - 1, "{message}");
        }
    }

    /// The first line that `ap` keeps counts when it is whole, and not when
    /// the remote sent its start.
    #[test]
    fn the_first_line_that_ap_keeps_counts_only_when_it_is_whole() {
        let fail = |before: &str, first: &str| {
            let rest = MAX_SAID - first.len();
            let script = format!(
                "{{ printf %s \"{before}{first}\"; head -c {rest} /dev/zero; }} >&2; exit 128"
            );
            run_fake(&script).unwrap_err()
        };
        let asks = ASKED[0];
        assert!(needs_credentials(&fail("", asks)));
        assert!(!needs_credentials(&fail("remote: ", asks)));
        for missing in [NO_GIT, NO_REF] {
            assert_eq!(fail("", missing).kind(), io::ErrorKind::NotFound);
            assert_eq!(fail("remote: ", missing).kind(), io::ErrorKind::Other);
        }
    }

    fn blob_of(data: Vec<u8>) -> Object {
        Object {
            kind: Kind::Blob,
            data,
        }
    }

    fn entry(mode: u32, name: &[u8], id: Id) -> TreeEntry {
        TreeEntry {
            mode,
            name: name.to_vec(),
            id,
        }
    }

    /// A fetch without credentials drops the variables that name your
    /// configuration directory, your netrc file, your Kerberos principal, and
    /// your NTLM login file, and names an empty Kerberos ticket cache and
    /// keytab, and an empty list of GSSAPI plugins. One with yours keeps them
    /// all.
    // spec(Sources): Without your credentials, `git` finds no Kerberos ticket, so a fetch through a proxy that asks for one fails.
    // spec(Sources): Without them, `git` finds no NTLM login in a file that `NTLM_USER_FILE` names, and with MIT Kerberos 1.18 or later it loads no GSSAPI plugin, which could send one that your host has stored.
    #[test]
    fn git_finds_what_your_environment_names_only_with_your_credentials() {
        let dir = std::env::temp_dir().join(format!("ap-source-names-{}", std::process::id()));
        let work = Work::new(&dir).unwrap();
        // `None` is inherited, and `Some(None)` is removed.
        let set = |credentials| {
            let command = work.git(credentials);
            [
                "XDG_CONFIG_HOME",
                "NETRC",
                "KRB5CCPRINCIPAL",
                "NTLM_USER_FILE",
                "KRB5CCNAME",
                "KRB5_CLIENT_KTNAME",
                "GSS_MECH_CONFIG",
            ]
            .map(|wanted| {
                let mut envs = command.get_envs();
                envs.find(|(name, _)| *name == wanted)
                    .map(|(_, value)| value.map(|value| value.to_str().unwrap().to_string()))
            })
        };
        let (off, yours) = (set(Credentials::Off), set(Credentials::Yours));
        drop(work);
        fs::remove_dir_all(&dir).unwrap();

        let named = |value: &str| Some(Some(value.to_string()));
        assert_eq!(
            off,
            [
                Some(None),
                Some(None),
                Some(None),
                Some(None),
                named("MEMORY:none"),
                named("FILE:/dev/null"),
                named("/dev/null"),
            ]
        );
        assert_eq!(yours, [None, None, None, None, None, None, None]);
    }

    /// Whether macOS stops `git`, as [`Work::remote`] gives it, from asking
    /// `GSSCred` for your stored logins, or why that `git` didn't start.
    #[cfg(target_os = "macos")]
    fn is_kept_from_stored_logins(name: &str, credentials: Credentials) -> Result<bool, String> {
        use std::io::{BufRead, BufReader, Write};

        let repository = bare(name);
        let cache = repository.with_extension("cache");
        let work = Work::new(&cache).unwrap();
        let mut command = work.remote(credentials, "https://localhost/r").unwrap();
        command
            .arg("--git-dir")
            .arg(&repository)
            .args(["cat-file", "--batch-check"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut git = command.spawn().unwrap();
        // Once it answers, it is `git`, and in whatever sandbox it has. One
        // that didn't start may be gone before it reads this.
        let mut asks = git.stdin.take().unwrap();
        let _ = asks.write_all(b"none\n");
        let mut answer = String::new();
        BufReader::new(git.stdout.take().unwrap())
            .read_line(&mut answer)
            .unwrap();
        let kept = is_kept_from(git.id(), STORED_LOGINS);
        drop(asks);
        let output = git.wait_with_output().unwrap();
        drop(work);
        fs::remove_dir_all(&repository).unwrap();
        fs::remove_dir_all(&cache).unwrap();
        match answer.as_str() {
            "none missing\n" => Ok(kept),
            _ => Err(String::from_utf8(output.stderr).unwrap()),
        }
    }

    // spec(Sources): On macOS, without them it also finds no NTLM login that your Mac has stored.
    #[cfg(target_os = "macos")]
    #[test]
    fn git_finds_your_stored_logins_only_with_your_credentials() {
        let off = is_kept_from_stored_logins("logins-off", Credentials::Off);
        assert_eq!(off, Ok(true));
        let yours = is_kept_from_stored_logins("logins-yours", Credentials::Yours);
        assert_eq!(yours, Ok(false));
    }

    /// macOS starts no sandbox inside another. So in one that already keeps
    /// `ap` from your stored logins, `git` needs none, and in any other it
    /// doesn't start.
    // spec(Sources): A fetch without them fails when `ap` runs in a macOS sandbox that lets it reach those logins.
    #[cfg(target_os = "macos")]
    #[test]
    fn git_in_a_sandbox_finds_no_stored_logins_or_does_not_start() {
        const INSIDE: &str = "AP_SOURCE_INSIDE";
        if std::env::var_os(INSIDE).is_some() {
            let kept = is_kept_from_stored_logins("logins-inside", Credentials::Off);
            return assert_eq!(kept, Ok(true));
        }
        let inside = |profile: &str| {
            let output = Command::new("/usr/bin/sandbox-exec")
                .args(["-p", profile])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg("source::tests::git_in_a_sandbox_finds_no_stored_logins_or_does_not_start")
                .env(INSIDE, "1")
                .output()
                .unwrap();
            let said = [output.stdout, output.stderr].concat();
            (output.status.success(), String::from_utf8(said).unwrap())
        };
        let (kept, said) = inside(NO_STORED_LOGINS);
        assert!(kept && said.contains("1 passed"), "{said}");
        let (kept, said) = inside("(version 1)(allow default)");
        assert!(!kept && said.contains("sandbox_apply"), "{said}");
    }

    #[test]
    fn git_ends_by_a_signal_that_its_starter_blocks() {
        let dir = std::env::temp_dir().join(format!("ap-source-signals-{}", std::process::id()));
        let work = Work::new(&dir).unwrap();
        for credentials in [Credentials::Off, Credentials::Yours] {
            crate::assert_ends_by_a_signal(work.git(credentials));
        }
        drop(work);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A tree whose first entry is a tree that git won't check out, and
    /// whose others are four empty files, in a layer of four blocks. The
    /// layer takes a block for each of the five entries before it reads
    /// one, so the tree waiting above the bad one is refused first.
    #[test]
    fn a_tree_is_taken_before_the_trees_below_it_are_read() {
        let dir = bare("taken-first");
        let repository = Repository::at(&dir);
        let empty = repository.write(&blob_of(Vec::new())).unwrap();
        let bad = Object::tree(vec![entry(0o100644, b".git", empty)]);
        let bad = repository.write(&bad).unwrap();
        let mut entries = vec![entry(0o40000, b"!", bad)];
        for name in [b"a", b"b", b"c", b"d"] {
            entries.push(entry(0o100644, name, empty));
        }
        let top = repository.write(&Object::tree(entries)).unwrap();

        let Err(error) = worktree(
            &repository,
            &top,
            0,
            0,
            &mut Layer::new(4, "the clone would take"),
        ) else {
            panic!("the tree was read");
        };
        fs::remove_dir_all(&dir).unwrap();

        assert!(
            error.to_string().contains("would take more than"),
            "{error}"
        );
    }

    /// A `SKILL.md` that its folder's path makes longer takes what that adds
    /// from the layer, and is refused when the layer has too little left. One
    /// that doesn't change takes nothing more.
    #[test]
    fn a_skill_s_folder_is_taken_from_the_layer() {
        let dir = bare("skill-folder");
        let repository = Repository::at(&dir);
        let folder = "/home/agent/.gemini/config/skills/lint";
        // One block, and two with the folder in it.
        let naming = "${CLAUDE_SKILL_DIR}\n".repeat(200);
        let read = |text: &str, most: u64| {
            let md = repository.write(&blob_of(text.into())).unwrap();
            let tree = Object::tree(vec![entry(0o100644, b"SKILL.md", md)]);
            let tree = repository.write(&tree).unwrap();
            let mut layer = Layer::new(most, "the skills would take");
            let mut skill = worktree(&repository, &tree, 0, 0, &mut layer).unwrap();
            name_skill(&repository, &md, folder, &mut skill, &mut layer)
                .map_err(|error| error.to_string())?;
            let Some(erofs::Node::File(md)) = skill.entries.get_mut(&b"SKILL.md"[..]) else {
                panic!("the skill has no `SKILL.md`");
            };
            let mut named = String::new();
            md.content.read_to_string(&mut named).unwrap();
            assert_eq!(md.size, named.len() as u64);
            Ok::<_, String>(named)
        };
        let (fits, past) = (read(&naming, 2), read(&naming, 1));
        let same = read("Lint.\n", 1);
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(fits, Ok(format!("{folder}\n").repeat(200)));
        assert!(
            past.as_ref()
                .is_err_and(|error| error.contains("would take more than")),
            "{past:?}"
        );
        assert_eq!(same.as_deref(), Ok("Lint.\n"));
    }

    /// A name of 255 bytes is read, and one of 256, which a layer can't
    /// hold, is refused.
    #[test]
    fn a_name_longer_than_a_layer_holds_is_refused() {
        let dir = bare("long-name");
        let repository = Repository::at(&dir);
        let empty = repository.write(&blob_of(Vec::new())).unwrap();
        let read = |len: usize| {
            let tree = Object::tree(vec![entry(0o100644, &vec![b'a'; len], empty)]);
            let tree = repository.write(&tree).unwrap();
            let read = worktree(
                &repository,
                &tree,
                0,
                0,
                &mut Layer::new(MAX_BLOCKS, "the clone would take"),
            );
            read.map(|_| ()).map_err(|error| error.to_string())
        };
        let (fits, longer) = (read(255), read(256));
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(fits, Ok(()));
        assert_eq!(
            longer,
            Err("the tree has an entry with a name longer than 255 bytes".to_string())
        );
    }

    /// The index of a tree with a file, a script, a symlink, a submodule, and
    /// directories with long names is no longer than [`Layer::index`] says,
    /// and shorter by no more than the NULs and digits that it allows for.
    /// `crates/git` checks that it is the one `git read-tree` writes.
    #[test]
    fn an_index_is_no_longer_than_the_layer_takes() {
        let dir = bare("index");
        let repository = Repository::at(&dir);
        let data = repository.write(&blob_of(b"data\n".to_vec())).unwrap();
        let mut id = Object::tree(vec![
            entry(0o100644, b"file", data),
            entry(0o100755, b"run.sh", data),
            entry(0o120000, b"link", data),
            entry(0o160000, b"vendor", data),
        ]);
        let mut tree = repository.write(&id).unwrap();
        for depth in 0..3 {
            let name = vec![b'a' + depth; 200];
            id = Object::tree(vec![
                entry(0o40000, &name, tree),
                entry(0o100644, b"README", data),
            ]);
            tree = repository.write(&id).unwrap();
        }

        let mut layer = Layer::new(MAX_BLOCKS, "the clone would take");
        worktree(&repository, &tree, 0, 0, &mut layer).unwrap();
        let written = repository.tree_index(&tree).map(|index| index.len());
        fs::remove_dir_all(&dir).unwrap();

        // Seven entries, each with up to 7 NULs fewer than it allows, and
        // four tree lines, with counts of 1 digit where it allows 20.
        let written = written.unwrap() as u64;
        assert!(written <= layer.index, "{written} > {}", layer.index);
        assert!(
            layer.index - written <= 7 * 7 + 4 * 38,
            "{written}, {}",
            layer.index
        );
    }

    /// Past what a layer can hold, naming objects fails before any of them
    /// is looked for, because a tree or a commit can name millions that
    /// don't exist.
    #[test]
    fn more_objects_than_a_layer_holds_are_refused_unread() {
        let dir = bare("many");
        let repository = Repository::at(&dir);
        let id = |n: u32| {
            let mut id = Id([1; 20]);
            id.0[..4].copy_from_slice(&n.to_be_bytes());
            id
        };
        let commit = |files: u32, parents: &[Id]| {
            let entries = (0..files).map(|n| entry(0o100644, format!("{n}").as_bytes(), id(n)));
            let tree = repository.write(&Object::tree(entries.collect())).unwrap();
            let commit = Object::new_commit(tree, parents, "A <a@example.com>", 0, "m\n");
            repository.write(&commit).unwrap()
        };
        let layer = Layer::new((1 << 20) / BLOCK, "the clone would take");
        // The commit and its tree count too.
        let most = ((1 << 20) / LEAST_OBJECT) as u32 - 2;
        let read = |head: Id, shallow: Option<&BTreeSet<Id>>| {
            let read = reachable(&repository, &head, shallow, &layer);
            read.map(|(ids, _)| ids.len()).map_err(|e| e.to_string())
        };
        let fits = read(commit(most, &[]), None);
        let files = read(commit(most + 1, &[]), None);
        // The parent has the same tree, so only its own parents are too many.
        let parents: Vec<Id> = (0..=most).map(id).collect();
        let parent = commit(1, &parents);
        let parents = read(commit(1, &[parent]), Some(&BTreeSet::new()));
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(fits, Ok(most as usize + 2));
        let past = Err("the clone would take more than 1 MiB".to_string());
        assert_eq!([files, parents], [past.clone(), past]);
    }

    #[test]
    fn read_failed_limited_distinguishes_files_from_objects() {
        let limit = Some((1 << 20, "https://github.com/skillful/skills"));
        let check = |why: &str| {
            let error = read_failed_limited(git::Error::Corrupt(why.to_string()), limit);
            crate::add::past_size(&error).map(str::to_string)
        };
        assert_eq!(
            check("/cache/objects/pack/pack-1.idx is larger than the limit"),
            Some(
                "/cache/objects/pack/pack-1.idx is over 1 MiB, the most that `ap lint` reads"
                    .to_string()
            )
        );
        assert_eq!(
            check("/my notes/.git/packed-refs is larger than the limit"),
            Some(
                "/my notes/.git/packed-refs is over 1 MiB, the most that `ap lint` reads"
                    .to_string()
            )
        );
        assert_eq!(
            check("the pack indexes in /cache/objects/pack are larger than the limit in all"),
            Some(
                "the pack indexes of https://github.com/skillful/skills are over 1 MiB in all, \
                 the most that `ap lint` reads"
                    .to_string()
            )
        );
        let object = Some(
            "an object in https://github.com/skillful/skills is over 1 MiB, the most that `ap lint` reads"
                .to_string(),
        );
        assert_eq!(
            check(
                "/cache/objects/pack/pack-1.pack has a delta whose result is larger than the limit"
            ),
            object
        );
        assert_eq!(
            check("/cache/objects/pack/pack-1.pack has an entry at 12 larger than the limit"),
            object
        );
        assert_eq!(
            check("0123456789abcdef0123456789abcdef01234567 is larger than the limit"),
            object
        );
    }

    /// On macOS, [`run_with_limit`] stops a process that goes past the memory
    /// limit, stops a descendant that moved into its own session, keeps
    /// watching a descendant in the caller's process group after its parent
    /// exits while holding its pipes open, lets a process within the limit
    /// finish, and keeps the child in the caller's process group so a group
    /// interrupt stops both.
    #[cfg(target_os = "macos")]
    #[test]
    fn watch_stops_processes_past_the_memory_limit() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        use std::sync::{Mutex, mpsc};
        use std::time::Duration;

        const MODE: &str = "AP_SOURCE_WATCH_MODE";
        const SURVIVED: &str = "AP_SOURCE_WATCH_SURVIVED";
        const TEST: &str = "source::tests::watch_stops_processes_past_the_memory_limit";
        let exe = std::env::current_exe().unwrap();
        if let Ok(mode) = std::env::var(MODE) {
            match mode.as_str() {
                "hold" => {
                    let mut held = vec![1u8; 48 << 20];
                    std::hint::black_box(&mut held);
                    // Guard against a hang if the watcher didn't stop us, and
                    // mark survival so the test fails if we weren't killed.
                    let (_keep, wait) = mpsc::channel::<()>();
                    let _ = wait.recv_timeout(Duration::from_secs(60));
                    if let Some(path) = std::env::var_os(SURVIVED) {
                        let _ = fs::write(path, "survived");
                    }
                }
                "fit" => {
                    let mut held = vec![1u8; 8 << 20];
                    std::hint::black_box(&mut held);
                    crate::output::write("ok").unwrap();
                }
                "setsid-child" => {
                    let mut child = Command::new(&exe);
                    child
                        .args(["--exact", "--nocapture", TEST])
                        .env(MODE, "hold")
                        .stdin(Stdio::null());
                    // SAFETY: `setsid` is async-signal-safe and takes no pointers.
                    unsafe {
                        child.pre_exec(|| {
                            if libc::setsid() == -1 {
                                return Err(io::Error::last_os_error());
                            }
                            Ok(())
                        });
                    }
                    let mut spawned = child.spawn().unwrap();
                    let _ = spawned.wait();
                }
                "orphan-parent" => {
                    // Spawn a child in the same process group inheriting
                    // stderr, wait until the outer test closes stdin (once
                    // `watch` has recorded the child), then exit 128 so the
                    // child is reparented to launchd before growing past the
                    // limit.
                    let (parent_gone_r, parent_gone_w) = io::pipe().unwrap();
                    let mut child = Command::new(&exe);
                    child
                        .args(["--exact", "--nocapture", TEST])
                        .env(MODE, "orphan-child")
                        .stdin(Stdio::from(parent_gone_r));
                    let _spawned = child.spawn().unwrap();
                    let _ = io::stdin().read_to_end(&mut Vec::new());
                    drop(parent_gone_w);
                    std::process::exit(128);
                }
                "orphan-child" => {
                    // Wait for `orphan-parent` to exit (closing `stdin`), then
                    // allocate past the limit while still holding stderr open.
                    let _ = io::stdin().read_to_end(&mut Vec::new());
                    let mut held = vec![1u8; 48 << 20];
                    std::hint::black_box(&mut held);
                    let (_keep, wait) = mpsc::channel::<()>();
                    let _ = wait.recv_timeout(Duration::from_secs(60));
                    if let Some(path) = std::env::var_os(SURVIVED) {
                        let _ = fs::write(path, "survived");
                    }
                }
                "interrupt-parent" => {
                    let mut child = Command::new(&exe);
                    child
                        .args(["--exact", "--nocapture", TEST])
                        .env(MODE, "interrupt-child")
                        .stdin(Stdio::inherit());
                    let _ = run_with_limit(child, "ls-remote", MAX_DATA);
                }
                "interrupt-child" => {
                    // Inherited fd 0 is the write end of a pipe owned by the
                    // outer test; write one ready byte and hold it open until
                    // SIGINT stops us.
                    let byte = b'R';
                    // SAFETY: fd 0 is the inherited pipe write end, and `byte`
                    // is 1 valid byte.
                    let wrote = unsafe { libc::write(0, (&raw const byte).cast(), 1) };
                    assert_eq!(wrote, 1);
                    let (_keep, wait) = mpsc::channel::<()>();
                    let _ = wait.recv_timeout(Duration::from_secs(60));
                }
                other => panic!("unexpected mode {other}"),
            }
            return;
        }

        let dir = std::env::temp_dir().join(format!("ap-watch-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let helper = |mode: &str, marker: &Path| {
            let mut command = Command::new(&exe);
            command
                .args(["--exact", "--nocapture", TEST])
                .env(MODE, mode)
                .env(SURVIVED, marker)
                .stdin(Stdio::null());
            command
        };

        let expected = "git ls-remote used more than 3 GiB of memory, the most that `ap` allows";
        // Direct child past the limit.
        let direct_marker = dir.join("direct");
        let error =
            run_with_limit(helper("hold", &direct_marker), "ls-remote", 32 << 20).unwrap_err();
        assert_eq!(error.to_string(), expected);
        assert!(
            !direct_marker.exists(),
            "watcher did not stop direct child before hang guard"
        );

        // Descendant in a new session past the limit.
        let setsid_marker = dir.join("setsid");
        let error = run_with_limit(
            helper("setsid-child", &setsid_marker),
            "ls-remote",
            32 << 20,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), expected);
        assert!(
            !setsid_marker.exists(),
            "watcher did not stop setsid descendant before hang guard"
        );

        // Descendant in the caller's process group that outlives `root` while
        // holding stderr open and then grows past the limit.
        let orphan_marker = dir.join("orphan");
        let (go_r, go_w) = io::pipe().unwrap();
        let go_w = Mutex::new(Some(go_w));
        let mut orphan_cmd = helper("orphan-parent", &orphan_marker);
        orphan_cmd.stdin(Stdio::from(go_r));
        let error = run_watched(orphan_cmd, "ls-remote", 32 << 20, move |known| {
            // Once `watch` has recorded `orphan-child`, let `orphan-parent`
            // exit so the child is reparented to launchd before allocating.
            if !known.is_empty() {
                drop(go_w.lock().unwrap().take());
            }
        })
        .unwrap_err();
        assert_eq!(error.to_string(), expected);
        assert!(
            !orphan_marker.exists(),
            "watcher did not stop reparented descendant before hang guard"
        );

        // Within the limit succeeds.
        let fit_marker = dir.join("fit");
        let out = run_with_limit(helper("fit", &fit_marker), "ls-remote", 64 << 20).unwrap();
        assert!(
            String::from_utf8_lossy(&out).contains("ok"),
            "{}",
            String::from_utf8_lossy(&out)
        );

        // A group SIGINT (as from Ctrl-C) stops both the caller and its child.
        let (mut pipe_read, pipe_write) = io::pipe().unwrap();
        let mut parent = {
            let mut command = Command::new(&exe);
            crate::unblock_signals(&mut command);
            // SAFETY: `signal` with `SIG_DFL` is async-signal-safe.
            unsafe {
                command.pre_exec(|| {
                    if libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            command
                .args(["--exact", "--nocapture", TEST])
                .env(MODE, "interrupt-parent")
                .stdin(Stdio::from(pipe_write))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap()
        };
        let (ready_tx, ready_rx) = mpsc::channel();
        let (eof_tx, eof_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut byte = [0u8; 1];
            let read = pipe_read.read(&mut byte);
            let _ = ready_tx.send(read.map(|n| (n, byte[0])));
            let mut rest = Vec::new();
            let _ = eof_tx.send(pipe_read.read_to_end(&mut rest));
        });
        let ready = ready_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("interrupt child never became ready")
            .unwrap();
        assert_eq!(ready, (1, b'R'), "interrupt child exited before ready");
        // SAFETY: `parent` runs in its own process group (`process_group(0)`).
        unsafe { libc::killpg(parent.id() as libc::pid_t, libc::SIGINT) };
        let status = parent.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGINT));
        // Only the child still held the pipe write end after `parent` died;
        // EOF proves SIGINT stopped it too.
        let eof = eof_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("child survived group SIGINT")
            .unwrap();
        assert_eq!(eof, 0);
        reader.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
