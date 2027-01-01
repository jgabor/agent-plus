//! Follows the file that a harness keeps its session in, for the transcript
//! of a headless or an interactive run, and gives the host each of the run's
//! turns as the ACP messages that a session's would be.
//!
//! The harness writes its session file as it goes, in a directory that the
//! host names. The guest makes that directory before the harness starts, so
//! that a watch on it misses nothing. The kernel then tells it which file the
//! harness wrote to, so an idle run does no work for its transcript. Another
//! run can share the directory, and the kernel tells of none of its writes,
//! so only this run's files are read. A file that was there before the run,
//! such as that of a session it resumes, is read from where it ended then.
//!
//! The harness can also resume a session that another run started, or added
//! to, after this run started. It reads the session first, and the kernel
//! tells of that too. So the guest notes how long a file is whenever the
//! harness has read it, until the harness writes there, and reads on from
//! there.
//!
//! The session that `ap run --resume` resumes needs no such note, which could
//! come after the harness's first write. No other run was active there when the
//! host chose it, so all that comes in its file is taken as this run's.
//!
//! Claude Code can copy a session into a new one, and only an entry's time and
//! `uuid` say that it is a copy. The clock that gave the time can have been
//! ahead of this run's. So once the run makes a session, the guest reads what
//! each older one held that was written to about when the run started, or
//! later. A run that makes none, or that has no such session, reads nothing
//! more.
//!
//! Codex keeps its files in a directory for each day, below the one that the
//! host names, so each of those is watched too, and one that the harness makes
//! is watched as soon as it is there. The kernel doesn't tell of one that
//! another run made on a share. So the guest also watches where Codex makes a
//! lock for each session that it starts or resumes, which says which sessions
//! are this run's. While it knows of one with no file yet, it looks for new
//! directories whenever Codex writes in `~/.codex`, as an interactive one does
//! with each prompt that it takes, and once more as the run ends. Codex can
//! also resume a session in a directory that another run made. It lists that
//! directory before it makes the lock, so the guest looks there then, and knows
//! that the sessions without a lock are another run's.
//!
//! Claude Code goes on writing a session that it resumes in the folder of the
//! directory where the session started, which can have another path by now, and
//! keeps a new one in the working directory's. So the guest can watch a folder
//! beside the one that the host names from the start.
//!
//! Claude Code moves its file to another directory's folder, beside the one
//! that the host names, when it goes on in that directory. The guest then
//! finds the file there by its name, reads on from where it was, and watches
//! that folder as it does the first.
//!
//! What a line means is up to the harness's [`Reader`]. A line of a file whose
//! name ends in [`PASSED`] is a message already, and passes as it is: only
//! the fake harness, which the tests run, writes one. The host trusts none
//! of it, and reads each message again.

use crate::agent::{ID, open_unfollowed};
use crate::claude_trace::Copies;
use crate::linux::{
    Changes, DIRECTORY, MADE, MOVED_AWAY, READ, WRITTEN, WRITTEN_ONCE, Watch, program_has_ended,
};
use crate::protocol::{MAX_ACP, SessionFormat, ToHost};
use crate::session::{Out, call_update, reported};
use crate::{claude_trace, codex_trace};
use acp::{
    Answer, Content, Error, Id, Message, Notification, Request, SessionUpdate, StopReason,
    TranscriptMeta, TurnUsage,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, PipeReader, Read, Seek, SeekFrom};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, lchown};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use std::{fs, mem, thread};

/// How the name ends of a file that holds ACP messages, one to a line.
pub const PASSED: &str = ".acp.jsonl";

/// How much of a file is read at once.
const PART: usize = 64 << 10;

/// How much of its files a run can have read, where each file counts as one
/// part more: twice what a transcript holds. The harness's user can make a
/// file of any length at no cost, and any number of files, and neither may
/// hold up the run's end or fill the guest's memory. A directory, which holds
/// a name here and a watch in the kernel, isn't counted.
const MOST_READ: u64 = 512 << 20;

/// How much of the older sessions a run can have read, counted as
/// [`MOST_READ`] is. It is apart from that, so that they never end a
/// transcript.
const MOST_OLDER: u64 = MOST_READ / 2;

/// How much each directory counts as that is searched for a file that moved,
/// which the harness's user can also make any number of.
const SEARCHED: u64 = 4 << 10;

/// What the watch tells of in a directory that holds session files.
const FOLLOWED: u32 = MADE | MOVED_AWAY | WRITTEN | READ;

/// One item that a [`Reader`] gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// One ACP JSON-RPC transcript message, with no trailing line feed.
    Acp(Vec<u8>),
    /// Something in the session file was malformed or unknown and left out.
    LeftOut,
}

/// Translates the lines of one of a harness's session files into the ACP
/// messages of a transcript.
pub trait Reader: Send {
    /// Translates one line. It takes the ID of each turn from `next_id`, so
    /// that the turns of a run's files never share one.
    fn feed(&mut self, line: &[u8], next_id: &mut i64) -> Vec<Event>;

    /// Translates what the lines so far leave to say once the harness ended.
    fn finish(&mut self) -> Vec<Event>;

    /// Whether it has to read the file's first line before any other, even
    /// one that is older than the run.
    fn wants_first_line(&self) -> bool {
        false
    }
}

/// The reader of the file named `name` under `format`, or `None` for a file
/// whose lines are messages already. `copies` is the run's.
fn reader(name: &OsStr, format: SessionFormat, copies: &Copies) -> Option<Box<dyn Reader>> {
    if name.as_bytes().ends_with(PASSED.as_bytes()) {
        return None;
    }
    match format {
        SessionFormat::PassThrough => None,
        SessionFormat::Claude => Some(Box::new(claude_trace::Reader::new(copies.clone()))),
        SessionFormat::Codex => Some(Box::new(codex_trace::Reader::default())),
    }
}

/// How many directories below the one that the host names hold a session file
/// under `format`.
fn depth(format: SessionFormat) -> usize {
    match format {
        SessionFormat::PassThrough | SessionFormat::Claude => 0,
        SessionFormat::Codex => codex_trace::DEPTH,
    }
}

/// The prompt that starts the turn `id`.
pub(crate) fn asked(id: &Id, prompt: Vec<Content>) -> Option<Event> {
    let request = Message::Request {
        id: id.clone(),
        request: Request::Prompt {
            session_id: String::new(),
            prompt,
        },
    };
    Some(Event::Acp(request.write().ok()?.into_bytes()))
}

/// An update of a turn.
pub(crate) fn updated(sent: SessionUpdate) -> Event {
    match call_update(sent) {
        Some(Out::Host(bytes)) => Event::Acp(bytes),
        _ => Event::LeftOut,
    }
}

/// The answer that ends the turn `id`, with the tokens of its `requests`, and
/// its model.
pub(crate) fn answered(
    id: &Id,
    outcome: Result<StopReason, Error>,
    requests: &[TurnUsage],
    model: Option<String>,
) -> Vec<Event> {
    let usage = TurnUsage::sum(requests).and_then(reported).filter(|usage| {
        usage.input_tokens.is_none()
            || usage.output_tokens.is_none()
            || usage.total_tokens().is_some()
    });
    let meta = TranscriptMeta {
        time: None,
        usage,
        model,
    };
    let answer = |result| {
        let id = id.clone();
        let line = Message::Response { id, result }.write().ok()?;
        Some(Event::Acp(line.into_bytes()))
    };
    let full = outcome.clone().map(|stop_reason| {
        let prompt = Answer::Prompt { stop_reason };
        let value = prompt.value_with_meta(&meta);
        value.unwrap_or_else(|_| prompt.value())
    });
    if let Some(event) = answer(full) {
        return vec![event];
    }
    // A model's name that makes the answer too long is left out of it.
    let bare = outcome.map(|stop_reason| Answer::Prompt { stop_reason }.value());
    answer(bare).into_iter().chain([Event::LeftOut]).collect()
}

/// The files in the directories that a harness keeps its sessions in, and how
/// much of each is read. Each path is below the one directory held open, or
/// starts with `..` and is below the one above it.
pub struct Follower {
    /// Held open, so that its files are read there whatever its path leads to
    /// by then.
    directory: fs::File,
    /// The one above it, held open too, so that the harness's user can't lead
    /// the guest elsewhere by moving `directory`.
    above: fs::File,
    watch: Watch,
    /// The directories that the watch is on, by the number it gives each.
    watched: BTreeMap<i32, PathBuf>,
    /// Whether one that the harness listed couldn't be watched. The guest reads
    /// it as it tries, which the kernel tells of as it does of a listing, so
    /// the guest would try again without end.
    refused: bool,
    format: SessionFormat,
    files: BTreeMap<PathBuf, Followed>,
    /// What says which sessions the harness starts, if it keeps that.
    starts: Option<Starts>,
    /// Next turn ID shared across all followed files so turns never collide.
    next_id: i64,
    /// What Claude Code's readers share, so that no turn is given twice.
    copies: Copies,
    /// The sessions that can hold an entry whose time doesn't say that it is
    /// older than the run, and how long each was before the run wrote there.
    older: BTreeMap<PathBuf, (Followed, u64)>,
    /// How much more of them can be read.
    older_left: u64,
    /// Whether the run made a session, which can hold copies.
    made: bool,
    /// How much more can be read.
    left: u64,
}

/// The sessions that the run's Codex started or resumed, from the locks that
/// it made.
struct Starts {
    /// `~/.codex`, held open.
    home: fs::File,
    /// The number of the watch on the directory of the locks.
    locks: i32,
    /// The number of the watch on `home`, until it told of a change, which
    /// ends it.
    woken: Option<i32>,
    /// The ID of each session, and whether its file is found.
    found: BTreeMap<Vec<u8>, bool>,
}

impl Starts {
    /// Watches where the Codex that keeps its sessions in `sessions` makes its
    /// locks, also through a symlink, as Codex goes there.
    fn new(sessions: &Path, watch: &Watch) -> io::Result<Starts> {
        let home = sessions.parent().unwrap_or(sessions);
        let locks = home.join(codex_trace::LOCKS);
        make(&locks)?;
        Ok(Starts {
            home: fs::File::open(home.join("."))?,
            locks: watch.add(&locks, MADE)?,
            woken: None,
            found: BTreeMap::new(),
        })
    }

    /// Whether the file of the session in the one at `path` is found, if the
    /// session is one of the run's.
    fn found_mut(&mut self, path: &Path) -> Option<&mut bool> {
        self.found.get_mut(codex_trace::session_id(name_of(path))?)
    }
}

