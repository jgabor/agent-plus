//! Removes what guest output must not do to the user's terminal.
//!
//! The guest chooses every byte, so this reads them the way a terminal does:
//! in UTF-8, with 7-bit and 8-bit introducers, and with control characters
//! allowed inside a sequence. It removes clipboard access (OSC 52 and 5522,
//! the clipboard keys of iTerm2's OSC 1337, and mintty's OSC 7721, which copies
//! the title that the guest set), the title reports (CSI 20 t and CSI 21 t),
//! DECRQSS, and kitty's color control (OSC 21), whose replies can echo what the
//! guest sent. It also removes every DCS whose final byte is
//! `@`, which kitty reads as its own commands, such as remote control, and the
//! Linux console's palette sequences (`ESC ] P` and `ESC ] R`), which could
//! hide a question of `ap`'s.
//! It keeps the terminal in UTF-8, by removing every `ESC %` sequence except
//! `ESC % G`, because some of them select another coding system, and every OSC
//! 701 except a query that BEL or `ESC \` ends, because mintty and rxvt-unicode
//! take a locale from it. It removes every OSC 50, 60, 710, 7770, and 7777 but
//! such a query too, because xterm and rxvt-unicode take a font from 50 and 710,
//! Contour a font and its size from 60, and mintty a font size from the others,
//! which could hide a question of `ap`'s. So could the scrolling that OSC 720
//! and 721 do on rxvt-unicode, so it removes both, and OSC 5379 to 5383, which
//! mlterm takes its own commands from. It removes any OSC that starts with a
//! character past ASCII, which Contour can read as one of these codes.
//! It removes DECDMAC, because a macro can hold any of these in hexadecimal, and
//! DECUDK, because xterm, Contour, and Tera Term type the text that it gives a
//! function key when the user presses that key, even after the run. It removes
//! every `DCS $ p`, because Contour switches to the profile that it names.
//! It removes a `CSI ? h` that sets mode 38, because xterm and mintty then draw
//! text as a Tektronix terminal does, which could hide a question too. It removes
//! RS, because Tera Term has more ways into that mode, and `ap`'s next sequence
//! ends it there unless RS and another character came first. It removes SYN,
//! because rxvt-unicode reads the byte after one in a string on its own, and so
//! splits a character that this reads whole. It writes an 8-bit control that came
//! as a UTF-8 character in its 7-bit form, because Tera Term reads it as the C0
//! control 0x80 below it, and so U+009B as ESC.
//! It removes every CSI that ends in `i`, because mlterm and xterm save the
//! screen to a file for some, and rxvt-unicode sends what follows `CSI 5 i` to a
//! print command, a question included.
//! It removes `ESC }`, because Terminology takes a command from the text up to the
//! next NUL, such as one that opens a file on the host. That text passes, as other
//! terminals show it.
//! It removes ENQ, CSI 1337 n, and DCS 1000 p and 2000 p, which some terminals
//! reply to with text that no sequence frames, so that it looks typed, and
//! `ESC SP G` and DECSCL, which can make a terminal reply with 8-bit controls,
//! which look like the coordinates in a mouse report.
//! It removes an image for kitty (`ESC _ G`) that names a file or shared memory,
//! which the terminal would look up on the host, and every OSC 20, which names a
//! file for mlterm and rxvt-unicode to open as a background picture. It removes
//! an image for iTerm2 (OSC 1337) that has a name, because mlterm writes it over
//! its own configuration file of that name and then deletes that file. It removes
//! every other APC, SOS, and PM string, because Ghostty reads all three as an
//! APC, and in one it drops some characters past ASCII and takes others for 8-bit
//! controls.
//!
//! It removes a DCS, and an ESC with intermediates such as `ESC (`, that holds
//! a character past ASCII. WezTerm and Ghostty read those a byte at a time, and
//! one byte of the character can be an 8-bit control.
//!
//! A sequence is held back until it can be judged, and a character until it
//! is whole. Nothing unfinished is written, so neither the other stream nor
//! the next prompt can complete it. A character that another byte cuts short
//! is written as U+FFFD, as a terminal shows it, and so is any other byte that
//! isn't UTF-8 or an 8-bit control. A terminal that drops such a byte would
//! join what is on each side of it.
//! An image for kitty or a DCS is held until it is whole. Once an OSC passes, its
//! body is read as ordinary output. A terminal ignores that body, and anything
//! that can end the string can start a new sequence, which is judged here the
//! same way.
//! Removing that sequence also removes what would have ended the string, so the
//! filter ends it.

