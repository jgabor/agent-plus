//! Hand-assembled guest code, run on the host's real hypervisor: 16-bit code on
//! KVM, and arm64 code on Hypervisor.framework.

use std::sync::{MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use vmm::deadline::Deadline;
use vmm::serial::Serial;
use vmm::{Bus, GuestMemory, Stop, Vcpu, Vm, Waker, boot};

/// The guest's RAM, which is a page of a Mac's.
const MEMORY: usize = 16 << 10;
const ENTRY: u64 = 0x1000;
/// Past the guest's RAM, so it is on the bus.
const ADDRESS: u64 = 0x8000;
const TIMEOUT: Duration = Duration::from_secs(10);
const SHORT_TIMEOUT: Duration = Duration::from_millis(200);
/// A timeout far longer than the time to a guest's first exit. A busy machine
/// can stretch that time past `SHORT_TIMEOUT`.
const EXITING_TIMEOUT: Duration = Duration::from_secs(2);

/// The guest's code, each a few instructions that start at [`ENTRY`].
#[cfg(target_arch = "x86_64")]
mod code {
    /// What an instruction is made of.
    pub type Unit = u8;
    pub const HALT: &[u8] = &[HLT];
    pub const SPIN: &[u8] = &[0xeb, 0xfe]; // jmp $
    /// Writes 0x42 to the device, and halts.
    pub const WRITE_AND_HALT: &[u8] = &[
        0xb0, 0x42, // mov al, 0x42
        0xa2, 0x00, 0x80, // mov [0x8000], al
        HLT,
    ];
    /// Writes to the device forever.
    pub const KEEP_WRITING: &[u8] = &[
        0xa2, 0x00, 0x80, // mov [0x8000], al
        0xeb, 0xfb, // jmp back to it
    ];
    /// Jumps to where there is no code to fetch.
    pub const LEAVE_MEMORY: &[u8] = &[
        0xb8, 0x00, 0x80, // mov ax, 0x8000
        0xff, 0xe0, // jmp ax
    ];
    /// Writes 0 to the device, and copies what it reads there to 0x2000.
    pub const WRITE_AND_READ: &[u8] = &[
        0xb0, 0x00, // mov al, 0
        0xa2, 0x00, 0x80, // mov [0x8000], al
        0xa0, 0x00, 0x80, // mov al, [0x8000]
        0xa2, 0x00, 0x20, // mov [0x2000], al
        HLT,
    ];
    /// Spins until the byte at 0x2000 isn't 0, and halts.
    pub const WAIT: &[u8] = &[
        0x80, 0x3e, 0x00, 0x20, 0x00, // cmp byte [0x2000], 0
        0x74, 0xf9, // je back to it
        HLT,
    ];
    const HLT: u8 = 0xf4;

    /// Whether `exit` is `KVM_EXIT_INTERNAL_ERROR`.
    pub fn left_memory(exit: u32) -> bool {
        exit == 17
    }
}

/// The guest's code, each a few instructions that start at [`ENTRY`].
#[cfg(target_arch = "aarch64")]
mod code {
    /// What an instruction is made of.
    pub type Unit = u32;
    pub const HALT: &[u32] = &[WFI];
    pub const SPIN: &[u32] = &[0x1400_0000]; // b .
    /// Writes 0x42 to the device, and halts.
    pub const WRITE_AND_HALT: &[u32] = &[
        0x5280_0840, // mov w0, #0x42
        DEVICE_IN_X1,
        0x3900_0020, // strb w0, [x1]
        WFI,
    ];
    /// Writes to the device forever.
    pub const KEEP_WRITING: &[u32] = &[
        DEVICE_IN_X1,
        0x3900_0020, // strb w0, [x1]
        0x17ff_ffff, // b back to it
    ];
    /// Jumps to where there is no code to fetch.
    pub const LEAVE_MEMORY: &[u32] = &[
        DEVICE_IN_X1,
        0xd61f_0020, // br x1
    ];
    /// Writes 0 to the device, and copies what it reads there to 0x2000.
    pub const WRITE_AND_READ: &[u32] = &[
        DEVICE_IN_X1,
        0x3900_003f, // strb wzr, [x1]
        0x3940_0020, // ldrb w0, [x1]
        0xd284_0002, // mov x2, #0x2000
        0x3900_0040, // strb w0, [x2]
        WFI,
    ];
    /// Spins until the byte at 0x2000 isn't 0, and halts.
    pub const WAIT: &[u32] = &[
        0xd284_0002, // mov x2, #0x2000
        0x3940_0040, // ldrb w0, [x2]
        0x34ff_ffe0, // cbz w0, back to it
        WFI,
    ];
    /// Asks the firmware to power the machine off.
    pub const POWER_OFF: &[u32] = &[
        0x5280_0100, // mov w0, #0x8
        0x72b0_8000, // movk w0, #0x8400, lsl #16
        0xd400_0002, // hvc #0
        WFI,
    ];
    /// Reads two registers from the device in one instruction, which the CPU
    /// doesn't describe to the VMM.
    pub const READ_PAIR: &[u32] = &[
        DEVICE_IN_X1,
        0x2940_0c22, // ldp w2, w3, [x1]
        WFI,
    ];
    const DEVICE_IN_X1: u32 = 0xd290_0001; // mov x1, #0x8000
    const WFI: u32 = 0xd503_207f;

    /// Whether `exit` is the syndrome of a fetch that fails.
    pub fn left_memory(exit: u32) -> bool {
        exit >> 26 == 0x20
    }
}

use code::Unit;

/// A device that hands what the guest writes to a callback.
struct OnWrite<F>(F);

impl<F: FnMut(u64, &[u8])> Bus for OnWrite<F> {
    fn mmio_write(&mut self, address: u64, data: &[u8]) {
        (self.0)(address, data);
    }
}

/// Runs the guest until it stops. `out` gets each write to an address outside
/// its RAM.
fn run(vcpu: &mut Vcpu, timeout: Duration, out: impl FnMut(u64, &[u8])) -> Stop {
    vcpu.run(timeout, &mut Serial::new(), &mut OnWrite(out))
        .unwrap()
}

/// Starts `code` at `ENTRY`. The turn to have a VM comes first, so that it
/// outlives the VM and its vCPU in the test that takes all three.
fn guest(code: &[Unit]) -> (Option<MutexGuard<'static, ()>>, Vm, Vcpu) {
    let turn = t1::one_vm();
    let vm = Vm::new(GuestMemory::new(MEMORY).unwrap()).unwrap();
    write_code(&vm, code);
    let vcpu = vm.create_vcpu().unwrap();
    boot::enter_code(&vcpu, ENTRY).unwrap();
    (turn, vm, vcpu)
}

/// Puts `code` where the guest starts.
fn write_code(vm: &Vm, code: &[Unit]) {
    let bytes: Vec<u8> = code.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    vm.memory().write(ENTRY, &bytes).unwrap();
}

#[test]
fn guest_writes_a_byte_to_a_device_and_halts() {
    let (_turn, _vm, mut vcpu) = guest(code::WRITE_AND_HALT);
    let mut writes = Vec::new();
    let stop = run(&mut vcpu, TIMEOUT, |address, bytes| {
        writes.push((address, bytes.to_vec()));
    });
    assert_eq!(stop, Stop::Halted);
    assert_eq!(writes, [(ADDRESS, vec![0x42])]);
}

#[test]
fn a_guest_that_spins_is_stopped_at_the_timeout() {
    let (_turn, _vm, mut vcpu) = guest(code::SPIN);
    let start = Instant::now();
    assert_eq!(run(&mut vcpu, SHORT_TIMEOUT, |_, _| {}), Stop::TimedOut);
    assert!(start.elapsed() >= SHORT_TIMEOUT);
    assert!(start.elapsed() < TIMEOUT);
}

#[test]
fn a_guest_that_keeps_exiting_is_stopped_at_the_timeout() {
    let (_turn, _vm, mut vcpu) = guest(code::KEEP_WRITING);
    let start = Instant::now();
    let mut writes = 0_u64;
    let stop = run(&mut vcpu, EXITING_TIMEOUT, |_, _| writes += 1);
    assert_eq!(stop, Stop::TimedOut);
    assert!(writes > 0);
    assert!(start.elapsed() < TIMEOUT);
}

#[test]
fn a_vcpu_can_run_again_after_a_timeout() {
    let (_turn, vm, mut vcpu) = guest(code::SPIN);
    assert_eq!(run(&mut vcpu, SHORT_TIMEOUT, |_, _| {}), Stop::TimedOut);
    write_code(&vm, code::HALT);
    boot::enter_code(&vcpu, ENTRY).unwrap();
    assert_eq!(run(&mut vcpu, TIMEOUT, |_, _| {}), Stop::Halted);
}

#[test]
fn an_exit_the_vmm_doesn_t_handle_is_reported() {
    let (_turn, _vm, mut vcpu) = guest(code::LEAVE_MEMORY);
    let stop = run(&mut vcpu, TIMEOUT, |_, _| {});
    assert!(
        matches!(stop, Stop::Unhandled(exit) if code::left_memory(exit)),
        "{stop:x?}"
    );
}

/// The CPU says only that such an instruction reached the device, so the VMM
/// can't carry it out, and must not guess.
#[cfg(target_os = "macos")]
#[test]
fn an_access_that_the_cpu_doesn_t_describe_is_reported() {
    let (_turn, _vm, mut vcpu) = guest(code::READ_PAIR);
    let stop = run(&mut vcpu, TIMEOUT, |_, _| {});
    assert!(
        matches!(stop, Stop::Unhandled(exit) if exit >> 26 == 0x24),
        "{stop:x?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn a_call_to_the_firmware_to_power_off_is_a_shutdown() {
    let (_turn, _vm, mut vcpu) = guest(code::POWER_OFF);
    assert_eq!(run(&mut vcpu, TIMEOUT, |_, _| {}), Stop::Shutdown);
}

#[cfg(target_os = "linux")]
#[test]
fn a_triple_fault_is_a_shutdown() {
    let (_turn, _vm, mut vcpu) = guest(&[
        0x0f, 0x01, 0x1e, 0x00, 0x20, // lidt [0x2000], which is all zeroes
        0xcc, // int3, which now has nowhere to go
    ]);
    assert_eq!(run(&mut vcpu, TIMEOUT, |_, _| {}), Stop::Shutdown);
}

#[test]
fn memory_with_no_device_ignores_writes_and_reads_as_all_ones() {
    let (_turn, vm, mut vcpu) = guest(code::WRITE_AND_READ);
    let stop = vcpu.run(TIMEOUT, &mut Serial::new(), &mut ()).unwrap();
    assert_eq!(stop, Stop::Halted);
    let mut read = [0];
    vm.memory().read(0x2000, &mut read).unwrap();
    assert_eq!(read, [0xff]);
}

#[test]
fn a_vcpu_keeps_guest_memory_alive_after_its_vm_is_dropped() {
    let (_turn, vm, mut vcpu) = guest(code::WRITE_AND_HALT);
    drop(vm);
    let mut writes = Vec::new();
    let stop = run(&mut vcpu, TIMEOUT, |address, bytes| {
        writes.push((address, bytes.to_vec()));
    });
    assert_eq!(stop, Stop::Halted);
    assert_eq!(writes, [(ADDRESS, vec![0x42])]);
}

/// Wakes the vCPU again each time that it handles a wake, up to `WAKES` times,
/// and then lets the guest halt.
struct Woken<'a> {
    memory: &'a GuestMemory,
    wake: mpsc::Sender<()>,
    count: u32,
}

/// Enough that some wakes find the guest running, whatever the threads' order.
const WAKES: u32 = 100;

impl Bus for Woken<'_> {
    fn woken(&mut self) {
        self.count += 1;
        match self.count {
            WAKES => self.memory.write(0x2000, &[1]).unwrap(),
            _ => self.wake.send(()).unwrap(),
        }
    }
}

