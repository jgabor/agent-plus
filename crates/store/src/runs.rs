//! Runs, each kept under its name as one record:
//!
//! ```text
//! AGENT notes
//! STARTED 1794567729123456789
//! PORT 5173 5174
//! ```
//!
//! `AGENT` is the agent the run started, or the digest of an image that has
//! no local Agentfile, and `STARTED` is when, in nanoseconds since the Unix
//! epoch. A record appears under its name complete
//! and synced, or not at all, and never replaces another run's. Before the
//! run is active, `ap run` adds a `PORT` line for each port it forwards: the
//! port in the guest, then the one on your host, as the Agentfile's `PORT`
//! has them. When the run ends, `ap run` adds `EXITED <status>`, the status
//! it exits with, once its run process has exited or it gives up on the run.
//!
//! The lines after `STARTED` aren't synced, so a power loss can leave zeros
//! in their place. Such a record still says whose run it is, and
//! [`Run::damage`] what it lost.
//!
//! While a run is active, a lock on its record is held. `ap run` takes it
//! with [`Runs::lock`], and its run process and the share server that keeps
//! its pending changes each hold a copy of what it opened, which can only
//! read the record. NFSv4 refuses an exclusive lock on such a file, so the
//! lock is a shared one, and only an exclusive one can tell that it is held.
//! The kernel drops the lock when the last of them exits, for any reason, so
//! a run whose processes are gone never reads as active.
//!
//! A run's log is kept apart from its record, under `logs` with the run's
//! name, and only `ap run` writes it. Its transcript is kept beside it under
//! `transcripts` with the run's name, where a `<name>.limit` marker beside it
//! says that the transcript reached its 256 MiB limit, and a `<name>.left-out`
//! one that something that the harness kept isn't in it. The changes a
//! run's agent made to its copy-on-write shares wait under `pending` with
//! the run's name, until you apply or discard them. That directory holds one
//! directory for each copy-on-write share, numbered from 1 in share order:
//!
//! ```text
//! pending/k3x9q2mf/1/root      the directory or file on your host it shares
//! pending/k3x9q2mf/1/file      there if that is a file, and empty
//! pending/k3x9q2mf/1/tree      what the share server keeps, as
//! pending/k3x9q2mf/1/records   `share` says
//! ```
//!
//! `root` holds an absolute path, as bytes, with no newline.
//!
//! `ap apply`, `ap discard`, `ap rm`, `ap reset`, and `ap build --replace`
//! hold an exclusive lock on `pending` itself while they change what it
//! holds, which [`Runs::hold_pending`] takes. Whoever also takes an agent's
//! lock, or the one on the store's agents, takes this one first, so neither
//! waits for the other. It lets go of this one while it waits for an agent's,
//! which a run holds while it starts, so that no other agent waits too.
//! Two runs can change the same file of yours, so one command waits for the
//! other whatever runs they name.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::ops::{Deref, RangeFrom};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use std::os::unix::ffi::OsStringExt;

use crate::agents::{Agents, Unreadable, names_image};
use crate::layers::{Partial, create_private_dir, replace, sync_up_from};

/// Why a transcript lacks some of its run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptMark {
    /// It reached its size limit, and takes no more messages.
    Limited,
    /// What reads the harness's own files left out something that it doesn't
    /// know or can't read.
    LeftOut,
}

/// In a share's pending directory, the file that names its root.
const ROOT: &str = "root";
/// In a share's pending directory, the share server's record of changes.
const RECORDS: &str = "records";

/// A copy-on-write share of a run, as its pending directory keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingShare {
    /// The share's directory on your host, or the file it shares.
    pub root: PathBuf,
    /// The directory that holds `tree` and `records`.
    pub dir: PathBuf,
}

/// Where `path` is once the directory `old` has moved to `new`, or `None` if
/// it isn't `old` or beneath it. When `new` is beneath `old`, a path that is
/// already in `new` stays, so nothing moves twice.
pub fn moved(path: &Path, old: &Path, new: &Path) -> Option<PathBuf> {
    if new.starts_with(old) && path.starts_with(new) {
        return None;
    }
    let rest = path.strip_prefix(old).ok()?;
    // Joining nothing would add a slash.
    Some(new.components().chain(rest.components()).collect())
}

/// The characters of a run's name.
pub const NAME_ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
/// How many characters a new run's name has.
pub const NAME_LEN: usize = 8;