const ENQ: u8 = 0x05;
const BEL: u8 = 0x07;
const SYN: u8 = 0x16;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ESC: u8 = 0x1b;
const RS: u8 = 0x1e;
const DEL: u8 = 0x7f;
const C1_DCS: u8 = 0x90;
const C1_CSI: u8 = 0x9b;
const C1_ST: u8 = 0x9c;
const C1_OSC: u8 = 0x9d;
const C1_SOS: u8 = 0x98;
const C1_PM: u8 = 0x9e;
const C1_APC: u8 = 0x9f;
/// More than any real introducer needs. Longer sequences are removed, so a
/// guest can't make the host hold an unbounded amount.
const MAX_HELD: usize = 256;
/// An image is held until it is whole. This is as much as kitty reads at once,
/// without the `ESC \` that ends it.
const MAX_IMAGE: usize = (1 << 20) - 2;
/// A DCS is held until it is whole too. This fits a Sixel image that fills a
/// large screen, which can't be sent in parts as an image for kitty can.
const MAX_DCS: usize = (16 << 20) - 2;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Ground,
    Escape,
    /// After `ESC` and an intermediate, as in `ESC (`, until the final byte.
    Intermediate,
    Csi,
    Osc,
    /// In an OSC 1337, reading the key that says what it does, and what follows
    /// an image's key until its data.
    OscKey,
    /// In an OSC that passes only as a query, until it is whole or anything else.
    Query,
    /// After `ESC _`, until the byte that says whether it is an image.
    Apc,
    /// In the keys of an image for kitty.
    Image,
    /// After the `;` that ends an image's keys.
    Payload,
    /// Saw ESC after a query, an image, or a DCS. Only `\` makes it whole.
    WholeEscape,
    /// After a removed `ESC ] P`, holding the digits that belong to it.
    Palette,
    Dcs,
    /// After the final byte of a DCS.
    DcsBody,
    /// Inside a removed string, until whatever ends it.
    Removing,
    /// Saw ESC while removing. `\` ends the string, and anything else starts
    /// a new escape.
    RemovingEscape,
}

/// The filter for one stream of output. State carries across calls, because
/// a sequence can span frames.
pub struct Filter {
    state: State,
    held: Vec<u8>,
    overflowed: bool,
    /// The terminal is inside a string that passed and hasn't ended.
    string_open: bool,
    /// The start of a UTF-8 character that isn't whole yet.
    character: Vec<u8>,
}

impl Default for Filter {
    fn default() -> Self {
        Filter {
            state: State::Ground,
            held: Vec::new(),
            overflowed: false,
            string_open: false,
            character: Vec::new(),
        }
    }
}

impl Filter {
    /// Takes the next bytes from the guest, and returns what may be written.
    pub fn push(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        for &byte in input {
            self.decode(byte, &mut out);
        }
        out
    }

    fn decode(&mut self, byte: u8, out: &mut Vec<u8>) {
        if self.character.is_empty() && byte.is_ascii() {
            self.byte(byte, out);
            return;
        }
        self.character.push(byte);
        match std::str::from_utf8(&self.character) {
            Ok(_) => {
                if let [0xc2, control @ ..=0x9f] = self.character[..] {
                    // U+0080 to U+009F are the C1 controls. Every terminal reads
                    // the 7-bit form the same way.
                    self.control1(control, &[ESC, control - 0x40], out);
                } else {
                    for index in 0..self.character.len() {
                        self.byte(self.character[index], out);
                    }
                }
                self.character.clear();
            }
            Err(error) if error.error_len().is_none() => {}
            Err(_) => {
                // What came before this byte could still have become a
                // character, so this byte is what cuts it short.
                let cut_short = self.character.len() > 1;
                self.character.clear();
                if !cut_short && byte <= 0x9f {
                    self.control1(byte, &[byte], out);
                    return;
                }
                for &replacement in "\u{fffd}".as_bytes() {
                    self.byte(replacement, out);
                }
                if cut_short {
                    self.decode(byte, out);
                }
            }
        }
    }

