//! A desktop run's memory, on a real guest. The VMM maps all the memory the
//! desktop can grow to from the start, and the guest boots with 512 MiB of
//! it, like any run. No tier has a desktop yet, so the machine comes from
//! `boot::boot_desktop`, and the probe grows the memory as the init will
//! when the desktop starts.

#![cfg(target_os = "linux")]

use ap::boot::{self, DESKTOP_MEMORY, Guest, Report};
use guest::protocol::ToGuest;
use std::ffi::c_void;
use std::fs;
use std::time::Duration;
use t1::{guest_binary, kernel};
use vmm::deadline::Deadline;

/// A guard against a hang, far past the few seconds a boot takes.
const TIMEOUT: Duration = Duration::from_secs(60);
/// What SPEC.md's Run section gives every run's VM at boot.
const BOOT_MEMORY: usize = 512 << 20;
const MIB: usize = 1 << 20;
const PAGE: usize = 4096;

/// The pages of this process's mapping of exactly `size` bytes, past its
/// first `boot` bytes, that are in memory. There must be one such mapping.
fn resident_past(size: usize, boot: usize) -> usize {
    let maps = fs::read_to_string("/proc/self/maps").unwrap();
    let mut found = maps.lines().filter_map(|line| {
        let range = line.split(' ').next()?;
        let (start, end) = range.split_once('-')?;
        let start = usize::from_str_radix(start, 16).ok()?;
        let end = usize::from_str_radix(end, 16).ok()?;
        (end - start == size).then_some(start)
    });
    let start = found.next().expect("the guest's memory is mapped");
    assert_eq!(found.next(), None, "one mapping of {size} bytes");
    let len = size - boot;
    let mut pages = vec![0_u8; len / PAGE];
    // SAFETY: the range lies in a mapping, which the VM holds while this
    // runs on its vCPU thread, and `pages` has a byte for each page.
    let result = unsafe {
        libc::mincore(
            (start + boot) as *mut c_void,
            len,
            pages.as_mut_ptr().cast(),
        )
    };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    pages.iter().filter(|page| **page & 1 == 1).count()
}

/// The value of `name` in a line of `name=value` words.
fn value(line: &str, name: &str) -> usize {
    line.split_ascii_whitespace()
        .find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("no {name} in {line:?}"))
}

// spec(Run): In the `desktop` tier, the VM's memory grows when the desktop starts, and not before.
#[test]
fn a_desktop_s_memory_grows_when_the_init_grows_it_and_not_before() {
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::build("memory-probe")).unwrap();
    let guest = Guest {
        kernel: (&image).into(),
        init: (&init).into(),
        files: &[],
        layers: Vec::new(),
        request: Some(ToGuest::Run {
            argv: vec![b"grow".to_vec()],
        }),
        deadline: Deadline::after(TIMEOUT),
        confine: false,
        input: None,
    };
    let (mut before, mut stdout, mut stderr) = (None, Vec::new(), Vec::new());
    let (mut untouched, mut touched) = (None, None);
    let status = boot::boot_desktop(guest, &mut None, |report| match report {
        // The guest waits for its request until this returns.
        Report::Ready(memory) => {
            before = Some(memory.to_owned());
            untouched = Some(resident_past(DESKTOP_MEMORY, BOOT_MEMORY));
        }
        // The guest has filled its memory, and the VM is still up.
        Report::Stdout(bytes) => {
            stdout.extend_from_slice(bytes);
            touched = Some(resident_past(DESKTOP_MEMORY, BOOT_MEMORY));
        }
        Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
        Report::Exec(..) | Report::ExecTook(_) | Report::Open(_) => {}
    });
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(status.unwrap(), Some(0), "the probe said: {stderr}");
    let before = before.expect("the probe reported ready");
    let stdout = String::from_utf8(stdout).unwrap();

    assert_eq!(value(&before, "online"), BOOT_MEMORY, "{before}");
    assert!(value(&before, "total") < BOOT_MEMORY, "{before}");
    assert_eq!(untouched, Some(0), "pages past the boot memory in use");

    let grown = stdout.lines().find(|line| line.starts_with("grown "));
    let grown = grown.unwrap_or_else(|| panic!("no growth in {stdout:?}"));
    assert_eq!(value(grown, "online"), DESKTOP_MEMORY, "{grown}");
    assert!(
        value(grown, "total") > DESKTOP_MEMORY - BOOT_MEMORY,
        "{grown}"
    );
    assert_eq!(value(&stdout, "filled"), 640, "{stdout}");
    // 640 MiB can't fit in the boot memory, so some of it is past it.
    let touched = touched.expect("the probe reported") * PAGE;
    assert!(
        touched > 128 * MIB,
        "{} MiB past the boot memory",
        touched / MIB
    );
}
