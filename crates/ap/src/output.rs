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

use std::fmt::{self, Display};
use std::io::{self, Write};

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

/// Makes the whole screen the scroll region, and turns origin mode off. Each
/// moves the cursor to the top, so this saves the cursor and restores it. If
/// origin mode was on, that turns it on again.
pub const REGION_OFF: &str = "\x1b7\x1b[?6l\x1b[r\x1b8";

/// Clears the screen from the cursor on. A terminal whose cursor waits past
/// its last column would clear the character there too, so this first writes
/// a space, which goes on the next row then, and moves the cursor back after.
const CLEAR_REST: &str = "\x1b7 \x1b[J\x1b8";

/// `text`, which `ap` says on standard error after a guest's output, as it
/// writes it there. On a `terminal`, nothing in that output hides it. A file
/// or a pipe shows it all, so there it is as it was. Autowrap goes on after
/// [`REGION_OFF`], because some terminals restore it with the cursor. Each
/// line ends in your terminal's own colors, because a terminal can fill a row
/// that it scrolls in with the color behind the text.
pub fn after_guest(text: &[u8], terminal: bool) -> Vec<u8> {
    if !terminal || text.is_empty() {
        return text.to_vec();
    }
    let mut shown = [END_OPEN, REGION_OFF, "\x1b[?7h", PLAIN, CLEAR_REST]
        .concat()
        .into_bytes();
    for line in text.split_inclusive(|&byte| byte == b'\n') {
        let (words, newline) = match line.strip_suffix(b"\n") {
            Some(words) => (words, &b"\n"[..]),
            None => (line, &b""[..]),
        };
        if !words.is_empty() {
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
    fn what_follows_a_guest_s_output_is_reset_once_and_each_line_colored() {
        let text = b"one\n\ntwo";
        assert_eq!(after_guest(text, false), text);
        assert_eq!(after_guest(b"", true), b"");
        let colored = |line| format!("\x1b[38;2;255;255;255;48;2;0;0;0m{line}\x1b[0m");
        let reset = "\x1b\\\x1b[?2026l\x1b7\x1b[?6l\x1b[r\x1b8\x1b[?7h\x1b[0;10m\x1b(B\x0f\
                     \x1b7 \x1b[J\x1b8";
        assert_eq!(
            String::from_utf8(after_guest(text, true)).unwrap(),
            format!("{reset}{}\n\n{}", colored("one"), colored("two"))
        );
    }

    #[test]
    fn what_follows_a_guest_s_output_takes_no_character_from_it() {
        // Output that ends before, in, and at the end of the last column, on
        // a row in the middle and on the last one.
        for (row, columns) in [2, 5]
            .into_iter()
            .flat_map(|row| [78, 79, 80].map(|at| (row, at)))
        {
            let output = "x".repeat(columns);
            let mut terminal = avt::Terminal::new(80, 5).unwrap();
            terminal.feed(format!("\x1b[{row};1H{output}"));
            terminal.feed(String::from_utf8(after_guest(b"said", true)).unwrap());
            let shown = terminal.screen().text().join("");
            assert_eq!(shown.trim_end(), output + "said", "{row}, {columns}");
        }
    }

    #[test]
    fn a_newline_that_ap_writes_shows_as_it_is() {
        let message = format!("ap: {}\n{}", chosen("one\ntwo"), chosen("three"));
        assert_eq!(message, "ap: one\\u{a}two\nthree");
    }
}