    /// An 8-bit control, which is written as `form`. It interrupts any sequence.
    fn control1(&mut self, control: u8, form: &[u8], out: &mut Vec<u8>) {
        if self.is_held_whole() {
            self.remove(out);
        } else if self.state != State::Ground {
            self.close_string(out);
        }
        let removing = matches!(self.state, State::Removing | State::RemovingEscape);
        self.discard();
        match control {
            C1_CSI => self.begin(State::Csi, form),
            C1_OSC => self.begin(State::Osc, form),
            C1_DCS => self.begin(State::Dcs, form),
            C1_APC => self.begin(State::Apc, form),
            C1_SOS | C1_PM => self.remove(out),
            C1_ST if removing => {}
            _ => {
                if control == C1_ST {
                    self.string_open = false;
                }
                out.extend_from_slice(form);
            }
        }
    }

    fn byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        if matches!(byte, ENQ | SYN | RS) {
            return;
        }
        if self.state == State::RemovingEscape {
            self.state = State::Ground;
            if byte == b'\\' {
                return;
            }
            self.begin(State::Escape, &[ESC]);
        }
        if self.state == State::WholeEscape {
            if byte == b'\\' {
                self.pass(out);
            } else {
                self.discard();
            }
            self.begin(State::Escape, &[ESC]);
        }
        if byte == ESC {
            if matches!(self.state, State::Removing) {
                self.state = State::RemovingEscape;
            } else if (matches!(self.state, State::Osc | State::Query) && is_query(&self.held))
                || (self.state == State::Image && names_nothing(&self.held))
                || matches!(self.state, State::Payload | State::DcsBody)
            {
                self.state = State::WholeEscape;
            } else if self.is_held_whole() {
                self.remove(out);
                self.state = State::RemovingEscape;
            } else {
                self.discard();
                self.begin(State::Escape, &[ESC]);
            }
            return;
        }
        if byte == CAN || byte == SUB {
            if self.state != State::Removing {
                out.push(byte);
                self.string_open = false;
            }
            self.discard();
            return;
        }
        if byte >= 0x80
            && matches!(
                self.state,
                State::Escape | State::Intermediate | State::Csi | State::Dcs
            )
        {
            // The character ends the sequence. None of it is written, because
            // kitty 0.32 and older can skip the character, and read what comes
            // before it with what follows it.
            self.close_string(out);
            self.discard();
        }
        match self.state {
            State::Ground => out.push(byte),
            State::Escape => self.escape(byte, out),
            State::Intermediate => self.intermediate(byte, out),
            State::Csi => self.csi(byte, out),
            State::Osc => self.osc(byte, out),
            State::OscKey => self.osc_key(byte, out),
            State::Query => self.query(byte, out),
            State::Apc => self.apc(byte, out),
            State::Image => self.image(byte, out),
            State::Payload | State::DcsBody => self.payload(byte, out),
            State::Palette => self.palette(byte, out),
            State::Dcs => self.dcs(byte, out),
            State::Removing => {
                if byte == BEL {
                    self.state = State::Ground;
                }
            }
            State::WholeEscape | State::RemovingEscape => unreachable!("handled above"),
        }
    }

    fn escape(&mut self, byte: u8, out: &mut Vec<u8>) {
        if is_ignored_inside(byte) {
            if !self.hold(byte) {
                self.discard();
            }
            return;
        }
        self.held.push(byte);
        match byte {
            b' '..=b'/' => self.state = State::Intermediate,
            b'[' => self.state = State::Csi,
            b']' => self.state = State::Osc,
            b'P' => self.state = State::Dcs,
            b'_' => self.state = State::Apc,
            b'X' | b'^' => self.remove(out),
            b'}' => {
                self.close_string(out);
                self.discard();
            }
            _ => self.pass(out),
        }
    }

    /// Passes only `ESC % G`, which selects UTF-8, any `ESC SP` sequence but
    /// `ESC SP G`, which selects 8-bit controls, and any other sequence.
    fn intermediate(&mut self, byte: u8, out: &mut Vec<u8>) {
        if is_ignored_inside(byte) || is_intermediate(byte) {
            self.hold_or_overflow(byte);
        } else if match &intermediates(&self.held)[..] {
            _ if self.overflowed => false,
            b"%" => byte == b'G',
            b" " => byte != b'G',
            [b'%' | b' ', ..] => false,
            _ => true,
        } {
            self.held.push(byte);
            self.pass(out);
        } else {
            self.close_string(out);
            self.discard();
        }
    }

    fn csi(&mut self, byte: u8, out: &mut Vec<u8>) {
        match byte {
            0x40..=0x7e => {
                self.held.push(byte);
                if self.overflowed || is_removed_csi(&self.held) {
                    self.close_string(out);
                    self.discard();
                } else {
                    self.pass(out);
                }
            }
            _ => self.hold_or_overflow(byte),
        }
    }

    fn osc(&mut self, byte: u8, out: &mut Vec<u8>) {
        // The Linux console doesn't end an empty OSC at BEL, so what came next
        // could still be a palette sequence.
        if matches!(byte, b'P' | b'R' | BEL) && is_empty_osc(&self.held) {
            self.close_string(out);
            self.discard();
            if byte == b'P' {
                self.state = State::Palette;
            }
            return;
        }
        // Contour takes the code of an OSC with no digits from its first byte, as
        // a signed number that it negates, so 0xC4 is 60 and 0xCC is 52.
        let starts_past_ascii = !byte.is_ascii() && is_empty_osc(&self.held);
        if starts_past_ascii || (byte.is_ascii_digit() && is_interrupted(&self.held)) {
            self.remove(out);
            return;
        }
        if byte != BEL && (is_ignored_inside(byte) || is_in_code(&self.held, byte)) {
            if !self.hold(byte) {
                self.remove(out);
            }
            return;
        }
        if is_removed(&self.held) {
            self.remove_from(byte, out);
        } else if matches!(code(&self.held), 50 | 60 | 701 | 710 | 7770 | 7777) {
            self.state = State::Query;
            self.query(byte, out);
        } else if code(&self.held) == 1337 {
            self.state = State::OscKey;
            self.osc_key(byte, out);
        } else {
            self.held.push(byte);
            self.pass(out);
        }
    }

    /// Passes the sequence as soon as its key can't be a clipboard key or an
    /// image's, and an image at the `:` before its data, so only a few bytes of a
    /// long one are ever held.
    fn osc_key(&mut self, byte: u8, out: &mut Vec<u8>) {
        if !self.hold(byte) {
            self.remove_from(byte, out);
            return;
        }
        if byte != BEL && is_ignored_inside(byte) {
            return;
        }
        let key = iterm2_key(&self.held);
        if ITERM2_CLIPBOARD_KEYS.contains(&&key[..]) {
            self.remove(out);
        } else if let Some(arguments) = key.strip_prefix(ITERM2_IMAGE_KEY) {
            // mlterm finds the name anywhere before the first `:`.
            if byte == BEL || arguments.ends_with(b"name=") {
                self.remove_from(byte, out);
            } else if byte == b':' {
                self.pass(out);
            }
        } else if !(ITERM2_CLIPBOARD_KEYS.iter().chain([&ITERM2_IMAGE_KEY]))
            .any(|k| k.starts_with(&key))
        {
            self.pass(out);
        }
    }

    /// Passes only a query, once BEL or `ESC \` ends it, because more after the
    /// query could set what it asks for. mintty reads on past an 8-bit ST.
    fn query(&mut self, byte: u8, out: &mut Vec<u8>) {
        match (self.held.last(), byte) {
            (_, BEL) if is_query(&self.held) => {
                self.held.push(byte);
                self.pass(out);
            }
            (Some(b'0'..=b'9'), b';') if code(&self.held) != 60 => self.held.push(byte),
            (Some(b';'), b'?') => self.held.push(byte),
            _ => self.remove_from(byte, out),
        }
    }

    fn apc(&mut self, byte: u8, out: &mut Vec<u8>) {
        if byte == b'G' {
            self.held.push(byte);
            self.state = State::Image;
        } else {
            self.remove_from(byte, out);
        }
    }

    fn image(&mut self, byte: u8, out: &mut Vec<u8>) {
        let ends_keys = byte == b';' && names_nothing(&self.held);
        let in_keys = byte.is_ascii_alphanumeric() || matches!(byte, b'=' | b',' | b'-');
        if !(ends_keys || in_keys) || !self.hold(byte) {
            self.remove_from(byte, out);
        } else if ends_keys {
            self.state = State::Payload;
        }
    }

    /// Reads what only `ESC \` ends, because Ghostty reads on past a BEL.
    fn payload(&mut self, byte: u8, out: &mut Vec<u8>) {
        if byte == BEL || !byte.is_ascii() || !self.hold(byte) {
            self.remove_from(byte, out);
        }
    }

    /// The Linux console ends the sequence at its seventh digit, or at the
    /// first character that is neither a digit nor a control.
    fn palette(&mut self, byte: u8, out: &mut Vec<u8>) {
        if is_ignored_inside(byte) {
            return;
        }
        if byte.is_ascii_hexdigit() {
            self.held.push(byte);
            if self.held.len() == 7 {
                self.discard();
            }
        } else {
            self.discard();
            out.push(byte);
        }
    }

    fn dcs(&mut self, byte: u8, out: &mut Vec<u8>) {
        match byte {
            0x40..=0x7e => {
                // kitty reads a DCS that starts with `@` as a command, and
                // older versions skipped any controls before it.
                let kitty = byte == b'@';
                let intermediates = intermediates(&self.held);
                let decrqss = byte == b'q' && intermediates == b"$";
                // Contour switches to the profile that this one names.
                let switches_profile = byte == b'p' && intermediates == b"$";
                // tmux's control mode, and iTerm2's helper for SSH.
                let control = byte == b'p'
                    && intermediates.is_empty()
                    && (parameters(&self.held).iter())
                        .any(|parameter| matches!(&parameter[..], b"1000" | b"2000"));
                // DECDMAC. The macro can hold any sequence in hexadecimal.
                let defines_macro = byte == b'z' && intermediates == b"!";
                // DECUDK. Contour reads one with two intermediates or more too.
                let programs_keys = byte == b'|';
                if kitty || decrqss || switches_profile || control || defines_macro || programs_keys
                {
                    self.remove(out);
                } else {
                    self.held.push(byte);
                    self.state = State::DcsBody;
                }
            }
            _ => {
                // kitty ends a DCS at BEL, here too.
                if byte == BEL || !self.hold(byte) {
                    self.remove_from(byte, out);
                }
            }
        }
    }

    /// Whether what is held is a string that passes only once it is whole.
    fn is_held_whole(&self) -> bool {
        matches!(
            self.state,
            State::Apc | State::Image | State::Payload | State::DcsBody
        )
    }

    fn begin(&mut self, state: State, introducer: &[u8]) {
        self.state = state;
        self.held.extend_from_slice(introducer);
    }

    /// Keeps a byte of the sequence, or returns false if there is no room. The
    /// few bytes that change the state are kept without asking, so the length
    /// can already be past the limit.
    fn hold(&mut self, byte: u8) -> bool {
        let limit = match self.state {
            State::DcsBody => MAX_DCS,
            _ if self.is_held_whole() => MAX_IMAGE,
            _ => MAX_HELD,
        };
        if self.held.len() >= limit {
            return false;
        }
        self.held.push(byte);
        true
    }

    /// Keeps a byte of a sequence that its final byte ends. One with no room for
    /// it is removed once that byte comes.
    fn hold_or_overflow(&mut self, byte: u8) {
        if !self.hold(byte) {
            self.held.clear();
            self.overflowed = true;
        }
    }

    fn pass(&mut self, out: &mut Vec<u8>) {
        // Only ST ends a string on every terminal. An extra one does nothing,
        // so BEL, which ends some strings and not others, doesn't count.
        if matches!(self.state, State::Osc | State::OscKey | State::Query) {
            self.string_open = true;
        } else if self.held == [ESC, b'\\'] {
            self.string_open = false;
        }
        out.append(&mut self.held);
        self.held.shrink_to(MAX_HELD);
        self.state = State::Ground;
    }

    fn discard(&mut self) {
        self.held.clear();
        self.held.shrink_to(MAX_HELD);
        self.overflowed = false;
        self.state = State::Ground;
    }

    fn close_string(&mut self, out: &mut Vec<u8>) {
        if self.string_open {
            self.string_open = false;
            out.extend_from_slice(&[ESC, b'\\']);
        }
    }

    fn remove(&mut self, out: &mut Vec<u8>) {
        self.close_string(out);
        self.discard();
        self.state = State::Removing;
    }

    /// Removes a string from `byte` on, which may be what ends it.
    fn remove_from(&mut self, byte: u8, out: &mut Vec<u8>) {
        self.remove(out);
        if byte == BEL {
            self.state = State::Ground;
        }
    }
}

