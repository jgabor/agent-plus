//! The virtio-mem device: adds a pre-mapped region of guest RAM on demand, so
//! an arm64 guest can boot small and grow when its desktop starts.
//!
//! Every request comes from the guest, so nothing in it is trusted. A block
//! can't be plugged past `requested_size`, plugged twice, or unplugged while
//! unplugged.

use std::ops::Range;

use super::{Chain, Transport};
use crate::memory::GuestMemory;

const DEVICE_ID: u32 = 24;
const QUEUE_SIZE: u16 = 128;
const REQUESTS: usize = 0;

/// The default granularity at which blocks are plugged or unplugged: 2 MiB,
/// matching the virtio-mem convention and dividing Linux's 128 MiB memory
/// blocks evenly.
pub const BLOCK_SIZE: u64 = 2 << 20;

const CONFIG_SIZE: usize = 56;
const PLUGGED_SIZE_OFFSET: usize = 40;
const REQUESTED_SIZE_OFFSET: usize = 48;

const REQUEST_SIZE: usize = 24;
const RESPONSE_SIZE: usize = 10;

const REQ_PLUG: u16 = 0;
const REQ_UNPLUG: u16 = 1;
const REQ_UNPLUG_ALL: u16 = 2;
const REQ_STATE: u16 = 3;

const RESP_ACK: u16 = 0;
const RESP_NACK: u16 = 1;
const RESP_ERROR: u16 = 3;

const STATE_PLUGGED: u16 = 0;
const STATE_UNPLUGGED: u16 = 1;
const STATE_MIXED: u16 = 2;

/// A virtio-mem device managing the guest RAM region `[addr, addr +
/// region_size)`. It starts with `requested_size = 0`, so the guest plugs
/// nothing at boot until [`Mem::grow`] asks for the whole region.
pub struct Mem {
    transport: Transport,
    addr: u64,
    block_size: u64,
    region_size: u64,
    plugged_size: u64,
    requested_size: u64,
    /// One entry per block of `block_size` bytes: true when plugged.
    blocks: Vec<bool>,
}

impl Mem {
    /// A device managing `region_size` bytes of already-mapped guest RAM from
    /// `addr`, in blocks of [`BLOCK_SIZE`] bytes. Both `addr` and
    /// `region_size` must be multiples of [`BLOCK_SIZE`], and their sum must
    /// fit in `u64`.
    pub fn new(addr: u64, region_size: u64) -> Self {
        Self::with_block_size(addr, region_size, BLOCK_SIZE)
    }

    fn with_block_size(addr: u64, region_size: u64, block_size: u64) -> Self {
        assert!(block_size.is_power_of_two());
        assert!(addr.is_multiple_of(block_size));
        assert!(region_size.is_multiple_of(block_size));
        assert!(addr.checked_add(region_size).is_some());
        let count = usize::try_from(region_size / block_size).expect("block count fits in usize");
        let mut config = vec![0; CONFIG_SIZE];
        config[0..8].copy_from_slice(&block_size.to_le_bytes());
        config[16..24].copy_from_slice(&addr.to_le_bytes());
        config[24..32].copy_from_slice(&region_size.to_le_bytes());
        config[32..40].copy_from_slice(&region_size.to_le_bytes());
        Self {
            transport: Transport::new(DEVICE_ID, 0, config, 1, QUEUE_SIZE),
            addr,
            block_size,
            region_size,
            plugged_size: 0,
            requested_size: 0,
            blocks: vec![false; count],
        }
    }

    /// Asks the guest to plug the whole region. Returns true if the guest
    /// should get a configuration-change interrupt; a second call changes
    /// nothing and returns false.
    pub fn grow(&mut self) -> bool {
        if self.requested_size == self.region_size {
            return false;
        }
        self.requested_size = self.region_size;
        self.transport
            .write_config(REQUESTED_SIZE_OFFSET, &self.requested_size.to_le_bytes());
        self.transport.signal_config()
    }

    /// How many bytes the guest has plugged so far.
    pub fn plugged_size(&self) -> u64 {
        self.plugged_size
    }

