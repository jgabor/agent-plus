//! Hypervisor.framework on Apple Silicon.

use applevisor_sys::*;

use crate::deadline::Deadline;
use crate::serial::{self, Serial};
use crate::{Bus, GuestMemory, Stop, Waker, boot, run};
use std::io;
use std::marker::PhantomData;
use std::mem;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use vm_superio::Rtc;
use vm_superio::rtc_pl031::NoEvents;

/// EL1 with its own stack pointer, and every interrupt masked.
const EL1H_MASKED: u64 = 0x3c5;

// Classes of exceptions, which bits 26 to 31 of a syndrome hold.
const WAIT: u64 = 0x01;
/// The bits of a [`WAIT`] that say which instruction waited.
const WAIT_KIND: u64 = 3;
const WFI: u64 = 0;
const HYPERCALL: u64 = 0x16;
const SYSTEM_REGISTER: u64 = 0x18;
const DATA_ABORT: u64 = 0x24;

/// The number of the first shared interrupt.
const FIRST_SHARED: u32 = 32;

/// What a call of the framework named `call` returned.
fn check(call: &str, result: hv_return_t) -> io::Result<()> {
    const DENIED: hv_return_t = hv_error_t::HV_DENIED as hv_return_t;
    const BUSY: hv_return_t = hv_error_t::HV_BUSY as hv_return_t;
    match result {
        0 => Ok(()),
        DENIED => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "macOS lets only a program whose signature has the \
             `com.apple.security.hypervisor` entitlement start a VM, and \
             `codesign` adds it",
        )),
        BUSY => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!("{call} is busy, because a process can have only one VM"),
        )),
        error => Err(io::Error::other(format!("{call} failed with {error:#x}"))),
    }
}

/// The process's VM, which the framework doesn't name. It ends before its
/// memory is unmapped, and after its vCPU, which holds it too.
struct Machine {
    memory: GuestMemory,
}

impl Drop for Machine {
    fn drop(&mut self) {
        // SAFETY: the VM exists, and its vCPU, which holds this, is gone.
        unsafe { hv_vm_destroy() };
    }
}

/// A virtual machine with one region of RAM at guest address 0. A process can
/// have only one at a time.
pub struct Vm {
    machine: Rc<Machine>,
}

impl Vm {
    /// Creates a VM that runs on `memory`, whose size is a multiple of the
    /// host's page size, 16 KiB.
    pub fn new(memory: GuestMemory) -> io::Result<Self> {
        crate::supported()?;
        // SAFETY: a null configuration asks for the default one.
        check("hv_vm_create", unsafe { hv_vm_create(ptr::null_mut()) })?;
        let machine = Machine { memory };
        let memory = &machine.memory;
        // SAFETY: the range is one that `memory` has mapped, and `Machine`
        // ends the VM before it unmaps it.
        check("hv_vm_map", unsafe {
            hv_vm_map(
                memory.start().cast(),
                0,
                memory.size(),
                HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC,
            )
        })?;
        Ok(Self {
            machine: Rc::new(machine),
        })
    }

    pub fn memory(&self) -> &GuestMemory {
        &self.machine.memory
    }

    /// Adds the interrupt controller a kernel expects. Call it before adding
    /// a vCPU. The framework then handles the timer and `wfi` itself, so a
    /// vCPU no longer stops with [`Stop::Halted`].
    pub fn add_interrupt_controllers(&self) -> io::Result<()> {
        // SAFETY: the VM exists, and `config` is released once, after its last
        // use.
        unsafe {
            let config = hv_gic_config_create();
            let created = check(
                "hv_gic_config_set_distributor_base",
                hv_gic_config_set_distributor_base(config, boot::DISTRIBUTOR),
            )
            .and_then(|()| {
                check(
                    "hv_gic_config_set_redistributor_base",
                    hv_gic_config_set_redistributor_base(config, boot::REDISTRIBUTOR),
                )
            })
            .and_then(|()| check("hv_gic_create", hv_gic_create(config)));
            os_release(config);
            created
        }
    }

