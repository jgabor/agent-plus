//! What the compositor types text with: a keymap of its own for each part of
//! the text, which gives each character a key, so it types any character,
//! and needs no modifier. It is XKB text, which every client takes as it
//! takes a keyboard layout's.

use std::fmt::Write;
use vmm::input::{KEY_ENTER, KEY_TAB};

/// The keys that a keymap can give characters, by their evdev codes: those
/// that type characters on a US keyboard, but for the space bar, and the key
/// beside the left Shift that most others have too. An app can act on any
/// other key by its code, as Chromium reloads a page on F5.
const KEYS: [std::ops::RangeInclusive<u16>; 5] = [2..=13, 16..=27, 30..=41, 43..=53, 86..=86];
/// The left Shift key.
const KEY_LEFTSHIFT: u16 = 42;
/// The most characters to type before the window must catch up. Each takes
/// two events of 24 bytes, and a client's socket has room for that many. A
/// client that the compositor can't write to is dropped.
pub const MOST: usize = 1024;

/// A part of a text, and the keymap whose keys type it.
#[derive(Debug, PartialEq, Eq)]
pub struct Part {
    pub keymap: String,
    /// The evdev code of the key that types each character, in order.
    pub codes: Vec<u16>,
}

/// The parts of `text`, in order. Each is as long as the keys it can give
/// its characters, and [`MOST`], let it be.
pub fn parts(text: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut free = KEYS.into_iter().flatten();
        let mut given: Vec<(char, u16)> = Vec::new();
        let mut codes = Vec::new();
        let mut taken = 0;
        for character in rest.chars().take(MOST) {
            let known = given.iter().find(|(known, _)| *known == character);
            let code = match (character, known) {
                ('\n', _) => KEY_ENTER,
                ('\t', _) => KEY_TAB,
                (_, Some((_, code))) => *code,
                (_, None) => {
                    let Some(code) = free.next() else {
                        break;
                    };
                    given.push((character, code));
                    code
                }
            };
            codes.push(code);
            taken += character.len_utf8();
        }
        parts.push(Part {
            keymap: keymap(&given),
            codes,
        });
        rest = &rest[taken..];
    }
    parts
}

/// The keymap, as XKB text, where each key of `given` types the character
/// beside it, whatever modifier is held, and the Return and Tab keys are
/// themselves. So is the left Shift key, which no text presses. XWayland
/// takes US English in place of a keymap with no compatibility map, and
/// libxkbcommon writes only as much of one as the keys use, which is none
/// without a modifier's key.
fn keymap(given: &[(char, u16)]) -> String {
    let (mut codes, mut symbols) = (String::new(), String::new());
    let mut add = |code: u16, keysym: &str| {
        let _ = writeln!(codes, "<K{code}> = {};", code + 8);
        let _ = writeln!(symbols, "key <K{code}> {{ [ {keysym} ] }};");
    };
    add(KEY_ENTER, "Return");
    add(KEY_TAB, "Tab");
    add(KEY_LEFTSHIFT, "Shift_L");
    for (character, code) in given {
        add(*code, &format!("U{:04X}", u32::from(*character)));
    }
    format!(
        "xkb_keymap {{\n\
         xkb_keycodes {{\nminimum = 8;\nmaximum = 255;\n{codes}}};\n\
         xkb_types {{ include \"complete\" }};\n\
         xkb_compat {{ include \"complete\" }};\n\
         xkb_symbols {{\n{symbols}}};\n\
         }};\n"
    )
}
