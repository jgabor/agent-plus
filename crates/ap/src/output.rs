//! What `ap` writes to your terminal. A lint refuses every other print in
//! `ap`, and every other call for standard output or standard error.
//!
//! A message marks each value that a source, an agent, or a remote chose
//! with [`chosen`], so that nothing the value holds can drive your terminal
//! or change how the text around it shows. Everything else shows as it is:
//! what `ap` writes itself, such as the newline that ends a message, and
//! what a caller writes to [`stdout`] or [`stderr`]. The run's terminal
//! relay writes the harness's output there, after [`crate::filter`] has
//! filtered it.
//!
//! `ap run` writes to both through [`run_streams`], so that a reader that
//! takes nothing can't hold it back once `ap stop` has stopped its run.

use std::fmt::{self, Display};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::Duration;

/// Ends what a guest's output can leave open, in which your terminal would
/// show nothing of what follows. ST ends any string sequence, and comes
/// first, because kitty ends one at no other escape and would read this as
/// the rest of it. Then it ends any synchronized update, in which the
/// terminal would draw nothing until it timed out.
pub const END_OPEN: &str = "\x1b\\\x1b[?2026l";

/// Draws what follows in your terminal's default colors and style, in ASCII,
/// and in the primary font, whatever the guest set. SGR 10 selects the font,
/// because after SGR 12 a Linux console that isn't in UTF-8 sets the high bit
/// of each letter, even after SI.
pub const PLAIN: &str = "\x1b[0;10m\x1b(B\x0f";

/// Draws what follows white on black. The colors are exact, because the
/// guest can redefine your terminal's default colors (OSC 10 and 11) and its
/// palette (OSC 4), and could make the text one color with what is behind it.
pub const EXACT_COLORS: &str = "\x1b[38;2;255;255;255;48;2;0;0;0m";

/// Makes the whole screen the scroll region, and turns origin mode and left
/// and right margins off. Each moves the cursor to the top, so this saves the
/// cursor and restores it. If origin mode was on, that turns it on again.
pub const REGION_OFF: &str = "\x1b7\x1b[?6l\x1b[?69l\x1b[r\x1b8";

/// `text`, which `ap` says on standard error after a guest's output, as it
/// writes it there. On a `terminal`, nothing in that output hides it. A file
/// or a pipe shows it all, so there it is as it was. Autowrap goes on after
/// [`REGION_OFF`], because some terminals restore it with the cursor. Each
/// line that isn't empty first clears the screen from the cursor on, because
/// text that the guest drew there would run on from it. A newline that `text`
/// starts with comes before that, because output that ended at the right edge
/// can lose its last character to it. Such a line ends in your terminal's own
/// colors, because a terminal can fill a row that it scrolls in with the color
/// behind the text.
pub fn after_guest(text: &[u8], terminal: bool) -> Vec<u8> {
    if !terminal || text.is_empty() {
        return text.to_vec();
    }
    let mut shown = [END_OPEN, REGION_OFF, "\x1b[?7h", PLAIN]
        .concat()
        .into_bytes();
    for line in text.split_inclusive(|&byte| byte == b'\n') {
        let (words, newline) = match line.strip_suffix(b"\n") {
            Some(words) => (words, &b"\n"[..]),
            None => (line, &b""[..]),
        };
        if !words.is_empty() {
            shown.extend(b"\x1b[J");
            shown.extend([EXACT_COLORS.as_bytes(), words, b"\x1b[0m"].concat());
        }
        shown.extend(newline);
    }
    shown
}

/// `value`, which a source, an agent, or a remote chose, as a message shows
/// it, as [`agentfile::printable`] escapes it.
pub fn chosen(value: impl Display) -> impl Display {
    Chosen(value)
}

/// A value that [`chosen`] marks.
struct Chosen<T>(T);

impl<T: Display> Display for Chosen<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(&agentfile::printable(&self.0.to_string()))
    }
}

