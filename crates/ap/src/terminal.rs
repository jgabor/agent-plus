//! Your terminal, as an interactive run's harness has left it, so that
//! another one can be brought to the same state.
//!
//! `vt100` models the text, how each cell is drawn, the cursor, and some of
//! the modes. It drops the rest: it ignores the character sets, the tab
//! stops, autowrap, insert mode, the keyboard modes, some of the mouse modes,
//! and the screens of modes 1047 and 1048, and it gives out neither the scroll
//! region nor the saved cursors. So [`Terminal`] reads the output first, with
//! the parser that `vt100` uses. It keeps what `vt100` drops, and passes the
//! rest on in terms that `vt100` knows.
//!
//! Where terminals differ, this does what xterm does. Its two screens share
//! the cursor, the scroll region, the tab stops, and the character sets, and
//! each has its own saved cursor. Each has its own kitty keyboard flags too, as that
//! protocol says.

use std::collections::BTreeSet;
use std::fmt::Write;
use std::num::NonZeroU16;

use vte::{Params, Perform};

const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const DEL: u8 = 0x7f;

/// How much is kept of an OSC that hasn't ended. A longer one can't be shown
/// whole.
const MAX_STRING: usize = 8 * 1024;

/// How many keyboard flags each screen holds, as in kitty. One more drops
/// the oldest.
const MAX_FLAGS: usize = 8;

/// Shows the character before it as an emoji, which can make it wide.
const WIDENS: char = '\u{fe0f}';

/// Turns off origin mode, the scroll region, and the character sets, and turns
/// on autowrap, which drawing a screen needs.
const PLAIN: &str = "\x1b[?6l\x1b[r\x1b(B\x1b)B\x0f\x1b[?7h";

/// Goes back above the scroll region in origin mode, where the saved cursor is,
/// without what else it brings.
const STRAY: &str = "\x1b8\x1b(B\x1b)B\x0f\x1b[?7h";

/// Lets `vt100` erase anywhere, with no underline and nothing inverse, as
/// xterm does, until [`ERASED`]. It saves its own cursor, which nothing else
/// uses.
const ERASES: &str = "\x1b7\x1b[24;27m";
const ERASED: &str = "\x1b8";

/// The DEC special graphics, from `_` to `~`.
const GRAPHICS: [char; 32] = [
    ' ', '◆', '▒', '␉', '␌', '␍', '␊', '°', '±', '␤', '␋', '┘', '┐', '┌', '└', '┼', '⎺', '⎻', '─',
    '⎼', '⎽', '├', '┤', '┴', '┬', '│', '≤', '≥', 'π', '≠', '£', '·',
];

/// A terminal that has read all of a run's output.
pub struct Terminal {
    parser: vte::Parser,
    state: State,
    unfinished: Unfinished,
}

impl Terminal {
    /// A new terminal, with nothing on its screen.
    pub fn new(rows: NonZeroU16, columns: NonZeroU16) -> Terminal {
        Terminal {
            parser: vte::Parser::new(),
            state: State::new(rows, columns),
            unfinished: Unfinished::default(),
        }
    }

    /// Reads output, which a [`Filter`](crate::filter::Filter) has passed.
    pub fn process(&mut self, output: &[u8]) {
        self.unfinished.follow(output);
        self.parser.advance(&mut self.state, output);
        self.state.flush();
    }

    /// Takes a new size, which ends the scroll region. Rows that scroll off
    /// the top, or back, move a screen's saved cursor as they do its own.
    pub fn set_size(&mut self, rows: NonZeroU16, columns: NonZeroU16) {
        let state = &mut self.state;
        let old = state.model.screen().size();
        if old == (rows, columns) {
            return;
        }
        let before = [0, 1].map(|index| state.screen(index).cursor_position().0);
        state.region = None;
        state.model.set_size(rows, columns);
        for (index, before) in before.into_iter().enumerate() {
            let after = state.screen(index).cursor_position().0;
            if let Some(saved) = &mut state.saved[index] {
                let row = saved.row.saturating_add(after).saturating_sub(before);
                saved.row = row.min(rows.get() - 1);
                // Past the last column, the next character wraps.
                if columns < old.1 {
                    saved.column = saved.column.min(columns.get() - 1);
                }
            }
        }
    }

    /// The screens that [`Terminal::drawn`] draws, the one in use last.
    pub fn screens(&self) -> Vec<vt100::Screen> {
        let state = &self.state;
        let active = state.active();
        let behind = active == 1 || state.keeps_alternate();
        let behind = behind.then(|| state.screen(1 - active));
        behind.into_iter().chain([state.screen(active)]).collect()
    }

    /// What [`Terminal::drawn`] sets besides the screens. A cursor that was
    /// never saved is at home, with no attributes.
    pub fn rest(&self) -> impl PartialEq + std::fmt::Debug {
        let state = &self.state;
        (
            (state.active() == 1).then_some(state.entered),
            (state.region, state.origin, state.sets),
            [0, 1].map(|index| state.saved_cursor(index).unwrap_or_default()),
            (
                state.wraps,
                state.inserts,
                state.stops.within(state.columns()),
            ),
            (state.flags.clone(), state.other_keys, state.focus),
            (state.mouse, state.alternate_scroll, state.color_scheme),
            self.unfinished.begun().to_owned(),
        )
    }