/// A file of the run's.
struct Followed {
    /// How many of its bytes are read.
    read: u64,
    /// The start of a line whose end hasn't come.
    line: Vec<u8>,
    /// Whether that line is longer than any message, so that the rest of it
    /// is passed over.
    too_long: bool,
    /// Whether the run wrote in it.
    written: bool,
    /// Whether all that comes in it is the run's, which made it, wrote in it
    /// already, or was started to resume it.
    ours: bool,
    /// What translates its lines, unless they are messages already.
    reader: Option<Box<dyn Reader>>,
}

impl Followed {
    fn new(read: u64, reader: Option<Box<dyn Reader>>) -> Followed {
        Followed {
            read,
            line: Vec::new(),
            too_long: false,
            written: false,
            ours: false,
            reader,
        }
    }
}

/// What takes a run's messages for the host.
struct Taker<F> {
    /// Sends one, and returns whether more can come.
    send: F,
    /// Whether the host knows that something was left out.
    said: bool,
}

/// Nobody takes messages any more, or no more can be read.
struct Gone;

impl Follower {
    /// Watches `directory`, which it makes, for what a harness that hasn't
    /// started writes there, translating files according to `format`.
    pub fn before_run(directory: &Path, format: SessionFormat) -> io::Result<Follower> {
        make(directory)?;
        let watch = Watch::new()?;
        // Without it, the kernel still tells of what the harness makes.
        let starts = match format {
            SessionFormat::PassThrough | SessionFormat::Claude => None,
            SessionFormat::Codex => Starts::new(directory, &watch).ok(),
        };
        // The dot refuses what another run puts there instead, such as a FIFO,
        // whose opening would wait.
        let above = fs::File::open(directory.parent().unwrap_or(directory).join("."))?;
        let directory = fs::File::open(directory.join("."))?;
        let mut follower = Follower {
            directory,
            above,
            watch,
            watched: BTreeMap::new(),
            refused: false,
            format,
            files: BTreeMap::new(),
            starts,
            next_id: 0,
            copies: Copies::since(SystemTime::now()),
            older: BTreeMap::new(),
            older_left: MOST_OLDER,
            made: false,
            left: MOST_READ,
        };
        follower.start_in(PathBuf::new())?;
        Ok(follower)
    }

    /// Watches the folder named `name` too, which is beside the directory from
    /// [`Follower::before_run`], and holds the session that the run resumes.
    pub fn also_beside(&mut self, name: &OsStr) -> io::Result<()> {
        self.start_in(Path::new("..").join(name))
    }

    /// Takes all that comes from now on in a session whose ID is in `argv`, the
    /// harness's command line, as the run's. The host puts the ID of the session
    /// that `ap run --resume` resumes there.
    pub fn resumes(&mut self, argv: &[Vec<u8>]) {
        for (path, file) in &mut self.files {
            let id = match self.format {
                SessionFormat::PassThrough => None,
                SessionFormat::Claude => claude_trace::session_id(name_of(path)),
                SessionFormat::Codex => codex_trace::session_id(name_of(path)),
            };
            file.ours |= id.is_some_and(|id| argv.iter().any(|argument| argument == id));
        }
    }

    /// Watches the directory at `path` before the harness starts, so that each
    /// file there is read from where it ends now.
    fn start_in(&mut self, path: PathBuf) -> io::Result<()> {
        for (path, metadata) in self.look(path)? {
            self.note_older(&path, &metadata);
            let reader = reader(name_of(&path), self.format, &self.copies);
            let file = Followed::new(metadata.len(), reader);
            self.files.insert(path, file);
        }
        Ok(())
    }