    /// A handle that raises interrupt `line` on the interrupt controller,
    /// which is the shared interrupt of that number.
    pub fn interrupt(&self, line: u32) -> Interrupt<'_> {
        Interrupt {
            number: FIRST_SHARED + line,
            _vm: PhantomData,
        }
    }

    /// Gives `vcpu` the affinity that the interrupt controller finds it by. A
    /// vCPU has the features of the host's CPU from the start.
    pub fn expose_cpu_features(&self, vcpu: &Vcpu) -> io::Result<()> {
        // SAFETY: this thread made the vCPU, which can't leave it.
        check("hv_vcpu_set_sys_reg", unsafe {
            hv_vcpu_set_sys_reg(vcpu.id, hv_sys_reg_t::MPIDR_EL1, 0)
        })
    }

    /// Adds the VM's vCPU, which belongs to this thread. A thread has only
    /// one, so a second call fails.
    pub fn create_vcpu(&self) -> io::Result<Vcpu> {
        let mut id = 0;
        let mut exit = ptr::null();
        // SAFETY: both pointers are to locals, and a null configuration asks
        // for the default one.
        check("hv_vcpu_create", unsafe {
            hv_vcpu_create(&raw mut id, &raw mut exit, ptr::null_mut())
        })?;
        Ok(Vcpu {
            id,
            exit,
            clock: Rtc::new(),
            _machine: Rc::clone(&self.machine),
        })
    }
}

/// One interrupt line of a VM.
pub struct Interrupt<'vm> {
    number: u32,
    _vm: PhantomData<&'vm GuestMemory>,
}

impl Interrupt<'_> {
    /// Raises the line, which the guest is told is edge-triggered. The
    /// controller latches the edge, so a guest that is busy still sees it, and
    /// no device has to track when the guest acknowledges.
    pub fn pulse(&self) -> io::Result<()> {
        // SAFETY: this call takes plain values.
        check("hv_gic_set_spi", unsafe {
            hv_gic_set_spi(self.number, true)
        })
    }
}

/// Kicks a vCPU out of the guest. The framework keeps a kick that comes while
/// the vCPU isn't in the guest, and ends its next run at once.
#[derive(Clone, Copy)]
pub struct Kick(hv_vcpu_t);

impl Kick {
    /// Kicks the vCPU.
    ///
    /// # Safety
    ///
    /// The vCPU must still exist.
    pub(crate) unsafe fn send(self) {
        // SAFETY: the pointer is to one vCPU, which the caller promises
        // exists. Any thread may make this call.
        unsafe { hv_vcpus_exit(&raw const self.0, 1) };
    }
}

/// One virtual CPU. It can't leave the thread that made it.
pub struct Vcpu {
    id: hv_vcpu_t,
    /// Where the framework says why a run ended. It lives as long as the vCPU.
    exit: *const hv_vcpu_exit_t,
    /// The clock that the guest reads the date from as it starts, which has the
    /// host's time.
    clock: Rtc<NoEvents>,
    /// A VM can't end before its vCPU.
    _machine: Rc<Machine>,
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        // SAFETY: this thread made the vCPU, and nothing uses it again.
        unsafe { hv_vcpu_destroy(self.id) };
    }
}

impl Vcpu {
    fn register(&self, register: hv_reg_t) -> io::Result<u64> {
        let mut value = 0;
        // SAFETY: this thread made the vCPU, and `value` is a local.
        check("hv_vcpu_get_reg", unsafe {
            hv_vcpu_get_reg(self.id, register, &raw mut value)
        })?;
        Ok(value)
    }

    fn set_register(&self, register: hv_reg_t, value: u64) -> io::Result<()> {
        // SAFETY: this thread made the vCPU.
        check("hv_vcpu_set_reg", unsafe {
            hv_vcpu_set_reg(self.id, register, value)
        })
    }

    /// Has the vCPU start at `address` in EL1, with its MMU off and `x0` as
    /// given.
    pub(crate) fn start_at(&self, address: u64, x0: u64) -> io::Result<()> {
        self.set_register(hv_reg_t::PC, address)?;
        self.set_register(hv_reg_t::X0, x0)?;
        self.set_register(hv_reg_t::CPSR, EL1H_MASKED)
    }

