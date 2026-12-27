//! `vmm::input::Layout`, which `ap` reads from your keymap's XKB text,
//! against libxkbcommon, whose author didn't write it. Each keymap is the
//! text that libxkbcommon writes for a layout, or for several, as a Wayland
//! session sends it, with its keysyms as numbers, as libxkbcommon 1.12 and
//! later write them, and by their names, as earlier versions do. The keys
//! that the layout presses are pressed in libxkbcommon's own state of that
//! keymap, with the layout selected that `Layout` was read from. So are the
//! keys that the compositor types a text with, under its own keymaps.

#![cfg(target_os = "linux")]

mod common;

use compositor::typing::{self, Action, Part};
use smithay::backend::input::KeyState;
use smithay::input::keyboard::xkb::{self, KeyDirection, Keycode, Keysym};
use std::collections::BTreeSet;
use vmm::input::{EV_KEY, Event, KEY_LEFTSHIFT, KEYS, Layout};

/// Layouts, by their name, variant, and options, that between them put
/// printable ASCII on each of the first four levels, put some of it on dead
/// keys only, or put none of its letters on a key, and move the modifiers,
/// AltGr, and the keypad's keys.
const LAYOUTS: [(&str, &str, &str); 20] = [
    ("us", "", ""),
    ("us", "dvorak", ""),
    ("gb", "", ""),
    ("de", "", ""),
    ("de", "neo", ""),
    ("fr", "", ""),
    ("ch", "", ""),
    ("es", "", ""),
    ("cz", "", ""),
    ("se", "", ""),
    ("jp", "", ""),
    ("ru", "", ""),
    ("us", "", "ctrl:swapcaps"),
    ("us", "", "altwin:swap_lalt_lwin"),
    ("de", "", "lv3:lalt_switch"),
    ("de", "", "lv3:ralt_switch_multikey"),
    ("us", "", "kpdl:comma"),
    ("us", "", "lv3:lalt_switch"),
    ("th", "", "numpad:pc,keypad:atm"),
    ("th", "", "numpad:mac,keypad:atm"),
];

/// Keymaps of several layouts, by their names, variants, and options, as a
/// session has them whose input sources are those layouts. Their layouts
/// give their keys different groups, and keep AltGr, and the options' keys,
/// on keys of one group, or of a group that only some of them have.
const SEVERAL: [(&str, &str, &str); 3] = [
    ("us,de", "", ""),
    ("us,de", "dvorak,", "lv3:ralt_switch"),
    ("de,fr,ru", "", "grp:alt_shift_toggle"),
];

/// The modifiers' names, the modifier that each holds, as libxkbcommon
/// names it, and the keysyms that their left keys give, and their right
/// keys.
const MODIFIERS: [(&str, &str, [Keysym; 2]); 4] = [
    (
        "ctrl",
        xkb::MOD_NAME_CTRL,
        [Keysym::Control_L, Keysym::Control_R],
    ),
    ("alt", xkb::MOD_NAME_ALT, [Keysym::Alt_L, Keysym::Alt_R]),
    (
        "shift",
        xkb::MOD_NAME_SHIFT,
        [Keysym::Shift_L, Keysym::Shift_R],
    ),
    (
        "super",
        xkb::MOD_NAME_LOGO,
        [Keysym::Super_L, Keysym::Super_R],
    ),
];

/// The names of the US layout's keys besides those of printable ASCII, which
/// each layout presses or refuses.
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

