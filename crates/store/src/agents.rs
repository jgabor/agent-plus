//! Built agents, each kept under its name as one record, and the layers they
//! use.
//!
//! A record is a file named after the agent, in the Agentfile's line syntax
//! and with its argument reader, as SPEC.md's Build section and the grants'
//! text form use them:
//!
//! ```text
//! EDITION 1
//! DIRECTORY /home/me/notes 1835021:1798572471.086059590
//! AGENTFILE /home/me/notes/Agentfile
//! LAYER 0b1f63c4… 9829b1f2… "ADD ./src /work"
//! SEALED 51c0a9d7… 77be04f1… "SEAL TOKEN @example.com" e3b27a60…
//! KIND ./out directory
//! AGENT claude
//! SHARE ./out /work/out rw
//! ```
//!
//! `EDITION` is the Agentfile edition the agent was built with; records from
//! before editions were recorded have no `EDITION` line and default to edition
//! `1`. `DIRECTORY` is the directory the agent was built from, and what tells
//! it from another one at that path, which older records lack. `AGENTFILE` is
//! the canonical path of the Agentfile that the build read, which keys its
//! approval. Each `KIND` holds a `SHARE` source, as written, and whether it
//! was a `file` or a `directory` at build time. Each `LAYER` holds
//! a layer's key and its digest, shortened here, and the instruction that
//! made it, in the agent's order. Each `SEALED` holds the same of a layer that
//! a run opens on the host, and the keyed hash of what it was sealed from.
//! Every other line is an instruction the Agentfile declared,
//! with its arguments.
//!
//! A record appears under its name complete and synced, or not at all.
//! A record names only layers that are synced. Writers hold a lock on the
//! store's agents while they change one, and free a layer only when no
//! record still names it, and no repository in a persisted home depends on
//! it, as [`Repositories`] says. A record that can't be read may name any
//! layer, so while there is one, none is freed, and the writer is told which
//! records those are. Such a record can still be removed or replaced.
//!
//! Each agent has a lock too, which its writers take first. A run of the
//! agent that is starting holds it shared, from finding its agent and layers
//! still in the store until it has opened the layers. The record names the
//! layers all that time, so none is freed before the run has it open, and
//! only writers of that agent wait for the run, however long it takes, as
//! when job control suspends it.
//!
//! No record names the layers of an image with no local Agentfile, such as an
//! exported agent's. So a run of one that is starting also holds a lock that
//! every such run shares, and while any has it, nothing frees a layer, or
//! waits for it. The next writer that frees layers frees those too.
//!
//! A build holds the layers, as [`Layers::hold`] says, from before it puts one
//! until it has recorded its agent. A layer that no record names, as a failed
//! or killed build leaves, is freed only while no build holds them. A layer
//! that a build found in the store can still be freed with the last record
//! that named it, so recording it is then an error, and the build puts it
//! again.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use agentfile::{INSTRUCTIONS, print_argument, read_arguments};

use crate::layers::{
    create_private_dir, is_digest, lock_named, open_lock, remove_if_there, sync_up_from, try_lock,
};
use crate::{FileLock, Layers, Repositories};

/// The default Agentfile edition for records written before editions were
/// recorded, and the initial Agentfile language edition.
pub const DEFAULT_EDITION: u32 = 1;

/// A built agent, as the store keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    /// A name, as [`valid_name`] says.
    pub name: String,
    /// The Agentfile edition the agent was built with.
    pub edition: u32,
    /// The canonical directory the agent was built from.
    pub directory: String,
    /// What tells that directory from another one that takes its path, or
    /// `None` in a record from before builds recorded it.
    pub directory_id: Option<String>,
    /// The canonical path of the Agentfile the build read. Its approval is
    /// kept with this path.
    pub agentfile: String,
    /// The agent's layers, in order, which a run shows the guest.
    pub layers: Vec<Layer>,
    /// The layer of each `SEAL`, in order, which no guest sees.
    pub sealed: Vec<Sealed>,
    /// What each `SHARE` source was at build time.
    pub kinds: Vec<Kind>,
    /// The instructions the Agentfile declared, in order.
    pub declared: Vec<Declared>,
}

