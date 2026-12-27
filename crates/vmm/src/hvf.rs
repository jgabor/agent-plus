//! Hypervisor.framework on Apple Silicon, through functions declared by hand.
//!
//! The declarations follow the headers of the macOS 15 SDK, in
//! `Hypervisor.framework/Headers`. The tests compare each one with the crate
//! `applevisor-sys`.

use crate::deadline::Deadline;
use crate::serial::{self, Serial};
use crate::{Bus, GuestMemory, Stop, Waker, boot, run};
use std::ffi::c_void;
use std::io;
use std::marker::PhantomData;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    fn hv_vm_create(config: *mut c_void) -> i32;
    fn hv_vm_destroy() -> i32;
    fn hv_vm_map(address: *mut c_void, guest_address: u64, size: usize, flags: u64) -> i32;
    fn hv_gic_config_create() -> *mut c_void;
    fn hv_gic_config_set_distributor_base(config: *mut c_void, address: u64) -> i32;
    fn hv_gic_config_set_redistributor_base(config: *mut c_void, address: u64) -> i32;
    fn hv_gic_create(config: *mut c_void) -> i32;
    fn hv_gic_set_spi(interrupt: u32, level: bool) -> i32;
    fn hv_vcpu_create(vcpu: *mut u64, exit: *mut *const Exit, config: *mut c_void) -> i32;
    fn hv_vcpu_destroy(vcpu: u64) -> i32;
    fn hv_vcpu_run(vcpu: u64) -> i32;
    fn hv_vcpus_exit(vcpus: *const u64, count: u32) -> i32;
    fn hv_vcpu_get_reg(vcpu: u64, register: u32, value: *mut u64) -> i32;
    fn hv_vcpu_set_reg(vcpu: u64, register: u32, value: u64) -> i32;
    fn hv_vcpu_set_sys_reg(vcpu: u64, register: u16, value: u64) -> i32;
}

unsafe extern "C" {
    fn os_release(object: *mut c_void);
}

/// `HV_DENIED`.
const DENIED: i32 = 0xfae9_4007_u32 as i32;
/// `HV_BUSY`.
const BUSY: i32 = 0xfae9_4002_u32 as i32;

/// `HV_MEMORY_READ`, `HV_MEMORY_WRITE`, and `HV_MEMORY_EXEC`.
const READ_WRITE_EXECUTE: u64 = 1 | 2 | 4;

// `HV_EXIT_REASON_*`.
const CANCELED: u32 = 0;
const EXCEPTION: u32 = 1;

// `HV_REG_*`. The registers X0 to X30 have their own numbers.
const X0: u32 = 0;
const PC: u32 = 31;
const CPSR: u32 = 34;
/// `HV_SYS_REG_MPIDR_EL1`.
const MPIDR_EL1: u16 = 0xc005;

/// EL1 with its own stack pointer, and every interrupt masked.
const EL1H_MASKED: u64 = 0x3c5;

// Classes of exceptions, which bits 26 to 31 of a syndrome hold.
const WAIT: u64 = 0x01;
const HYPERCALL: u64 = 0x16;
const SYSTEM_REGISTER: u64 = 0x18;
const DATA_ABORT: u64 = 0x24;

/// The number of the first shared interrupt.
const FIRST_SHARED: u32 = 32;

/// `hv_vcpu_exit_t`, with the exception that it holds.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct Exit {
    reason: u32,
    syndrome: u64,
    virtual_address: u64,
    physical_address: u64,
}

