//! A Mac's keyboard, as a Linux guest has it: the evdev code of each key, and
//! the keyboard layout as an XKB keymap. It uses only the standard library, so
//! that the compositor's tests can take this file as it is.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt::Write;

/// The keys whose characters the layout decides, by their virtual key codes on
/// a Mac, which `Events.h` names, and their evdev codes on a keyboard that
/// isn't ISO.
pub const CHARACTERS: [(u16, u16); 51] = [
    (0x12, 2),
    (0x13, 3),
    (0x14, 4),
    (0x15, 5),
    (0x17, 6),
    (0x16, 7),
    (0x1a, 8),
    (0x1c, 9),
    (0x19, 10),
    (0x1d, 11),
    (0x1b, 12),
    (0x18, 13),
    (0x0c, 16),
    (0x0d, 17),
    (0x0e, 18),
    (0x0f, 19),
    (0x11, 20),
    (0x10, 21),
    (0x20, 22),
    (0x22, 23),
    (0x1f, 24),
    (0x23, 25),
    (0x21, 26),
    (0x1e, 27),
    (0x00, 30),
    (0x01, 31),
    (0x02, 32),
    (0x03, 33),
    (0x05, 34),
    (0x04, 35),
    (0x26, 36),
    (0x28, 37),
    (0x25, 38),
    (0x29, 39),
    (0x27, 40),
    (0x32, 41),
    (0x2a, 43),
    (0x06, 44),
    (0x07, 45),
    (0x08, 46),
    (0x09, 47),
    (0x0b, 48),
    (0x2d, 49),
    (0x2e, 50),
    (0x2b, 51),
    (0x2f, 52),
    (0x2c, 53),
    (0x31, 57),
    (0x0a, 86),
    (0x5e, 89),
    (0x5d, 124),
];

/// The keys that are the same in every layout, by both codes, and the keysym
/// of each. A Mac's Clear is where other keyboards have Num Lock, and its Help
/// is where they have Insert. Option is Alt on the left and AltGr on the
/// right, as xkeyboard-config's layouts for a Mac have it.
pub const NAMED: [(u16, u16, &str); 65] = [
    (0x35, 1, "Escape"),
    (0x33, 14, "BackSpace"),
    (0x30, 15, "Tab"),
    (0x24, 28, "Return"),
    (0x3b, 29, "Control_L"),
    (0x38, 42, "Shift_L"),
    (0x3c, 54, "Shift_R"),
    (0x43, 55, "KP_Multiply"),
    (0x3a, 56, "Alt_L"),
    (0x39, 58, "Caps_Lock"),
    (0x7a, 59, "F1"),
    (0x78, 60, "F2"),
    (0x63, 61, "F3"),
    (0x76, 62, "F4"),
    (0x60, 63, "F5"),
    (0x61, 64, "F6"),
    (0x62, 65, "F7"),
    (0x64, 66, "F8"),
    (0x65, 67, "F9"),
    (0x6d, 68, "F10"),
    (0x47, 69, "Num_Lock"),
    (0x59, 71, "KP_7"),
    (0x5b, 72, "KP_8"),
    (0x5c, 73, "KP_9"),
    (0x4e, 74, "KP_Subtract"),
    (0x56, 75, "KP_4"),
    (0x57, 76, "KP_5"),
    (0x58, 77, "KP_6"),
    (0x45, 78, "KP_Add"),
    (0x53, 79, "KP_1"),
    (0x54, 80, "KP_2"),
    (0x55, 81, "KP_3"),
    (0x52, 82, "KP_0"),
    (DECIMAL, 83, "KP_Decimal"),
    (0x67, 87, "F11"),
    (0x6f, 88, "F12"),
    (0x4c, 96, "KP_Enter"),
    (0x3e, 97, "Control_R"),
    (0x4b, 98, "KP_Divide"),
    (0x3d, 100, "ISO_Level3_Shift"),
    (0x73, 102, "Home"),
    (0x7e, 103, "Up"),
    (0x74, 104, "Prior"),
    (0x7b, 105, "Left"),
    (0x7c, 106, "Right"),
    (0x77, 107, "End"),
    (0x7d, 108, "Down"),
    (0x79, 109, "Next"),
    (0x72, 110, "Insert"),
    (0x75, 111, "Delete"),
    (0x51, 117, "KP_Equal"),
    (0x5f, 121, "KP_Separator"),
    (0x68, 122, "Hiragana_Katakana"),
    (0x66, 123, "Eisu_toggle"),
    (0x37, 125, "Super_L"),
    (0x36, 126, "Super_R"),
    (0x6e, 127, "Menu"),
    (0x69, 183, "F13"),
    (0x6b, 184, "F14"),
    (0x71, 185, "F15"),
    (0x6a, 186, "F16"),
    (0x40, 187, "F17"),
    (0x4f, 188, "F18"),
    (0x50, 189, "F19"),
    (0x5a, 190, "F20"),
];

