//! A Mac's keyboard, as a Linux guest has it: the evdev code of each key, and
//! the keyboard layout as an XKB keymap. It uses only the standard library, so
//! that the compositor's tests can take this file as it is.

use std::fmt::Write;

/// The keys whose characters the layout decides, by their virtual key codes on
/// a Mac, which `Events.h` names, and their evdev codes.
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
pub const NAMED: [(u16, u16, &str); 66] = [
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
    (0x4a, 113, "XF86AudioMute"),
];

/// The keypad's decimal separator, which is a comma in some layouts.
const DECIMAL: u16 = 0x41;

/// Keys that no Mac's keyboard has, by their evdev codes, which an agent's
/// `key` tool presses by name all the same.
const ABSENT: [(u16, &str); 3] = [(70, "Scroll_Lock"), (99, "Print"), (119, "Pause")];

/// The XKB dead key for each accent that a dead key types before a space.
/// Apple's layouts add the same mark with it: a hyphen strokes a letter, a
/// full stop puts a dot below it, and a comma puts a comma there.
const ACCENTS: [(char, &str); 25] = [
    ('`', "dead_grave"),
    ('´', "dead_acute"),
    ('\'', "dead_acute"),
    ('\u{384}', "dead_acute"),
    ('^', "dead_circumflex"),
    ('ˆ', "dead_circumflex"),
    ('~', "dead_tilde"),
    ('˜', "dead_tilde"),
    ('¯', "dead_macron"),
    ('ˉ', "dead_macron"),
    ('˘', "dead_breve"),
    ('˙', "dead_abovedot"),
    ('¨', "dead_diaeresis"),
    ('"', "dead_diaeresis"),
    ('˚', "dead_abovering"),
    ('°', "dead_abovering"),
    ('˝', "dead_doubleacute"),
    ('ˇ', "dead_caron"),
    ('¸', "dead_cedilla"),
    ('˛', "dead_ogonek"),
    ('.', "dead_belowdot"),
    (',', "dead_belowcomma"),
    ('-', "dead_stroke"),
    ('\u{2bc}', "dead_horn"),
    ('\u{2c0}', "dead_hook"),
];

/// The evdev code of the key with the virtual key code `key`. A few keys, such
/// as Fn, have none that the guest's keyboard has.
pub fn position(key: u16) -> Option<u16> {
    let named = NAMED.iter().map(|(key, code, _)| (*key, *code));
    (CHARACTERS.into_iter().chain(named))
        .find(|(known, _)| *known == key)
        .map(|(_, code)| code)
}

/// What a key types, with what is held with it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Typed {
    /// What it types, or what a dead key types before a space.
    pub text: String,
    pub dead: bool,
}

impl Typed {
    fn keysym(&self) -> String {
        // Some dead keys type the space too.
        let text = match self.text.trim_end_matches(' ') {
            accent if self.dead && !accent.is_empty() => accent,
            _ => &self.text,
        };
        let mut characters = text.chars();
        let (Some(character), None) = (characters.next(), characters.next()) else {
            return "NoSymbol".to_owned();
        };
        let accent = ACCENTS.iter().find(|(known, _)| *known == character);
        match accent {
            Some((_, name)) if self.dead => (*name).to_owned(),
            _ if character.is_control() => "NoSymbol".to_owned(),
            _ => format!("U{:04X}", u32::from(character)),
        }
    }
}

/// The keymap that the desktop gets for a Mac's keyboard layout, as XKB text,
/// and what you hear about it. `layout` says what the key with a virtual key
/// code types, alone or with Shift, with Option, or with both. Without one, or
/// with one that types nothing, the keymap is empty, which has the desktop use
/// its default layout. Each key has one keysym at most at a level, so the text
/// is far below the 256 KiB that the guest takes.
pub fn keymap(layout: Option<&dyn Fn(u16, bool, bool) -> Typed>) -> (String, Option<&'static str>) {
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
            add(code, &keysyms.join(", "));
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