/// C0 controls and DEL, which a terminal acts on or ignores without leaving
/// the sequence.
fn is_ignored_inside(byte: u8) -> bool {
    byte < 0x20 || byte == DEL
}

/// Whether nothing but controls follows the OSC's introducer.
fn is_empty_osc(held: &[u8]) -> bool {
    let last = held.iter().rfind(|byte| !is_ignored_inside(**byte));
    matches!(last, Some(&(b']' | C1_OSC)))
}

/// iTerm2 writes the clipboard for `Copy`, `CopyToClipboard`, and `EndCopy`,
/// and has no other key that starts with these.
const ITERM2_CLIPBOARD_KEYS: [&[u8]; 2] = [b"Copy", b"EndCopy"];

/// What starts an image, or another file. mlterm writes it to the file that it
/// names in the user's configuration, and then deletes that file.
const ITERM2_IMAGE_KEY: &[u8] = b"File=";

/// Real codes have no leading zeros. Terminals disagree on how to read them,
/// some taking a fixed number of digits, so any such code is removed.
fn is_removed(held: &[u8]) -> bool {
    let mut digits = held.iter().filter(|byte| byte.is_ascii_digit());
    let padded = digits.next() == Some(&b'0') && digits.next().is_some();
    padded
        || matches!(
            code(held),
            20 | 21 | 52 | 720 | 721 | 5379..=5383 | 5522 | 7721
        )
}

