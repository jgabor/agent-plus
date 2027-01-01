//! The boot API that `ap boot` uses, on a real guest. `ap_boot_command` runs
//! `ap` itself as the init.

use ap::boot::{self, Error, Guest, Report};
use guest::protocol::ToGuest;
use std::fs;
use std::io;
use std::os::fd::RawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use t1::{guest_binary, kernel};
use vmm::block::Disk;
use vmm::deadline::Deadline;

/// Boots the program `init`, which says nothing to the host.
fn boot_silent_init(init: &str, timeout: Duration) -> (Result<Option<u8>, Error>, u32) {
    let _vm = t1::one_vm();
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::build(init)).unwrap();
    let guest = Guest {
        kernel: (&image).into(),
        init: Box::new(init.clone()),
        files: &[],
        layers: Vec::new(),
        request: None,
        deadline: Deadline::after(timeout),
        confine: false,
        input: None,
    };
    let mut ready_calls = 0;
    let result = boot::boot(guest, |report| {
        if matches!(report, Report::Ready(_)) {
            ready_calls += 1;
        }
    });
    (result, ready_calls)
}

#[test]
fn a_guest_that_powers_off_without_reporting_ready_is_a_failure() {
    let (result, ready_calls) = boot_silent_init("test-init", Duration::from_secs(30));
    let error = result.unwrap_err();
    assert_eq!(error.exit_code(), 125, "{error}");
    assert!(error.to_string().contains("ready"), "{error}");
    assert_eq!(ready_calls, 0);
}

#[test]
fn a_guest_past_its_timeout_is_stopped_and_reported() {
    let (result, ready_calls) = boot_silent_init("waiting-init", Duration::from_millis(1));
    assert!(matches!(result, Err(Error::TimedOut)), "{result:?}");
    assert_eq!(ready_calls, 0);
}

/// An init that ends with more than a guest runs, and counts the bytes of that
/// rest which the guest reads.
struct Padded {
    init: Vec<u8>,
    rest: u64,
    read: Arc<AtomicU64>,
}

impl Disk for Padded {
    fn size(&self) -> io::Result<u64> {
        Ok(self.init.len() as u64 + self.rest)
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        let init = self.init.len().saturating_sub(offset as usize);
        let (init, rest) = buffer.split_at_mut(init.min(buffer.len()));
        rest.fill(0);
        self.read.fetch_add(rest.len() as u64, Ordering::Relaxed);
        if !init.is_empty() {
            self.init.read_at(init, offset)?;
        }
        Ok(())
    }

    fn descriptor(&self) -> Option<RawFd> {
        None
    }
}

#[test]
fn a_guest_reads_next_to_nothing_of_what_it_doesn_t_run_of_its_init() {
    let _vm = t1::one_vm();
    let image = fs::read(kernel::vmlinux()).unwrap();
    let read = Arc::new(AtomicU64::new(0));
    let guest = Guest {
        kernel: (&image).into(),
        init: Box::new(Padded {
            init: fs::read(guest_binary::build("output-init")).unwrap(),
            rest: 16 << 20,
            read: Arc::clone(&read),
        }),
        files: &[],
        layers: Vec::new(),
        request: Some(ToGuest::Run {
            argv: vec![b"anything".to_vec()],
        }),
        deadline: Deadline::after(Duration::from_secs(30)),
        confine: false,
        input: None,
    };
    assert_eq!(boot::boot(guest, |_| {}).unwrap(), Some(7));
    // The guest's kernel reads 128 KiB around what it needs, and no more.
    let read = read.load(Ordering::Relaxed);
    assert!(read <= 128 << 10, "the guest read {read} bytes");
}

#[test]
fn a_commands_streams_arrive_whole_and_separate_with_its_status() {
    let _vm = t1::one_vm();
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::build("output-init")).unwrap();
    let guest = Guest {
        kernel: (&image).into(),
        init: Box::new(init.clone()),
        files: &[],
        layers: Vec::new(),
        request: Some(ToGuest::Run {
            argv: vec![b"anything".to_vec()],
        }),
        deadline: Deadline::after(Duration::from_secs(30)),
        confine: false,
        input: None,
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let status = boot::boot(guest, |report| match report {
        Report::Ready(_)
        | Report::Exec(..)
        | Report::ExecTook(_)
        | Report::Open(_)
        | Report::Call(..) => {}
        Report::Stdout(bytes) => stdout.extend_from_slice(bytes),
        Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
    })
    .unwrap();
    assert_eq!(status, Some(7));
    assert_eq!(stdout.len(), 4 << 20);
    assert!(stdout.iter().all(|byte| *byte == b'o'));
    assert_eq!(stderr, b"to stderr");
}
