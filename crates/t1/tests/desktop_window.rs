//! `ap run --gui`'s window on a real guest. No tier has a desktop yet, so
//! the machine comes from `boot::boot_desktop`, with `ap`'s own init, the
//! compositor as `t1::desktop` gives it, and a test client in the
//! initramfs. The harness is `desktop-probe window`, which says what it
//! does. The window opens on our compositor, which runs headless on the
//! host, and finds it through the environment, as it will in `ap run`, so
//! the test starts this program again with that environment, and the check
//! runs there.

#![cfg(target_os = "linux")]

use ap::boot::{self, COMPOSITOR, Guest, Input, Report};
use ap::window::{Screen, Window};
use compositor::input::{ABS_X, ABS_Y, EV_ABS, EV_KEY, EV_SYN, Event, SYN_REPORT};
use compositor::{Headless, Socket};
use guest::protocol::{Start, ToGuest};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use std::{env, fs, process, thread};
use t1::{desktop, first_difference, guest_binary, kernel, screen_with_window};
use vmm::deadline::Deadline;
use vmm::gpu::Shared;
use vmm::initramfs::Entry;

/// A guard against a hang, far past the few seconds a boot takes.
const TIMEOUT: Duration = Duration::from_secs(60);
/// Set for the program this test starts again.
const AGAIN: &str = "T1_DESKTOP_WINDOW";
const SOCKET: &str = "wayland-0";
const TITLE: &str = "desktop-window t1";
const BTN_LEFT: u16 = 0x110;
const KEY_A: u16 = 30;

// spec(OS): The `desktop` tier starts lazily: when a program in the guest first opens the display, on the first computer-use call, or when a window opens with `--gui`.
// spec(Run): Closing the window leaves the run running, and the run's end closes the window.
#[test]
fn a_window_shows_the_guest_s_screen_sends_it_input_and_closes_with_the_run() {
    if env::var_os(AGAIN).is_some() {
        return check();
    }
    // A socket address holds about 104 bytes, fewer than a deep checkout's
    // target directory needs, so the socket's directory has a short link.
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join("desktop-window");
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    let link = PathBuf::from(format!("/tmp/t1-desktop-window-{}", process::id()));
    let _ = fs::remove_file(&link);
    symlink(&directory, &link).unwrap();
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "a_window_shows_the_guest_s_screen_sends_it_input_and_closes_with_the_run",
            "--nocapture",
        ])
        .env(AGAIN, "1")
        .env("XDG_RUNTIME_DIR", &link)
        .env("WAYLAND_DISPLAY", SOCKET)
        .env_remove("WAYLAND_SOCKET")
        .status()
        .unwrap();
    let _ = fs::remove_file(&link);
    let _ = fs::remove_dir_all(&directory);
    assert!(status.success(), "{status}");
}

