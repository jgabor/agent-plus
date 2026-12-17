//! What the compositor types text with: a keymap of its own for each part of
//! the text, which gives each character a key, alone or with Shift, so it
//! types any character. It is XKB text, which every client takes as it takes
//! a keyboard layout's.

use smithay::backend::input::KeyState;
use std::fmt::Write;
use vmm::input::{KEY_ENTER, KEY_LEFTSHIFT, KEY_TAB, ROWS};

/// The key beside the left Shift that most keyboards have, but not a US one.
const KEY_102ND: u16 = 86;
const KEY_SPACE: u16 = 57;
/// The characters that each keymap gives the key that a keyboard has for
/// them, alone, by their evdev codes and keysyms. With Shift, an app can take
/// these keys as something else, as a chat app takes Return.
const OWN: [(char, u16, &str); 3] = [
    ('\n', KEY_ENTER, "Return"),
    ('\t', KEY_TAB, "Tab"),
    (' ', KEY_SPACE, "space"),
];
/// The most events to send before the window must catch up. Each takes 24
/// bytes, and Shift's 28 more, and a client's socket has room for that many.
/// A client that the compositor can't write to is dropped.
pub const MOST: usize = 2048;

/// The keys that a keymap can give characters, by their evdev codes: those
/// in [`ROWS`], and [`KEY_102ND`]. An app can act on any other key by its
/// code, as Chromium reloads a page on F5.
fn keys() -> impl Iterator<Item = u16> {
    (ROWS.into_iter())
        .flat_map(|(first, plain, _)| (first..).take(plain.len()))
        .chain([KEY_102ND])
}

/// A part of a text, and the keymap whose keys type it.
#[derive(Debug, PartialEq, Eq)]
pub struct Part {
    pub keymap: String,
    /// The evdev code of each key to press or release, in order. None is
    /// held at the end.
    pub events: Vec<(u16, KeyState)>,
}

/// The parts of `text`, in order. A keymap holds 96 characters besides those
/// in [`OWN`], and a part ends when the next character has no place in it, or
/// at [`MOST`]. An X11 app that is slow reads a key by a later part's keymap,
/// so a character keeps its place until another needs it, and each part gives
/// away only the places of the 48 typed longest ago.
pub fn parts(text: &str) -> Vec<Part> {
    // Shift is for the characters that find no key alone.
    let places: Vec<(u16, bool)> = [false, true]
        .into_iter()
        .flat_map(|shift| keys().map(move |code| (code, shift)))
        .collect();
    let mut parts = Vec::new();
    // Each character with a place, from the one typed longest ago.
    let mut given: Vec<(char, (u16, bool))> = Vec::new();
    let mut rest = text.chars().peekable();
    while rest.peek().is_some() {
        // How many of `given`, from the first, can still lose their places.
        let mut old = match given.len() == places.len() {
            true => places.len() / 2,
            false => 0,
        };
        let mut events = Vec::new();
        let mut held = false;
        // A character takes up to four events, with Shift's.
        while events.len() + 4 <= MOST {
            let Some(&character) = rest.peek() else {
                break;
            };
            let own = OWN.iter().find(|(own, ..)| *own == character);
            let (code, shift) = if let Some((_, code, _)) = own {
                (*code, false)
            } else {
                let known = given.iter().position(|(known, _)| *known == character);
                let place = match (known, places.get(given.len())) {
                    (Some(at), _) => {
                        old -= usize::from(at < old);
                        given.remove(at).1
                    }
                    (None, Some(place)) => *place,
                    (None, None) if old > 0 => {
                        old -= 1;
                        given.remove(0).1
                    }
                    (None, None) => break,
                };
                given.push((character, place));
                place
            };
            if shift != held {
                let state = match shift {
                    true => KeyState::Pressed,
                    false => KeyState::Released,
                };
                events.push((KEY_LEFTSHIFT, state));
                held = shift;
            }
            events.extend([(code, KeyState::Pressed), (code, KeyState::Released)]);
            rest.next();
        }
        if held {
            events.push((KEY_LEFTSHIFT, KeyState::Released));
        }
        parts.push(Part {
            keymap: keymap(&given),
            events,
        });
    }
    parts
}

/// The keymap, as XKB text, where each place of `given`, a key alone or with
/// Shift, types the character beside it, and the keys in [`OWN`] and the left
/// Shift key are themselves. Shift is there even when no character needs it:
/// XWayland takes US English in place of a keymap with no compatibility map,
/// and libxkbcommon writes only as much of one as the keys use, which is none
/// without a modifier's key. An X11 app that doesn't use XKB takes a letter
/// given once as its lowercase, and as its capital with Shift, so a key with
/// one character gives its keysym twice.
fn keymap(given: &[(char, (u16, bool))]) -> String {
    let (mut codes, mut symbols) = (String::new(), String::new());
    let mut add = |code: u16, [alone, shifted]: [&str; 2]| {
        let _ = writeln!(codes, "<K{code}> = {};", code + 8);
        let _ = writeln!(symbols, "key <K{code}> {{ [ {alone}, {shifted} ] }};");
    };
    for (_, code, keysym) in OWN {
        add(code, [keysym; 2]);
    }
    add(KEY_LEFTSHIFT, ["Shift_L"; 2]);
    for code in keys() {
        let keysym = |shift| {
            let found = given.iter().find(|(_, place)| *place == (code, shift));
            found.map(|(character, _)| format!("U{:04X}", u32::from(*character)))
        };
        // Each key has a character alone before any has one with Shift.
        let Some(alone) = keysym(false) else {
            break;
        };
        let shifted = keysym(true);
        add(code, [&alone, shifted.as_ref().unwrap_or(&alone)]);
    }
    format!(
        "xkb_keymap {{\n\
         xkb_keycodes {{\nminimum = 8;\nmaximum = 255;\n{codes}}};\n\
         xkb_types {{ include \"complete\" }};\n\
         xkb_compat {{ include \"complete\" }};\n\
         xkb_symbols {{\n{symbols}modifier_map Shift {{ <K{KEY_LEFTSHIFT}> }};\n}};\n\
         }};\n"
    )
}
