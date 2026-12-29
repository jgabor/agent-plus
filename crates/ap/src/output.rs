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

#![expect(
    clippy::print_stdout,
    reason = "this is the module that writes to your terminal"
)]

use std::fmt::{self, Display};
use std::io::{self, IsTerminal, Write};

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

/// What `ap` writes to standard error before it says something after a
/// guest's output, so that nothing in that output hides it. It is empty when
/// standard error isn't a terminal, because a file or a pipe shows it all.
pub fn after_guest() -> String {
    match stderr().is_terminal() {
        true => [END_OPEN, PLAIN].concat(),
        false => String::new(),
    }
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

/// Writes `text` to standard output, as `print!` does.
pub fn print(text: impl Display) {
    print!("{text}");
}

/// Writes `text` and a newline to standard output, as `println!` does.
pub fn println(text: impl Display) {
    println!("{text}");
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
/// command still has its exit status to give.
pub fn eprintln(text: impl Display) {
    let _ = writeln!(stderr(), "{text}");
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_newline_that_ap_writes_shows_as_it_is() {
        let message = format!("ap: {}\n{}", chosen("one\ntwo"), chosen("three"));
        assert_eq!(message, "ap: one\\u{a}two\nthree");
    }
}