    /// The sequences that bring a new terminal to this one's state. The
    /// screen that isn't in use is drawn first, so it shows again when the
    /// harness switches to it.
    pub fn drawn(&self) -> String {
        let state = &self.state;
        let screen = state.model.screen();
        let active = state.active();
        let mut drawn = String::new();
        // First, because it moves the cursor.
        state.stops.draw(&mut drawn, state.columns());
        if active == 1 {
            let saved = state.draw(&mut drawn, 0);
            push(&mut drawn, format_args!("\x1b[?{}h", state.entered));
            if saved {
                drawn.push_str(PLAIN);
            }
        } else if state.keeps_alternate() {
            // Leaving with 1047 would clear what this draws.
            let mode = if state.entered == 1049 { 1049 } else { 47 };
            // 1049 saves the cursor, which is at home unless one is saved.
            push(&mut drawn, format_args!("\x1b[H\x1b[?{mode}h"));
            let saved = state.draw(&mut drawn, 1);
            push(&mut drawn, format_args!("\x1b[?{mode}l"));
            if saved {
                drawn.push_str(PLAIN);
            }
        }
        let saved = state.draw(&mut drawn, active);
        if saved {
            drawn.push_str(PLAIN);
        }
        let cursor = state.cursor();
        // Otherwise the cursor is where drawing the screen left it, which is
        // never past the last column.
        let plain = !cursor.origin && cursor.wraps && cursor.sets == Sets::default();
        let waits = cursor.column == state.columns();
        if saved || state.region.is_some() || !plain || waits {
            place(&mut drawn, &cursor, screen, state.region, STRAY);
        }
        if state.inserts {
            drawn.push_str("\x1b[4h");
        }
        drawn.push_str(&screen.input_mode_formatted());
        if state.other_keys != 0 {
            push(&mut drawn, format_args!("\x1b[>4;{}m", state.other_keys));
        }
        if state.focus {
            drawn.push_str("\x1b[?1004h");
        }
        if let Some(encoding) = state.mouse {
            push(&mut drawn, format_args!("\x1b[?{encoding}h"));
        }
        if let Some(on) = state.alternate_scroll {
            drawn.push_str(if on { "\x1b[?1007h" } else { "\x1b[?1007l" });
        }
        if state.color_scheme {
            drawn.push_str("\x1b[?2031h");
        }
        // Last, because what comes next goes on with it.
        drawn.push_str(self.unfinished.begun());
        drawn
    }
}

/// What the output has set. `vt100` holds the screens.
struct State {
    model: vt100::Parser,
    /// Output that `model` hasn't read yet.
    pending: String,
    /// The first and last rows that scroll, from 1, unless all do.
    region: Option<(u16, u16)>,
    origin: bool,
    /// Whether a character past the last column goes on the next line.
    wraps: bool,
    /// Whether a character moves what is at the cursor, and doesn't replace it.
    inserts: bool,
    sets: Sets,
    /// Whether the background has a color, once `model` has read everything.
    colored: bool,
    stops: Stops,
    /// The character that was just drawn, which `CSI b` repeats without what
    /// combines with it. Any control or sequence ends that, as in xterm.
    last: Option<char>,
    /// The mode that switched to the alternate screen: 47, 1047, or 1049.
    entered: u16,
    /// The saved cursors of the normal and the alternate screen.
    saved: [Option<Cursor>; 2],
    /// The kitty keyboard flags of the normal and the alternate screen, the
    /// ones in use last.
    flags: [Vec<u16>; 2],
    /// xterm's modifyOtherKeys.
    other_keys: u16,
    /// Whether focus is reported.
    focus: bool,
    /// The mode that says how the mouse is reported, 1005, 1006, 1015, or
    /// 1016. A terminal has one at a time.
    mouse: Option<u16>,
    /// Whether the wheel sends arrow keys on the alternate screen, once the
    /// harness has said so. Terminals differ on it until then.
    alternate_scroll: Option<bool>,
    /// Whether a new color scheme is reported.
    color_scheme: bool,
}

/// Where a terminal draws next, and how.
#[derive(Clone, Debug, PartialEq)]
struct Cursor {
    row: u16,
    /// As many as the screen has, if the next character wraps.
    column: u16,
    /// The sequences that set the colors and the like, the first of which
    /// resets them.
    attributes: String,
    origin: bool,
    /// As in [`State`]. xterm doesn't save it, and kitty does, so it is drawn
    /// with a saved cursor, and restoring one leaves it as it is.
    wraps: bool,
    sets: Sets,
}

/// At home, with no attributes.
impl Default for Cursor {
    fn default() -> Cursor {
        Cursor {
            row: 0,
            column: 0,
            attributes: "\x1b[m".to_owned(),
            origin: false,
            wraps: true,
            sets: Sets::default(),
        }
    }
}

impl Cursor {
    /// Whether it is above the scroll `region` in origin mode, where only
    /// restoring a cursor brings it.
    fn strays(&self, region: Option<(u16, u16)>) -> bool {
        self.origin && region.is_some_and(|(top, _)| self.row + 1 < top)
    }
}

