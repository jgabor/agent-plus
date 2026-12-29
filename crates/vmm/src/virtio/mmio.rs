//! The virtio-MMIO transport, version 2. The guest picks every offset, width,
//! and value, so an access that means nothing is ignored.

use super::queue::{Chain, Queue};
use crate::memory::GuestMemory;

const MAGIC: u32 = 0x7472_6976;
const VERSION: u32 = 2;
const VERSION_1: u64 = 1 << 32;
const DRIVER_OK: u32 = 4;
const FEATURES_OK: u32 = 8;
const USED_INTERRUPT: u32 = 1;
const CONFIG_INTERRUPT: u32 = 2;
const CONFIG: u64 = 0x100;

/// The registers of one virtio-MMIO device.
pub struct Transport {
    device_id: u32,
    features: u64,
    config: Vec<u8>,
    config_generation: u32,
    queues: Vec<Queue>,
    device_features_select: u32,
    driver_features: u64,
    driver_features_select: u32,
    queue_select: u32,
    interrupt_status: u32,
    status: u32,
}

impl Transport {
    /// A device of type `device_id` with `queues` queues of up to `max_size`
    /// entries. `config` is its read-only configuration space.
    pub fn new(
        device_id: u32,
        features: u64,
        config: Vec<u8>,
        queues: usize,
        max_size: u16,
    ) -> Self {
        Self {
            device_id,
            features: features | VERSION_1,
            config,
            config_generation: 0,
            queues: (0..queues).map(|_| Queue::new(max_size)).collect(),
            device_features_select: 0,
            driver_features: 0,
            driver_features_select: 0,
            queue_select: 0,
            interrupt_status: 0,
            status: 0,
        }
    }

    /// A queue, for the device to work on, once the driver has finished
    /// setting up. Virtio forbids consuming buffers any earlier.
    pub fn queue(&mut self, index: usize) -> Option<&mut Queue> {
        if self.status & DRIVER_OK == 0 {
            return None;
        }
        self.queues.get_mut(index)
    }

    /// Records that the device put something on a used ring.
    pub fn signal_used(&mut self) {
        if self.status & DRIVER_OK != 0 {
            self.interrupt_status |= USED_INTERRUPT;
        }
    }

    /// Overwrites part of the configuration space from `offset` on, and bumps
    /// the configuration generation so a driver reading across words sees the
    /// change.
    pub fn write_config(&mut self, offset: usize, bytes: &[u8]) {
        if let Some(slot) = offset
            .checked_add(bytes.len())
            .and_then(|end| self.config.get_mut(offset..end))
        {
            slot.copy_from_slice(bytes);
            self.config_generation = self.config_generation.wrapping_add(1);
        }
    }

    /// Records a configuration change, if the driver has finished setting up.
    /// Returns true if the guest should get an interrupt.
    pub fn signal_config(&mut self) -> bool {
        if self.status & DRIVER_OK == 0 {
            return false;
        }
        self.interrupt_status |= CONFIG_INTERRUPT;
        true
    }

    /// The device status, as the driver last wrote it. It is zero after a
    /// reset.
    pub fn status(&self) -> u32 {
        self.status
    }

    /// Serves the chains on queue `index` of `device`, whose transport
    /// `transport` reaches, and hands each back with the length that `serve`
    /// wrote. It serves at most a queue's worth, so a guest whose answers
    /// make more chains available waits for its next notification, and the
    /// vCPU thread always gets back to the guest. Returns true if the guest
    /// should get an interrupt.
    pub fn drain<D>(
        device: &mut D,
        transport: fn(&mut D) -> &mut Transport,
        memory: &GuestMemory,
        index: usize,
        mut serve: impl FnMut(&mut D, &Chain) -> u32,
    ) -> bool {
        let worth = transport(device)
            .queues
            .get(index)
            .map_or(0, |queue| queue.max_size);
        let mut used = false;
        for _ in 0..worth {
            let Some(queue) = transport(device).queue(index) else {
                break;
            };
            // A broken ring has already stopped the queue.
            let Ok(Some(chain)) = queue.pop(memory) else {
                break;
            };
            let len = serve(device, &chain);
            let Some(queue) = transport(device).queue(index) else {
                break;
            };
            if queue.add_used(memory, chain.head, len).is_err() {
                break;
            }
            used = true;
        }
        if used {
            transport(device).signal_used();
        }
        used
    }

