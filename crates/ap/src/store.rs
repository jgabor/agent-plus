//! The local store: files on disk, named by the SHA-256 of their content.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

pub use ::store::replace;
use ::store::replace_locked;
use graviola::hashing::sha2::Sha256Context;

use crate::export::Export;

/// The store's root for these values of `XDG_DATA_HOME` and `HOME`, or `None`
/// if neither gives an absolute path. The XDG spec treats an empty or relative
/// `XDG_DATA_HOME` as unset.
pub fn default_root(xdg_data_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    match absolute(xdg_data_home) {
        Some(data) => Some(data.join("ap")),
        None => Some(absolute(home)?.join(".local/share/ap")),
    }
}

/// The Agentfile edition this `ap` builds and runs.
pub const SUPPORTED_EDITION: u32 = ::store::DEFAULT_EDITION;

/// Formats a warning about a record in the store, escaping any untrusted
/// characters from disk.
pub fn warning(message: impl std::fmt::Display) -> String {
    format!("warning: {}", crate::output::chosen(message))
}

/// The instructions that `agent`'s Agentfile declared, in order, numbered
/// from line 1, interpreted under the Agentfile edition `agent` was built
/// with. Refuses an unsupported edition.
pub fn declared(agent: &::store::Agent) -> Result<Vec<agentfile::Instruction>, String> {
    if agent.edition != SUPPORTED_EDITION {
        return Err(format!(
            "{} was built with Agentfile edition {}, which {} doesn't support. Rebuild it with `ap build` or use a compatible `ap`",
            called(&agent.name),
            agent.edition,
            crate::VERSION
        ));
    }
    Ok((1..)
        .zip(&agent.declared)
        .map(|(line, declared)| agentfile::Instruction {
            line,
            name: declared.name.clone(),
            arguments: declared.arguments.clone(),
            text: None,
        })
        .collect())
}

/// What a message calls the image that `name` names, as
/// [`names_image`](::store::names_image) says: `agent` and its name, or
/// `image` and its digest.
pub fn called(name: &str) -> String {
    match ::store::is_digest(name) {
        true => format!("image {name}"),
        false => format!("agent {name}"),
    }
}

/// The digest of `agent`'s image, by SPEC.md's Grants section: the SHA-256,
/// in lowercase hex, of its layers, the instructions it declares, and where
/// each `ADD`, `SHARE`, and `REPO` lands in the guest, which the name of the
/// directory it was built from can decide.
pub fn image_digest(agent: &::store::Agent) -> Result<String, String> {
    let mut text = agent.image_text().map_err(|error| error.to_string())?;
    let placed =
        agentfile::GuestPath::read(&declared(agent)?, directory_name(agent)).map_err(|errors| {
            let messages: Vec<String> = errors.into_iter().map(|error| error.message).collect();
            messages.join("; ")
        })?;
    for placed in placed {
        text.push_str(&format!(
            "GUEST {}\n",
            agentfile::print_argument(&placed.path)
        ));
    }
    Ok(::store::sha256(text.as_bytes()))
}

/// The name of the directory that `agent` was built from, which the mirror
/// rule uses for `.`.
pub fn directory_name(agent: &::store::Agent) -> &str {
    (Path::new(&agent.directory).file_name())
        .and_then(OsStr::to_str)
        .unwrap_or("")
}

/// What a run starts: a built agent, or an image with no local Agentfile,
/// such as one that `ap build --exe` exported. Both are kept as an agent's
/// record is.
pub struct Image {
    /// The image, whose name is an agent's, or the image's digest. The store
    /// keeps its runs and its persisted state under that name.
    pub record: ::store::Agent,
    /// What its approval is for.
    pub approval: ::store::Subject,
    /// The canonical directory that a relative `SHARE` resolves against.
    pub context: PathBuf,
    /// The export that holds it, if the store may lack its layers.
    pub export: Option<Export>,
}

impl Image {
    /// The image of an agent that was built here.
    pub fn local(record: ::store::Agent) -> Image {
        Image {
            approval: ::store::Subject::from(&record.agentfile),
            context: PathBuf::from(&record.directory),
            record,
            export: None,
        }
    }

