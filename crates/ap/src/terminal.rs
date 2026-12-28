//! Your terminal, as an interactive run's harness has left it, so that
//! another one can be brought to the same state.
//!
//! `vt100` models the text, how each cell is drawn, the cursor, and some of
//! the modes. It drops the rest: it ignores the character sets, the keyboard
//! modes, and the screens of modes 1047 and 1048, and it gives out neither
//! the scroll region nor the saved cursors. So [`Terminal`] reads the output
//! first, with the parser that `vt100` uses. It keeps what `vt100` drops, and
//! passes the rest on in terms that `vt100` knows.
//!
//! Where terminals differ, this does what xterm does. Its two screens share
//! the cursor, the scroll region, and the character sets, and each has its
//! own saved cursor. Each has its own kitty keyboard flags too, as that
//! protocol says.

use std::fmt::Write;
use std::num::NonZeroU16;

use vte::{Params, Perform};

const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const DEL: u8 = 0x7f;
/// The 8-bit form of what ends a string, U+009C.
const ST: u8 = 0x9c;

/// How much is kept of a string that hasn't ended. A longer one, such as an
/// image, can't be shown whole.
const MAX_STRING: usize = 8 * 1024;

/// How many keyboard flags each screen holds, as in kitty. One more drops
/// the oldest.
const MAX_FLAGS: usize = 8;

/// Shows the character before it as an emoji, which can make it wide.
const WIDENS: char = '\u{fe0f}';

