//! Hand-assembled 16-bit guest code, run on real KVM.

#![cfg(target_os = "linux")]

use std::io::Read;
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, thread};
use t1::started::{Started, stopped};
use vmm::deadline::Deadline;
use vmm::serial::Serial;
use vmm::{Bus, GuestMemory, Stop, Vcpu, Vm, Waker, boot};

const PAGE: usize = 4096;
const ENTRY: u64 = 0x1000;
/// Past the guest's 16 KiB of RAM, so it is on the bus.
const ADDRESS: u64 = 0x8000;
const TIMEOUT: Duration = Duration::from_secs(10);
const SHORT_TIMEOUT: Duration = Duration::from_millis(200);
/// A timeout far longer than the time to a guest's first exit. A busy machine
/// can stretch that time past `SHORT_TIMEOUT`.
const EXITING_TIMEOUT: Duration = Duration::from_secs(2);

/// Writes 0x42 to `ADDRESS`, and halts.
const WRITE_AND_HALT: [u8; 6] = [
    0xb0, 0x42, // mov al, 0x42
    0xa2, 0x00, 0x80, // mov [0x8000], al
    HLT,
];
const HLT: u8 = 0xf4;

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

/// Starts `code` at `ENTRY`.
fn guest(code: &[u8]) -> (Vm, Vcpu) {
    let vm = Vm::new(GuestMemory::new(4 * PAGE).unwrap()).unwrap();
    vm.memory().write(ENTRY, code).unwrap();
    let vcpu = vm.create_vcpu().unwrap();
    boot::enter_code(&vcpu, ENTRY).unwrap();
    (vm, vcpu)
}

#[test]
fn guest_writes_a_byte_to_a_device_and_halts() {
    let (_vm, mut vcpu) = guest(&WRITE_AND_HALT);
    let mut writes = Vec::new();
    let stop = run(&mut vcpu, TIMEOUT, |address, bytes| {
        writes.push((address, bytes.to_vec()));
    });
    assert_eq!(stop, Stop::Halted);
    assert_eq!(writes, [(ADDRESS, vec![0x42])]);
}

#[test]
fn a_guest_that_spins_is_stopped_at_the_timeout() {
    // jmp $
    let (_vm, mut vcpu) = guest(&[0xeb, 0xfe]);
    let start = Instant::now();
    assert_eq!(run(&mut vcpu, SHORT_TIMEOUT, |_, _| {}), Stop::TimedOut);
    assert!(start.elapsed() >= SHORT_TIMEOUT);
    assert!(start.elapsed() < TIMEOUT);
}

#[test]
fn a_guest_that_keeps_exiting_is_stopped_at_the_timeout() {
    // mov [0x8000], al, then jump back to it.
    let (_vm, mut vcpu) = guest(&[0xa2, 0x00, 0x80, 0xeb, 0xfb]);
    let start = Instant::now();
    let mut writes = 0_u64;
    let stop = run(&mut vcpu, EXITING_TIMEOUT, |_, _| writes += 1);
    assert_eq!(stop, Stop::TimedOut);
    assert!(writes > 0);
    assert!(start.elapsed() < TIMEOUT);
}

#[test]
fn a_vcpu_can_run_again_after_a_timeout() {
    let (vm, mut vcpu) = guest(&[0xeb, 0xfe]);
    assert_eq!(run(&mut vcpu, SHORT_TIMEOUT, |_, _| {}), Stop::TimedOut);
    vm.memory().write(ENTRY, &[HLT]).unwrap();
    boot::enter_code(&vcpu, ENTRY).unwrap();
    assert_eq!(run(&mut vcpu, TIMEOUT, |_, _| {}), Stop::Halted);
}

#[test]
fn an_exit_the_vmm_doesn_t_handle_is_reported() {
    // mov ax, 0x8000, then jmp ax, to where there is no code to fetch.
    let (_vm, mut vcpu) = guest(&[0xb8, 0x00, 0x80, 0xff, 0xe0]);
    // KVM_EXIT_INTERNAL_ERROR.
    assert_eq!(run(&mut vcpu, TIMEOUT, |_, _| {}), Stop::Unhandled(17));
}