/// Whether a whole query is held, but for its end. Every one ends in `?` but
/// OSC 60, which Contour and xterm take as a query when nothing follows it.
fn is_query(held: &[u8]) -> bool {
    match held.last() {
        Some(b'?') => true,
        Some(b'0'..=b'9') => code(held) == 60 && !is_removed(held),
        _ => false,
    }
}

/// Whether `byte` goes on with the code. st reads the code with `atoi`, which
/// takes spaces and then one sign before the digits.
fn is_in_code(held: &[u8], byte: u8) -> bool {
    let started = held
        .iter()
        .any(|held| matches!(held, b'0'..=b'9' | b'+' | b'-'));
    byte.is_ascii_digit() || (!started && matches!(byte, b' ' | b'+' | b'-'))
}

/// Whether a control follows the code's first digit, so the next digit would
/// come after it. Real codes have none there. xterm skips the control, and
/// kitty and st stop reading the code at it, so any such code is removed.
fn is_interrupted(held: &[u8]) -> bool {
    held.iter()
        .skip_while(|byte| !byte.is_ascii_digit())
        .any(|byte| !byte.is_ascii_digit())
}

/// The code as a terminal's integer holds it, which wraps when the digits are
/// too many, and so can be a removed code after all. Contour 0.8.0 and older
/// keep 16 bits of it, and what wraps at 32 bits is the same in those.
fn code(held: &[u8]) -> u16 {
    let digits = held.iter().filter(|byte| byte.is_ascii_digit());
    let code = digits.fold(0u16, |code, digit| {
        code.wrapping_mul(10).wrapping_add(u16::from(digit - b'0'))
    });
    if held.contains(&b'-') {
        code.wrapping_neg()
    } else {
        code
    }
}