/// The smallest mask of low bits that covers every index into the alphabet.
const MASK: usize = (2 << (usize::BITS - 1 - (NAME_ALPHABET.len() - 1).leading_zeros())) - 1;
/// How many random bytes to draw at a time: nanoid's estimate of what one
/// name needs, given how many bytes the mask throws away.
const STEP: usize = (16 * MASK * NAME_LEN).div_ceil(10 * NAME_ALPHABET.len());

/// A run, as the store keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub name: String,
    /// The agent the run started, or the digest of an image that has no local
    /// Agentfile.
    pub agent: String,
    /// When the run started, in nanoseconds since the Unix epoch.
    pub started: u128,
    /// The status the run ended with, once its `ap run` has recorded it.
    pub exited: Option<u8>,
    /// The ports the run forwards, in the order it recorded them.
    pub ports: Vec<Forward>,
    /// For a run that another agent called, the chain that started it: the
    /// chain's first run, then each run below it, down to the run that
    /// called it. A run that you started has none.
    pub chain: Vec<String>,
    /// The first line of the record that couldn't be read, if there is one.
    pub damage: Option<String>,
}

/// The result of [`Runs::list`]: the runs whose records say which agent they
/// started, and when, and the records that don't, each in no order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListedRuns {
    pub runs: Vec<Run>,
    pub unreadable: Vec<Unreadable>,
}

/// A port that a run forwards from the guest to your host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Forward {
    /// The port on your host's `127.0.0.1`.
    pub host: u16,
    /// The port on the guest's loopback.
    pub guest: u16,
}

/// Whether `name` can name a run: one or more characters of the alphabet.
/// New names have [`NAME_LEN`] of them, and older or newer ones may differ.
pub fn valid_run_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| NAME_ALPHABET.contains(&byte))
}

/// A new name, picked at random with nanoid's algorithm: random bytes, each
/// masked to an index, and those past the alphabet thrown away, so that every
/// character is equally likely.
pub fn random_name() -> io::Result<String> {
    let mut name = String::with_capacity(NAME_LEN);
    let mut bytes = [0; STEP];
    loop {
        getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
        for byte in bytes {
            if let Some(&character) = NAME_ALPHABET.get(usize::from(byte) & MASK) {
                name.push(char::from(character));
                if name.len() == NAME_LEN {
                    return Ok(name);
                }
            }
        }
    }
}

/// Adds the status the run ended with to its record, which
/// [`Runs::appending`] or [`Runs::hold`] opened. It is one write, so a
/// reader sees the whole line or none of it.
pub fn record_exit(mut held: &File, status: u8) -> io::Result<()> {
    held.write_all(format!("EXITED {status}\n").as_bytes())
}

/// Adds the ports the run forwards to its record, which [`Runs::appending`]
/// opened, in one write, as [`record_exit`] does.
pub fn record_ports(mut record: &File, ports: &[Forward]) -> io::Result<()> {
    let lines: String = (ports.iter())
        .map(|port| format!("PORT {} {}\n", port.guest, port.host))
        .collect();
    record.write_all(lines.as_bytes())
}

/// Adds the chain that started the run to its record, which
/// [`Runs::appending`] opened, in one write, as [`record_exit`] does. Each
/// name is a run's.
pub fn record_chain(mut record: &File, chain: &[String]) -> io::Result<()> {
    if !chain.iter().all(|name| valid_run_name(name)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{chain:?} isn't a chain of runs"),
        ));
    }
    record.write_all(format!("CHAIN {}\n", chain.join(" ")).as_bytes())
}

/// A lock that [`Runs::hold`] or [`Runs::hold_pending`] takes, held until
/// this drops. While the one on a run's record is held, the run is active.
#[derive(Debug)]
pub struct Held(File);

impl Deref for Held {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // Closing the file isn't enough: a child that another thread forked
        // has a copy of it until its exec, and that copy holds the lock as
        // well. Unlocking releases it for every copy.
        let _ = self.0.unlock();
    }
}

/// The runs in a store. Creating one touches nothing.
pub struct Runs {
    agents: Agents,
    dir: PathBuf,
    logs: PathBuf,
    transcripts: PathBuf,
    pending: PathBuf,
}

impl Runs {
    /// The runs under the store root.
    pub fn new(root: impl AsRef<Path>) -> Self {
        Runs {
            agents: Agents::new(&root),
            dir: root.as_ref().join("runs"),
            logs: root.as_ref().join("logs"),
            transcripts: root.as_ref().join("transcripts"),
            pending: root.as_ref().join("pending"),
        }
    }