#[test]
fn a_triple_fault_is_a_shutdown() {
    let (_vm, mut vcpu) = guest(&[
        0x0f, 0x01, 0x1e, 0x00, 0x20, // lidt [0x2000], which is all zeroes
        0xcc, // int3, which now has nowhere to go
    ]);
    assert_eq!(run(&mut vcpu, TIMEOUT, |_, _| {}), Stop::Shutdown);
}

#[test]
fn memory_with_no_device_ignores_writes_and_reads_as_all_ones() {
    let (vm, mut vcpu) = guest(&[
        0xb0, 0x00, // mov al, 0
        0xa2, 0x00, 0x80, // mov [0x8000], al
        0xa0, 0x00, 0x80, // mov al, [0x8000]
        0xa2, 0x00, 0x20, // mov [0x2000], al
        HLT,
    ]);
    let stop = vcpu.run(TIMEOUT, &mut Serial::new(), &mut ()).unwrap();
    assert_eq!(stop, Stop::Halted);
    let mut read = [0];
    vm.memory().read(0x2000, &mut read).unwrap();
    assert_eq!(read, [0xff]);
}

#[test]
fn a_vcpu_keeps_guest_memory_alive_after_its_vm_is_dropped() {
    let (vm, mut vcpu) = guest(&WRITE_AND_HALT);
    drop(vm);
    let mut writes = Vec::new();
    let stop = run(&mut vcpu, TIMEOUT, |address, bytes| {
        writes.push((address, bytes.to_vec()));
    });
    assert_eq!(stop, Stop::Halted);
    assert_eq!(writes, [(ADDRESS, vec![0x42])]);
}

unsafe extern "C" {
    fn pthread_sigmask(how: i32, set: *const [u64; 16], old: *mut [u64; 16]) -> i32;
}

/// Runs on its own thread, so that a hang fails here instead of stalling the
/// test binary, and so that the changed signal mask dies with the thread.
#[test]
fn a_blocked_kick_signal_does_not_defeat_the_timeout() {
    const SIG_BLOCK: i32 = 0;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut blocked = [0_u64; 16];
        // Signal numbers count from 1, so signal 40 is bit 39.
        blocked[0] = 1 << 39;
        assert_eq!(
            // SAFETY: both sets are as large as sigset_t on glibc and musl,
            // and a null old set is allowed.
            unsafe { pthread_sigmask(SIG_BLOCK, &blocked, std::ptr::null_mut()) },
            0
        );
        let (_vm, mut vcpu) = guest(&[0xeb, 0xfe]);
        sender
            .send(run(&mut vcpu, SHORT_TIMEOUT, |_, _| {}))
            .unwrap();
    });
    assert_eq!(receiver.recv_timeout(TIMEOUT).unwrap(), Stop::TimedOut);
}

#[test]
fn a_panic_in_the_device_callback_unwinds_at_once_and_restores_the_signal_mask() {
    const SIG_BLOCK: i32 = 0;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut blocked = [0_u64; 16];
        blocked[0] = 1 << 39;
        assert_eq!(
            // SAFETY: as in the test above.
            unsafe { pthread_sigmask(SIG_BLOCK, &blocked, std::ptr::null_mut()) },
            0
        );
        let (_vm, mut vcpu) = guest(&WRITE_AND_HALT);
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
    let report =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("kvm-stopped-guest-{}", process::id()));
    let _ = fs::remove_file(&report);
    let mut child = Started(
        Command::new(env::current_exe().unwrap())
            .args(["stopped_guest_process", "--exact", "--test-threads=1"])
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
    // jmp $, so the guest spins until its deadline.
    let (_vm, mut vcpu) = guest(&[0xeb, 0xfe]);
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