/// Turns off origin mode, the scroll region, and the character sets.
const PLAIN: &str = "\x1b[?6l\x1b[r\x1b(B\x1b)B\x0f";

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
            state.saved.clone().map(Option::unwrap_or_default),
            (state.flags.clone(), state.other_keys, state.focus),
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
        if active == 1 {
            let saved = state.draw(&mut drawn, 0);
            push(&mut drawn, format_args!("\x1b[?{}h", state.entered));
            if saved {
                drawn.push_str(PLAIN);
            }
        } else if state.keeps_alternate() {
            // Leaving with 1047 would clear what this draws.
            let mode = if state.entered == 1049 { 1049 } else { 47 };
            push(&mut drawn, format_args!("\x1b[?{mode}h"));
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
        // Otherwise the cursor is where drawing the screen left it.
        if saved || state.region.is_some() || cursor.origin || cursor.sets != Sets::default() {
            place(&mut drawn, &cursor, screen, state.region);
        }
        drawn.push_str(&screen.input_mode_formatted());
        if state.other_keys != 0 {
            push(&mut drawn, format_args!("\x1b[>4;{}m", state.other_keys));
        }
        if state.focus {
            drawn.push_str("\x1b[?1004h");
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
    sets: Sets,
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
            sets: Sets::default(),
        }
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

impl State {
    fn new(rows: NonZeroU16, columns: NonZeroU16) -> State {
        State {
            model: vt100::Parser::new(rows, columns, 0),
            pending: String::new(),
            region: None,
            origin: false,
            sets: Sets::default(),
            entered: 1049,
            saved: [None, None],
            flags: [vec![0], vec![0]],
            other_keys: 0,
            focus: false,
        }
    }

    /// Lets `model` read what it hasn't, before anything asks it.
    fn flush(&mut self) {
        self.model.process(self.pending.as_bytes());
        self.pending.clear();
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
            sets: self.sets,
        }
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
        let contents = screen.contents_formatted();
        out.push_str(&contents);
        push_flags(out, &self.flags[index]);
        // `vt100` can save a cursor of its own to draw the screen. To restore
        // one that was never saved goes home, so home is saved over it.
        let home = contents.contains("\x1b7").then(Cursor::default);
        let Some(saved) = self.saved[index].as_ref().or(home.as_ref()) else {
            return false;
        };
        // Its row can be outside the scroll region by now, so no region is
        // set.
        place(out, saved, screen, None);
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
        place(&mut placed, &cursor, self.model.screen(), self.region);
        self.pending = placed;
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
    /// first and clears that screen if it is 1049.
    fn enter(&mut self, mode: u16) {
        self.flush();
        let cursor = self.cursor();
        if mode == 1049 {
            self.save_cursor();
        }
        if self.active() == 0 {
            self.entered = mode;
        }
        self.pending.push_str(match mode {
            1049 => "\x1b[?1049h",
            _ => "\x1b[?47h",
        });
        self.move_to(cursor);
    }

    /// Switches to the normal screen by `mode`, which clears the alternate
    /// one first if it is 1047, and then restores the cursor if it is 1049.
    fn leave(&mut self, mode: u16) {
        self.flush();
        if self.active() == 1 {
            let cursor = self.cursor();
            if mode == 1047 {
                self.pending.push_str("\x1b[2J");
            }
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
    /// where it fits instead. On a screen of one column, that is nowhere, and
    /// the character stays as it is.
    fn widen(&mut self) {
        self.flush();
        let screen = self.model.screen();
        let columns = screen.size().1;
        let (row, column) = screen.cursor_position();
        if column == columns.get()
            && let Some(cell) = screen.cell(row, column - 1)
        {
            let emoji = format!("{}{WIDENS}", cell.contents());
            // Two columns have room for it.
            let two = NonZeroU16::MIN.saturating_add(1);
            let mut alone = vt100::Parser::new(NonZeroU16::MIN, two, 0);
            alone.process(emoji.as_bytes());
            if alone.screen().cell(0, 0).is_some_and(vt100::Cell::is_wide) {
                if columns > NonZeroU16::MIN {
                    let moved = format_args!("\x1b[{columns}G\x1b[X\r\n{emoji}");
                    push(&mut self.pending, moved);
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
        self.pending.push(match character {
            '_'..='~' if set == b'0' => GRAPHICS[character as usize - '_' as usize],
            _ => character,
        });
    }

    fn execute(&mut self, control: u8) {
        match control {
            0x0e => self.sets.shifted = true,
            0x0f => self.sets.shifted = false,
            _ => self.pending.push(control.into()),
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, last: u8) {
        match (intermediates, last) {
            ([], b'7') => self.save_cursor(),
            ([], b'8') => self.restore_cursor(),
            ([], b'c') => {
                let (rows, columns) = self.model.screen().size();
                *self = State::new(rows, columns);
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
        match (intermediates, last) {
            (b"?", 'h' | 'l') => {
                for mode in params {
                    self.set_mode(mode, last == 'h');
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
            ([], _) => self.pass("", params, last),
            (b"?", _) => self.pass("?", params, last),
            (b" ", _) => self.pass("", params, format_args!(" {last}")),
            // `vt100` knows no others.
            _ => {}
        }
    }
}

/// A sequence that the output has begun and not ended. A filter passes a
/// control sequence or an image for kitty whole, and no other APC, SOS, or PM.
/// But an OSC or a DCS goes on for as long as its sender likes, and the byte
/// that names a character set can come later.
#[derive(Default)]
struct Unfinished {
    reading: Reading,
    begun: String,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Reading {
    #[default]
    Text,
    /// After `ESC`, and what may come between it and the last byte.
    Escape,
    /// In an OSC, which `BEL` ends too.
    Osc,
    Dcs,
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
            (_, CAN | SUB | ST) | (Reading::Osc, BEL) | (Reading::Text, _) => Reading::Text,
            // The terminal does what the control says, and reads on.
            (Reading::Escape, 0..0x20 | DEL) => return,
            (Reading::Escape, 0x20..0x30) => Reading::Escape,
            (Reading::Escape, _) if self.begun.len() > 1 => Reading::Text,
            (Reading::Escape, b']') => Reading::Osc,
            (Reading::Escape, b'P') => Reading::Dcs,
            (Reading::Escape, _) => Reading::Text,
            (string, _) => string,
        };
        // One more than fits says that it was too long.
        if self.reading != Reading::Text && self.begun.len() <= MAX_STRING {
            self.begun.push(character);
        }
    }

    /// What begins the sequence on another terminal, so that the rest of it
    /// ends it there. Nothing shows for the rest of a string that was too
    /// long, because no terminal has an OSC 9999, or a DCS that is only `z`.
    fn begun(&self) -> &str {
        match self.reading {
            Reading::Text => "",
            Reading::Osc if self.begun.len() > MAX_STRING => "\x1b]9999;",
            Reading::Dcs if self.begun.len() > MAX_STRING => "\x1bPz",
            _ => &self.begun,
        }
    }
}

/// Sets the scroll `region`, then puts the cursor at `cursor`, in a terminal
/// that is [`PLAIN`] and shows `screen`.
fn place(out: &mut String, cursor: &Cursor, screen: &vt100::Screen, region: Option<(u16, u16)>) {
    let (rows, columns) = screen.size();
    let mut row = cursor.row.min(rows.get() - 1);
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
        if cursor.origin {
            row = row.saturating_sub(top - 1);
        }
    }
    if cursor.origin {
        out.push_str("\x1b[?6h");
    }
    push(out, format_args!("\x1b[{};{}H", row + 1, column + 1));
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
