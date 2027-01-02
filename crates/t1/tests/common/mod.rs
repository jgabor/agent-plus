//! What the tests share that build a machine of their own, without `ap`'s.

use ap::boot::{self, Entry, INIT_DEVICE};
use std::fs;
use std::path::Path;
use vmm::block::Block;
use vmm::{Bus, GuestMemory, Interrupt, Vm};

const INIT_SIZE: u64 = 0x1000;

/// A machine whose first disk holds its init, as the disk of each of `ap`'s
/// machines does, and whose other devices are on `rest`. Its kernel needs
/// [`INIT_DEVICE`] before its other devices, and [`boot::ARGUMENTS`].
pub struct WithInit<'vm, B> {
    disk: Block,
    memory: &'vm GuestMemory,
    interrupt: Interrupt<'vm>,
    pub rest: B,
}

impl<'vm, B> WithInit<'vm, B> {
    /// The program at `init` is the init, and `files` are on its disk too.
    pub fn new(vm: &'vm Vm, init: &Path, files: &[Entry], rest: B) -> Self {
        let init = fs::read(init).unwrap();
        Self {
            disk: boot::init_disk(Box::new(init), files).unwrap(),
            memory: vm.memory(),
            interrupt: vm.interrupt(INIT_DEVICE.line),
            rest,
        }
    }
}

fn init_offset(address: u64) -> Option<u64> {
    address
        .checked_sub(INIT_DEVICE.address)
        .filter(|offset| *offset < INIT_SIZE)
}

impl<B: Bus> Bus for WithInit<'_, B> {
    fn mmio_write(&mut self, address: u64, data: &[u8]) {
        let Some(offset) = init_offset(address) else {
            return self.rest.mmio_write(address, data);
        };
        if self.disk.write(self.memory, offset, data) {
            self.interrupt.pulse().unwrap();
        }
    }

    fn mmio_read(&mut self, address: u64, data: &mut [u8]) {
        match init_offset(address) {
            Some(offset) => self.disk.read(offset, data),
            None => self.rest.mmio_read(address, data),
        }
    }

    fn woken(&mut self) {
        self.rest.woken();
    }
}