    /// Handles a guest read of the device's registers.
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        self.transport.read(offset, data);
    }

    /// Handles a guest write to the device's registers, and serves every
    /// request it announces. Returns true if the guest should get an
    /// interrupt.
    pub fn write(&mut self, memory: &GuestMemory, offset: u64, data: &[u8]) -> bool {
        if self.transport.write(offset, data).is_none() {
            return false;
        }
        Transport::drain(
            self,
            |mem| &mut mem.transport,
            memory,
            REQUESTS,
            |mem, chain| mem.serve(memory, chain),
        )
    }

    fn serve(&mut self, memory: &GuestMemory, chain: &Chain) -> u32 {
        if chain.writable_len() < RESPONSE_SIZE {
            return 0;
        }
        let mut raw = [0; REQUEST_SIZE];
        if !chain.read(memory, 0, &mut raw) {
            return 0;
        }
        let kind = u16::from_le_bytes([raw[0], raw[1]]);
        let addr = u64::from_le_bytes(std::array::from_fn(|i| raw[8 + i]));
        let count = u16::from_le_bytes([raw[16], raw[17]]);
        let (status, state) = match kind {
            REQ_PLUG => (self.plug(addr, count), 0),
            REQ_UNPLUG => (self.unplug(addr, count), 0),
            REQ_UNPLUG_ALL => (self.unplug_all(), 0),
            REQ_STATE => self.state(addr, count),
            _ => (RESP_ERROR, 0),
        };
        let mut response = [0; RESPONSE_SIZE];
        response[0..2].copy_from_slice(&status.to_le_bytes());
        response[8..10].copy_from_slice(&state.to_le_bytes());
        if !chain.write(memory, 0, &response) {
            return 0;
        }
        RESPONSE_SIZE as u32
    }

    fn block_range(&self, addr: u64, count: u16) -> Option<Range<usize>> {
        if count == 0 {
            return None;
        }
        let offset = addr.checked_sub(self.addr)?;
        if !offset.is_multiple_of(self.block_size) {
            return None;
        }
        let first = usize::try_from(offset / self.block_size).ok()?;
        let last = first.checked_add(usize::from(count))?;
        (last <= self.blocks.len()).then_some(first..last)
    }

    fn plug(&mut self, addr: u64, count: u16) -> u16 {
        let Some(range) = self.block_range(addr, count) else {
            return RESP_ERROR;
        };
        if self.blocks[range.clone()].iter().any(|plugged| *plugged) {
            return RESP_ERROR;
        }
        let added = u64::from(count) * self.block_size;
        if self.plugged_size + added > self.requested_size {
            return RESP_NACK;
        }
        self.blocks[range].fill(true);
        self.plugged_size += added;
        self.transport
            .write_config(PLUGGED_SIZE_OFFSET, &self.plugged_size.to_le_bytes());
        RESP_ACK
    }

    fn unplug(&mut self, addr: u64, count: u16) -> u16 {
        let Some(range) = self.block_range(addr, count) else {
            return RESP_ERROR;
        };
        if self.blocks[range.clone()].iter().any(|plugged| !*plugged) {
            return RESP_ERROR;
        }
        let removed = u64::from(count) * self.block_size;
        self.blocks[range].fill(false);
        self.plugged_size -= removed;
        self.transport
            .write_config(PLUGGED_SIZE_OFFSET, &self.plugged_size.to_le_bytes());
        RESP_ACK
    }

    fn unplug_all(&mut self) -> u16 {
        self.blocks.fill(false);
        self.plugged_size = 0;
        self.transport
            .write_config(PLUGGED_SIZE_OFFSET, &0u64.to_le_bytes());
        RESP_ACK
    }

    fn state(&self, addr: u64, count: u16) -> (u16, u16) {
        let Some(range) = self.block_range(addr, count) else {
            return (RESP_ERROR, 0);
        };
        let any_plugged = self.blocks[range.clone()].iter().any(|plugged| *plugged);
        let any_unplugged = self.blocks[range].iter().any(|plugged| !*plugged);
        let state = match (any_plugged, any_unplugged) {
            (true, false) => STATE_PLUGGED,
            (false, true) => STATE_UNPLUGGED,
            _ => STATE_MIXED,
        };
        (RESP_ACK, state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: u16 = 8;
    const DEVICE_ID_REGISTER: u64 = 0x008;
    const QUEUE_NUM: u64 = 0x038;
    const QUEUE_READY: u64 = 0x044;
    const QUEUE_NOTIFY: u64 = 0x050;
    const INTERRUPT_STATUS: u64 = 0x060;
    const STATUS: u64 = 0x070;
    const QUEUE_DESC: u64 = 0x080;
    const QUEUE_DRIVER: u64 = 0x090;
    const QUEUE_DEVICE: u64 = 0x0a0;
    const CONFIG_GENERATION: u64 = 0x0fc;
    const CONFIG: u64 = 0x100;
    const DRIVER_OK: u32 = 4;
    const NEXT: u16 = 1;
    const WRITE: u16 = 2;
    const TABLE: u64 = 0x1000;
    const AVAILABLE: u64 = 0x2000;
    const USED: u64 = 0x3000;
    const REQ_AT: u64 = 0x4000;
    const RESP_AT: u64 = 0x5000;

    const ADDR: u64 = 0x2000_0000;
    const REGION: u64 = 4 * BLOCK_SIZE;

    struct Driver {
        memory: GuestMemory,
        device: Mem,
        published: u16,
    }

    impl Driver {
        fn new() -> Self {
            let mut driver = Self {
                memory: GuestMemory::new(1 << 20).unwrap(),
                device: Mem::new(ADDR, REGION),
                published: 0,
            };
            driver.set(QUEUE_NUM, u32::from(SIZE));
            driver.set(QUEUE_DESC, TABLE as u32);
            driver.set(QUEUE_DRIVER, AVAILABLE as u32);
            driver.set(QUEUE_DEVICE, USED as u32);
            driver.set(QUEUE_READY, 1);
            driver.set(STATUS, DRIVER_OK);
            driver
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

        fn config_u64(&self, offset: u64) -> u64 {
            let mut data = [0; 8];
            self.device.read(CONFIG + offset, &mut data);
            u64::from_le_bytes(data)
        }

        fn descriptor(&self, index: u16, address: u64, len: u32, flags: u16) {
            let at = TABLE + u64::from(index) * 16;
            let next = if flags & NEXT != 0 { index + 1 } else { 0 };
            self.memory.write(at, &address.to_le_bytes()).unwrap();
            self.memory.write(at + 8, &len.to_le_bytes()).unwrap();
            self.memory.write(at + 12, &flags.to_le_bytes()).unwrap();
            self.memory.write(at + 14, &next.to_le_bytes()).unwrap();
        }

        fn request(&mut self, kind: u16, addr: u64, count: u16) -> (u16, u16) {
            let mut req = [0; REQUEST_SIZE];
            req[0..2].copy_from_slice(&kind.to_le_bytes());
            req[8..16].copy_from_slice(&addr.to_le_bytes());
            req[16..18].copy_from_slice(&count.to_le_bytes());
            self.memory.write(REQ_AT, &req).unwrap();
            self.memory.write(RESP_AT, &[0xff; RESPONSE_SIZE]).unwrap();
            self.descriptor(0, REQ_AT, REQUEST_SIZE as u32, NEXT);
            self.descriptor(1, RESP_AT, RESPONSE_SIZE as u32, WRITE);
            let slot = u64::from(self.published % SIZE);
            self.memory
                .write(AVAILABLE + 4 + slot * 2, &0u16.to_le_bytes())
                .unwrap();
            self.published += 1;
            self.memory
                .write(AVAILABLE + 2, &self.published.to_le_bytes())
                .unwrap();
            assert!(self.set(QUEUE_NOTIFY, 0));
            let mut resp = [0; RESPONSE_SIZE];
            self.memory.read(RESP_AT, &mut resp).unwrap();
            let mut used_len = [0; 4];
            self.memory
                .read(USED + 4 + slot * 8 + 4, &mut used_len)
                .unwrap();
            assert_eq!(u32::from_le_bytes(used_len), RESPONSE_SIZE as u32);
            (
                u16::from_le_bytes([resp[0], resp[1]]),
                u16::from_le_bytes([resp[8], resp[9]]),
            )
        }
    }

    #[test]
    fn starts_with_zero_requested_and_exposes_its_region() {
        let driver = Driver::new();
        assert_eq!(driver.get(DEVICE_ID_REGISTER), DEVICE_ID);
        assert_eq!(driver.config_u64(0), BLOCK_SIZE);
        assert_eq!(driver.config_u64(16), ADDR);
        assert_eq!(driver.config_u64(24), REGION);
        assert_eq!(driver.config_u64(32), REGION);
        assert_eq!(driver.config_u64(40), 0);
        assert_eq!(driver.config_u64(48), 0);
        assert_eq!(driver.device.plugged_size(), 0);
    }

    #[test]
    fn refuses_plug_before_grow_and_allows_it_after() {
        let mut driver = Driver::new();
        assert_eq!(driver.request(REQ_PLUG, ADDR, 1).0, RESP_NACK);
        assert_eq!(driver.device.plugged_size(), 0);

        assert!(driver.device.grow());
        assert_eq!(driver.get(INTERRUPT_STATUS) & 2, 2);
        assert_eq!(driver.get(CONFIG_GENERATION), 1);
        assert_eq!(driver.config_u64(48), REGION);
        assert!(!driver.device.grow());

        assert_eq!(driver.request(REQ_PLUG, ADDR, 2).0, RESP_ACK);
        assert_eq!(driver.device.plugged_size(), 2 * BLOCK_SIZE);
        assert_eq!(driver.config_u64(40), 2 * BLOCK_SIZE);
        assert_eq!(driver.request(REQ_PLUG, ADDR, 1).0, RESP_ERROR);
        assert_eq!(
            driver.request(REQ_PLUG, ADDR + 2 * BLOCK_SIZE, 2).0,
            RESP_ACK
        );
        assert_eq!(driver.device.plugged_size(), REGION);
    }

    #[test]
    fn tracks_block_state_through_plug_unplug_and_unplug_all() {
        let mut driver = Driver::new();
        driver.device.grow();
        assert_eq!(
            driver.request(REQ_STATE, ADDR, 4),
            (RESP_ACK, STATE_UNPLUGGED)
        );

        assert_eq!(driver.request(REQ_PLUG, ADDR, 2).0, RESP_ACK);
        assert_eq!(
            driver.request(REQ_STATE, ADDR, 2),
            (RESP_ACK, STATE_PLUGGED)
        );
        assert_eq!(driver.request(REQ_STATE, ADDR, 4), (RESP_ACK, STATE_MIXED));

        assert_eq!(driver.request(REQ_UNPLUG, ADDR, 1).0, RESP_ACK);
        assert_eq!(driver.device.plugged_size(), BLOCK_SIZE);
        assert_eq!(driver.request(REQ_UNPLUG, ADDR, 1).0, RESP_ERROR);

        assert_eq!(driver.request(REQ_UNPLUG_ALL, 0, 0).0, RESP_ACK);
        assert_eq!(driver.device.plugged_size(), 0);
        assert_eq!(driver.config_u64(40), 0);
        assert_eq!(
            driver.request(REQ_STATE, ADDR, 4),
            (RESP_ACK, STATE_UNPLUGGED)
        );
    }

    #[test]
    fn rejects_out_of_bounds_misaligned_and_unknown_requests() {
        let mut driver = Driver::new();
        driver.device.grow();
        assert_eq!(driver.request(REQ_PLUG, ADDR, 0).0, RESP_ERROR);
        assert_eq!(driver.request(REQ_PLUG, ADDR - BLOCK_SIZE, 1).0, RESP_ERROR);
        assert_eq!(driver.request(REQ_PLUG, ADDR + 4096, 1).0, RESP_ERROR);
        assert_eq!(driver.request(REQ_PLUG, ADDR + REGION, 1).0, RESP_ERROR);
        assert_eq!(driver.request(REQ_PLUG, ADDR, 5).0, RESP_ERROR);
        assert_eq!(driver.request(REQ_STATE, ADDR, 5).0, RESP_ERROR);
        assert_eq!(driver.request(99, ADDR, 1).0, RESP_ERROR);
    }
}
