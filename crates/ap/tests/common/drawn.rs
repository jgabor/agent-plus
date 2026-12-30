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

/// Fails unless a terminal of `size` that was sent `sent` shows each of
/// `lines` whole, in white on black, in exact colors. `avt` says what it
/// shows. A line can fill more than one row.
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
    let (white, black) = (Color::rgb(255, 255, 255), Color::rgb(0, 0, 0));
    for line in lines {
        let drawn = shown.iter().find(|cells| {
            let text: String = cells.iter().map(Cell::char).collect();
            text.trim_end() == line
        });
        let drawn = drawn.unwrap_or_else(|| panic!("no {line:?}: {:#?}", terminal.screen().text()));
        assert!(
            drawn[..line.len()].iter().all(|cell| {
                (cell.pen().foreground(), cell.pen().background()) == (Some(white), Some(black))
            }),
            "{line:?} isn't in exact colors: {sent:?}"
        );
    }
}
