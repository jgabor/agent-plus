//! The compositor on a real guest's display, keyboard, and pointer. No tier
//! has a desktop yet, so the machine gets its devices from
//! `boot::boot_desktop`, and the compositor, as `t1::desktop` gives it, and
//! a test client come in the initramfs.

#![cfg(target_os = "linux")]

use ap::boot::{self, COMPOSITOR, Guest, Input, Report};
use guest::protocol::ToGuest;
use std::fs;
use std::time::Duration;
use t1::{desktop, guest_binary, kernel, pattern};
use vmm::deadline::Deadline;
use vmm::gpu::{HEIGHT, WIDTH};
use vmm::initramfs::Entry;
use vmm::input::{ABS_X, ABS_Y, BTN_LEFT, EV_ABS, EV_KEY, Event, Kind};

/// A guard against a hang, far past the few seconds a boot takes.
const TIMEOUT: Duration = Duration::from_secs(60);
const KEY_A: u16 = 30;

fn event(kind: u16, code: u16, value: i32) -> Event {
    Event { kind, code, value }
}

// spec(OS): **Screen.** The desktop is one screen of 1280 by 800 pixels, at scale 1.
// spec(OS): The compositor draws no panel, no wallpaper, and no window decorations of its own.
// spec(OS): A new window opens inside the screen, at the size it asks for, with each side no longer than the screen's.
// spec(OS): New windows open at the screen's top left corner.
#[test]
fn the_compositor_shows_a_window_on_the_guest_s_screen_and_gives_it_the_keyboard_and_pointer() {
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::build("compositor-init")).unwrap();
    let client = fs::read(guest_binary::build("window-client")).unwrap();
    let compositor = desktop::compositor(COMPOSITOR);
    let mut files = vec![Entry::File {
        path: "window-client",
        mode: 0o755,
        contents: &client,
    }];
    files.extend(compositor.iter().map(desktop::File::entry));
    let input = Input::new([-1, -1]);
    let guest = Guest {
        kernel: (&image).into(),
        init: (&init).into(),
        files: &files,
        layers: Vec::new(),
        request: Some(ToGuest::Run {
            argv: vec![b"window".to_vec()],
        }),
        deadline: Deadline::after(TIMEOUT),
        confine: false,
        input: Some(&input),
    };
    let (mut stdout, mut stderr, mut screen) = (Vec::new(), Vec::new(), None);
    let mut sent = false;
    let status = boot::boot_desktop(guest, &mut screen, |report| match report {
        Report::Stdout(bytes) => {
            stdout.extend_from_slice(bytes);
            // The window has the keyboard once the client says it's shown,
            // and the pointer goes where the window is.
            let shown = String::from_utf8_lossy(&stdout)
                .lines()
                .any(|line| line.starts_with("shown "));
            if shown && !sent {
                sent = true;
                input.send_events(Kind::Keyboard, &[event(EV_KEY, KEY_A, 1)]);
                input.send_events(Kind::Keyboard, &[event(EV_KEY, KEY_A, 0)]);
                let moved = [event(EV_ABS, ABS_X, 100), event(EV_ABS, ABS_Y, 50)];
                input.send_events(Kind::Pointer, &moved);
                input.send_events(Kind::Pointer, &[event(EV_KEY, BTN_LEFT, 1)]);
                input.send_events(Kind::Pointer, &[event(EV_KEY, BTN_LEFT, 0)]);
            }
        }
        Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
        _ => {}
    });
    let (stdout, stderr) = (
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr),
    );
    assert!(
        matches!(status, Ok(Some(0))),
        "{status:?}\nstdout: {stdout}\nstderr: {stderr}"
    );

    // The client asked for 1600 by 300, and the screen is 1280 wide.
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.first(), Some(&"shown 1280 300"), "{stdout}");
    // The keyboard and the pointer are two devices, read in any order.
    let said = |prefix: &str| -> Vec<&str> {
        (lines.iter().copied())
            .filter(|line| line.starts_with(prefix))
            .collect()
    };
    assert_eq!(said("key "), ["key 30 1", "key 30 0"], "{stdout}");
    assert_eq!(
        said("button "),
        ["button 272 1 at 100 50", "button 272 0 at 100 50"],
        "{stdout}"
    );

    // The window, at the screen's top left corner, and black around it.
    let screen = screen.expect("the VMM's copy of the screen");
    let mut expected = Vec::new();
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let [blue, green, red, _] = match y < 300 {
                true => pattern(x, y).to_le_bytes(),
                false => [0; 4],
            };
            expected.extend([red, green, blue]);
        }
    }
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