    /// Runs the guest on this thread until it stops, or `timeout` passes. The
    /// guest reaches `serial` as its serial port, a clock of the vCPU's own, and
    /// `bus` at every other address outside its RAM.
    pub fn run(
        &mut self,
        timeout: Duration,
        serial: &mut Serial,
        bus: &mut impl Bus,
    ) -> io::Result<Stop> {
        self.run_waking(&Deadline::after(timeout), serial, bus, &Waker::default())
    }

    /// Runs the guest as [`Vcpu::run`] does, until `deadline` in place of a
    /// timeout, and calls [`Bus::woken`] on this thread whenever `waker`
    /// wakes it.
    pub fn run_waking(
        &mut self,
        deadline: &Deadline,
        serial: &mut Serial,
        bus: &mut impl Bus,
        waker: &Waker,
    ) -> io::Result<Stop> {
        // SAFETY: the vCPU outlives the call, and this thread made it.
        unsafe {
            run::until_stop(Kick(self.id), deadline, waker, bus, |bus, timed_out| {
                check("hv_vcpu_run", hv_vcpu_run(self.id))?;
                self.handle_exit(timed_out, serial, bus)
            })
        }
    }

    /// Handles the exit that ended the last run. Returns why the vCPU stops,
    /// or `None` if the guest can go on.
    fn handle_exit(
        &mut self,
        timed_out: &AtomicBool,
        serial: &mut Serial,
        bus: &mut impl Bus,
    ) -> io::Result<Option<Stop>> {
        const CANCELED: u32 = hv_exit_reason_t::CANCELED as u32;
        const EXCEPTION: u32 = hv_exit_reason_t::EXCEPTION as u32;
        // SAFETY: the vCPU stopped, so the framework doesn't write this. The
        // reason is read as a number, because a macOS newer than the crate can
        // give one that its type doesn't have.
        let (reason, exit) = unsafe {
            let reason = (&raw const (*self.exit).reason).cast::<u32>();
            (reason.read(), (*self.exit).exception)
        };
        match reason {
            CANCELED => return Ok(timed_out.load(Ordering::SeqCst).then_some(Stop::TimedOut)),
            EXCEPTION => {}
            other => return Ok(Some(Stop::Unhandled(other))),
        }
        let unhandled = Ok(Some(Stop::Unhandled(exit.syndrome as u32)));
        match exit.syndrome >> 26 & 0x3f {
            WAIT if exit.syndrome & WAIT_KIND == WFI => Ok(Some(Stop::Halted)),
            HYPERCALL => {
                let (answer, stop) = firmware(self.register(hv_reg_t::X0)? as u32);
                self.set_register(hv_reg_t::X0, answer)?;
                Ok(stop)
            }
            SYSTEM_REGISTER if unlocks_debugging(exit.syndrome) => {
                self.pass()?;
                Ok(None)
            }
            DATA_ABORT => {
                let Some(access) = Access::from_syndrome(exit.syndrome) else {
                    return unhandled;
                };
                self.access(&access, exit.physical_address, serial, bus)?;
                self.pass()?;
                Ok(None)
            }
            _ => unhandled,
        }
    }

    /// Moves the guest past the instruction that it is at.
    fn pass(&self) -> io::Result<()> {
        self.set_register(hv_reg_t::PC, self.register(hv_reg_t::PC)?.wrapping_add(4))
    }

    /// Carries out the guest's `access` to `address`, which is outside its
    /// RAM.
    fn access(
        &mut self,
        access: &Access,
        address: u64,
        serial: &mut Serial,
        bus: &mut impl Bus,
    ) -> io::Result<()> {
        let register_of = |device, size| {
            (address.checked_sub(device))
                .filter(|register| *register < size)
                .map(|register| register as u16)
        };
        let port = register_of(boot::SERIAL, u64::from(serial::REGISTERS))
            .map(|register| serial::BASE + register);
        // Each register of the clock is four bytes. An access of another size
        // reads zeros, or does nothing.
        let clock = register_of(boot::CLOCK, boot::CLOCK_SIZE);
        let mut data = [0; 8];
        let data = &mut data[..access.size];
        if access.write {
            let value = match access.register {
                Some(register) => self.register(register)?,
                None => 0,
            };
            data.copy_from_slice(&value.to_le_bytes()[..access.size]);
            match (port, clock) {
                (Some(port), _) => serial.write_port(port, data),
                (_, Some(register)) => {
                    if let Ok(word) = (&*data).try_into() {
                        self.clock.write(register, word);
                    }
                }
                _ => bus.mmio_write(address, data),
            }
            return Ok(());
        }
        match (port, clock) {
            (Some(port), _) => serial.read_port(port, data),
            (_, Some(register)) => {
                if let Ok(word) = (&mut *data).try_into() {
                    self.clock.read(register, word);
                }
            }
            _ => bus.mmio_read(address, data),
        }
        match access.register {
            Some(register) => self.set_register(register, access.extend(data)),
            None => Ok(()),
        }
    }
}

