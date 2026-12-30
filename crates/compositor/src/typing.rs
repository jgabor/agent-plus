//! What the compositor types text with: a keymap of its own for each part of
//! the text, which gives each character a key, alone or with Shift, so it
//! types any character. It is XKB text, which every client takes as it takes
//! a keyboard layout's.

use desktop::input::{KEY_ENTER, KEY_LEFTSHIFT, KEY_TAB, ROWS};
use smithay::backend::input::KeyState;
use std::fmt::Write;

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
/// bytes, and Shift's 28 more, at most about 68 KiB per part, well inside
/// Linux's default 212 KiB AF_UNIX socket buffer. A client that the
/// compositor can't write to is dropped.
pub const MOST: usize = 2048;

/// The keys that a keymap can give characters, by their evdev codes: those
/// in [`ROWS`], and [`KEY_102ND`]. An app can act on any other key by its
/// code, as Chromium reloads a page on F5.
fn keys() -> impl Iterator<Item = u16> {
    (ROWS.into_iter())
        .flat_map(|(first, plain, _)| (first..).take(plain.len()))
        .chain([KEY_102ND])
}

/// One action of a [`Part`]: a key to press or release, or a character past
/// U+FFFF to give an app that takes text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Key(u16, KeyState),
    Text(char),
}

/// A part of a text, and the keymap whose keys type it.
#[derive(Debug, PartialEq, Eq)]
pub struct Part {
    pub keymap: String,
    /// Each character, in order, the evdev code of the key that types it,
    /// and whether it needs Shift.
    keys: Vec<(char, u16, bool)>,
    /// The most Wayland events typing this part can send, Shift and text
    /// input included.
    events: usize,
}

/// Whether typing `character` in `takes_text` mode holds Shift: a character
/// sent as text releases Shift first.
fn needs_shift(character: char, shift: bool, takes_text: bool) -> bool {
    shift && !(takes_text && character > '\u{ffff}')
}

impl Part {
    /// The actions that type this part, in order. When `takes_text` is true,
    /// each character past U+FFFF is given as [`Action::Text`], with Shift
    /// released, rather than on a key. No key is held at the end.
    pub fn actions(&self, takes_text: bool) -> Vec<Action> {
        let mut actions = Vec::new();
        let mut held = false;
        let mut set_shift = |shift: bool, actions: &mut Vec<Action>| {
            if shift != held {
                let state = match shift {
                    true => KeyState::Pressed,
                    false => KeyState::Released,
                };
                actions.push(Action::Key(KEY_LEFTSHIFT, state));
                held = shift;
            }
        };
        for &(character, code, shift) in &self.keys {
            set_shift(needs_shift(character, shift, takes_text), &mut actions);
            if takes_text && character > '\u{ffff}' {
                actions.push(Action::Text(character));
            } else {
                actions.push(Action::Key(code, KeyState::Pressed));
                actions.push(Action::Key(code, KeyState::Released));
            }
        }
        set_shift(false, &mut actions);
        actions
    }

    /// The most Wayland events typing this part can send, Shift and text
    /// input included.
    pub fn events(&self) -> usize {
        self.events
    }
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
        let mut keys = Vec::new();
        let (mut as_keys, mut as_text) = ((0usize, false), (0usize, false));
        let count = |(events, held): &mut (usize, bool), want: bool| {
            *events += 2 + usize::from(want != *held);
            *held = want;
        };
        // A character takes up to four events, with Shift's.
        while as_keys.0.max(as_text.0) + 4 <= MOST {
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
            keys.push((character, code, shift));
            count(&mut as_keys, needs_shift(character, shift, false));
            count(&mut as_text, needs_shift(character, shift, true));
            rest.next();
        }
        let finish = |(events, held): (usize, bool)| events + usize::from(held);
        let events = finish(as_keys).max(finish(as_text));
        parts.push(Part {
            keymap: keymap(&given),
            keys,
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