/// The keypad's decimal separator, which is a comma in some layouts.
const DECIMAL: u16 = 0x41;

/// Keys that no Mac's keyboard has, by their evdev codes, which an agent's
/// `key` tool presses by name all the same.
const ABSENT: [(u16, &str); 3] = [(70, "Scroll_Lock"), (99, "Print"), (119, "Pause")];

/// XKB's dead key for each accent, by the accent's combining character, as
/// X11's `Compose` file for UTF-8 has them.
const ACCENTS: [(char, &str); 28] = [
    ('\u{300}', "dead_grave"),
    ('\u{301}', "dead_acute"),
    ('\u{302}', "dead_circumflex"),
    ('\u{303}', "dead_tilde"),
    ('\u{304}', "dead_macron"),
    ('\u{306}', "dead_breve"),
    ('\u{307}', "dead_abovedot"),
    ('\u{308}', "dead_diaeresis"),
    ('\u{309}', "dead_hook"),
    ('\u{30a}', "dead_abovering"),
    ('\u{30b}', "dead_doubleacute"),
    ('\u{30c}', "dead_caron"),
    ('\u{30f}', "dead_doublegrave"),
    ('\u{311}', "dead_invertedbreve"),
    ('\u{313}', "dead_psili"),
    ('\u{314}', "dead_dasia"),
    ('\u{31b}', "dead_horn"),
    ('\u{323}', "dead_belowdot"),
    ('\u{325}', "dead_belowring"),
    ('\u{326}', "dead_belowcomma"),
    ('\u{327}', "dead_cedilla"),
    ('\u{328}', "dead_ogonek"),
    ('\u{32d}', "dead_belowcircumflex"),
    ('\u{330}', "dead_belowtilde"),
    ('\u{331}', "dead_belowmacron"),
    (STROKE, "dead_stroke"),
    // A Greek circumflex, which looks like a tilde.
    ('\u{342}', "dead_tilde"),
    ('\u{345}', "dead_iota"),
];
const STROKE: char = '\u{338}';

/// The letters whose keysyms are older than Unicode's, each run with its first
/// one. X11's `Compose` file adds accents to them by these. Latin has some
/// too, but those have an accent already.
const OLDER: [(u32, &str); 4] = [
    (
        0x6c0,
        "юабцдефгхийклмнопярстужвьызшэщчъЮАБЦДЕФГХИЙКЛМНОПЯРСТУЖВЬЫЗШЭЩЧЪ",
    ),
    (0x7c1, "ΑΒΓΔΕΖΗΘΙΚΛΜΝΞΟΠΡΣ"),
    (0x7d4, "ΤΥΦΧΨΩ"),
    (0x7e1, "αβγδεζηθικλμνξοπρσςτυφχψω"),
];

/// The evdev code of a key that has `code` in [`CHARACTERS`]. On an ISO
/// keyboard, a Mac swaps the virtual key codes of the key left of 1 and the one
/// left of Y or Z, and Linux has both keys where they are.
pub fn placed(code: u16, iso: bool) -> u16 {
    match code {
        41 if iso => 86,
        86 if iso => 41,
        _ => code,
    }
}

/// The evdev code of the key with the virtual key code `key`, on an ISO
/// keyboard or on another. A few keys, such as Fn, have none that the guest's
/// keyboard has.
pub fn position(key: u16, iso: bool) -> Option<u16> {
    let named = NAMED.iter().map(|(key, code, _)| (*key, *code));
    (CHARACTERS.into_iter().chain(named))
        .find(|(known, _)| *known == key)
        .map(|(_, code)| placed(code, iso))
}

/// Whether the desktop hears the key with the evdev code `code` released at
/// once while Command is held, when macOS doesn't say that you release it. It
/// does for the modifiers.
pub fn released_by_command(code: u16) -> bool {
    !matches!(code, 29 | 42 | 54 | 56 | 97 | 100 | 125 | 126)
}

/// The locks of the desktop's keyboard while the Mac's Caps Lock is on or off,
/// as a mask of a keymap's modifiers. Num Lock is always on, because a Mac has
/// none, and its keypad always types numbers.
pub fn locks(caps_lock: bool) -> u32 {
    // `Lock` and `Mod2` are the same bits in every keymap.
    u32::from(caps_lock) << 1 | 1 << 4
}

/// What a key types, with what is held with it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Typed {
    /// What it types, or what a dead key types before a space.
    pub text: String,
    /// The accent that a dead key adds to letters, as a combining character.
    pub accent: Option<char>,
}

