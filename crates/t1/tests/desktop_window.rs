//! `ap run --gui`'s window on a real guest. The machine comes from
//! `boot::boot_desktop`, with `ap`'s own init, the compositor as
//! `t1::desktop` gives it, and a test client on the init's disk, which no OS
//! layer holds. The harness is `desktop-probe`, which says what it does.
//! The window opens on our compositor, which runs headless on the host, and
//! finds it through the environment, as it will in `ap run`, so each test
//! starts this program again with that environment, and its check runs
//! there.

#![cfg(target_os = "linux")]

use ap::boot::{self, COMPOSITOR, Entry, Guest, Input, Report};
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
use t1::{desktop, first_difference, guest_binary, kernel, screen_with_window, target};
use vmm::deadline::Deadline;
use vmm::gpu::Shared;
use vmm::input::{Event as Sent, Kind};

/// A guard against a hang, far past the few seconds a boot takes.
const TIMEOUT: Duration = Duration::from_secs(60);
/// Set for the program this test starts again.
const AGAIN: &str = "T1_DESKTOP_WINDOW";
const SOCKET: &str = "wayland-0";
const TITLE: &str = "desktop-window t1";
const BTN_LEFT: u16 = 0x110;
const KEY_A: u16 = 30;
/// The key that types `y` in a US layout, and `z` in a German one.
const KEY_Y: u16 = 21;
const KEY_NUMLOCK: u16 = 69;
/// The mask of Num Lock in the keymap of each layout, where it is `Mod2`.
const NUM_LOCK: u32 = 16;

// spec(OS): The `desktop` tier starts lazily: when a program in the guest first opens the display, on the first computer-use call, or when a window opens with `--gui`.
// spec(Run): Closing the window leaves the run running, and the run's end closes the window.
#[test]
fn a_window_shows_the_guest_s_screen_sends_it_input_and_closes_with_the_run() {
    again(
        "a_window_shows_the_guest_s_screen_sends_it_input_and_closes_with_the_run",
        check,
    );
}

// spec(Run): Your pointer and keys in the window reach the desktop, which uses your keyboard layout.
#[test]
fn the_desktop_uses_your_keyboard_layout_and_takes_a_new_one() {
    again(
        "the_desktop_uses_your_keyboard_layout_and_takes_a_new_one",
        check_layout,
    );
}

// spec(Run): Your pointer and keys in the window reach the desktop, which uses your keyboard layout.
#[test]
fn the_desktop_uses_the_layout_you_select_of_your_keymap_s_layouts() {
    again(
        "the_desktop_uses_the_layout_you_select_of_your_keymap_s_layouts",
        check_selected_layout,
    );
}

// spec(OS): When `key` or `type` presses keys for a keysym, those keys give it in the desktop's keyboard layout, alone or with Shift, AltGr, or both held, and a keysym that no key gives that way is refused.
#[test]
fn computer_use_presses_the_keys_of_your_keyboard_layout() {
    again(
        "computer_use_presses_the_keys_of_your_keyboard_layout",
        check_computer_layout,
    );
}

#[test]
fn a_run_with_no_window_keeps_the_desktop_s_default_layout() {
    let machine = Machine::new();
    let input = Input::new([-1, -1]);
    let (said, lines) = mpsc::channel();
    let (status, stderr) = thread::scope(|scope| {
        let machine = scope.spawn(|| machine.boot("layout", &input, None, &said));
        let next = || {
            lines
                .recv_timeout(TIMEOUT)
                .expect("the probe said nothing more")
        };
        assert_eq!(next(), "shown 1280 300");
        // The default layout is a US one.
        let sent = |kind, code, value| Sent { kind, code, value };
        input.send_events(Kind::Keyboard, &[sent(EV_KEY, KEY_Y, 1)]);
        input.send_events(Kind::Keyboard, &[sent(EV_KEY, KEY_Y, 0)]);
        assert_eq!(next(), "key 21 1 y");
        assert_eq!(next(), "key 21 0 y");
        // A click ends the client, and with it the run.
        input.send_events(Kind::Pointer, &[sent(EV_KEY, BTN_LEFT, 1)]);
        input.send_events(Kind::Pointer, &[sent(EV_KEY, BTN_LEFT, 0)]);
        machine.join().unwrap()
    });
    let rest: Vec<String> = lines.try_iter().collect();
    assert!(
        matches!(status, Ok(Some(0))),
        "{status:?}\n{rest:#?}\n{stderr}"
    );
}

