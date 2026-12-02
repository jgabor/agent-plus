//! `ap`'s window module opens a window on our compositor, which runs
//! headless in this process. Smithay's protocol checks judge the client,
//! because the module's author didn't write them.
//!
//! The module finds the socket through the environment, as it will in
//! `ap run`, so each test starts this program again with the environment it
//! needs, and the module runs there.
#![cfg(target_os = "linux")]

mod common;

use ap::window::Window;
use common::{Compositor, Directory, SOCKET};
use compositor::WindowInfo;
use std::io::{BufRead, BufReader, Lines, Write};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::{env, io};

/// Set for the program this test starts again, to what it does there.
const ROLE: &str = "AP_WINDOW_TEST_ROLE";
/// What starts each line the started program writes for the test.
const SAYS: &str = "window: ";

const TITLE: &str = "try-context7 k3x9q2mf";
const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;

#[test]
fn ap_opens_a_window_that_the_compositor_maps_with_its_title_and_size_and_closes_it() {
    if let Some(role) = role() {
        return play(&role);
    }
    let compositor = Compositor::start("ap-window-open");

    let mut window = Started::new(
        "ap_opens_a_window_that_the_compositor_maps_with_its_title_and_size_and_closes_it",
        "open",
        |command| {
            command
                .env("XDG_RUNTIME_DIR", &compositor.directory.link)
                .env("WAYLAND_DISPLAY", SOCKET);
        },
    );
    // Each step answers only once the compositor has handled it, so it has
    // when this test asks.
    assert_eq!(window.next(), "open");
    assert_eq!(
        compositor.windows(),
        [WindowInfo {
            title: Some(TITLE.into()),
            size: (WIDTH as i32, HEIGHT as i32),
        }]
    );
    window.go_on();
    assert_eq!(window.next(), "closed");
    assert_eq!(compositor.windows(), []);
    window.go_on();
    window.finish();
    compositor.stop();
}

#[test]
fn ap_says_a_window_needs_a_wayland_socket_when_there_is_none() {
    if let Some(role) = role() {
        return play(&role);
    }
    let directory = Directory::new("ap-window-none");
    let name = "ap_says_a_window_needs_a_wayland_socket_when_there_is_none";
    let missing = Started::new(name, "fail", |command| {
        command
            .env("XDG_RUNTIME_DIR", &directory.link)
            .env("WAYLAND_DISPLAY", SOCKET);
    });
    // With no `WAYLAND_DISPLAY`, the client tries no socket, so it can't
    // reach this machine's own session through `XDG_RUNTIME_DIR`.
    let unset = Started::new(name, "fail", |command| {
        command.env_remove("WAYLAND_DISPLAY");
    });
    for mut started in [missing, unset] {
        let line = started.next();
        assert!(
            line.starts_with("NotFound a window needs a Wayland socket"),
            "{line}"
        );
        started.finish();
    }
}

/// What this program does when a test started it again, if one did.
fn role() -> Option<String> {
    env::var(ROLE).ok()
}

/// Opens a window and closes it, one step after each line on standard
/// input, or tries to open one and says why it can't.
fn play(role: &str) {
    let say = |line: &str| println!("{SAYS}{line}");
    let wait = || io::stdin().lines().next().unwrap().unwrap();
    match (role, Window::open(TITLE, WIDTH, HEIGHT)) {
        ("open", Ok(window)) => {
            say("open");
            wait();
            window.close().unwrap();
            say("closed");
            wait();
        }
        ("fail", Err(e)) => say(&format!("{:?} {e}", e.kind())),
        (role, result) => panic!("{role}: {:?}", result.err()),
    }
}

/// This program, started again to play a role in the test `name`.
struct Started {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Started {
    fn new(name: &str, role: &str, environment: impl FnOnce(&mut Command)) -> Self {
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args(["--exact", name, "--nocapture"])
            .env(ROLE, role)
            .env_remove("WAYLAND_SOCKET")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        environment(&mut command);
        let mut child = command.spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Self { child, lines }
    }

    /// The next thing it says, skipping what the test harness writes.
    fn next(&mut self) -> String {
        for line in &mut self.lines {
            if let Some(said) = line.unwrap().strip_prefix(SAYS) {
                return said.to_string();
            }
        }
        panic!("it ended with {}", self.child.wait().unwrap());
    }

    fn go_on(&mut self) {
        writeln!(self.child.stdin.as_mut().unwrap()).unwrap();
    }

    fn finish(mut self) {
        assert!(self.child.wait().unwrap().success());
    }
}