    /// Watches the directory at `path`, and each one below it that can hold a
    /// session file. Returns the session files there.
    fn look(&mut self, path: PathBuf) -> io::Result<BTreeMap<PathBuf, fs::Metadata>> {
        let mut found = BTreeMap::new();
        let above = path.components().count() < depth(self.format);
        let directory = self.open(&path)?;
        let at = path_of(&directory);
        let events = if above { MADE | READ } else { FOLLOWED };
        let number = self.watch.add(&at, events)?;
        self.watched.insert(number, path.clone());
        for entry in fs::read_dir(at)? {
            let entry = entry?;
            let below = path.join(entry.file_name());
            // Another run that shares the directory can take one away.
            let metadata = match entry.metadata() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                metadata => metadata?,
            };
            if above && metadata.is_dir() {
                match self.look(below) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    deeper => found.extend(deeper?),
                }
            } else if metadata.is_file() && self.is_followed(&below) {
                found.insert(below, metadata);
            }
        }
        Ok(found)
    }

    /// Watches each directory that the watch isn't on yet, because the kernel
    /// didn't tell of it. Returns the session files there that can be the
    /// run's.
    fn look_again(&mut self) -> BTreeSet<PathBuf> {
        let known: BTreeSet<PathBuf> = self.watched.values().cloned().collect();
        let mut found = BTreeMap::new();
        for path in &known {
            if path.components().count() >= depth(self.format) {
                continue;
            }
            // What can't be read holds no session that could be.
            let entries = self.open(path).and_then(|at| fs::read_dir(path_of(&at)));
            for entry in entries.into_iter().flatten().flatten() {
                let below = path.join(entry.file_name());
                if !known.contains(&below) && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    found.extend(self.look(below).unwrap_or_default());
                }
            }
        }
        self.ours(found, false)
    }

    /// What says which sessions the harness started, once it started one.
    fn started(&self) -> Option<&Starts> {
        self.starts
            .as_ref()
            .filter(|starts| !starts.found.is_empty())
    }

    /// Those of the session files `found` in a new directory that can be the
    /// run's. Another run that shares the directory can have put one there
    /// already, and how long each of those is gets noted. If nothing says which
    /// sessions the harness started, each can be the run's, unless the harness
    /// `listed` the directory and didn't make it.
    fn ours(&mut self, found: BTreeMap<PathBuf, fs::Metadata>, listed: bool) -> BTreeSet<PathBuf> {
        let any = !listed && self.started().is_none();
        let mut ours = BTreeSet::new();
        for (path, metadata) in found {
            let starts = self.starts.as_mut();
            if any || starts.is_some_and(|starts| starts.found_mut(&path).is_some()) {
                ours.insert(path);
            } else {
                self.note(path, &metadata);
            }
        }
        ours
    }

    /// Notes how long the file at `path` is, which isn't the run's yet, so that
    /// only what comes after is read.
    fn note(&mut self, path: PathBuf, metadata: &fs::Metadata) {
        self.find(&path);
        if self.left == 0 && !self.files.contains_key(&path) {
            return;
        }
        let length = metadata.len();
        self.note_older(&path, metadata);
        if let Some(file) = self.files.get_mut(&path) {
            file.read = length;
        } else {
            self.left = self.left.saturating_sub(PART as u64);
            let reader = reader(name_of(&path), self.format, &self.copies);
            self.files.insert(path, Followed::new(length, reader));
        }
    }

    /// Keeps the session at `path`, which isn't the run's yet, in `older` if it
    /// belongs there.
    fn note_older(&mut self, path: &Path, metadata: &fs::Metadata) {
        if self.format == SessionFormat::Claude
            && (metadata.modified()).is_ok_and(|modified| self.copies.can_be_in(modified))
        {
            let (_, length) = self.older.entry(path.to_owned()).or_insert_with(|| {
                let reader = claude_trace::Older(self.copies.clone());
                (Followed::new(0, Some(Box::new(reader))), 0)
            });
            *length = metadata.len();
        }
    }

    /// Reads on in each older session, so that what the run copies from there
    /// is known.
    fn read_older(&mut self) {
        let mut older = mem::take(&mut self.older);
        for (path, (file, length)) in &mut older {
            // What comes after in a file that shrank is the run's. The kernel
            // tells of this read too, which mustn't look for the rest again.
            if let Some(followed) = self.files.get(path) {
                *length = followed.read.min(*length);
            }
            let most = length.saturating_sub(file.read).min(self.older_left);
            if most == 0 {
                continue;
            }
            let mut left = most;
            if let Ok(opened) = self.open(path) {
                let mut nobody = Taker {
                    send: |_| true,
                    said: true,
                };
                let _ = file.read(opened, &mut left, &mut 0, &mut nobody);
            }
            self.older_left = (self.older_left - (most - left)).saturating_sub(PART as u64);
        }
        self.older = older;
    }

    /// Finds the session file that was at `path`, if Claude Code moved it to a
    /// directory beside the one held open, and returns where it is. Claude Code
    /// keeps its name, which no other session has, and goes on there, so that
    /// directory is then watched too.
    fn moved(&mut self, path: &Path) -> Option<PathBuf> {
        if self.format != SessionFormat::Claude
            || !self.is_followed(path)
            || self.metadata(path).is_some()
        {
            return None;
        }
        let name = name_of(path);
        let beside = fs::read_dir(path_of(&self.above)).ok()?;
        for entry in beside.flatten() {
            self.left = self.left.saturating_sub(SEARCHED);
            if self.left == 0 {
                return None;
            }
            let directory = Path::new("..").join(entry.file_name());
            if !entry.file_type().is_ok_and(|kind| kind.is_dir())
                || self.metadata(&directory.join(name)).is_none()
            {
                continue;
            }
            // One made again since at the path of one that was watched has
            // another number.
            let opened = self.open(&directory).ok()?;
            let number = self.watch.add(&path_of(&opened), FOLLOWED).ok()?;
            if !self.watched.contains_key(&number) {
                for (other, metadata) in self.look(directory).ok()? {
                    if name_of(&other) != name && !self.files.contains_key(&other) {
                        self.note(other, &metadata);
                    }
                }
            }
            let to = self.watched.get(&number)?.join(name);
            if let Some(file) = self.files.remove(path) {
                self.files.insert(to.clone(), file);
            }
            if let Some(older) = self.older.remove(path) {
                self.older.insert(to.clone(), older);
            }
            return Some(to);
        }
        None
    }

    /// Keeps that the file at `path` is found, if a lock says that it is the
    /// run's.
    fn find(&mut self, path: &Path) {
        let starts = self.starts.as_mut();
        if let Some(found) = starts.and_then(|starts| starts.found_mut(path)) {
            *found = true;
        }
    }

    /// What says how long the file at `path` is, if it is one. This doesn't
    /// open it, because the kernel would tell of that as it does of the
    /// harness's reads.
    fn metadata(&self, path: &Path) -> Option<fs::Metadata> {
        let directory = self.open(path.parent()?).ok()?;
        let metadata = fs::symlink_metadata(path_of(&directory).join(name_of(path))).ok()?;
        metadata.is_file().then_some(metadata)
    }

    /// Opens what is at `path` below the directory held open, or beside it,
    /// through no symlink.
    fn open(&self, path: &Path) -> io::Result<fs::File> {
        let (from, path) = match path.strip_prefix("..") {
            Ok(beside) => (&self.above, beside),
            Err(_) => (&self.directory, path),
        };
        let mut opened = from.try_clone()?;
        for name in path {
            opened = open_unfollowed(&path_of(&opened).join(name))?;
        }
        Ok(opened)
    }

    /// Whether the file at `path` is one of the harness's session files.
    fn is_followed(&self, path: &Path) -> bool {
        let name = name_of(path);
        path.components().count() > depth(self.format)
            && (name.as_bytes().ends_with(PASSED.as_bytes())
                || match self.format {
                    SessionFormat::PassThrough => false,
                    SessionFormat::Claude => claude_trace::is_session_file(name),
                    SessionFormat::Codex => codex_trace::is_session_file(name),
                })
    }

    /// Passes to `send` what the harness writes, as it writes it, on a thread
    /// of its own, until `ended` closes and what it left there has been sent,
    /// or until `send` says that nobody takes more. A program that the
    /// harness left running can still be writing, so what comes once the end
    /// is seen isn't read.
    pub fn follow(mut self, ended: PipeReader, send: impl FnMut(ToHost) -> bool + Send + 'static) {
        thread::spawn(move || {
            let mut taker = Taker { send, said: false };
            while let Ok(over) = program_has_ended(self.watch.as_fd(), ended.as_fd()) {
                let Ok(changes) = self.watch.changes() else {
                    return;
                };
                if self.read(changes, &mut taker).is_err() {
                    return;
                }
                if over {
                    let _ = self.finish(&mut taker);
                    return;
                }
            }
        });
    }

    /// Flushes any completed pending turn in each followed file when the
    /// harness exits. A file of the run's that is gone was moved to where the
    /// guest doesn't find it, with the turns that came after.
    fn finish<F: FnMut(ToHost) -> bool>(&mut self, taker: &mut Taker<F>) -> Result<(), Gone> {
        let found = self.look_again();
        if self.started().is_some() {
            self.read_files(found, taker)?;
        } else if !found.is_empty() && !self.files.values().any(|file| file.written) {
            // Nothing says whose they are.
            taker.left_out()?;
        }
        let mut files = mem::take(&mut self.files);
        for (path, file) in &mut files {
            if file.written && self.open(path).is_err() {
                taker.left_out()?;
            }
            if let Some(reader) = &mut file.reader {
                taker.take(reader.finish())?;
            }
        }
        Ok(())
    }

    /// Reads on in each file that `changes` name, and in each that is in a
    /// directory that they name.
    fn read<F: FnMut(ToHost) -> bool>(
        &mut self,
        Changes { names, lost }: Changes,
        taker: &mut Taker<F>,
    ) -> Result<(), Gone> {
        // Where each file went that moved. This comes before what else the
        // kernel tells of, which can be of the same file where it is now.
        let mut away: BTreeSet<PathBuf> = (names.iter())
            .filter(|(_, seen)| **seen & MOVED_AWAY != 0)
            .filter_map(|((number, name), _)| Some(self.watched.get(number)?.join(name)))
            .collect();
        if lost {
            let ours = self.files.iter().filter(|(_, file)| file.ours);
            away.extend(ours.map(|(path, _)| path.clone()));
        }
        let mut moved = BTreeMap::new();
        for path in away {
            if let Some(to) = self.moved(&path) {
                moved.insert(path, to);
            }
        }
        self.spent(taker)?;
        let mut paths = BTreeSet::new();
        if lost {
            // A file that the harness made meanwhile isn't known, and what is
            // new in one that isn't the run's can be another run's.
            let ours = self.files.iter().filter(|(_, file)| file.ours);
            paths.extend(ours.map(|(path, _)| path.clone()));
            taker.left_out()?;
        }
        // The lock of a session comes before its file, so this knows whose
        // each file is that the changes lead to.
        let mut told = lost;
        if let Some(starts) = &mut self.starts {
            for (number, name) in names.keys() {
                told |= starts.woken.take_if(|woken| woken == number).is_some();
                if *number == starts.locks
                    && let Some(id) = codex_trace::locked(name)
                {
                    told = true;
                    let of = |path: &PathBuf| codex_trace::session_id(name_of(path)) == Some(id);
                    let found = self.files.keys().any(of);
                    starts.found.insert(id.to_vec(), found);
                }
            }
        }
        for ((number, name), seen) in names {
            let Some(directory) = self.watched.get(&number) else {
                continue;
            };
            let path = directory.join(name);
            let to = moved.remove(&path);
            let went = to.is_some();
            let path = to.unwrap_or(path);
            if self.is_followed(&path) {
                let written = seen & WRITTEN != 0;
                let known = self.files.get(&path);
                // Only this run can have moved one, so it goes on there.
                let made = seen & MADE != 0 || went && known.is_some();
                let noted = known.map(|file| file.read);
                if !known.map_or(made, |file| file.ours)
                    && let Some(metadata) = self.metadata(&path)
                {
                    let length = metadata.len();
                    if noted.is_none() || !made && !written {
                        self.note(path.clone(), &metadata);
                    }
                    let unsure = match noted {
                        Some(noted) => written && noted == length,
                        None => written || went,
                    };
                    if unsure && length > 0 {
                        // Nothing says how long it was before.
                        taker.left_out()?;
                    }
                    if (made || written || went)
                        && let Some(file) = self.files.get_mut(&path)
                    {
                        file.ours = true;
                    }
                }
                if made || written && self.files.contains_key(&path) {
                    paths.insert(path);
                }
            } else if path.components().count() <= depth(self.format) {
                let listed = seen & MADE == 0;
                if listed
                    && (seen & DIRECTORY == 0
                        || self.refused
                        || self.watched.values().any(|watched| *watched == path))
                {
                    continue;
                }
                match self.look(path) {
                    Ok(found) => paths.extend(self.ours(found, listed)),
                    // It is gone again, or it is a file, which holds no
                    // session there.
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) => {}
                    Err(_) => {
                        self.refused |= listed;
                        taker.left_out()?;
                    }
                }
            }
        }
        self.read_files(paths, taker)?;
        if told
            && let Some(starts) = &mut self.starts
            && starts.found.values().any(|found| !found)
        {
            // Before the guest looks, so that it is told of what comes after.
            let home = path_of(&starts.home);
            starts.woken = self.watch.add(&home, WRITTEN_ONCE).ok();
            let found = self.look_again();
            self.read_files(found, taker)?;
        }
        Ok(())
    }

    /// Reads on in each file of the run's at `paths`.
    fn read_files<F: FnMut(ToHost) -> bool>(
        &mut self,
        paths: BTreeSet<PathBuf>,
        taker: &mut Taker<F>,
    ) -> Result<(), Gone> {
        // A new file can hold copies of what a known one has yet to give.
        let (known, new): (Vec<_>, Vec<_>) =
            (paths.into_iter()).partition(|path| self.files.contains_key(path));
        self.made |= !new.is_empty();
        if self.made {
            self.read_older();
        }
        for path in known.into_iter().chain(new) {
            self.find(&path);
            let opened = self.open(&path);
            // One that only passed here is followed where it was before.
            if !self.files.contains_key(&path)
                && (opened.as_ref()).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                && self
                    .files
                    .keys()
                    .any(|known| name_of(known) == name_of(&path))
            {
                continue;
            }
            let file = self.files.entry(path).or_insert_with_key(|path| {
                self.left = self.left.saturating_sub(PART as u64);
                let reader = reader(name_of(path), self.format, &self.copies);
                Followed {
                    ours: true,
                    ..Followed::new(0, reader)
                }
            });
            match opened {
                Ok(opened) => file.read(opened, &mut self.left, &mut self.next_id, taker)?,
                // A `PERMISSIONS` rule denies it to every process here.
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    taker.left_out()?;
                }
                // A file that is gone has no more turns.
                Err(_) => {}
            }
            self.spent(taker)?;
        }
        Ok(())
    }

    /// Ends the transcript once no more can be read.
    fn spent<F: FnMut(ToHost) -> bool>(&self, taker: &mut Taker<F>) -> Result<(), Gone> {
        if self.left > 0 {
            return Ok(());
        }
        taker.left_out()?;
        Err(Gone)
    }
}

impl Followed {
    /// Passes on each whole line that the file, `opened`, has beyond what is
    /// read, of which `left` can be. A session's file only grows, so if this
    /// one shrank, what it held isn't known.
    fn read<F: FnMut(ToHost) -> bool>(
        &mut self,
        mut opened: fs::File,
        left: &mut u64,
        next_id: &mut i64,
        taker: &mut Taker<F>,
    ) -> Result<(), Gone> {
        let length = match opened.metadata() {
            Ok(metadata) if metadata.is_file() => metadata.len(),
            _ => return Ok(()),
        };
        if length < self.read {
            self.read = length;
            self.line.clear();
            self.too_long = false;
            taker.left_out()?;
        }
        // Of a file that is older than the run, what is read already never
        // reached the reader.
        if let Some(reader) = &mut self.reader
            && !self.written
            && self.read > 0
            && reader.wants_first_line()
        {
            let mut first = Vec::new();
            let start = (&opened).take(MAX_ACP as u64);
            if BufReader::new(start).read_until(b'\n', &mut first).is_err() {
                return Ok(());
            }
            taker.take(reader.feed(first.trim_ascii_end(), next_id))?;
        }
        if opened.seek(SeekFrom::Start(self.read)).is_err() {
            return Ok(());
        }
        let mut more = opened.take((length - self.read).min(*left));
        let mut part = vec![0; PART];
        loop {
            let count = match more.read(&mut part) {
                Ok(0) => return Ok(()),
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Ok(()),
            };
            self.written = true;
            self.ours = true;
            self.read += count as u64;
            *left -= count as u64;
            for piece in part[..count].split_inclusive(|byte| *byte == b'\n') {
                self.add(piece, next_id, taker)?;
            }
        }
    }

    /// Adds `piece` to the line, and passes the line on if it ends there.
    fn add<F: FnMut(ToHost) -> bool>(
        &mut self,
        piece: &[u8],
        next_id: &mut i64,
        taker: &mut Taker<F>,
    ) -> Result<(), Gone> {
        let text = piece.strip_suffix(b"\n").unwrap_or(piece);
        self.too_long |= self.line.len() + text.len() > MAX_ACP;
        match self.too_long {
            true => self.line = Vec::new(),
            false => self.line.extend_from_slice(text),
        }
        if text.len() == piece.len() {
            return Ok(());
        }
        let line = mem::take(&mut self.line);
        if mem::take(&mut self.too_long) {
            return taker.left_out();
        }
        match &mut self.reader {
            Some(reader) => taker.take(reader.feed(&line, next_id)),
            None if is_of_a_turn(&line) => taker.send(ToHost::Acp(line)),
            None => taker.left_out(),
        }
    }
}