    /// Handles a guest read. `data` is zero unless the access means something.
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if offset >= CONFIG {
            self.read_config(offset - CONFIG, data);
        } else if let Some(register) = register(offset, data.len()) {
            data.copy_from_slice(&self.read_register(register).to_le_bytes());
        }
    }

    /// Handles a guest write. Returns the index of a queue the guest notified.
    /// The configuration space is read-only, and no register lies in it.
    pub fn write(&mut self, offset: u64, data: &[u8]) -> Option<u16> {
        let register = register(offset, data.len())?;
        let value = u32::from_le_bytes(data.try_into().ok()?);
        self.write_register(register, value)
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let bytes = usize::try_from(offset).ok().and_then(|start| {
            let end = start.checked_add(data.len())?;
            self.config.get(start..end)
        });
        if let Some(bytes) = bytes {
            data.copy_from_slice(bytes);
        }
    }

    fn read_register(&self, register: u64) -> u32 {
        let queue = self.queues.get(self.queue_select as usize);
        match register {
            0x000 => MAGIC,
            0x004 => VERSION,
            0x008 => self.device_id,
            0x010 => half(self.features, self.device_features_select),
            0x034 => queue.map_or(0, |queue| u32::from(queue.max_size)),
            0x044 => queue.map_or(0, |queue| u32::from(queue.ready)),
            0x060 => self.interrupt_status,
            0x070 => self.status,
            // No device has a shared memory region, which a driver reads as
            // a length and a base of all ones.
            0x0b0 | 0x0b4 | 0x0b8 | 0x0bc => u32::MAX,
            0x0fc => self.config_generation,
            _ => 0,
        }
    }

    fn write_register(&mut self, register: u64, value: u32) -> Option<u16> {
        match register {
            0x014 => self.device_features_select = value,
            0x020 => self.write_driver_features(value),
            0x024 => self.driver_features_select = value,
            0x030 => self.queue_select = value,
            0x044 => self.write_queue_ready(value),
            0x050 => return self.notified(value),
            0x064 => self.interrupt_status &= !value,
            0x070 => self.write_status(value),
            _ => self.write_queue_setup(register, value),
        }
        None
    }

    fn write_driver_features(&mut self, value: u32) {
        match self.driver_features_select {
            0 => set_low(&mut self.driver_features, value),
            1 => set_high(&mut self.driver_features, value),
            _ => {}
        }
    }

    fn write_queue_ready(&mut self, value: u32) {
        if let Some(queue) = self.queues.get_mut(self.queue_select as usize) {
            if value == 0 {
                queue.ready = false;
            } else if !queue.ready && queue.size_is_valid() {
                queue.start();
            }
        }
    }

    fn notified(&self, value: u32) -> Option<u16> {
        let index = u16::try_from(value).ok()?;
        (usize::from(index) < self.queues.len()).then_some(index)
    }

    fn write_status(&mut self, value: u32) {
        if value == 0 {
            self.reset();
        } else if self.driver_features & !self.features != 0 {
            self.status = value & !FEATURES_OK;
        } else {
            self.status = value;
        }
    }

    fn reset(&mut self) {
        self.queues.iter_mut().for_each(Queue::reset);
        self.device_features_select = 0;
        self.driver_features = 0;
        self.driver_features_select = 0;
        self.queue_select = 0;
        self.interrupt_status = 0;
        self.status = 0;
    }

    /// A ready queue's setup can't change, so a device never sees it move.
    fn write_queue_setup(&mut self, register: u64, value: u32) {
        let Some(queue) = self.queues.get_mut(self.queue_select as usize) else {
            return;
        };
        if queue.ready {
            return;
        }
        match register {
            // A size too big for 16 bits becomes 0, which can't be made ready.
            0x038 => queue.size = u16::try_from(value).unwrap_or(0),
            0x080 => set_low(&mut queue.descriptors, value),
            0x084 => set_high(&mut queue.descriptors, value),
            0x090 => set_low(&mut queue.available, value),
            0x094 => set_high(&mut queue.available, value),
            0x0a0 => set_low(&mut queue.used, value),
            0x0a4 => set_high(&mut queue.used, value),
            _ => {}
        }
    }
}