#[test]
fn a_waker_reaches_a_guest_that_never_exits() {
    let (_turn, vm, mut vcpu) = guest(code::WAIT);
    let waker = &Waker::default();
    let (wake, wakes) = mpsc::channel();
    wake.send(()).unwrap();
    thread::scope(|scope| {
        // It goes before the thread is waited for, which ends that one too.
        let mut bus = Woken {
            memory: vm.memory(),
            wake,
            count: 0,
        };
        scope.spawn(move || {
            for () in wakes.iter().take(WAKES as usize) {
                waker.wake();
            }
        });
        let deadline = Deadline::after(TIMEOUT);
        let stop = vcpu.run_waking(&deadline, &mut Serial::new(), &mut bus, waker);
        assert_eq!(stop.unwrap(), Stop::Halted);
        assert_eq!(bus.count, WAKES);
    });
}

/// What a signal does to a run, which KVM's kicks and a shell's job control
/// both are.
#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::io::Read;
    use std::path::Path;
    use std::process::{self, Command, Stdio};
    use std::{env, fs};
    use t1::started::{Started, stopped};

    unsafe extern "C" {
        fn pthread_sigmask(how: i32, set: *const [u64; 16], old: *mut [u64; 16]) -> i32;
    }

    /// Runs on its own thread, so that a hang fails here instead of stalling the
    /// test binary, and so that the changed signal mask dies with the thread.
    #[test]
    fn a_blocked_kick_signal_does_not_defeat_the_timeout() {
        const SIG_BLOCK: i32 = 0;
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let mut blocked = [0_u64; 16];
            // Signal numbers count from 1, so signal 40 is bit 39.
            blocked[0] = 1 << 39;
            assert_eq!(
                // SAFETY: both sets are as large as sigset_t on glibc and musl,
                // and a null old set is allowed.
                unsafe { pthread_sigmask(SIG_BLOCK, &blocked, std::ptr::null_mut()) },
                0
            );
            let (_turn, _vm, mut vcpu) = guest(code::SPIN);
            sender
                .send(run(&mut vcpu, SHORT_TIMEOUT, |_, _| {}))
                .unwrap();
        });
        assert_eq!(receiver.recv_timeout(TIMEOUT).unwrap(), Stop::TimedOut);
    }

    #[test]
    fn a_panic_in_the_device_callback_unwinds_at_once_and_restores_the_signal_mask() {
        const SIG_BLOCK: i32 = 0;
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let mut blocked = [0_u64; 16];
            blocked[0] = 1 << 39;
            assert_eq!(
                // SAFETY: as in the test above.
                unsafe { pthread_sigmask(SIG_BLOCK, &blocked, std::ptr::null_mut()) },
                0
            );
            let (_turn, _vm, mut vcpu) = guest(code::WRITE_AND_HALT);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(&mut vcpu, Duration::from_secs(3600), |_, _| {
                    panic!("callback")
                })
            }));
            assert!(result.is_err());
            let mut current = [0_u64; 16];
            let nothing = [0_u64; 16];
            assert_eq!(
                // SAFETY: as above. Blocking nothing only reads the current mask.
                unsafe { pthread_sigmask(SIG_BLOCK, &nothing, &mut current) },
                0
            );
            sender.send(current[0] & (1 << 39) != 0).unwrap();
        });
        assert!(receiver.recv_timeout(TIMEOUT).unwrap());
    }

    /// Where the stopped process writes how long its guest ran, in
    /// milliseconds. The variable makes it the stopped process.
    const REPORT_VARIABLE: &str = "T1_STOPPED_GUEST_REPORT";
    /// How long the stopped process's guest may run.
    const LIMIT: Duration = Duration::from_secs(2);
    /// How long the test keeps that process stopped, longer than its limit.
    const HOLD: Duration = Duration::from_secs(4);

    // spec(Run): A suspension of more than two seconds doesn't count toward them.
    // spec(ap boot): A suspension of `ap boot` by job control for more than two seconds doesn't count toward its timeout.
    #[test]
    fn a_stop_doesn_t_count_toward_a_vcpu_s_deadline() {
        let report = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("kvm-stopped-guest-{}", process::id()));
        let _ = fs::remove_file(&report);
        let mut child = Started(
            Command::new(env::current_exe().unwrap())
                .args([
                    "linux::stopped_guest_process",
                    "--exact",
                    "--test-threads=1",
                ])
                .env(REPORT_VARIABLE, &report)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let guard = Instant::now() + Duration::from_secs(60);
        let ended = |child: &mut Started| child.0.try_wait().unwrap();
        // The process stops itself once its deadline has begun, as `SIGSTOP`
        // from job control would.
        loop {
            assert!(ended(&mut child).is_none(), "the guest's process ended");
            if stopped(child.0.id()) {
                break;
            }
            assert!(Instant::now() < guard, "the guest's process didn't stop");
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(10));
        }
        // A stop longer than the limit, which is what this test is about.
        #[expect(
            clippy::disallowed_methods,
            reason = "a stop longer than the limit is what this test is about"
        )]
        thread::sleep(HOLD);
        // SAFETY: `kill` takes and returns plain integers. The child is
        // unreaped, so its id is still its own.
        assert_eq!(unsafe { libc::kill(child.0.id() as i32, libc::SIGCONT) }, 0);
        let status = loop {
            if let Some(status) = ended(&mut child) {
                break status;
            }
            assert!(Instant::now() < guard, "the guest's process didn't end");
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(10));
        };
        let mut stderr = String::new();
        let _ = child.0.stderr.take().unwrap().read_to_string(&mut stderr);
        assert!(status.success(), "{status:?}: {stderr}");
        let ran = fs::read_to_string(&report).unwrap();
        fs::remove_file(&report).unwrap();
        let ran = Duration::from_millis(ran.parse().unwrap());
        // The guest ran for its whole limit besides the stop.
        assert!(ran >= HOLD + LIMIT, "{ran:?}");
    }

    /// The process that the test above stops. It does nothing in a normal test
    /// run.
    #[test]
    fn stopped_guest_process() {
        let Some(report) = env::var_os(REPORT_VARIABLE) else {
            return;
        };
        // The guest spins until its deadline.
        let (_turn, _vm, mut vcpu) = guest(code::SPIN);
        let start = Instant::now();
        let deadline = Deadline::after(LIMIT);
        // SAFETY: `raise` takes and returns a plain integer.
        assert_eq!(unsafe { libc::raise(libc::SIGSTOP) }, 0);
        let stop = vcpu
            .run_waking(&deadline, &mut Serial::new(), &mut (), &Waker::default())
            .unwrap();
        assert_eq!(stop, Stop::TimedOut);
        fs::write(report, start.elapsed().as_millis().to_string()).unwrap();
    }
}
