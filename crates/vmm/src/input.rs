//! The virtio-input devices: a keyboard, and a pointer with an absolute
//! position and a wheel. The host writes their events, and the guest's
//! kernel reads them as evdev devices.
//!
//! Events wait in a bounded queue until the guest offers buffers for them.
//! The guest may send the devices nothing but status, of which the keyboard
//! keeps whether its Caps Lock LED is on, and they ignore the rest. Its
//! config space queries are answered from what the device is, so nothing it
//! writes there is kept beyond which query it asks.

use std::cmp::Ordering;
use std::collections::{BTreeMap, VecDeque};
use std::sync::LazyLock;

pub use desktop::input::{
    ABS_X, ABS_Y, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_ABS, EV_KEY, EV_LED, EV_REL, EV_SYN,
    KEY_ENTER, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_TAB, LED_CAPSL,
    REL_HWHEEL, REL_WHEEL, ROWS, SYN_REPORT,
};

use crate::gpu::{HEIGHT, WIDTH};
use crate::memory::GuestMemory;
use crate::virtio::Transport;

/// The most events the device holds for the guest, which is eight
/// kilobytes of them. A sequence that would take more is refused whole.
pub const MAX_QUEUED: usize = 1024;

const DEVICE_ID: u32 = 18;
const QUEUE_SIZE: u16 = 64;
const EVENTS: usize = 0;
const STATUS_QUEUE: usize = 1;
const QUEUES: usize = 2;
const STATUS: u64 = 0x070;
const CONFIG: u64 = 0x100;

const ID_NAME: u8 = 0x01;
const ID_DEVIDS: u8 = 0x03;
const EV_BITS: u8 = 0x11;
const ABS_INFO: u8 = 0x12;
/// The select, subselect, and size, then five reserved bytes.
const CONFIG_HEADER: usize = 8;
const BUS_VIRTUAL: u16 = 0x06;
/// The first and last key a keyboard has a code for, from Escape to the
/// microphone's mute.
pub const KEYS: std::ops::RangeInclusive<u16> = 1..=248;

/// Which device: they differ only in what they report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Keyboard,
    Pointer,
}

/// One event, as evdev has it: its type, its code, and its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

impl Event {
    /// How many bytes an event takes, as [`Event::to_bytes`] writes it.
    pub const BYTES: usize = 8;

    /// The event as the device's queue holds it: its type, code, and value,
    /// little-endian.
    pub fn to_bytes(self) -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        bytes[..2].copy_from_slice(&self.kind.to_le_bytes());
        bytes[2..4].copy_from_slice(&self.code.to_le_bytes());
        bytes[4..].copy_from_slice(&self.value.to_le_bytes());
        bytes
    }

    /// The event that [`Event::to_bytes`] wrote as `bytes`.
    pub fn from_bytes(bytes: [u8; Self::BYTES]) -> Self {
        let [k0, k1, c0, c1, v0, v1, v2, v3] = bytes;
        Self {
            kind: u16::from_le_bytes([k0, k1]),
            code: u16::from_le_bytes([c0, c1]),
            value: i32::from_le_bytes([v0, v1, v2, v3]),
        }
    }
}

/// The device's queue has no room for a sequence, which is dropped whole.
#[derive(Debug, PartialEq, Eq)]
pub struct Full;

/// A virtio-input device, and the events the host has queued for it.
pub struct Input {
    kind: Kind,
    transport: Transport,
    /// What the guest's last config space query asks for.
    select: u8,
    subselect: u8,
    queued: VecDeque<[u8; Event::BYTES]>,
    /// Whether the guest last turned the Caps Lock LED on.
    caps_lock: bool,
}

