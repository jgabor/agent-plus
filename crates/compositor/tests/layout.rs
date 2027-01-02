//! `vmm::input::Layout`, which `ap` reads from your keymap's XKB text,
//! against libxkbcommon, whose author didn't write it. Each keymap is the
//! text that libxkbcommon writes for a layout, or for several, as a Wayland
//! session sends it, with its keysyms as numbers, as libxkbcommon 1.12 and
//! later write them, and by their names, as earlier versions do. The keys
//! that the layout presses are pressed in libxkbcommon's own state of that
//! keymap, with the layout selected that `Layout` was read from. So are the
//! keys that the compositor types a text with, under its own keymaps, and
//! the keymaps that `ap`'s window on a Mac makes from a Mac's layout.

#![cfg(target_os = "linux")]

mod common;
// By its path, because a dependency would change the compositor's manifest,
// and so the digest that pins its guest layer.
#[path = "../../window/src/keymap.rs"]
mod mac;

use compositor::typing::{self, Action, Part};
use guest::protocol::MAX_KEYMAP;
use smithay::backend::input::KeyState;
use smithay::input::keyboard::xkb::{self, KeyDirection, Keycode, Keysym};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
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

/// The keysyms that `xkbcommon-keysyms.h` deprecates, by writing their
/// characters in parentheses, because others fit those better.
/// libxkbcommon 1.6 gives some of them for a character, and 1.13 none.
fn deprecated(keysym: u32) -> bool {
    matches!(
        keysym,
        0x8a2 | 0x8a3 | 0x8a6 | 0xaac | 0xabc..=0xabe | 0xaca | 0xacc..=0xacf | 0xadb..=0xaeb
            | 0xba3 | 0xba6 | 0xba8 | 0xba9 | 0xbc0 | 0xbc3 | 0xbc6 | 0xbd6 | 0xbd8 | 0xbda
            | 0xdde | 0xeff
    )
}

/// The other keysym that libxkbcommon has for the character of `keysym`: of
/// one that is older than Unicode's, Unicode's, and the other way around.
fn twin(keysym: Keysym) -> Option<Keysym> {
    static OLDER: LazyLock<BTreeMap<u32, Keysym>> = LazyLock::new(|| {
        let older = (0x100..=0xffff).filter(|keysym| !deprecated(*keysym));
        // The keypad's keysyms share ASCII's characters, and those of Latin-1
        // have no older keysym.
        older
            .map(Keysym::new)
            .map(|keysym| (xkb::keysym_to_utf32(keysym), keysym))
            .filter(|(character, _)| *character > 0xff)
            .collect()
    });
    let character = xkb::keysym_to_utf32(keysym);
    let older = *OLDER.get(&character)?;
    let unicode = Keysym::new(0x100_0000 | character);
    if keysym == older {
        Some(unicode)
    } else {
        (keysym == unicode).then_some(older)
    }
}

/// Checks that `layout` types each printable ASCII character, a newline,
/// and a tab, as libxkbcommon's `keymap` gives it with the layout at
/// `selected`. Checks that it presses the name that libxkbcommon has for
/// each keysym the layout gives, and for the other one of its character, and
/// refuses each other character and name of [`NAMED`], which no key gives with
/// at most Shift and AltGr.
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
    // Each keysym given goes by the other one of its character too.
    let keysyms = keysyms.flat_map(|keysym| [Some(keysym), twin(keysym)]);
    let names = (keysyms.flatten().map(xkb::keysym_get_name)).chain(NAMED.map(str::to_owned));
    for named in names {
        let keysym = xkb::keysym_from_name(&named, xkb::KEYSYM_NO_FLAGS);
        let pressed = layout.key_events(&named);
        let expected = [Some(keysym), twin(keysym)]
            .into_iter()
            .flatten()
            .find(|keysym| given.contains(&keysym.raw()));
        match expected {
            Some(keysym) => {
                let events = pressed.unwrap_or_else(|error| panic!("{name}: {error}"));
                let pressed = last_pressed(keymap, selected, &events);
                assert_eq!(pressed, keysym, "{named} in {name}: {events:?}");
            }
            None => assert_eq!(pressed, Err(format!("no key is named {named:?}")), "{name}"),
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
        check_modifiers(&name, &keymap(layout, variant, options));
    }
}