    /// An image with no local Agentfile, started from the directory
    /// `started_in`. The name in `record` is replaced with its digest, and
    /// its directory gives only the name that `.` has in the guest.
    pub fn elsewhere(mut record: ::store::Agent, started_in: &Path) -> Result<Image, String> {
        let digest = image_digest(&record)?;
        record.name.clone_from(&digest);
        Ok(Image {
            record,
            approval: ::store::Subject::Image(digest),
            context: started_in.canonicalize().map_err(|error| {
                format!("can't find the directory {}: {error}", started_in.display())
            })?,
            export: None,
        })
    }

    /// The image that `export` holds, started from the directory `started_in`.
    pub fn exported(export: Export, started_in: &Path) -> Result<Image, String> {
        let image = Image::elsewhere(export.agent.clone(), started_in)?;
        Ok(Image {
            export: Some(export),
            ..image
        })
    }

    /// Whether it has no local Agentfile, and so no build context.
    pub fn is_elsewhere(&self) -> bool {
        matches!(self.approval, ::store::Subject::Image(_))
    }
}

/// A readable, supported agent record with its interpreted Agentfile
/// declarations.
pub struct ListedAgent {
    /// The stored agent record.
    pub agent: ::store::Agent,
    /// Its declarations, interpreted under its recorded edition.
    pub instructions: Vec<agentfile::Instruction>,
}

/// The result of [`list_agents`]: readable, supported agents and warnings for
/// skipped records, each in name order.
pub struct ListedAgents {
    /// Readable agents built with a supported edition, sorted by name.
    pub agents: Vec<ListedAgent>,
    /// Warnings for unreadable or unsupported entries, sorted by name.
    pub warnings: Vec<String>,
}

/// Lists the readable, supported agents in the store at `root` with their
/// interpreted declarations, in name order, together with a warning for each
/// unreadable or unsupported stored record, in name order.
pub fn list_agents(root: &Path) -> io::Result<ListedAgents> {
    let listed = ::store::Agents::new(root).list()?;
    let mut agents = Vec::with_capacity(listed.agents.len());
    let mut warnings: Vec<(String, String)> = listed
        .unreadable
        .into_iter()
        .map(|item| (item.name, item.error))
        .collect();
    for agent in listed.agents {
        match declared(&agent) {
            Ok(instructions) => agents.push(ListedAgent {
                agent,
                instructions,
            }),
            Err(error) => warnings.push((agent.name, error)),
        }
    }
    warnings.sort_by(|(a, _), (b, _)| a.cmp(b));
    let warnings = warnings
        .into_iter()
        .map(|(_, error)| warning(error))
        .collect();
    Ok(ListedAgents { agents, warnings })
}

/// Where the store at `root` keeps the persisted state of `agent`, an agent
/// or an image's digest, from SPEC.md's `PERSIST` section. It refuses what is
/// neither, such as `..`.
fn state(root: &Path, agent: &str) -> io::Result<PathBuf> {
    match ::store::names_image(agent) {
        true => Ok(::store::state(root, agent)),
        false => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{agent:?} isn't an agent's name or an image's digest"),
        )),
    }
}

/// The directory in the store at `root` that keeps `agent`'s conversation
/// history for the harness `harness`, made if it is missing. There is one
/// for each host directory the harness starts in, named by the SHA-256 of
/// its canonical path, `host`, with a file beside it from [`history_host`]
/// that holds that path, and one named `agent` for a run that starts in no
/// share. Each directory this makes is yours alone.
pub fn sessions(
    root: &Path,
    agent: &str,
    harness: &str,
    host: Option<&Path>,
) -> io::Result<PathBuf> {
    let histories = state(root, agent)?.join("sessions").join(harness);
    let Some(host) = host else {
        return made(histories.join("agent"));
    };
    let history = made(histories.join(history_key(host)))?;
    let bytes = host.as_os_str().as_encoded_bytes();
    if fs::read(history_host(&history)).ok().as_deref() != Some(bytes) {
        fs::write(history_host(&history), bytes)?;
    }
    Ok(history)
}

/// The name of the directory that keeps the history for the host directory
/// `host`.
fn history_key(host: &Path) -> String {
    ::store::sha256(host.as_os_str().as_encoded_bytes())
}