/// The character sets G0 and G1, each by the byte that names it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Sets {
    names: [u8; 2],
    /// Whether G1 is in use, and not G0.
    shifted: bool,
}

impl Default for Sets {
    fn default() -> Sets {
        Sets {
            names: [b'B'; 2],
            shifted: false,
        }
    }
}

/// The tab stops, which are every 8 columns until the harness changes them.
#[derive(Clone, Debug, Default, PartialEq)]
struct Stops {
    /// Whether the harness has cleared all of them.
    cleared: bool,
    /// The columns, from 0, that have been set or cleared since.
    changed: BTreeSet<u16>,
}

impl Stops {
    fn has(&self, column: u16) -> bool {
        let first = !self.cleared && column.is_multiple_of(8);
        first != self.changed.contains(&column)
    }

    fn set(&mut self, column: u16, on: bool) {
        if self.has(column) != on && !self.changed.remove(&column) {
            self.changed.insert(column);
        }
    }

    /// Those that a terminal of so many `columns` has.
    fn within(&self, columns: u16) -> Stops {
        Stops {
            cleared: self.cleared,
            changed: self.changed.range(..columns).copied().collect(),
        }
    }

    /// Sets these in a new terminal, and leaves its cursor anywhere. The rest
    /// stay as they are, because a wider terminal can have more of them.
    fn draw(&self, out: &mut String, columns: u16) {
        if self.cleared {
            out.push_str("\x1b[3g");
        }
        for &column in self.changed.range(..columns) {
            let change = if self.has(column) { "\x1bH" } else { "\x1b[g" };
            push(out, format_args!("\x1b[{}G{change}", column + 1));
        }
    }
}

impl State {
    fn new(rows: NonZeroU16, columns: NonZeroU16) -> State {
        State {
            model: vt100::Parser::new(rows, columns, 0),
            pending: String::new(),
            region: None,
            origin: false,
            wraps: true,
            inserts: false,
            sets: Sets::default(),
            colored: false,
            stops: Stops::default(),
            last: None,
            entered: 1049,
            saved: [None, None],
            flags: [vec![0], vec![0]],
            other_keys: 0,
            focus: false,
            mouse: None,
            alternate_scroll: None,
            color_scheme: false,
        }
    }

    /// Lets `model` read what it hasn't, before anything asks it.
    fn flush(&mut self) {
        self.model.process(self.pending.as_bytes());
        self.pending.clear();
        self.colored = self.model.screen().bgcolor() != vt100::Color::Default;
    }

    /// The screen in use: 0 for the normal one, and 1 for the alternate one.
    fn active(&self) -> usize {
        self.model.screen().alternate_screen().into()
    }

    /// The cursor, once `model` has read everything.
    fn cursor(&self) -> Cursor {
        let screen = self.model.screen();
        let (row, column) = screen.cursor_position();
        Cursor {
            row,
            column,
            attributes: screen.attributes_formatted(),
            origin: self.origin,
            wraps: self.wraps,
            sets: self.sets,
        }
    }

    fn columns(&self) -> u16 {
        self.model.screen().size().1.get()
    }

    /// The column that the cursor is in. It is in the last one while it waits
    /// past it.
    fn column(&mut self) -> u16 {
        self.flush();
        let column = self.model.screen().cursor_position().1;
        column.min(self.columns() - 1)
    }

    /// Whether the cursor waits past the last column, so that the next
    /// character wraps.
    fn waits(&mut self) -> bool {
        self.flush();
        self.model.screen().cursor_position().1 == self.columns()
    }

    /// Puts a cursor that waits past the last column back in it, where xterm
    /// carries out what comes next. `vt100` would do it past that column.
    fn settle(&mut self) {
        if self.waits() {
            let columns = self.columns();
            push(&mut self.pending, format_args!("\x1b[{columns}G"));
        }
    }

    /// Inserts so many blanks at the cursor if `last` is `@`, or deletes so
    /// many characters there if it is `P`, which leaves blanks at the end of
    /// the line. As in xterm, the blanks have the background color, and so does
    /// a wide character that this would split. `vt100` gives blanks no color,
    /// and inserting keeps half of that character.
    fn shift(&mut self, count: u16, last: char) {
        self.flush();
        let columns = self.columns();
        let screen = self.model.screen();
        let (row, column) = screen.cursor_position();
        let count = count.min(columns - column);
        let (split, blank) = match last {
            '@' => (columns - count, column),
            _ => (column + count, columns - count),
        };
        self.pending.push_str(ERASES);
        for right in [column, split] {
            let cell = screen.cell(row, right);
            if cell.is_some_and(vt100::Cell::is_wide_continuation) {
                push(&mut self.pending, format_args!("\x1b[{right}G\x1b[2X"));
            }
        }
        push(
            &mut self.pending,
            format_args!(
                "\x1b[{}G\x1b[{count}{last}\x1b[{}G\x1b[{count}X{ERASED}",
                column + 1,
                blank + 1
            ),
        );
    }

    /// The first and the last row that scroll, from 1.
    fn margins(&self) -> (u16, u16) {
        let rows = self.model.screen().size().0.get();
        self.region.unwrap_or((1, rows))
    }

