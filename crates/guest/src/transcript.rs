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
//! What a line means is up to the harness's reader. A line of a file whose
//! name ends in [`PASSED`] is a message already, and passes as it is: only
//! the fake harness, which the tests run, writes one. The host trusts none
//! of it, and reads each message again.

use crate::agent::{ID, open_unfollowed};
use crate::linux::{Changes, Watch, program_has_ended};
use crate::protocol::{MAX_ACP, ToHost};
use acp::{Message, Notification, Request};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, PipeReader, Read, Seek, SeekFrom};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, lchown};
use std::path::{Path, PathBuf};
use std::{fs, mem, thread};

/// How the name ends of a file that holds ACP messages, one to a line.
pub const PASSED: &str = ".acp.jsonl";

/// How much of a file is read at once.
const PART: usize = 64 << 10;

/// The files in the directory that a harness keeps its session in, and how
/// much of each is read.
pub struct Follower {
    directory: PathBuf,
    watch: Watch,
    files: BTreeMap<OsString, Followed>,
}

/// A file of the run's.
#[derive(Default)]
struct Followed {
    /// How many of its bytes are read.
    read: u64,
    /// The start of a line whose end hasn't come.
    line: Vec<u8>,
    /// Whether that line is longer than any message, so that the rest of it
    /// is passed over.
    too_long: bool,
}

/// What takes a run's messages for the host.
struct Taker<F> {
    /// Sends one, and returns whether more can come.
    send: F,
    /// Whether the host knows that something was left out.
    said: bool,
}

/// Nobody takes messages any more.
struct Gone;

impl Follower {
    /// Watches `directory`, which it makes, for what a harness that hasn't
    /// started writes there.
    pub fn before_run(directory: &Path) -> io::Result<Follower> {
        make(directory)?;
        let watch = Watch::new(directory)?;
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            if is_followed(&name) {
                let before = Followed {
                    read: entry.metadata()?.len(),
                    ..Followed::default()
                };
                files.insert(name, before);
            }
        }
        Ok(Follower {
            directory: directory.to_owned(),
            watch,
            files,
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
                if self.read(changes, &mut taker).is_err() || over {
                    return;
                }
            }
        });
    }

    /// Reads on in each file that `changes` name.
    fn read<F: FnMut(ToHost) -> bool>(
        &mut self,
        Changes { mut names, lost }: Changes,
        taker: &mut Taker<F>,
    ) -> Result<(), Gone> {
        if lost {
            // A file that the harness made meanwhile isn't known.
            names.extend(self.files.keys().cloned());
            taker.left_out()?;
        }
        for name in names.into_iter().filter(|name| is_followed(name)) {
            let path = self.directory.join(&name);
            // A file that is gone, or can't be read, has no more turns.
            let _ = (self.files.entry(name).or_default()).read(&path, taker)?;
        }
        Ok(())
    }
}

impl Followed {
    /// Passes on each whole line that the file at `path` has beyond what is
    /// read. A session's file only grows, so if this one shrank, what it held
    /// isn't known.
    fn read<F: FnMut(ToHost) -> bool>(
        &mut self,
        path: &Path,
        taker: &mut Taker<F>,
    ) -> Result<io::Result<()>, Gone> {
        let opened = open_unfollowed(path).and_then(|file| Ok((file.metadata()?, file)));
        let (length, mut file) = match opened {
            Ok((metadata, file)) if metadata.is_file() => (metadata.len(), file),
            Ok(_) => return Ok(Ok(())),
            Err(error) => return Ok(Err(error)),
        };
        if length < self.read {
            *self = Followed {
                read: length,
                ..Followed::default()
            };
            taker.left_out()?;
        }
        if let Err(error) = file.seek(SeekFrom::Start(self.read)) {
            return Ok(Err(error));
        }
        let mut more = file.take(length - self.read);
        let mut part = vec![0; PART];
        loop {
            let count = match more.read(&mut part) {
                Ok(0) => return Ok(Ok(())),
                Ok(count) => count,
                Err(error) => return Ok(Err(error)),
            };
            self.read += count as u64;
            for piece in part[..count].split_inclusive(|byte| *byte == b'\n') {
                self.add(piece, taker)?;
            }
        }
    }

    /// Adds `piece` to the line, and passes the line on if it ends there.
    fn add<F: FnMut(ToHost) -> bool>(
        &mut self,
        piece: &[u8],
        taker: &mut Taker<F>,
    ) -> Result<(), Gone> {
        let text = piece.strip_suffix(b"\n").unwrap_or(piece);
        self.too_long |= self.line.len() + text.len() > MAX_ACP;
        match self.too_long {
            true => self.line.clear(),
            false => self.line.extend_from_slice(text),
        }
        if text.len() == piece.len() {
            return Ok(());
        }
        let line = mem::take(&mut self.line);
        match mem::take(&mut self.too_long) || !is_of_a_turn(&line) {
            true => taker.left_out(),
            false => taker.send(ToHost::Acp(line)),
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

    /// Tells the host, once, that something was left out.
    fn left_out(&mut self) -> Result<(), Gone> {
        match mem::replace(&mut self.said, true) {
            true => Ok(()),
            false => self.send(ToHost::LeftOut),
        }
    }
}

/// Whether the file named `name` holds messages that pass as they are.
fn is_followed(name: &OsStr) -> bool {
    name.as_bytes().ends_with(PASSED.as_bytes())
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
/// guest makes a directory.
fn make(directory: &Path) -> io::Result<()> {
    if fs::metadata(directory).is_ok_and(|metadata| metadata.is_dir()) {
        return Ok(());
    }
    let mut above: Vec<&Path> = directory.ancestors().collect();
    above.reverse();
    for path in above {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                let path = path.display();
                return Err(io::Error::other(format!("{path} isn't a directory")));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(path)?;
                // A share's directory is the agent's already.
                if fs::symlink_metadata(path)?.uid() != ID {
                    lchown(path, Some(ID), Some(ID))?;
                }
            }
            Err(error) => return Err(error),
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
            let (ended, running) = io::pipe().unwrap();
            let (sent, received) = channel();
            (Follower::before_run(&self.0).unwrap())
                .follow(ended, move |message| sent.send(message).is_ok());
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

    // spec(ap trace): Every kind of run has a transcript: a headless run, an interactive run, a session, and a run that another agent called.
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

    // spec(ap trace): Where the adapter's reader left out something that the harness kept, because it doesn't know what it is, `ap trace` says so on standard error.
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