/// The file that holds the host directory whose history is in `history`, as
/// bytes, with no newline, so that [`move_sessions`] can tell which
/// histories move. It is beside the history, as [`state_lock`] is.
fn history_host(history: &Path) -> PathBuf {
    history.with_extension("host")
}

/// The file beside `history` that holds each path that [`shown_at`] gives.
fn history_guests(history: &Path) -> PathBuf {
    history.with_extension("guests")
}

/// The guest paths at which runs had the host directory whose history is in
/// `history`, with that of the run that starts, `guest`, which this adds. A
/// harness names a session's directory by its path in the guest, and that
/// path changes with the name of a directory that a `SHARE` with no
/// destination shares. Each path is appended after a NUL, which no path has in
/// it, so of two runs that start at once, neither loses the other's.
pub fn shown_at(history: &Path, guest: &str) -> io::Result<Vec<String>> {
    let file = history_guests(history);
    let mut file = (OpenOptions::new().read(true).append(true).create(true)).open(file)?;
    let mut kept = String::new();
    file.read_to_string(&mut kept)?;
    let known = kept.split('\0').skip(1);
    if !known.clone().any(|known| known == guest) {
        file.write_all(format!("\0{guest}").as_bytes())?;
    }
    Ok(known.chain([guest]).map(str::to_owned).collect())
}

/// The ones of `paths`, which [`shown_at`] gave for `history`, at which no run
/// had another host directory. A harness that keeps one history for every
/// directory can't tell whose session ran at any other path.
pub fn alone_at(history: &Path, paths: Vec<String>) -> io::Result<Vec<String>> {
    let own = history_guests(history);
    let mut others = BTreeSet::new();
    for file in entries(own.parent().unwrap_or(&own))? {
        if file != own && file.extension() == own.extension() {
            let kept = fs::read_to_string(file)?;
            others.extend(kept.split('\0').skip(1).map(str::to_owned));
        }
    }
    Ok((paths.into_iter())
        .filter(|path| !others.contains(path))
        .collect())
}

/// Moves each of `agent`'s histories in the store at `root` for `old`, or a
/// directory beneath it, to the same path in `new`, where `old` moved. One
/// stays if the new path has a history that keeps something or that a run is
/// active in. The caller holds the agent's lock, so no run of it starts
/// meanwhile. A run that is active in a history goes on in it where
/// it moves, with its lock. If this is killed, the next call with the same
/// directories moves the rest.
pub fn move_sessions(root: &Path, agent: &str, old: &Path, new: &Path) -> io::Result<()> {
    for histories in entries(&state(root, agent)?.join("sessions"))? {
        for file in entries(&histories)? {
            if file.extension() != Some(OsStr::new("host")) {
                continue;
            }
            let host = PathBuf::from(OsString::from_vec(fs::read(&file)?));
            let Some(host) = ::store::moved(&host, old, new) else {
                continue;
            };
            let from = file.with_extension("");
            let to = histories.join(history_key(&host));
            if from.is_dir() {
                if in_use(&to)? {
                    continue;
                }
                absent_ok(::store::remove_tree(&to))?;
                fs::rename(&from, &to)?;
            }
            // After the history, so that a call that goes on after a killed
            // one doesn't take this lock for one of the new path's.
            absent_ok(fs::rename(state_lock(&from), state_lock(&to)))?;
            absent_ok(fs::rename(history_guests(&from), history_guests(&to)))?;
            fs::write(history_host(&to), host.as_os_str().as_encoded_bytes())?;
            File::open(history_host(&to))?.sync_all()?;
            fs::remove_file(&file)?;
            File::open(&histories)?.sync_all()?;
        }
    }
    Ok(())
}

/// Whether the history in `history` keeps anything, or a run is active in
/// it.
fn in_use(history: &Path) -> io::Result<bool> {
    match fs::metadata(history.join("records")) {
        Ok(records) if records.len() > 0 => return Ok(true),
        records => absent_ok(records.map(drop))?,
    }
    match hold_alone(history) {
        Ok(_) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => absent_ok(Err(error)).map(|()| false),
    }
}