impl<F: FnMut(ToHost) -> bool> Taker<F> {
    fn send(&mut self, message: ToHost) -> Result<(), Gone> {
        match (self.send)(message) {
            true => Ok(()),
            false => Err(Gone),
        }
    }

    /// Sends what a reader gave.
    fn take(&mut self, events: Vec<Event>) -> Result<(), Gone> {
        for event in events {
            match event {
                Event::Acp(line) => self.send(ToHost::Acp(line))?,
                Event::LeftOut => self.left_out()?,
            }
        }
        Ok(())
    }

    /// Tells the host, once, that something was left out.
    fn left_out(&mut self) -> Result<(), Gone> {
        match mem::replace(&mut self.said, true) {
            true => Ok(()),
            false => self.send(ToHost::LeftOut),
        }
    }
}

/// A path to `directory` that nothing in the guest can lead elsewhere.
fn path_of(directory: &fs::File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()))
}

/// The name of the file at `path`.
fn name_of(path: &Path) -> &OsStr {
    path.file_name().unwrap_or_default()
}

/// Whether `line` is a message that a transcript holds: a turn's prompt, an
/// update, or an answer.
fn is_of_a_turn(line: &[u8]) -> bool {
    matches!(
        acp::read(line),
        Ok(Message::Request {
            request: Request::Prompt { .. },
            ..
        } | Message::Notification(Notification::Update { .. })
            | Message::Response { .. })
    )
}

