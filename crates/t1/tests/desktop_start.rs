//! A desktop's lazy start, on a real guest. No tier has a desktop yet, so
//! the machine comes from `boot::boot_desktop`, with `ap`'s own init, the
//! compositor as `t1::desktop` gives it, and a test client in the initramfs.
//! The harness is `desktop-probe`, which says what it does.

#![cfg(target_os = "linux")]

use ap::boot::{self, COMPOSITOR, DESKTOP_MEMORY, Guest, Input, Report};
use guest::protocol::{Exec, Start, ToGuest};
use std::fs;
use std::time::Duration;
use t1::{desktop, guest_binary, kernel, pattern};
use vmm::deadline::Deadline;
use vmm::gpu::{HEIGHT, WIDTH};
use vmm::initramfs::Entry;

/// A guard against a hang, far past the few seconds a boot takes.
const TIMEOUT: Duration = Duration::from_secs(60);
/// What SPEC.md's Run section gives every run's VM at boot.
const BOOT_MEMORY: usize = 512 << 20;

/// The value of `name` in a line of `name=value` words.
fn value(line: &str, name: &str) -> usize {
    line.split(' ')
        .find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("no {name} in {line:?}"))
}

/// The screen as red, green, and blue, with the pattern in a window of
/// `width` by `height` at the top left corner, and black around it.
fn screen_with_window(width: u32, height: u32) -> Vec<u8> {
    let mut screen = Vec::new();
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let [blue, green, red, _] = match x < width && y < height {
                true => pattern(x, y).to_le_bytes(),
                false => [0; 4],
            };
            screen.extend([red, green, blue]);
        }
    }
    screen
}

/// Where `seen` first differs from `expected`, as x and y.
fn first_difference(seen: &[u8], expected: &[u8]) -> Option<(usize, usize)> {
    assert_eq!(seen.len(), expected.len());
    let at = seen
        .iter()
        .zip(expected)
        .position(|(seen, drawn)| seen != drawn)?;
    Some((at / 3 % WIDTH as usize, at / 3 / WIDTH as usize))
}

/// The pixels of `png`, as red, green, and blue.
fn decoded(png: &[u8]) -> Vec<u8> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!((info.width, info.height), (WIDTH, HEIGHT));
    assert_eq!(info.color_type, png::ColorType::Rgb);
    pixels.truncate(info.buffer_size());
    pixels
}

// spec(OS): In the `desktop` tier, `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` name the display's socket, for the harness and for each command that `ap exec` runs.
// spec(OS): The `desktop` tier starts lazily: when a program in the guest first opens the display, on the first computer-use call, or when a window opens with `--gui`.
#[test]
fn the_init_starts_the_compositor_when_a_program_first_opens_the_display() {
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::ap()).unwrap();
    let probe = fs::read(guest_binary::build("desktop-probe")).unwrap();
    let client = fs::read(guest_binary::build("window-client")).unwrap();
    let compositor = desktop::compositor(COMPOSITOR);
    let mut files = vec![
        Entry::File {
            path: "desktop-probe",
            mode: 0o755,
            contents: &probe,
        },
        Entry::File {
            path: "window-client",
            mode: 0o755,
            contents: &client,
        },
    ];
    files.extend(compositor.iter().map(desktop::File::entry));
    let input = Input::new([-1, -1]);
    // A command beside the harness, as `ap exec` runs one, which the guest
    // runs once the harness has started.
    let exec = Exec {
        argv: vec![b"/desktop-probe".to_vec(), b"variables".to_vec()],
        terminal: None,
    };
    input.send_exec(1, &ToGuest::Exec(exec)).unwrap();
    let guest = Guest {
        kernel: (&image).into(),
        init: (&init).into(),
        files: &files,
        layers: Vec::new(),
        request: Some(ToGuest::Start(Start {
            argv: vec![b"/desktop-probe".to_vec()],
            env: Vec::new(),
            directory: b"/".to_vec(),
            shares: Vec::new(),
            files: Vec::new(),
            absent_files: Vec::new(),
            authority: Vec::new(),
            prompt: Some(b"go".to_vec()),
            terminal: None,
        })),
        deadline: Deadline::after(TIMEOUT),
        confine: false,
        input: Some(&input),
    };
    let (mut stdout, mut stderr, mut screen) = (Vec::new(), Vec::new(), None);
    let status = boot::boot_desktop(guest, &mut screen, |report| match report {
        Report::Stdout(bytes) => stdout.extend_from_slice(bytes),
        Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
        _ => {}
    });
    let stderr = String::from_utf8_lossy(&stderr);
    let marker = b"\nscreenshot ";
    let end = (stdout.windows(marker.len()))
        .position(|window| window == marker)
        .unwrap_or_else(|| panic!("{status:?}\n{}\n{stderr}", String::from_utf8_lossy(&stdout)));
    let (said, png) = stdout.split_at(end + 1);
    let said = String::from_utf8(said.to_vec()).unwrap();
    assert!(
        matches!(status, Ok(Some(0))),
        "{status:?}\n{said}\n{stderr}"
    );
    let lines: Vec<&str> = said.lines().collect();

    // The harness, and a command beside it, find the desktop's socket.
    let variables = "WAYLAND_DISPLAY=wayland-0 XDG_RUNTIME_DIR=/run/user/1000";
    assert_eq!(lines[0], format!("harness {variables}"), "{said}\n{stderr}");
    assert_eq!(lines[1], format!("exec {variables}"), "{said}\n{stderr}");
    let lines = &lines[2..];

    // Before any program opens the display, nothing runs it, and the
    // memory is what the guest booted with.
    let before = lines[0]
        .strip_prefix("before ")
        .unwrap_or_else(|| panic!("{said}\n{stderr}"));
    assert_eq!(value(before, "compositors"), 0, "{said}\n{stderr}");
    assert_eq!(value(before, "online"), BOOT_MEMORY, "{said}\n{stderr}");

    // The first program to open it gets its window, on the screen the host
    // reads, from the one compositor its connection started, with the
    // memory grown.
    assert_eq!(lines[1], "first shown 1280 300", "{said}\n{stderr}");
    let after = lines[2]
        .strip_prefix("after ")
        .unwrap_or_else(|| panic!("{said}\n{stderr}"));
    assert_eq!(value(after, "compositors"), 1, "{said}\n{stderr}");
    assert_eq!(value(after, "online"), DESKTOP_MEMORY, "{said}\n{stderr}");
    let (header, png) = png.split_at(png.iter().position(|byte| *byte == b'\n').unwrap() + 1);
    let header = String::from_utf8_lossy(header);
    let length = header.trim().strip_prefix("screenshot ").map(str::parse);
    assert_eq!(length, Some(Ok(png.len())), "{header}");
    assert_eq!(
        first_difference(&decoded(png), &screen_with_window(1280, 300)),
        None,
        "the first pixel of the screenshot that differs, as x and y"
    );

    // Once the compositor has ended, the next program to open the display
    // starts it again, and the screen shows that program's window alone.
    assert_eq!(lines[3], "second shown 640 200", "{said}\n{stderr}");
    let screen = screen.expect("the VMM's copy of the screen");
    assert_eq!(
        first_difference(&screen, &screen_with_window(640, 200)),
        None,
        "the first pixel of the last screen that differs, as x and y"
    );
}
