//! The virtio-input devices: a keyboard, and a pointer with an absolute
//! position and a wheel. The host writes their events, and the guest's
//! kernel reads them as evdev devices.
//!
//! Events wait in a bounded queue until the guest offers buffers for them.
//! The guest may send the devices nothing but status, such as the state of
//! its LEDs, which they take and ignore. Its config space queries are
//! answered from what the device is, so nothing it writes there is kept
//! beyond which query it asks.

use std::collections::VecDeque;

use crate::gpu::{HEIGHT, WIDTH};
use crate::memory::GuestMemory;
use crate::virtio::Transport;

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
pub const SYN_REPORT: u16 = 0;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const REL_HWHEEL: u16 = 6;
pub const REL_WHEEL: u16 = 8;
pub const ABS_X: u16 = 0;
pub const ABS_Y: u16 = 1;
pub const KEY_LEFTCTRL: u16 = 29;
pub const KEY_LEFTSHIFT: u16 = 42;
pub const KEY_LEFTALT: u16 = 56;
pub const KEY_LEFTMETA: u16 = 125;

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
}

impl Input {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            transport: Transport::new(DEVICE_ID, 0, Vec::new(), QUEUES, QUEUE_SIZE),
            select: 0,
            subselect: 0,
            queued: VecDeque::new(),
        }
    }

    pub fn kind(&self) -> Kind {
        self.kind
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
        // A reset forgets the query, but not the events, which wait for the
        // next driver's buffers. Linux resets a device before it drives it.
        if offset == STATUS && data == [0; 4] {
            self.select = 0;
            self.subselect = 0;
        }
        match notified.map(usize::from) {
            Some(EVENTS) => self.deliver(memory),
            Some(STATUS_QUEUE) => self.ignore_status(memory),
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

    /// Takes back what the guest sent on the status queue, unread, as far
    /// as one ring's worth.
    fn ignore_status(&mut self, memory: &GuestMemory) -> bool {
        let mut used = false;
        for _ in 0..QUEUE_SIZE {
            let Some(queue) = self.transport.queue(STATUS_QUEUE) else {
                break;
            };
            let Ok(Some(chain)) = queue.pop(memory) else {
                break;
            };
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

/// The keys of a US keyboard's four rows of characters: the first key's
/// code, what its keys type, and what they type with Shift. The guest's
/// layout is US English.
const ROWS: [(u16, &str, &str); 4] = [
    (2, "1234567890-=", "!@#$%^&*()_+"),
    (16, "qwertyuiop[]", "QWERTYUIOP{}"),
    (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
    (44, "zxcvbnm,./", "ZXCVBNM<>?"),
];
/// The keys outside those rows that type a character.
const OTHER_CHARACTERS: [(char, u16, bool); 5] = [
    ('\\', 43, false),
    ('|', 43, true),
    (' ', 57, false),
    ('\n', 28, false),
    ('\t', 15, false),
];
/// The XKB keysym names of the characters that aren't letters or digits.
const CHARACTER_NAMES: [(&str, char); 33] = [
    ("space", ' '),
    ("exclam", '!'),
    ("quotedbl", '"'),
    ("numbersign", '#'),
    ("dollar", '$'),
    ("percent", '%'),
    ("ampersand", '&'),
    ("apostrophe", '\''),
    ("parenleft", '('),
    ("parenright", ')'),
    ("asterisk", '*'),
    ("plus", '+'),
    ("comma", ','),
    ("minus", '-'),
    ("period", '.'),
    ("slash", '/'),
    ("colon", ':'),
    ("semicolon", ';'),
    ("less", '<'),
    ("equal", '='),
    ("greater", '>'),
    ("question", '?'),
    ("at", '@'),
    ("bracketleft", '['),
    ("backslash", '\\'),
    ("bracketright", ']'),
    ("asciicircum", '^'),
    ("underscore", '_'),
    ("grave", '`'),
    ("braceleft", '{'),
    ("bar", '|'),
    ("braceright", '}'),
    ("asciitilde", '~'),
];
/// The modifiers' names, then the XKB keysym names of keys that type no
/// character, and their codes.
const KEY_NAMES: [(&str, u16); 47] = [
    ("ctrl", KEY_LEFTCTRL),
    ("alt", KEY_LEFTALT),
    ("shift", KEY_LEFTSHIFT),
    ("super", KEY_LEFTMETA),
    ("Return", 28),
    ("Tab", 15),
    ("Escape", 1),
    ("BackSpace", 14),
    ("Delete", 111),
    ("Insert", 110),
    ("Home", 102),
    ("End", 107),
    ("Prior", 104),
    ("Page_Up", 104),
    ("Next", 109),
    ("Page_Down", 109),
    ("Left", 105),
    ("Up", 103),
    ("Right", 106),
    ("Down", 108),
    ("F1", 59),
    ("F2", 60),
    ("F3", 61),
    ("F4", 62),
    ("F5", 63),
    ("F6", 64),
    ("F7", 65),
    ("F8", 66),
    ("F9", 67),
    ("F10", 68),
    ("F11", 87),
    ("F12", 88),
    ("Caps_Lock", 58),
    ("Num_Lock", 69),
    ("Scroll_Lock", 70),
    ("Print", 99),
    ("Pause", 119),
    ("Menu", 127),
    ("KP_Enter", 96),
    ("Shift_L", KEY_LEFTSHIFT),
    ("Shift_R", 54),
    ("Control_L", KEY_LEFTCTRL),
    ("Control_R", 97),
    ("Alt_L", KEY_LEFTALT),
    ("Alt_R", 100),
    ("Super_L", KEY_LEFTMETA),
    ("Super_R", 126),
];

/// The key that types `character` on the guest's layout, and whether it
/// takes Shift. Only printable ASCII, a newline, and a tab have one.
fn key_for(character: char) -> Option<(u16, bool)> {
    let in_row = ROWS.iter().find_map(|(first, plain, shifted)| {
        let at = |keys: &str| keys.chars().position(|key| key == character);
        let (at, shift) = match (at(plain), at(shifted)) {
            (Some(at), _) => (at, false),
            (None, Some(at)) => (at, true),
            (None, None) => return None,
        };
        Some((first + at as u16, shift))
    });
    let other = || {
        (OTHER_CHARACTERS.iter())
            .find(|(other, ..)| *other == character)
            .map(|(_, code, shift)| (*code, *shift))
    };
    in_row.or_else(other)
}

/// The keys that `name` presses, in order: Shift first for a keysym that
/// takes it.
fn keys_named(name: &str) -> Option<Vec<u16>> {
    if let Some((_, code)) = KEY_NAMES.iter().find(|(known, _)| *known == name) {
        return Some(vec![*code]);
    }
    let mut characters = name.chars();
    let character = match (characters.next(), characters.next()) {
        (Some(character), None) if character.is_ascii_alphanumeric() => character,
        _ => CHARACTER_NAMES.iter().find(|(known, _)| *known == name)?.1,
    };
    let (code, shift) = key_for(character)?;
    Some(match shift {
        true => vec![KEY_LEFTSHIFT, code],
        false => vec![code],
    })
}

fn key(code: u16, value: i32) -> Event {
    Event {
        kind: EV_KEY,
        code,
        value,
    }
}

/// The events that press the keys `keys` names, joined by `+`, in order,
/// and release them in reverse order, each event a report of its own. A
/// name is one of the modifiers `ctrl`, `alt`, `shift`, and `super`, or an
/// XKB keysym name on the guest's layout. A key that two names press is
/// pressed once. Fails with the reason, and no events, for a name with no
/// key.
pub fn key_events(keys: &str) -> Result<Vec<Event>, String> {
    let mut codes: Vec<u16> = Vec::new();
    for name in keys.split('+') {
        let named = keys_named(name).ok_or_else(|| format!("no key is named {name:?}"))?;
        for code in named {
            if !codes.contains(&code) {
                codes.push(code);
            }
        }
    }
    let pressed = codes.iter().map(|code| key(*code, 1));
    let released = codes.iter().rev().map(|code| key(*code, 0));
    Ok(pressed.chain(released).collect())
}

/// The events that type `text` on the guest's layout, each a report of its
/// own: each character's key pressed and released, inside Shift if it
/// takes it. Fails with the reason, and no events, for a character with no
/// key.
pub fn type_events(text: &str) -> Result<Vec<Event>, String> {
    let mut events = Vec::new();
    for character in text.chars() {
        let (code, shift) = key_for(character)
            .ok_or_else(|| format!("the guest's keyboard has no key that types {character:?}"))?;
        let typed = [key(code, 1), key(code, 0)];
        match shift {
            true => events.extend([
                key(KEY_LEFTSHIFT, 1),
                typed[0],
                typed[1],
                key(KEY_LEFTSHIFT, 0),
            ]),
            false => events.extend(typed),
        }
    }
    Ok(events)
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
    }

    impl Driver {
        fn new(kind: Kind) -> Self {
            let mut driver = Self {
                memory: GuestMemory::new(1 << 20).unwrap(),
                device: Input::new(kind),
                published: [0; 2],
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
                self.memory.write(address, &[0xee; Event::BYTES]).unwrap();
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

    #[test]
    fn every_printable_ascii_character_has_its_own_key_on_the_us_layout() {
        let mut seen = Vec::new();
        for character in (' '..='~').chain(['\n', '\t']) {
            let found = key_for(character);
            let (code, shift) = found.unwrap_or_else(|| panic!("{character:?} has no key"));
            assert!(KEYS.contains(&code), "{character:?}");
            assert!(!seen.contains(&(code, shift)), "{character:?} shares a key");
            seen.push((code, shift));
        }
        // As Linux's input-event-codes.h numbers them.
        let some = [
            ('a', (30, false)),
            ('Z', (44, true)),
            ('0', (11, false)),
            ('!', (2, true)),
            ('~', (41, true)),
            ('|', (43, true)),
            ('?', (53, true)),
            (' ', (57, false)),
            ('\n', (28, false)),
        ];
        for (character, key) in some {
            assert_eq!(key_for(character), Some(key), "{character:?}");
        }
        for character in ['é', '\r', '\0', '\u{7f}', '🦀'] {
            assert_eq!(key_for(character), None, "{character:?}");
        }
    }

    #[test]
    fn each_character_s_keysym_name_presses_its_key() {
        for (name, character) in CHARACTER_NAMES {
            let (code, shift) = key_for(character).unwrap();
            let expected = match shift {
                true => vec![KEY_LEFTSHIFT, code],
                false => vec![code],
            };
            assert_eq!(keys_named(name), Some(expected), "{name}");
        }
        assert_eq!(keys_named("a"), Some(vec![30]));
        assert_eq!(keys_named("A"), Some(vec![KEY_LEFTSHIFT, 30]));
        assert_eq!(keys_named("7"), Some(vec![8]));
        // Characters go by their names, as in XKB.
        for name in ["!", "+", " ", "aa", "", "return", "RETURN", "F13", "é"] {
            assert_eq!(keys_named(name), None, "{name:?}");
        }
    }

    #[test]
    fn keys_are_pressed_in_order_and_released_in_reverse() {
        assert_eq!(
            key_events("ctrl+alt+Delete").unwrap(),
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
            key_events("ctrl+L").unwrap(),
            [
                pressed(KEY_LEFTCTRL),
                pressed(KEY_LEFTSHIFT),
                pressed(38),
                released(38),
                released(KEY_LEFTSHIFT),
                released(KEY_LEFTCTRL),
            ]
        );
        assert_eq!(key_events("Return").unwrap(), [pressed(28), released(28)]);
        assert_eq!(key_events("super").unwrap(), [pressed(125), released(125)]);
    }

    #[test]
    fn a_key_that_two_names_press_is_pressed_once() {
        assert_eq!(
            key_events("shift+A").unwrap(),
            [
                pressed(KEY_LEFTSHIFT),
                pressed(30),
                released(30),
                released(KEY_LEFTSHIFT),
            ]
        );
        assert_eq!(
            key_events("Prior+Page_Up").unwrap(),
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
                key_events(keys),
                Err(format!("no key is named {name:?}")),
                "{keys:?}"
            );
        }
    }

    #[test]
    fn text_is_typed_a_key_at_a_time_with_shift_where_it_takes_it() {
        assert_eq!(
            type_events("Hi!\n").unwrap(),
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
        assert_eq!(type_events("").unwrap(), []);
    }

    #[test]
    fn text_with_a_character_no_key_types_is_refused_whole() {
        assert_eq!(
            type_events("café"),
            Err("the guest's keyboard has no key that types 'é'".to_owned())
        );
        assert!(type_events("a\rb").is_err());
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
    fn the_keyboard_says_its_name_and_ids_and_reports_only_keys() {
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
        for kind in [EV_SYN, EV_REL, EV_ABS, 0x04, 0x05, 0x11, 0x12, 0x14] {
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
        assert_eq!(bits(&mut driver, 0x11), [], "no LEDs");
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
    fn what_the_guest_sends_on_the_status_queue_is_taken_and_ignored() {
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