/// Starts this program again to run the test `name`, with a socket for the
/// compositor in the environment, and checks that it passed. In the program
/// started again, runs `check` instead.
fn again(name: &str, check: fn()) {
    if env::var_os(AGAIN).is_some() {
        return check();
    }
    // A socket address holds about 104 bytes, fewer than a deep checkout's
    // target directory needs, so the socket's directory has a short link.
    // Each test has its own, because the tests of this program run at once.
    let directory = target::tmp().join(name);
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    let short = name.split('_').map(|word| &word[..1]).collect::<String>();
    let link = PathBuf::from(format!("/tmp/t1-{short}-{}", process::id()));
    let _ = fs::remove_file(&link);
    symlink(&directory, &link).unwrap();
    let status = Command::new(env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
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

/// The compositor on the host, which serves the socket in the environment.
fn host_compositor() -> Headless {
    let socket = Path::new(&env::var_os("XDG_RUNTIME_DIR").unwrap()).join(SOCKET);
    Headless::serve(Socket::bind(&socket).unwrap())
}

/// What a machine needs that every check gives it the same way: the
/// kernel, `ap`'s init, and the files on its disk.
struct Machine {
    image: Vec<u8>,
    init: Vec<u8>,
    probe: Vec<u8>,
    client: Vec<u8>,
    compositor: Vec<desktop::File>,
}

impl Machine {
    fn new() -> Self {
        Self {
            image: fs::read(kernel::vmlinux()).unwrap(),
            init: fs::read(guest_binary::ap()).unwrap(),
            probe: fs::read(guest_binary::build("desktop-probe")).unwrap(),
            client: fs::read(guest_binary::build("window-client")).unwrap(),
            compositor: desktop::compositor(COMPOSITOR),
        }
    }

    /// Boots the machine, with `desktop-probe` as the harness, given
    /// `argument`, and the screen that `shared` maps, when it has one. Each
    /// line of the harness's output goes to `said`. Returns how the machine
    /// ended, and what the harness wrote on standard error.
    fn boot(
        &self,
        argument: &str,
        input: &Input,
        shared: Option<Shared>,
        said: &mpsc::Sender<String>,
    ) -> (Result<Option<u8>, boot::Error>, String) {
        let mut files = vec![
            Entry::File {
                path: "desktop-probe",
                mode: 0o755,
                contents: &self.probe,
            },
            Entry::File {
                path: "window-client",
                mode: 0o755,
                contents: &self.client,
            },
        ];
        files.extend(self.compositor.iter().map(desktop::File::entry));
        let guest = Guest {
            kernel: (&self.image).into(),
            init: Box::new(self.init.clone()),
            files: &files,
            layers: Vec::new(),
            request: Some(ToGuest::Start(Start {
                argv: vec![b"/desktop-probe".to_vec(), argument.as_bytes().to_vec()],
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
        let mut stderr = Vec::new();
        let mut partial = Vec::new();
        let status = boot::boot_desktop(guest, shared, &mut None, |report| match report {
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
    }
}

/// The check itself, with the compositor's socket in the environment.
fn check() {
    let compositor = host_compositor();
    let machine = Machine::new();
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
            machine.boot("window", &input, Some(shared), &said)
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
            let shown = compositor.pixels(1).expect("the window").rgb();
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

/// The check of the layout, with the compositor's socket in the
/// environment. A key reaches the guest's client as the keysym it types,
/// under the keymap the client last got.
fn check_layout() {
    let compositor = host_compositor();
    // Your session's layout is German.
    compositor.layout("de").unwrap();
    let machine = Machine::new();
    let input = Arc::new(Input::new([-1, -1]));
    let (screen, sharing) = Screen::new().unwrap();
    // The window opens before the machine boots, so the desktop starts
    // with your keymap.
    let window = Window::open(TITLE, &screen, Arc::clone(&input)).unwrap();
    let (said, lines) = mpsc::channel();
    thread::scope(|scope| {
        let machine = scope.spawn(|| {
            let shared = Shared::new(&sharing.file, sharing.damage).unwrap();
            machine.boot("window-layout", &input, Some(shared), &said)
        });
        let next = || {
            lines
                .recv_timeout(TIMEOUT)
                .unwrap_or_else(|error| panic!("the probe said nothing more: {error}"))
        };
        let event = |kind, code, value| Event {
            kind,
            code,
            value,
            time: 0,
        };
        let pressed = |code| vec![event(EV_KEY, code, 1), event(EV_KEY, code, 0)];

        // The key that types `y` in a US layout types `z` in yours.
        assert_eq!(next(), "shown 1280 300");
        compositor.input(pressed(KEY_Y));
        assert_eq!(next(), "key 21 1 z");
        assert_eq!(next(), "key 21 0 z");

        // A new layout while the window is open replaces it. In a French
        // one, the key that types `a` in a US layout types `q`.
        compositor.layout("fr").unwrap();
        assert_eq!(next(), "keymap French");
        compositor.input(pressed(KEY_A));
        assert_eq!(next(), "key 30 1 q");
        assert_eq!(next(), "key 30 0 q");

        // An empty keymap, as the window sends for one it refuses, gives
        // the desktop its default layout again.
        input.keymap(&[]).unwrap();
        assert_eq!(next(), "keymap English (US)");
        compositor.input(pressed(KEY_A));
        assert_eq!(next(), "key 30 1 a");
        assert_eq!(next(), "key 30 0 a");

        // A click ends the client, and with it the run, which closes the
        // window.
        let report = event(EV_SYN, SYN_REPORT, 0);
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
        window.wait().unwrap();
    });
    compositor.stop().unwrap();
}

/// The check of a keymap of two layouts, US English and then German, with
/// the compositor's socket in the environment, as a session has it whose
/// input sources are those two. A key reaches the guest's client as the
/// keysym it types, under the layout of the keymap that the client last
/// heard was selected, and with the locks it last heard of.
fn check_selected_layout() {
    let compositor = host_compositor();
    let event = |kind, code, value| Event {
        kind,
        code,
        value,
        time: 0,
    };
    let pressed = |code| vec![event(EV_KEY, code, 1), event(EV_KEY, code, 0)];
    // You selected the second of your session's layouts, and turned Num Lock
    // on.
    compositor.layout("us,de").unwrap();
    compositor.select_layout(1);
    compositor.input(pressed(KEY_NUMLOCK));
    // It answers once it has handled the key.
    compositor.windows();
    let machine = Machine::new();
    let input = Arc::new(Input::new([-1, -1]));
    let (screen, sharing) = Screen::new().unwrap();
    // The window opens before the machine boots, so the desktop starts
    // with your keymap, in the layout you selected, and with your lock.
    let window = Window::open(TITLE, &screen, Arc::clone(&input)).unwrap();
    let (said, lines) = mpsc::channel();
    thread::scope(|scope| {
        let machine = scope.spawn(|| {
            let shared = Shared::new(&sharing.file, sharing.damage).unwrap();
            machine.boot("window-layout", &input, Some(shared), &said)
        });
        let next = || {
            lines
                .recv_timeout(TIMEOUT)
                .unwrap_or_else(|error| panic!("the probe said nothing more: {error}"))
        };

        // The key that types `y` in US English types `z` in German.
        assert_eq!(next(), "shown 1280 300");
        compositor.input(pressed(KEY_Y));
        assert_eq!(next(), format!("key 21 1 z locked {NUM_LOCK}"));
        assert_eq!(next(), format!("key 21 0 z locked {NUM_LOCK}"));

        // You switch to the first layout, and so does the desktop.
        compositor.select_layout(0);
        assert_eq!(next(), "layout English (US)");
        compositor.input(pressed(KEY_Y));
        assert_eq!(next(), format!("key 21 1 y locked {NUM_LOCK}"));
        assert_eq!(next(), format!("key 21 0 y locked {NUM_LOCK}"));

        // A window opened again sends the same keymap, and the first layout,
        // which you selected since, so the desktop leaves the second. Num Lock
        // is off since too.
        compositor.select_layout(1);
        assert_eq!(next(), "layout German");
        compositor.close(1);
        window.wait().unwrap();
        compositor.select_layout(0);
        compositor.input(pressed(KEY_NUMLOCK));
        compositor.windows();
        let second = Window::open(TITLE, &screen, Arc::clone(&input)).unwrap();
        assert_eq!(next(), "layout English (US)");
        compositor.input(pressed(KEY_Y));
        assert_eq!(next(), "key 21 1 y");
        assert_eq!(next(), "key 21 0 y");

        // A click ends the client, and with it the run, which closes the
        // window.
        let report = event(EV_SYN, SYN_REPORT, 0);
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
        second.wait().unwrap();
    });
    compositor.stop().unwrap();
}

/// The check of computer use's keys, with the compositor's socket in the
/// environment. Each key that `type` and `key` press reaches the guest's
/// client as the keysym it types alone under your keymap.
fn check_computer_layout() {
    let compositor = host_compositor();
    // Your session's layout is German.
    compositor.layout("de").unwrap();
    let machine = Machine::new();
    let input = Arc::new(Input::new([-1, -1]));
    let (screen, sharing) = Screen::new().unwrap();
    // The window opens before the machine boots, so the desktop starts
    // with your keymap.
    let window = Window::open(TITLE, &screen, Arc::clone(&input)).unwrap();
    let (said, lines) = mpsc::channel();
    let shared = Shared::new(&sharing.file, sharing.damage).unwrap();
    let (status, stderr) = machine.boot("computer-layout", &input, Some(shared), &said);
    let lines: Vec<String> = lines.try_iter().collect();
    assert!(
        matches!(status, Ok(Some(0))),
        "{status:?}\n{lines:#?}\n{stderr}"
    );
    assert_eq!(
        lines,
        [
            "shown 1280 300",
            // German has `^` only on a dead key.
            "refused no key is named \"asciicircum\"",
            // `yz` types the keys that give `y` and `z` in German, which
            // give `z` and `y` in US English.
            "key 44 1 y",
            "key 44 0 y",
            "key 21 1 z",
            "key 21 0 z",
            // The client gives a keysym other than a letter or a digit as
            // its number, here `Control_L`'s.
            "key 29 1 0xffe3",
            "key 21 1 z",
            "key 21 0 z",
            "key 29 0 0xffe3",
            // `@` is AltGr, which gives `ISO_Level3_Shift` alone, and the
            // key that gives `q` alone.
            "key 84 1 0xfe03",
            "key 16 1 q",
            "key 16 0 q",
            "key 84 0 0xfe03",
            "key 39 1 ö",
            "key 39 0 ö",
            // `Escape` comes last, so the click comes after every key.
            "key 1 1 0xff1b",
            "key 1 0 0xff1b",
            "button 272 1 at 100 50",
            "button 272 0 at 100 50",
        ],
        "{stderr}"
    );
    // The run ended, and its window closed with it.
    window.wait().unwrap();
    compositor.stop().unwrap();
}