/// Writes `bytes` to standard output, or says why it can't. A reader that
/// went away, as `head` does once it has its lines, has nothing more to see,
/// so that is no failure. What it writes shows as it is, as with [`stdout`].
pub fn write(bytes: impl AsRef<[u8]>) -> Result<(), String> {
    let mut stdout = stdout().lock();
    written((stdout.write_all(bytes.as_ref())).and_then(|()| stdout.flush()))
}

/// What came of a write to standard output, as [`write`] says it.
pub fn written(written: io::Result<()>) -> Result<(), String> {
    match written {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => {
            Err(format!("can't write to standard output: {error}"))
        }
        _ => Ok(()),
    }
}

/// Writes `text` and a newline to standard error. Unlike `eprintln!`, it goes
/// on when it can't, because a failure has nowhere left to show, and the
/// command still has its exit status to give. In `ap run`, it goes through
/// [`run_streams`].
pub fn eprintln(text: impl Display) {
    let line = format!("{text}\n");
    let _ = match RUN_STREAMS.get() {
        Some((_, stderr)) => stderr.clone().write_all(line.as_bytes()),
        None => stderr().write_all(line.as_bytes()),
    };
}

/// Standard output, for a caller that writes bytes, or that handles a write
/// that fails. What it writes shows as it is, so the caller escapes what a
/// source, an agent, or a remote chose.
#[expect(
    clippy::disallowed_methods,
    reason = "this is the module that writes to your terminal"
)]
pub fn stdout() -> io::Stdout {
    io::stdout()
}

/// Standard error, for a caller that writes bytes, or that handles a write
/// that fails. What it writes shows as it is, so the caller escapes what a
/// source, an agent, or a remote chose.
#[expect(
    clippy::disallowed_methods,
    reason = "this is the module that writes to your terminal"
)]
pub fn stderr() -> io::Stderr {
    io::stderr()
}

/// Whether a [`Leaving`] gives up on a reader that takes nothing.
static GIVING_UP: AtomicBool = AtomicBool::new(false);

/// How long a write may block before a [`Leaving`] gives up on the reader.
const STALLED: Duration = Duration::from_secs(1);

/// The most that a [`Leaving`] writes at a time: a page, which is what a full
/// pipe has room for again first. So a slow reader isn't given up on while it
/// reads that much in [`STALLED`].
const PIECE: usize = 4096;

/// From here on, each [`Leaving`] in this process gives up on a reader once a
/// write blocks for [`STALLED`].
pub fn give_up_on_readers() {
    GIVING_UP.store(true, Ordering::SeqCst);
}

/// A writer that can leave a write that blocks, because a thread of its own
/// makes it. Each write returns once it is made, as one straight to the
/// output does, and fails as it does. After [`give_up_on_readers`], a write
/// that blocks for [`STALLED`] is the last. The thread keeps it, and every
/// later write goes nowhere at once. Clones write to the same output, in turn.
#[derive(Clone)]
pub struct Leaving(Arc<Mutex<Option<Pieces>>>);

/// Where the pieces to write go, and what came of each one.
type Pieces = (Sender<Vec<u8>>, Receiver<io::Result<()>>);

impl Leaving {
    pub fn new(mut to: impl Write + Send + 'static) -> Leaving {
        let (pieces, waiting) = mpsc::channel::<Vec<u8>>();
        let (wrote, written) = mpsc::channel();
        thread::spawn(move || {
            for piece in waiting {
                let _ = wrote.send(to.write_all(&piece).and_then(|()| to.flush()));
            }
        });
        Leaving(Arc::new(Mutex::new(Some((pieces, written)))))
    }
}