    /// The row that the cursor is in, from 1.
    fn row(&mut self) -> u16 {
        self.flush();
        self.model.screen().cursor_position().0 + 1
    }

    /// Moves the cursor to a row, from 1, and ends the wait for a wrap.
    /// `vt100` stops at the screen's last one.
    fn move_to_row(&mut self, row: u16) {
        self.settle();
        push(&mut self.pending, format_args!("\x1b[{row}d"));
    }

    /// Moves the cursor so many rows up. It stops at the scroll region's first
    /// one, unless it is above that already.
    fn move_up(&mut self, count: u16) {
        let (row, (top, _)) = (self.row(), self.margins());
        let first = if row < top { 1 } else { top };
        self.move_to_row(row.saturating_sub(count).max(first));
    }

    /// Moves the cursor so many rows down. It stops at the scroll region's
    /// last one, unless it is below that already.
    fn move_down(&mut self, count: u16) {
        let (row, (_, bottom)) = (self.row(), self.margins());
        let last = if row > bottom { u16::MAX } else { bottom };
        self.move_to_row(row.saturating_add(count).min(last));
    }

    /// How many rows are above the first one that `CSI d` counts, and the last
    /// one that it goes to. Origin mode counts from the scroll region.
    fn bounds(&self) -> (u16, u16) {
        match self.margins() {
            (top, bottom) if self.origin => (top - 1, bottom),
            _ => (0, u16::MAX),
        }
    }

    /// Whether the cursor is in the scroll region.
    fn scrolls(&mut self) -> bool {
        let (top, bottom) = self.margins();
        (top..=bottom).contains(&self.row())
    }

    /// Scrolls so many lines in, in the background color, as xterm does:
    /// `CSI L` and `CSI M` from the cursor's row, which is in the scroll region,
    /// and `CSI S` and `CSI T` all of that region. `vt100` gives the lines no
    /// color.
    fn scroll(&mut self, count: u16, last: char) {
        let (mut top, bottom) = self.margins();
        if matches!(last, 'L' | 'M') {
            top = self.row();
        }
        let count = count.min(bottom + 1 - top);
        push(&mut self.pending, format_args!("\x1b[{count}{last}"));
        if self.colored {
            let first = match last {
                'L' | 'T' => top,
                _ => bottom + 1 - count,
            };
            self.pending.push_str(ERASES);
            for row in first..first + count {
                push(&mut self.pending, format_args!("\x1b[{row}d\x1b[2K"));
            }
            self.pending.push_str(ERASED);
        }
    }

    /// Moves the cursor down, or scrolls at the end of the scroll region.
    fn index(&mut self) {
        self.settle();
        if self.row() == self.margins().1 {
            self.scroll(1, 'S');
        } else {
            self.pending.push('\n');
        }
    }

    /// Moves the cursor to the next tab stop, or to the one before, so many
    /// times. The first and the last column end the way, and a cursor that
    /// waits past the last one has no next stop.
    fn tab(&mut self, count: u16, forward: bool) {
        if forward && self.waits() {
            return;
        }
        let (mut column, last) = (self.column(), self.columns() - 1);
        for _ in 0..count.min(last) {
            column = if forward {
                (column + 1..last).find(|column| self.stops.has(*column))
            } else {
                (0..column).rfind(|column| self.stops.has(*column))
            }
            .unwrap_or(if forward { last } else { 0 });
        }
        push(&mut self.pending, format_args!("\x1b[{}G", column + 1));
    }

    /// Whether `vt100`, which always wraps and never inserts, would draw a
    /// character as the terminal does. It gives a line that one scrolls in no
    /// color.
    fn draws_plainly(&self) -> bool {
        self.wraps && !self.inserts && !self.colored
    }

    /// Draws a character of `width` columns where `vt100` alone would do it
    /// wrong, so this makes room for it first, and colors the rest of a line
    /// that it scrolls in.
    fn draw_in_room(&mut self, character: char, width: u16) {
        if width == 0 || self.draws_plainly() {
            return self.pending.push(character);
        }
        self.flush();
        let columns = self.columns();
        let column = self.model.screen().cursor_position().1;
        // `vt100` draws nothing that is wider than the screen.
        let wraps = self.wraps && width <= columns && column + width > columns;
        let scrolls = wraps && self.row() == self.margins().1;
        if self.make_room(width) {
            self.pending.push(character);
            if scrolls && self.colored {
                push(&mut self.pending, format_args!("{ERASES}\x1b[K{ERASED}"));
            }
        }
    }

    /// Draws a character so many times more.
    fn repeat(&mut self, character: char, count: u16) {
        let width = width(&character.to_string());
        // Once it has filled the screen, and then scrolled all of that out, a
        // whole line more changes nothing.
        let (rows, columns) = self.model.screen().size();
        let line = u32::from((columns.get() / width).max(1));
        let full = line * (2 * u32::from(rows.get()) + 1);
        let count = u32::from(count);
        for _ in 0..count.min(full + count.saturating_sub(full) % line) {
            self.draw_in_room(character, width);
        }
        // A few bytes can ask for a whole screen, which mustn't pile up.
        self.flush();
    }