/// Opens the lock file of `history`, if a run made it, and takes its lock
/// alone, unless a run holds it. NFSv4 allows that only on a file that is
/// open to write.
fn hold_alone(history: &Path) -> Result<File, TryLockError> {
    let lock = OpenOptions::new()
        .write(true)
        .open(state_lock(history))
        .map_err(TryLockError::Error)?;
    lock.try_lock()?;
    Ok(lock)
}

/// The path of each entry in `dir`, or none if there is no `dir`.
fn entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::read_dir(dir) {
        Ok(entries) => entries.map(|entry| Ok(entry?.path())).collect(),
        Err(error) => absent_ok(Err(error)).map(|()| Vec::new()),
    }
}

/// `done`, without the error that something isn't there.
fn absent_ok(done: io::Result<()>) -> io::Result<()> {
    done.or_else(|error| match error.kind() {
        io::ErrorKind::NotFound => Ok(()),
        _ => Err(error),
    })
}

/// The file whose `flock` marks the runs that are active in the state at
/// `state`, a directory from [`sessions`], [`home`], or [`login`]: beside
/// it, so the guest, which sees only what is in it, can't take that lock.
pub fn state_lock(state: &Path) -> PathBuf {
    state.with_extension("lock")
}

/// The directory in the store at `root` that keeps `agent`'s home from
/// `PERSIST home`, made if it is missing, and yours alone.
pub fn home(root: &Path, agent: &str) -> io::Result<PathBuf> {
    made(state(root, agent)?.join("home"))
}

/// The directory in the store at `root` that keeps `agent`'s sign-in from
/// `AUTH login` for the harness `harness`, made if it is missing, and yours
/// alone.
pub fn login(root: &Path, agent: &str, harness: &str) -> io::Result<PathBuf> {
    made(state(root, agent)?.join("login").join(harness))
}

/// A new directory in the store at `root` for the run `run` of `agent`,
/// yours alone, which keeps what the guest writes beside the sign-in at a
/// name that isn't kept. It is beside the agent's state, on its filesystem,
/// so a file the guest renames between them moves. The run removes it when
/// it ends, or else [`remove_ended_run_states`] does. `run` must be active
/// already, or another run removes it as an ended run's.
pub fn run_state(root: &Path, agent: &str, run: &str) -> io::Result<PathBuf> {
    if !::store::valid_run_name(run) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{run:?} isn't a run's name"),
        ));
    }
    let dir = made(state(root, agent)?.join("runs"))?.join(run);
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    Ok(dir)
}

/// Removes the directory from [`run_state`] of each run of `agent` in the
/// store at `root` that isn't active, which a run that ended without
/// removing it left, as on a host that crashed. What it can't read or
/// remove stays, for a later run. A run calls it once it is active, and
/// before it makes a directory of its own, so that no run takes another's
/// for an ended run's.
pub fn remove_ended_run_states(root: &Path, agent: &str) {
    let Ok(state) = state(root, agent) else {
        return;
    };
    let runs = ::store::Runs::new(root);
    let entries = fs::read_dir(state.join("runs")).into_iter().flatten();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let ended = (name.to_str()).is_some_and(|run| matches!(runs.active(run), Ok(false)));
        if ended {
            let _ = ::store::remove_tree(entry.path());
        }
    }
}

/// `dir`, made with the directories above it if they are missing, each
/// yours alone.
fn made(dir: PathBuf) -> io::Result<PathBuf> {
    ::store::create_private_dir(&dir)?;
    Ok(dir)
}

