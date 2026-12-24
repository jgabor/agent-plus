//! The desktop's devices, on a real guest whose kernel drives them. No tier
//! has a desktop yet, so the machine gets its display, keyboard, and pointer
//! from `boot::boot_desktop`, which only these checks call.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "linux")]

use ap::boot::{self, Guest, Input, Report};
use ap::window;
use guest::protocol::{Button, Computer, Point, ToGuest, ToHost};
use std::fs;
use std::os::unix::fs::FileExt;
use std::time::Duration;
use t1::{first_difference, guest_binary, kernel, pattern};
use vmm::deadline::Deadline;
use vmm::gpu::{
    HEIGHT, MOTION_HINT_BUFFER_BYTES, MotionHint, SHARED_BYTES, SHARED_HINTS_BYTES, Shared, WIDTH,
    encode_motion_hints, read_shared_hints,
};
use vmm::initramfs::Entry;
use vmm::input::{ABS_X, ABS_Y, BTN_LEFT, EV_ABS, EV_KEY, EV_REL, Event, Kind, REL_WHEEL};

/// A guard against a hang, far past the few seconds a boot takes.
const TIMEOUT: Duration = Duration::from_secs(60);

fn encoded(message: &ToHost) -> Vec<u8> {
    let mut bytes = Vec::new();
    message.write(&mut bytes).unwrap();
    bytes
}

// spec(OS): The pixel-level tools, which are for screenshots, the pointer, the keyboard, and scrolling, work outside the guest: a screenshot comes from the guest's framebuffer, and input goes through virtual keyboard and pointer devices.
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
    let status = boot::boot_desktop(guest, None, &mut screen, |report| {
        if let Report::Stderr(bytes) = report {
            stderr.extend_from_slice(bytes);
        }
    });
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(status.unwrap(), Some(0), "the probe said: {stderr}");
    let screen = screen.expect("the VMM's copy of the screen");
    assert_eq!(
        first_difference(&screen, &expected),
        None,
        "the first pixel that differs, as x and y"
    );
}

fn event(kind: u16, code: u16, value: i32) -> Event {
    Event { kind, code, value }
}

