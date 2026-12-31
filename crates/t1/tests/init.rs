//! Boots the pinned kernel to a static init in an in-memory initramfs.

use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use t1::{guest_binary, kernel};
use vmm::initramfs::{self, Entry};
use vmm::serial::Serial;
use vmm::{GuestMemory, Stop, Vm, boot};

const MEMORY: usize = 256 << 20;
const TIMEOUT: Duration = Duration::from_secs(30);
/// What the init logs before its clock's milliseconds since 1970.
const MARKER: &str = "test-init reached at ";
/// The end of the VM alone could be a crash. The kernel prints this first.
const CLEAN_RESTART: &str = "reboot: Restarting system";

/// Boots `test-init` until it powers off, and returns what the guest printed.
fn boot_test_init() -> String {
    let _vm = t1::one_vm();
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::build("test-init")).unwrap();
    let initramfs = initramfs::build(&[Entry::File {
        path: "init",
        mode: 0o755,
        contents: &init,
    }])
    .unwrap();

    let vm = Vm::new(GuestMemory::new(MEMORY).unwrap()).unwrap();
    vm.add_interrupt_controllers().unwrap();
    let entry = boot::load(vm.memory(), &image, "", &[]).unwrap();
    boot::load_initramfs(vm.memory(), &entry, &initramfs).unwrap();
    let mut vcpu = vm.create_vcpu().unwrap();
    vm.expose_cpu_features(&vcpu).unwrap();
    boot::enter(&vcpu, &entry).unwrap();

    let mut serial = Serial::new();
    let stop = vcpu.run(TIMEOUT, &mut serial, &mut ()).unwrap();

    let output = String::from_utf8_lossy(serial.output()).into_owned();
    assert!(
        output.contains(MARKER),
        "stopped with {stop:?} and printed:\n{output}"
    );
    assert_eq!(stop, Stop::Shutdown, "printed:\n{output}");
    output
}

#[test]
fn the_kernel_runs_init_from_the_initramfs_and_powers_off() {
    let output = boot_test_init();
    assert!(output.contains(CLEAN_RESTART), "printed:\n{output}");
}

/// What the guest's clock showed when `test-init` read it.
fn time_shown(output: &str) -> Duration {
    let (_, shown) = output.split_once(MARKER).unwrap();
    let millis = shown.split_whitespace().next().unwrap().parse().unwrap();
    Duration::from_millis(millis)
}

fn now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
}

fn assert_agrees(guest: Duration, before: Duration, after: Duration) {
    let second = Duration::from_secs(1);
    assert!(
        before - second <= guest && guest <= after + second,
        "the guest's clock showed {guest:?} since 1970, and the host's {before:?} to {after:?}"
    );
}

/// An arm64 kernel takes its time from a device once it has its own clock, so
/// only an x86_64 one needs the check in `held` below.
#[cfg(target_os = "macos")]
#[test]
fn a_guest_starts_with_the_host_s_time() {
    // The guest reads its clock between these two reads of the host's, so a
    // slow machine only widens the window.
    let before = now();
    let output = boot_test_init();
    assert_agrees(time_shown(&output), before, now());
}

/// A guest whose vCPU doesn't run for a while as its kernel boots, as on a busy
/// host.
#[cfg(target_os = "linux")]
mod held {
    use super::*;
    use guest::protocol::{PORT, ToGuest, ToHost};
    use std::thread;
    use vmm::boot::Device;
    use vmm::vsock::{Connection, Vsock};
    use vmm::{Bus, Interrupt};

    const DEVICE_ADDRESS: u64 = 0xd000_0000;
    const DEVICE_SIZE: u64 = 0x1000;
    const LINE: u32 = 5;
    const GUEST_CID: u64 = 3;
    /// Where the kernel also writes its log, a byte at a time, from early in
    /// its boot, to the first register of a serial port.
    const LOG_ADDRESS: u64 = DEVICE_ADDRESS + DEVICE_SIZE;
    const ARGUMENTS: &str = "earlycon=uart8250,mmio,0xd0001000 keep_bootcon";
    /// What the kernel logs while it counts ticks, and then as it stops.
    const COUNTS_TICKS: &str = "Mount-cache";
    const HAS_KVM_S_CLOCK: &str = "Switched to clocksource kvm-clock";
    const HOLD: Duration = Duration::from_millis(1500);