/// Makes `directory`, and those above it, where nothing is there, and gives
/// each that it makes to `agent`, as the harness that would make them is. It
/// makes nothing through a symlink, which would let the agent say where the
/// guest makes a directory. Another run that shares one can make it first.
fn make(directory: &Path) -> io::Result<()> {
    if fs::metadata(directory).is_ok_and(|metadata| metadata.is_dir()) {
        return Ok(());
    }
    let mut above: Vec<&Path> = directory.ancestors().collect();
    above.reverse();
    for path in above {
        let made = fs::create_dir(path);
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => metadata,
            Ok(_) => {
                let path = path.display();
                return Err(io::Error::other(format!("{path} isn't a directory")));
            }
            Err(error) => return Err(made.err().unwrap_or(error)),
        };
        // A share's directory is the agent's already.
        if made.is_ok() && metadata.uid() != ID {
            lchown(path, Some(ID), Some(ID))?;
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::linux::readable_within;
    use std::io::{PipeWriter, Write};
    use std::os::unix::fs::symlink;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Duration;

    const PROMPT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":"Go."}]}}"#;
    const SAID: &str = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Gone."}}}}"#;
    const ANSWER: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#;

    /// Longer than any test takes.
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    /// A prompt that Claude Code keeps.
    const ASKED: &str = r#"{"type":"user","message":{"role":"user","content":"Go."},"uuid":"a0000000-0000-4000-8000-000000000001"}"#;
    /// Its answer.
    const DONE: &str = r#"{"type":"assistant","message":{"model":"m","content":[{"type":"text","text":"Gone."}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}},"uuid":"a0000000-0000-4000-8000-000000000002"}"#;

    /// The directory that a harness keeps its sessions in, for a test.
    struct Sessions(PathBuf);

    impl Sessions {
        fn new(name: &str) -> Sessions {
            let name = format!("ap-sessions-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&path);
            fs::create_dir(&path).unwrap();
            Sessions(path)
        }

        /// The directory that Codex keeps its sessions in, below its home,
        /// and that home, where it locks each session that it starts.
        fn of_codex(name: &str) -> (Sessions, Sessions) {
            let home = Sessions::new(name);
            let sessions = Sessions(home.0.join("sessions"));
            fs::create_dir(&sessions.0).unwrap();
            fs::create_dir(home.0.join(codex_trace::LOCKS)).unwrap();
            (sessions, home)
        }

        /// Adds `text` to the file `name`, in one write.
        fn add(&self, name: &str, text: impl AsRef<[u8]>) {
            (fs::File::options().append(true).create(true))
                .open(self.0.join(name))
                .and_then(|mut file| file.write_all(text.as_ref()))
                .unwrap();
        }

        /// Makes `time` the one that the file `name` was last written at.
        fn date(&self, name: &str, time: SystemTime) {
            (fs::File::options().append(true))
                .open(self.0.join(name))
                .and_then(|file| file.set_modified(time))
                .unwrap();
        }

        /// Starts a run, which goes on until what it returns first drops.
        fn run(&self) -> (PipeWriter, Receiver<ToHost>) {
            self.run_reading(MOST_READ)
        }

        /// Starts one of whose files `most` is read.
        fn run_reading(&self, most: u64) -> (PipeWriter, Receiver<ToHost>) {
            let (ended, running) = io::pipe().unwrap();
            let (sent, received) = channel();
            let mut follower = Follower::before_run(&self.0, SessionFormat::PassThrough).unwrap();
            follower.left = most;
            follower.follow(ended, move |message| sent.send(message).is_ok());
            (running, received)
        }
    }

    impl Drop for Sessions {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn acp(line: &str) -> ToHost {
        ToHost::Acp(line.as_bytes().to_vec())
    }

    /// Ends the run, and returns what it had still to send.
    fn end((running, received): (PipeWriter, Receiver<ToHost>)) -> Vec<ToHost> {
        drop(running);
        received.iter().collect()
    }

    #[test]
    fn each_message_comes_as_the_harness_writes_it() {
        let sessions = Sessions::new("live");
        let run = sessions.run();
        for message in [PROMPT, SAID, ANSWER] {
            // The first half says nothing yet.
            let (start, rest) = message.split_at(message.len() / 2);
            sessions.add("s.acp.jsonl", start);
            sessions.add("s.acp.jsonl", format!("{rest}\n"));
            assert_eq!(run.1.recv().unwrap(), acp(message));
        }
        // What the harness wrote as it ended still comes, but for a line
        // that it didn't finish.
        sessions.add("s.acp.jsonl", format!("{PROMPT}\n{SAID}"));
        assert_eq!(end(run), [acp(PROMPT)]);
    }

    // spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
    #[test]
    fn a_session_from_before_the_run_gives_only_what_the_run_added() {
        let sessions = Sessions::new("resumed");
        sessions.add("s.acp.jsonl", format!("{PROMPT}\n{ANSWER}\n"));
        sessions.add("other.acp.jsonl", format!("{PROMPT}\n"));
        let run = sessions.run();
        sessions.add("s.acp.jsonl", format!("{SAID}\n"));
        // A file with another ending holds the harness's own format.
        sessions.add("s.jsonl", format!("{PROMPT}\n"));
        assert_eq!(end(run), [acp(SAID)]);
    }

    /// Has another run write `text` in the session `name`. The kernel tells of
    /// nothing that another machine does on a share, so what it told
    /// `follower` of that is dropped.
    fn another_run_adds(sessions: &Sessions, follower: &mut Follower, name: &str, text: &str) {
        sessions.add(name, format!("{text}\n"));
        follower.watch.changes().unwrap();
    }

    // spec(ap trace under Claude Code): When you resume a session in an interactive Claude Code run, the run's transcript holds only the turns that the run added, even when another run started the session after this run started.
    #[test]
    fn a_session_that_another_run_started_gives_only_what_the_run_added() {
        const NAME: &str = "6fcfb75c-1296-44b4-819a-93aed013361c.acp.jsonl";
        // The file isn't there before the run, is empty, or holds a turn.
        for before in [None, Some(String::new()), Some(format!("{PROMPT}\n"))] {
            let sessions = Sessions::new("taken-over");
            if let Some(text) = &before {
                sessions.add(NAME, text);
            }
            let mut follower = Follower::before_run(&sessions.0, SessionFormat::Claude).unwrap();
            another_run_adds(&sessions, &mut follower, NAME, PROMPT);
            // The harness reads it to list it, and the other run goes on.
            let read = || fs::read(sessions.0.join(NAME)).unwrap();
            read();
            let changes = closed(&mut follower, &[NAME]);
            assert_eq!(sent_of(&mut follower, changes), [], "{before:?}");
            another_run_adds(&sessions, &mut follower, NAME, ANSWER);
            // The harness reads it to resume it, and writes there.
            read();
            let changes = closed(&mut follower, &[NAME]);
            assert_eq!(sent_of(&mut follower, changes), [], "{before:?}");
            sessions.add(NAME, format!("{SAID}\n"));
            assert_eq!(sent(&mut follower), [acp(SAID)], "{before:?}");
            // It reads what it wrote, and writes more before the guest looks.
            read();
            sessions.add(NAME, format!("{ANSWER}\n"));
            read();
            assert_eq!(sent(&mut follower), [acp(ANSWER)], "{before:?}");
        }
    }

    // spec(ap trace under Claude Code): Where `ap` can't tell which turns the run added, the transcript can leave out some of them, and `ap trace` says so on standard error.
    // spec(ap trace under Codex): Where `ap` can't tell which turns the run added, the transcript can leave out some of them, and `ap trace` says so on standard error.
    #[test]
    fn what_the_run_wrote_before_the_guest_looked_is_left_out() {
        let claude = "6fcfb75c-1296-44b4-819a-93aed013361c.acp.jsonl";
        let codex = format!("2026/12/22/{OTHER}");
        for (format, name) in [
            (SessionFormat::Claude, claude),
            (SessionFormat::Codex, &codex),
        ] {
            // The harness writes before the guest looks at all, or just after
            // the kernel told the guest that the harness had read the file.
            for told in [false, true] {
                let (sessions, _home) = Sessions::of_codex("wrote-first");
                fs::create_dir_all(sessions.0.join("2026/12/22")).unwrap();
                let mut follower = Follower::before_run(&sessions.0, format).unwrap();
                another_run_adds(&sessions, &mut follower, name, PROMPT);
                fs::read(sessions.0.join(name)).unwrap();
                let file = name.rsplit('/').next().unwrap();
                let changes = told.then(|| closed(&mut follower, &[file]));
                sessions.add(name, format!("{SAID}\n"));
                if let Some(changes) = changes {
                    assert_eq!(sent_of(&mut follower, changes), [], "{name}");
                }
                assert_eq!(sent(&mut follower), [ToHost::LeftOut], "{name}, {told}");
                // The harness writes on before the guest acts on what the
                // kernel tells of the guest's own read.
                let changes = closed(&mut follower, &[file]);
                sessions.add(name, format!("{ANSWER}\n"));
                assert_eq!(sent_of(&mut follower, changes), [], "{name}, {told}");
                assert_eq!(sent(&mut follower), [acp(ANSWER)], "{name}, {told}");
            }
        }
    }

    /// What [`Sessions::of_codex`] makes for the test `test`, what follows a run
    /// whose command line resumes a session of `format` there, and the path of
    /// that session's file.
    fn resumed(test: &str, format: SessionFormat) -> ((Sessions, Sessions), Follower, String) {
        let (sessions, home) = Sessions::of_codex(test);
        fs::create_dir_all(sessions.0.join("2026/12/22")).unwrap();
        let (name, command) = match format {
            SessionFormat::Codex => (format!("2026/12/22/{OTHER}"), "resume"),
            _ => (SESSION.to_owned(), "--resume"),
        };
        sessions.add(&name, format!("{PROMPT}\n"));
        let mut follower = Follower::before_run(&sessions.0, format).unwrap();
        let id = match format {
            SessionFormat::Codex => &OTHER["rollout-2026-12-22T11-42-46-".len()..][..36],
            _ => &SESSION[..36],
        };
        follower.resumes(&[command, id].map(|argument| argument.as_bytes().to_vec()));
        ((sessions, home), follower, name)
    }

    // spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
    #[test]
    fn what_a_resumed_run_writes_before_the_guest_looks_is_read() {
        for format in [SessionFormat::Claude, SessionFormat::Codex] {
            let ((sessions, _home), mut follower, name) = resumed("resumes", format);
            // The harness reads the session, and adds to it before the guest
            // acts on that.
            fs::read(sessions.0.join(&name)).unwrap();
            let changes = closed(&mut follower, &[name.rsplit('/').next().unwrap()]);
            sessions.add(&name, format!("{SAID}\n"));
            assert_eq!(sent_of(&mut follower, changes), [], "{name}");
            assert_eq!(sent(&mut follower), [acp(SAID)], "{name}");
        }
    }

    // spec(ap trace under Claude Code): Until a run of `ap run --resume` adds its first turn, turns that another run adds to the session can be in the transcript too.
    // spec(ap trace under Codex): Until a run of `ap run --resume` adds its first turn, turns that another run adds to the session can be in the transcript too.
    #[test]
    fn what_another_run_adds_to_a_resumed_session_first_is_read_too() {
        for format in [SessionFormat::Claude, SessionFormat::Codex] {
            let ((sessions, _home), mut follower, name) = resumed("resumes-late", format);
            another_run_adds(&sessions, &mut follower, &name, SAID);
            fs::read(sessions.0.join(&name)).unwrap();
            let changes = closed(&mut follower, &[name.rsplit('/').next().unwrap()]);
            assert_eq!(sent_of(&mut follower, changes), [], "{name}");
            sessions.add(&name, format!("{ANSWER}\n"));
            assert_eq!(sent(&mut follower), [acp(SAID), acp(ANSWER)], "{name}");
        }
    }

    #[test]
    fn a_first_turn_that_comes_as_the_guest_looks_is_read() {
        let sessions = Sessions::new("made-empty");
        let mut follower = Follower::before_run(&sessions.0, SessionFormat::PassThrough).unwrap();
        sessions.add("s.acp.jsonl", "");
        assert_eq!(sent(&mut follower), []);
        // The kernel tells the guest of its own read, and the harness writes
        // before the guest acts on that.
        let changes = closed(&mut follower, &["s.acp.jsonl"]);
        sessions.add("s.acp.jsonl", format!("{PROMPT}\n"));
        assert_eq!(sent_of(&mut follower, changes), []);
        assert_eq!(sent(&mut follower), [acp(PROMPT)]);
    }

    #[test]
    fn what_comes_as_the_guest_looks_at_a_file_that_shrank_is_read() {
        // The harness cuts the file short, or puts a shorter one in its place.
        for replaced in [false, true] {
            let sessions = Sessions::new("shrinks-as-it-looks");
            sessions.add("s.acp.jsonl", format!("{PROMPT}\n{SAID}\n"));
            let mut follower =
                Follower::before_run(&sessions.0, SessionFormat::PassThrough).unwrap();
            let path = sessions.0.join("s.acp.jsonl");
            if replaced {
                sessions.add("new", format!("{PROMPT}\n"));
                fs::rename(sessions.0.join("new"), path).unwrap();
            } else {
                let file = fs::File::options().write(true).open(path).unwrap();
                file.set_len(PROMPT.len() as u64 + 1).unwrap();
            }
            assert_eq!(sent(&mut follower), [ToHost::LeftOut], "{replaced}");
            // The harness writes on before the guest acts on what the kernel
            // tells of the guest's own read.
            let changes = closed(&mut follower, &["s.acp.jsonl"]);
            sessions.add("s.acp.jsonl", format!("{ANSWER}\n"));
            assert_eq!(sent_of(&mut follower, changes), [], "{replaced}");
            assert_eq!(sent(&mut follower), [acp(ANSWER)], "{replaced}");
        }
    }

    // spec(ap trace under Claude Code): When the host is too busy for `ap` to look between the harness's read of the session and its first write there, the transcript can also hold turns that another run added.
    // spec(ap trace under Codex): When the host is too busy for `ap` to look between the harness's read of the session and its first write there, the transcript can also hold turns that another run added.
    #[test]
    fn a_session_that_the_guest_looks_at_late_keeps_each_turn_of_the_run() {
        for format in [SessionFormat::Claude, SessionFormat::Codex] {
            let (sessions, _home) = Sessions::of_codex("looks-late");
            let name = match format {
                SessionFormat::Codex => &format!("2026/12/22/{OTHER}"),
                _ => "6fcfb75c-1296-44b4-819a-93aed013361c.acp.jsonl",
            };
            fs::create_dir_all(sessions.0.join("2026/12/22")).unwrap();
            sessions.add(name, format!("{PROMPT}\n"));
            let mut follower = Follower::before_run(&sessions.0, format).unwrap();
            another_run_adds(&sessions, &mut follower, name, SAID);
            fs::read(sessions.0.join(name)).unwrap();
            sessions.add(name, format!("{ANSWER}\n"));
            let changes = closed(&mut follower, &[name.rsplit('/').next().unwrap()]);
            assert_eq!(sent_of(&mut follower, changes), [acp(SAID), acp(ANSWER)]);
        }
    }

    #[test]
    fn when_the_kernel_lost_changes_only_the_run_s_files_are_read_on() {
        const OTHERS: &str = "6fcfb75c-1296-44b4-819a-93aed013361c.acp.jsonl";
        let sessions = Sessions::new("lost");
        sessions.add(OTHERS, format!("{PROMPT}\n"));
        let mut follower = Follower::before_run(&sessions.0, SessionFormat::PassThrough).unwrap();
        sessions.add("s.acp.jsonl", format!("{PROMPT}\n"));
        assert_eq!(sent(&mut follower), [acp(PROMPT)]);
        for name in [OTHERS, "s.acp.jsonl"] {
            another_run_adds(&sessions, &mut follower, name, ANSWER);
        }
        let changes = Changes {
            names: BTreeMap::new(),
            lost: true,
        };
        assert_eq!(
            sent_of(&mut follower, changes),
            [ToHost::LeftOut, acp(ANSWER)]
        );
    }

    #[test]
    fn what_the_guest_reads_does_not_wake_it_without_end() {
        let sessions = Sessions::new("settles");
        let mut follower = Follower::before_run(&sessions.0, SessionFormat::PassThrough).unwrap();
        sessions.add("s.acp.jsonl", format!("{PROMPT}\n"));
        assert_eq!(sent(&mut follower), [acp(PROMPT)]);
        settles(&mut follower, &sessions, &["s.acp.jsonl"]);
    }

    #[test]
    fn what_no_transcript_holds_is_left_out_and_said_once() {
        let request =
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}"#;
        let long = "x".repeat(MAX_ACP + 1);
        for unknown in ["", "{}", "\x1b[2J", request, &long] {
            let sessions = Sessions::new("unknown");
            let run = sessions.run();
            sessions.add(
                "s.acp.jsonl",
                format!("{PROMPT}\n{unknown}\n{unknown}\n{ANSWER}\n"),
            );
            let expected = [acp(PROMPT), ToHost::LeftOut, acp(ANSWER)];
            assert!(end(run) == expected, "{unknown:.80}");
        }
        // The longest message still comes whole.
        let padding = " ".repeat(MAX_ACP - ANSWER.len());
        let sessions = Sessions::new("longest");
        let run = sessions.run();
        sessions.add("s.acp.jsonl", format!("{ANSWER}{padding}\n"));
        assert!(end(run) == [acp(&format!("{ANSWER}{padding}"))]);
    }

    #[test]
    fn a_file_that_shrinks_is_read_on_from_its_end() {
        let sessions = Sessions::new("shrunk");
        sessions.add("s.acp.jsonl", format!("{PROMPT}\n{SAID}\n"));
        let run = sessions.run();
        (fs::File::options().write(true))
            .open(sessions.0.join("s.acp.jsonl"))
            .and_then(|file| file.set_len(PROMPT.len() as u64 + 1))
            .unwrap();
        assert_eq!(run.1.recv().unwrap(), ToHost::LeftOut);
        sessions.add("s.acp.jsonl", format!("{ANSWER}\n"));
        assert_eq!(end(run), [acp(ANSWER)]);
    }

    #[test]
    fn a_run_s_files_are_read_no_further_than_the_most() {
        let part = PART as u64;
        // One has no end that could be reached, and takes no space.
        let sessions = Sessions::new("endless");
        let run = sessions.run_reading(4 * part);
        sessions.add("s.acp.jsonl", format!("{PROMPT}\n"));
        assert_eq!(run.1.recv().unwrap(), acp(PROMPT));
        (fs::File::options().write(true))
            .open(sessions.0.join("s.acp.jsonl"))
            .and_then(|file| file.set_len(1 << 40))
            .unwrap();
        assert_eq!(end(run), [ToHost::LeftOut]);

        // Each file counts, however little it holds.
        let sessions = Sessions::new("many");
        let run = sessions.run_reading(4 * part);
        for file in 0..10 {
            sessions.add(&format!("{file}.acp.jsonl"), format!("{PROMPT}\n"));
        }
        let read = [acp(PROMPT), acp(PROMPT), acp(PROMPT), ToHost::LeftOut];
        assert_eq!(end(run), read);
    }

    #[test]
    fn the_directory_is_the_one_that_was_there_before_the_run() {
        let above = Sessions::new("swapped");
        let sessions = Sessions(above.0.join("sessions"));
        let other = Sessions(above.0.join("other"));
        fs::create_dir(&sessions.0).unwrap();
        fs::create_dir(&other.0).unwrap();
        other.add("s.acp.jsonl", format!("{PROMPT}\n"));
        let run = sessions.run();
        let moved = Sessions(above.0.join("moved"));
        fs::rename(&sessions.0, &moved.0).unwrap();
        symlink(&other.0, &sessions.0).unwrap();
        moved.add("s.acp.jsonl", format!("{SAID}\n"));
        assert_eq!(end(run), [acp(SAID)]);
    }

    #[test]
    fn a_file_in_place_of_a_link_is_read_from_its_start() {
        let sessions = Sessions::new("linked");
        symlink("elsewhere", sessions.0.join("s.acp.jsonl")).unwrap();
        let run = sessions.run();
        sessions.add("made", format!("{PROMPT}\n"));
        fs::rename(sessions.0.join("made"), sessions.0.join("s.acp.jsonl")).unwrap();
        assert_eq!(end(run), [acp(PROMPT)]);
    }

    #[test]
    fn only_a_regular_file_is_read() {
        let sessions = Sessions::new("odd");
        let run = sessions.run();
        sessions.add("plain", format!("{PROMPT}\n"));
        symlink("plain", sessions.0.join("made")).unwrap();
        // Moving it there is what the watch tells of.
        fs::rename(sessions.0.join("made"), sessions.0.join("s.acp.jsonl")).unwrap();
        fs::create_dir(sessions.0.join("directory")).unwrap();
        fs::rename(sessions.0.join("directory"), sessions.0.join("d.acp.jsonl")).unwrap();
        assert_eq!(end(run), []);
    }

    /// A name that Codex gives a session file.
    const ROLLOUT: &str =
        "rollout-2026-12-22T11-42-46-01a29d8f-a657-7a42-bf1e-b1ed5ff646c5.acp.jsonl";

    /// What `follower` sends of the changes that wait.
    fn sent(follower: &mut Follower) -> Vec<ToHost> {
        let changes = follower.watch.changes().unwrap();
        sent_of(follower, changes)
    }

    /// What the kernel tells of, up to the close of what is at each of `names`
    /// after it was only read. That can come late, because a program that
    /// another test starts holds what this process has open until it execs.
    fn closed(follower: &mut Follower, names: &[&str]) -> Changes {
        let mut all = follower.watch.changes().unwrap();
        for name in names {
            while !(all.names.iter()).any(|((_, of), seen)| of == name && seen & READ != 0) {
                let more = readable_within(follower.watch.as_fd(), 60_000).unwrap();
                assert!(more, "the kernel tells of no close of {name}");
                let next = follower.watch.changes().unwrap();
                for (change, seen) in next.names {
                    *all.names.entry(change).or_default() |= seen;
                }
                all.lost |= next.lost;
            }
        }
        all
    }

    /// Checks that the guest opens nothing there when the kernel tells of the
    /// closes at `names`. Each open ends in a close, so it would wake the guest
    /// again without end. The kernel tells of an open at once.
    fn settles(follower: &mut Follower, sessions: &Sessions, names: &[&str]) {
        let changes = closed(follower, names);
        let mut opens = Watch::new().unwrap();
        for directory in follower.watched.values() {
            (opens.add(&sessions.0.join(directory), libc::IN_OPEN)).unwrap();
        }
        assert_eq!(sent_of(follower, changes), []);
        assert!(opens.changes().unwrap().names.is_empty());
    }

    /// What `follower` sends of `changes`.
    fn sent_of(follower: &mut Follower, changes: Changes) -> Vec<ToHost> {
        let mut sent = Vec::new();
        let send = |message| {
            sent.push(message);
            true
        };
        let read = follower.read(changes, &mut Taker { send, said: false });
        assert!(read.is_ok());
        sent
    }

    #[test]
    fn a_session_in_a_new_directory_is_read_whenever_the_guest_looks() {
        // The guest looks once everything is there, and then after each step.
        for each in [false, true] {
            let (sessions, _home) = Sessions::of_codex("days");
            let mut follower = Follower::before_run(&sessions.0, SessionFormat::Codex).unwrap();
            let mut got = Vec::new();
            let mut look = |follower: &mut Follower, last: bool| {
                if each || last {
                    got.extend(sent(follower));
                }
            };
            for directory in ["2026", "2026/12", "2026/12/22"] {
                fs::create_dir(sessions.0.join(directory)).unwrap();
                look(&mut follower, false);
            }
            // A file above a day's directory is no session.
            sessions.add(&format!("2026/{ROLLOUT}"), format!("{SAID}\n"));
            sessions.add(&format!("2026/12/22/{ROLLOUT}"), format!("{PROMPT}\n"));
            look(&mut follower, false);
            sessions.add(&format!("2026/12/22/{ROLLOUT}"), format!("{ANSWER}\n"));
            look(&mut follower, true);
            assert_eq!(got, [acp(PROMPT), acp(ANSWER)], "{each}");
        }
    }

    #[test]
    fn a_session_is_read_before_a_new_one_that_holds_copies_of_it() {
        let sessions = Sessions::new("forked");
        let mut follower = Follower::before_run(&sessions.0, SessionFormat::Claude).unwrap();
        let forked = "ffffffff-0000-4000-8000-000000000000.jsonl";
        sessions.add(forked, format!("{ASKED}\n"));
        assert_eq!(sent(&mut follower).len(), 1);
        // The guest looks again once the fork is there too, whose name comes
        // first.
        sessions.add(forked, format!("{DONE}\n"));
        let fork = "00000000-0000-4000-8000-000000000000.jsonl";
        sessions.add(fork, format!("{ASKED}\n{DONE}\n"));
        let got = sent(&mut follower);
        assert!(matches!(&got[..], [ToHost::Acp(_)]), "{got:?}");
        assert!(follower.files[Path::new(fork)].written);
    }

    // The entries have no time, as if each were newer than the run's start.
    #[test]
    fn a_fork_of_a_session_that_another_run_adds_to_gives_only_what_the_run_added() {
        const NAME: &str = "ffffffff-0000-4000-8000-000000000000.jsonl";
        let sessions = Sessions::new("forked-other");
        sessions.add(NAME, "");
        sessions.date(NAME, SystemTime::now() - DAY);
        let mut follower = Follower::before_run(&sessions.0, SessionFormat::Claude).unwrap();
        assert!(follower.older.is_empty(), "its time says that it is older");
        another_run_adds(&sessions, &mut follower, NAME, ASKED);
        fs::read(sessions.0.join(NAME)).unwrap();
        let changes = closed(&mut follower, &[NAME]);
        assert_eq!(sent_of(&mut follower, changes), []);
        let read = |follower: &Follower| follower.older[Path::new(NAME)].0.read;
        assert_eq!(read(&follower), 0, "the run made no session yet");
        let fork = "00000000-0000-4000-8000-000000000000.jsonl";
        let new = ASKED.replace("a0000000", "b0000000").replace("Go.", "On.");
        sessions.add(fork, format!("{ASKED}\n{new}\n"));
        let got = sent(&mut follower);
        let [ToHost::Acp(asked)] = &got[..] else {
            panic!("{got:?}");
        };
        assert!(str::from_utf8(asked).unwrap().contains("On."), "{got:?}");
        assert_eq!(read(&follower), ASKED.len() as u64 + 1);
    }

    // The kernel tells the guest of its own reads too.
    #[test]
    fn an_older_session_is_read_once_and_only_up_to_what_the_run_adds() {
        const NAME: &str = "ffffffff-0000-4000-8000-000000000000.jsonl";
        for shrinks in [true, false] {
            let sessions = Sessions::new("forked-once");
            sessions.add(NAME, format!("{ASKED}\n{DONE}\n"));
            sessions.date(NAME, SystemTime::now() + DAY);
            let mut follower = Follower::before_run(&sessions.0, SessionFormat::Claude).unwrap();
            if shrinks {
                (fs::File::options().write(true))
                    .open(sessions.0.join(NAME))
                    .and_then(|file| file.set_len(ASKED.len() as u64 + 1))
                    .unwrap();
                assert_eq!(sent(&mut follower), [ToHost::LeftOut]);
            } else {
                follower.older_left = 1;
            }
            // The guest looks once both are there.
            let new = ASKED.replace("a0000000", "b0000000");
            sessions.add(NAME, format!("{new}\n"));
            let fork = "00000000-0000-4000-8000-000000000000.jsonl";
            sessions.add(fork, "{\"type\":\"mode\"}\n");
            let got = sent(&mut follower);
            assert!(matches!(&got[..], [ToHost::Acp(_)]), "{shrinks}: {got:?}");
            assert!(follower.older[Path::new(NAME)].0.read > 0, "{shrinks}");
            settles(&mut follower, &sessions, &[NAME]);
        }
    }

    #[test]
    fn a_first_line_that_comes_in_parts_says_whose_session_it_is() {
        let (sessions, _home) = Sessions::of_codex("parts");
        let mut follower = Follower::before_run(&sessions.0, SessionFormat::Codex).unwrap();
        fs::create_dir_all(sessions.0.join("2026/12/22")).unwrap();
        let name = ROLLOUT.replace(".acp", "");
        let message = r#"{"type":"UserMessage","content":[{"type":"text","text":"Go"}]}"#;
        let asked = format!(
            r#"{{"type":"event_msg","payload":{{"type":"item_completed","item":{message}}}}}"#
        );
        let mut got = Vec::new();
        // The guest looks after each part.
        for part in [
            r#"{"type":"session"#,
            r#"_meta","payl"#,
            "oad\":{}}\n",
            &asked,
            "\n",
        ] {
            sessions.add(&format!("2026/12/22/{name}"), part);
            got.extend(sent(&mut follower));
        }
        assert!(matches!(&got[..], [ToHost::Acp(_)]), "{got:?}");
    }

    #[test]
    fn a_link_to_a_directory_is_left_out() {
        let (sessions, _home) = Sessions::of_codex("linked-day");
        let mut follower = Follower::before_run(&sessions.0, SessionFormat::Codex).unwrap();
        let other = Sessions::new("linked-day-other");
        fs::create_dir_all(other.0.join("12/22")).unwrap();
        other.add(&format!("12/22/{ROLLOUT}"), format!("{PROMPT}\n"));
        symlink(&other.0, sessions.0.join("2026")).unwrap();
        assert_eq!(sent(&mut follower), [ToHost::LeftOut]);
    }

    /// A name that Claude Code gives a session file, but for its ending.
    const SESSION: &str = "6fcfb75c-1296-44b4-819a-93aed013361c.acp.jsonl";

    #[test]
    fn a_moved_session_is_read_on_whenever_the_guest_looks() {
        // The guest looks once everything has moved, and then after each step.
        for each in [false, true] {
            let above = Sessions::new("moves");
            for folder in ["a", "b", "c"] {
                fs::create_dir(above.0.join(folder)).unwrap();
            }
            let home = above.0.join("a");
            let mut follower = Follower::before_run(&home, SessionFormat::Claude).unwrap();
            let mut got = Vec::new();
            above.add(&format!("a/{SESSION}"), format!("{PROMPT}\n"));
            let mut at = "a";
            for to in ["b", "c", "b", "a", "c"] {
                if each {
                    got.extend(sent(&mut follower));
                }
                let place = |folder| above.0.join(folder).join(SESSION);
                fs::rename(place(at), place(to)).unwrap();
                above.add(&format!("{to}/{SESSION}"), format!("{SAID}\n"));
                at = to;
            }
            above.add(&format!("{at}/{SESSION}"), format!("{ANSWER}\n"));
            got.extend(sent(&mut follower));
            let said = [SAID; 5].map(acp);
            assert_eq!(got[0], acp(PROMPT), "{each}");
            assert_eq!(got[1..6], said, "{each}");
            assert_eq!(got[6..], [acp(ANSWER)], "{each}");
        }
    }

    #[test]
    fn a_folder_made_again_is_watched_again() {
        let above = Sessions::new("remade");
        let (home, other) = (above.0.join("a"), above.0.join("b"));
        let mut follower = Follower::before_run(&home, SessionFormat::Claude).unwrap();
        above.add(&format!("a/{SESSION}"), format!("{PROMPT}\n"));
        assert_eq!(sent(&mut follower), [acp(PROMPT)]);
        for time in 0..2 {
            fs::create_dir(&other).unwrap();
            fs::rename(home.join(SESSION), other.join(SESSION)).unwrap();
            assert_eq!(sent(&mut follower), [], "{time}");
            // The guest has looked, so only a watch there tells of this.
            above.add(&format!("b/{SESSION}"), format!("{SAID}\n"));
            assert_eq!(sent(&mut follower), [acp(SAID)], "{time}");
            fs::rename(other.join(SESSION), home.join(SESSION)).unwrap();
            fs::remove_dir(&other).unwrap();
            assert_eq!(sent(&mut follower), [], "{time}");
        }
    }

    #[test]
    fn what_a_moved_session_makes_the_guest_look_at_counts_as_read() {
        // Directories that hold nothing, and then one with other sessions.
        for (directories, sessions) in [(100, 0), (0, 10)] {
            let above = Sessions::new("flood");
            let home = above.0.join("a");
            for directory in 0..directories {
                fs::create_dir(above.0.join(directory.to_string())).unwrap();
            }
            fs::create_dir(above.0.join("b")).unwrap();
            for session in 0..sessions {
                above.add(&format!("b/{session}.acp.jsonl"), "");
            }
            let mut follower = Follower::before_run(&home, SessionFormat::Claude).unwrap();
            follower.left = 4 * PART as u64;
            above.add(&format!("a/{SESSION}"), format!("{PROMPT}\n"));
            assert_eq!(sent(&mut follower), [acp(PROMPT)]);
            // With no other session, it goes where no folder is.
            let to = if sessions > 0 { "b" } else { "b/deeper" };
            fs::create_dir_all(above.0.join(to)).unwrap();
            fs::rename(home.join(SESSION), above.0.join(to).join(SESSION)).unwrap();
            let mut got = Vec::new();
            let send = |message| {
                got.push(message);
                true
            };
            let changes = follower.watch.changes().unwrap();
            let read = follower.read(changes, &mut Taker { send, said: false });
            assert!(read.is_err(), "{sessions}");
            assert_eq!(got, [ToHost::LeftOut], "{sessions}");
        }
    }

    // A resumed session goes on in the folder where it started, and one that
    // the run starts, such as after `/clear`, is in the working directory's.
    #[test]
    fn a_session_resumed_in_a_folder_beside_is_read_on_with_a_new_one() {
        const NEW: &str = "7fcfb75c-1296-44b4-819a-93aed013361c.acp.jsonl";
        let above = Sessions::new("beside");
        let (home, former) = (Sessions(above.0.join("b")), Sessions(above.0.join("a")));
        fs::create_dir(&former.0).unwrap();
        former.add(SESSION, format!("{PROMPT}\n"));
        let mut follower = Follower::before_run(&home.0, SessionFormat::Claude).unwrap();
        // One that can't be watched leaves the rest as it was.
        assert!(follower.also_beside(OsStr::new("gone")).is_err());
        follower.also_beside(OsStr::new("a")).unwrap();
        former.add(SESSION, format!("{SAID}\n"));
        assert_eq!(sent(&mut follower), [acp(SAID)]);
        home.add(NEW, format!("{ANSWER}\n"));
        assert_eq!(sent(&mut follower), [acp(ANSWER)]);
        former.add(SESSION, format!("{SAID}\n"));
        assert_eq!(sent(&mut follower), [acp(SAID)]);
    }

    // The run resumes a session that another run adds to, and moves it before it
    // writes there. The guest looks before the move, or only after.
    #[test]
    fn a_resumed_session_that_moves_gives_only_what_the_run_added() {
        for looks in [true, false] {
            let above = Sessions::new("moves-resumed");
            let (home, other) = (Sessions(above.0.join("a")), above.0.join("b"));
            for folder in [&home.0, &other] {
                fs::create_dir(folder).unwrap();
            }
            home.add(SESSION, format!("{PROMPT}\n"));
            let mut follower = Follower::before_run(&home.0, SessionFormat::Claude).unwrap();
            if looks {
                another_run_adds(&home, &mut follower, SESSION, SAID);
                fs::read(home.0.join(SESSION)).unwrap();
                let changes = closed(&mut follower, &[SESSION]);
                assert_eq!(sent_of(&mut follower, changes), []);
            }
            fs::rename(home.0.join(SESSION), other.join(SESSION)).unwrap();
            above.add(&format!("b/{SESSION}"), format!("{ANSWER}\n"));
            assert_eq!(sent(&mut follower), [acp(ANSWER)], "{looks}");
            settles(&mut follower, &home, &[SESSION]);
        }
    }

    #[test]
    fn a_new_session_that_moves_as_the_guest_looks_is_read() {
        // The other folder is watched already, or not yet.
        for watched in [false, true] {
            const OTHER: &str = "7fcfb75c-1296-44b4-819a-93aed013361c.acp.jsonl";
            let above = Sessions::new("moves-new");
            fs::create_dir(above.0.join("b")).unwrap();
            let home = above.0.join("a");
            let mut follower = Follower::before_run(&home, SessionFormat::Claude).unwrap();
            if watched {
                above.add(&format!("a/{OTHER}"), "");
                fs::rename(home.join(OTHER), above.0.join("b").join(OTHER)).unwrap();
                assert_eq!(sent(&mut follower), []);
            }
            above.add(&format!("a/{SESSION}"), format!("{PROMPT}\n"));
            let changes = follower.watch.changes().unwrap();
            // It moves before the guest acts on what the kernel told.
            fs::rename(home.join(SESSION), above.0.join("b").join(SESSION)).unwrap();
            assert_eq!(sent_of(&mut follower, changes), [], "{watched}");
            above.add(&format!("b/{SESSION}"), format!("{ANSWER}\n"));
            let expected = [acp(PROMPT), acp(ANSWER)];
            assert_eq!(sent(&mut follower), expected, "{watched}");
        }
    }

    // spec(ap trace under Claude Code): Where `ap` can't tell which turns the run added, the transcript can leave out some of them, and `ap trace` says so on standard error.
    #[test]
    fn another_run_s_session_that_moves_before_the_guest_looks_is_left_out() {
        // It goes to a folder that isn't watched, and then back.
        for back in [false, true] {
            let above = Sessions::new("moves-other");
            let (home, other) = (Sessions(above.0.join("a")), above.0.join("b"));
            fs::create_dir(&other).unwrap();
            let mut follower = Follower::before_run(&home.0, SessionFormat::Claude).unwrap();
            let (mut from, mut to) = (home.0.join(SESSION), other.join(SESSION));
            if back {
                home.add(SESSION, "");
                fs::rename(&from, &to).unwrap();
                assert_eq!(sent(&mut follower), []);
                fs::remove_file(&to).unwrap();
                follower.files.clear();
                mem::swap(&mut from, &mut to);
            }
            fs::write(&from, format!("{PROMPT}\n")).unwrap();
            follower.watch.changes().unwrap();
            fs::rename(&from, &to).unwrap();
            let add = |text: &str| {
                (fs::File::options().append(true).open(&to))
                    .and_then(|mut file| file.write_all(text.as_bytes()))
                    .unwrap();
            };
            add(&format!("{SAID}\n"));
            assert_eq!(sent(&mut follower), [ToHost::LeftOut], "{back}");
            add(&format!("{ANSWER}\n"));
            assert_eq!(sent(&mut follower), [acp(ANSWER)], "{back}");
        }
    }

    #[test]
    fn a_moved_session_is_looked_for_where_the_folders_were_before_the_run() {
        let above = Sessions::new("moves-elsewhere");
        for folder in ["a", "b", "elsewhere"] {
            fs::create_dir(above.0.join(folder)).unwrap();
        }
        let home = above.0.join("a");
        let mut follower = Follower::before_run(&home, SessionFormat::Claude).unwrap();
        above.add(&format!("a/{SESSION}"), format!("{PROMPT}\n"));
        let elsewhere = above.0.join("elsewhere/a");
        fs::rename(&home, &elsewhere).unwrap();
        fs::rename(elsewhere.join(SESSION), above.0.join("b").join(SESSION)).unwrap();
        above.add(&format!("b/{SESSION}"), format!("{ANSWER}\n"));
        assert_eq!(sent(&mut follower), [acp(PROMPT), acp(ANSWER)]);
    }

    // The entries have no time, as if each were newer than the run's start.
    #[test]
    fn a_fork_of_a_resumed_session_that_moved_gives_only_what_the_run_added() {
        const NAME: &str = "ffffffff-0000-4000-8000-000000000000.jsonl";
        const FORK: &str = "00000000-0000-4000-8000-000000000000.jsonl";
        let above = Sessions::new("moves-forked");
        let home = above.0.join("a");
        for folder in ["a", "b"] {
            fs::create_dir(above.0.join(folder)).unwrap();
        }
        above.add(&format!("a/{NAME}"), format!("{ASKED}\n{DONE}\n"));
        above.date(&format!("a/{NAME}"), SystemTime::now() + DAY);
        let mut follower = Follower::before_run(&home, SessionFormat::Claude).unwrap();
        fs::rename(home.join(NAME), above.0.join("b").join(NAME)).unwrap();
        assert_eq!(sent(&mut follower), []);
        let new = ASKED.replace("a0000000", "b0000000").replace("Go.", "On.");
        above.add(&format!("b/{FORK}"), format!("{ASKED}\n{DONE}\n{new}\n"));
        let got = sent(&mut follower);
        let [ToHost::Acp(asked)] = &got[..] else {
            panic!("{got:?}");
        };
        assert!(str::from_utf8(asked).unwrap().contains("On."), "{got:?}");
    }

    #[test]
    fn a_session_that_went_where_no_folder_is_is_left_out() {
        let above = Sessions::new("gone");
        let home = above.0.join("a");
        fs::create_dir_all(above.0.join("b/deeper")).unwrap();
        let mut follower = Follower::before_run(&home, SessionFormat::Claude).unwrap();
        above.add(&format!("a/{SESSION}"), format!("{PROMPT}\n"));
        assert_eq!(sent(&mut follower), [acp(PROMPT)]);
        fs::rename(home.join(SESSION), above.0.join("b/deeper").join(SESSION)).unwrap();
        let (ended, running) = io::pipe().unwrap();
        let (send, received) = channel();
        follower.follow(ended, move |message| send.send(message).is_ok());
        assert_eq!(end((running, received)), [ToHost::LeftOut]);
    }

    /// The name of the lock that Codex makes for the session in [`ROLLOUT`].
    const LOCK: &str = "thread-writer-locks/01a29d8f-a657-7a42-bf1e-b1ed5ff646c5.lock";
    /// The file that an interactive Codex writes each prompt to, just before
    /// the session's. It writes nothing else beside its sessions then.
    const HISTORY: &str = "history.jsonl";
    /// The session file of another run.
    const OTHER: &str =
        "rollout-2026-12-22T11-42-47-01a29d8f-a657-7a42-bf1e-b1ed5ff646c6.acp.jsonl";

    /// Has another run, which shares the `sessions` of the run that `follower`
    /// is for, make the day's directory, with a session in it. The kernel
    /// tells of nothing that another machine does on a share, so what it told
    /// of that is dropped.
    fn another_run_starts(sessions: &Sessions, follower: &mut Follower) {
        fs::create_dir_all(sessions.0.join("2026/12/22")).unwrap();
        let session = format!("2026/12/22/{OTHER}");
        another_run_adds(sessions, follower, &session, &format!("{PROMPT}\n{SAID}"));
    }

    // spec(ap trace under Codex): Codex keeps a session in a directory for the day.
    // spec(ap trace under Codex): When another run that shares the sessions made that directory after this run started, the session is still in the transcript.
    // spec(ap trace under Codex): The other run's sessions aren't.
    #[test]
    fn a_session_in_a_directory_that_another_run_made_is_followed() {
        // Codex writes a session's file once it is prompted, which can be long
        // after it made the lock. The other run makes the directory before the
        // lock, or between the two. The guest can look at the lock and at the
        // prompt, or only once all of it is there.
        for (before_lock, at_lock, at_prompt) in [
            (true, true, true),
            (false, true, true),
            (false, true, false),
            (true, false, false),
        ] {
            let case = format!("{before_lock}, {at_lock}, {at_prompt}");
            let (sessions, home) = Sessions::of_codex("shared-day");
            let mut follower = Follower::before_run(&sessions.0, SessionFormat::Codex).unwrap();
            if before_lock {
                another_run_starts(&sessions, &mut follower);
            }
            home.add(LOCK, "");
            if at_lock {
                assert_eq!(sent(&mut follower), [], "{case}");
            }
            if !before_lock {
                another_run_starts(&sessions, &mut follower);
            }
            home.add(HISTORY, "x");
            if at_prompt {
                assert_eq!(sent(&mut follower), [], "{case}");
            }
            let session = format!("2026/12/22/{ROLLOUT}");
            sessions.add(&session, format!("{PROMPT}\n"));
            assert_eq!(sent(&mut follower), [acp(PROMPT)], "{case}");
            sessions.add(&session, format!("{ANSWER}\n"));
            assert_eq!(sent(&mut follower), [acp(ANSWER)], "{case}");
        }
    }

    // spec(ap trace under Codex): When you resume a session in an interactive Codex run, the run's transcript holds only the turns that the run added, even when another run started the session after this run started.
    #[test]
    fn a_codex_session_that_another_run_started_gives_only_what_the_run_added() {
        // The day's directory is there before the run, or the other run makes
        // it. Codex lists it, reads the session, and then locks it. The guest
        // can look there before Codex reads, or only after.
        for (before, looks) in [(true, true), (false, true), (false, false)] {
            let case = format!("{before}, {looks}");
            let (sessions, home) = Sessions::of_codex("codex-taken-over");
            if before {
                fs::create_dir_all(sessions.0.join("2026/12/22")).unwrap();
            }
            let mut follower = Follower::before_run(&sessions.0, SessionFormat::Codex).unwrap();
            another_run_starts(&sessions, &mut follower);
            let session = format!("2026/12/22/{OTHER}");
            assert_eq!(fs::read_dir(sessions.0.join("2026")).unwrap().count(), 1);
            let mut told = "2026";
            if looks {
                let changes = closed(&mut follower, &[told]);
                assert_eq!(sent_of(&mut follower, changes), [], "{case}");
                told = OTHER;
            }
            fs::read(sessions.0.join(&session)).unwrap();
            let changes = closed(&mut follower, &[told]);
            assert_eq!(sent_of(&mut follower, changes), [], "{case}");
            let id = str::from_utf8(codex_trace::session_id(OTHER.as_ref()).unwrap()).unwrap();
            home.add(&format!("{}/{id}.lock", codex_trace::LOCKS), "");
            assert_eq!(sent(&mut follower), [], "{case}");
            sessions.add(&session, format!("{ANSWER}\n"));
            assert_eq!(sent(&mut follower), [acp(ANSWER)], "{case}");
            // One that this run starts there comes from its first turn.
            home.add(LOCK, "");
            sessions.add(&format!("2026/12/22/{ROLLOUT}"), format!("{PROMPT}\n"));
            assert_eq!(sent(&mut follower), [acp(PROMPT)], "{case}");
            settles(&mut follower, &sessions, &["2026", "12", "22", ROLLOUT]);
        }
    }

    // spec(ap trace under Codex): Until the run ends, `ap trace` can leave out turns of the run's session there.
    #[test]
    fn a_session_that_another_run_s_directory_got_last_is_read_as_the_run_ends() {
        let (sessions, home) = Sessions::of_codex("shared-end");
        let mut follower = Follower::before_run(&sessions.0, SessionFormat::Codex).unwrap();
        home.add(LOCK, "");
        assert_eq!(sent(&mut follower), []);
        // Nothing that the kernel tells of comes after the lock, as in a
        // headless run.
        fs::create_dir_all(sessions.0.join("2026/12/22")).unwrap();
        for (name, text) in [(ROLLOUT, PROMPT), (OTHER, SAID)] {
            sessions.add(&format!("2026/12/22/{name}"), format!("{text}\n"));
        }
        follower.watch.changes().unwrap();
        assert_eq!(sent(&mut follower), []);
        let (ended, running) = io::pipe().unwrap();
        let (send, received) = channel();
        follower.follow(ended, move |message| send.send(message).is_ok());
        assert_eq!(end((running, received)), [acp(PROMPT)]);
    }

    #[test]
    fn another_run_s_session_in_a_directory_of_this_run_s_stays_out() {
        let (sessions, home) = Sessions::of_codex("own-day");
        let mut follower = Follower::before_run(&sessions.0, SessionFormat::Codex).unwrap();
        // The other run's file is there by the time the guest looks.
        home.add(LOCK, "");
        fs::create_dir_all(sessions.0.join("2026/12/22")).unwrap();
        for (name, text) in [(OTHER, SAID), (ROLLOUT, PROMPT)] {
            sessions.add(&format!("2026/12/22/{name}"), format!("{text}\n"));
        }
        assert_eq!(sent(&mut follower), [acp(PROMPT)]);
    }

    #[test]
    fn what_codex_writes_beside_a_session_that_is_followed_wakes_nothing() {
        let (sessions, home) = Sessions::of_codex("idle");
        let mut follower = Follower::before_run(&sessions.0, SessionFormat::Codex).unwrap();
        another_run_starts(&sessions, &mut follower);
        // Whether the guest wakes for a write to a file beside the sessions.
        let wakes = |follower: &mut Follower| {
            home.add(HISTORY, "x");
            let changes = follower.watch.changes().unwrap();
            let woken = changes.names.keys().any(|(_, name)| name == HISTORY);
            let send = |message| panic!("{message:?}");
            assert!(
                follower
                    .read(changes, &mut Taker { send, said: false })
                    .is_ok()
            );
            woken
        };
        assert!(!wakes(&mut follower), "before a session starts");
        // Codex makes this one first, and it is no session's.
        for lock in ["thread-writer-locks/.coordination.lock", LOCK] {
            home.add(lock, "");
        }
        assert_eq!(sent(&mut follower), []);
        for _ in 0..2 {
            assert!(wakes(&mut follower), "while its file isn't found");
        }
        sessions.add(&format!("2026/12/22/{ROLLOUT}"), format!("{PROMPT}\n"));
        assert_eq!(sent(&mut follower), [acp(PROMPT)]);
        // The watch from before ends with one more change.
        wakes(&mut follower);
        assert!(!wakes(&mut follower), "once it is found");
    }

    /// A Codex that is older than its locks keeps its sessions in a format
    /// that no transcript is read from.
    #[test]
    fn a_session_that_codex_made_no_lock_for_is_left_out() {
        let (sessions, _home) = Sessions::of_codex("no-lock");
        let mut follower = Follower::before_run(&sessions.0, SessionFormat::Codex).unwrap();
        another_run_starts(&sessions, &mut follower);
        let (ended, running) = io::pipe().unwrap();
        let (send, received) = channel();
        follower.follow(ended, move |message| send.send(message).is_ok());
        assert_eq!(end((running, received)), [ToHost::LeftOut]);
    }

    #[test]
    fn the_directory_is_made_through_no_symlink() {
        let sessions = Sessions::new("made");
        symlink("/tmp", sessions.0.join("link")).unwrap();
        sessions.add("file", "");
        for refused in ["link/deeper", "file", "file/deeper"] {
            assert!(make(&sessions.0.join(refused)).is_err(), "{refused}");
        }
        // One that is there already may be reached through one.
        assert!(make(&sessions.0.join("link")).is_ok());
    }
}