impl Input {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            transport: Transport::new(DEVICE_ID, 0, Vec::new(), QUEUES, QUEUE_SIZE),
            select: 0,
            subselect: 0,
            queued: VecDeque::new(),
            caps_lock: false,
        }
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Whether the keyboard's Caps Lock LED is on, as the guest says.
    pub fn caps_lock(&self) -> bool {
        self.caps_lock
    }

    /// Queues `events`, then a report that ends them, so the guest reads
    /// them as one. A sequence that doesn't fit beside what waits already
    /// is refused whole, and the guest sees none of it. Returns true if the
    /// guest should get an interrupt, because it got some of what waits.
    pub fn send(&mut self, memory: &GuestMemory, events: &[Event]) -> Result<bool, Full> {
        if events.len() >= MAX_QUEUED - self.queued.len() {
            return Err(Full);
        }
        let report = Event {
            kind: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        };
        for event in events.iter().chain([&report]) {
            self.queued.push_back(event.to_bytes());
        }
        Ok(self.deliver(memory))
    }

    /// Handles a guest read of the device's registers or its config space.
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        if offset < CONFIG {
            return self.transport.read(offset, data);
        }
        data.fill(0);
        let config = self.config();
        let start = usize::try_from(offset - CONFIG).unwrap_or(usize::MAX);
        for (at, byte) in data.iter_mut().enumerate() {
            if let Some(value) = start.checked_add(at).and_then(|at| config.get(at)) {
                *byte = *value;
            }
        }
    }

    /// Handles a guest write to the device's registers, or to the select
    /// and subselect of its config space, and serves the queue it notifies.
    /// Returns true if the guest should get an interrupt.
    pub fn write(&mut self, memory: &GuestMemory, offset: u64, data: &[u8]) -> bool {
        if offset >= CONFIG {
            for (at, value) in data.iter().enumerate() {
                match (offset - CONFIG).checked_add(at as u64) {
                    Some(0) => self.select = *value,
                    Some(1) => self.subselect = *value,
                    _ => {}
                }
            }
            return false;
        }
        let notified = self.transport.write(offset, data);
        // A reset forgets the query and the LED, but not the events, which
        // wait for the next driver's buffers. Linux resets a device before it
        // drives it.
        if offset == STATUS && data == [0; 4] {
            self.select = 0;
            self.subselect = 0;
            self.caps_lock = false;
        }
        match notified.map(usize::from) {
            Some(EVENTS) => self.deliver(memory),
            Some(STATUS_QUEUE) => self.take_status(memory),
            _ => false,
        }
    }

    /// Puts queued events in the buffers the guest offered, one an event.
    /// A buffer too small for one goes back empty, and the event waits.
    fn deliver(&mut self, memory: &GuestMemory) -> bool {
        let mut used = false;
        // As in the block device, a guest whose ring writes publish more
        // buffers waits for its next notification.
        for _ in 0..QUEUE_SIZE {
            let Some(event) = self.queued.front() else {
                break;
            };
            let Some(queue) = self.transport.queue(EVENTS) else {
                break;
            };
            // A broken ring has already stopped the queue.
            let Ok(Some(chain)) = queue.pop(memory) else {
                break;
            };
            let buffer = chain.buffers.iter().find(|buffer| buffer.writable);
            let written = buffer.is_some_and(|buffer| {
                buffer.len as usize >= Event::BYTES && memory.write(buffer.address, event).is_ok()
            });
            if written {
                self.queued.pop_front();
            }
            let len = if written { Event::BYTES as u32 } else { 0 };
            if queue.add_used(memory, chain.head, len).is_err() {
                break;
            }
            used = true;
        }
        if used {
            self.transport.signal_used();
        }
        used
    }

    /// Takes what the guest sent on the status queue, one event a buffer, as
    /// far as one ring's worth, and keeps what it says of the Caps Lock LED.
    fn take_status(&mut self, memory: &GuestMemory) -> bool {
        let mut used = false;
        for _ in 0..QUEUE_SIZE {
            let Some(queue) = self.transport.queue(STATUS_QUEUE) else {
                break;
            };
            let Ok(Some(chain)) = queue.pop(memory) else {
                break;
            };
            let mut event = [0; Event::BYTES];
            let sent = chain.read(memory, 0, &mut event);
            let event = Event::from_bytes(event);
            if sent && (event.kind, event.code) == (EV_LED, LED_CAPSL) {
                self.caps_lock = event.value != 0;
            }
            if queue.add_used(memory, chain.head, 0).is_err() {
                break;
            }
            used = true;
        }
        if used {
            self.transport.signal_used();
        }
        used
    }

    /// The config space, as the guest's last query has it: the select, the
    /// subselect, the size of the answer, and the answer.
    fn config(&self) -> Vec<u8> {
        let answer = self.answer();
        let mut config = vec![self.select, self.subselect, answer.len() as u8];
        config.resize(CONFIG_HEADER, 0);
        config.extend(answer);
        config
    }

    /// What the device says to the guest's query, which is nothing for a
    /// query it has no answer to.
    fn answer(&self) -> Vec<u8> {
        let keyboard = self.kind == Kind::Keyboard;
        match (self.select, self.subselect) {
            (ID_NAME, 0) if keyboard => b"Agent+ keyboard".to_vec(),
            (ID_NAME, 0) => b"Agent+ pointer".to_vec(),
            (ID_DEVIDS, 0) => {
                let product = if keyboard { 1 } else { 2 };
                [BUS_VIRTUAL, 0, product, 1]
                    .iter()
                    .flat_map(|field: &u16| field.to_le_bytes())
                    .collect()
            }
            (EV_BITS, kind) => bitmap(match (u16::from(kind), keyboard) {
                (EV_KEY, true) => KEYS.collect(),
                (EV_KEY, false) => vec![BTN_LEFT, BTN_RIGHT, BTN_MIDDLE],
                (EV_REL, false) => vec![REL_HWHEEL, REL_WHEEL],
                (EV_ABS, false) => vec![ABS_X, ABS_Y],
                (EV_LED, true) => vec![LED_CAPSL],
                _ => Vec::new(),
            }),
            (ABS_INFO, axis) if !keyboard => {
                let last = match u16::from(axis) {
                    ABS_X => WIDTH - 1,
                    ABS_Y => HEIGHT - 1,
                    _ => return Vec::new(),
                };
                // The least, the most, the fuzz, the flat, and the resolution.
                [0, last, 0, 0, 0]
                    .iter()
                    .flat_map(|field: &u32| field.to_le_bytes())
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}

/// The modifiers' names, and the XKB names of the keysyms that their left
/// keys give, and their right keys.
const MODIFIERS: [(&str, [&str; 2]); 4] = [
    ("ctrl", ["Control_L", "Control_R"]),
    ("alt", ["Alt_L", "Alt_R"]),
    ("shift", ["Shift_L", "Shift_R"]),
    ("super", ["Super_L", "Super_R"]),
];
/// Each XKB keysym name, and its keysym in hexadecimal after a space, a line
/// each, in the names' byte order. A keysym that is older than Unicode's for
/// its character has that character's code point after another space. They are
/// every name in libxkbcommon 1.13.3's `xkbcommon-keysyms.h`, without
/// `XKB_KEY_`. The notices in that header are in `keysyms.txt.LICENSE`.
const KEYSYMS: &str = include_str!("keysyms.txt");
/// The keymap that the guest's desktop starts with, as libxkbcommon writes
/// it: the US layout of a `pc105` keyboard in Debian 13's `xkb-data`. Its
/// license, `us.xkb.LICENSE`, is that package's `copyright` file, and then the
/// notice in `symbols/inet`, which the file leaves out.
const US: &str = include_str!("us.xkb");
/// The keysym that Shift's key gives alone.
const SHIFT_L: u32 = 0xffe1;
/// The keysym that AltGr's key gives alone.
const ISO_LEVEL3_SHIFT: u32 = 0xfe03;

/// The modifiers that a key can be held with to give a keysym, as a keymap's
/// key types name them, and the keysym that the key that holds each gives
/// alone: Shift, and AltGr.
const HOLDING: [(&str, u32); 2] = [("Shift", SHIFT_L), ("LevelThree", ISO_LEVEL3_SHIFT)];
/// What a key can be held with to give a keysym, in the order a layout
/// prefers: nothing, then Shift, AltGr, and both, with Shift's key pressed
/// first, or else AltGr's.
const HELD: [&[&str]; 5] = [
    &[],
    &["Shift"],
    &["LevelThree"],
    &["Shift", "LevelThree"],
    &["LevelThree", "Shift"],
];

/// The keysym that types `character`: its own for printable ASCII, and
/// `Return` and `Tab` for a newline and a tab. No other character has one.
fn character_keysym(character: char) -> Option<u32> {
    match character {
        ' '..='~' => Some(u32::from(character)),
        '\n' => keysym("Return"),
        '\t' => keysym("Tab"),
        _ => None,
    }
}

/// The keysym that XKB text or a caller gives as `name`: a name of
/// [`KEYSYMS`], `U` and a character's code point in hexadecimal, such as
/// `U2212`, or the keysym itself, such as `0x100002b`. libxkbcommon names a
/// keysym in one of the last two ways when its list has no name for it.
/// `NoSymbol` and `VoidSymbol` give none.
fn keysym(name: &str) -> Option<u32> {
    let keysym = listed(name).or_else(|| match name.split_at_checked(1)? {
        ("U", digits) => match hexadecimal(digits)? {
            latin @ (0x20..=0x7e | 0xa0..=0xff) => Some(latin),
            other @ 0x100..=0x10_ffff => Some(0x100_0000 | other),
            _ => None,
        },
        _ => hexadecimal(name.strip_prefix("0x")?),
    });
    keysym.filter(|keysym| !matches!(keysym, 0 | 0xff_ffff))
}

/// The keysym that [`KEYSYMS`] gives `name`, found by halving what is left
/// of the list at the line in its middle.
fn listed(name: &str) -> Option<u32> {
    let mut rest = KEYSYMS;
    while !rest.is_empty() {
        let (before, after) = rest.split_at(rest.len() / 2);
        let start = before.rfind('\n').map_or(0, |at| at + 1);
        let end = after
            .find('\n')
            .map_or(rest.len(), |at| before.len() + at + 1);
        let mut words = rest[start..end].split_whitespace();
        let (known, keysym) = (words.next()?, words.next()?);
        rest = match name.cmp(known) {
            Ordering::Equal => return hexadecimal(keysym),
            Ordering::Less => &rest[..start],
            Ordering::Greater => &rest[end..],
        };
    }
    None
}

/// The other keysym of the character that `keysym` gives, if [`KEYSYMS`] has an
/// older one than Unicode's for it: `U0456` for `Ukrainian_i`, and the other
/// way around.
fn twin(keysym: u32) -> Option<u32> {
    KEYSYMS.lines().find_map(|line| {
        let mut numbers = line.split(' ').skip(1).filter_map(hexadecimal);
        let (older, unicode) = (numbers.next()?, 0x100_0000 | numbers.next()?);
        if keysym == older {
            Some(unicode)
        } else {
            (keysym == unicode).then_some(older)
        }
    })
}

fn hexadecimal(digits: &str) -> Option<u32> {
    u32::from_str_radix(digits, 16).ok()
}

fn key(code: u16, value: i32) -> Event {
    Event {
        kind: EV_KEY,
        code,
        value,
    }
}

/// A keyboard layout, as the keys that give each keysym: for each keysym,
/// the codes of the keys to hold, and then the code of the key that gives
/// it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    keys: BTreeMap<u32, Vec<u16>>,
    /// For each keysym that `keys` gives alone, and that another key is the
    /// first to give with Shift held: the codes of Shift's key and that one.
    shifted: BTreeMap<u32, Vec<u16>>,
}

impl Default for Layout {
    /// The guest's default layout, US English. Each character of [`ROWS`] has
    /// its key there, because [`US`] also gives `<`, `(`, and `)` alone to keys
    /// that a US keyboard lacks.
    fn default() -> Self {
        static DEFAULT: LazyLock<Layout> = LazyLock::new(|| {
            let mut layout = Layout::from_keymap(US, 0).expect("the US keymap has keys");
            for (first, plain, shifted) in ROWS {
                for (code, (plain, shifted)) in (first..).zip(plain.chars().zip(shifted.chars())) {
                    layout.keys.insert(u32::from(plain), vec![code]);
                    let held = vec![KEY_LEFTSHIFT, code];
                    layout.keys.insert(u32::from(shifted), held);
                }
            }
            layout
        });
        DEFAULT.clone()
    }
}

impl Layout {
    /// The layout that the group at `layout`, from 0, of `keymap` holds,
    /// as XKB text of the kind libxkbcommon writes, with each keysym a
    /// number or a name that [`Layout::key_events`] takes. As in
    /// libxkbcommon's state, an index past the keymap's groups wraps around
    /// to its first, and a key with fewer groups than that, such as one
    /// that only the first group has, gives its own at that index wrapped
    /// around in the same way. A keysym is in it when a key
    /// gives it alone, or held with Shift, AltGr, or both, which are the
    /// keys that give `Shift_L` and `ISO_Level3_Shift` alone, and isn't
    /// held. Of the keys that give a
    /// keysym, the layout presses the one held with the least, in that
    /// order, and then the one with the lowest code. Only keys with a code
    /// in [`KEYS`] count. `None` if no key gives a keysym.
    pub fn from_keymap(keymap: &str, layout: u32) -> Option<Self> {
        let words = words(keymap);
        let keymap = (split(&words, ";").into_iter())
            .find(|statement| statement.first() == Some(&"xkb_keymap"))
            .and_then(|statement| inside(statement, "{", "}"))?;
        let sections = split(keymap, ";");
        let section = |kind: &str| {
            (sections.iter())
                .find(|statement| statement.first() == Some(&kind))
                .and_then(|statement| inside(statement, "{", "}"))
                .unwrap_or_default()
        };
        let codes: BTreeMap<&str, u16> = (split(section("xkb_keycodes"), ";").into_iter())
            .filter_map(|statement| match statement {
                [name, "=", number] if name.starts_with('<') => {
                    let code = number.parse::<u16>().ok()?.checked_sub(8)?;
                    KEYS.contains(&code).then_some((*name, code))
                }
                _ => None,
            })
            .collect();
        let mut types = BTreeMap::new();
        for statement in split(section("xkb_types"), ";") {
            if let (["type", name, ..], Some(body)) = (statement, inside(statement, "{", "}")) {
                types.insert(name.trim_matches('"'), Type::read(body));
            }
        }
        // Each key's name, the type it names for every group, and the type
        // and the list of symbols it gives each group, by the group's number
        // from 1. A list that names no group is the first's.
        let mut listed = Vec::new();
        for statement in split(section("xkb_symbols"), ";") {
            let (["key", name, ..], Some(body)) = (statement, inside(statement, "{", "}")) else {
                continue;
            };
            let (mut every, mut named, mut lists) = (None, BTreeMap::new(), BTreeMap::new());
            for item in split(body, ",") {
                match item {
                    ["type", "=", kind] => every = Some(*kind),
                    ["type", "[", group, "]", "=", kind] => {
                        if let Some(group) = numbered(group, "group") {
                            named.insert(group, *kind);
                        }
                    }
                    ["symbols", "[", group, "]", "=", list @ ..] => {
                        if let (Some(group), Some(list)) =
                            (numbered(group, "group"), inside(list, "[", "]"))
                        {
                            lists.insert(group, list);
                        }
                    }
                    ["[", ..] => {
                        if let Some(list) = inside(item, "[", "]") {
                            lists.entry(1).or_insert(list);
                        }
                    }
                    _ => {}
                }
            }
            listed.push((*name, every, named, lists));
        }
        // A key has as many groups as the number of its last list, and the
        // keymap as many as the key with the most.
        let groups = (listed.iter())
            .filter_map(|(.., lists)| lists.keys().next_back().copied())
            .max()
            .unwrap_or(1);
        let layout = layout as usize % groups.max(1);
        let mut keys = Vec::new();
        for (name, every, named, lists) in listed {
            let Some(&groups) = lists.keys().next_back() else {
                continue;
            };
            let group = layout % groups.max(1) + 1;
            let (Some(code), Some(symbols)) = (codes.get(name), lists.get(&group)) else {
                continue;
            };
            let named = named.get(&group).or(every.as_ref());
            let levels = split(symbols, ",");
            let kind = match named {
                Some(named) => types.get(named.trim_matches('"')).cloned(),
                None => {
                    // libxkbcommon picks the type by the first keysym of
                    // each of the first two levels. A keypad key's type is
                    // the keymap's, by its name, because options such as
                    // `numpad:pc` change it.
                    let on_keypad = (levels.iter().take(2))
                        .filter_map(|level| level.iter().find(|word| **word != "{"))
                        .any(|word| matches!(keysym(word), Some(0xff80..=0xffbd)));
                    let keypad = match levels.len() {
                        2 => Some("KEYPAD"),
                        3 | 4 => Some("FOUR_LEVEL_KEYPAD"),
                        _ => None,
                    };
                    let keypad = keypad
                        .filter(|_| on_keypad)
                        .and_then(|name| types.get(name));
                    let automatic = || Type::automatic(levels.len(), on_keypad);
                    Some(keypad.cloned().unwrap_or_else(automatic))
                }
            };
            // A level of more than one keysym, or of none, gives none here.
            let levels: Vec<Option<u32>> = (levels.into_iter())
                .map(|level| match level {
                    [word] => keysym(word),
                    _ => None,
                })
                .collect();
            if let Some(kind) = kind {
                keys.push((*code, kind, levels));
            }
        }
        keys.sort_by_key(|(code, ..)| *code);
        let mut layout: BTreeMap<u32, Vec<u16>> = BTreeMap::new();
        let mut shifted = BTreeMap::new();
        for held in HELD {
            let holding: Option<Vec<u16>> = (held.iter())
                .map(|modifier| {
                    let (_, keysym) = HOLDING.iter().find(|(known, _)| known == modifier)?;
                    match layout.get(keysym)?.as_slice() {
                        [code] => Some(*code),
                        _ => None,
                    }
                })
                .collect();
            let Some(holding) = holding else {
                continue;
            };
            // Each key held gives its modifier's keysym with those before it
            // held, or it holds nothing.
            let holds = |(at, code): (usize, &u16)| {
                let (_, keysym) = HOLDING.iter().find(|(known, _)| *known == held[at])?;
                let (_, kind, levels) = keys.iter().find(|(known, ..)| known == code)?;
                (*levels.get(kind.level(&held[..at]) - 1)? == Some(*keysym)).then_some(())
            };
            if holding.iter().enumerate().any(|key| holds(key).is_none()) {
                continue;
            }
            // A key that is held gives no keysym pressed as well.
            let pressed = keys.iter().filter(|(code, ..)| !holding.contains(code));
            for (code, kind, levels) in pressed {
                let at = kind.level(held) - 1;
                if let Some(Some(keysym)) = levels.get(at) {
                    let codes = || holding.iter().copied().chain([*code]).collect();
                    layout.entry(*keysym).or_insert_with(codes);
                    if *held == ["Shift"] {
                        shifted.entry(*keysym).or_insert_with(codes);
                    }
                }
            }
        }
        shifted.retain(|keysym, codes: &mut Vec<u16>| layout[keysym].last() != codes.last());
        (!layout.is_empty()).then_some(Self {
            keys: layout,
            shifted,
        })
    }

    /// The keys that give `keysym`, in order: those to hold, and then the
    /// one that gives it.
    fn keys(&self, keysym: u32) -> Option<&[u16]> {
        self.keys.get(&keysym).map(Vec::as_slice)
    }

    /// The events that press the keys `keys` names, joined by `+`, in
    /// order, and release them in reverse order, each event a report of its
    /// own. A name is one of the modifiers `ctrl`, `alt`, `shift`, and
    /// `super`, which is the key that gives `Control_L`, `Alt_L`,
    /// `Shift_L`, or `Super_L` alone in this layout, or else `Control_R`,
    /// `Alt_R`, `Shift_R`, or `Super_R`. Any other is the XKB name of a
    /// keysym that a key gives in this layout, which presses the keys it is
    /// held with first. If none gives it, one that gives the other keysym of
    /// its character is pressed. Once Shift's key is held, and AltGr's isn't, a key
    /// that gives the keysym with only Shift wins over one that gives it
    /// alone. A key that two names press is pressed once. Fails with the
    /// reason, and no events, for a name with no key.
    pub fn key_events(&self, keys: &str) -> Result<Vec<Event>, String> {
        let alone = |keysym| match self.keys(keysym)? {
            alone @ [_] => Some(alone),
            _ => None,
        };
        let mut codes: Vec<u16> = Vec::new();
        let given = |keysym, codes: &[u16]| {
            let alt_gr = alone(ISO_LEVEL3_SHIFT).is_some_and(|key| codes.contains(&key[0]));
            let shifted = self.shifted.get(&keysym).map(Vec::as_slice);
            let shifted = shifted.filter(|keys| codes.contains(&keys[0]) && !alt_gr);
            shifted.or_else(|| self.keys(keysym))
        };
        for name in keys.split('+') {
            let pressed = match MODIFIERS.iter().find(|(known, _)| *known == name) {
                Some((_, sides)) => sides.iter().find_map(|side| alone(keysym(side)?)),
                None => keysym(name).and_then(|keysym| {
                    given(keysym, &codes).or_else(|| given(twin(keysym)?, &codes))
                }),
            };
            let pressed = pressed.ok_or_else(|| format!("no key is named {name:?}"))?;
            for code in pressed {
                if !codes.contains(code) {
                    codes.push(*code);
                }
            }
        }
        let pressed = codes.iter().map(|code| key(*code, 1));
        let released = codes.iter().rev().map(|code| key(*code, 0));
        Ok(pressed.chain(released).collect())
    }

    /// The events that type `text` in this layout, each a report of its
    /// own: for each character, the key that gives its keysym pressed and
    /// released, inside the keys it is held with. `None` if a character has
    /// no key, or isn't printable ASCII, a newline, or a tab.
    pub fn type_events(&self, text: &str) -> Option<Vec<Event>> {
        let mut events = Vec::new();
        for character in text.chars() {
            let codes = self.keys(character_keysym(character)?)?;
            let (code, held) = codes.split_last()?;
            events.extend(held.iter().map(|code| key(*code, 1)));
            events.extend([key(*code, 1), key(*code, 0)]);
            events.extend(held.iter().rev().map(|code| key(*code, 0)));
        }
        Some(events)
    }
}

/// A key type of an XKB keymap: the modifiers it reads, and the level that
/// each set of them picks. A set with no level picks the first.
#[derive(Clone)]
struct Type<'a> {
    modifiers: Vec<&'a str>,
    levels: Vec<(Vec<&'a str>, usize)>,
}

impl<'a> Type<'a> {
    /// The type that the statements of `body` declare.
    fn read(body: &[&'a str]) -> Self {
        let mut kind = Type {
            modifiers: Vec::new(),
            levels: Vec::new(),
        };
        for statement in split(body, ";") {
            match statement {
                ["modifiers", "=", mask @ ..] => kind.modifiers = modifiers(mask),
                ["map", "[", mask @ .., "]", "=", level] => {
                    if let Some(level) = numbered(level, "level").filter(|level| *level > 0) {
                        kind.levels.push((modifiers(mask), level));
                    }
                }
                _ => {}
            }
        }
        kind
    }

    /// The type that libxkbcommon gives a key of `width` levels that names
    /// none, as xkeyboard-config defines it and as far as Shift and AltGr
    /// pick its levels, where `keypad` says a keypad keysym is among its
    /// first two. Shift picks the second level of a key with two to four,
    /// AltGr the third of one with three or four, and both the fourth. On a
    /// keypad key, Shift picks the first instead, and only of one with three
    /// or four. A key of one level, or of more than four, has only its
    /// first.
    fn automatic(width: usize, keypad: bool) -> Self {
        let (modifiers, shifted) = match (width, keypad) {
            (2, false) => (vec!["Shift"], 2),
            (3 | 4, false) => (vec!["Shift", "LevelThree"], 2),
            (3 | 4, true) => (vec!["Shift", "LevelThree"], 1),
            _ => (Vec::new(), 1),
        };
        let levels = vec![
            (vec!["Shift"], shifted),
            (vec!["LevelThree"], 3),
            (vec!["Shift", "LevelThree"], 4),
        ];
        Type { modifiers, levels }
    }

    /// The level that holding `held` picks.
    fn level(&self, held: &[&str]) -> usize {
        let read: Vec<&str> = (held.iter().copied())
            .filter(|modifier| self.modifiers.contains(modifier))
            .collect();
        let picks =
            |mask: &[&str]| mask.len() == read.len() && mask.iter().all(|m| read.contains(m));
        (self.levels.iter())
            .find(|(mask, _)| picks(mask))
            .map_or(1, |(_, level)| *level)
    }
}

/// The modifiers that a mask of XKB text, such as `Shift+LevelThree`,
/// names.
fn modifiers<'a>(mask: &[&'a str]) -> Vec<&'a str> {
    (mask.iter().copied())
        .filter(|word| *word != "+" && !word.eq_ignore_ascii_case("none"))
        .collect()
}

