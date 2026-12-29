//! A desktop run's memory, on a real guest. The VMM maps all the memory the
//! desktop can grow to from the start, and the guest boots with 512 MiB of
//! it, like any run. No tier has a desktop yet, so the machine comes from
//! `boot::boot_desktop`, and the probe grows the memory as the init will
//! when the desktop starts.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

use ap::boot::{self, DESKTOP_MEMORY, Guest, Report};
use guest::protocol::ToGuest;
#[cfg(target_os = "linux")]
use std::ffi::c_void;
use std::fs;
use std::time::Duration;
use t1::{guest_binary, kernel, value};
#[cfg(target_os = "linux")]
use vmm::boot::{COMMAND_LINE_ADDRESS, START_INFO_ADDRESS, START_INFO_MAGIC};
use vmm::deadline::Deadline;

/// A guard against a hang, far past the slowest run seen. The guest fills
/// 640 MiB, which takes seconds where the host is a VM itself, and a run on a
/// busy one has passed a minute.
const TIMEOUT: Duration = Duration::from_secs(600);
/// What SPEC.md's Run section gives every run's VM at boot.
const BOOT_MEMORY: usize = 512 << 20;
#[cfg(target_os = "linux")]
const MIB: usize = 1 << 20;
#[cfg(target_os = "linux")]
const PAGE: usize = 4096;
#[cfg(target_os = "linux")]
const HUGE_PAGE: usize = 2 << 20;
/// How the command line that `ap` gives the kernel starts.
#[cfg(target_os = "linux")]
const COMMAND_LINE_START: &[u8] = b"console=ttyS0 ";

/// Whether the page at `address` is in memory.
#[cfg(target_os = "linux")]
fn resident(pages: &[u8], start: usize, address: usize) -> bool {
    pages[(address - start) / PAGE] & 1 == 1
}

/// The pages in memory of the `len` bytes at `start`, which are mapped.
#[cfg(target_os = "linux")]
fn in_memory(start: usize, len: usize) -> Vec<u8> {
    let mut pages = vec![0_u8; len.div_ceil(PAGE)];
    // SAFETY: the range is mapped, and `pages` has a byte for each page.
    let result = unsafe { libc::mincore(start as *mut c_void, len, pages.as_mut_ptr().cast()) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    pages
}

/// The start of the guest's memory of `size` bytes in this process. A
/// mapping can merge with its neighbours, so this looks for what the loader
/// wrote, and reads only pages in memory, so it touches no page of its own.
#[cfg(target_os = "linux")]
fn guest_memory(size: usize) -> usize {
    let maps = fs::read_to_string("/proc/self/maps").unwrap();
    let mut found = Vec::new();
    for line in maps.lines() {
        let mut fields = line.split(' ');
        let (Some(range), Some("rw-p")) = (fields.next(), fields.next()) else {
            continue;
        };
        let (start, end) = range.split_once('-').unwrap();
        let start = usize::from_str_radix(start, 16).unwrap();
        let end = usize::from_str_radix(end, 16).unwrap();
        if end - start < size {
            continue;
        }
        let pages = in_memory(start, end - start);
        for base in (start..=end - size).step_by(PAGE) {
            let (info, line) = (
                base + START_INFO_ADDRESS as usize,
                base + COMMAND_LINE_ADDRESS as usize,
            );
            if !resident(&pages, start, info) || !resident(&pages, start, line) {
                continue;
            }
            // SAFETY: both pages are mapped and in memory, and the vCPU
            // that could write them waits while this runs on its thread.
            let (magic, command) = unsafe {
                (
                    std::slice::from_raw_parts(info as *const u8, 4),
                    std::slice::from_raw_parts(line as *const u8, COMMAND_LINE_START.len()),
                )
            };
            if magic == START_INFO_MAGIC.to_le_bytes() && command == COMMAND_LINE_START {
                found.push(base);
            }
        }
    }
    assert_eq!(found.len(), 1, "the guest's memory, once: {found:x?}");
    found[0]
}

/// The pages of the guest's memory of `size` bytes, past its first `boot`
/// bytes, that are in memory. When the mapping doesn't start on a huge page,
/// one can hold the end of the boot memory and the start of what follows,
/// so the count starts at the next huge page.
#[cfg(target_os = "linux")]
fn resident_past(size: usize, boot: usize) -> usize {
    let start = guest_memory(size);
    let from = (start + boot).next_multiple_of(HUGE_PAGE);
    let pages = in_memory(from, start + size - from);
    pages.iter().filter(|page| **page & 1 == 1).count()
}

// spec(Run): In the `desktop` tier, the VM's memory grows when the desktop starts, and not before.
#[test]
fn a_desktop_s_memory_grows_when_the_init_grows_it_and_not_before() {
    let _vm = t1::one_vm();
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
    #[cfg(target_os = "linux")]
    let (mut untouched, mut touched) = (None, None);
    let status = boot::boot_desktop(guest, None, &mut None, |report| match report {
        // The guest waits for its request until this returns.
        Report::Ready(memory) => {
            before = Some(memory.to_owned());
            #[cfg(target_os = "linux")]
            {
                untouched = Some(resident_past(DESKTOP_MEMORY, BOOT_MEMORY));
            }
        }
        // The guest has filled its memory, and the VM is still up.
        Report::Stdout(bytes) => {
            stdout.extend_from_slice(bytes);
            #[cfg(target_os = "linux")]
            {
                touched = Some(resident_past(DESKTOP_MEMORY, BOOT_MEMORY));
            }
        }
        Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
        Report::Exec(..) | Report::ExecTook(_) | Report::Open(_) | Report::Call(..) => {}
    });
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(status.unwrap(), Some(0), "the probe said: {stderr}");
    let before = before.expect("the probe reported ready");
    let stdout = String::from_utf8(stdout).unwrap();

    assert_eq!(value(&before, "online"), BOOT_MEMORY, "{before}");
    assert!(value(&before, "total") < BOOT_MEMORY, "{before}");
    #[cfg(target_os = "linux")]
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
    #[cfg(target_os = "linux")]
    {
        let touched = touched.expect("the probe reported") * PAGE;
        assert!(
            touched > 128 * MIB,
            "{} MiB past the boot memory",
            touched / MIB
        );
    }
}
