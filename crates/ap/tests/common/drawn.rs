//! What a terminal shows of what `ap` wrote to it.

use avt::{Cell, Color, Row, Terminal};
use guest::protocol::Size;

/// Makes the default foreground, the default background, and the palette's
/// black and white one color.
pub const ONE_COLOR: &str =
    "\x1b]10;#1e1e1e\x07\x1b]11;#1e1e1e\x07\x1b]4;0;#1e1e1e;7;#1e1e1e;15;#1e1e1e\x07";
/// Makes two rows the scroll region.
pub const TWO_ROWS: &str = "\x1b[2;3r";
/// Turns autowrap off.
pub const NO_WRAP: &str = "\x1b[?7l";
/// Turns left and right margins on, and makes two columns what is between
/// them.
pub const TWO_COLUMNS: &str = "\x1b[?69h\x1b[1;2s";

/// What `ap` writes to a terminal before it says something after a guest's
/// output.
pub const RESET: &str =
    "\x1b\\\x1b[?2026l\x1b7\x1b[?6l\x1b[?69l\x1b[r\x1b8\x1b[?7h\x1b[0;10m\x1b(B\x0f";
/// What starts each line after that. It clears the screen from the cursor on,
/// and starts white on black, in exact colors.
pub const LINE: &str = "\x1b[J\x1b[38;2;255;255;255;48;2;0;0;0m";

/// `line`, as `ap` then writes it to a terminal.
pub fn in_exact_colors(line: &str) -> String {
    format!("{LINE}{line}\x1b[0m\r\n")
}

/// Fails unless a terminal of `size` that was sent `sent` shows each of
/// `lines` whole and with nothing after it, in white on black, in exact
/// colors. `avt` says what it shows. It ignores left and right margins, so
/// they must be off before the first line. A line can fill more than one row.
#[track_caller]
pub fn shows_in_exact_colors(sent: &str, size: Size, lines: &[String]) {
    let (before, _) = sent.split_once(LINE).unwrap_or((sent, ""));
    let margins = before.rsplit_once("\x1b[?69").map(|(_, set)| set);
    let margins = margins.is_some_and(|set| set.starts_with('h'));
    assert!(!margins, "left and right margins are on: {sent:?}");
    let mut terminal = Terminal::new(size.columns.into(), size.rows.into()).unwrap();
    terminal.feed(sent);
    let rows: Vec<&[Cell]> = terminal.screen().visible_rows().map(Row::cells).collect();
    // Each is found before any is checked for its colors, so that a line that
    // a mode cut fails as that.
    let drawn = lines.iter().map(|line| {
        let filled = line.len().div_ceil(size.columns.into());
        let mut found = rows.windows(filled).map(<[_]>::concat);
        let found = found.find(|cells| {
            let text: String = cells.iter().map(Cell::char).collect();
            text.trim_end() == line
        });
        let mut found =
            found.unwrap_or_else(|| panic!("no {line:?}: {:#?}", terminal.screen().text()));
        found.truncate(line.len());
        found
    });
    let drawn: Vec<Vec<Cell>> = drawn.collect();
    let exact = (Some(Color::rgb(255, 255, 255)), Some(Color::rgb(0, 0, 0)));
    let colored = (drawn.concat().iter())
        .all(|cell| (cell.pen().foreground(), cell.pen().background()) == exact);
    assert!(colored, "not in exact colors: {sent:?}");
}