impl Typed {
    /// What a dead key types, from what it types before a space, and from what
    /// each other key types alone and after it. Those have each accent as a
    /// character of its own, as Unicode's canonical decomposition does. What
    /// the key types before a space can be the sign of another accent, so the
    /// accent is the one that most letters get, and the first in Unicode of two
    /// that as many do.
    pub fn dead(before_space: &str, letters: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut counts = BTreeMap::new();
        for (alone, after) in letters {
            if alone.is_empty() || !alone.chars().all(char::is_alphabetic) {
                continue;
            }
            let mut added = after.strip_prefix(&alone).unwrap_or_default().chars();
            let accent = match (added.next(), added.next()) {
                (Some(accent), None) => accent,
                // Unicode has these as letters with no accent.
                _ if matches!(&*after, "đ" | "ħ" | "ł" | "ø" | "ŧ") => STROKE,
                _ => continue,
            };
            *counts.entry(Reverse(accent)).or_insert(0) += 1;
        }
        let most = counts.into_iter().max_by_key(|(_, count)| *count);
        // Some dead keys type the space too.
        let text = match before_space.trim_end_matches(' ') {
            "" => before_space,
            text => text,
        };
        Self {
            text: text.to_owned(),
            accent: most.map(|(Reverse(accent), _)| accent),
        }
    }

    fn keysym(&self) -> String {
        let known = |accent| ACCENTS.iter().find(|(known, _)| *known == accent);
        if let Some((_, name)) = self.accent.and_then(known) {
            return (*name).to_owned();
        }
        let mut characters = self.text.chars();
        let (Some(character), None) = (characters.next(), characters.next()) else {
            return "NoSymbol".to_owned();
        };
        if character.is_control() {
            return "NoSymbol".to_owned();
        }
        let older = OLDER.iter().find_map(|(first, letters)| {
            let at = letters.chars().position(|letter| letter == character)?;
            Some(first + at as u32)
        });
        match older {
            Some(keysym) => format!("{keysym:#x}"),
            None => format!("U{:04X}", u32::from(character)),
        }
    }
}

/// The keymap that the desktop gets for a Mac's keyboard layout, as XKB text,
/// and what you hear about it. `layout` says what the key with a virtual key
/// code types, alone or with Shift, with Option, or with both, and `iso`
/// whether the keyboard is ISO. Without a layout, or with one that types
/// nothing, the keymap is empty, which has the desktop use its default layout.
/// Each key has one keysym at most at a level, so the text is far below the 256
/// KiB that the guest takes.
pub fn keymap(
    layout: Option<&dyn Fn(u16, bool, bool) -> Typed>,
    iso: bool,
) -> (String, Option<&'static str>) {
    let none = || {
        let why = "macOS doesn't say what the keys of your keyboard layout type, so the desktop \
                   uses its default layout";
        (String::new(), Some(why))
    };
    let Some(layout) = layout else {
        return none();
    };
    let (mut codes, mut symbols) = (String::new(), String::new());
    let mut add = |code: u16, keysyms: &str| {
        let _ = writeln!(codes, "<K{code}> = {};", code + 8);
        let _ = writeln!(symbols, "key <K{code}> {{ [ {keysyms} ] }};");
    };
    let mut types = false;
    for (key, code) in CHARACTERS {
        let held = [(false, false), (true, false), (false, true), (true, true)];
        let keysyms = held.map(|(shift, option)| layout(key, shift, option).keysym());
        if keysyms.iter().any(|keysym| keysym != "NoSymbol") {
            types = true;
            add(placed(code, iso), &keysyms.join(", "));
        }
    }
    if !types {
        return none();
    }
    for (key, code, keysym) in NAMED {
        let comma = key == DECIMAL && layout(key, false, false).text == ",";
        add(code, if comma { "KP_Separator" } else { keysym });
    }
    for (code, keysym) in ABSENT {
        add(code, keysym);
    }
    // XWayland takes only a keymap with a compatibility map, and an X11 app
    // that doesn't use XKB finds Caps Lock by its modifier map.
    let keymap = format!(
        "xkb_keymap {{\n\
         xkb_keycodes {{\nminimum = 8;\nmaximum = 255;\n{codes}}};\n\
         xkb_types {{ include \"complete\" }};\n\
         xkb_compat {{ include \"complete\" }};\n\
         xkb_symbols {{\n{symbols}\
         modifier_map Shift {{ <K42>, <K54> }};\n\
         modifier_map Lock {{ <K58> }};\n\
         modifier_map Control {{ <K29>, <K97> }};\n\
         modifier_map Mod1 {{ <K56> }};\n\
         modifier_map Mod2 {{ <K69> }};\n\
         modifier_map Mod4 {{ <K125>, <K126> }};\n\
         modifier_map Mod5 {{ <K100> }};\n}};\n\
         }};\n"
    );
    (keymap, None)
}
