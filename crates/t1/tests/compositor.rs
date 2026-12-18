//! The compositor on a real guest's display, keyboard, and pointer. No tier
//! has a desktop yet, so the machine gets its devices from
//! `boot::boot_desktop`, and the compositor, as `t1::desktop` gives it, and
//! a test client come in the initramfs.
//!
//! Its tests build guest programs with cargo, which reads the workspace.
//! Reads the whole tree.

#![cfg(target_os = "linux")]

use ap::boot::{self, COMPOSITOR, Guest, Input, Report};
use guest::protocol::ToGuest;
use std::fs;
use std::time::Duration;
use t1::{desktop, first_difference, guest_binary, kernel, screen_with_window};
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

/// Boots a guest that runs the compositor and `/window-client` with `args`,
/// and calls `heard` with each line the client prints, and the guest's
/// input. Returns what the client printed, once it is done, and the screen.
fn run(args: &[&str], mut heard: impl FnMut(&str, &Input)) -> (String, Vec<u8>) {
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
    let argv = ["window"].iter().chain(args);
    let guest = Guest {
        kernel: (&image).into(),
        init: (&init).into(),
        files: &files,
        layers: Vec::new(),
        request: Some(ToGuest::Run {
            argv: argv.map(|arg| arg.as_bytes().to_vec()).collect(),
        }),
        deadline: Deadline::after(TIMEOUT),
        confine: false,
        input: Some(&input),
    };
    let (mut stdout, mut stderr, mut screen) = (Vec::new(), Vec::new(), None);
    // How much of stdout `heard` has had, in whole lines.
    let mut had = 0;
    let status = boot::boot_desktop(guest, None, &mut screen, |report| match report {
        Report::Stdout(bytes) => {
            stdout.extend_from_slice(bytes);
            while let Some(end) = stdout[had..].iter().position(|byte| *byte == b'\n') {
                heard(&String::from_utf8_lossy(&stdout[had..had + end]), &input);
                had += end + 1;
            }
        }
        Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
        _ => {}
    });
    let (stdout, stderr) = (
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr),
    );
    assert!(
        matches!(status, Ok(Some(0))),
        "{status:?}\nstdout: {stdout}\nstderr: {stderr}"
    );
    (stdout, screen.expect("the VMM's copy of the screen"))
}

// spec(OS): **Screen.** The desktop is one screen of 1280 by 800 pixels, at scale 1.
// spec(OS): The compositor draws no panel, no wallpaper, and no window decorations of its own.
// spec(OS): A new window opens inside the screen, at the size it asks for, with each side no longer than the screen's.
// spec(OS): New windows open at the screen's top left corner.
#[test]
fn the_compositor_shows_a_window_on_the_guest_s_screen_and_gives_it_the_keyboard_and_pointer() {
    let (stdout, screen) = run(&[], |line, input| {
        // The window has the keyboard once the client says it's shown, and
        // the pointer goes where the window is.
        if line.starts_with("shown ") {
            input.send_events(Kind::Keyboard, &[event(EV_KEY, KEY_A, 1)]);
            input.send_events(Kind::Keyboard, &[event(EV_KEY, KEY_A, 0)]);
            let moved = [event(EV_ABS, ABS_X, 100), event(EV_ABS, ABS_Y, 50)];
            input.send_events(Kind::Pointer, &moved);
            input.send_events(Kind::Pointer, &[event(EV_KEY, BTN_LEFT, 1)]);
            input.send_events(Kind::Pointer, &[event(EV_KEY, BTN_LEFT, 0)]);
        }
    });

    // The client asked for 1600 by 300, and the screen is 1280 wide.
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.first(), Some(&"shown 1280 300"), "{stdout}");
    // The keyboard and the pointer are two devices, read in any order.
    let said = |prefix: &str| -> Vec<&str> {
        (lines.iter().copied())
            .filter(|line| line.starts_with(prefix))
            .collect()
    };
    // With no keymap kept, the desktop uses its default layout.
    assert_eq!(said("key "), ["key 30 1 a", "key 30 0 a"], "{stdout}");
    assert_eq!(
        said("button "),
        ["button 272 1 at 100 50", "button 272 0 at 100 50"],
        "{stdout}"
    );

    // The window, at the screen's top left corner, and black around it.
    assert_eq!(
        first_difference(&screen, &screen_with_window(WIDTH, 300)),
        None,
        "the first pixel that differs, as x and y"
    );
}

// spec(OS): A new window opens inside the screen, at the size it asks for, with each side no longer than the screen's.
#[test]
fn a_window_that_grows_past_the_screen_keeps_the_side_it_was_limited_on() {
    // The client asks for 1600 by 300, and is limited to the screen's
    // width. Then it asks for 1600 by 1000, and grows on the side it has.
    let (stdout, screen) = run(&["grow", "1600", "1000"], |_, _| {});
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        ["shown 1280 300", "configure 1280 800", "shown 1280 800"],
    );
    assert_eq!(
        first_difference(&screen, &screen_with_window(WIDTH, HEIGHT)),
        None,
        "the first pixel that differs, as x and y"
    );
}

// spec(OS): A window's popups, such as its menus and tooltips, show over it, where its app puts them.
#[test]
fn the_compositor_shows_a_window_s_popup_where_it_puts_it_and_what_was_under_where_it_was() {
    // The popup opens at the window's top left corner, and moves to where
    // it reaches past the window's bottom.
    let (x, y, width, height) = (1000, 250, 200, 100);
    let place = [x, y, width, height].map(|number: u32| number.to_string());
    let args = ["popup", &place[0], &place[1], &place[2], &place[3]];
    let (stdout, screen) = run(&args, |_, _| {});
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        [
            "shown 1280 300".to_owned(),
            format!("popup 0 0 {width} {height}"),
            format!("popup {x} {y} {width} {height}"),
        ],
    );

    // The window shows again where the popup was, and the popup, the
    // pattern's inverse, where it went.
    let mut expected = screen_with_window(WIDTH, 300);
    for row in 0..height {
        for column in 0..width {
            let [blue, green, red, _] = (t1::pattern(column, row) ^ 0x00ff_ffff).to_le_bytes();
            let at = (((y + row) * WIDTH + x + column) * 3) as usize;
            expected[at..at + 3].copy_from_slice(&[red, green, blue]);
        }
    }
    assert_eq!(
        first_difference(&screen, &expected),
        None,
        "the first pixel that differs, as x and y"
    );
}