impl Write for Leaving {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut writing = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some((pieces, written)) = &*writing else {
            return Ok(bytes.len());
        };
        let piece = &bytes[..bytes.len().min(PIECE)];
        // If the thread is gone, so is what it would answer with.
        let _ = pieces.send(piece.to_vec());
        loop {
            // Read before the wait, so that the reader has all of it.
            let last = GIVING_UP.load(Ordering::SeqCst);
            match written.recv_timeout(STALLED) {
                Ok(written) => return written.map(|()| piece.len()),
                Err(RecvTimeoutError::Timeout) if !last => {}
                Err(_) => {
                    *writing = None;
                    return Ok(bytes.len());
                }
            }
        }
    }

    /// Each write is flushed as it is made.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What [`run_streams`] returns, once it has been called.
static RUN_STREAMS: OnceLock<(Leaving, Leaving)> = OnceLock::new();

/// Standard output and standard error, as `ap run` writes to them. From the
/// first call on, [`eprintln`] does too.
pub fn run_streams() -> (Leaving, Leaving) {
    RUN_STREAMS
        .get_or_init(|| (Leaving::new(stdout()), Leaving::new(stderr())))
        .clone()
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn a_reader_that_takes_nothing_holds_a_write_back_until_it_is_given_up_on() {
        let (mut reader, to) = io::pipe().unwrap();
        let mut leaving = Leaving::new(to);
        leaving.write_all(b"first").unwrap();
        let mut first = [0; 5];
        reader.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"first");

        // One that went away fails the write, as it would any other.
        let (gone, to) = io::pipe().unwrap();
        drop(gone);
        let error = Leaving::new(to).write_all(b"lost").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);

        // More than a pipe holds, from two writers.
        let (done, wrote) = mpsc::channel();
        for _ in 0..2 {
            let (mut leaving, done) = (leaving.clone(), done.clone());
            thread::spawn(move || done.send(leaving.write_all(&vec![b'x'; 1 << 20])));
        }
        assert!(wrote.recv_timeout(STALLED * 2).is_err());
        // This stays set in this test binary, where no other test writes
        // through a `Leaving` and looks at what comes of it.
        give_up_on_readers();
        for _ in 0..2 {
            // A guard against a hang.
            let written = wrote.recv_timeout(Duration::from_secs(60));
            assert!(matches!(written, Ok(Ok(()))), "{written:?}");
        }
        leaving.write_all(b"last").unwrap();

        // The write that the thread was in ends once it is read, and nothing
        // comes after it.
        drop(leaving);
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert!(rest.len() < 1 << 20, "{} bytes", rest.len());
        assert!(rest.iter().all(|byte| *byte == b'x'));
    }

    #[test]
    fn a_chosen_value_shows_each_control_character_and_bidirectional_override_escaped() {
        let controls = ('\0'..='\u{1f}')
            .chain(['\u{7f}'])
            .chain('\u{80}'..='\u{9f}');
        let overrides = ('\u{202a}'..='\u{202e}').chain('\u{2066}'..='\u{2069}');
        for c in controls.chain(overrides) {
            let shown = chosen(format!("a{c}b")).to_string();
            assert_eq!(shown, format!("a\\u{{{:x}}}b", u32::from(c)));
        }
    }

    #[test]
    fn what_follows_a_guest_s_output_is_reset_once_and_each_line_colored() {
        let text = b"\none\n\ntwo";
        assert_eq!(after_guest(text, false), text);
        assert_eq!(after_guest(b"", true), b"");
        let colored = |line| format!("\x1b[J\x1b[38;2;255;255;255;48;2;0;0;0m{line}\x1b[0m");
        let reset =
            "\x1b\\\x1b[?2026l\x1b7\x1b[?6l\x1b[?69l\x1b[r\x1b8\x1b[?7h\x1b[0;10m\x1b(B\x0f";
        assert_eq!(
            String::from_utf8(after_guest(text, true)).unwrap(),
            format!("{reset}\n{}\n\n{}", colored("one"), colored("two"))
        );
    }

    #[test]
    fn a_newline_that_ap_writes_shows_as_it_is() {
        let message = format!("ap: {}\n{}", chosen("one\ntwo"), chosen("three"));
        assert_eq!(message, "ap: one\\u{a}two\nthree");
    }
}