/// A record that [`Agents::list`] or [`crate::Runs::list`] couldn't read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable {
    /// The name of its file.
    pub name: String,
    /// Why it couldn't be read.
    pub error: String,
}

/// The result of [`Agents::list`]: the readable agents and any unreadable
/// entries, each sorted by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listed {
    /// Every readable agent record, sorted by name.
    pub agents: Vec<Agent>,
    /// Every entry in the agents directory that couldn't be read, sorted by
    /// name.
    pub unreadable: Vec<Unreadable>,
}

/// What [`Agents::record_moving`] found as it recorded an agent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    /// Why the record that it replaced couldn't be read, if it couldn't.
    pub replaced: Option<String>,
    /// The other agents' records that can't be read, and so kept it from
    /// freeing any layer.
    pub unreadable: Vec<Unreadable>,
}

/// One of an agent's layers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layer {
    /// What the layer was built from: its instruction, arguments, and inputs.
    pub key: String,
    /// The SHA-256 of the layer's uncompressed content.
    pub digest: String,
    /// The instruction that made the layer, as `ap build` reports it, such
    /// as `ADD ./src /work` or `harness configuration`.
    pub instruction: String,
}

/// The layer that holds the ciphertext of a `SEAL` line's value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sealed {
    pub layer: Layer,
    /// The keyed hash of the value and its recipients, which tells a build
    /// whether the ciphertext is still good. It is about this host alone, so
    /// it is no part of the agent's image.
    pub hash: String,
}

/// Whether a `SHARE` source was a file or a directory when the agent was
/// built, so that a run can tell if that changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kind {
    /// The source, as the Agentfile wrote it.
    pub source: String,
    /// Whether it was a directory. Anything else counts as a file.
    pub directory: bool,
}

/// An instruction that an Agentfile declared. `SYSTEM` and `PROMPT` take
/// text instead of arguments, so a record can't hold them. Their text goes
/// into the harness configuration layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declared {
    /// The instruction's name, in uppercase.
    pub name: String,
    pub arguments: Vec<String>,
}

/// Whether `name` can name an agent: 1 to 63 lowercase letters, digits, and
/// `-`, starting and ending with a letter or digit.
pub fn valid_name(name: &str) -> bool {
    let letter_or_digit = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let bytes = name.as_bytes();
    (1..=63).contains(&bytes.len())
        && bytes.iter().all(|b| letter_or_digit(b) || *b == b'-')
        && bytes.first().is_some_and(letter_or_digit)
        && bytes.last().is_some_and(letter_or_digit)
}

/// Whether `name` names an image that the store keeps runs and persisted
/// state for: an agent's by the agent's name, and one with no local Agentfile
/// by its digest. A digest has 64 characters, and an agent's name at most 63,
/// so nothing is both.
pub fn names_image(name: &str) -> bool {
    valid_name(name) || is_digest(name)
}

impl Agent {
    /// The agent's record as text, without what only its builder's machine
    /// gave it: its name, its directory, its Agentfile's path, and what each
    /// layer was built from. Two agents with the same text have the same
    /// layers and declare the same instructions.
    pub fn image_text(&self) -> io::Result<String> {
        let mut text = Text::default();
        text.line("EDITION", &[&self.edition.to_string()]);
        for layer in &self.layers {
            text.line("LAYER", &[&layer.digest, &layer.instruction]);
        }
        for Sealed { layer, .. } in &self.sealed {
            text.line("SEALED", &[&layer.digest, &layer.instruction]);
        }
        text.declared(self)?;
        Ok(text.0)
    }

    /// Every layer that the store keeps for the agent, the sealed ones last.
    pub fn stored_layers(&self) -> impl Iterator<Item = &Layer> {
        (self.layers.iter()).chain(self.sealed.iter().map(|sealed| &sealed.layer))
    }
}

/// The lock on the image that a name names, as [`names_image`] says, which
/// [`Agents::lock`] takes. No run of the image starts until its lock drops.
pub struct AgentLock {
    name: String,
    _file: FileLock,
}

