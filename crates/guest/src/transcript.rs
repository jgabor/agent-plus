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
//! Codex keeps its files in a directory for each day, below the one that the
//! host names, so each of those is watched too, and one that the harness makes
//! is watched as soon as it is there.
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
use crate::linux::{Changes, MADE, WRITTEN, Watch, program_has_ended};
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

/// How much each directory counts as that is searched for a file that moved,
/// which the harness's user can also make any number of.
const SEARCHED: u64 = 4 << 10;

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
/// whose lines are messages already.
fn reader(name: &OsStr, format: SessionFormat) -> Option<Box<dyn Reader>> {
    if name.as_bytes().ends_with(PASSED.as_bytes()) {
        return None;
    }
    match format {
        SessionFormat::PassThrough => None,
        SessionFormat::Claude => Some(Box::new(claude_trace::Reader::default())),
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
/// leads from it to one beside it.
pub struct Follower {
    /// Held open, so that its files are read there whatever its path leads to
    /// by then.
    directory: fs::File,
    watch: Watch,
    /// The directories that the watch is on, by the number it gives each.
    watched: BTreeMap<i32, PathBuf>,
    format: SessionFormat,
    /// The session files, by what [`Follower::key`] gives each.
    files: BTreeMap<PathBuf, Followed>,
    /// Next turn ID shared across all followed files so turns never collide.
    next_id: i64,
    /// How much more can be read.
    left: u64,
}

/// A file of the run's.
struct Followed {
    /// Where it was when it was last read.
    path: PathBuf,
    /// How many of its bytes are read.
    read: u64,
    /// The start of a line whose end hasn't come.
    line: Vec<u8>,
    /// Whether that line is longer than any message, so that the rest of it
    /// is passed over.
    too_long: bool,
    /// Whether the run wrote in it.
    written: bool,
    /// What translates its lines, unless they are messages already.
    reader: Option<Box<dyn Reader>>,
}

impl Followed {
    fn new(path: PathBuf, read: u64, format: SessionFormat) -> Followed {
        Followed {
            read,
            line: Vec::new(),
            too_long: false,
            written: false,
            reader: reader(name_of(&path), format),
            path,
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
        // The dot refuses what another run puts there instead, such as a FIFO,
        // whose opening would wait.
        let directory = fs::File::open(directory.join("."))?;
        let mut follower = Follower {
            directory,
            watch: Watch::new()?,
            watched: BTreeMap::new(),
            format,
            files: BTreeMap::new(),
            next_id: 0,
            left: MOST_READ,
        };
        follower.go_on_in(PathBuf::new())?;
        Ok(follower)
    }

    /// Watches the directory at `path`, and follows each session file there
    /// from where it ends now, unless it is followed already.
    fn go_on_in(&mut self, path: PathBuf) -> io::Result<()> {
        for (path, length) in self.look(path)? {
            (self.files.entry(self.key(&path)))
                .or_insert_with(|| Followed::new(path, length, self.format));
        }
        Ok(())
    }

    /// Watches the directory at `path`, and each one below it that can hold a
    /// session file. Returns the session files there, and their lengths.
    fn look(&mut self, path: PathBuf) -> io::Result<BTreeMap<PathBuf, u64>> {
        let mut found = BTreeMap::new();
        let above = path.components().count() < depth(self.format);
        let directory = self.open(&path)?;
        let at = path_of(&directory);
        let number = self.watch.add(&at, if above { MADE } else { WRITTEN })?;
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
                found.insert(below, metadata.len());
            }
        }
        Ok(found)
    }

    /// What the session file at `path` is known by. Claude Code moves one, but
    /// keeps its name, which no other session has.
    fn key(&self, path: &Path) -> PathBuf {
        match self.format {
            SessionFormat::Claude => PathBuf::from(name_of(path)),
            SessionFormat::PassThrough | SessionFormat::Codex => path.to_owned(),
        }
    }

    /// Finds the session file named `name`, which Claude Code moved to a
    /// directory beside the one held open. It goes on there, so that one is
    /// then watched too.
    fn moved(&mut self, name: &OsStr) -> Option<PathBuf> {
        if self.format != SessionFormat::Claude {
            return None;
        }
        let beside = fs::read_dir(path_of(&self.directory).join("..")).ok()?;
        for entry in beside.flatten() {
            self.left = self.left.saturating_sub(SEARCHED);
            if self.left == 0 {
                return None;
            }
            let directory = Path::new("..").join(entry.file_name());
            let path = directory.join(name);
            let found = self.open(&path).and_then(|file| file.metadata());
            if !found.is_ok_and(|metadata| metadata.is_file()) {
                continue;
            }
            // One made again since at the path of one that was watched has
            // another number.
            let opened = self.open(&directory).ok()?;
            let number = self.watch.add(&path_of(&opened), WRITTEN).ok()?;
            if !self.watched.contains_key(&number) {
                let known = self.files.len();
                self.go_on_in(directory).ok()?;
                let more = (self.files.len() - known) as u64;
                self.left = self.left.saturating_sub(more * PART as u64);
            }
            return Some(path);
        }
        None
    }

    /// Opens what is at `path` from the directory held open, through no
    /// symlink.
    fn open(&self, path: &Path) -> io::Result<fs::File> {
        let mut opened = self.directory.try_clone()?;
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
    /// harness exits. A file of the run's that is gone was moved elsewhere,
    /// with the turns that came after.
    fn finish<F: FnMut(ToHost) -> bool>(&mut self, taker: &mut Taker<F>) -> Result<(), Gone> {
        let mut files = mem::take(&mut self.files);
        for file in files.values_mut() {
            if file.written && self.open(&file.path).is_err() {
                taker.left_out()?;
            }
            if let Some(reader) = &mut file.reader {
                taker.take(reader.finish())?;
            }
        }
        // The kernel doesn't tell of a directory that another run made on a
        // share, so nothing the harness writes there is seen.
        if depth(self.format) > 0 && !files.values().any(|file| file.written) {
            let watched: BTreeSet<PathBuf> = self.watched.values().cloned().collect();
            let found = self.look(PathBuf::new()).unwrap_or_default();
            let unseen = |path: &PathBuf| path.parent().is_some_and(|at| !watched.contains(at));
            if found.keys().any(unseen) {
                taker.left_out()?;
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
        let mut paths = BTreeSet::new();
        if lost {
            // A file that the harness made meanwhile isn't known.
            paths.extend(self.files.values().map(|file| file.path.clone()));
            taker.left_out()?;
        }
        for (number, name) in names {
            let Some(directory) = self.watched.get(&number) else {
                continue;
            };
            let path = directory.join(name);
            if self.is_followed(&path) {
                paths.insert(path);
            } else if path.components().count() <= depth(self.format) {
                match self.look(path) {
                    Ok(found) => paths.extend(found.into_keys()),
                    // It is gone again, or it is a file, which holds no
                    // session there.
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) => {}
                    Err(_) => taker.left_out()?,
                }
            }
        }
        for path in paths {
            let key = self.key(&path);
            let file = self.files.entry(key.clone()).or_insert_with(|| {
                self.left = self.left.saturating_sub(PART as u64);
                Followed::new(path, 0, self.format)
            });
            let mut path = file.path.clone();
            let mut opened = self.open(&path);
            if (opened.as_ref()).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                && let Some(moved) = self.moved(name_of(&path))
            {
                opened = self.open(&moved);
                path = moved;
            }
            let Some(file) = self.files.get_mut(&key) else {
                continue;
            };
            file.path = path;
            match opened {
                Ok(opened) => file.read(opened, &mut self.left, &mut self.next_id, taker)?,
                // A `PERMISSIONS` rule denies it to every process here.
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    taker.left_out()?;
                }
                // A file that is gone has no more turns.
                Err(_) => {}
            }
            if self.left == 0 {
                taker.left_out()?;
                return Err(Gone);
            }
        }
        Ok(())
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
            self.written |= count > 0;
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
    use std::io::{PipeWriter, Write};
    use std::os::unix::fs::symlink;
    use std::sync::mpsc::{Receiver, channel};

    const PROMPT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":"Go."}]}}"#;
    const SAID: &str = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Gone."}}}}"#;
    const ANSWER: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#;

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

        /// Adds `text` to the file `name`, in one write.
        fn add(&self, name: &str, text: impl AsRef<[u8]>) {
            (fs::File::options().append(true).create(true))
                .open(self.0.join(name))
                .and_then(|mut file| file.write_all(text.as_ref()))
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
        let mut sent = Vec::new();
        let send = |message| {
            sent.push(message);
            true
        };
        let changes = follower.watch.changes().unwrap();
        let read = follower.read(changes, &mut Taker { send, said: false });
        assert!(read.is_ok());
        sent
    }

    #[test]
    fn a_session_in_a_new_directory_is_read_whenever_the_guest_looks() {
        // The guest looks once everything is there, and then after each step.
        for each in [false, true] {
            let sessions = Sessions::new("days");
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
    fn a_first_line_that_comes_in_parts_says_whose_session_it_is() {
        let sessions = Sessions::new("parts");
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
        let sessions = Sessions::new("linked-day");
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

    // spec(ap trace under Codex): Codex keeps a session in a directory for the day.
    // spec(ap trace under Codex): When another run that shares the sessions made that directory after this run started, `ap` doesn't see the session.
    // spec(ap trace under Codex): If it saw no other of the run's, `ap trace` says on standard error that the transcript leaves something out.
    #[test]
    fn a_session_in_a_directory_that_another_run_made_is_left_out() {
        let sessions = Sessions::new("shared-day");
        let mut follower = Follower::before_run(&sessions.0, SessionFormat::Codex).unwrap();
        // The kernel tells of nothing that another machine does on a share.
        follower.watch = Watch::new().unwrap();
        fs::create_dir_all(sessions.0.join("2026/12/22")).unwrap();
        let (ended, running) = io::pipe().unwrap();
        let (send, received) = channel();
        sessions.add(&format!("2026/12/22/{ROLLOUT}"), format!("{PROMPT}\n"));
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