    /// Makes room for a character of `width` columns, or returns whether it
    /// has none.
    fn make_room(&mut self, width: u16) -> bool {
        self.flush();
        let columns = self.model.screen().size().1;
        let (row, mut column) = self.model.screen().cursor_position();
        if !self.wraps {
            // It replaces the last one, and xterm draws no half of a wide one.
            column = column.min(columns.get() - 1);
            if column + width > columns.get() {
                // It still ends the wait for a wrap.
                self.settle();
                return false;
            }
            push(&mut self.pending, format_args!("\x1b[{}G", column + 1));
        }
        if !self.inserts || width > columns.get() {
            return true;
        }
        if column + width <= columns.get() {
            self.shift(width, '@');
        } else if row + 1 != self.margins().1 {
            // It wraps to the start of the next line, which makes room before
            // that. The end of the scroll region gets a new line.
            let cursor = self.cursor();
            self.pending.push_str("\r\x1b[B");
            self.shift(width, '@');
            self.move_to(cursor);
        }
        true
    }

    /// The normal or the alternate screen, once `model` has read everything.
    fn screen(&self, index: usize) -> vt100::Screen {
        let mut model = vt100::Parser::default();
        *model.screen_mut() = self.model.screen().clone();
        model.process(["\x1b[?47l", "\x1b[?47h"][index].as_bytes());
        model.screen().clone()
    }

    /// Whether the alternate screen holds something while the normal one is
    /// in use. What was shown after 1049 doesn't count, because a harness
    /// that uses it comes back with it, which clears that screen.
    fn keeps_alternate(&self) -> bool {
        self.entered != 1049 || self.saved[1].is_some() || self.flags[1] != [0]
    }

    /// Draws the normal or the alternate screen, with its keyboard flags and
    /// its saved cursor, in a terminal that is [`PLAIN`] and shows it.
    /// Returns whether it saved a cursor, which leaves the terminal's own
    /// where that one is.
    fn draw(&self, out: &mut String, index: usize) -> bool {
        let screen = &self.screen(index);
        let mut model = vt100::Parser::default();
        *model.screen_mut() = screen.clone();
        if screen.cursor_position().1 == self.columns() {
            // `vt100` can draw a cursor that waits with a backspace, which
            // goes one column too far in another terminal. `drawn` places it.
            model.process(b"\r");
        }
        out.push_str(&model.screen().contents_formatted());
        push_flags(out, &self.flags[index]);
        let Some(saved) = self.saved_cursor(index) else {
            return false;
        };
        // Its row can be outside the scroll region by now, so no region is
        // set.
        place(out, &saved, screen, None, "");
        out.push_str("\x1b7");
        true
    }

    /// Moves the cursor of `model` to `cursor`, on the screen in use, which
    /// gets the scroll region too.
    fn move_to(&mut self, cursor: Cursor) {
        self.flush();
        self.origin = cursor.origin;
        self.sets = cursor.sets;
        let mut placed = PLAIN.to_owned();
        // `vt100` goes above the scroll region with `CSI d`.
        let stray = "\x1b[?6h\x1b[d";
        let screen = self.model.screen();
        place(&mut placed, &cursor, screen, self.region, stray);
        self.pending = placed;
        self.flush();
    }

    /// The cursor to save on a screen in a new terminal. Only restoring a
    /// cursor brings one above the scroll region in origin mode, and the other
    /// screen can have saved it. With the alternate screen in use, restoring it
    /// there takes a second switch to that screen, and tmux clears it then. With
    /// the normal one in use, it takes a drawing order of its own. So the screen
    /// in use saves it too.
    fn saved_cursor(&self, index: usize) -> Option<Cursor> {
        let (cursor, saved) = (self.cursor(), self.saved[index].clone());
        let strays = |cursor: &Cursor| cursor.strays(self.region);
        if index == self.active() && strays(&cursor) && !saved.as_ref().is_some_and(strays) {
            return Some(cursor);
        }
        saved
    }

    fn save_cursor(&mut self) {
        self.flush();
        self.saved[self.active()] = Some(self.cursor());
    }

    fn restore_cursor(&mut self) {
        self.flush();
        let saved = self.saved[self.active()].clone();
        self.move_to(saved.unwrap_or_default());
    }

    /// Switches to the alternate screen by `mode`, which saves the cursor
    /// first and clears that screen if it is 1049. Clearing ends the wait for
    /// a wrap, as any erase does.
    fn enter(&mut self, mode: u16) {
        if mode == 1049 {
            self.save_cursor();
            self.settle();
        }
        self.flush();
        let cursor = self.cursor();
        if self.active() == 0 {
            self.entered = mode;
        }
        self.pending.push_str(match mode {
            // `vt100` clears it with no color.
            1049 => "\x1b[?1049h\x1b[24;27m\x1b[2J",
            _ => "\x1b[?47h",
        });
        self.move_to(cursor);
    }

    /// Switches to the normal screen by `mode`, which clears the alternate
    /// one first if it is 1047, which ends the wait for a wrap, and then
    /// restores the cursor if it is 1049.
    fn leave(&mut self, mode: u16) {
        self.flush();
        if self.active() == 1 {
            if mode == 1047 {
                self.settle();
                self.pending.push_str("\x1b[2J");
                self.flush();
            }
            let cursor = self.cursor();
            self.pending.push_str("\x1b[?47l");
            self.move_to(cursor);
        }
        if mode == 1049 {
            self.restore_cursor();
        }
    }

