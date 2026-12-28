//! A desktop's lazy start, on a real guest. No tier has a desktop yet, so
//! the machine comes from `boot::boot_desktop`, with `ap`'s own init and a
//! test client in the initramfs, and the compositor as `t1::desktop` gives
//! it, unless a check leaves it out or puts the probe in its place. The
//! harness is `desktop-probe`, which says what it does.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "linux")]

use ap::boot::{self, COMPOSITOR, DESKTOP_MEMORY, Error, Guest, Input, Report};
use guest::protocol::{Exec, Start, ToGuest};
use std::fs;
use std::time::Duration;
use t1::{desktop, first_difference, guest_binary, kernel, screen_with_window, value};
use vmm::deadline::Deadline;
use vmm::gpu::{HEIGHT, WIDTH};
use vmm::initramfs::Entry;

/// A guard against a hang, far past the few seconds a boot takes.
const TIMEOUT: Duration = Duration::from_secs(60);
/// What SPEC.md's Run section gives every run's VM at boot.
const BOOT_MEMORY: usize = 512 << 20;

/// What a desktop machine did, once it ended.
struct Booted {
    status: Result<Option<u8>, Error>,
    stdout: Vec<u8>,
    stderr: String,
    screen: Option<Vec<u8>>,
}

/// What a desktop machine has at [`COMPOSITOR`].
enum Compositor {
    /// The compositor, as `t1::desktop` gives it.
    Ours,
    /// Nothing, so it fails to start.
    Missing,
    /// `desktop-probe`, which stands in for it as the probe says.
    Probe,
    /// The compositor, with `desktop-probe` in XWayland's place, as the
    /// probe says.
    GatedXwayland,
}

/// Boots a desktop with `compositor`, and starts `desktop-probe` as the
/// harness with `args`. `input` gets what the host sends the run.
fn boot(compositor: Compositor, args: &[&str], input: &Input) -> Booted {
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::ap()).unwrap();
    let probe = fs::read(guest_binary::build("desktop-probe")).unwrap();
    let client = fs::read(guest_binary::build("window-client")).unwrap();
    let x11 = fs::read(guest_binary::build("x11-client")).unwrap();
    let ours = match compositor {
        Compositor::Ours | Compositor::GatedXwayland => desktop::compositor(COMPOSITOR),
        Compositor::Missing | Compositor::Probe => Vec::new(),
    };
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
        Entry::File {
            path: "x11-client",
            mode: 0o755,
            contents: &x11,
        },
    ];
    let gated = matches!(compositor, Compositor::GatedXwayland);
    files.extend(ours.iter().map(|file| match file.entry() {
        Entry::File {
            path: "usr/bin/Xwayland",
            mode,
            contents,
        } if gated => Entry::File {
            path: "usr/bin/Xwayland-behind-the-gate",
            mode,
            contents,
        },
        entry => entry,
    }));
    if gated {
        files.push(Entry::File {
            path: "usr/bin/Xwayland",
            mode: 0o755,
            contents: &probe,
        });
    }
    if let Compositor::Probe = compositor {
        files.push(Entry::File {
            path: COMPOSITOR.trim_start_matches('/'),
            mode: 0o755,
            contents: &probe,
        });
    }
    let mut argv = vec![b"/desktop-probe".to_vec()];
    argv.extend(args.iter().map(|arg| arg.as_bytes().to_vec()));
    let guest = Guest {
        kernel: (&image).into(),
        init: (&init).into(),
        files: &files,
        layers: Vec::new(),
        request: Some(ToGuest::Start(Start {
            argv,
            env: Vec::new(),
            directory: b"/".to_vec(),
            shares: Vec::new(),
            files: Vec::new(),
            absent_files: Vec::new(),
            authority: Vec::new(),
            transcripts: None,
            servers: None,
            session_files: None,
            replay: None,
            prompt: Some(b"go".to_vec()),
            terminal: None,
        })),
        deadline: Deadline::after(TIMEOUT),
        confine: false,
        input: Some(input),
    };
    let (mut stdout, mut stderr, mut screen) = (Vec::new(), Vec::new(), None);
    let status = boot::boot_desktop(guest, None, &mut screen, |report| match report {
        Report::Stdout(bytes) => stdout.extend_from_slice(bytes),
        Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
        _ => {}
    });
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    Booted {
        status,
        stdout,
        stderr,
        screen,
    }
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

