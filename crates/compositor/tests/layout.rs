//! `vmm::input::Layout`, which `ap` reads from your keymap's XKB text,
//! against libxkbcommon, whose author didn't write it. Each keymap is the
//! text that libxkbcommon writes for a layout, as a Wayland session sends
//! it, and the keys that the layout presses are pressed in libxkbcommon's
//! own state of that keymap.

#![cfg(target_os = "linux")]

use smithay::input::keyboard::xkb::{self, KeyDirection, Keycode, Keysym};
use std::collections::BTreeSet;
use vmm::input::{EV_KEY, Event, KEYS, Layout};

/// Layouts, by their name and variant, that between them put printable
/// ASCII on each of the first four levels, put some of it on dead keys
/// only, or put none of its letters on a key.
const LAYOUTS: [(&str, &str); 12] = [
    ("us", ""),
    ("us", "dvorak"),
    ("gb", ""),
    ("de", ""),
    ("de", "neo"),
    ("fr", ""),
    ("ch", ""),
    ("es", ""),
    ("cz", ""),
    ("se", ""),
    ("jp", ""),
    ("ru", ""),
];

/// The names that `key` takes besides those of the keysyms of printable
/// ASCII and the modifiers.
const NAMED: [&str; 44] = [
    "Return",
    "Tab",
    "Escape",
    "BackSpace",
    "Delete",
    "Insert",
    "Home",
    "End",
    "Prior",
    "Page_Up",
    "Next",
    "Page_Down",
    "Left",
    "Up",
    "Right",
    "Down",
    "F1",
    "F2",
    "F3",
    "F4",
    "F5",
    "F6",
    "F7",
    "F8",
    "F9",
    "F10",
    "F11",
    "F12",
    "Caps_Lock",
    "Num_Lock",
    "Scroll_Lock",
    "Print",
    "Pause",
    "Menu",
    "KP_Enter",
    "Shift_L",
    "Shift_R",
    "Control_L",
    "Control_R",
    "Alt_L",
    "Alt_R",
    "Super_L",
    "Super_R",
    "ISO_Level3_Shift",
];

/// libxkbcommon's keymap of `layout` with `variant`, with no options and
/// nothing from the environment.
fn keymap(layout: &str, variant: &str) -> xkb::Keymap {
    let context = xkb::Context::new(xkb::CONTEXT_NO_ENVIRONMENT_NAMES);
    xkb::Keymap::new_from_names(
        &context,
        "evdev",
        "pc105",
        layout,
        variant,
        Some(String::new()),
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .unwrap_or_else(|| panic!("libxkbcommon has no layout {layout}({variant})"))
}

fn keycode(code: u16) -> Keycode {
    Keycode::new(u32::from(code) + 8)
}

/// The keysym that the last key `events` press gives, in libxkbcommon's
/// state of `keymap`, with the events before it applied.
fn last_pressed(keymap: &xkb::Keymap, events: &[Event]) -> Keysym {
    let mut state = xkb::State::new(keymap);
    let mut last = Keysym::NoSymbol;
    for event in events {
        assert_eq!(event.kind, EV_KEY, "{events:?}");
        let direction = match event.value {
            1 => {
                last = state.key_get_one_sym(keycode(event.code));
                KeyDirection::Down
            }
            _ => KeyDirection::Up,
        };
        state.update_key(keycode(event.code), direction);
    }
    last
}

/// Each keysym that a key gives in libxkbcommon's state of `keymap`,
/// alone, or with Shift, AltGr, or both held, other than the keys held.
/// Shift and AltGr are the first keys that give `Shift_L` and
/// `ISO_Level3_Shift` alone.
fn given(keymap: &xkb::Keymap) -> BTreeSet<u32> {
    let alone = xkb::State::new(keymap);
    let first = |keysym: Keysym| KEYS.map(keycode).find(|key| alone.key_get_one_sym(*key) == keysym);
    let shift = first(Keysym::Shift_L);
    let alt_gr = first(Keysym::ISO_Level3_Shift);
    let mut given = BTreeSet::new();
    for held in [vec![], vec![shift], vec![alt_gr], vec![shift, alt_gr]] {
        let Some(held) = held.into_iter().collect::<Option<Vec<Keycode>>>() else {
            continue;
        };
        let mut state = xkb::State::new(keymap);
        for key in &held {
            state.update_key(*key, KeyDirection::Down);
        }
        let pressed = KEYS.map(keycode).filter(|key| !held.contains(key));
        given.extend(pressed.map(|key| state.key_get_one_sym(key).raw()));
    }
    given.remove(&Keysym::NoSymbol.raw());
    given
}

/// Checks that `layout` types each printable ASCII character, a newline,
/// and a tab, and presses each name that `key` takes, as libxkbcommon's
/// `keymap` gives it, and refuses each that no key gives with at most Shift
/// and AltGr.
fn check_layout(name: &str, layout: &Layout, keymap: &xkb::Keymap) {
    let given = given(keymap);
    for character in ' '..='~' {
        let keysym = xkb::utf32_to_keysym(u32::from(character));
        let typed = layout.type_events(&character.to_string());
        match given.contains(&keysym.raw()) {
            true => {
                let events = typed.unwrap_or_else(|error| panic!("{name}: {error}"));
                let pressed = last_pressed(keymap, &events);
                assert_eq!(pressed, keysym, "{character:?} in {name}: {events:?}");
            }
            false => assert_eq!(
                typed,
                Err(format!(
                    "the guest's keyboard has no key that types {character:?}"
                )),
                "{name}"
            ),
        }
    }
    // A newline is the key that gives `Return`, and a tab `Tab`.
    for (character, keysym) in [('\n', Keysym::Return), ('\t', Keysym::Tab)] {
        let events = layout.type_events(&character.to_string()).unwrap();
        assert_eq!(last_pressed(keymap, &events), keysym, "{name}");
    }
    let characters = (' '..='~').map(|character| xkb::utf32_to_keysym(u32::from(character)));
    let names = (characters.map(xkb::keysym_get_name)).chain(NAMED.map(str::to_owned));
    for named in names {
        let keysym = xkb::keysym_from_name(&named, xkb::KEYSYM_NO_FLAGS);
        let pressed = layout.key_events(&named);
        match given.contains(&keysym.raw()) {
            true => {
                let events = pressed.unwrap_or_else(|error| panic!("{name}: {error}"));
                let pressed = last_pressed(keymap, &events);
                assert_eq!(pressed, keysym, "{named} in {name}: {events:?}");
            }
            false => assert_eq!(
                pressed,
                Err(format!("no key is named {named:?}")),
                "{name}"
            ),
        }
    }
}

// spec(OS): `key` and `type` press the keys that give each keysym and character in the desktop's keyboard layout, alone or with Shift, AltGr, or both, and `type` refuses a character that no key gives that way.
#[test]
fn each_layout_s_keys_give_what_libxkbcommon_gives() {
    for (layout, variant) in LAYOUTS {
        let name = format!("{layout}({variant})");
        let keymap = keymap(layout, variant);
        let text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let ours = Layout::from_keymap(&text).unwrap_or_else(|| panic!("{name} has no keys"));
        check_layout(&name, &ours, &keymap);
    }
}

#[test]
fn the_default_layout_is_libxkbcommon_s_us_english() {
    let us = keymap("us", "");
    // Each name that `key` takes is a key on it.
    let given = given(&us);
    for named in NAMED {
        let keysym = xkb::keysym_from_name(named, xkb::KEYSYM_NO_FLAGS);
        assert!(given.contains(&keysym.raw()), "{named}");
    }
    check_layout("the default", &Layout::default(), &us);
}