    /// Turns a private mode on or off.
    fn set_mode(&mut self, mode: &[u16], on: bool) {
        match (mode, on) {
            ([mode @ (47 | 1047 | 1049)], true) => self.enter(*mode),
            ([mode @ (47 | 1047 | 1049)], false) => self.leave(*mode),
            ([1048], true) => self.save_cursor(),
            ([1048], false) => self.restore_cursor(),
            ([1004], _) => self.focus = on,
            ([7], _) => self.wraps = on,
            ([1007], _) => self.alternate_scroll = Some(on),
            ([2031], _) => self.color_scheme = on,
            ([mode @ (1005 | 1006 | 1015 | 1016)], true) => self.mouse = Some(*mode),
            ([mode @ (1005 | 1006 | 1015 | 1016)], false) => {
                self.mouse = self.mouse.filter(|encoding| encoding != mode);
            }
            _ => {
                if mode == [6] {
                    self.origin = on;
                }
                self.pass("?", [mode], if on { 'h' } else { 'l' });
            }
        }
    }

    /// Sets the scroll region, unless `top` isn't above `bottom`, and moves
    /// the cursor home. For either, 0 is the edge of the screen.
    fn set_region(&mut self, top: u16, bottom: u16) {
        let rows = self.model.screen().size().0.get();
        let top = top.max(1);
        let bottom = if bottom == 0 { rows } else { bottom.min(rows) };
        if top < bottom {
            self.region = ((top, bottom) != (1, rows)).then_some((top, bottom));
            push(
                &mut self.pending,
                format_args!("\x1b[{top};{bottom}r\x1b[H"),
            );
        }
    }

    /// Resets what `CSI ! p` does. It resets the keyboard flags of both
    /// screens in kitty, and focus reports stay on in xterm.
    fn soft_reset(&mut self) {
        self.flush();
        let (row, column) = self.model.screen().cursor_position();
        self.region = None;
        (self.wraps, self.inserts) = (true, false);
        self.saved[self.active()] = None;
        self.flags = [vec![0], vec![0]];
        self.other_keys = 0;
        self.move_to(Cursor {
            row,
            column,
            ..Cursor::default()
        });
        self.pending.push_str("\x1b[?25h\x1b[?1l\x1b>");
    }

    /// Reads [`WIDENS`]. A character in the last column has no room to become
    /// wide, so it moves to the next line. If that scrolls, `vt100` 0.18.1
    /// moves another cell, and can panic later, so it gets the character
    /// where it fits instead. On a screen of one column, or with autowrap off,
    /// that is nowhere, and the character stays as it is.
    fn widen(&mut self) {
        self.flush();
        let screen = self.model.screen();
        let columns = screen.size().1;
        let (row, column) = screen.cursor_position();
        if column == columns.get()
            && let Some(cell) = screen.cell(row, column - 1)
        {
            let emoji = format!("{}{WIDENS}", cell.contents());
            if width(&emoji) > 1 {
                if columns > NonZeroU16::MIN && self.wraps {
                    self.settle();
                    self.pending.push_str("\x1b[X\r");
                    self.index();
                    self.pending.push_str(&emoji);
                }
                return;
            }
        }
        self.pending.push(WIDENS);
    }

    /// The keyboard flags of the screen in use.
    fn flags(&mut self) -> &mut Vec<u16> {
        self.flush();
        let active = self.active();
        &mut self.flags[active]
    }

    /// Lets `model` read a control sequence as it came. `before` and `last`
    /// are what comes before and after its parameters.
    fn pass<'a>(
        &mut self,
        before: &str,
        params: impl IntoIterator<Item = &'a [u16]>,
        last: impl std::fmt::Display,
    ) {
        push(&mut self.pending, format_args!("\x1b[{before}"));
        for (index, param) in params.into_iter().enumerate() {
            if index > 0 {
                self.pending.push(';');
            }
            for (index, part) in param.iter().enumerate() {
                let colon = if index > 0 { ":" } else { "" };
                push(&mut self.pending, format_args!("{colon}{part}"));
            }
        }
        push(&mut self.pending, format_args!("{last}"));
    }
}

impl Perform for State {
    fn print(&mut self, character: char) {
        if character == WIDENS {
            return self.widen();
        }
        let set = self.sets.names[usize::from(self.sets.shifted)];
        let character = match character {
            '_'..='~' if set == b'0' => GRAPHICS[character as usize - '_' as usize],
            _ => character,
        };
        let width = match character {
            // Measuring is slow, and most are these.
            ' '..='~' => 1,
            _ => width(&character.to_string()),
        };
        if width > 0 {
            self.last = Some(character);
        }
        self.draw_in_room(character, width);
    }

    fn execute(&mut self, control: u8) {
        self.last = None;
        match control {
            b'\t' => self.tab(1, true),
            b'\n' | 0x0b | 0x0c => self.index(),
            0x08 => {
                self.settle();
                self.pending.push('\x08');
            }
            0x0e => self.sets.shifted = true,
            0x0f => self.sets.shifted = false,
            _ => self.pending.push(control.into()),
        }
    }

