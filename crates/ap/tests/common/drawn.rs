//! What a terminal shows of what `ap` wrote to it.

use avt::{Cell, Color, Terminal};
use guest::protocol::Size;

/// Makes the default foreground, the default background, and the palette's
/// black and white one color.
pub const ONE_COLOR: &str =
    "\x1b]10;#1e1e1e\x07\x1b]11;#1e1e1e\x07\x1b]4;0;#1e1e1e;7;#1e1e1e;15;#1e1e1e\x07";
/// Makes two rows the scroll region.
pub const TWO_ROWS: &str = "\x1b[2;3r";
/// Turns autowrap off.
pub const NO_WRAP: &str = "\x1b[?7l";

/// What `ap` writes to a terminal before it says something after a guest's
/// output.
pub const RESET: &str =
    "\x1b\\\x1b[?2026l\x1b7\x1b[?6l\x1b[r\x1b8\x1b[?7h\x1b[0;10m\x1b(B\x0f\x1b7 \x1b[J\x1b8";
/// Starts white on black, in exact colors.
pub const EXACT_COLORS: &str = "\x1b[38;2;255;255;255;48;2;0;0;0m";

/// `line`, as `ap` then writes it to a terminal.
pub fn in_exact_colors(line: &str) -> String {
    format!("{EXACT_COLORS}{line}\x1b[0m\r\n")
}

/// Fails unless a terminal of `size` that was sent `sent` shows each of
/// `lines` whole and with nothing after it, in white on black, in exact
/// colors. `avt` says what it shows. A line can fill more than one row.
#[track_caller]
pub fn shows_in_exact_colors(sent: &str, size: Size, lines: &[String]) {
    let mut terminal = Terminal::new(size.columns.into(), size.rows.into()).unwrap();
    terminal.feed(sent);
    let mut shown: Vec<Vec<Cell>> = vec![Vec::new()];
    for row in terminal.screen().visible_rows() {
        shown.last_mut().unwrap().extend(row.cells());
        if !row.wraps_to_next() {
            shown.push(Vec::new());
        }
    }
    // Each is found before any is checked for its colors, so that a line that
    // a mode cut fails as that.
    let drawn = lines.iter().map(|line| {
        let found = shown.iter().find(|cells| {
            let text: String = cells.iter().map(Cell::char).collect();
            text.trim_end() == line
        });
        let found = found.unwrap_or_else(|| panic!("no {line:?}: {:#?}", terminal.screen().text()));
        &found[..line.len()]
    });
    let drawn: Vec<&[Cell]> = drawn.collect();
    let exact = (Some(Color::rgb(255, 255, 255)), Some(Color::rgb(0, 0, 0)));
    let colored = (drawn.concat().iter())
        .all(|cell| (cell.pen().foreground(), cell.pen().background()) == exact);
    assert!(colored, "not in exact colors: {sent:?}");
}