/// Checks that each of [`MODIFIERS`] presses the key of `keymap` that holds
/// it, or is refused when none does.
fn check_modifiers(name: &str, keymap: &xkb::Keymap) {
    let ours = ours(keymap);
    for (modifier, held, sides) in MODIFIERS {
        let pressed = ours.key_events(modifier);
        let Some(side) = sides
            .into_iter()
            .find(|side| first(keymap, 0, *side).is_some())
        else {
            let refused = Err(format!("no key is named {modifier:?}"));
            assert_eq!(pressed, refused, "{name}");
            continue;
        };
        let events = pressed.unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(
            last_pressed(keymap, 0, &events),
            side,
            "{modifier} in {name}"
        );
        let [press, _] = &events[..] else {
            panic!("{modifier} in {name} is {events:?}");
        };
        let mut state = xkb::State::new(keymap);
        state.update_key(keycode(press.code), KeyDirection::Down);
        let holds = state.mod_name_is_active(held, xkb::STATE_MODS_EFFECTIVE);
        assert!(holds, "{modifier} in {name} holds {held}");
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

// spec(OS): Once the key for `shift` is held, and AltGr's isn't, a key that gives a keysym with only Shift wins over one that gives it alone, so `ctrl+shift+less` gives `<` in the US layout.
#[test]
fn a_key_after_shift_gives_its_keysym_with_shift_held_where_one_does() {
    for (layout, variant, options) in LAYOUTS {
        let name = format!("{layout}({variant}) {options}");
        let keymap = keymap(layout, variant, options);
        let ours = ours(&keymap);
        let shift = codes(&ours, "shift");
        for keysym in given(&keymap, 0).into_iter().map(Keysym::new) {
            let named = xkb::keysym_get_name(keysym);
            let mut own = codes(&ours, &named);
            let mut state = state(&keymap, 0);
            for code in &shift {
                state.update_key(keycode(*code), KeyDirection::Down);
            }
            let gives = (KEYS.filter(|code| !shift.contains(code)))
                .find(|code| state.key_get_one_sym(keycode(*code)) == keysym);
            // A keysym that no key gives with only Shift, or that takes
            // AltGr, has its own keys all the same.
            if let ([_], Some(code)) = (own.as_slice(), gives) {
                own = vec![code];
            }
            own.retain(|code| !shift.contains(code));
            let expected = [shift.clone(), own].concat();
            let pressed = codes(&ours, &format!("shift+{named}"));
            assert_eq!(pressed, expected, "shift+{named} in {name}");
        }
    }
}

// spec(OS): Once the key for `shift` is held, and AltGr's isn't, a key that gives a keysym with only Shift wins over one that gives it alone, so `ctrl+shift+less` gives `<` in the US layout.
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
        let mut words = line.split(' ');
        let [name, number] = [(); 2].map(|()| words.next().unwrap());
        // The list is libxkbcommon 1.13.3's, and an earlier version lacks
        // its newest names.
        let keysym = xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS);
        if keysym != Keysym::NoSymbol {
            assert_eq!(u32::from_str_radix(number, 16), Ok(keysym.raw()), "{name}");
            // A few names are of Unicode's own keysyms, such as `squareroot`.
            let older = twin(keysym).filter(|twin| keysym < *twin);
            let character = older.map(|_| xkb::keysym_to_utf32(keysym));
            let listed = (words.next()).map(|point| u32::from_str_radix(point, 16).unwrap());
            assert_eq!(listed, character, "{name}");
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

/// Layouts that macOS 27.3 has, as its `UCKeyTranslate` gives them on an ANSI
/// and on an ISO keyboard. Each line has a key's virtual key code, and what it
/// types alone, with Shift, with Option, with both, and with Caps Lock, as code
/// points, or as `-` for nothing. After `dead:` is what a dead key types before
/// a space, and then, if it adds an accent to letters, the accent, a letter, and
/// that letter with the accent.
const MACS: [(&str, &str); 3] = [
    ("us", include_str!("../../window/tests/layouts/us.txt")),
    (
        "german",
        include_str!("../../window/tests/layouts/german.txt"),
    ),
    (
        "extended",
        include_str!("../../window/tests/layouts/extended.txt"),
    ),
];

/// What a dead key makes of a letter, from X11's `Compose` file for UTF-8.
const COMPOSE: [(&str, char, char); 28] = [
    ("dead_abovedot", 'w', 'ẇ'),
    ("dead_abovering", 'w', 'ẘ'),
    ("dead_acute", 'e', 'é'),
    ("dead_acute", 'w', 'ẃ'),
    ("dead_belowcircumflex", 'e', 'ḙ'),
    ("dead_belowcomma", 't', 'ț'),
    ("dead_belowdot", 'w', 'ẉ'),
    ("dead_belowmacron", 'r', 'ṟ'),
    ("dead_belowtilde", 'e', 'ḛ'),
    ("dead_breve", 'e', 'ĕ'),
    ("dead_caron", 'e', 'ě'),
    ("dead_cedilla", 'e', 'ȩ'),
    ("dead_circumflex", 'e', 'ê'),
    ("dead_circumflex", 'w', 'ŵ'),
    ("dead_diaeresis", 'e', 'ë'),
    ("dead_diaeresis", 'w', 'ẅ'),
    ("dead_doubleacute", 'u', 'ű'),
    ("dead_doublegrave", 'e', 'ȅ'),
    ("dead_grave", 'e', 'è'),
    ("dead_grave", 'w', 'ẁ'),
    ("dead_hook", 'e', 'ẻ'),
    ("dead_horn", 'u', 'ư'),
    ("dead_invertedbreve", 'e', 'ȇ'),
    ("dead_macron", 'e', 'ē'),
    ("dead_ogonek", 'e', 'ę'),
    ("dead_stroke", 't', 'ŧ'),
    ("dead_tilde", 'e', 'ẽ'),
    ("dead_tilde", 'o', 'õ'),
];

/// What the keys of a layout in [`MACS`] type, by their virtual key codes, and
/// for a dead key that adds an accent, XKB's name for it.
fn typed_on_a_mac(layout: &str) -> BTreeMap<u16, Vec<(mac::Typed, Option<&'static str>)>> {
    let text = |points: &str| -> String {
        let points = points.split('+').filter(|point| *point != "-");
        let character = |point| char::from_u32(u32::from_str_radix(point, 16).unwrap()).unwrap();
        points.map(character).collect()
    };
    let typed = |types: &str| {
        let Some(dead) = types.strip_prefix("dead:") else {
            let text = text(types);
            return (mac::Typed { text, accent: None }, None);
        };
        let dead: Vec<_> = dead.split(':').map(text).collect();
        let [before_space, accent, letter, after] = &dead[..] else {
            return (mac::Typed::dead(&dead[0], []), None);
        };
        let letters = [(); 2].map(|()| (letter.clone(), format!("{letter}{accent}")));
        let (name, ..) = (COMPOSE.iter())
            .find(|(_, alone, made)| [alone.to_string(), made.to_string()] == [&**letter, after])
            .unwrap();
        (mac::Typed::dead(before_space, letters), Some(*name))
    };
    let keys = layout.lines().map(|line| {
        let (key, types) = line.split_once(' ').unwrap();
        let key = u16::from_str_radix(key, 16).unwrap();
        (key, types.split(' ').map(typed).collect())
    });
    keys.collect()
}

/// The keymap that the window on a Mac makes of `typed`, for an ISO keyboard or
/// for another.
fn of_a_mac(typed: &BTreeMap<u16, Vec<(mac::Typed, Option<&str>)>>, iso: bool) -> xkb::Keymap {
    let layout = |key, shift, option| {
        typed[&key][usize::from(shift) + 2 * usize::from(option)]
            .0
            .clone()
    };
    let (text, refused) = mac::keymap(Some(&layout), iso);
    assert_eq!(refused, None);
    common::compiled(&text)
}

/// What the key of a Mac with the virtual key code `key` gives in `keymap`,
/// with the keys of `held` pressed first, on an ISO keyboard or on another.
fn on_a_mac(keymap: &xkb::Keymap, iso: bool, held: &[u16], key: u16) -> Keysym {
    let mut state = xkb::State::new(keymap);
    for held in held {
        state.update_key(
            keycode(mac::position(*held, iso).unwrap()),
            KeyDirection::Down,
        );
    }
    state.key_get_one_sym(keycode(mac::position(key, iso).unwrap()))
}

/// Whether two keysyms are the same, or of the same character.
fn same(one: Keysym, other: Keysym) -> bool {
    one == other || one.key_char().is_some() && one.key_char() == other.key_char()
}

const MAC_SHIFT: u16 = 0x38;
const MAC_RIGHT_OPTION: u16 = 0x3d;
const MAC_CAPS_LOCK: u16 = 0x39;

// spec(Run): On a Mac, a key types in the desktop what it types in the keyboard layout that you selected, or in the one that your input method uses, alone or with Shift, the right Option key, or both.
// spec(Run): A dead key stays dead if XKB has a dead key for the accent that it adds to letters, and any other types what it types before a space.
#[test]
fn a_mac_s_layout_types_in_the_desktop_what_it_types_on_the_mac() {
    let keyboards = MACS.map(|mac| [(mac, false), (mac, true)]);
    for ((name, layout), iso) in keyboards.into_iter().flatten() {
        let typed = typed_on_a_mac(layout);
        let keymap = of_a_mac(&typed, iso);
        for (key, _) in mac::CHARACTERS {
            let held = [
                &[][..],
                &[MAC_SHIFT],
                &[MAC_RIGHT_OPTION],
                &[MAC_SHIFT, MAC_RIGHT_OPTION],
            ];
            for (held, (typed, dead)) in held.into_iter().zip(&typed[&key]) {
                let given = on_a_mac(&keymap, iso, held, key);
                let expected = match (dead, typed.text.chars().next()) {
                    (Some(name), _) => xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS),
                    (None, Some(character)) => xkb::utf32_to_keysym(u32::from(character)),
                    (None, None) => Keysym::NoSymbol,
                };
                assert!(
                    same(given, expected),
                    "{key:#x} with {held:x?} in {name}: {given:?}"
                );
            }
            // Some versions of libxkbcommon make a capital of a letter that
            // has none on the key, such as `ß`, so only the others count.
            let [(alone, _), (shifted, _), _, _, (caps, _)] = &typed[&key][..] else {
                panic!("{key:#x} in {name}");
            };
            if alone.text != shifted.text && alone.text.to_uppercase() == shifted.text {
                let mut state = xkb::State::new(&keymap);
                let lock = keycode(mac::position(MAC_CAPS_LOCK, iso).unwrap());
                state.update_key(lock, KeyDirection::Down);
                state.update_key(lock, KeyDirection::Up);
                let given = state.key_get_utf8(keycode(mac::position(key, iso).unwrap()));
                assert_eq!(given, caps.text, "{key:#x} with Caps Lock in {name}");
            }
        }
        // `key` and `type` find the same keys in it, and the modifiers.
        check_layout(name, &ours(&keymap), &keymap, 0);
        check_modifiers(name, &keymap);
    }
}

// spec(Run): There, the right Option key is AltGr, the left one is Alt, Command is Super, Clear is Num Lock, and Help is Insert.
// spec(Run): While you hold Command, the desktop hears each key but a modifier released at once, because macOS doesn't say when you release it.
#[test]
fn a_mac_s_keys_that_linux_names_otherwise_have_their_place() {
    let keymap = of_a_mac(&typed_on_a_mac(MACS[0].1), false);
    // `kVK_RightOption`, `kVK_Option`, `kVK_Command`, `kVK_RightCommand`,
    // `kVK_ANSI_KeypadClear`, and `kVK_Help`.
    for (key, keysym) in [
        (MAC_RIGHT_OPTION, Keysym::ISO_Level3_Shift),
        (0x3a, Keysym::Alt_L),
        (0x37, Keysym::Super_L),
        (0x36, Keysym::Super_R),
        (0x47, Keysym::Num_Lock),
        (0x72, Keysym::Insert),
    ] {
        assert_eq!(on_a_mac(&keymap, false, &[], key), keysym, "{key:#x}");
    }
    // A modifier is a key that changes what the keymap's modifiers are, and
    // no lock is held.
    let named = mac::NAMED.map(|(key, code, _)| (key, code));
    for (key, code) in mac::CHARACTERS.into_iter().chain(named) {
        let mut state = xkb::State::new(&keymap);
        state.update_key(keycode(code), KeyDirection::Down);
        let held = state.serialize_mods(xkb::STATE_MODS_DEPRESSED) != 0;
        let lock = state.serialize_mods(xkb::STATE_MODS_LOCKED) != 0;
        assert_eq!(mac::released_by_command(code), !held || lock, "{key:#x}");
    }
}

// spec(Run): The desktop's Caps Lock becomes as it is on your Mac, and its Num Lock goes on, because a Mac's keypad always types numbers, when the window opens or gets your keyboard, when you click in it, and when Caps Lock or your layout changes while it has your keyboard.
#[test]
fn a_mac_s_locks_are_those_of_the_desktop() {
    // Under the Mac's own keymap, and under the desktop's default one.
    for keymap in [
        of_a_mac(&typed_on_a_mac(MACS[0].1), false),
        common::compiled(include_str!("../../vmm/src/us.xkb")),
    ] {
        for (caps_lock, letter) in [(true, "A"), (false, "a")] {
            let mut state = xkb::State::new(&keymap);
            state.update_mask(0, 0, mac::locks(caps_lock), 0, 0, 0);
            let locked = |name: &str| state.mod_name_is_active(name, xkb::STATE_MODS_LOCKED);
            assert_eq!(locked(xkb::MOD_NAME_CAPS), caps_lock);
            assert!(locked(xkb::MOD_NAME_NUM));
            // `kVK_ANSI_A` and `kVK_ANSI_Keypad7`.
            let typed = [0x00, 0x59].map(|key| {
                let code = mac::position(key, false).unwrap();
                state.key_get_utf8(keycode(code))
            });
            assert_eq!(typed, [letter, "7"]);
        }
    }
}

// The authors of the US and the German keymap know nothing of a Mac, and their
// keys are where an ANSI and an ISO keyboard have them.
// spec(Run): A key has the position in the desktop that it has on your keyboard.
#[test]
fn a_mac_s_keys_are_where_linux_has_them() {
    let us = common::compiled(include_str!("../../vmm/src/us.xkb"));
    let mac_s = of_a_mac(&typed_on_a_mac(MACS[0].1), false);
    let german = keymap("de", "", "");
    let on_iso = of_a_mac(&typed_on_a_mac(MACS[1].1), true);
    // A US keyboard lacks the keys that only ISO and JIS keyboards have, and a
    // German one those that only JIS ones have.
    for (linux_s, mac_s, iso, lacks) in [
        (&us, &mac_s, false, &[86, 89, 124][..]),
        (&german, &on_iso, true, &[89, 124]),
    ] {
        for (key, _) in mac::CHARACTERS {
            let code = mac::position(key, iso).unwrap();
            if lacks.contains(&code) {
                continue;
            }
            for held in [&[][..], &[MAC_SHIFT]] {
                let mut linux_s = state(linux_s, 0);
                for _ in held {
                    linux_s.update_key(keycode(KEY_LEFTSHIFT), KeyDirection::Down);
                }
                let expected = linux_s.key_get_one_sym(keycode(code));
                let given = on_a_mac(mac_s, iso, held, key);
                assert!(
                    same(given, expected),
                    "{key:#x} with {held:x?}: {given:?}, not {expected:?}"
                );
            }
        }
    }
    // The names that an agent's `key` presses have the same keys too, but for
    // the right Alt, which is AltGr.
    for named in NAMED {
        if !matches!(named, "Alt_R" | "ISO_Level3_Shift") {
            let keysym = xkb::keysym_from_name(named, xkb::KEYSYM_NO_FLAGS);
            let places = [first(&mac_s, 0, keysym), first(&us, 0, keysym)];
            assert_eq!(places[0], places[1], "{named}");
            assert!(places[0].is_some(), "{named}");
        }
    }
    // A Mac's keypad has no Num Lock, and always types.
    let mut numbers = xkb::State::new(&us);
    numbers.update_key(keycode(69), KeyDirection::Down);
    for code in [55, 74, 78, 83, 96, 98, 117].into_iter().chain(71..=73) {
        let expected = numbers.key_get_one_sym(keycode(code));
        let given = state(&mac_s, 0).key_get_one_sym(keycode(code));
        assert_eq!(given, expected, "{code}");
    }
    // A key has one place, and a place one key.
    for iso in [false, true] {
        let keys: Vec<_> = (mac::CHARACTERS.iter().map(|(key, _)| *key))
            .chain(mac::NAMED.map(|(key, ..)| key))
            .map(|key| (key, mac::position(key, iso).unwrap()))
            .collect();
        assert!(keys.iter().all(|(_, code)| KEYS.contains(code)));
        let (macs, codes): (BTreeSet<_>, BTreeSet<_>) = keys.iter().copied().unzip();
        assert_eq!([macs.len(), codes.len()], [keys.len(); 2]);
    }
}

// spec(Run): A dead key stays dead if XKB has a dead key for the accent that it adds to letters, and any other types what it types before a space.
// spec(Run): If it adds more than one accent, it is the one that most letters get, or the first in Unicode of those that as many get.
// spec(Run): A key that types more than one character at once types nothing.
#[test]
fn a_mac_s_key_that_xkb_has_no_keysym_for_types_what_it_can() {
    let typed = |text: &str| mac::Typed {
        text: text.to_owned(),
        accent: None,
    };
    // A dead key, and what each of these letters is after it, with its accent
    // as a character of its own.
    let dead = |text: &str, after: [&str; 4]| {
        let alone = ["a", "l", "o", "="].map(str::to_owned);
        let letters = alone.into_iter().zip(after.map(str::to_owned));
        // After it, keys that type nothing alone type its sign.
        let others = [(); 3].map(|()| (String::new(), text.trim_end().to_owned()));
        mac::Typed::dead(text, letters.chain(others))
    };
    let layout = |key, shift, option| match (key, shift, option) {
        // The keys of A, S, D, F, and H. The one of G types nothing.
        (0x00, false, false) => typed("лж"),
        (0x00, true, false) => typed("😀"),
        (0x00, false, true) => typed("\u{10}"),
        // As in the Māori layout, whose dead key adds no grave accent, and as
        // one that strokes letters, and adds another accent to one of them.
        (0x01, false, false) => dead("`", ["a\u{304}", "`l", "o\u{304}", "`="]),
        (0x01, true, false) => dead("- ", ["a\u{304}", "ł", "ø", "-="]),
        (0x01, false, true) => dead(" ", ["", "", "", ""]),
        // An accent that no letter has, one that only one has, as `]` of the
        // Canadian French layout for a PC, two that as many have, and one that
        // XKB has no name for.
        (0x02, false, false) => dead("", ["a", "l", "o", "=\u{303}"]),
        (0x02, true, false) => dead("¸", ["¸a", "¸l", "o\u{327}", "¸="]),
        (0x02, true, true) => dead("˚", ["a\u{30a}", "l", "ø", "="]),
        (0x02, false, true) => dead("ʔ ", ["a\u{f39}", "l\u{f39}", "o", "="]),
        // Accents that no layout in `MACS` has, which X11's `Compose` names.
        (0x03, false, false) => dead("᾽", ["a\u{313}", "l", "o\u{313}", "="]),
        (0x03, true, false) => dead("῾", ["a\u{314}", "l", "o\u{314}", "="]),
        (0x03, false, true) => dead("῀", ["a\u{342}", "l", "o\u{342}", "="]),
        (0x03, true, true) => dead("˳", ["a\u{325}", "l", "o\u{325}", "="]),
        (0x04, false, false) => dead("ι", ["a\u{345}", "l", "o\u{345}", "="]),
        (0x41, ..) => typed(","),
        _ => typed(""),
    };
    let (text, refused) = mac::keymap(Some(&layout), false);
    assert_eq!(refused, None);
    // A control character has no keysym to name.
    assert!(!text.contains("U0010"), "{text}");
    let keymap = common::compiled(&text);
    let (shift, option) = ([MAC_SHIFT], [MAC_RIGHT_OPTION]);
    for (key, held, keysym) in [
        (0x00, &[][..], "NoSymbol"),
        (0x00, &shift, "U1F600"),
        (0x00, &option, "NoSymbol"),
        (0x01, &[], "dead_macron"),
        (0x01, &shift, "dead_stroke"),
        (0x01, &option, "space"),
        (0x02, &[], "NoSymbol"),
        (0x02, &shift, "dead_cedilla"),
        (0x02, &[MAC_SHIFT, MAC_RIGHT_OPTION], "dead_abovering"),
        (0x02, &option, "U0294"),
        (0x03, &[], "dead_psili"),
        (0x03, &shift, "dead_dasia"),
        (0x03, &option, "dead_perispomeni"),
        (0x03, &[MAC_SHIFT, MAC_RIGHT_OPTION], "dead_belowring"),
        (0x04, &[], "dead_iota"),
        (0x05, &[], "NoSymbol"),
        (0x41, &[], "KP_Separator"),
    ] {
        let expected = xkb::keysym_from_name(keysym, xkb::KEYSYM_NO_FLAGS);
        let given = on_a_mac(&keymap, false, held, key);
        assert_eq!(given, expected, "{key:#x} with {held:x?}");
    }
}

// X11's `Compose` names these letters by the keysyms that are older than
// Unicode's, as libxkbcommon does, so a dead key composes with no other.
#[test]
fn a_mac_s_greek_and_cyrillic_letters_compose() {
    let letters: Vec<_> = ('Α'..='Ω').chain('α'..='ω').chain('А'..='я').collect();
    for letters in letters.chunks(mac::CHARACTERS.len()) {
        let letter = |key| {
            let at = mac::CHARACTERS.iter().position(|(known, _)| *known == key);
            letters.get(at?).copied()
        };
        let layout = |key, _, _| mac::Typed {
            text: letter(key).map(String::from).unwrap_or_default(),
            accent: None,
        };
        let keymap = common::compiled(&mac::keymap(Some(&layout), false).0);
        for (key, _) in mac::CHARACTERS {
            // Unicode has no capital of the final sigma.
            if let Some(letter) = letter(key).filter(|letter| *letter != '\u{3a2}') {
                let expected = xkb::utf32_to_keysym(u32::from(letter));
                assert_eq!(on_a_mac(&keymap, false, &[], key), expected, "{letter}");
            }
        }
    }
}

// spec(Run): If macOS doesn't say what the keys of your layout type, `ap` says so, and the desktop uses its default layout.
#[test]
fn a_mac_s_layout_with_no_keys_leaves_the_desktop_its_default() {
    let nothing = |_, _, _| mac::Typed::default();
    for layout in [
        None,
        Some(&nothing as &dyn Fn(u16, bool, bool) -> mac::Typed),
    ] {
        let (keymap, refused) = mac::keymap(layout, false);
        // An empty keymap is what asks for the default layout.
        assert_eq!(keymap, "");
        let why = refused.expect("you hear why");
        assert!(why.contains("your keyboard layout"), "{why}");
        assert!(
            why.ends_with("the desktop uses its default layout"),
            "{why}"
        );
    }
}

#[test]
fn no_mac_s_keymap_is_past_what_the_guest_takes() {
    let widest = |_, _, _| mac::Typed {
        text: char::MAX.to_string(),
        accent: None,
    };
    let (keymap, _) = mac::keymap(Some(&widest), false);
    assert!(keymap.len() < MAX_KEYMAP / 8, "{}", keymap.len());
}
