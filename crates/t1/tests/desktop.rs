//! The desktop's devices, on a real guest whose kernel drives them. No tier
//! has a desktop yet, so the machine gets its display, keyboard, and pointer
//! from `boot::boot_desktop`, which only these checks call.

#![cfg(target_os = "linux")]

use ap::boot::{self, Guest, Input, Report};
use guest::protocol::{ToGuest, ToHost};
use std::fs;
use std::time::Duration;
use t1::{guest_binary, kernel};
use vmm::deadline::Deadline;
use vmm::gpu::{HEIGHT, WIDTH};
use vmm::initramfs::Entry;
use vmm::input::{ABS_X, ABS_Y, BTN_LEFT, EV_ABS, EV_KEY, EV_REL, Event, Kind, REL_WHEEL};

/// A guard against a hang, far past the few seconds a boot takes.
const TIMEOUT: Duration = Duration::from_secs(60);

fn encoded(message: &ToHost) -> Vec<u8> {
    let mut bytes = Vec::new();
    message.write(&mut bytes).unwrap();
    bytes
}

/// A pixel that differs from its neighbours in every channel, so that a
/// pixel out of place, a row out of step, or channels in the wrong order
/// all show.
fn pattern(x: u32, y: u32) -> u32 {
    (x.wrapping_mul(0x9e37_79b9) ^ y.wrapping_mul(0x85eb_ca6b)) & 0x00ff_ffff
}

// spec(OS): Screenshots come from the guest's framebuffer, and input goes through virtual keyboard and pointer devices, so capture and input happen outside the guest.
#[test]
fn a_screen_the_guest_draws_and_flushes_is_the_vmm_s_copy() {
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::build("guest-probe")).unwrap();
    // XRGB8888, as the probe hands it to its dumb buffer, and as red, green,
    // and blue, as the VMM keeps it.
    let (mut drawn, mut expected) = (Vec::new(), Vec::new());
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let [blue, green, red, unused] = pattern(x, y).to_le_bytes();
            drawn.extend([blue, green, red, unused]);
            expected.extend([red, green, blue]);
        }
    }
    let before = encoded(&ToHost::Ready(b"probe".to_vec()));
    let after = encoded(&ToHost::Exited(0));
    let files = [
        Entry::File {
            path: "before",
            mode: 0o644,
            contents: &before,
        },
        Entry::File {
            path: "await-run",
            mode: 0o644,
            contents: b"",
        },
        Entry::File {
            path: "draw",
            mode: 0o644,
            contents: &drawn,
        },
        Entry::File {
            path: "after",
            mode: 0o644,
            contents: &after,
        },
    ];
    let guest = Guest {
        kernel: (&image).into(),
        init: (&init).into(),
        files: &files,
        layers: Vec::new(),
        request: Some(ToGuest::Run {
            argv: vec![b"draw".to_vec()],
        }),
        deadline: Deadline::after(TIMEOUT),
        confine: false,
        input: None,
    };
    let mut screen = None;
    let mut stderr = Vec::new();
    let status = boot::boot_desktop(guest, &mut screen, |report| {
        if let Report::Stderr(bytes) = report {
            stderr.extend_from_slice(bytes);
        }
    });
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(status.unwrap(), Some(0), "the probe said: {stderr}");
    let screen = screen.expect("the VMM's copy of the screen");
    assert_eq!(screen.len(), expected.len());
    let first = screen
        .iter()
        .zip(&expected)
        .position(|(seen, drawn)| seen != drawn);
    assert_eq!(
        first.map(|at| (at / 3 % WIDTH as usize, at / 3 / WIDTH as usize)),
        None,
        "the first pixel that differs, as x and y"
    );
}

fn event(kind: u16, code: u16, value: i32) -> Event {
    Event { kind, code, value }
}

// spec(OS): Screenshots come from the guest's framebuffer, and input goes through virtual keyboard and pointer devices, so capture and input happen outside the guest.
#[test]
fn the_guest_reads_what_the_host_sends_its_keyboard_and_pointer() {
    const KEY_A: u16 = 30;
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::build("guest-probe")).unwrap();
    let before = encoded(&ToHost::Ready(b"probe".to_vec()));
    let after = encoded(&ToHost::Exited(0));
    let opened = encoded(&ToHost::Stdout(b"opened".to_vec()));
    // A key press, a move, a click's press and release, and a wheel step.
    let mut asked = b"5\n".to_vec();
    asked.extend(&opened);
    let files = [
        Entry::File {
            path: "before",
            mode: 0o644,
            contents: &before,
        },
        Entry::File {
            path: "await-run",
            mode: 0o644,
            contents: b"",
        },
        Entry::File {
            path: "input",
            mode: 0o644,
            contents: &asked,
        },
        Entry::File {
            path: "after",
            mode: 0o644,
            contents: &after,
        },
    ];
    let input = Input::new([-1, -1]);
    let guest = Guest {
        kernel: (&image).into(),
        init: (&init).into(),
        files: &files,
        layers: Vec::new(),
        request: Some(ToGuest::Run {
            argv: vec![b"input".to_vec()],
        }),
        deadline: Deadline::after(TIMEOUT),
        confine: false,
        input: Some(&input),
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let status = boot::boot_desktop(guest, &mut None, |report| match report {
        // Only an open device gets events, so the host waits for the probe.
        Report::Stdout(b"opened") => {
            input.send_events(Kind::Keyboard, &[event(EV_KEY, KEY_A, 1)]);
            let moved = [event(EV_ABS, ABS_X, 640), event(EV_ABS, ABS_Y, 400)];
            input.send_events(Kind::Pointer, &moved);
            input.send_events(Kind::Pointer, &[event(EV_KEY, BTN_LEFT, 1)]);
            input.send_events(Kind::Pointer, &[event(EV_KEY, BTN_LEFT, 0)]);
            input.send_events(Kind::Pointer, &[event(EV_REL, REL_WHEEL, -1)]);
        }
        Report::Stdout(bytes) => stdout.extend_from_slice(bytes),
        Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
        _ => {}
    });
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(status.unwrap(), Some(0), "the probe said: {stderr}");
    let stdout = String::from_utf8(stdout).unwrap();
    let read = |device: &str| -> Vec<&str> {
        let prefix = format!("Agent+ {device} ");
        (stdout.lines())
            .filter_map(|line| line.strip_prefix(&prefix))
            .collect()
    };
    assert_eq!(read("keyboard"), ["1 30 1", "0 0 0"], "{stdout}");
    assert_eq!(
        read("pointer"),
        [
            "3 0 640", "3 1 400", "0 0 0", "1 272 1", "0 0 0", "1 272 0", "0 0 0", "2 8 -1",
            "0 0 0",
        ],
        "{stdout}"
    );
    assert_eq!(stdout.lines().count(), 11, "{stdout}");
}