/// The check itself, with the compositor's socket in the environment.
fn check() {
    let socket = Path::new(&env::var_os("XDG_RUNTIME_DIR").unwrap()).join(SOCKET);
    let compositor = Headless::serve(Socket::bind(&socket).unwrap());
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::ap()).unwrap();
    let probe = fs::read(guest_binary::build("desktop-probe")).unwrap();
    let client = fs::read(guest_binary::build("window-client")).unwrap();
    let guest_compositor = desktop::compositor(COMPOSITOR);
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
    files.extend(guest_compositor.iter().map(desktop::File::entry));

    let input = Arc::new(Input::new([-1, -1]));
    let (screen, sharing) = Screen::new().unwrap();
    // The window opens before the machine boots, and its wish to open the
    // display waits for the harness to start.
    let window = Window::open(TITLE, &screen, Arc::clone(&input)).unwrap();
    let (said, lines) = mpsc::channel();
    thread::scope(|scope| {
        let machine = scope.spawn(|| {
            // The mapping stays on the thread that the machine runs on.
            let shared = Shared::new(&sharing.file, sharing.damage).unwrap();
            let guest = Guest {
                kernel: (&image).into(),
                init: (&init).into(),
                files: &files,
                layers: Vec::new(),
                request: Some(ToGuest::Start(Start {
                    argv: vec![b"/desktop-probe".to_vec(), b"window".to_vec()],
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
                input: Some(input.as_ref()),
            };
            let mut stderr = Vec::new();
            let mut partial = Vec::new();
            let status =
                boot::boot_desktop(guest, Some(shared), &mut None, |report| match report {
                    Report::Stdout(bytes) => {
                        partial.extend_from_slice(bytes);
                        while let Some(end) = partial.iter().position(|byte| *byte == b'\n') {
                            let line: Vec<u8> = partial.drain(..=end).collect();
                            let line = String::from_utf8_lossy(&line).trim_end().to_owned();
                            let _ = said.send(line);
                        }
                    }
                    Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
                    _ => {}
                });
            (status, String::from_utf8_lossy(&stderr).into_owned())
        });
        let next = || {
            lines
                .recv_timeout(TIMEOUT)
                .unwrap_or_else(|error| panic!("the probe said nothing more: {error}"))
        };

        // Nothing in the guest opens the display, so the window started its
        // compositor, and then the client's window shows on the host.
        assert_eq!(next(), "compositor started");
        assert_eq!(next(), "shown 1280 300");
        let expected = screen_with_window(1280, 300);
        let guard = Instant::now() + TIMEOUT;
        loop {
            let pixels = compositor.pixels(1).expect("the window").pixels;
            let shown: Vec<u8> = (pixels.as_chunks::<4>().0.iter())
                .flat_map(|[blue, green, red, _]| [*red, *green, *blue])
                .collect();
            if first_difference(&shown, &expected).is_none() {
                break;
            }
            assert!(Instant::now() < guard, "the window never showed the client");
        }

        // A click and a key on the window reach the guest's devices, the
        // pointer at the screen's pixel under it.
        let event = |kind, code, value| Event {
            kind,
            code,
            value,
            time: 0,
        };
        let report = event(EV_SYN, SYN_REPORT, 0);
        compositor.input(vec![
            event(EV_ABS, ABS_X, 640),
            event(EV_ABS, ABS_Y, 400),
            event(EV_KEY, BTN_LEFT, 1),
            report,
            event(EV_KEY, BTN_LEFT, 0),
            report,
            event(EV_KEY, KEY_A, 1),
            event(EV_KEY, KEY_A, 0),
        ]);
        let read = |last: &str| {
            let mut read = Vec::new();
            loop {
                let line = next();
                if line == last {
                    return read;
                }
                read.push(
                    line.strip_prefix("input ")
                        .expect("an input line")
                        .to_owned(),
                );
            }
        };
        let first = read("read");
        let pointer = |line: &str| format!("Agent+ pointer {line}");
        let keyboard = |line: &str| format!("Agent+ keyboard {line}");
        for line in [
            pointer("3 0 640"),
            pointer("3 1 400"),
            pointer("1 272 1"),
            pointer("1 272 0"),
            keyboard("1 30 1"),
            keyboard("1 30 0"),
        ] {
            assert!(first.contains(&line), "{line} isn't in {first:#?}");
        }

        // Closing the window leaves the run running: a second window
        // shows the same screen, and its click still reaches the guest.
        compositor.close(1);
        window.wait().unwrap();
        assert_eq!(compositor.windows(), []);
        let second = Window::open(TITLE, &screen, Arc::clone(&input)).unwrap();
        assert_eq!(compositor.windows().len(), 1);
        compositor.input(vec![
            event(EV_ABS, ABS_X, 100),
            event(EV_ABS, ABS_Y, 50),
            event(EV_KEY, BTN_LEFT, 1),
            report,
            event(EV_KEY, BTN_LEFT, 0),
            report,
        ]);
        let (status, stderr) = machine.join().unwrap();
        let rest: Vec<String> = lines.try_iter().collect();
        assert!(
            matches!(status, Ok(Some(0))),
            "{status:?}\n{rest:#?}\n{stderr}"
        );
        for line in [pointer("3 0 100"), pointer("3 1 50"), pointer("1 272 0")] {
            assert!(
                rest.contains(&format!("input {line}")),
                "{line} isn't in {rest:#?}"
            );
        }

        // The run ended, and its window closed with it.
        second.wait().unwrap();
        assert_eq!(compositor.windows(), []);
    });
    compositor.stop().unwrap();
}
