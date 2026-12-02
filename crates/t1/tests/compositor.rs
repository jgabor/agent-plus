//! The compositor on a real guest's display, keyboard, and pointer. No tier
//! has a desktop yet, so the machine gets its devices from
//! `boot::boot_desktop`, and the compositor and a test client come in the
//! initramfs.
//!
//! The compositor links libxkbcommon, so the guest gets the host's: the
//! dynamic loader the compositor was linked for, each library that `ldd`
//! finds for it, and the host's XKB keymaps. The init runs the compositor
//! through that loader. All of it lives in this check, and none of it in
//! `ap`.

#![cfg(target_os = "linux")]

use ap::boot::{self, Guest, Input, Report};
use guest::protocol::ToGuest;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use t1::{guest_binary, kernel, pattern};
use vmm::deadline::Deadline;
use vmm::gpu::{HEIGHT, WIDTH};
use vmm::initramfs::Entry;
use vmm::input::{ABS_X, ABS_Y, BTN_LEFT, EV_ABS, EV_KEY, Event, Kind};

/// A guard against a hang, far past the few seconds a boot takes.
const TIMEOUT: Duration = Duration::from_secs(60);
/// Where libxkbcommon finds its keymaps on the hosts that run the gate.
const XKB: &str = "/usr/share/X11/xkb";
const KEY_A: u16 = 30;

/// A file of the initramfs, before it borrows its path and contents.
struct File {
    path: String,
    mode: u32,
    contents: Vec<u8>,
}

impl File {
    fn new(path: String, mode: u32, from: &Path) -> Self {
        let contents = fs::read(from).unwrap_or_else(|error| panic!("{from:?}: {error}"));
        Self {
            path,
            mode,
            contents,
        }
    }
}

/// The compositor, the loader, the libraries, and the keymaps, where the
/// init looks for them.
fn desktop() -> Vec<File> {
    let compositor = guest_binary::compositor();
    let mut files = vec![File::new("desktop/compositor".into(), 0o755, &compositor)];
    let listed = Command::new("ldd").arg(&compositor).output().unwrap();
    assert!(listed.status.success(), "ldd failed on {compositor:?}");
    for line in String::from_utf8(listed.stdout).unwrap().lines() {
        // `name => /path (address)` for a library, `/path (address)` or
        // `/path => /path (address)` for the loader, and `name (address)` for
        // the vDSO, which the kernel gives.
        let line = line.trim();
        assert!(!line.ends_with("not found"), "the host lacks {line}");
        let (name, path) = line.split_once(" => ").unwrap_or((line, line));
        let path = Path::new(path.split(" (").next().unwrap());
        if name.starts_with('/') {
            files.push(File::new("desktop/ld.so".into(), 0o755, path));
        } else if path.is_absolute() {
            files.push(File::new(format!("desktop/lib/{name}"), 0o755, path));
        }
    }
    add_tree(&mut files, Path::new(XKB), "desktop/xkb");
    files
}

/// Adds each file under `from`, following links, under `to`.
fn add_tree(files: &mut Vec<File>, from: &Path, to: &str) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let name = entry.file_name();
        let target = format!("{to}/{}", name.to_str().unwrap());
        if fs::metadata(&path).unwrap().is_dir() {
            add_tree(files, &path, &target);
        } else {
            files.push(File::new(target, 0o644, &path));
        }
    }
}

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
    let desktop = desktop();
    let mut files = vec![Entry::File {
        path: "window-client",
        mode: 0o755,
        contents: &client,
    }];
    files.extend(desktop.iter().map(|file| Entry::File {
        path: &file.path,
        mode: file.mode,
        contents: &file.contents,
    }));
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
