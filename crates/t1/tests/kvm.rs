//! Hand-assembled 16-bit guest code, run on real KVM.

#![cfg(target_os = "linux")]

use std::io::Read;
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, thread};
use t1::started::{Started, stopped};
use vmm::deadline::Deadline;
use vmm::{GuestMemory, Ports, Stop, Vcpu, Vm, Waker};

const PAGE: usize = 4096;
const ENTRY: u64 = 0x1000;
const PORT: u16 = 0x10;
const TIMEOUT: Duration = Duration::from_secs(10);
const SHORT_TIMEOUT: Duration = Duration::from_millis(200);
/// A timeout far longer than the time to a guest's first exit. A busy machine
/// can stretch that time past `SHORT_TIMEOUT`.
const EXITING_TIMEOUT: Duration = Duration::from_secs(2);

/// Writes 0x42 to `PORT`, and halts.
const OUT_AND_HALT: [u8; 7] = [
    0xba, 0x10, 0x00, // mov dx, 0x10
    0xb0, 0x42, // mov al, 0x42
    0xee, // out dx, al
    HLT,
];
const HLT: u8 = 0xf4;

/// Starts `code` in real mode at `ENTRY`.
fn guest(code: &[u8]) -> (Vm, Vcpu) {
    let vm = Vm::new(GuestMemory::new(4 * PAGE).unwrap()).unwrap();
    vm.memory().write(ENTRY, code).unwrap();
    let vcpu = vm.create_vcpu().unwrap();

    let mut sregs = vcpu.sregs().unwrap();
    sregs.cs.base = 0;
    sregs.cs.selector = 0;
    vcpu.set_sregs(&sregs).unwrap();

    let mut regs = vcpu.regs().unwrap();
    regs.rip = ENTRY;
    // Bit 1 of RFLAGS is reserved, and must be set.
    regs.rflags = 2;
    vcpu.set_regs(&regs).unwrap();
    (vm, vcpu)
}

#[test]
fn guest_writes_a_byte_to_a_port_and_halts() {
    let (_vm, mut vcpu) = guest(&OUT_AND_HALT);
    let mut writes = Vec::new();
    let stop = vcpu
        .run(TIMEOUT, |port, bytes| writes.push((port, bytes.to_vec())))
        .unwrap();
    assert_eq!(stop, Stop::Halted);
    assert_eq!(writes, [(PORT, vec![0x42])]);
}

#[test]
fn a_guest_that_spins_is_stopped_at_the_timeout() {
    // jmp $
    let (_vm, mut vcpu) = guest(&[0xeb, 0xfe]);
    let start = Instant::now();
    let stop = vcpu.run(SHORT_TIMEOUT, |_, _| {}).unwrap();
    assert_eq!(stop, Stop::TimedOut);
    assert!(start.elapsed() >= SHORT_TIMEOUT);
    assert!(start.elapsed() < TIMEOUT);
}

#[test]
fn a_guest_that_keeps_exiting_is_stopped_at_the_timeout() {
    // out dx, al, then jump back to it.
    let (_vm, mut vcpu) = guest(&[0xee, 0xeb, 0xfd]);
    let start = Instant::now();
    let mut writes = 0_u64;
    let stop = vcpu.run(EXITING_TIMEOUT, |_, _| writes += 1).unwrap();
    assert_eq!(stop, Stop::TimedOut);
    assert!(writes > 0);
    assert!(start.elapsed() < TIMEOUT);
}

#[test]
fn a_vcpu_can_run_again_after_a_timeout() {
    let (vm, mut vcpu) = guest(&[0xeb, 0xfe]);
    assert_eq!(vcpu.run(SHORT_TIMEOUT, |_, _| {}).unwrap(), Stop::TimedOut);
    vm.memory().write(ENTRY, &[HLT]).unwrap();
    let mut regs = vcpu.regs().unwrap();
    regs.rip = ENTRY;
    vcpu.set_regs(&regs).unwrap();
    assert_eq!(vcpu.run(TIMEOUT, |_, _| {}).unwrap(), Stop::Halted);
}

#[test]
fn a_port_read_is_reported_as_unhandled() {
    // in al, dx
    let (_vm, mut vcpu) = guest(&[0xec, HLT]);
    let stop = vcpu.run(TIMEOUT, |_, _| {}).unwrap();
    assert_eq!(stop, Stop::Unhandled(2));
}

#[test]
fn a_triple_fault_is_a_shutdown() {
    let (_vm, mut vcpu) = guest(&[
        0x0f, 0x01, 0x1e, 0x00, 0x20, // lidt [0x2000], which is all zeroes
        0xcc, // int3, which now has nowhere to go
    ]);
    assert_eq!(vcpu.run(TIMEOUT, |_, _| {}).unwrap(), Stop::Shutdown);
}

#[test]
fn memory_with_no_device_ignores_writes_and_reads_as_all_ones() {
    // Past the 16 KiB of RAM.
    let (_vm, mut vcpu) = guest(&[
        0xb0, 0x00, // mov al, 0
        0xa2, 0x00, 0x80, // mov [0x8000], al
        0xa0, 0x00, 0x80, // mov al, [0x8000]
        0xba, 0x10, 0x00, // mov dx, 0x10
        0xee, // out dx, al
        HLT,
    ]);
    let mut writes = Vec::new();
    let stop = vcpu
        .run(TIMEOUT, |port, bytes| writes.push((port, bytes.to_vec())))
        .unwrap();
    assert_eq!(stop, Stop::Halted);
    assert_eq!(writes, [(PORT, vec![0xff])]);
}

#[test]
fn a_vcpu_keeps_guest_memory_alive_after_its_vm_is_dropped() {
    let (vm, mut vcpu) = guest(&OUT_AND_HALT);
    drop(vm);
    let mut writes = Vec::new();
    let stop = vcpu
        .run(TIMEOUT, |port, bytes| writes.push((port, bytes.to_vec())))
        .unwrap();
    assert_eq!(stop, Stop::Halted);
    assert_eq!(writes, [(PORT, vec![0x42])]);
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
            .send(vcpu.run(SHORT_TIMEOUT, |_, _| {}).unwrap())
            .unwrap();
    });
    assert_eq!(receiver.recv_timeout(TIMEOUT).unwrap(), Stop::TimedOut);
}

#[test]
fn a_panic_in_the_port_callback_unwinds_at_once_and_restores_the_signal_mask() {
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
        let (_vm, mut vcpu) = guest(&OUT_AND_HALT);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            vcpu.run(Duration::from_secs(3600), |_, _| panic!("callback"))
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
        .run_waking(&deadline, &mut NoPorts, &Waker::default())
        .unwrap();
    assert_eq!(stop, Stop::TimedOut);
    fs::write(report, start.elapsed().as_millis().to_string()).unwrap();
}

/// Ports with nothing behind them.
struct NoPorts;

impl Ports for NoPorts {
    fn write(&mut self, _port: u16, _data: &[u8]) {}

    fn read(&mut self, _port: u16, _data: &mut [u8]) -> bool {
        false
    }
}