/// What follows the code and its `;`, without the controls a terminal skips.
/// mlterm needs no `;` there.
fn iterm2_key(held: &[u8]) -> Vec<u8> {
    let key: Vec<u8> = (held.iter().copied())
        .skip_while(|byte| !byte.is_ascii_digit())
        .skip_while(u8::is_ascii_digit)
        .filter(|byte| !is_ignored_inside(*byte) || *byte == BEL)
        .collect();
    key.strip_prefix(b";").unwrap_or(&key).to_vec()
}

/// Whether an image's keys are all ones that every terminal reads the same way,
/// and none of them names a file or shared memory. Only `t` can, and with `d`
/// the image is in the payload.
fn names_nothing(held: &[u8]) -> bool {
    let start = held.iter().position(|byte| *byte == b'G');
    let keys = &held[start.expect("the `G` was held") + 1..];
    keys.is_empty()
        || keys.split(|byte| *byte == b',').all(|pair| match pair {
            [b't', b'=', value @ ..] => value == b"d",
            [key, b'=', value @ ..] => {
                key.is_ascii_alphabetic() && !value.is_empty() && !value.contains(&b'=')
            }
            _ => false,
        })
}

/// Whether a whole CSI is a title report, iTerm2's query for its version,
/// DECSCL, which also says whether your terminal sends 8-bit controls, a DECSET
/// that can start Tektronix mode, or a command to print, whose intermediates
/// rxvt-unicode ignores. Contour ignores two intermediates or more, which matters
/// only for a title report.
fn is_removed_csi(held: &[u8]) -> bool {
    let (final_byte, body) = held.split_last().expect("a final byte was just held");
    match (final_byte, &intermediates(body)[..]) {
        (b't', [] | [_, _, ..]) => matches!(&parameters(body)[0][..], b"20" | b"21"),
        (b'n', b"") => parameters(body)
            .iter()
            .any(|parameter| parameter == b"1337"),
        (b'p', b"\"") => true,
        (b'h', b"") => body.contains(&b'?') && starts_tektronix(body),
        (b'i', _) => true,
        _ => false,
    }
}