/// `offset`, if it is a whole 32-bit access. Only offsets below `CONFIG` are
/// registers.
fn register(offset: u64, width: usize) -> Option<u64> {
    (width == 4 && offset.is_multiple_of(4)).then_some(offset)
}

/// Half of a 64-bit feature set, or zero for a select with no half.
fn half(value: u64, select: u32) -> u32 {
    match select {
        0 => value as u32,
        1 => (value >> 32) as u32,
        _ => 0,
    }
}

fn set_low(target: &mut u64, value: u32) {
    *target = (*target & !0xffff_ffff) | u64::from(value);
}

fn set_high(target: &mut u64, value: u32) {
    *target = (*target & 0xffff_ffff) | (u64::from(value) << 32);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::GuestMemory;

    const MAGIC: u64 = 0x000;
    const VERSION: u64 = 0x004;
    const DEVICE_ID: u64 = 0x008;
    const DEVICE_FEATURES: u64 = 0x010;
    const DEVICE_FEATURES_SELECT: u64 = 0x014;
    const DRIVER_FEATURES: u64 = 0x020;
    const DRIVER_FEATURES_SELECT: u64 = 0x024;
    const QUEUE_SELECT: u64 = 0x030;
    const QUEUE_NUM_MAX: u64 = 0x034;
    const QUEUE_NUM: u64 = 0x038;
    const QUEUE_READY: u64 = 0x044;
    const QUEUE_NOTIFY: u64 = 0x050;
    const INTERRUPT_STATUS: u64 = 0x060;
    const INTERRUPT_ACK: u64 = 0x064;
    const STATUS: u64 = 0x070;
    const QUEUE_DESC_LOW: u64 = 0x080;
    const QUEUE_DESC_HIGH: u64 = 0x084;
    const QUEUE_DRIVER_LOW: u64 = 0x090;
    const QUEUE_DRIVER_HIGH: u64 = 0x094;
    const QUEUE_DEVICE_LOW: u64 = 0x0a0;
    const QUEUE_DEVICE_HIGH: u64 = 0x0a4;
    const CONFIG: u64 = 0x100;
    const FEATURES_OK: u32 = 8;
    const DRIVER_OK: u32 = 4;
    const FEATURE: u64 = 1 << 3;
    const VERSION_1_HIGH: u32 = 1;
    const TABLE: u64 = 0x1000;
    const AVAILABLE: u64 = 0x2000;
    const USED: u64 = 0x3000;

    fn device() -> Transport {
        Transport::new(19, FEATURE, vec![1, 2, 3, 4, 5, 6, 7, 8], 2, 8)
    }

    fn get(device: &Transport, offset: u64) -> u32 {
        let mut data = [0xff; 4];
        device.read(offset, &mut data);
        u32::from_le_bytes(data)
    }

    fn set(device: &mut Transport, offset: u64, value: u32) -> Option<u16> {
        device.write(offset, &value.to_le_bytes())
    }

    fn ready(device: &mut Transport) {
        set(device, QUEUE_NUM, 8);
        set(device, QUEUE_READY, 1);
    }

    #[test]
    fn the_guest_can_identify_the_device() {
        let device = device();
        assert_eq!(get(&device, MAGIC), 0x7472_6976);
        assert_eq!(get(&device, VERSION), 2);
        assert_eq!(get(&device, DEVICE_ID), 19);
    }

    #[test]
    fn the_device_has_no_shared_memory_region() {
        let mut device = device();
        for region in [0, 1, u32::MAX] {
            set(&mut device, 0x0ac, region);
            for register in [0x0b0, 0x0b4, 0x0b8, 0x0bc] {
                assert_eq!(get(&device, register), u32::MAX, "{register:#x}");
            }
        }
    }

    #[test]
    fn features_read_a_half_at_a_time_and_include_version_1() {
        let mut device = device();
        assert_eq!(get(&device, DEVICE_FEATURES), FEATURE as u32);
        set(&mut device, DEVICE_FEATURES_SELECT, 1);
        assert_eq!(get(&device, DEVICE_FEATURES), VERSION_1_HIGH);
    }

    #[test]
    fn a_wild_feature_select_reads_zero_and_doesnt_panic() {
        let mut device = device();
        for select in [2, 64, u32::MAX] {
            set(&mut device, DEVICE_FEATURES_SELECT, select);
            assert_eq!(get(&device, DEVICE_FEATURES), 0);
            set(&mut device, DRIVER_FEATURES_SELECT, select);
            set(&mut device, DRIVER_FEATURES, u32::MAX);
        }
        set(&mut device, STATUS, FEATURES_OK);
        assert_eq!(get(&device, STATUS), FEATURES_OK);
    }

    #[test]
    fn features_the_device_offers_are_accepted() {
        let mut device = device();
        set(&mut device, DRIVER_FEATURES, FEATURE as u32);
        set(&mut device, DRIVER_FEATURES_SELECT, 1);
        set(&mut device, DRIVER_FEATURES, VERSION_1_HIGH);
        set(&mut device, STATUS, FEATURES_OK);
        assert_eq!(get(&device, STATUS), FEATURES_OK);
    }

    #[test]
    fn features_the_device_doesnt_offer_are_refused() {
        let mut device = device();
        set(&mut device, DRIVER_FEATURES, 1 << 4);
        set(&mut device, STATUS, FEATURES_OK | 1);
        assert_eq!(get(&device, STATUS), 1);
    }

    #[test]
    fn features_in_the_high_half_the_device_doesnt_offer_are_refused() {
        let mut device = device();
        set(&mut device, DRIVER_FEATURES_SELECT, 1);
        set(&mut device, DRIVER_FEATURES, VERSION_1_HIGH | 2);
        set(&mut device, STATUS, FEATURES_OK | 1);
        assert_eq!(get(&device, STATUS), 1);
    }

    #[test]
    fn queue_registers_use_the_selected_queue() {
        let mut device = device();
        set(&mut device, QUEUE_SELECT, 1);
        ready(&mut device);
        assert_eq!(get(&device, QUEUE_READY), 1);
        set(&mut device, QUEUE_SELECT, 0);
        assert_eq!(get(&device, QUEUE_READY), 0);
        assert_eq!(get(&device, QUEUE_NUM_MAX), 8);
    }

    #[test]
    fn a_queue_that_doesnt_exist_reads_zero_and_ignores_writes() {
        let mut device = device();
        set(&mut device, QUEUE_SELECT, 2);
        assert_eq!(get(&device, QUEUE_NUM_MAX), 0);
        ready(&mut device);
        assert_eq!(get(&device, QUEUE_READY), 0);
        set(&mut device, QUEUE_DESC_LOW, 1);
        set(&mut device, QUEUE_SELECT, u32::MAX);
        ready(&mut device);
        assert_eq!(get(&device, QUEUE_READY), 0);
    }

    #[test]
    fn a_bad_queue_size_cant_become_ready() {
        for size in [0, 3, 16, 65536 + 8, u32::MAX] {
            let mut device = device();
            set(&mut device, QUEUE_NUM, size);
            set(&mut device, QUEUE_READY, 1);
            assert_eq!(get(&device, QUEUE_READY), 0, "size {size}");
        }
    }

    #[test]
    fn a_queue_addresses_arrive_in_halves() {
        let mut device = device();
        set(&mut device, QUEUE_DESC_LOW, 0x1000);
        set(&mut device, QUEUE_DESC_HIGH, 0x2);
        set(&mut device, QUEUE_DRIVER_LOW, 0x3000);
        set(&mut device, QUEUE_DRIVER_HIGH, 0x4);
        set(&mut device, QUEUE_DEVICE_LOW, 0x4000);
        set(&mut device, QUEUE_DEVICE_HIGH, 0x6);
        set(&mut device, QUEUE_DESC_LOW, 0x5000);
        let queue = &device.queues[0];
        assert_eq!(queue.descriptors, 0x2_0000_5000);
        assert_eq!(queue.available, 0x4_0000_3000);
        assert_eq!(queue.used, 0x6_0000_4000);
    }

    #[test]
    fn a_ready_queue_cant_be_moved_or_resized() {
        let mut device = device();
        set(&mut device, QUEUE_DESC_LOW, 0x1000);
        ready(&mut device);
        set(&mut device, QUEUE_DESC_LOW, 0x2000);
        set(&mut device, QUEUE_NUM, 2);
        let queue = &device.queues[0];
        assert_eq!(queue.descriptors, 0x1000);
        assert_eq!(queue.size, 8);
    }

    #[test]
    fn a_queue_can_stop_being_ready() {
        let mut device = device();
        ready(&mut device);
        set(&mut device, QUEUE_READY, 0);
        assert_eq!(get(&device, QUEUE_READY), 0);
    }

    #[test]
    fn a_notify_names_only_queues_that_exist() {
        let mut device = device();
        assert_eq!(set(&mut device, QUEUE_NOTIFY, 1), Some(1));
        assert_eq!(set(&mut device, QUEUE_NOTIFY, 2), None);
        assert_eq!(set(&mut device, QUEUE_NOTIFY, u32::MAX), None);
    }

    #[test]
    fn an_interrupt_stays_until_it_is_acknowledged() {
        let mut device = device();
        set(&mut device, STATUS, DRIVER_OK);
        device.signal_used();
        assert_eq!(get(&device, INTERRUPT_STATUS), 1);
        set(&mut device, INTERRUPT_ACK, 2);
        assert_eq!(get(&device, INTERRUPT_STATUS), 1);
        set(&mut device, INTERRUPT_ACK, 1);
        assert_eq!(get(&device, INTERRUPT_STATUS), 0);
    }

    #[test]
    fn a_status_of_zero_resets_the_device() {
        let mut device = device();
        set(&mut device, QUEUE_DESC_LOW, 0x1000);
        ready(&mut device);
        set(&mut device, STATUS, DRIVER_OK);
        device.signal_used();
        set(&mut device, DEVICE_FEATURES_SELECT, 1);
        set(&mut device, DRIVER_FEATURES, 1 << 4);
        set(&mut device, QUEUE_SELECT, 1);
        set(&mut device, STATUS, 1);
        set(&mut device, STATUS, 0);
        assert_eq!(get(&device, STATUS), 0);
        assert_eq!(get(&device, INTERRUPT_STATUS), 0);
        assert_eq!(get(&device, QUEUE_READY), 0);
        assert_eq!(get(&device, DEVICE_FEATURES), FEATURE as u32);
        assert_eq!(device.queues[0].descriptors, 0);
        set(&mut device, STATUS, FEATURES_OK);
        assert_eq!(get(&device, STATUS), FEATURES_OK);
    }

    #[test]
    fn nothing_is_consumed_or_signalled_before_driver_ok() {
        let mut device = device();
        ready(&mut device);
        assert!(device.queue(0).is_none());
        device.signal_used();
        assert_eq!(get(&device, INTERRUPT_STATUS), 0);
        set(&mut device, STATUS, DRIVER_OK);
        assert!(device.queue(0).is_some());
        assert!(device.queue(2).is_none());
    }

    #[test]
    fn a_fresh_setup_starts_at_the_start_of_the_rings() {
        let memory = GuestMemory::new(1 << 16).unwrap();
        let mut device = device();
        set(&mut device, QUEUE_DESC_LOW, 0x1000);
        set(&mut device, QUEUE_DRIVER_LOW, 0x2000);
        set(&mut device, QUEUE_DEVICE_LOW, 0x3000);
        ready(&mut device);
        set(&mut device, STATUS, DRIVER_OK);
        memory.write(0x1000, &0x4000u64.to_le_bytes()).unwrap();
        memory.write(0x2002, &1u16.to_le_bytes()).unwrap();
        let queue = device.queue(0).unwrap();
        assert!(queue.pop(&memory).unwrap().is_some());
        // The guest stops the queue, and starts it again on new rings.
        set(&mut device, QUEUE_READY, 0);
        set(&mut device, QUEUE_DRIVER_LOW, 0x5000);
        memory.write(0x5002, &1u16.to_le_bytes()).unwrap();
        set(&mut device, QUEUE_READY, 1);
        assert!(device.queue(0).unwrap().pop(&memory).unwrap().is_some());
    }

    #[test]
    fn writing_ready_again_doesnt_rewind_a_running_queue() {
        let memory = GuestMemory::new(1 << 16).unwrap();
        let mut device = device();
        set(&mut device, QUEUE_DESC_LOW, 0x1000);
        set(&mut device, QUEUE_DRIVER_LOW, 0x2000);
        ready(&mut device);
        set(&mut device, STATUS, DRIVER_OK);
        memory.write(0x1000, &0x4000u64.to_le_bytes()).unwrap();
        memory.write(0x2002, &1u16.to_le_bytes()).unwrap();
        assert!(device.queue(0).unwrap().pop(&memory).unwrap().is_some());
        set(&mut device, QUEUE_READY, 1);
        assert_eq!(device.queue(0).unwrap().pop(&memory), Ok(None));
    }

    #[test]
    fn the_status_reads_back_as_the_driver_wrote_it() {
        let mut device = device();
        assert_eq!(device.status(), 0);
        set(&mut device, STATUS, DRIVER_OK | 1);
        assert_eq!(device.status(), DRIVER_OK | 1);
        set(&mut device, STATUS, 0);
        assert_eq!(device.status(), 0);
    }

    /// A device whose queue 1 runs on rings at `TABLE`, `AVAILABLE`, and
    /// `USED`, with each descriptor a buffer of one byte.
    fn running(memory: &GuestMemory) -> Transport {
        let mut device = device();
        set(&mut device, QUEUE_SELECT, 1);
        set(&mut device, QUEUE_DESC_LOW, TABLE as u32);
        set(&mut device, QUEUE_DRIVER_LOW, AVAILABLE as u32);
        set(&mut device, QUEUE_DEVICE_LOW, USED as u32);
        ready(&mut device);
        for index in 0..8 {
            let at = TABLE + index * 16;
            memory.write(at, &0x4000u64.to_le_bytes()).unwrap();
            memory.write(at + 8, &1u32.to_le_bytes()).unwrap();
        }
        device
    }

    /// Makes descriptor `head` available in the next slot, as the
    /// `published`th chain.
    fn publish(memory: &GuestMemory, head: u16, published: u16) {
        let slot = u64::from(published % 8);
        memory
            .write(AVAILABLE + 4 + slot * 2, &head.to_le_bytes())
            .unwrap();
        memory
            .write(AVAILABLE + 2, &(published + 1).to_le_bytes())
            .unwrap();
    }

    fn read_u32(memory: &GuestMemory, address: u64) -> u32 {
        let mut bytes = [0; 4];
        memory.read(address, &mut bytes).unwrap();
        u32::from_le_bytes(bytes)
    }

    #[test]
    fn a_drain_hands_each_chain_back_with_what_serve_wrote_and_interrupts() {
        let memory = GuestMemory::new(1 << 16).unwrap();
        let mut device = running(&memory);
        set(&mut device, STATUS, DRIVER_OK);
        publish(&memory, 5, 0);
        publish(&memory, 2, 1);
        let mut served = Vec::new();
        let used = Transport::drain(
            &mut device,
            |device| device,
            &memory,
            1,
            |_, chain| {
                served.push(chain.head);
                u32::from(chain.head) * 10
            },
        );
        assert!(used);
        assert_eq!(served, [5, 2]);
        assert_eq!(read_u32(&memory, USED) >> 16, 2);
        assert_eq!(read_u32(&memory, USED + 4), 5);
        assert_eq!(read_u32(&memory, USED + 8), 50);
        assert_eq!(read_u32(&memory, USED + 12), 2);
        assert_eq!(read_u32(&memory, USED + 16), 20);
        assert_eq!(get(&device, INTERRUPT_STATUS), 1);
    }

    #[test]
    fn a_drain_with_nothing_to_serve_doesnt_interrupt() {
        let memory = GuestMemory::new(1 << 16).unwrap();
        let mut device = running(&memory);
        let drain = |device: &mut Transport, index| {
            Transport::drain(device, |device| device, &memory, index, |_, _| 0)
        };
        publish(&memory, 0, 0);
        assert!(!drain(&mut device, 1), "nothing is served before driver ok");
        set(&mut device, STATUS, DRIVER_OK);
        assert!(!drain(&mut device, 0), "queue 0 isn't ready");
        assert!(!drain(&mut device, 2), "there is no queue 2");
        assert_eq!(get(&device, INTERRUPT_STATUS), 0);
        assert!(drain(&mut device, 1), "the chain waited for driver ok");
        assert!(!drain(&mut device, 1));
    }

    #[test]
    fn a_drain_that_cant_hand_a_chain_back_stops_without_an_interrupt() {
        let memory = GuestMemory::new(1 << 16).unwrap();
        let mut device = running(&memory);
        // The guest moves the used ring past the end of guest memory.
        set(&mut device, QUEUE_READY, 0);
        set(&mut device, QUEUE_DEVICE_HIGH, 1);
        set(&mut device, QUEUE_READY, 1);
        set(&mut device, STATUS, DRIVER_OK);
        publish(&memory, 0, 0);
        publish(&memory, 1, 1);
        let mut served = 0;
        let used = Transport::drain(
            &mut device,
            |device| device,
            &memory,
            1,
            |_, _| {
                served += 1;
                0
            },
        );
        assert!(!used);
        assert_eq!(served, 1);
        assert_eq!(get(&device, QUEUE_READY), 0, "the broken queue stopped");
        assert_eq!(get(&device, INTERRUPT_STATUS), 0);
    }

    #[test]
    fn a_drain_serves_no_more_than_a_queue_s_worth() {
        let memory = GuestMemory::new(1 << 16).unwrap();
        let mut device = running(&memory);
        set(&mut device, STATUS, DRIVER_OK);
        publish(&memory, 0, 0);
        // Each chain served makes another available, as a guest's answers
        // can.
        let mut published = 1;
        let used = Transport::drain(
            &mut device,
            |device| device,
            &memory,
            1,
            |_, _| {
                publish(&memory, 0, published);
                published += 1;
                0
            },
        );
        assert!(used);
        assert_eq!(read_u32(&memory, USED) >> 16, 8);
        assert_eq!(published, 9);
    }

    #[test]
    fn config_reads_at_any_width() {
        let device = device();
        let mut one = [0];
        device.read(CONFIG + 2, &mut one);
        assert_eq!(one, [3]);
        let mut eight = [0; 8];
        device.read(CONFIG, &mut eight);
        assert_eq!(eight, [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn config_reads_past_the_end_are_zero() {
        let device = device();
        let mut data = [9; 4];
        device.read(CONFIG + 6, &mut data);
        assert_eq!(data, [0; 4]);
        device.read(u64::MAX, &mut data);
        assert_eq!(data, [0; 4]);
    }

    #[test]
    fn config_is_read_only() {
        let mut device = device();
        assert_eq!(set(&mut device, CONFIG, 0), None);
        let mut data = [0; 4];
        device.read(CONFIG, &mut data);
        assert_eq!(data, [1, 2, 3, 4]);
    }

    #[test]
    fn a_register_access_of_the_wrong_shape_means_nothing() {
        let mut device = device();
        let mut narrow = [9; 2];
        device.read(MAGIC, &mut narrow);
        assert_eq!(narrow, [0; 2]);
        let mut wide = [9; 8];
        device.read(MAGIC, &mut wide);
        assert_eq!(wide, [0; 8]);
        let mut crooked = [9; 4];
        device.read(MAGIC + 1, &mut crooked);
        assert_eq!(crooked, [0; 4]);
        assert_eq!(device.write(QUEUE_NOTIFY, &[0]), None);
        assert_eq!(device.write(QUEUE_NOTIFY + 1, &[0; 4]), None);
    }

    #[test]
    fn an_unknown_register_reads_zero_and_ignores_writes() {
        let mut device = device();
        assert_eq!(get(&device, 0x0f0), 0);
        assert_eq!(set(&mut device, 0x0f0, 1), None);
        assert_eq!(get(&device, MAGIC), 0x7472_6976);
    }

    #[test]
    fn updating_config_bumps_its_generation_and_signals_once_ready() {
        const CONFIG_GENERATION: u64 = 0x0fc;
        let mut device = device();
        assert_eq!(get(&device, CONFIG_GENERATION), 0);
        device.write_config(4, &[9, 10, 11, 12]);
        assert_eq!(get(&device, CONFIG_GENERATION), 1);
        assert_eq!(
            get(&device, CONFIG + 4),
            u32::from_le_bytes([9, 10, 11, 12])
        );
        assert!(!device.signal_config());
        assert_eq!(get(&device, INTERRUPT_STATUS), 0);

        set(&mut device, STATUS, DRIVER_OK);
        assert!(device.signal_config());
        assert_eq!(get(&device, INTERRUPT_STATUS), 2);
        set(&mut device, INTERRUPT_ACK, 2);
        assert_eq!(get(&device, INTERRUPT_STATUS), 0);
    }
}
