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
    clippy::print_stderr,
    clippy::disallowed_methods,
    reason = "this is the module that writes to your terminal"
)]

use std::fmt::{self, Display};
use std::io;

/// `value`, which a source, an agent, or a remote chose, as a message shows
/// it: with each control character, bidirectional control, and whitespace
/// other than a space as `\u{<hex>}`, as [`agentfile::printable`] escapes
/// it.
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

/// Writes `text` and a newline to standard error, as `eprintln!` does.
pub fn eprintln(text: impl Display) {
    eprintln!("{text}");
}

/// Standard output, for a caller that writes bytes, or that handles a write
/// that fails. What it writes shows as it is, so the caller escapes what a
/// source, an agent, or a remote chose.
pub fn stdout() -> io::Stdout {
    io::stdout()
}

/// Standard error, for a caller that writes bytes, or that handles a write
/// that fails. What it writes shows as it is, so the caller escapes what a
/// source, an agent, or a remote chose.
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
