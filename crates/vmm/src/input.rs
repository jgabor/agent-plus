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
const EVENT: usize = 8;

const ID_NAME: u8 = 0x01;
const ID_DEVIDS: u8 = 0x03;
const EV_BITS: u8 = 0x11;
const ABS_INFO: u8 = 0x12;
/// The select, subselect, and size, then five reserved bytes.
const CONFIG_HEADER: usize = 8;
const BUS_VIRTUAL: u16 = 0x06;
/// The first and last key a keyboard has a code for, from Escape to the
/// microphone's mute.
const KEYS: std::ops::RangeInclusive<u16> = 1..=248;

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
    queued: VecDeque<[u8; EVENT]>,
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
            let mut bytes = [0; EVENT];
            bytes[..2].copy_from_slice(&event.kind.to_le_bytes());
            bytes[2..4].copy_from_slice(&event.code.to_le_bytes());
            bytes[4..].copy_from_slice(&event.value.to_le_bytes());
            self.queued.push_back(bytes);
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
                buffer.len as usize >= EVENT && memory.write(buffer.address, event).is_ok()
            });
            if written {
                self.queued.pop_front();
            }
            let len = if written { EVENT as u32 } else { 0 };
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
                self.memory.write(address, &[0xee; EVENT]).unwrap();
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
                    assert_eq!(len, EVENT as u32);
                    let mut bytes = [0; EVENT];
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
        assert!(driver.offer(EVENTS as u16, 4, EVENT as u32));
        assert_eq!(
            driver.events(0),
            [moved[0], moved[1], REPORT, event(EV_REL, REL_WHEEL, -1)]
        );
        // The last event waits for the next buffer, and is sent at once.
        assert!(driver.offer(EVENTS as u16, 2, EVENT as u32));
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
        assert!(driver.offer(EVENTS as u16, 1, EVENT as u32 - 1));
        assert_eq!(driver.used_at(EVENTS as u16, 0), (0, 0));
        assert!(driver.offer(EVENTS as u16, 2, EVENT as u32));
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
        assert!(driver.offer(EVENTS as u16, SIZE, EVENT as u32));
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
            let mut bytes = [0; EVENT];
            let address = BUFFERS + u64::from(slot) * 0x100;
            driver.memory.read(address, &mut bytes).unwrap();
            assert_eq!(bytes, [0xee; EVENT], "the device wrote nothing");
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
        assert!(driver.offer(EVENTS as u16, 2, EVENT as u32));
        assert_eq!(driver.events(0), [click, REPORT]);
    }
}