/// What a call of the framework named `call` returned.
fn check(call: &str, result: i32) -> io::Result<()> {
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
            hv_vm_map(memory.start().cast(), 0, memory.size(), READ_WRITE_EXECUTE)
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
            hv_vcpu_set_sys_reg(vcpu.id, MPIDR_EL1, 0)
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
pub struct Kick(u64);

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
    id: u64,
    /// Where the framework says why a run ended. It lives as long as the vCPU.
    exit: *const Exit,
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
    fn register(&self, register: u32) -> io::Result<u64> {
        let mut value = 0;
        // SAFETY: this thread made the vCPU, and `value` is a local.
        check("hv_vcpu_get_reg", unsafe {
            hv_vcpu_get_reg(self.id, register, &raw mut value)
        })?;
        Ok(value)
    }

    fn set_register(&self, register: u32, value: u64) -> io::Result<()> {
        // SAFETY: this thread made the vCPU.
        check("hv_vcpu_set_reg", unsafe {
            hv_vcpu_set_reg(self.id, register, value)
        })
    }

    /// Has the vCPU start at `address` in EL1, with its MMU off and `x0` as
    /// given.
    pub(crate) fn start_at(&self, address: u64, x0: u64) -> io::Result<()> {
        self.set_register(PC, address)?;
        self.set_register(X0, x0)?;
        self.set_register(CPSR, EL1H_MASKED)
    }

    /// Runs the guest on this thread until it stops, or `timeout` passes. The
    /// guest reaches `serial` as its serial port, and `bus` at every other
    /// address outside its RAM.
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
        let this = &*self;
        // SAFETY: the vCPU outlives the call, and this thread made it.
        unsafe {
            run::until_stop(Kick(this.id), deadline, waker, bus, |bus, timed_out| {
                check("hv_vcpu_run", hv_vcpu_run(this.id))?;
                // The vCPU stopped, so the framework doesn't write this.
                let exit = this.exit.read_volatile();
                this.handle_exit(exit, timed_out, serial, bus)
            })
        }
    }

    /// Handles `exit`. Returns why the vCPU stops, or `None` if the guest can
    /// go on.
    fn handle_exit(
        &self,
        exit: Exit,
        timed_out: &AtomicBool,
        serial: &mut Serial,
        bus: &mut impl Bus,
    ) -> io::Result<Option<Stop>> {
        match exit.reason {
            CANCELED => return Ok(timed_out.load(Ordering::SeqCst).then_some(Stop::TimedOut)),
            EXCEPTION => {}
            other => return Ok(Some(Stop::Unhandled(other))),
        }
        let unhandled = Ok(Some(Stop::Unhandled(exit.syndrome as u32)));
        match exit.syndrome >> 26 & 0x3f {
            WAIT => Ok(Some(Stop::Halted)),
            HYPERCALL => {
                let (answer, stop) = firmware(self.register(X0)?);
                self.set_register(X0, answer)?;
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
        self.set_register(PC, self.register(PC)?.wrapping_add(4))
    }

    /// Carries out the guest's `access` to `address`, which is outside its
    /// RAM.
    fn access(
        &self,
        access: &Access,
        address: u64,
        serial: &mut Serial,
        bus: &mut impl Bus,
    ) -> io::Result<()> {
        let port = (address.checked_sub(boot::SERIAL))
            .filter(|register| *register < u64::from(serial::REGISTERS))
            .map(|register| serial::BASE + register as u16);
        let mut data = [0; 8];
        let data = &mut data[..access.size];
        if access.write {
            // Register 31 is the one that is always zero.
            let value = match access.register {
                31 => 0,
                register => self.register(register)?,
            };
            data.copy_from_slice(&value.to_le_bytes()[..access.size]);
            match port {
                Some(port) => serial.write_port(port, data),
                None => bus.mmio_write(address, data),
            }
            return Ok(());
        }
        match port {
            Some(port) => serial.read_port(port, data),
            None => bus.mmio_read(address, data),
        }
        match access.register {
            31 => Ok(()),
            register => self.set_register(register, access.extend(data)),
        }
    }
}
/// The guest's access to a device, as its syndrome describes it.
#[derive(Debug, PartialEq, Eq)]
struct Access {
    write: bool,
    /// How many bytes, up to 8.
    size: usize,
    register: u32,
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
            register: (syndrome >> 16 & 31) as u32,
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
/// 0.2 of Arm's Power State Coordination Interface: what the call returns, and why the vCPU
/// stops if it does.
fn firmware(call: u64) -> (u64, Option<Stop>) {
    const VERSION: u64 = 0x8400_0000;
    const MIGRATE_INFO_TYPE: u64 = 0x8400_0006;
    const SYSTEM_OFF: u64 = 0x8400_0008;
    const SYSTEM_RESET: u64 = 0x8400_0009;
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