/// What a run that is starting holds, from [`Agents::hold_layers`].
pub struct HeldLayers {
    /// The lock that keeps the run's layers in the store, which its run
    /// process holds until it has opened them.
    pub layers: File,
    /// For an image by its digest, the lock that the image's writers wait
    /// for, which for an agent is `layers`.
    _image: Option<File>,
}

/// The agents in a store. Creating one touches nothing.
pub struct Agents {
    root: PathBuf,
    dir: PathBuf,
    layers: Layers,
}

impl Agents {
    /// The agents under the store root, and the layers they use.
    pub fn new(root: impl AsRef<Path>) -> Self {
        Agents {
            root: root.as_ref().to_path_buf(),
            dir: root.as_ref().join("agents"),
            layers: Layers::new(root),
        }
    }

    /// Records `agent` under its name, and frees the layers that only the
    /// record it replaces used. Every layer must already be in the store, or
    /// the error is `NotFound`. A record under the same name from another
    /// directory is an `AlreadyExists` error, and one that can't be read is an
    /// error too, unless `replace` is set.
    pub fn record(&self, agent: &Agent, replace: bool) -> io::Result<()> {
        self.record_moving(&self.lock(&agent.name)?, agent, replace, None, |_| Ok(()))
            .map(drop)
    }

    /// Records `agent`, whose lock is `lock`, as [`Agents::record`] does. If
    /// the record it replaces is from another directory, it first calls
    /// `before` with that directory. If there is no record to replace, it
    /// first calls `before` with `None`, which removes any state that a
    /// removed agent left under the name, and frees the layers that only its
    /// home needed. The record stays as it was until `before` succeeds, so a
    /// build after one that was killed or failed calls it again. A record that
    /// can't be read names no directory, so it replaces that without a call.
    ///
    /// `held` is the build's hold on the layers, from [`Layers::hold`]. It
    /// ends once the record names them, before any layer is freed.
    pub fn record_moving(
        &self,
        lock: &AgentLock,
        agent: &Agent,
        replace: bool,
        held: Option<File>,
        before: impl FnOnce(Option<&Path>) -> io::Result<()>,
    ) -> io::Result<Recorded> {
        let text = record_text(agent)?;
        if lock.name != agent.name {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the lock on {} isn't on {}", lock.name, agent.name),
            ));
        }
        let _lock = self.lock_all()?;
        let old = match self.read(&agent.name) {
            Err(error) if !replace => return Err(error),
            old => old,
        };
        if let Ok(Some(old)) = &old
            && old.directory != agent.directory
            && !replace
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "agent {} was built from {}, not {}",
                    agent.name, old.directory, agent.directory
                ),
            ));
        }
        for layer in agent.stored_layers() {
            if !self.layers.path(&layer.digest).try_exists()? {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("the store has no layer {}", layer.digest),
                ));
            }
        }
        if agent.stored_layers().next().is_some() {
            self.layers.sync()?;
        }
        let replaces = !matches!(old, Ok(None));
        let replaced = old.as_ref().err().map(io::Error::to_string);
        let unused = match old {
            Ok(Some(old)) => {
                if old.directory != agent.directory {
                    before(Some(Path::new(&old.directory)))?;
                }
                digests(&old).collect()
            }
            // Which layers it named is unknown, but freeing any frees them.
            Err(_) => Vec::new(),
            Ok(None) => {
                let needed = self.home_layers(&agent.name);
                before(None)?;
                needed
            }
        };
        crate::replace(&self.dir.join(&agent.name), 0o600, |file| {
            file.write_all(text.as_bytes())
        })?;
        sync_up_from(&self.dir)?;
        drop(held);
        let freed = match replaces || !unused.is_empty() {
            true => self.free(unused)?,
            false => Ok(()),
        };
        Ok(Recorded {
            replaced,
            unreadable: freed.err().unwrap_or_default(),
        })
    }

    /// The agent with this name, if the store has one.
    pub fn get(&self, name: &str) -> io::Result<Option<Agent>> {
        check_name(name)?;
        self.read(name)
    }

    /// Whether the store has an agent with this name. A name no agent can
    /// have, it doesn't.
    pub(crate) fn has(&self, name: &str) -> io::Result<bool> {
        if !valid_name(name) {
            return Ok(false);
        }
        self.dir.join(name).try_exists()
    }

    /// Every agent in the store, by name, isolating entries that can't be
    /// read so one unreadable record doesn't hide the rest.
    pub fn list(&self) -> io::Result<Listed> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Listed::default()),
            Err(error) => return Err(error),
        };
        let mut names = Vec::new();
        let mut unreadable = Vec::new();
        for entry in entries {
            let name = entry?.file_name();
            let Some(name) = name.to_str().filter(|name| valid_name(name)) else {
                // The locks, and unfinished records, start with a dot.
                if name.as_encoded_bytes().starts_with(b".") {
                    continue;
                }
                let shown = name.to_string_lossy().into_owned();
                unreadable.push(Unreadable {
                    error: format!("{shown} isn't an agent's name"),
                    name: shown,
                });
                continue;
            };
            names.push(name.to_string());
        }
        names.sort();
        let mut agents = Vec::new();
        for name in names {
            // Another writer may have removed it since.
            match self.read(&name) {
                Ok(Some(agent)) => agents.push(agent),
                Ok(None) => {}
                Err(error) => unreadable.push(Unreadable {
                    name,
                    error: error.to_string(),
                }),
            }
        }
        unreadable.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Listed { agents, unreadable })
    }

    /// Removes the agent with this name, even if its record can't be read,
    /// and frees the layers no other agent uses. It returns whether there was
    /// one.
    pub fn remove(&self, name: &str) -> io::Result<bool> {
        self.remove_then(&self.lock(name)?, || Ok(()))
            .map(|(removed, ..)| removed)
    }

    /// Removes the agent that `lock` is on, as [`Agents::remove`] does, and
    /// calls `then`. If `then` removes the agent's persisted state, the
    /// layers that only its home needed are freed too. It also returns the
    /// records that kept it from freeing any, as [`Agents::free`] does.
    pub fn remove_then<T>(
        &self,
        lock: &AgentLock,
        then: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<(bool, T, Vec<Unreadable>)> {
        let name = &lock.name;
        check_name(name)?;
        let _lock = self.lock_all()?;
        let agent = self.read(name);
        let removed = !matches!(agent, Ok(None));
        if removed {
            fs::remove_file(self.dir.join(name))?;
            File::open(&self.dir)?.sync_all()?;
        }
        let layers = agent.iter().flatten().flat_map(digests);
        let (done, unreadable) = self.freeing_kept(name, layers, then)?;
        Ok((removed, done, unreadable))
    }

    /// Calls `then`, which may remove the persisted state of the agent with
    /// this name, then frees each of `layers`, and each layer that the
    /// agent's home needed, unless something still needs it. It also returns
    /// the records that kept it from freeing any, as [`Agents::free`] does.
    fn freeing_kept<T>(
        &self,
        name: &str,
        layers: impl Iterator<Item = String>,
        then: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<(T, Vec<Unreadable>)> {
        let needed = self.home_layers(name);
        let done = then();
        let freed = self.free(layers.chain(needed))?;
        Ok((done?, freed.err().unwrap_or_default()))
    }

    /// The digest of each layer that the home of the agent with this name
    /// needs, or still has to free. State that can't be read names none, so
    /// it keeps its layers, and can still go.
    fn home_layers(&self, name: &str) -> Vec<String> {
        let kept = Repositories::read(&crate::state(&self.root, name)).unwrap_or_default();
        kept.shown.into_values().chain(kept.left).collect()
    }

    /// Frees each layer that the home of the image that `name` names, as
    /// [`names_image`] says, no longer needs, unless something else does. It
    /// takes the image's lock, so no run that is starting settles the home
    /// meanwhile.
    pub fn free_left(&self, name: &str) -> io::Result<()> {
        check_image(name)?;
        let state = crate::state(&self.root, name);
        if Repositories::read(&state)?.left.is_empty() {
            return Ok(());
        }
        let _starting = self.lock(name)?;
        let _lock = self.lock_all()?;
        // `ap reset` may have removed it before this held the lock.
        let mut kept = Repositories::read(&state)?;
        if kept.left.is_empty() {
            return Ok(());
        }
        // What wasn't freed is tried again after the next run.
        if self.free(std::mem::take(&mut kept.left))?.is_ok() {
            kept.write(&state)?;
        }
        Ok(())
    }

    /// Calls `then`, as [`Agents::remove_then`] does, but keeps the agent. It
    /// returns `None`, and doesn't call `then`, if the store has no such
    /// agent. `lock` can be on an image's digest too, which no record names,
    /// so then it always calls `then`. It frees the layers that only the home
    /// needed as that does.
    pub fn keep_then<T>(
        &self,
        lock: &AgentLock,
        then: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        let name = &lock.name;
        let _lock = self.lock_all()?;
        match is_digest(name) || self.has(name)? {
            true => (self.freeing_kept(name, std::iter::empty(), then)).map(|(done, _)| Some(done)),
            false => Ok(None),
        }
    }

    /// Takes the lock on the image that `name` names, as [`names_image`]
    /// says, shared, for a run that reads these layers. It returns what it
    /// holds if the store still has each layer, and the agent, if it is one,
    /// still names it. No writer frees a layer until [`HeldLayers::layers`]
    /// closes, so the run can open its layers first.
    pub fn hold_layers(&self, name: &str, digests: &[&str]) -> io::Result<Option<HeldLayers>> {
        let lock = lock_named(&self.lock_path(name)?, File::lock_shared)?;
        let held = if is_digest(name) {
            let layers = self.unrecorded()?;
            // Only a writer that is freeing layers holds this alone.
            layers.lock_shared()?;
            HeldLayers {
                layers,
                _image: Some(lock),
            }
        } else {
            let Some(agent) = self.read(name)? else {
                return Ok(None);
            };
            let named = |digest: &&str| agent.stored_layers().any(|layer| layer.digest == *digest);
            if !digests.iter().all(named) {
                return Ok(None);
            }
            HeldLayers {
                layers: lock,
                _image: None,
            }
        };
        for digest in digests {
            if !is_digest(digest) || !self.layers.has(digest)? {
                return Ok(None);
            }
        }
        Ok(Some(held))
    }

    /// The digest of a layer with this key that an agent recorded, so that a
    /// build can reuse it.
    pub fn layer(&self, key: &str) -> io::Result<Option<String>> {
        Ok(self
            .list()?
            .agents
            .iter()
            .flat_map(Agent::stored_layers)
            .find(|layer| layer.key == key)
            .map(|layer| layer.digest.clone()))
    }

    /// Frees these layers as [`Agents::free_unused`] does, unless a run reads
    /// some that no record names, then removes what killed writers left in the
    /// store, even if no layer could be freed. Then it returns an inner error
    /// with each record that prevented it, as [`Agents::used`] does, or none
    /// if it was such a run.
    fn free(
        &self,
        layers: impl IntoIterator<Item = String>,
    ) -> io::Result<Result<(), Vec<Unreadable>>> {
        // Held until the layers are gone, and from before it reads what the
        // homes need, which such a run writes before it lets go.
        let unrecorded = self.unrecorded()?;
        let used = match try_lock(&unrecorded)? {
            true => self.used()?,
            false => Err(Vec::new()),
        };
        if let Ok(used) = &used {
            self.free_unused(layers, used)?;
        }
        self.layers.remove_leftovers(used.as_ref().ok())?;
        Ok(used.map(drop))
    }

    /// The digest of each layer that a record names, or that a repository in
    /// a persisted home depends on. When any valid-named agent record in the
    /// store is unreadable, or what a home depends on is, this is an inner
    /// error with those records, so that no layer it may still use is removed;
    /// stray files with invalid names can't be agent records and don't block
    /// freeing.
    fn used(&self) -> io::Result<Result<HashSet<String>, Vec<Unreadable>>> {
        let mut listed = self.list()?;
        listed.unreadable.retain(|item| valid_name(&item.name));
        if !listed.unreadable.is_empty() {
            return Ok(Err(listed.unreadable));
        }
        let Ok(kept) = self.kept_layers() else {
            return Ok(Err(Vec::new()));
        };
        let named = listed.agents.iter().flat_map(digests);
        Ok(Ok(named.chain(kept).collect()))
    }

    /// Removes each of these layers, and every other layer unless a build
    /// holds them, that isn't in `used`. The caller holds the lock.
    fn free_unused(
        &self,
        layers: impl IntoIterator<Item = String>,
        used: &HashSet<String>,
    ) -> io::Result<()> {
        let (_lock, stored) = self.layers.unheld()?.unzip();
        for digest in layers.into_iter().chain(stored.unwrap_or_default()) {
            if used.contains(&digest) {
                continue;
            }
            remove_if_there(&self.layers.path(&digest))?;
            self.layers.remove_copy(&digest)?;
        }
        Ok(())
    }

    /// The digest of each layer that a repository in a persisted home
    /// depends on, for every agent, even one that was removed.
    fn kept_layers(&self) -> io::Result<Vec<String>> {
        let states = match fs::read_dir(self.root.join("state")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            states => states?,
        };
        let mut kept = Vec::new();
        for state in states {
            kept.extend(Repositories::read(&state?.path())?.shown.into_values());
        }
        Ok(kept)
    }

    /// Takes the lock on the image that `name` names, as [`names_image`]
    /// says, once each run of it that is starting is active, and for an agent
    /// has opened its layers too. A run that job control suspends can take
    /// forever, so the caller holds no other lock that another agent's
    /// commands wait for.
    pub fn lock(&self, name: &str) -> io::Result<AgentLock> {
        Ok(AgentLock {
            _file: FileLock::take(self.lock_path(name)?, File::lock)?,
            name: name.to_owned(),
        })
    }

    /// Takes the lock as [`Agents::lock`] does, or returns `None` if it would
    /// have to wait.
    pub fn try_lock(&self, name: &str) -> io::Result<Option<AgentLock>> {
        let lock = FileLock::try_take(self.lock_path(name)?)?;
        Ok(lock.map(|_file| AgentLock {
            _file,
            name: name.to_owned(),
        }))
    }

    /// The file that holds the lock on the image that `name` names.
    fn lock_path(&self, name: &str) -> io::Result<PathBuf> {
        check_image(name)?;
        create_private_dir(&self.dir)?;
        Ok(self.dir.join(format!(".{name}.lock")))
    }

    /// Takes the lock on the store's agents, which lasts until the file
    /// closes.
    fn lock_all(&self) -> io::Result<File> {
        create_private_dir(&self.dir)?;
        let file = open_lock(&self.dir.join(".lock"))?;
        file.lock()?;
        Ok(file)
    }

    /// The file that each run of an image that no record names locks shared
    /// while it starts, and a writer locks alone to free layers, but never
    /// waits for. No agent's lock has its name.
    fn unrecorded(&self) -> io::Result<File> {
        create_private_dir(&self.dir)?;
        open_lock(&self.dir.join(".unrecorded"))
    }

    /// Reads the record with this name, which the caller has checked.
    fn read(&self, name: &str) -> io::Result<Option<Agent>> {
        let text = match fs::read_to_string(self.dir.join(name)) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("agent {name}: {error}"),
                ));
            }
        };
        read_record(name, &text).map(Some).map_err(|message| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("agent {name}: {message}"),
            )
        })
    }
}