/// The guest's access to a device, as its syndrome describes it.
#[derive(Debug, PartialEq, Eq)]
struct Access {
    write: bool,
    /// How many bytes, up to 8.
    size: usize,
    /// Where the value is, or `None` for the register that is always zero.
    register: Option<hv_reg_t>,
    /// A read fills the register with copies of the sign bit.
    signed: bool,
    /// The register is 64 bits wide, and not 32.
    wide: bool,
}

impl Access {
    /// The access of the data abort with this `syndrome`, or `None` when the
    /// CPU doesn't describe it, as for an instruction that accesses two
    /// registers.
    fn from_syndrome(syndrome: u64) -> Option<Self> {
        let bit = |at: u32| syndrome >> at & 1 != 0;
        bit(24).then(|| Self {
            write: bit(6),
            size: 1 << (syndrome >> 22 & 3),
            register: general_register(syndrome >> 16 & 31),
            signed: bit(21),
            wide: bit(15),
        })
    }

    /// What a read of `data` leaves in the register.
    fn extend(&self, data: &[u8]) -> u64 {
        let mut bytes = [0; 8];
        bytes[..data.len()].copy_from_slice(data);
        let unused = 64 - 8 * data.len() as u32;
        let value = u64::from_le_bytes(bytes);
        let value = match self.signed {
            true => ((value << unused) as i64 >> unused) as u64,
            false => value,
        };
        match self.wide {
            true => value,
            false => u64::from(value as u32),
        }
    }
}

/// The register that an instruction gives as `number`, or `None` for 31, which
/// is always zero.
fn general_register(number: u64) -> Option<hv_reg_t> {
    // SAFETY: the type is as wide as a `u32`, and gives the registers from X0
    // to X30 the numbers from 0 to 30.
    (number < 31).then(|| unsafe { mem::transmute::<u32, hv_reg_t>(number as u32) })
}

/// Whether the exception with this `syndrome` is the guest's write to one of
/// the two registers that lock its debug registers, `OSLAR_EL1` and
/// `OSDLR_EL1`. Linux clears both locks as it starts. The framework has
/// neither lock, and hands the writes to the VMM.
fn unlocks_debugging(syndrome: u64) -> bool {
    /// Everything but the register that the value comes from.
    const INSTRUCTION: u64 = 0x1ff_ffff & !(31 << 5);
    const OSLAR_EL1: u64 = 0x28_0400;
    const OSDLR_EL1: u64 = 0x28_0406;
    matches!(syndrome & INSTRUCTION, OSLAR_EL1 | OSDLR_EL1)
}