/// Removes `agent`'s persisted state from the store at `root`, and returns
/// whether it had any.
pub fn remove_state(root: &Path, agent: &str) -> io::Result<bool> {
    match ::store::remove_tree(state(root, agent)?) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn absolute(value: Option<&OsStr>) -> Option<&Path> {
    value.map(Path::new).filter(|path| path.is_absolute())
}

/// The store on disk. Creating one touches nothing.
pub struct Store {
    layers: PathBuf,
}

impl Store {
    pub fn new(root: impl AsRef<Path>) -> Self {
        Store {
            layers: ::store::kernels(root),
        }
    }

    /// A store that keeps its files in `dir` itself, as the download cache
    /// does.
    pub fn flat(dir: impl AsRef<Path>) -> Self {
        Store {
            layers: dir.as_ref().to_path_buf(),
        }
    }

    /// The store at the default location for this environment.
    pub fn from_env() -> io::Result<Self> {
        let xdg = std::env::var_os("XDG_DATA_HOME");
        let home = std::env::var_os("HOME");
        default_root(xdg.as_deref(), home.as_deref())
            .map(Store::new)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "HOME isn't an absolute path, so there's no place for the store",
                )
            })
    }

    /// Where the file with this digest lives, whether or not it's stored yet.
    pub fn path(&self, sha256: &str) -> io::Result<PathBuf> {
        if !::store::is_digest(sha256) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{sha256:?} isn't a SHA-256 digest"),
            ));
        }
        Ok(self.layers.join(sha256))
    }

    /// Stores `content` if it hashes to `sha256`. The file appears under its
    /// final name complete and synced, or not at all.
    pub fn put(&self, sha256: &str, mut content: impl Read) -> io::Result<PathBuf> {
        let path = self.path(sha256)?;
        ::store::create_private_dir(&self.layers)?;

        replace_locked(&path, 0o666, |file| {
            let mut hash = Sha256Context::new();
            let mut buffer = vec![0; 64 * 1024];
            loop {
                let read = content.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                hash.update(&buffer[..read]);
                file.write_all(&buffer[..read])?;
            }
            let actual = ::store::hex(hash.finish());
            if actual != sha256 {
                return Err(crate::fetch::wrong_digest(&actual, sha256));
            }
            Ok(())
        })?;
        File::open(&self.layers)?.sync_all()?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;

    // spec(PERSIST under OpenCode): It passes over an earlier path at which a run started in another host directory too, because OpenCode's database doesn't say which of the two a session ran in.
    #[test]
    fn a_path_that_another_directory_had_too_is_no_one_s_alone() {
        let root = std::env::temp_dir().join(format!("ap-store-alone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let history = |host: &str| sessions(&root, "notes", "opencode", Some(Path::new(host)));
        let (one, other) = (history("/a/one").unwrap(), history("/b/two").unwrap());
        let mut alone = Vec::new();
        for (history, guest) in [(&one, "~/one"), (&one, "~/two"), (&other, "~/two")] {
            let shown_at = shown_at(history, guest).unwrap();
            alone.push(alone_at(history, shown_at).unwrap());
        }
        let shown_at = shown_at(&one, "~/three").unwrap();
        alone.push(alone_at(&one, shown_at).unwrap());
        fs::remove_dir_all(&root).unwrap();
        let expected: [&[&str]; 4] = [&["~/one"], &["~/one", "~/two"], &[], &["~/one", "~/three"]];
        assert_eq!(alone, expected);
    }

    // spec(Build): Only you can read a store that `ap` makes, because its directory has mode `0700`.
    #[test]
    fn a_download_makes_the_store_for_only_you_to_read() {
        let dir = std::env::temp_dir().join(format!("ap-store-private-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("ap");
        let digest = ::store::sha256(b"kernel");
        Store::new(&root).put(&digest, &b"kernel"[..]).unwrap();
        let mode = fs::metadata(&root).unwrap().permissions().mode();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// NFSv4 makes a `flock` a lock on the file's bytes, so it needs the file
    /// open to write for one that is held alone.
    #[test]
    fn the_lock_that_a_move_takes_is_open_as_nfs_needs() {
        let dir = std::env::temp_dir().join(format!("ap-store-move-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let history = dir.join("history");
        fs::create_dir_all(&history).unwrap();
        // A run that ended leaves its lock file.
        File::create(state_lock(&history)).unwrap();
        assert!(!in_use(&history).unwrap());
        let held = hold_alone(&history).unwrap();
        assert!(in_use(&history).unwrap(), "it is locked");
        // SAFETY: the descriptor is open.
        let flags = unsafe { libc::fcntl(held.as_raw_fd(), libc::F_GETFL) };
        drop(held);
        fs::remove_dir_all(&dir).unwrap();
        assert_ne!(flags, -1);
        assert_ne!(flags & libc::O_ACCMODE, libc::O_RDONLY);
    }
}