/// The digest of each layer that the store keeps for `agent`.
fn digests(agent: &Agent) -> impl Iterator<Item = String> {
    agent.stored_layers().map(|layer| layer.digest.clone())
}

fn check_name(name: &str) -> io::Result<()> {
    if valid_name(name) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{name:?} isn't a name: a name is 1 to 63 lowercase letters, digits, and `-`, starting and ending with a letter or digit"
        ),
    ))
}

/// Fails unless `name` names an image, as [`names_image`] says.
fn check_image(name: &str) -> io::Result<()> {
    match is_digest(name) {
        true => Ok(()),
        false => check_name(name),
    }
}

/// Whether a record can hold this instruction: one that takes arguments, or
/// `PROMPT` without its text, which says only that the agent has one.
fn declarable(name: &str, arguments: &[String]) -> bool {
    match name {
        "SYSTEM" => false,
        "PROMPT" => arguments.is_empty(),
        _ => INSTRUCTIONS.iter().any(|d| d.name == name),
    }
}

/// The text of `agent`'s record, after checking each part of it. It doesn't
/// hold the agent's name.
pub fn record_text(agent: &Agent) -> io::Result<String> {
    let invalid = |message: String| Err(io::Error::new(io::ErrorKind::InvalidInput, message));
    check_name(&agent.name)?;
    if agent.edition == 0 {
        return invalid("an agent's edition must be a positive integer".to_string());
    }
    if !agent.directory.starts_with('/') {
        return invalid(format!(
            "an agent's directory is a canonical path, but found {:?}",
            agent.directory
        ));
    }
    if !agent.agentfile.starts_with('/') {
        return invalid(format!(
            "an agent's Agentfile is a canonical path, but found {:?}",
            agent.agentfile
        ));
    }
    let mut text = Text::default();
    text.line("EDITION", &[&agent.edition.to_string()]);
    let directory: Vec<&str> = std::iter::once(agent.directory.as_str())
        .chain(agent.directory_id.as_deref())
        .collect();
    text.line("DIRECTORY", &directory);
    text.line("AGENTFILE", &[&agent.agentfile]);
    for layer in agent.stored_layers() {
        if layer.key.is_empty() || layer.instruction.is_empty() {
            return invalid("a layer's key and instruction can't be empty".to_string());
        }
        if !is_digest(&layer.digest) {
            return invalid(format!("{:?} isn't a SHA-256 digest", layer.digest));
        }
    }
    for layer in &agent.layers {
        text.line("LAYER", &[&layer.key, &layer.digest, &layer.instruction]);
    }
    for Sealed { layer, hash } in &agent.sealed {
        if !is_digest(hash) {
            return invalid(format!("{hash:?} isn't a keyed SHA-256 hash"));
        }
        text.line(
            "SEALED",
            &[&layer.key, &layer.digest, &layer.instruction, hash],
        );
    }
    text.declared(agent)?;
    Ok(text.0)
}