    fn osc_dispatch(&mut self, _params: &[&[u8]], _bel_terminated: bool) {
        self.last = None;
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, last: u8) {
        self.last = None;
        match (intermediates, last) {
            ([], b'7') => self.save_cursor(),
            ([], b'8') => self.restore_cursor(),
            ([], b'c') => {
                let (rows, columns) = self.model.screen().size();
                *self = State::new(rows, columns);
            }
            ([], b'D') => self.index(),
            ([], b'M') => {
                self.settle();
                if self.row() == self.margins().0 {
                    self.scroll(1, 'T');
                } else {
                    self.move_up(1);
                }
            }
            ([], b'E') => {
                self.pending.push('\r');
                self.index();
            }
            ([], b'H') => {
                let column = self.column();
                self.stops.set(column, true);
            }
            ([], _) => push(&mut self.pending, format_args!("\x1b{}", char::from(last))),
            ([b'('], _) => self.sets.names[0] = last,
            ([b')'], _) => self.sets.names[1] = last,
            _ => {}
        }
    }

    /// `_ignore` says that some of the sequence didn't fit. The parameters
    /// that did still count, as in `vt100`.
    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, last: char) {
        // A parameter that isn't there is 0, as an empty one is.
        let param = |index| params.iter().nth(index).map_or(0, |param| param[0]);
        let count = param(0).max(1);
        let drawn = self.last.take();
        match (intermediates, last) {
            ([], '@' | 'C' | 'D' | 'P' | 'X' | 'a') => self.settle(),
            // The rest erase nothing on the screen, and the wrap outlasts them.
            ([] | b"?", 'J' | 'K') if param(0) <= 2 => self.settle(),
            ([], 'E' | 'F') => self.pending.push('\r'),
            _ => {}
        }
        match (intermediates, last) {
            (b"?", 'h' | 'l') => {
                for mode in params {
                    self.set_mode(mode, last == 'h');
                }
            }
            ([], 'h' | 'l') => {
                if params.iter().any(|mode| mode == [4]) {
                    self.inserts = last == 'h';
                }
            }
            ([], '@' | 'P') => self.shift(count, last),
            ([], 'A' | 'F') => self.move_up(count),
            ([], 'B' | 'E') => self.move_down(count),
            ([], 'L' | 'M') => {
                if self.scrolls() {
                    // xterm goes to the first column, and `vt100` stays.
                    self.pending.push('\r');
                    self.scroll(count, last);
                }
            }
            ([], 'S' | 'T') => self.scroll(count, last),
            // `vt100` knows it as `CSI C`.
            ([], 'a') => self.pass("", params, 'C'),
            ([], 'd') => {
                let (above, last) = self.bounds();
                self.move_to_row(above.saturating_add(count).min(last));
            }
            ([], 'e') => {
                let (row, (_, last)) = (self.row(), self.bounds());
                self.move_to_row(row.saturating_add(count).min(last));
            }
            ([], 'I') => self.tab(count, true),
            ([], 'Z') => self.tab(count, false),
            ([], 'g') if param(0) == 0 => {
                let column = self.column();
                self.stops.set(column, false);
            }
            ([], 'g') if param(0) == 3 => {
                self.stops = Stops {
                    cleared: true,
                    changed: BTreeSet::new(),
                };
            }
            (b"?", 'W') if param(0) == 5 => self.stops = Stops::default(),
            ([], 'b') => {
                if let Some(character) = drawn {
                    self.repeat(character, count);
                }
            }
            ([], 'r') => self.set_region(param(0), param(1)),
            // With a parameter, these are other sequences.
            ([], 's') if params.len() == 1 && param(0) == 0 => self.save_cursor(),
            ([], 'u') if params.len() == 1 && param(0) == 0 => self.restore_cursor(),
            (b"!", 'p') => self.soft_reset(),
            (b">", 'u') => {
                let flags = self.flags();
                if flags.len() == MAX_FLAGS {
                    flags.remove(0);
                }
                flags.push(param(0));
            }
            (b"<", 'u') => {
                let flags = self.flags();
                flags.truncate(flags.len().saturating_sub(param(0).max(1).into()));
                if flags.is_empty() {
                    flags.push(0);
                }
            }
            (b"=", 'u') => {
                if let Some(flags) = self.flags().last_mut() {
                    match param(1) {
                        0 | 1 => *flags = param(0),
                        2 => *flags |= param(0),
                        3 => *flags &= !param(0),
                        _ => {}
                    }
                }
            }
            (b">", 'm') if param(0) == 4 => self.other_keys = param(1),
            // With no parameters, this resets each of xterm's key options.
            (b">", 'm') if param(0) == 0 && params.len() == 1 => self.other_keys = 0,
            (b">", 'n') if param(0) == 4 => self.other_keys = 0,
            ([], 'm') => {
                self.pass("", params, last);
                self.flush();
            }
            ([], _) => self.pass("", params, last),
            (b"?", _) => self.pass("?", params, last),
            (b" ", _) => self.pass("", params, format_args!(" {last}")),
            // `vt100` knows no others.
            _ => {}
        }
    }
}