// spec(OS): The pixel-level tools, which are for screenshots, the pointer, the keyboard, and scrolling, work outside the guest: a screenshot comes from the guest's framebuffer, and input goes through virtual keyboard and pointer devices.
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
    let status = boot::boot_desktop(guest, None, &mut None, |report| match report {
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

fn at(x: u16, y: u16) -> Point {
    Point { x, y }
}

/// What the probe said of each request, as its module says, after the
/// events it read: the PNG, or the reason for a refusal.
fn answers(mut stdout: &[u8]) -> Vec<Result<Vec<u8>, String>> {
    let mut answers = Vec::new();
    while !stdout.is_empty() {
        let end = stdout.iter().position(|byte| *byte == b'\n').unwrap();
        let line = String::from_utf8(stdout[..end].to_vec()).unwrap();
        stdout = &stdout[end + 1..];
        if let Some(len) = line.strip_prefix("Agent+ done ") {
            let (png, rest) = stdout.split_at(len.parse().unwrap());
            answers.push(Ok(png.to_vec()));
            stdout = rest;
        } else {
            let reason = line.strip_prefix("Agent+ refused ");
            answers.push(Err(reason.unwrap_or(&line).to_owned()));
        }
    }
    answers
}

// spec(OS): The pixel-level tools, which are for screenshots, the pointer, the keyboard, and scrolling, work outside the guest: a screenshot comes from the guest's framebuffer, and input goes through virtual keyboard and pointer devices.
// spec(OS): The tools' coordinates are screen pixels, counted from the top left corner.
#[test]
fn the_host_carries_out_each_pixel_level_tool_on_the_guest_s_devices() {
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::build("guest-probe")).unwrap();
    let (mut drawn, mut expected_screen) = (Vec::new(), Vec::new());
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let [blue, green, red, unused] = pattern(x, y).to_le_bytes();
            drawn.extend([blue, green, red, unused]);
            expected_screen.extend([red, green, blue]);
        }
    }
    let requests = [
        Computer::Screenshot,
        Computer::PointerMove(at(100, 200)),
        Computer::Click {
            at: at(101, 201),
            button: Button::Right,
            count: 2,
        },
        Computer::Drag {
            from: at(10, 20),
            to: at(1279, 799),
        },
        Computer::Scroll {
            at: at(0, 0),
            dx: -2,
            dy: 3,
        },
        Computer::Key("ctrl+L".to_owned()),
        Computer::Type("Hi!\n".to_owned()),
        Computer::PointerMove(at(1280, 0)),
        Computer::Scroll {
            at: at(0, 800),
            dx: 0,
            dy: 1,
        },
        Computer::Click {
            at: at(1, 1),
            button: Button::Left,
            count: 0,
        },
        Computer::Key("ctrl+nosuchkey".to_owned()),
        Computer::Type("café".to_owned()),
    ];
    let asked: Vec<u8> = (requests.iter())
        .flat_map(|request| encoded(&ToHost::Computer(request.clone())))
        .collect();
    let before = encoded(&ToHost::Ready(b"probe".to_vec()));
    let after = encoded(&ToHost::Exited(0));
    // The pointer makes 12 reports, and the keyboard 18.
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
            path: "input",
            mode: 0o644,
            contents: b"30\n",
        },
        Entry::File {
            path: "computer",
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
            argv: vec![b"draw".to_vec()],
        }),
        deadline: Deadline::after(TIMEOUT),
        confine: false,
        input: Some(&input),
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let status = boot::boot_desktop(guest, None, &mut None, |report| match report {
        Report::Stdout(bytes) => stdout.extend_from_slice(bytes),
        Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
        _ => {}
    });
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(status.unwrap(), Some(0), "the probe said: {stderr}");

    let first_answer = stdout.windows(12).position(|seen| seen == b"Agent+ done ");
    let (events, answered) = stdout.split_at(first_answer.expect("no answers"));
    let answered = answers(answered);
    let done = |count| vec![Ok(Vec::new()); count];
    let refused = |reason: &str| Err(reason.to_owned());
    let mut expected: Vec<Result<Vec<u8>, String>> = vec![Ok(Vec::new())];
    expected.extend(done(6));
    expected.extend([
        refused("(1280, 0) is outside the 1280 by 800 screen"),
        refused("(0, 800) is outside the 1280 by 800 screen"),
        refused("a click's count is 1, 2, or 3, not 0"),
        refused("no key is named \"nosuchkey\""),
        refused("no key"),
    ]);
    let screenshot = answered.first().cloned();
    let without_png: Vec<_> = (answered.into_iter())
        .map(|answer| answer.map(|_| Vec::new()))
        .collect();
    assert_eq!(without_png, expected);

    let png = screenshot.unwrap().unwrap();
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!((info.width, info.height), (WIDTH, HEIGHT));
    assert_eq!(info.color_type, png::ColorType::Rgb);
    assert_eq!(
        first_difference(&pixels, &expected_screen),
        None,
        "the first pixel that differs, as x and y"
    );

    let events = String::from_utf8(events.to_vec()).unwrap();
    let read = |device: &str| -> Vec<&str> {
        let prefix = format!("Agent+ {device} ");
        (events.lines())
            .filter_map(|line| line.strip_prefix(&prefix))
            .collect()
    };
    let syn = "0 0 0";
    let key = |code: u16, value: i32| format!("1 {code} {value}");
    let mut keyboard = Vec::new();
    // `ctrl+L` is Ctrl, Shift, and L, then `Hi!` and a newline.
    let presses = [
        (29, 1),
        (42, 1),
        (38, 1),
        (38, 0),
        (42, 0),
        (29, 0),
        (42, 1),
        (35, 1),
        (35, 0),
        (42, 0),
        (23, 1),
        (23, 0),
        (42, 1),
        (2, 1),
        (2, 0),
        (42, 0),
        (28, 1),
        (28, 0),
    ];
    for (code, value) in presses {
        keyboard.extend([key(code, value), syn.to_owned()]);
    }
    assert_eq!(read("keyboard"), keyboard, "{events}");
    assert_eq!(
        read("pointer"),
        [
            // The move.
            "3 0 100", "3 1 200", syn, // The double click with the right button.
            "3 0 101", "3 1 201", syn, "1 273 1", syn, "1 273 0", syn, "1 273 1", syn, "1 273 0",
            syn, // The drag, from near the top left to the bottom right pixel.
            "3 0 10", "3 1 20", syn, "1 272 1", syn, "3 0 1279", "3 1 799", syn, "1 272 0", syn,
            // The scroll at the top left, 2 steps left and 3 down.
            "3 0 0", "3 1 0", syn, "2 6 -2", "2 8 -3", syn,
        ],
        "{events}"
    );
}

#[test]
fn a_motion_hint_from_the_guest_reaches_the_host_shared_mailbox() {
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::build("guest-probe")).unwrap();
    let (_host_screen, sharing) = window::Screen::new().unwrap();
    let hints_file = sharing.file.try_clone().unwrap();
    let shared = Shared::new(&sharing.file, sharing.damage).unwrap();

    let drawn = vec![0x40_u8; SHARED_BYTES];
    let expected_hint = MotionHint {
        x: 128,
        y: 64,
        width: 512,
        height: 320,
        dx: 0,
        dy: -24,
    };
    let mut encoded_hints = [0u8; MOTION_HINT_BUFFER_BYTES];
    encode_motion_hints(&[expected_hint], &mut encoded_hints);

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
            path: "hints",
            mode: 0o644,
            contents: &encoded_hints,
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
    let status = boot::boot_desktop(guest, Some(shared), &mut screen, |report| {
        if let Report::Stderr(bytes) = report {
            stderr.extend_from_slice(bytes);
        }
    });
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(status.unwrap(), Some(0), "the probe said: {stderr}");

    #[repr(C, align(4))]
    struct AlignedPage([u8; SHARED_HINTS_BYTES]);
    let mut page = AlignedPage([0u8; SHARED_HINTS_BYTES]);
    hints_file
        .read_exact_at(&mut page.0, SHARED_BYTES as u64)
        .unwrap();
    let mut last_seq = 0;
    assert_eq!(
        read_shared_hints(&page.0, &mut last_seq),
        Some(vec![expected_hint])
    );
}