/// The text of a record, as it is written.
#[derive(Default)]
struct Text(String);

impl Text {
    fn line(&mut self, name: &str, arguments: &[&str]) {
        self.0.push_str(name);
        for argument in arguments {
            self.0.push(' ');
            self.0.push_str(&print_argument(argument));
        }
        self.0.push('\n');
    }

    /// Adds the kind of each of `agent`'s shares and the instructions it
    /// declared, after checking that a record can hold them.
    fn declared(&mut self, agent: &Agent) -> io::Result<()> {
        for kind in &agent.kinds {
            self.line("KIND", &[&kind.source, kind_word(kind.directory)]);
        }
        for declared in &agent.declared {
            if !declarable(&declared.name, &declared.arguments) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("a record can't declare `{}`", declared.name),
                ));
            }
            let arguments: Vec<&str> = declared.arguments.iter().map(String::as_str).collect();
            self.line(&declared.name, &arguments);
        }
        Ok(())
    }
}

/// Reads the text of the record named `name`, as [`record_text`] gives it.
pub fn read_record(name: &str, text: &str) -> Result<Agent, String> {
    let mut edition = None;
    let mut directory = None;
    let mut directory_id = None;
    let mut agentfile = None;
    let mut layers = Vec::new();
    let mut sealed = Vec::new();
    let mut kinds = Vec::new();
    let mut raw_declared = Vec::new();
    for (index, content) in text.split('\n').enumerate() {
        let line_number = index + 1;
        let fail = |message: String| format!("line {line_number}: {message}");
        let content = content.trim();
        if content.is_empty() || content.starts_with('#') {
            continue;
        }
        let (word, rest) = content
            .split_once(char::is_whitespace)
            .unwrap_or((content, ""));
        let word = word.to_ascii_uppercase();
        let mut arguments = read_arguments(rest).map_err(fail)?;
        match word.as_str() {
            "EDITION" => match arguments.as_slice() {
                _ if edition.is_some() => return Err(fail("a second `EDITION`".to_string())),
                [value] if is_positive_integer(value) => {
                    let parsed = value
                        .parse::<u32>()
                        .map_err(|_| fail(format!("unsupported Agentfile edition `{value}`")))?;
                    edition = Some(parsed);
                }
                _ => return Err(fail("`EDITION` takes a positive integer".to_string())),
            },
            "DIRECTORY" => match arguments.as_slice() {
                _ if directory.is_some() => return Err(fail("a second `DIRECTORY`".to_string())),
                [path] if path.starts_with('/') => directory = arguments.pop(),
                [path, id] if path.starts_with('/') && !id.is_empty() => {
                    directory_id = arguments.pop();
                    directory = arguments.pop();
                }
                _ => return Err(fail("`DIRECTORY` takes a canonical path".to_string())),
            },
            "AGENTFILE" => match arguments.as_slice() {
                _ if agentfile.is_some() => return Err(fail("a second `AGENTFILE`".to_string())),
                [path] if path.starts_with('/') => agentfile = arguments.pop(),
                _ => return Err(fail("`AGENTFILE` takes a canonical path".to_string())),
            },
            "LAYER" => match arguments.as_slice() {
                [key, digest, instruction] if is_layer(key, digest, instruction) => {
                    layers.push(pop_layer(&mut arguments));
                }
                _ => {
                    return Err(fail(
                        "`LAYER` takes a key, a SHA-256 digest, and an instruction".to_string(),
                    ));
                }
            },
            "SEALED" => match arguments.as_slice() {
                [key, digest, instruction, hash]
                    if is_layer(key, digest, instruction) && is_digest(hash) =>
                {
                    let hash = arguments.pop().unwrap_or_default();
                    let layer = pop_layer(&mut arguments);
                    sealed.push(Sealed { layer, hash });
                }
                _ => {
                    return Err(fail(
                        "`SEALED` takes a key, a SHA-256 digest, an instruction, and a keyed hash"
                            .to_string(),
                    ));
                }
            },
            "KIND" => match arguments.as_slice() {
                [_, word] if word == kind_word(true) || word == kind_word(false) => {
                    let directory = arguments.pop() == Some(kind_word(true).to_string());
                    let source = arguments.pop().unwrap_or_default();
                    kinds.push(Kind { source, directory });
                }
                _ => {
                    return Err(fail(
                        "`KIND` takes a source and `file` or `directory`".to_string(),
                    ));
                }
            },
            _ => raw_declared.push((
                line_number,
                Declared {
                    name: word,
                    arguments,
                },
            )),
        }
    }
    let edition = edition.unwrap_or(DEFAULT_EDITION);
    let mut declared = Vec::with_capacity(raw_declared.len());
    for (line_number, item) in raw_declared {
        if edition == DEFAULT_EDITION && !declarable(&item.name, &item.arguments) {
            return Err(format!("line {line_number}: unknown line `{}`", item.name));
        }
        declared.push(item);
    }
    let Some(directory) = directory else {
        return Err("the record has no `DIRECTORY`".to_string());
    };
    let Some(agentfile) = agentfile else {
        return Err("the record has no `AGENTFILE`".to_string());
    };
    Ok(Agent {
        name: name.to_string(),
        edition,
        directory,
        directory_id,
        agentfile,
        layers,
        sealed,
        kinds,
        declared,
    })
}

/// Whether a record's line can hold these of a layer.
fn is_layer(key: &str, digest: &str, instruction: &str) -> bool {
    !key.is_empty() && is_digest(digest) && !instruction.is_empty()
}

/// Takes the layer whose key, digest, and instruction end `arguments`.
fn pop_layer(arguments: &mut Vec<String>) -> Layer {
    let instruction = arguments.pop().unwrap_or_default();
    let digest = arguments.pop().unwrap_or_default();
    let key = arguments.pop().unwrap_or_default();
    Layer {
        key,
        digest,
        instruction,
    }
}

/// Whether `value` is a positive base-10 integer without leading zeros.
fn is_positive_integer(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('0') && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// The word a record uses for a `SHARE` source's kind.
fn kind_word(directory: bool) -> &'static str {
    match directory {
        true => "directory",
        false => "file",
    }
}