    /// The host of `ap`'s init, which has it run `test-init`, and the log that
    /// holds the vCPU still.
    struct Machine<'vm> {
        vsock: Vsock,
        memory: &'vm GuestMemory,
        interrupt: Interrupt<'vm>,
        connection: Option<Connection>,
        received: Vec<u8>,
        log: Vec<u8>,
        /// When the init was told to run `test-init`.
        told: Option<Duration>,
    }

    impl Machine<'_> {
        fn run_host(&mut self) {
            if self.connection.is_none() {
                self.connection = self.vsock.accept();
            }
            let Some(connection) = self.connection else {
                return;
            };
            let mut buffer = [0; 4096];
            let len = self.vsock.recv(connection, &mut buffer);
            self.received.extend_from_slice(&buffer[..len]);
            // A part of a frame is no message, and the rest of it comes later.
            let mut rest = &self.received[..];
            while let Ok(Some(message)) = ToHost::read(&mut rest) {
                let answer = match message {
                    ToHost::AskTime => ToGuest::Time(now()),
                    ToHost::Ready(_) => {
                        self.told = Some(now());
                        ToGuest::Run {
                            argv: vec![b"/test-init".to_vec()],
                        }
                    }
                    other => panic!("the init sent {other:?}"),
                };
                let mut frame = Vec::new();
                answer.write(&mut frame).unwrap();
                assert_eq!(self.vsock.send(connection, &frame), frame.len());
                self.received = rest.to_vec();
                rest = &self.received[..];
            }
        }
    }

    impl Bus for Machine<'_> {
        fn mmio_write(&mut self, address: u64, data: &[u8]) {
            if address == LOG_ADDRESS {
                self.log.extend_from_slice(data);
                if self.log.ends_with(COUNTS_TICKS.as_bytes()) {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "the vCPU not running for a set time is the case under test"
                    )]
                    thread::sleep(HOLD);
                }
            }
            if !(DEVICE_ADDRESS..LOG_ADDRESS).contains(&address) {
                return;
            }
            let offset = address - DEVICE_ADDRESS;
            let mut interrupt = self.vsock.write(self.memory, offset, data);
            self.run_host();
            interrupt |= self.vsock.service(self.memory);
            if interrupt {
                self.interrupt.pulse().unwrap();
            }
        }

        fn mmio_read(&mut self, address: u64, data: &mut [u8]) {
            match (DEVICE_ADDRESS..LOG_ADDRESS).contains(&address) {
                true => self.vsock.read(address - DEVICE_ADDRESS, data),
                // The log's port is always ready for the next byte.
                false => data.fill(0xff),
            }
        }
    }

    #[test]
    fn a_guest_held_still_as_its_kernel_boots_has_the_host_s_time() {
        let _vm = t1::one_vm();
        let image = fs::read(kernel::vmlinux()).unwrap();
        let init = fs::read(guest_binary::ap()).unwrap();
        let program = fs::read(guest_binary::build("test-init")).unwrap();
        let file = |path, contents| Entry::File {
            path,
            mode: 0o755,
            contents,
        };
        let initramfs =
            initramfs::build(&[file("init", &init), file("test-init", &program)]).unwrap();

        let vm = Vm::new(GuestMemory::new(MEMORY).unwrap()).unwrap();
        vm.add_interrupt_controllers().unwrap();
        let device = Device {
            address: DEVICE_ADDRESS,
            line: LINE,
        };
        let entry = boot::load(vm.memory(), &image, ARGUMENTS, &[device]).unwrap();
        boot::load_initramfs(vm.memory(), &entry, &initramfs).unwrap();
        let mut vcpu = vm.create_vcpu().unwrap();
        vm.expose_cpu_features(&vcpu).unwrap();
        boot::enter(&vcpu, &entry).unwrap();

        let mut machine = Machine {
            vsock: Vsock::new(GUEST_CID, &[PORT]),
            memory: vm.memory(),
            interrupt: vm.interrupt(LINE),
            connection: None,
            received: Vec::new(),
            log: Vec::new(),
            told: None,
        };
        let mut serial = Serial::new();
        let stop = vcpu.run(TIMEOUT, &mut serial, &mut machine).unwrap();
        let after = now();

        let output = String::from_utf8_lossy(serial.output()).into_owned();
        assert_eq!(stop, Stop::Shutdown, "printed:\n{output}");
        let log = String::from_utf8_lossy(&machine.log).into_owned();
        assert!(
            (log.find(COUNTS_TICKS)).is_some_and(|held| log[held..].contains(HAS_KVM_S_CLOCK)),
            "the vCPU wasn't held while the kernel counted ticks:\n{log}"
        );
        // The guest reads its clock between these two reads of the host's, so
        // a slow machine only widens the window.
        assert_agrees(time_shown(&output), machine.told.unwrap(), after);
    }
}