/// The number that `word` gives, as `2`, or after `prefix` in any case, as
/// `Level2` or `Group1`.
fn numbered(word: &str, prefix: &str) -> Option<usize> {
    let number = match word.get(..prefix.len()) {
        Some(start) if start.eq_ignore_ascii_case(prefix) => &word[prefix.len()..],
        _ => word,
    };
    number.parse().ok()
}

/// The words of XKB text: names and numbers, keys' names in their angle
/// brackets, strings in their quotes, and each other character apart from
/// white space. Comments are left out.
fn words(text: &str) -> Vec<&str> {
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut words = Vec::new();
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        let comment = first == '#' || rest.starts_with("//");
        let len = match first {
            _ if comment => rest.find('\n').unwrap_or(rest.len()),
            '<' => rest.find('>').map_or(rest.len(), |end| end + 1),
            '"' => rest[1..].find('"').map_or(rest.len(), |end| end + 2),
            _ if is_name(first) => rest.find(|c| !is_name(c)).unwrap_or(rest.len()),
            _ => first.len_utf8(),
        };
        let (word, after) = rest.split_at(len);
        if !comment {
            words.push(word);
        }
        rest = after.trim_start();
    }
    words
}

/// The parts of `words` between each `by` that no bracket, brace, or
/// parenthesis holds.
fn split<'w, 'a>(words: &'w [&'a str], by: &str) -> Vec<&'w [&'a str]> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0_usize, 0);
    for (at, word) in words.iter().enumerate() {
        match *word {
            "[" | "{" | "(" => depth += 1,
            "]" | "}" | ")" => depth = depth.saturating_sub(1),
            _ if depth == 0 && *word == by => {
                parts.push(&words[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&words[start..]);
    parts
}

/// The words of `words` after its first `open`, and before its last
/// `close`.
fn inside<'w, 'a>(words: &'w [&'a str], open: &str, close: &str) -> Option<&'w [&'a str]> {
    let start = words.iter().position(|word| *word == open)?;
    let end = words.iter().rposition(|word| *word == close)?;
    words.get(start + 1..end)
}

/// The bitmap with each of `codes` set, as long as its last set byte.
fn bitmap(codes: Vec<u16>) -> Vec<u8> {
    let mut bitmap = Vec::new();
    for code in codes {
        let byte = usize::from(code / 8);
        if bitmap.len() <= byte {
            bitmap.resize(byte + 1, 0);
        }
        bitmap[byte] |= 1 << (code % 8);
    }
    bitmap
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: u16 = 8;
    const QUEUE_SELECT: u64 = 0x030;
    const QUEUE_NUM: u64 = 0x038;
    const QUEUE_READY: u64 = 0x044;
    const QUEUE_NOTIFY: u64 = 0x050;
    const QUEUE_DESC: u64 = 0x080;
    const QUEUE_DRIVER: u64 = 0x090;
    const QUEUE_DEVICE: u64 = 0x0a0;
    const DEVICE_ID_REGISTER: u64 = 0x008;
    const DRIVER_OK: u32 = 4;
    const WRITE: u16 = 2;
    const TABLES: u64 = 0x1_0000;
    /// Where the buffers for events lie, one a slot.
    const BUFFERS: u64 = 0x2_0000;

    fn table(queue: u16) -> u64 {
        TABLES + u64::from(queue) * 0x3000
    }

    fn available(queue: u16) -> u64 {
        table(queue) + 0x1000
    }

    fn used(queue: u16) -> u64 {
        table(queue) + 0x2000
    }

    /// A fake guest driver, which writes the rings as Linux would.
    struct Driver {
        memory: GuestMemory,
        device: Input,
        published: [u16; 2],
        /// What the next buffers offered hold.
        fill: [u8; Event::BYTES],
    }

    impl Driver {
        fn new(kind: Kind) -> Self {
            let mut driver = Self {
                memory: GuestMemory::new(1 << 20).unwrap(),
                device: Input::new(kind),
                published: [0; 2],
                fill: [0xee; Event::BYTES],
            };
            driver.start();
            driver
        }

        /// Sets up both queues from their start, and says the driver is
        /// ready.
        fn start(&mut self) {
            let driver = self;
            driver.published = [0; 2];
            for queue in 0..QUEUES as u16 {
                driver.set(QUEUE_SELECT, u32::from(queue));
                driver.set(QUEUE_NUM, u32::from(SIZE));
                driver.set(QUEUE_DESC, table(queue) as u32);
                driver.set(QUEUE_DRIVER, available(queue) as u32);
                driver.set(QUEUE_DEVICE, used(queue) as u32);
                driver.set(QUEUE_READY, 1);
            }
            driver.set(STATUS, DRIVER_OK);
        }

        fn set(&mut self, offset: u64, value: u32) -> bool {
            self.device
                .write(&self.memory, offset, &value.to_le_bytes())
        }

        fn get(&self, offset: u64) -> u32 {
            let mut data = [0; 4];
            self.device.read(offset, &mut data);
            u32::from_le_bytes(data)
        }

        /// Asks the config space about `select` and `subselect`, a byte at
        /// a time, as Linux does, and returns the answer.
        fn query(&mut self, select: u8, subselect: u8) -> Vec<u8> {
            self.device.write(&self.memory, CONFIG, &[select]);
            self.device.write(&self.memory, CONFIG + 1, &[subselect]);
            let mut size = [0];
            self.device.read(CONFIG + 2, &mut size);
            (0..u64::from(size[0]))
                .map(|at| {
                    let mut byte = [0];
                    self.device.read(CONFIG + 8 + at, &mut byte);
                    byte[0]
                })
                .collect()
        }

        /// Offers `count` buffers of `len` bytes on `queue`, each one a
        /// chain, and rings the bell. Returns whether it got an interrupt.
        fn offer(&mut self, queue: u16, count: u16, len: u32) -> bool {
            for _ in 0..count {
                let published = &mut self.published[usize::from(queue)];
                let slot = *published % SIZE;
                let at = table(queue) + u64::from(slot) * 16;
                let address = BUFFERS + u64::from(slot) * 0x100;
                self.memory.write(address, &self.fill).unwrap();
                self.memory.write(at, &address.to_le_bytes()).unwrap();
                self.memory.write(at + 8, &len.to_le_bytes()).unwrap();
                let flags = if queue == EVENTS as u16 { WRITE } else { 0 };
                self.memory.write(at + 12, &flags.to_le_bytes()).unwrap();
                let entry = available(queue) + 4 + u64::from(slot) * 2;
                self.memory.write(entry, &slot.to_le_bytes()).unwrap();
                *published += 1;
                let index = *published;
                self.memory
                    .write(available(queue) + 2, &index.to_le_bytes())
                    .unwrap();
            }
            self.set(QUEUE_NOTIFY, u32::from(queue))
        }

        /// How many chains the device has handed back on `queue`.
        fn used_count(&self, queue: u16) -> u16 {
            let mut index = [0; 2];
            self.memory.read(used(queue) + 2, &mut index).unwrap();
            u16::from_le_bytes(index)
        }

        /// The used element of `queue` in `slot`: its head and its length.
        fn used_at(&self, queue: u16, slot: u16) -> (u32, u32) {
            let mut element = [0; 8];
            let at = used(queue) + 4 + u64::from(slot % SIZE) * 8;
            self.memory.read(at, &mut element).unwrap();
            let [head, len] = [&element[..4], &element[4..]]
                .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()));
            (head, len)
        }

        /// The events in the buffers of the used elements `from` on.
        fn events(&self, from: u16) -> Vec<Event> {
            (from..self.used_count(EVENTS as u16))
                .map(|index| {
                    let (head, len) = self.used_at(EVENTS as u16, index);
                    assert_eq!(len, Event::BYTES as u32);
                    let mut bytes = [0; Event::BYTES];
                    let address = BUFFERS + u64::from(head) * 0x100;
                    self.memory.read(address, &mut bytes).unwrap();
                    Event {
                        kind: u16::from_le_bytes([bytes[0], bytes[1]]),
                        code: u16::from_le_bytes([bytes[2], bytes[3]]),
                        value: i32::from_le_bytes(bytes[4..].try_into().unwrap()),
                    }
                })
                .collect()
        }

        fn send(&mut self, events: &[Event]) -> Result<bool, Full> {
            self.device.send(&self.memory, events)
        }
    }

    fn event(kind: u16, code: u16, value: i32) -> Event {
        Event { kind, code, value }
    }

    const REPORT: Event = Event {
        kind: EV_SYN,
        code: SYN_REPORT,
        value: 0,
    };

    fn le32(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    /// The codes set in `bitmap`.
    fn codes(bitmap: &[u8]) -> Vec<u16> {
        (0..bitmap.len() as u16 * 8)
            .filter(|code| bitmap[usize::from(code / 8)] & 1 << (code % 8) != 0)
            .collect()
    }

    fn pressed(code: u16) -> Event {
        key(code, 1)
    }

    fn released(code: u16) -> Event {
        key(code, 0)
    }

    /// The keys that type `character` in the default layout.
    fn typing(character: char) -> Option<Vec<u16>> {
        let keysym = character_keysym(character)?;
        Layout::default().keys(keysym).map(<[u16]>::to_vec)
    }

    #[test]
    fn every_printable_ascii_character_has_its_own_key_on_the_us_layout() {
        let mut seen = Vec::new();
        for character in (' '..='~').chain(['\n', '\t']) {
            let keys = typing(character).unwrap_or_else(|| panic!("{character:?} has no key"));
            let (code, held) = keys.split_last().unwrap();
            assert!(KEYS.contains(code), "{character:?}");
            assert!(matches!(held, [] | [KEY_LEFTSHIFT]), "{character:?}");
            assert!(!seen.contains(&keys), "{character:?} shares a key");
            seen.push(keys);
        }
        // As Linux's input-event-codes.h numbers them.
        let some = [
            ('a', vec![30]),
            ('Z', vec![KEY_LEFTSHIFT, 44]),
            ('0', vec![11]),
            ('!', vec![KEY_LEFTSHIFT, 2]),
            ('~', vec![KEY_LEFTSHIFT, 41]),
            ('\\', vec![43]),
            ('|', vec![KEY_LEFTSHIFT, 43]),
            ('?', vec![KEY_LEFTSHIFT, 53]),
            (' ', vec![57]),
            ('\n', vec![28]),
            ('\t', vec![15]),
        ];
        for (character, keys) in some {
            assert_eq!(typing(character), Some(keys), "{character:?}");
        }
        for character in ['é', '\r', '\0', '\u{7f}', '🦀'] {
            assert_eq!(typing(character), None, "{character:?}");
        }
    }

    #[test]
    fn each_name_of_the_list_names_its_keysym() {
        for line in KEYSYMS.lines() {
            let mut words = line.split(' ');
            let [name, number] = [(); 2].map(|()| words.next().unwrap());
            assert_eq!(listed(name), u32::from_str_radix(number, 16).ok(), "{name}");
        }
        assert_eq!(listed("Page_Up"), listed("Prior"));
        // Characters go by their names, as in XKB.
        for name in [
            "!", "+", " ", "aa", "", "return", "RETURN", "F36", "é", "~", "a 0061", "0061",
        ] {
            assert_eq!(listed(name), None, "{name:?}");
        }
    }

    #[test]
    fn a_keysym_goes_by_its_name_its_code_point_or_its_number() {
        for (name, number) in [
            ("a", 0x61),
            ("7", 0x37),
            ("Shift_L", 0xffe1),
            ("odiaeresis", 0xf6),
            ("KP_1", 0xffb1),
            ("XF86AudioMute", 0x1008_ff12),
            // A name that starts with `U` isn't a code point.
            ("Udiaeresis", 0xdc),
            // A character of Latin-1 is its own keysym.
            ("U0041", 0x41),
            ("U00E4", 0xe4),
            ("U20AC", 0x100_20ac),
            ("U1F600", 0x101_f600),
            ("0x61", 0x61),
            ("0xffe1", 0xffe1),
            ("0x0100002b", 0x100_002b),
        ] {
            assert_eq!(keysym(name), Some(number), "{name}");
        }
        for name in [
            "NoSymbol",
            "VoidSymbol",
            "0x0",
            "0xffffff",
            "0x",
            "0xg",
            "61",
            "nosuchkeysym",
            "U0",
            "U7F",
            "U9F",
            "U110000",
            "Ug",
            "é",
            "",
        ] {
            assert_eq!(keysym(name), None, "{name:?}");
        }
    }

    #[test]
    fn keys_are_pressed_in_order_and_released_in_reverse() {
        let layout = Layout::default();
        assert_eq!(
            layout.key_events("ctrl+alt+Delete").unwrap(),
            [
                pressed(KEY_LEFTCTRL),
                pressed(KEY_LEFTALT),
                pressed(111),
                released(111),
                released(KEY_LEFTALT),
                released(KEY_LEFTCTRL),
            ]
        );
        assert_eq!(
            layout.key_events("ctrl+L").unwrap(),
            [
                pressed(KEY_LEFTCTRL),
                pressed(KEY_LEFTSHIFT),
                pressed(38),
                released(38),
                released(KEY_LEFTSHIFT),
                released(KEY_LEFTCTRL),
            ]
        );
        let return_key = layout.key_events("Return").unwrap();
        assert_eq!(return_key, [pressed(28), released(28)]);
        let super_key = layout.key_events("super").unwrap();
        assert_eq!(super_key, [pressed(125), released(125)]);
    }

    #[test]
    fn the_default_layout_presses_the_keys_that_a_us_keyboard_has() {
        // The keymap has `less` alone on key 86, which gives `greater` with
        // Shift, and `parenleft` alone on key 179.
        let layout = Layout::default();
        for (keys, code) in [("ctrl+shift+less", 51), ("ctrl+parenleft", 10)] {
            assert_eq!(
                layout.key_events(keys).unwrap(),
                [
                    pressed(KEY_LEFTCTRL),
                    pressed(KEY_LEFTSHIFT),
                    pressed(code),
                    released(code),
                    released(KEY_LEFTSHIFT),
                    released(KEY_LEFTCTRL),
                ],
                "{keys}"
            );
        }
    }

    // spec(OS): `key` also takes a keysym's number or a character's code point in hexadecimal, such as `0x100002b` or `U2212`, as XKB names a keysym that its list has no name for.
    #[test]
    fn a_key_goes_by_its_keysym_s_number_or_code_point() {
        let keymap = KEYMAP.replace("[          exclam ]", "[ 0x0100002b, 0x1002212 ]");
        let layout = Layout::from_keymap(&keymap, 0).unwrap();
        assert_eq!(
            layout.key_events("0x100002b").unwrap(),
            [pressed(192), released(192)]
        );
        assert_eq!(
            layout.key_events("U2212").unwrap(),
            [
                pressed(KEY_LEFTSHIFT),
                pressed(192),
                released(192),
                released(KEY_LEFTSHIFT),
            ]
        );
        assert_eq!(
            layout.key_events("0x31").unwrap(),
            layout.key_events("1").unwrap()
        );
        for name in ["U2213", "0x1002213"] {
            let refused = Err(format!("no key is named {name:?}"));
            assert_eq!(layout.key_events(name), refused);
        }
    }

    // spec(OS): Instead of refusing a keysym, `key` presses the keys for the other one of its character, if one of the two is Unicode's, such as `U0456`, and the other is an older one that XKB doesn't deprecate, such as `Ukrainian_i`.
    #[test]
    fn a_key_goes_by_either_keysym_of_its_character() {
        let with = |keysyms: &str| {
            let keymap = KEYMAP.replace("[          exclam ]", keysyms);
            Layout::from_keymap(&keymap, 0).unwrap()
        };
        let [alone, shift, alt_gr] = [vec![192], vec![KEY_LEFTSHIFT, 192], vec![84, 192]];
        let unicode = ["U0456", "U20AC", "U0142"];
        let older = ["Ukrainian_i", "EuroSign", "lstroke"];
        for given in [unicode, older] {
            let layout = with(&format!("[ {} ]", given.join(", ")));
            for names in [unicode, older, ["0x6a6", "0x20ac", "0x1b3"]] {
                for (name, codes) in names.iter().zip([&alone, &shift, &alt_gr]) {
                    let pressed = codes.iter().map(|code| pressed(*code));
                    let released = codes.iter().rev().map(|code| released(*code));
                    let events: Vec<_> = pressed.chain(released).collect();
                    assert_eq!(layout.key_events(name), Ok(events), "{name} of {given:?}");
                }
            }
        }
        // Each keeps its own key where both have one.
        let both = with("[ U0456, Ukrainian_i ]");
        assert_eq!(both.key_events("U0456").unwrap().len(), 2);
        assert_eq!(both.key_events("Ukrainian_i").unwrap().len(), 4);
        // The keypad's keysyms, and the ones that XKB deprecates, aren't the
        // other ones of the characters that these keys give.
        let others = with("[ U2022, U20A9 ]");
        for name in ["KP_1", "KP_Space", "enfilledcircbullet", "Korean_Won"] {
            let refused = Err(format!("no key is named {name:?}"));
            assert_eq!(others.key_events(name), refused);
        }
        for name in ["1", "space", "U2022", "U20A9"] {
            assert!(others.key_events(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn a_key_that_two_names_press_is_pressed_once() {
        let layout = Layout::default();
        assert_eq!(
            layout.key_events("shift+A").unwrap(),
            [
                pressed(KEY_LEFTSHIFT),
                pressed(30),
                released(30),
                released(KEY_LEFTSHIFT),
            ]
        );
        assert_eq!(
            layout.key_events("Prior+Page_Up").unwrap(),
            [pressed(104), released(104)]
        );
    }

    #[test]
    fn a_name_with_no_key_is_refused_whole() {
        for (keys, name) in [
            ("ctrl+nosuchkey", "nosuchkey"),
            ("Ctrl+l", "Ctrl"),
            ("ctrl+", ""),
            ("", ""),
            ("ctrl++", ""),
            ("ctrl+é", "é"),
        ] {
            assert_eq!(
                Layout::default().key_events(keys),
                Err(format!("no key is named {name:?}")),
                "{keys:?}"
            );
        }
    }

    #[test]
    fn text_is_typed_a_key_at_a_time_with_shift_where_it_takes_it() {
        let layout = Layout::default();
        assert_eq!(
            layout.type_events("Hi!\n").unwrap(),
            [
                pressed(KEY_LEFTSHIFT),
                pressed(35),
                released(35),
                released(KEY_LEFTSHIFT),
                pressed(23),
                released(23),
                pressed(KEY_LEFTSHIFT),
                pressed(2),
                released(2),
                released(KEY_LEFTSHIFT),
                pressed(28),
                released(28),
            ]
        );
        assert_eq!(layout.type_events("").unwrap(), []);
    }

    #[test]
    fn text_with_a_character_no_key_types_has_no_events() {
        let layout = Layout::default();
        assert_eq!(layout.type_events("café"), None);
        assert_eq!(layout.type_events("a\rb"), None);
    }

    /// A keymap as XKB text, in the forms that libxkbcommon writes, which
    /// give keysyms as numbers, and, before 1.12, by their names, and name
    /// groups and levels, with a key for each case below.
    const KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "test" {
	minimum = 8;
	maximum = 708;
	<AE01> = 10;
	<AE02> = 11;
	<AD01> = 24;
	<AD06> = 29;
	<AC01> = 38;
	<LFSH> = 50;
	<AB01> = 52;
	<SPCE> = 65;
	<KP7> = 79;
	<KPDL> = 91;
	<LVL3> = 92;
	<RALT> = 108;
	<FK13> = 191;
	<I200> = 200;
	<HIGH> = 300;
	indicator 1 = "Caps Lock";
	alias <ALGR> = <RALT>;
};

xkb_types "test" {
	virtual_modifiers NumLock,LevelThree;

	type "ONE_LEVEL" {
		modifiers= none;
		level_name[Level1]= "Any";
	};
	type "SHIFT_LAST" {
		modifiers= Shift+LevelThree;
		map[Shift]= Level4;
		map[LevelThree]= Level2;
		map[Shift+LevelThree]= Level3;
	};
	type "CONTROL" {
		modifiers= Control;
		map[Control]= Level2;
	};
};

xkb_compatibility "test" {
	interpret ISO_Level3_Shift+AnyOf(all) {
		virtualModifier= LevelThree;
		action= SetMods(modifiers=LevelThree,clearLocks);
	};
};

xkb_symbols "test" {
	name[Group1]="Test";

	// Shift and AltGr each pick a level of a key with four.
	key <AE01>               {	[ 0x31, 0x21, 0xb9, 0xa1 ] };
	key <AE02>               {	[ 2, quotedbl, 0xb2, 0xa4, 0x24 ] };
	key <AD01>               {
		type[Group1]= "SHIFT_LAST",
		symbols[Group1]= [               q,              at,               Q,     0x7d9 ],
		symbols[Group2]= [               x,               X ]
	};
	key <AD06>               {
		type[Group2]= "ONE_LEVEL",
		symbols[Group1]= [               z,               Z ],
		symbols[Group2]= [               y ]
	};
	key <AC01>               {	type= "CONTROL", [ a, A ] };
	key <LFSH>               {	[         Shift_L,       Caps_Lock ] };
	key <AB01>               {	[ { 0x79, 0x7a }, NoSymbol, 0xff ] };
	key <SPCE>               {	[           space,    nobreakspace ] };
	key <KP7>                {	[ 0xff95, 0xffb7, 0x7e, 0x60 ] };
	key <KPDL>               {	[ KP_Delete, equal ] };
	key <LVL3>               {	[ 0xfe03 ] };
	key <RALT>               {	[ ISO_Level3_Shift ] };
	key <FK13>               {	type= "NO_SUCH_TYPE", [ 0xffca ] };
	key <I200>               {	[          exclam ] };
	key <HIGH>               {	[ 0xffcb ] };
	key <NONE>               {	[ 0xffcc ] };
	modifier_map Shift { <LFSH> };
	modifier_map Mod5 { <LVL3> };
};

};
"#;

    #[test]
    fn a_keymap_s_layout_is_the_keys_of_its_first_group_held_with_at_most_shift_and_alt_gr() {
        const SHIFT: u16 = KEY_LEFTSHIFT;
        const ALT_GR: u16 = 84;
        let expected = [
            (u32::from('1'), vec![2]),
            // A key of more than four levels that names no type has only
            // its first.
            (u32::from('2'), vec![3]),
            (0xb9, vec![ALT_GR, 2]),
            (0xa1, vec![SHIFT, ALT_GR, 2]),
            // A key alone, at a higher code, beats one with Shift held.
            (u32::from('!'), vec![192]),
            // Each set of modifiers picks the level its type says.
            (u32::from('q'), vec![16]),
            (0x7d9, vec![SHIFT, 16]),
            (u32::from('@'), vec![ALT_GR, 16]),
            (u32::from('Q'), vec![SHIFT, ALT_GR, 16]),
            // The second group's type, and its symbols, count for nothing.
            (u32::from('z'), vec![21]),
            (u32::from('Z'), vec![SHIFT, 21]),
            // A type that only Control picks a level of gives no more.
            (u32::from('a'), vec![30]),
            // Shift's key, held, gives none pressed too.
            (SHIFT_L, vec![SHIFT]),
            // A level of two keysyms, or of none, gives none.
            (0xff, vec![ALT_GR, 44]),
            (u32::from(' '), vec![57]),
            (0xa0, vec![SHIFT, 57]),
            // Of two keys, the one with the lower code.
            (ISO_LEVEL3_SHIFT, vec![ALT_GR]),
            // On a keypad key that names no type, Shift picks the first
            // level, and one of two levels has only its first.
            (0xff95, vec![71]),
            (0xff9f, vec![83]),
            (u32::from('~'), vec![ALT_GR, 71]),
            (u32::from('`'), vec![SHIFT, ALT_GR, 71]),
        ];
        // A key whose type is missing, or whose code is past the last key
        // or missing, isn't there.
        let expected = Layout {
            keys: BTreeMap::from(expected),
            shifted: BTreeMap::from([(u32::from('!'), vec![SHIFT, 2])]),
        };
        assert_eq!(Layout::from_keymap(KEYMAP, 0), Some(expected));
    }

    #[test]
    fn a_keymap_s_layout_at_an_index_is_the_keys_of_that_group_wrapped_around() {
        let first = Layout::from_keymap(KEYMAP, 0).unwrap();
        let mut keys = first.keys.clone();
        for keysym in ['q', '@', 'Q', 'z', 'Z']
            .map(u32::from)
            .into_iter()
            .chain([0x7d9])
        {
            keys.remove(&keysym);
        }
        // The second group's symbols, of its own type, or of the type that
        // it would pick as the first group's would. The keys that have one
        // group give it in the second too, as Shift's and AltGr's do here.
        keys.extend([
            (u32::from('x'), vec![16]),
            (u32::from('X'), vec![KEY_LEFTSHIFT, 16]),
            (u32::from('y'), vec![21]),
        ]);
        let shifted = first.shifted.clone();
        assert_eq!(
            Layout::from_keymap(KEYMAP, 1),
            Some(Layout { keys, shifted })
        );
        // Past the keymap's last group, the index wraps around to its first.
        assert_eq!(Layout::from_keymap(KEYMAP, 2), Some(first));
    }

    #[test]
    fn a_keymap_s_keys_type_and_press_as_its_layout_has_them() {
        let layout = Layout::from_keymap(KEYMAP, 0).unwrap();
        assert_eq!(
            layout.type_events("Q").unwrap(),
            [
                pressed(KEY_LEFTSHIFT),
                pressed(84),
                pressed(16),
                released(16),
                released(84),
                released(KEY_LEFTSHIFT),
            ]
        );
        // `shift` is the key that Z is held with.
        assert_eq!(
            layout.key_events("shift+Z").unwrap(),
            [
                pressed(KEY_LEFTSHIFT),
                pressed(21),
                released(21),
                released(KEY_LEFTSHIFT),
            ]
        );
        // Shift is held for the names after Z too, and the first key that
        // gives `!` with it held isn't the one that gives it alone.
        assert_eq!(
            layout.key_events("Z+exclam").unwrap(),
            [
                pressed(KEY_LEFTSHIFT),
                pressed(21),
                pressed(2),
                released(2),
                released(21),
                released(KEY_LEFTSHIFT),
            ]
        );
        assert_eq!(layout.type_events("b"), None);
        assert_eq!(
            layout.key_events("Escape"),
            Err("no key is named \"Escape\"".to_owned())
        );
        // No key gives `Control_L` or `Control_R`.
        assert_eq!(
            layout.key_events("ctrl+z"),
            Err("no key is named \"ctrl\"".to_owned())
        );
        // `shift` is the key that gives `Shift_L` alone, or else `Shift_R`.
        let right = KEYMAP.replace("[         Shift_L,       Caps_Lock ]", "[ Shift_R ]");
        let right = Layout::from_keymap(&right, 0).unwrap();
        assert_eq!(
            right.key_events("shift").unwrap(),
            [pressed(KEY_LEFTSHIFT), released(KEY_LEFTSHIFT)]
        );
    }

    #[test]
    fn a_keypad_key_that_names_no_type_has_the_keymap_s_keypad_type() {
        // As `numpad:pc` defines it, Shift picks the second level.
        let keypad = "type \"KEYPAD\" { modifiers= Shift+NumLock; map[Shift]= 2; };";
        let keymap = KEYMAP.replace(
            "type \"CONTROL\" {",
            &format!("{keypad} type \"CONTROL\" {{"),
        );
        let layout = Layout::from_keymap(&keymap, 0).unwrap();
        assert_eq!(layout.keys(u32::from('=')), Some(&[KEY_LEFTSHIFT, 83][..]));
        assert_eq!(
            Layout::from_keymap(KEYMAP, 0).unwrap().keys(u32::from('=')),
            None
        );
    }

    #[test]
    fn alt_gr_is_pressed_first_where_shift_would_change_what_its_key_gives() {
        let multi = "[ 0xfe03, Multi_key ]";
        let keymap = KEYMAP.replace("[ 0xfe03 ]", multi);
        let layout = Layout::from_keymap(&keymap, 0).unwrap();
        assert_eq!(
            layout.keys(u32::from('Q')),
            Some(&[84, KEY_LEFTSHIFT, 16][..])
        );
        // With Shift's key giving something else with AltGr held too,
        // neither order holds both.
        let shift = "type= \"SHIFT_LAST\", [ Shift_L, Caps_Lock, Caps_Lock, Caps_Lock ]";
        let keymap = keymap.replace("[         Shift_L,       Caps_Lock ]", shift);
        let neither = Layout::from_keymap(&keymap, 0).unwrap();
        assert_eq!(neither.keys(u32::from('@')), Some(&[84, 16][..]));
        assert_eq!(neither.keys(u32::from('Q')), None);
    }

    #[test]
    fn a_key_wins_with_shift_held_only_without_alt_gr() {
        let pressed = |layout: &Layout, keys: &str| -> Vec<u16> {
            let events = layout.key_events(keys).unwrap();
            let pressed = events.iter().filter(|event| event.value == 1);
            pressed.map(|event| event.code).collect()
        };
        // Key 2 gives `!` with Shift, and another keysym with AltGr held too.
        let layout = Layout::from_keymap(KEYMAP, 0).unwrap();
        assert_eq!(pressed(&layout, "shift+exclam"), [KEY_LEFTSHIFT, 2]);
        for (keys, expected) in [
            ("Q+exclam", &[KEY_LEFTSHIFT, 84, 16, 192][..]),
            ("shift+ISO_Level3_Shift+exclam", &[KEY_LEFTSHIFT, 84, 192]),
            ("ISO_Level3_Shift+exclam", &[84, 192]),
        ] {
            assert_eq!(pressed(&layout, keys), expected, "{keys}");
        }
        // Here key 71 gives `1` with Shift and AltGr, and key 2 gives it alone.
        let keymap = KEYMAP.replace("0x7e, 0x60 ]", "0x7e, 0x31 ]");
        let layout = Layout::from_keymap(&keymap, 0).unwrap();
        assert_eq!(pressed(&layout, "shift+0x31"), [KEY_LEFTSHIFT, 2]);
    }

    #[test]
    fn a_keymap_with_no_key_for_shift_or_alt_gr_gives_nothing_held_with_it() {
        let without = KEYMAP
            .replace("[         Shift_L,       Caps_Lock ]", "[ NoSymbol ]")
            .replace("[ 0xfe03 ]", "[ NoSymbol ]")
            .replace("[ ISO_Level3_Shift ]", "[ NoSymbol ]");
        let layout = Layout::from_keymap(&without, 0).unwrap();
        assert_eq!(layout.keys(u32::from('1')), Some(&[2][..]));
        for keysym in [
            u32::from('Z'),
            u32::from('@'),
            0xb9,
            SHIFT_L,
            ISO_LEVEL3_SHIFT,
        ] {
            assert_eq!(layout.keys(keysym), None, "{keysym:#x}");
        }
    }

    #[test]
    fn text_that_gives_no_keysym_has_no_layout() {
        for keymap in [
            "",
            "xkb_keymap { };",
            "xkb_keymap {",
            "}}]]{{[[ < \" //",
            "xkb_symbols \"alone\" { key <AE01> { [ 1 ] }; };",
            &KEYMAP.replace("xkb_keycodes", "xkb_other"),
        ] {
            assert_eq!(Layout::from_keymap(keymap, 0), None, "{keymap:?}");
        }
    }

    #[test]
    fn each_device_is_an_input_device_with_two_queues() {
        for kind in [Kind::Keyboard, Kind::Pointer] {
            let driver = Driver::new(kind);
            assert_eq!(driver.get(DEVICE_ID_REGISTER), 18);
            assert_eq!(driver.device.kind(), kind);
        }
    }

    #[test]
    fn the_keyboard_says_its_name_and_ids_and_has_only_keys_and_a_caps_lock_led() {
        let mut driver = Driver::new(Kind::Keyboard);
        assert_eq!(driver.query(ID_NAME, 0), b"Agent+ keyboard");
        assert_eq!(
            driver.query(ID_DEVIDS, 0),
            [6, 0, 0, 0, 1, 0, 1, 0],
            "virtual bus, vendor, product, version"
        );
        assert_eq!(
            codes(&driver.query(EV_BITS, EV_KEY as u8)),
            Vec::from_iter(1..=248)
        );
        assert_eq!(codes(&driver.query(EV_BITS, EV_LED as u8)), [LED_CAPSL]);
        for kind in [EV_SYN, EV_REL, EV_ABS, 0x04, 0x05, 0x12, 0x14] {
            assert_eq!(driver.query(EV_BITS, kind as u8), [], "{kind}");
        }
        assert_eq!(driver.query(ABS_INFO, ABS_X as u8), []);
    }

    #[test]
    fn the_pointer_reports_three_buttons_two_wheels_and_the_screen_s_axes() {
        let mut driver = Driver::new(Kind::Pointer);
        assert_eq!(driver.query(ID_NAME, 0), b"Agent+ pointer");
        assert_eq!(driver.query(ID_DEVIDS, 0), [6, 0, 0, 0, 2, 0, 1, 0]);
        let bits = |driver: &mut Driver, kind: u16| codes(&driver.query(EV_BITS, kind as u8));
        assert_eq!(bits(&mut driver, EV_KEY), [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE]);
        assert_eq!(bits(&mut driver, EV_REL), [REL_HWHEEL, REL_WHEEL]);
        assert_eq!(bits(&mut driver, EV_ABS), [ABS_X, ABS_Y]);
        assert_eq!(bits(&mut driver, EV_LED), [], "no LEDs");
        assert_eq!(
            driver.query(ABS_INFO, ABS_X as u8),
            le32(&[0, 1279, 0, 0, 0])
        );
        assert_eq!(
            driver.query(ABS_INFO, ABS_Y as u8),
            le32(&[0, 799, 0, 0, 0])
        );
        assert_eq!(driver.query(ABS_INFO, 2), []);
    }

    #[test]
    fn a_query_with_no_answer_has_size_zero_and_reads_as_zero() {
        let mut driver = Driver::new(Kind::Pointer);
        for (select, subselect) in [(0, 0), (ID_NAME, 1), (0x02, 0), (0x10, 0), (0xff, 0xff)] {
            assert_eq!(driver.query(select, subselect), [], "{select} {subselect}");
            let mut data = [0xff; 8];
            driver.device.read(CONFIG + 8, &mut data);
            assert_eq!(data, [0; 8]);
        }
        // The select and subselect read back, and nothing past the answer
        // or the config space answers.
        driver.query(ID_NAME, 0);
        let mut header = [0; 4];
        driver.device.read(CONFIG, &mut header);
        assert_eq!(header, [ID_NAME, 0, 14, 0]);
        for offset in [CONFIG + 8 + 14, CONFIG + 8 + 128, u64::MAX - 3] {
            let mut data = [0xff; 4];
            driver.device.read(offset, &mut data);
            assert_eq!(data, [0; 4], "{offset:#x}");
        }
    }

    #[test]
    fn a_write_past_the_subselect_changes_nothing_and_a_reset_forgets_the_query() {
        let mut driver = Driver::new(Kind::Keyboard);
        assert!(
            !driver
                .device
                .write(&driver.memory, CONFIG, &le32(&[0xffff_0001]))
        );
        assert_eq!(driver.query(ID_NAME, 0), b"Agent+ keyboard");
        for offset in [CONFIG + 2, CONFIG + 8, CONFIG + 200, u64::MAX] {
            driver.device.write(&driver.memory, offset, &[0xff; 8]);
        }
        let mut size = [0];
        driver.device.read(CONFIG + 2, &mut size);
        assert_eq!(size, [15]);
        driver.set(STATUS, 0);
        let mut header = [0xff; 3];
        driver.device.read(CONFIG, &mut header);
        assert_eq!(header, [0; 3]);
    }

    #[test]
    fn events_wait_for_buffers_and_end_with_a_report() {
        let mut driver = Driver::new(Kind::Pointer);
        let moved = [event(EV_ABS, ABS_X, 640), event(EV_ABS, ABS_Y, 400)];
        assert_eq!(driver.send(&moved), Ok(false), "no buffers yet");
        assert_eq!(driver.send(&[event(EV_REL, REL_WHEEL, -1)]), Ok(false));
        assert!(driver.offer(EVENTS as u16, 4, Event::BYTES as u32));
        assert_eq!(
            driver.events(0),
            [moved[0], moved[1], REPORT, event(EV_REL, REL_WHEEL, -1)]
        );
        // The last event waits for the next buffer, and is sent at once.
        assert!(driver.offer(EVENTS as u16, 2, Event::BYTES as u32));
        assert_eq!(driver.events(4), [REPORT]);
        let click = [event(EV_KEY, BTN_LEFT, 1)];
        assert_eq!(driver.send(&click), Ok(true));
        assert_eq!(driver.events(5), [click[0]]);
    }

    #[test]
    fn a_buffer_too_small_for_an_event_goes_back_empty_and_the_event_waits() {
        let mut driver = Driver::new(Kind::Keyboard);
        let key = event(EV_KEY, 30, 1);
        driver.send(&[key]).unwrap();
        assert!(driver.offer(EVENTS as u16, 1, Event::BYTES as u32 - 1));
        assert_eq!(driver.used_at(EVENTS as u16, 0), (0, 0));
        assert!(driver.offer(EVENTS as u16, 2, Event::BYTES as u32));
        assert_eq!(driver.events(1), [key, REPORT]);
    }

    #[test]
    fn a_sequence_that_does_not_fit_is_refused_whole() {
        let mut driver = Driver::new(Kind::Keyboard);
        let key = event(EV_KEY, 30, 1);
        // With its report, each sequence takes two places.
        for _ in 0..MAX_QUEUED / 2 - 1 {
            assert_eq!(driver.send(&[key]), Ok(false));
        }
        assert_eq!(driver.send(&[key, key]), Err(Full));
        assert_eq!(driver.send(&[key]), Ok(false), "the last two places");
        assert_eq!(driver.send(&[]), Err(Full), "even a report alone");
        assert_eq!(driver.send(&vec![key; MAX_QUEUED * 2]), Err(Full));
        // The guest reads what waits, and there is room again.
        assert!(driver.offer(EVENTS as u16, SIZE, Event::BYTES as u32));
        assert_eq!(driver.events(0), [key, REPORT].repeat(4));
        assert_eq!(driver.send(&[key; 7]), Ok(false), "every buffer is used");
        assert_eq!(driver.send(&[key]), Err(Full));
    }

    #[test]
    fn status_that_says_nothing_of_the_caps_lock_led_is_taken_and_ignored() {
        let mut driver = Driver::new(Kind::Keyboard);
        driver.send(&[event(EV_KEY, 30, 1)]).unwrap();
        assert!(driver.offer(STATUS_QUEUE as u16, SIZE, 0x1_0000));
        assert_eq!(driver.used_count(STATUS_QUEUE as u16), SIZE);
        for slot in 0..SIZE {
            assert_eq!(
                driver.used_at(STATUS_QUEUE as u16, slot),
                (u32::from(slot), 0)
            );
            let mut bytes = [0; Event::BYTES];
            let address = BUFFERS + u64::from(slot) * 0x100;
            driver.memory.read(address, &mut bytes).unwrap();
            assert_eq!(bytes, [0xee; Event::BYTES], "the device wrote nothing");
        }
        // The events still wait for buffers of their own.
        assert_eq!(driver.used_count(EVENTS as u16), 0);
        assert_eq!(driver.device.queued.len(), 2);
    }

    #[test]
    fn the_guest_turns_the_caps_lock_led_on_and_off_on_the_status_queue() {
        let mut driver = Driver::new(Kind::Keyboard);
        let len = Event::BYTES as u32;
        // What the guest sends, in a buffer of what length, and whether the
        // LED is on after it.
        for (sent, len, on) in [
            (event(EV_LED, LED_CAPSL, 1), len - 1, false),
            (event(EV_LED, LED_CAPSL, 1), len, true),
            // Another LED, and another kind of event.
            (event(EV_LED, 0, 0), len, true),
            (event(EV_SYN, LED_CAPSL, 0), len, true),
            (event(EV_LED, LED_CAPSL, 0), len - 1, true),
            (event(EV_LED, LED_CAPSL, 0), len, false),
            (event(EV_LED, LED_CAPSL, 1), len, true),
        ] {
            driver.fill = sent.to_bytes();
            assert!(driver.offer(STATUS_QUEUE as u16, 1, len));
            assert_eq!(driver.device.caps_lock(), on, "{sent:?} in {len} bytes");
        }
        driver.set(STATUS, 0);
        assert!(!driver.device.caps_lock(), "after a reset");
    }

    #[test]
    fn events_wait_through_a_reset_for_the_next_driver() {
        let mut driver = Driver::new(Kind::Pointer);
        driver.set(STATUS, 0);
        let click = event(EV_KEY, BTN_LEFT, 1);
        assert_eq!(driver.send(&[click]), Ok(false));
        assert!(!driver.set(QUEUE_NOTIFY, EVENTS as u32), "no driver");
        driver.start();
        assert!(driver.offer(EVENTS as u16, 2, Event::BYTES as u32));
        assert_eq!(driver.events(0), [click, REPORT]);
    }
}