/// A sequence that the output has begun and not ended. A filter passes every
/// sequence whole but an OSC, which goes on for as long as its sender likes.
#[derive(Default)]
struct Unfinished {
    reading: Reading,
    begun: String,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Reading {
    #[default]
    Text,
    /// After `ESC`, and any controls that follow it.
    Escape,
    /// In an OSC, which `BEL` ends too.
    Osc,
}

impl Unfinished {
    fn follow(&mut self, output: &[u8]) {
        // What isn't UTF-8 is an 8-bit control, which means nothing here.
        for character in String::from_utf8_lossy(output).chars() {
            self.read(character);
        }
    }

    fn read(&mut self, character: char) {
        let byte = u8::try_from(character).unwrap_or(u8::MAX);
        self.reading = match (self.reading, byte) {
            (_, ESC) => {
                self.begun.clear();
                Reading::Escape
            }
            (_, CAN | SUB) | (Reading::Osc, BEL) | (Reading::Text, _) => Reading::Text,
            // The terminal does what the control says, and reads on.
            (Reading::Escape, 0..0x20 | DEL) => return,
            (Reading::Escape, b']') => Reading::Osc,
            (Reading::Escape, _) => Reading::Text,
            (Reading::Osc, _) => Reading::Osc,
        };
        // One more than fits says that it was too long.
        if self.reading != Reading::Text && self.begun.len() <= MAX_STRING {
            self.begun.push(character);
        }
    }

    /// What begins the sequence on another terminal, so that the rest of it
    /// ends it there. Nothing shows for the rest of one that was too long,
    /// because no terminal has an OSC 9999.
    fn begun(&self) -> &str {
        match self.reading {
            Reading::Text => "",
            Reading::Osc if self.begun.len() > MAX_STRING => "\x1b]9999;",
            _ => &self.begun,
        }
    }
}

/// How many columns `text` takes, which is one character and what combines
/// with it.
fn width(text: &str) -> u16 {
    // Two columns have room for any.
    let two = NonZeroU16::MIN.saturating_add(1);
    let mut alone = vt100::Parser::new(NonZeroU16::MIN, two, 0);
    alone.process(text.as_bytes());
    alone.screen().cursor_position().1
}

/// Sets the scroll `region`, then puts the cursor at `cursor`, in a terminal
/// that is [`PLAIN`] and shows `screen`. `stray` brings it above that region in
/// origin mode, if it belongs there.
fn place(
    out: &mut String,
    cursor: &Cursor,
    screen: &vt100::Screen,
    region: Option<(u16, u16)>,
    stray: &str,
) {
    let (rows, columns) = screen.size();
    // Origin mode goes no further than the last line of the region.
    let end = region
        .filter(|_| cursor.origin)
        .map_or(rows.get(), |(_, bottom)| bottom);
    let mut row = cursor.row.min(end - 1);
    let mut column = cursor.column.min(columns.get() - 1);
    // Only drawing the last character of the row again leaves the cursor
    // past it, so that the next one wraps.
    let mut last = String::new();
    if cursor.column >= columns.get() {
        let cell = |column| screen.cell(row, column);
        if column > 0 && cell(column).is_some_and(vt100::Cell::is_wide_continuation) {
            column -= 1;
        }
        let mut drawn = screen.rows_formatted(column, columns.get() - column);
        last.push_str("\x1b[m");
        last.push_str(&drawn.nth(row.into()).unwrap_or_default());
        if !cell(column).is_some_and(vt100::Cell::has_contents) {
            // An erased cell shows no underline and isn't inverse, but a
            // space would be.
            last.push_str("\x1b[24;27m ");
        }
    }
    if let Some((top, bottom)) = region {
        push(out, format_args!("\x1b[{top};{bottom}r"));
    }
    if cursor.strays(region) {
        // `CSI H` would stay in the region.
        push(out, format_args!("{stray}\x1b[{rows}A\x1b[{}G", column + 1));
        if row > 0 {
            push(out, format_args!("\x1b[{row}B"));
        }
    } else {
        if cursor.origin {
            out.push_str("\x1b[?6h");
            row = row.saturating_sub(region.map_or(0, |(top, _)| top - 1));
        }
        push(out, format_args!("\x1b[{};{}H", row + 1, column + 1));
    }
    if !cursor.wraps {
        out.push_str("\x1b[?7l");
    }
    out.push_str(&last);
    out.push_str(&cursor.attributes);
    for (slot, name) in ['(', ')'].into_iter().zip(cursor.sets.names) {
        if name != b'B' {
            push(out, format_args!("\x1b{slot}{}", char::from(name)));
        }
    }
    if cursor.sets.shifted {
        out.push('\x0e');
    }
}

/// The sequences that give a screen its keyboard `flags`.
fn push_flags(out: &mut String, flags: &[u16]) {
    for (index, flags) in flags.iter().enumerate() {
        match index {
            0 if *flags == 0 => {}
            0 => push(out, format_args!("\x1b[={flags};1u")),
            _ => push(out, format_args!("\x1b[>{flags}u")),
        }
    }
}

fn push(out: &mut String, sequence: std::fmt::Arguments) {
    out.write_fmt(sequence)
        .expect("writing to a string never fails");
}