/// libxkbcommon's keymap of `layout` with `variant` and `options`, with
/// nothing from the environment.
fn keymap(layout: &str, variant: &str, options: &str) -> xkb::Keymap {
    let context = xkb::Context::new(xkb::CONTEXT_NO_ENVIRONMENT_NAMES);
    xkb::Keymap::new_from_names(
        &context,
        "evdev",
        "pc105",
        layout,
        variant,
        Some(options.to_owned()),
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .unwrap_or_else(|| panic!("libxkbcommon has no layout {layout}({variant}) {options}"))
}

/// `text`, as libxkbcommon writes it, with each number that starts `0x`
/// named as the keysym it is, as libxkbcommon before 1.12 writes them.
fn named_keysyms(text: &str) -> String {
    let rename = |word: &str| match word
        .strip_prefix("0x")
        .map(|hex| u32::from_str_radix(hex, 16))
    {
        Some(Ok(keysym)) => xkb::keysym_get_name(Keysym::new(keysym)),
        _ => word.to_owned(),
    };
    let mut named = String::new();
    let mut word = String::new();
    for character in text.chars() {
        if character.is_ascii_alphanumeric() || character == '_' {
            word.push(character);
            continue;
        }
        named.push_str(&rename(&word));
        word.clear();
        named.push(character);
    }
    named + &rename(&word)
}

fn keycode(code: u16) -> Keycode {
    Keycode::new(u32::from(code) + 8)
}

/// libxkbcommon's state of `keymap`, with the layout at `selected`, from 0,
/// selected, as a session selects it.
fn state(keymap: &xkb::Keymap, selected: u32) -> xkb::State {
    let mut state = xkb::State::new(keymap);
    state.update_mask(0, 0, 0, 0, 0, selected);
    state
}

/// The keysym that the last key `events` press gives, in libxkbcommon's
/// state of `keymap` with the layout at `selected`, and with the events
/// before it applied.
fn last_pressed(keymap: &xkb::Keymap, selected: u32, events: &[Event]) -> Keysym {
    let mut state = state(keymap, selected);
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

/// The first key that gives `keysym` alone in libxkbcommon's state of
/// `keymap` with the layout at `selected`.
fn first(keymap: &xkb::Keymap, selected: u32, keysym: Keysym) -> Option<Keycode> {
    let alone = state(keymap, selected);
    KEYS.map(keycode)
        .find(|key| alone.key_get_one_sym(*key) == keysym)
}

/// Each keysym that a key gives in libxkbcommon's state of `keymap` with
/// the layout at `selected`, alone, or with Shift, AltGr, or both held, in
/// either order, other than the keys held. Shift and AltGr are the first
/// keys that give `Shift_L` and `ISO_Level3_Shift` alone.
fn given(keymap: &xkb::Keymap, selected: u32) -> BTreeSet<u32> {
    let shift = first(keymap, selected, Keysym::Shift_L);
    let alt_gr = first(keymap, selected, Keysym::ISO_Level3_Shift);
    let mut given = BTreeSet::new();
    let orders = [vec![shift, alt_gr], vec![alt_gr, shift]];
    for held in [vec![], vec![shift], vec![alt_gr]]
        .into_iter()
        .chain(orders)
    {
        let Some(held) = held.into_iter().collect::<Option<Vec<Keycode>>>() else {
            continue;
        };
        let mut state = state(keymap, selected);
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
/// and a tab, as libxkbcommon's `keymap` gives it with the layout at
/// `selected`. Checks that it presses the name that libxkbcommon has for
/// each keysym the layout gives, and refuses each other character and name
/// of [`NAMED`], which no key gives with at most Shift and AltGr.
fn check_layout(name: &str, layout: &Layout, keymap: &xkb::Keymap, selected: u32) {
    let given = given(keymap, selected);
    for character in ' '..='~' {
        let keysym = xkb::utf32_to_keysym(u32::from(character));
        let typed = layout.type_events(&character.to_string());
        match given.contains(&keysym.raw()) {
            true => {
                let events = typed.unwrap_or_else(|| panic!("{name}: {character:?}"));
                let pressed = last_pressed(keymap, selected, &events);
                assert_eq!(pressed, keysym, "{character:?} in {name}: {events:?}");
            }
            false => assert_eq!(typed, None, "{character:?} in {name}"),
        }
    }
    // A newline is the key that gives `Return`, and a tab `Tab`.
    for (character, keysym) in [('\n', Keysym::Return), ('\t', Keysym::Tab)] {
        let events = layout.type_events(&character.to_string()).unwrap();
        assert_eq!(last_pressed(keymap, selected, &events), keysym, "{name}");
    }
    let characters = (' '..='~').map(|character| xkb::utf32_to_keysym(u32::from(character)));
    let keysyms = characters.chain(given.iter().copied().map(Keysym::new));
    let names = (keysyms.map(xkb::keysym_get_name)).chain(NAMED.map(str::to_owned));
    for named in names {
        let keysym = xkb::keysym_from_name(&named, xkb::KEYSYM_NO_FLAGS);
        let pressed = layout.key_events(&named);
        match given.contains(&keysym.raw()) {
            true => {
                let events = pressed.unwrap_or_else(|error| panic!("{name}: {error}"));
                let pressed = last_pressed(keymap, selected, &events);
                assert_eq!(pressed, keysym, "{named} in {name}: {events:?}");
            }
            false => assert_eq!(pressed, Err(format!("no key is named {named:?}")), "{name}"),
        }
    }
}

// spec(OS): When `key` or `type` presses keys for a keysym, those keys give it in the desktop's keyboard layout, alone or with Shift, AltGr, or both held, and a keysym that no key gives that way is refused.
#[test]
fn each_layout_s_keys_give_what_libxkbcommon_gives() {
    for (layout, variant, options) in LAYOUTS {
        let keymap = keymap(layout, variant, options);
        let numbers = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let names = named_keysyms(&numbers);
        for (form, text) in [("numbers", numbers), ("names", names)] {
            let name = format!("{layout}({variant}) {options} with {form}");
            let ours = Layout::from_keymap(&text, 0);
            let ours = ours.unwrap_or_else(|| panic!("{name} has no keys"));
            check_layout(&name, &ours, &keymap, 0);
        }
    }
}

// spec(OS): When `key` or `type` presses keys for a keysym, those keys give it in the desktop's keyboard layout, alone or with Shift, AltGr, or both held, and a keysym that no key gives that way is refused.
#[test]
fn each_layout_of_a_keymap_of_several_gives_what_libxkbcommon_gives() {
    for (layouts, variants, options) in SEVERAL {
        let keymap = keymap(layouts, variants, options);
        let numbers = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let names = named_keysyms(&numbers);
        // One past the last, which wraps around to the first.
        for selected in 0..=keymap.num_layouts() {
            for (form, text) in [("numbers", &numbers), ("names", &names)] {
                let name =
                    format!("layout {selected} of {layouts}({variants}) {options} with {form}");
                let ours = Layout::from_keymap(text, selected);
                let ours = ours.unwrap_or_else(|| panic!("{name} has no keys"));
                check_layout(&name, &ours, &keymap, selected);
            }
        }
    }
}

// spec(OS): `ctrl`, `alt`, `shift`, and `super` press the key that gives `Control_L`, `Alt_L`, `Shift_L`, or `Super_L` alone in that layout, or else `Control_R`, `Alt_R`, `Shift_R`, or `Super_R`.
#[test]
fn each_modifier_is_the_key_that_holds_it_in_each_layout() {
    for (layout, variant, options) in LAYOUTS {
        let name = format!("{layout}({variant}) {options}");
        let keymap = keymap(layout, variant, options);
        let ours = ours(&keymap);
        for (modifier, held, sides) in MODIFIERS {
            let pressed = ours.key_events(modifier);
            let Some(side) = sides
                .into_iter()
                .find(|side| first(&keymap, 0, *side).is_some())
            else {
                let refused = Err(format!("no key is named {modifier:?}"));
                assert_eq!(pressed, refused, "{name}");
                continue;
            };
            let events = pressed.unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(
                last_pressed(&keymap, 0, &events),
                side,
                "{modifier} in {name}"
            );
            let [press, _] = &events[..] else {
                panic!("{modifier} in {name} is {events:?}");
            };
            let mut state = xkb::State::new(&keymap);
            state.update_key(keycode(press.code), KeyDirection::Down);
            let holds = state.mod_name_is_active(held, xkb::STATE_MODS_EFFECTIVE);
            assert!(holds, "{modifier} in {name} holds {held}");
        }
    }
}

/// The first layout of `keymap`, read from the text libxkbcommon writes.
fn ours(keymap: &xkb::Keymap) -> Layout {
    Layout::from_keymap(&keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1), 0).unwrap()
}

/// The codes of the keys that `layout` presses for `keys`, in order.
fn codes(layout: &Layout, keys: &str) -> Vec<u16> {
    let events = layout.key_events(keys).unwrap();
    let pressed = events.iter().filter(|event| event.value == 1);
    pressed.map(|event| event.code).collect()
}

// spec(OS): Once the key for `shift` is held, a key that gives a keysym with Shift wins over one that gives it without, if both need AltGr, or neither does and it isn't held, so `ctrl+shift+less` gives `<` in the US layout.
#[test]
fn a_key_after_shift_gives_its_keysym_with_shift_held_where_one_does() {
    for (layout, variant, options) in LAYOUTS {
        let name = format!("{layout}({variant}) {options}");
        let keymap = keymap(layout, variant, options);
        let ours = ours(&keymap);
        let shift = codes(&ours, "shift");
        for keysym in given(&keymap, 0).into_iter().map(Keysym::new) {
            let named = xkb::keysym_get_name(keysym);
            // Shift, and then what the keysym's own keys hold besides it.
            let mut without = codes(&ours, &named);
            let last = without.pop().unwrap();
            without.retain(|code| !shift.contains(code));
            let held = [shift.clone(), without].concat();
            let mut state = state(&keymap, 0);
            for code in &held {
                state.update_key(keycode(*code), KeyDirection::Down);
            }
            let gives = (KEYS.filter(|code| !held.contains(code)))
                .find(|code| state.key_get_one_sym(keycode(*code)) == keysym);
            // With none, its own key is pressed all the same.
            let mut expected = held;
            let code = gives.unwrap_or(last);
            if !expected.contains(&code) {
                expected.push(code);
            }
            let pressed = codes(&ours, &format!("shift+{named}"));
            assert_eq!(pressed, expected, "shift+{named} in {name}");
        }
    }
}

// spec(OS): Once the key for `shift` is held, a key that gives a keysym with Shift wins over one that gives it without, if both need AltGr, or neither does and it isn't held, so `ctrl+shift+less` gives `<` in the US layout.
#[test]
fn ctrl_shift_less_gives_less_and_a_key_without_shift_keeps_its_place() {
    let us = keymap("us", "", "");
    let events = ours(&us).key_events("ctrl+shift+less").unwrap();
    assert_eq!(last_pressed(&us, 0, &events), Keysym::less);
    // `less` is alone on key 86 in `us`, and `slash` in `ru`. `ergol_iso` has
    // `BackSpace` on a character key too. In `fr`, only AltGr and Shift give
    // `ampersand` on a key besides its own, which gives `1` with Shift. In
    // `de`, key 9 gives `parenleft` with Shift, but not with AltGr held too.
    for (layout, variant, keys, expected) in [
        ("us", "", "ctrl+shift+less", &[29, KEY_LEFTSHIFT, 51][..]),
        ("us", "", "ctrl+less+shift", &[29, 86, KEY_LEFTSHIFT]),
        ("us", "", "A+less", &[KEY_LEFTSHIFT, 30, 51]),
        ("de", "", "shift+parenleft", &[KEY_LEFTSHIFT, 9]),
        (
            "de",
            "",
            "shift+ISO_Level3_Shift+parenleft",
            &[KEY_LEFTSHIFT, 84, 179],
        ),
        ("ru", "", "ctrl+slash", &[29, 86]),
        ("ru", "", "ctrl+shift+slash", &[29, KEY_LEFTSHIFT, 43]),
        ("fr", "ergol_iso", "ctrl+BackSpace", &[29, 14]),
        ("fr", "ergol_iso", "shift+BackSpace", &[KEY_LEFTSHIFT, 14]),
        ("fr", "", "ctrl+shift+ampersand", &[29, KEY_LEFTSHIFT, 2]),
    ] {
        let pressed = codes(&ours(&keymap(layout, variant, "")), keys);
        assert_eq!(pressed, expected, "{keys} in {layout}({variant})");
    }
}

// The keymap is the guest's, so what it gives doesn't change with the
// `xkeyboard-config` installed here.
#[test]
fn the_default_layout_is_the_us_keymap_as_libxkbcommon_reads_it() {
    let us = common::compiled(include_str!("../../vmm/src/us.xkb"));
    // Each of these names is a key on it.
    let given = given(&us, 0);
    for named in NAMED {
        let keysym = xkb::keysym_from_name(named, xkb::KEYSYM_NO_FLAGS);
        assert!(given.contains(&keysym.raw()), "{named}");
    }
    check_layout("the default", &Layout::default(), &us, 0);
}

#[test]
fn each_name_that_vmm_lists_is_libxkbcommon_s() {
    let mut known = 0;
    for line in include_str!("../../vmm/src/keysyms.txt").lines() {
        let (name, number) = line.split_once(' ').unwrap();
        // The list is libxkbcommon 1.13.3's, and an earlier version lacks
        // its newest names.
        let keysym = xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS);
        if keysym != Keysym::NoSymbol {
            assert_eq!(u32::from_str_radix(number, 16), Ok(keysym.raw()), "{name}");
            known += 1;
        }
    }
    // Version 1.6 has 2,572.
    assert!(known > 2500, "{known}");
}

/// What `part`'s events type, as libxkbcommon has it, in a state of
/// `keymap`. Return types a carriage return.
fn read_with(part: &Part, keymap: &str, takes_text: bool) -> String {
    let mut read = String::new();
    let mut state = xkb::State::new(&common::compiled(keymap));
    for action in part.actions(takes_text) {
        match action {
            Action::Key(code, pressed) => {
                assert!(KEYS.contains(&code), "{code}");
                let direction = match pressed {
                    KeyState::Pressed => {
                        let utf8 = state.key_get_utf8(keycode(code));
                        if matches!(utf8.as_str(), " " | "\t" | "\r") {
                            assert!(!state.mod_name_is_active(
                                xkb::MOD_NAME_SHIFT,
                                xkb::STATE_MODS_EFFECTIVE
                            ));
                        }
                        read += &utf8;
                        KeyDirection::Down
                    }
                    KeyState::Released => KeyDirection::Up,
                };
                state.update_key(keycode(code), direction);
            }
            Action::Text(character) => {
                assert!(takes_text && character > '\u{ffff}');
                assert!(!state.mod_name_is_active(xkb::MOD_NAME_SHIFT, xkb::STATE_MODS_EFFECTIVE));
                read.push(character);
            }
        }
    }
    assert!(!state.mod_name_is_active(xkb::MOD_NAME_SHIFT, xkb::STATE_MODS_EFFECTIVE));
    read
}

/// What `part`'s events type as keys, in a state of `keymap`.
fn read(part: &Part, keymap: &str) -> String {
    read_with(part, keymap, false)
}

/// How many Wayland events `part.actions(takes_text)` sends.
fn wayland_events(part: &Part, takes_text: bool) -> usize {
    part.actions(takes_text)
        .into_iter()
        .map(|action| match action {
            Action::Key(..) => 1,
            Action::Text(_) => 2,
        })
        .sum()
}

/// What `text` types, with each part's keys read by the part's keymap.
fn typed(text: &str) -> String {
    (typing::parts(text).iter())
        .inspect(|part| {
            let max = wayland_events(part, false).max(wayland_events(part, true));
            assert_eq!(part.events(), max);
            assert!((1..=typing::MOST).contains(&max));
        })
        .map(|part| read(part, &part.keymap))
        .collect()
}

// spec(OS): `type` is the exception, because it types any text: the compositor in the guest, and not the virtual keyboard, types a text with a character that isn't printable ASCII, a newline, or a tab, or that the layout has no keys for.
#[test]
fn the_keys_that_the_compositor_types_a_text_with_give_its_characters() {
    // Each character of the Latin, Greek, and Cyrillic blocks, and some of
    // every other, in one text, so most parts use every key they can.
    let characters = ('\0'..='\u{5ff}')
        .chain(('\u{600}'..=char::MAX).step_by(97))
        .filter(|character| !character.is_control());
    let text: String = characters.collect();
    assert_eq!(typed(&text), text);
    // Shift goes on and off the most in a text that fills a part, including
    // when an app takes characters past U+FFFF as text.
    let many: String = ('\u{100}'..'\u{160}').collect();
    let shifting = many.clone() + &"\u{100}\u{15f}".repeat(1000);
    assert_eq!(typed(&shifting), shifting);
    let shifted_emoji = many + &"\u{15f}😀".repeat(1000);
    assert_eq!(typed(&shifted_emoji), shifted_emoji);
    let as_text: String = (typing::parts(&shifted_emoji).iter())
        .map(|part| read_with(part, &part.keymap, true))
        .collect();
    assert_eq!(as_text, shifted_emoji);
    // An old character typed again in a full keymap keeps its key there.
    let again: String = (['\u{200}', '\u{101}'].into_iter())
        .chain('\u{201}'..'\u{260}')
        .collect();
    let again = ('\u{100}'..'\u{160}').collect::<String>() + &again;
    assert_eq!(typed(&again), again);
    let text = "Grüße 😀\t\n".repeat(400);
    assert_eq!(typed(&text), text.replace('\n', "\r"));
    assert_eq!(typing::parts(""), []);
}

// spec(OS): An X11 app that reads a text's keys late, but before the next input or change of layout, still gets each character of a text with at most 96 different characters, besides spaces, tabs, and newlines.
#[test]
fn a_key_that_is_read_by_a_later_part_s_keymap_still_gives_its_character() {
    // 96 characters besides those with a key of their own, in several parts.
    let many: String = ('\u{100}'..'\u{160}').collect();
    let text = format!("{many} \t\n").repeat(30);
    let parts = typing::parts(&text);
    assert!(parts.len() > 2, "{}", parts.len());
    let last = &parts.last().unwrap().keymap;
    let late: String = parts.iter().map(|part| read(part, last)).collect();
    assert_eq!(late, text.replace('\n', "\r"));

    // With more, each part gives away the keys of the 48 typed longest ago,
    // also when one of those is typed again first.
    let more: String = ('\u{100}'..'\u{200}').collect();
    let again = more.replace('\u{160}', "\u{160}\u{101}");
    for (text, count) in [(more, 5), (again, 5)] {
        let parts = typing::parts(&text);
        assert_eq!(parts.len(), count);
        for [part, next] in parts.array_windows() {
            let typed: Vec<char> = read(part, &part.keymap).chars().collect();
            let late: Vec<char> = read(part, &next.keymap).chars().collect();
            assert!(typed.len() >= 48);
            assert_eq!(late[late.len() - 48..], typed[typed.len() - 48..]);
        }
    }
}

// spec(OS): A space, a tab, or a newline is never pressed with Shift.
#[test]
fn a_text_presses_shift_only_past_48_different_characters() {
    let shifts = |text: &str| {
        let parts = typing::parts(text);
        let mut actions = parts.iter().flat_map(|part| part.actions(false));
        actions.any(|action| matches!(action, Action::Key(KEY_LEFTSHIFT, _)))
    };
    let text: String = ('\u{100}'..'\u{130}').chain([' ', '\t', '\n']).collect();
    assert!(!shifts(&text));
    let shifted = text + "\u{130} \t\n";
    assert!(shifts(&shifted));
    assert_eq!(typed(&shifted), shifted.replace('\n', "\r"));
}