/// Answers the guest's call of its firmware, whose number is `call`, by version
/// 0.2 of Arm's Power State Coordination Interface: what the call returns, and
/// why the vCPU stops if it does.
fn firmware(call: u32) -> (u64, Option<Stop>) {
    const VERSION: u32 = 0x8400_0000;
    const MIGRATE_INFO_TYPE: u32 = 0x8400_0006;
    const SYSTEM_OFF: u32 = 0x8400_0008;
    const SYSTEM_RESET: u32 = 0x8400_0009;
    const VERSION_0_2: u64 = 2;
    /// The firmware can run on any CPU, so it never has to move.
    const NEEDS_NO_MIGRATION: u64 = 2;
    const NOT_SUPPORTED: u64 = -1_i64 as u64;
    match call {
        VERSION => (VERSION_0_2, None),
        MIGRATE_INFO_TYPE => (NEEDS_NO_MIGRATION, None),
        SYSTEM_OFF | SYSTEM_RESET => (0, Some(Stop::Shutdown)),
        _ => (NOT_SUPPORTED, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The syndrome of a data abort, by the instruction that caused it.
    const fn abort(size: u64, signed: bool, register: u64, wide: bool, write: bool) -> u64 {
        DATA_ABORT << 26
            | 1 << 24
            | size << 22
            | (signed as u64) << 21
            | register << 16
            | (wide as u64) << 15
            | (write as u64) << 6
    }

    #[test]
    fn a_syndrome_describes_the_guest_s_access() {
        // strh w3, [x0]
        let store = Access::from_syndrome(abort(1, false, 3, false, true)).unwrap();
        assert_eq!(
            store,
            Access {
                write: true,
                size: 2,
                register: Some(hv_reg_t::X3),
                signed: false,
                wide: false,
            }
        );
        // ldr xzr, [x0]
        let load = Access::from_syndrome(abort(3, false, 31, true, false)).unwrap();
        assert_eq!((load.write, load.size, load.register), (false, 8, None));
        // ldp x1, x2, [x0] leaves no description.
        let pair = abort(3, false, 1, true, false) & !(1 << 24);
        assert_eq!(Access::from_syndrome(pair), None);
    }

    #[test]
    fn a_read_fills_the_whole_register_as_its_instruction_says() {
        let read = |size, signed, wide, data: &[u8]| {
            Access::from_syndrome(abort(size, signed, 0, wide, false))
                .unwrap()
                .extend(data)
        };
        assert_eq!(read(0, false, false, &[0x80]), 0x80);
        assert_eq!(read(0, true, false, &[0x80]), 0xffff_ff80);
        assert_eq!(read(0, true, true, &[0x80]), 0xffff_ffff_ffff_ff80);
        assert_eq!(read(1, true, true, &[0xff, 0x7f]), 0x7fff);
        assert_eq!(read(2, false, false, &[1, 2, 3, 0x84]), 0x8403_0201);
        assert_eq!(read(3, false, true, &[0xff; 8]), u64::MAX);
    }

    #[test]
    fn an_instruction_s_number_names_its_register() {
        assert_eq!(general_register(0), Some(hv_reg_t::X0));
        assert_eq!(general_register(17), Some(hv_reg_t::X17));
        assert_eq!(general_register(30), Some(hv_reg_t::X30));
        assert_eq!(general_register(31), None);
    }

    #[test]
    fn only_clearing_the_debug_locks_is_let_through() {
        // What the pinned kernel's `msr osdlr_el1, xzr` and `msr oslar_el1,
        // xzr` gave on an M1.
        assert!(unlocks_debugging(0x6228_07e6));
        assert!(unlocks_debugging(0x6228_07e0));
        // The same registers from X0, and a read of the first.
        assert!(unlocks_debugging(0x6228_0406));
        assert!(!unlocks_debugging(0x6228_07e7));
        assert!(!unlocks_debugging(0x6228_07e4));
    }

    #[test]
    fn the_firmware_turns_the_machine_off_and_knows_little_else() {
        assert_eq!(firmware(0x8400_0000), (2, None));
        assert_eq!(firmware(0x8400_0008).1, Some(Stop::Shutdown));
        assert_eq!(firmware(0x8400_0009).1, Some(Stop::Shutdown));
        // `CPU_ON`, since a guest has one CPU.
        assert_eq!(firmware(0xc400_0003), (u64::MAX, None));
    }

    #[test]
    fn a_program_without_the_entitlement_is_told_what_adds_it() {
        let denied = check("hv_vm_create", hv_error_t::HV_DENIED as hv_return_t).unwrap_err();
        assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
        let busy = check("hv_vm_create", hv_error_t::HV_BUSY as hv_return_t).unwrap_err();
        assert_eq!(busy.kind(), io::ErrorKind::ResourceBusy);
        let other = check("hv_vm_map", hv_error_t::HV_BAD_ARGUMENT as hv_return_t).unwrap_err();
        assert_eq!(other.to_string(), "hv_vm_map failed with 0xfae94003");
    }
}