/// As many modes as every terminal with Tektronix mode reads one by one. Tera
/// Term keeps 16, xterm 30, and mintty 32, and each reads digits after those as
/// more of the last one, so `3;8` there is 38.
const MAX_MODES: usize = 16;

/// Whether a DECSET can set mode 38. mintty takes the `?` anywhere, even between
/// two digits, and Tera Term skips the other markers after it.
fn starts_tektronix(body: &[u8]) -> bool {
    let unmarked: Vec<u8> = (body.iter().copied())
        .filter(|byte| !(b'<'..=b'?').contains(byte))
        .collect();
    let modes = parameters(&unmarked);
    modes.len() > MAX_MODES || modes.iter().any(|mode| mode == b"38")
}

/// The parameters of a CSI or a DCS, without the zeros that lead them.
fn parameters(held: &[u8]) -> Vec<Vec<u8>> {
    let parameters: Vec<u8> = (held.iter().copied())
        .filter(|byte| (0x30..=0x3f).contains(byte))
        .collect();
    (parameters.split(|byte| matches!(byte, b';' | b':')))
        .map(|parameter| trim_zeros(parameter).to_vec())
        .collect()
}

fn is_intermediate(byte: u8) -> bool {
    (0x20..=0x2f).contains(&byte)
}

fn intermediates(held: &[u8]) -> Vec<u8> {
    held.iter()
        .copied()
        .filter(|byte| is_intermediate(*byte))
        .collect()
}

fn trim_zeros(digits: &[u8]) -> &[u8] {
    let start = digits.iter().take_while(|byte| **byte == b'0').count();
    &digits[start..]
}