    /// Records a new run of `agent`, which started at `started`, under a name
    /// picked at random. It picks again if the store already has a run or an
    /// agent with that name, so a name never means both.
    pub fn create(&self, agent: &str, started: u128) -> io::Result<Run> {
        self.create_with(agent, started, random_name)
    }

    /// Like [`Runs::create`], with names from `pick` instead.
    pub fn create_with(
        &self,
        agent: &str,
        started: u128,
        mut pick: impl FnMut() -> io::Result<String>,
    ) -> io::Result<Run> {
        if !names_image(agent) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{agent:?} isn't an agent's name or an image's digest"),
            ));
        }
        create_private_dir(&self.dir)?;
        let mut partial = Partial::beside(&self.dir.join("run"), 0o600)?;
        (partial.file).write_all(format!("AGENT {agent}\nSTARTED {started}\n").as_bytes())?;
        partial.file.sync_all()?;
        // A link, unlike a rename, fails instead of replacing a run that has
        // the name already.
        let name = loop {
            let name = pick()?;
            let record = self.dir.join(&name);
            match fs::hard_link(&partial.path, &record) {
                // Checked once the name is taken, so an agent recorded
                // before the run's name appeared is never missed.
                Ok(()) if self.agents.has(&name)? => fs::remove_file(&record)?,
                Ok(()) => break name,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        };
        drop(partial);
        sync_up_from(&self.dir)?;
        let run = Run {
            name,
            agent: agent.to_owned(),
            started,
            exited: None,
            ports: Vec::new(),
            chain: Vec::new(),
            damage: None,
        };
        Ok(run)
    }

    /// The run with this name, if the store has one.
    pub fn get(&self, name: &str) -> io::Result<Option<Run>> {
        let Some(file) = self.open(name, OpenOptions::new().read(true))? else {
            return Ok(None);
        };
        let text = io::read_to_string(file).map_err(failed(name))?;
        read_record(name, &text).map(Some).map_err(|message| {
            io::Error::new(io::ErrorKind::InvalidData, format!("run {name}: {message}"))
        })
    }

    /// Every run the store has. One record that can't be read doesn't hide
    /// the rest.
    pub fn list(&self) -> io::Result<ListedRuns> {
        let mut listed = ListedRuns::default();
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(listed),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let file = entry?.file_name();
            // A partial record starts with a dot, which no name has.
            let Some(name) = file.to_str().filter(|name| valid_run_name(name)) else {
                continue;
            };
            match self.get(name) {
                Ok(Some(run)) => listed.runs.push(run),
                // `ap rm` may have removed it since.
                Ok(None) => {}
                Err(error) => listed.unreadable.push(Unreadable {
                    name: name.to_owned(),
                    error: error.to_string(),
                }),
            }
        }
        Ok(listed)
    }

    /// Creates the log of the run with this name, which must have none.
    pub fn create_log(&self, name: &str) -> io::Result<File> {
        check_run_name(name)?;
        create_private_dir(&self.logs)?;
        // A log can hold whatever the agent printed, so it is yours alone.
        OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(self.logs.join(name))
    }

    /// The log of the run with this name, if the store has it.
    pub fn log(&self, name: &str) -> io::Result<Option<File>> {
        check_run_name(name)?;
        match File::open(self.logs.join(name)) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io::Error::new(
                error.kind(),
                format!("the log of run {name}: {error}"),
            )),
        }
    }

    /// Creates the transcript of the run with this name, which must have none.
    pub fn create_transcript(&self, name: &str) -> io::Result<File> {
        check_run_name(name)?;
        self.create_transcripts_dir()?;
        // A transcript can hold whatever the agent read or wrote, so it is
        // yours alone.
        OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(self.transcripts.join(name))
    }

    /// The transcript of the run with this name, if the store has it.
    pub fn transcript(&self, name: &str) -> io::Result<Option<File>> {
        check_run_name(name)?;
        match File::open(self.transcripts.join(name)) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io::Error::new(
                error.kind(),
                format!("the transcript of run {name}: {error}"),
            )),
        }
    }

    /// Marks the transcript of the run with this name.
    pub fn mark_transcript(&self, name: &str, mark: TranscriptMark) -> io::Result<()> {
        check_run_name(name)?;
        self.create_transcripts_dir()?;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.transcript_mark_path(name, mark))?;
        Ok(())
    }

    /// Whether the transcript of the run with this name has `mark`.
    pub fn transcript_has(&self, name: &str, mark: TranscriptMark) -> io::Result<bool> {
        check_run_name(name)?;
        match fs::metadata(self.transcript_mark_path(name, mark)) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn create_transcripts_dir(&self) -> io::Result<()> {
        create_private_dir(&self.transcripts)
    }

    fn transcript_mark_path(&self, name: &str, mark: TranscriptMark) -> PathBuf {
        let ending = match mark {
            TranscriptMark::Limited => "limit",
            TranscriptMark::LeftOut => "left-out",
        };
        self.transcripts.join(format!("{name}.{ending}"))
    }

    /// Makes the directory that holds the pending changes of the run with
    /// this name, which must have none, so a run never starts from another
    /// run's changes. It holds what the agent wrote, so it is yours alone.
    pub fn create_pending(&self, name: &str) -> io::Result<PathBuf> {
        check_run_name(name)?;
        create_private_dir(&self.pending)?;
        let dir = self.pending.join(name);
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(&dir)?;
        Ok(dir)
    }

    /// Adds a directory for the next copy-on-write share of the run with this
    /// name, beneath the one [`Runs::create_pending`] made, and records that
    /// what it shares on your host is `root`. The share server keeps
    /// the share's changes in the directory it returns. The server never
    /// syncs `root` or the directories above, so this syncs them.
    pub fn create_pending_share(&self, name: &str, root: &Path) -> io::Result<PathBuf> {
        check_run_name(name)?;
        let dir = self.pending.join(name);
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        let share = (1..)
            .map(|number: u32| dir.join(number.to_string()))
            .find(|share| !share.exists())
            .unwrap_or_default();
        builder.create(&share)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(share.join(ROOT))?;
        file.write_all(root.as_os_str().as_encoded_bytes())?;
        file.sync_all()?;
        sync_up_from(&share)?;
        Ok(share)
    }

    /// The names of the runs whose pending directory is in the store, in no
    /// order. A run's record may be gone.
    pub fn list_pending(&self) -> io::Result<Vec<String>> {
        let entries = match fs::read_dir(&self.pending) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut names = Vec::new();
        for entry in entries {
            if let Some(name) = entry?
                .file_name()
                .to_str()
                .filter(|name| valid_run_name(name))
            {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    /// The copy-on-write shares of the run with this name, in share order:
    /// what each one shares on your host, and the directory that keeps its
    /// changes. A run with no pending directory has none.
    pub fn pending_shares(&self, name: &str) -> io::Result<Vec<PendingShare>> {
        check_run_name(name)?;
        let dir = self.pending.join(name);
        let mut shares = Vec::new();
        for number in 1.. {
            let share = dir.join(number.to_string());
            let root = match fs::read(share.join(ROOT)) {
                Ok(root) => PathBuf::from(std::ffi::OsString::from_vec(root)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(error),
            };
            shares.push(PendingShare { root, dir: share });
        }
        Ok(shares)
    }

    /// Points each copy-on-write share of the runs of `agent` whose directory
    /// is `old` or beneath it at the same path in `new`, where `old` moved.
    /// A run whose record can't be read stays as it is.
    /// The caller holds the lock from [`Runs::hold_pending`].
    pub fn move_pending(&self, agent: &str, old: &Path, new: &Path) -> io::Result<()> {
        let runs = self.list()?.runs;
        for run in runs.iter().filter(|run| run.agent == agent) {
            for share in self.pending_shares(&run.name)? {
                let Some(root) = moved(&share.root, old, new) else {
                    continue;
                };
                // `ap diff` reads it without the lock, so it is replaced
                // whole.
                replace(&share.dir.join(ROOT), 0o600, |file| {
                    file.write_all(root.as_os_str().as_encoded_bytes())
                })?;
                File::open(&share.dir)?.sync_all()?;
            }
        }
        Ok(())
    }

    /// Whether the run with this name has pending changes: whether the share
    /// server recorded a change in any of its copy-on-write shares.
    pub fn has_pending(&self, name: &str) -> io::Result<bool> {
        for share in self.pending_shares(name)? {
            match fs::metadata(share.dir.join(RECORDS)) {
                Ok(metadata) if metadata.len() > 0 => return Ok(true),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }

    /// Throws away the pending changes of the run with this name, if it has
    /// any. What a killed `ap apply` left in your share stays, and nothing
    /// names it once this returns, so `ap` removes that first.
    pub fn discard(&self, name: &str) -> io::Result<()> {
        check_run_name(name)?;
        match remove_tree(self.pending.join(name)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Removes the run with this name, its transcript, and its log. The
    /// transcript and log go first, so a run is never left with either and no
    /// record.
    pub fn remove(&self, name: &str) -> io::Result<()> {
        check_run_name(name)?;
        for path in [
            self.transcript_mark_path(name, TranscriptMark::Limited),
            self.transcript_mark_path(name, TranscriptMark::LeftOut),
            self.transcripts.join(name),
            self.logs.join(name),
            self.dir.join(name),
        ] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Takes the exclusive lock on the record of the run with this name,
    /// which marks the run active until the returned hold drops. Its file
    /// can add to the record, as [`record_exit`] does.
    pub fn hold(&self, name: &str) -> io::Result<Held> {
        let file = self.appending(name)?;
        file.lock().map_err(failed(name))?;
        Ok(Held(file))
    }

    /// Takes the exclusive lock on the store's pending changes, and calls
    /// `waiting` first if another process holds it. A store with no
    /// `pending` directory has no pending changes, so there is nothing to
    /// lock.
    pub fn hold_pending(&self, waiting: impl FnOnce()) -> io::Result<Option<Held>> {
        let dir = match File::open(&self.pending) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        match dir.try_lock() {
            Ok(()) => return Ok(Some(Held(dir))),
            Err(TryLockError::WouldBlock) => waiting(),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        dir.lock()?;
        Ok(Some(Held(dir)))
    }

    /// Opens the record of the run with this name to add to it, as
    /// [`record_exit`] does, and takes no lock.
    pub fn appending(&self, name: &str) -> io::Result<File> {
        self.open_record(name, OpenOptions::new().read(true).append(true))
    }

    /// Opens the record of the run with this name to read, and takes a shared
    /// lock on what it opened. The lock belongs to the open file,
    /// not to this process: each copy of the file, in any process, holds it
    /// until the last copy closes, so the run is active until then. No copy
    /// can add to the record, so a process that reads what the guest sends
    /// may hold one.
    pub fn lock(&self, name: &str) -> io::Result<File> {
        let file = self.open_record(name, OpenOptions::new().read(true))?;
        file.lock_shared().map_err(failed(name))?;
        Ok(file)
    }

    fn open_record(&self, name: &str, options: &OpenOptions) -> io::Result<File> {
        self.open(name, options)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("no run is named {name}"))
        })
    }

    /// Whether the run with this name is active: whether a process holds the
    /// lock on its record. A run the store doesn't have isn't.
    pub fn active(&self, name: &str) -> io::Result<bool> {
        use io::ErrorKind::{PermissionDenied, ReadOnlyFilesystem};
        let record = match self.open(name, OpenOptions::new().read(true).append(true)) {
            // Only NFSv4 needs the file open to write, so elsewhere a store
            // that you can only read still says which runs are active.
            Err(error) if matches!(error.kind(), PermissionDenied | ReadOnlyFilesystem) => {
                self.open(name, OpenOptions::new().read(true))
            }
            record => record,
        };
        let Some(record) = record? else {
            return Ok(false);
        };
        // The lock can be a shared one, so only an exclusive one finds it. Two
        // that look at once would find each other's, so they take turns.
        let turn = File::open(&self.dir)?;
        turn.lock()?;
        let _turn = Held(turn);
        let record = Held(record);
        match record.try_lock() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// Opens the record of the run with this name, if the store has it.
    fn open(&self, name: &str, options: &OpenOptions) -> io::Result<Option<File>> {
        check_run_name(name)?;
        match options.open(self.dir.join(name)) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(failed(name)(error)),
        }
    }
}

/// Says which run an error is about.
fn failed(name: &str) -> impl Fn(io::Error) -> io::Error {
    move |error| io::Error::new(error.kind(), format!("run {name}: {error}"))
}

fn check_run_name(name: &str) -> io::Result<()> {
    if valid_run_name(name) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{name:?} isn't a run's name"),
    ))
}

/// Reads a record, and notes the first line that is bad in
/// [`Run::damage`]. It fails only without the agent or the start.
fn read_record(name: &str, text: &str) -> Result<Run, String> {
    let mut agent = None;
    let mut started = None;
    let mut exited = None;
    let mut ports = Vec::new();
    let mut chain = None;
    let mut damage = None;
    for line in text.lines() {
        let read = match line.split_once(' ') {
            Some(("AGENT", value)) if agent.is_none() && names_image(value) => {
                agent = Some(value.to_owned());
                true
            }
            Some(("STARTED", value)) if started.is_none() => {
                started = value.parse().ok();
                started.is_some()
            }
            Some(("EXITED", value)) if exited.is_none() => {
                exited = value.parse().ok();
                exited.is_some()
            }
            Some(("PORT", value)) => {
                let port = (value.split_once(' '))
                    .and_then(|(guest, host)| Some((port(guest)?, port(host)?)))
                    .map(|(guest, host)| Forward { host, guest });
                ports.extend(port);
                port.is_some()
            }
            Some(("CHAIN", names)) if chain.is_none() && names.split(' ').all(valid_run_name) => {
                chain = Some(names.split(' ').map(str::to_owned).collect());
                true
            }
            _ => false,
        };
        if !read {
            damage.get_or_insert_with(|| format!("bad line {line:?}"));
        }
    }
    let missing = |line: &str| damage.clone().unwrap_or_else(|| format!("no {line} line"));
    Ok(Run {
        name: name.to_owned(),
        agent: agent.ok_or_else(|| missing("AGENT"))?,
        started: started.ok_or_else(|| missing("STARTED"))?,
        exited,
        ports,
        chain: chain.unwrap_or_default(),
        damage,
    })
}

/// A port from `1` to `65535`, as `ap run` wrote it.
fn port(text: &str) -> Option<u16> {
    text.parse().ok().filter(|port| *port != 0)
}

/// `EMFILE`, which has the same number on Linux and macOS. Its
/// [`io::ErrorKind`] isn't stable.
const TOO_MANY_OPEN_FILES: i32 = 24;

/// How long a path one call takes, with its NUL.
const PATH_MAX: usize = if cfg!(target_os = "macos") {
    1024
} else {
    4096
};

/// The longest that [`unused`] adds to a path.
const UNUSED: usize = "/.flat-4294967295-18446744073709551615".len();

/// The longest that [`flatten`] adds to a path: a name from [`unused`], and
/// one of 255 bytes in it.
const FLAT: usize = UNUSED + "/".len() + 255;

/// Removes `dir` and everything beneath it, as [`fs::remove_dir_all`]
/// does, following no symlink. That can't empty a directory you can't write
/// to, and a run's copy of your `.git` keeps your modes. It also holds a
/// directory open for each level, and an agent's can go deeper than the
/// limit on open files. And another process can be in [`flatten`] with a
/// directory beneath `dir`, as when a run that ended cleans up during an
/// `ap reset`, and move something into it once it was emptied. If one of
/// these stops it, this makes the directories writable, puts them side by
/// side, and tries again.
pub fn remove_tree(dir: impl AsRef<Path>) -> io::Result<()> {
    remove_tree_in(dir.as_ref(), dir.as_ref())
}

/// Removes `dir`, which is in `tree`, as [`remove_tree`] does, even where its
/// path is nearly too long for one call. It can move `dir` to a directory
/// above it in `tree` first, and leaves it there if it is killed.
pub fn remove_tree_in(tree: &Path, dir: &Path) -> io::Result<()> {
    use io::ErrorKind::{DirectoryNotEmpty, PermissionDenied};
    match fs::remove_dir_all(dir) {
        Err(error)
            if matches!(error.kind(), DirectoryNotEmpty | PermissionDenied)
                || error.raw_os_error() == Some(TOO_MANY_OPEN_FILES) =>
        {
            let moved = make_room(tree, dir);
            let dir = moved.as_deref().unwrap_or(dir);
            flatten(dir)?;
            fs::remove_dir_all(dir)
        }
        removed => removed,
    }
}

/// Moves `dir`, whose path is too long for what [`flatten`] adds, to the
/// nearest directory above it in `tree` whose path isn't, and returns where
/// it is then, or `None` if it didn't move.
fn make_room(tree: &Path, dir: &Path) -> Option<PathBuf> {
    let fits = |path: &Path, more| path.as_os_str().len() + more < PATH_MAX;
    if fits(dir, FLAT) {
        return None;
    }
    let above = (dir.ancestors().skip(1))
        .take_while(|above| above.starts_with(tree))
        .find(|above| fits(above, UNUSED + FLAT))?;
    // You can't move a directory that you can't write to.
    if !make_writable(dir).ok()? {
        return None;
    }
    let to = unused(above, &mut (0..));
    fs::rename(dir, &to).ok()?;
    Some(to)
}

/// A path in `dir` where nothing is, with the first of `names` that is free.
fn unused(dir: &Path, names: &mut RangeFrom<u64>) -> PathBuf {
    names
        .map(|number| dir.join(format!(".flat-{}-{number}", std::process::id())))
        .find(|to| fs::symlink_metadata(to).is_err())
        .unwrap_or_default()
}

/// Moves each directory beneath `dir` into `dir` itself, under a name of its
/// own, and lets you read, write, and search it. It follows no symlink, and
/// holds one directory open at a time. No path it uses has more than two
/// names after `dir`, because the longest path in a deep tree is longer than
/// any the kernel takes. Another process can remove what is in `dir`
/// meanwhile, so what is gone is left out.
fn flatten(dir: &Path) -> io::Result<()> {
    if !make_writable(dir)? {
        return Ok(());
    }
    let mut left = vec![dir.to_owned()];
    let mut names = 0..;
    while let Some(parent) = left.pop() {
        for directory in directories(&parent)? {
            let to = unused(dir, &mut names);
            match fs::rename(directory, &to) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                moved => {
                    moved?;
                    left.push(to);
                }
            }
        }
    }
    Ok(())
}

/// The directories in `dir`, once you can read, write, and search each one,
/// or none if `dir` is gone. You can't move a directory that you can't write
/// to.
fn directories(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let entries = match fs::read_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(found),
        entries => entries?,
    };
    for entry in entries {
        let path = entry?.path();
        if make_writable(&path)? {
            found.push(path);
        }
    }
    Ok(found)
}

/// Lets you read, write, and search the directory at `path`, and returns
/// whether there is one.
fn make_writable(path: &Path) -> io::Result<bool> {
    let made = fs::symlink_metadata(path).and_then(|metadata| {
        let mode = metadata.permissions().mode() | 0o700;
        match metadata.is_dir() {
            true => fs::set_permissions(path, fs::Permissions::from_mode(mode)).map(|()| true),
            false => Ok(false),
        }
    });
    match made {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        made => made,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nanoid_s_mask_and_step_for_this_alphabet() {
        assert_eq!(MASK, 63);
        // ceil(1.6 * 63 * 8 / 36), as nanoid computes it.
        assert_eq!(STEP, 23);
    }

    // spec(Run): **Run name.** Every run has a name of 8 characters from `0123456789abcdefghijklmnopqrstuvwxyz`, such as `k3x9q2mf`.
    #[test]
    fn a_new_name_has_8_characters_from_the_alphabet() {
        let names: Vec<String> = (0..1000).map(|_| random_name().unwrap()).collect();
        for name in &names {
            assert_eq!(name.len(), 8, "{name}");
            assert!(valid_run_name(name), "{name}");
        }
        // Every character turns up, so none of the alphabet is cut off.
        for character in NAME_ALPHABET {
            assert!(
                names.iter().any(|name| name.as_bytes().contains(character)),
                "{} never turned up",
                char::from(*character)
            );
        }
        assert!(valid_run_name("k3x9q2mf"));
        for bad in ["", "K3X9Q2MF", "k3x9-q2m", ".run.1.0"] {
            assert!(!valid_run_name(bad), "{bad}");
        }
    }

    /// Every directory ends up in the one that is flattened, with its files,
    /// beside what was there, even under the name one would get.
    #[test]
    fn flatten_puts_each_directory_beside_the_others() {
        let dir = std::env::temp_dir().join(format!("ap-flatten-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a/b/c")).unwrap();
        fs::create_dir(dir.join("a/d")).unwrap();
        fs::write(dir.join("a/b/c/file"), "deep").unwrap();
        fs::set_permissions(dir.join("a/b"), fs::Permissions::from_mode(0o500)).unwrap();
        let taken = dir.join(format!(".flat-{}-0", std::process::id()));
        std::os::unix::fs::symlink("nowhere", &taken).unwrap();
        flatten(&dir).unwrap();
        assert_eq!(fs::read_link(&taken).unwrap(), Path::new("nowhere"));
        let found = directories(&dir).unwrap();
        // `a`, `b`, `c`, and `d`.
        assert_eq!(found.len(), 4, "{found:?}");
        assert!(found.iter().all(|dir| directories(dir).unwrap().is_empty()));
        let files = found
            .iter()
            .filter_map(|dir| fs::read(dir.join("file")).ok());
        assert_eq!(files.collect::<Vec<_>>(), [b"deep"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The directory's own path is the longest that has room where it is, one
    /// byte longer, or the longest that one call takes. The names beneath it
    /// have 255 bytes, and you can't write to one.
    #[test]
    fn remove_tree_in_finds_room_for_the_longest_names() {
        // macOS reaches its temporary directory through a symlink, whose
        // target would make the longest path too long.
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let root = temp.join(format!("ap-room-{}", std::process::id()));
        let _ = remove_tree(&root);
        for len in [PATH_MAX - 1 - FLAT, PATH_MAX - FLAT, PATH_MAX - 1] {
            let mut above = root.join("tree");
            while above.as_os_str().len() + "/d/ddd".len() < len {
                above.push("d");
            }
            let dir = above.join("d".repeat(len - above.as_os_str().len() - 1));
            assert_eq!(dir.as_os_str().len(), len);
            fs::create_dir_all(&above).unwrap();
            let names = ["a", "b", "c"].map(|name| name.repeat(255));
            let made = root.join("made");
            fs::create_dir_all(made.join(names.join("/"))).unwrap();
            let read_only = made.join(&names[0]).join(&names[1]);
            fs::set_permissions(read_only, fs::Permissions::from_mode(0o500)).unwrap();
            fs::rename(made, &dir).unwrap();

            // It never leaves its tree.
            assert_eq!(make_room(&dir, &dir), None);
            remove_tree_in(&root.join("tree"), &dir).unwrap();

            // Nothing else is left, in any directory above it.
            for above in dir.ancestors().skip(1).take_while(|above| *above != root) {
                fs::remove_dir(above).unwrap();
            }
        }
        fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn a_record_reads_back_and_a_bad_line_is_damage_or_an_error() {
        let run = read_record("k3x9q2mf", "AGENT notes\nSTARTED 12\n").unwrap();
        assert_eq!(run.agent, "notes");
        assert_eq!(run.started, 12);
        assert_eq!(run.exited, None);
        let run = read_record("k3x9q2mf", "AGENT notes\nSTARTED 12\nEXITED 137\n").unwrap();
        assert_eq!(run.exited, Some(137));
        assert_eq!(run.ports, []);
        let text = "AGENT notes\nSTARTED 12\nPORT 5173 5174\nPORT 8080 9000\nEXITED 0\n";
        let run = read_record("k3x9q2mf", text).unwrap();
        let forward = |host, guest| Forward { host, guest };
        assert_eq!(run.ports, [forward(5174, 5173), forward(9000, 8080)]);
        assert_eq!(run.chain, Vec::<String>::new());
        assert_eq!(run.damage, None);
        let text = "AGENT notes\nSTARTED 12\nCHAIN k3x9q2mf a1b2c3d4\nEXITED 143\n";
        let run = read_record("e5f6g7h8", text).unwrap();
        assert_eq!(run.chain, ["k3x9q2mf", "a1b2c3d4"]);
        assert_eq!(run.damage, None);
        for bad in [
            "",
            "AGENT notes\n",
            "STARTED 12\n",
            "AGENT Notes\nSTARTED 12\n",
            "AGENT notes\nSTARTED soon\n",
            "\0\0\0\0\0\0\0\0",
        ] {
            assert!(read_record("k3x9q2mf", bad).is_err(), "{bad:?}");
        }
        // A record that says whose run it is, and when it started, reads as
        // it would without its bad lines.
        for (damaged, kept) in [
            ("\0\0\0\0\0\0\0\0\0", ""),
            ("PORT 80 80\n\0\0\0\0\0\0\0\0\0", "PORT 80 80\n"),
            ("AGENT other\n", ""),
            ("STARTED 13\n", ""),
            ("PORT 80\n", ""),
            ("PORT 80 0\n", ""),
            ("PORT 80 65536\n", ""),
            ("PORT 80 80 80\n", ""),
            ("EXITED 256\n", ""),
            ("EXITED 1\nEXITED 2\n", "EXITED 1\n"),
            ("CHAIN \n", ""),
            ("CHAIN k3x9q2mf  a1b2c3d4\n", ""),
            ("CHAIN K3x9q2mf\n", ""),
            ("CHAIN a\nCHAIN b\n", "CHAIN a\n"),
        ] {
            let read = |lines: &str| {
                read_record("k3x9q2mf", &format!("AGENT notes\nSTARTED 12\n{lines}")).unwrap()
            };
            let mut run = read(damaged);
            assert!(run.damage.take().is_some(), "{damaged:?}");
            assert_eq!(run, read(kept), "{damaged:?}");
        }
    }
}