// spec(OS): In the `desktop` tier, `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` name the display's socket, and `DISPLAY` names `:0`, its display for X11 apps, for the harness and for each command that `ap exec` runs.
// spec(OS): The `desktop` tier starts lazily: when a program in the guest first opens the display, on the first computer-use call, or when a window opens with `--gui`.
// spec(OS): When the compositor ends, the next program that opens the display, over Wayland or X11, starts it again.
// spec(OS): | `click` | `x`, `y`, and optionally `button` (`left`, `middle`, or `right`, `left` by default) and `count` (1 by default, 2 for a double click, or 3 for a triple click) | Moves the pointer there and clicks |
// spec(OS): **Settled results.** An action returns once the screen has stopped changing, which is when the compositor has drawn nothing new for 250 milliseconds.
#[test]
fn the_init_starts_the_compositor_when_a_program_first_opens_the_display() {
    let input = Input::new([-1, -1]);
    // A command beside the harness, as `ap exec` runs one, which the guest
    // runs once the harness has started.
    let beside = Exec {
        argv: vec![b"/desktop-probe".to_vec(), b"variables".to_vec()],
        terminal: None,
    };
    input.send_exec(1, &ToGuest::Exec(beside)).unwrap();
    let booted = boot(Compositor::Ours, &[], &input);
    let (status, stderr, stdout) = (booted.status, booted.stderr, booted.stdout);
    let marker = b"\nscreenshot ";
    let end = (stdout.windows(marker.len()))
        .position(|window| window == marker)
        .unwrap_or_else(|| {
            let stdout = String::from_utf8_lossy(&stdout);
            panic!("{status:?}\n{stdout}\n{stderr}")
        });
    let (said, png) = stdout.split_at(end + 1);
    let said = String::from_utf8(said.to_vec()).unwrap();
    assert!(
        matches!(status, Ok(Some(0))),
        "{status:?}\n{said}\n{stderr}"
    );
    let lines: Vec<&str> = said.lines().collect();

    // The harness, and a command beside it, find the desktop's socket.
    let variables = "WAYLAND_DISPLAY=wayland-0 XDG_RUNTIME_DIR=/run/user/1000 DISPLAY=:0";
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

    // The compositor flushes only what it draws anew, so a window that
    // draws nothing for the pointer leaves the screen settled.
    assert_eq!(lines[3], "moved settled", "{said}\n{stderr}");

    // Once the compositor has ended, an X11 app's connection starts it
    // again, and so does the next program to open the display after that,
    // and the screen shows that program's window alone.
    let named = lines[4].strip_prefix("x11 window ").map(str::parse::<u32>);
    assert!(matches!(named, Some(Ok(_))), "{said}\n{stderr}");
    assert_eq!(lines[5], "second shown 640 200", "{said}\n{stderr}");

    // The kernel reports only an axis that changes, so no event tells this
    // compositor where the pointer already was. A click there lands there.
    assert_eq!(
        lines[6..],
        [
            "second button 272 1 at 100 50",
            "second button 272 0 at 100 50"
        ],
        "{said}\n{stderr}"
    );
    let screen = booted.screen.expect("the VMM's copy of the screen");
    assert_eq!(
        first_difference(&screen, &screen_with_window(640, 200)),
        None,
        "the first pixel of the last screen that differs, as x and y"
    );
}

// spec(OS): A program that opens the display, over Wayland or X11, while the compositor fails to start is refused.
#[test]
fn a_program_that_opens_the_display_is_refused_when_the_compositor_fails_to_start() {
    let booted = boot(Compositor::Missing, &["alone"], &Input::new([-1, -1]));
    let said = String::from_utf8_lossy(&booted.stdout);
    let (status, stderr) = (booted.status, booted.stderr);
    assert!(
        matches!(status, Ok(Some(0))),
        "{status:?}\n{said}\n{stderr}"
    );
    // The client connects, and panics when the compositor's socket hangs up
    // on it. It says "the compositor's socket" only when it can't connect.
    assert!(!stderr.contains("the compositor's socket"), "{stderr}");
    // The X11 client's connection started the compositor, so it found X11's
    // socket, and was reset, where with no socket it would have looked for
    // the display over TCP.
    assert!(!stderr.contains("lookup address"), "{stderr}");
    assert_eq!(said, "x11 2\nclient 101\n", "{stderr}");
}

/// Boots a desktop with `compositor`, has `desktop-probe` do `what`, and
/// checks that it says `expected`.
#[track_caller]
fn check_says(compositor: Compositor, what: &str, expected: &str) {
    let booted = boot(compositor, &[what], &Input::new([-1, -1]));
    let said = String::from_utf8_lossy(&booted.stdout);
    let (status, stderr) = (booted.status, booted.stderr);
    assert!(
        matches!(status, Ok(Some(0))),
        "{status:?}\n{said}\n{stderr}"
    );
    assert_eq!(said, expected, "{stderr}");
}

// Smithay starts a thread to wait for XWayland's end, and panics when it
// can't. The probe sees XWayland end before it opens the window.
#[test]
fn the_compositor_serves_on_when_xwayland_ends_and_no_thread_can_start() {
    check_says(
        Compositor::Ours,
        "no-thread-as-x11-ends",
        "client shown 1280 300\nsame compositor\n",
    );
}

// Smithay starts a thread to read what X says, and panics when it can't.
// The X11 app's connection is refused once XWayland has ended, which it does
// only after the compositor has found it ready.
#[test]
fn the_compositor_serves_on_when_xwayland_starts_and_no_thread_can_start() {
    check_says(
        Compositor::GatedXwayland,
        "no-thread-as-x11-starts",
        "x11 2\nclient shown 1280 300\nsame compositor\n",
    );
}

// The kernel gives the init the console's terminal as its standard streams.
// The serial port never interrupts, so the terminal never drains, and once a
// page has gone there in all, the next write waits for good. XWayland's
// keymap compiler warns on its standard error each time it starts, more on
// some hosts than others, so the compositor's standard error must go
// somewhere that never fills.
#[test]
fn a_compositor_that_writes_more_than_the_console_holds_still_answers() {
    let booted = boot(Compositor::Probe, &["noisy"], &Input::new([-1, -1]));
    let said = String::from_utf8_lossy(&booted.stdout);
    let (status, stderr) = (booted.status, booted.stderr);
    assert!(
        matches!(status, Ok(Some(0))),
        "{status:?}\n{said}\n{stderr}"
    );
    assert_eq!(said, "compositor wrote 65536\n", "{stderr}");
}
