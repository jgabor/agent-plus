//! `ap`'s window module opens a window on our compositor, which runs
//! headless in this process. Smithay's protocol checks judge the client,
//! because the module's author didn't write them. Our compositor always has
//! its pointer and its keyboard, so a [`Session`] of this file's own stands
//! in for one that loses them and gets them back.
//!
//! The module finds the socket through the environment, as it will in
//! `ap run`, so each test starts this program again with the environment it
//! needs, and the module runs there. That program plays the VMM too: it
//! writes the shared screen, and says what changed.
#![cfg(target_os = "linux")]

mod common;

use ap::window::{Desktop, Screen, Window, find_socket};
use common::{Compositor, Directory, OFFERED, Offering, SOCKET};
use compositor::input::{
    ABS_X, ABS_Y, EV_ABS, EV_KEY, EV_REL, EV_SYN, Event, REL_WHEEL, SYN_REPORT,
};
use guest::protocol::Window as Listed;
use smithay::backend::input::{ButtonState, KeyState};
use smithay::input::keyboard::{FilterResult, XkbConfig};
use smithay::input::pointer::{ButtonEvent, MotionEvent};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::reexports::rustix::event::{PollFd, PollFlags, Timespec, poll};
use smithay::reexports::wayland_server::backend::{ClientData, InvalidId};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Display};
use smithay::utils::{SERIAL_COUNTER, Serial};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ShellClient, ToplevelSurface, XdgShellHandler, XdgShellState,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::{delegate_compositor, delegate_seat, delegate_shm, delegate_xdg_shell};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use std::{env, fs, io, thread};
use vmm::gpu::{HEIGHT, WIDTH};
use vmm::input::{Event as InputEvent, Kind};

/// Set for the program this test starts again, to what it does there.
const ROLE: &str = "AP_WINDOW_TEST_ROLE";
/// What starts each line the started program writes for the test.
const SAYS: &str = "window: ";

const TITLE: &str = "try-context7 k3x9q2mf";
/// The socket the window finds its session on, beside the compositor's.
const OFFERING: &str = "wayland-offering";
/// A guard against a hang, far past the moment a draw takes.
const HANG: Duration = Duration::from_secs(60);
const BTN_LEFT: u16 = 0x110;
const KEY_A: u16 = 30;

/// The screen the started program shares: each pixel says where it is.
fn placed() -> Vec<u8> {
    (0..HEIGHT)
        .flat_map(|y| (0..WIDTH).map(move |x| x | y << 16))
        .flat_map(u32::to_le_bytes)
        .collect()
}

// spec(Run): The window's title is the agent's name and the run's name, as in `try-context7 k3x9q2mf`, and nothing the guest chose.
// spec(Run): `ap` draws no title bar of its own, so where your desktop draws none, the window has none.
// spec(Run): Nothing is copied between your clipboard and the guest's.
// spec(ap attach): With more than one window, the desktop uses the keyboard layout of the window that last opened, got your keyboard, was clicked, or changed its layout while it had your keyboard, even once that window closes.
#[test]
fn ap_s_window_shows_the_screen_passes_on_input_and_closes_by_you_or_with_the_run() {
    if let Some(role) = role() {
        return play(&role);
    }
    let compositor = Compositor::start("ap-window-open");
    compositor.layout("de").unwrap();
    // The window's session offers a title bar and the selections too, and
    // an X server, which the window takes none of.
    let offering = Offering::start(&compositor, OFFERING);
    let x11 = X11::listen();
    let mut window = Started::new(
        "ap_s_window_shows_the_screen_passes_on_input_and_closes_by_you_or_with_the_run",
        "open",
        |command| {
            command
                .env("XDG_RUNTIME_DIR", &compositor.directory.link)
                .env("WAYLAND_DISPLAY", OFFERING)
                .env("DISPLAY", &x11.display);
        },
    );
    // Each step answers only once the compositor has handled it, so it has
    // when this test asks. Your keymap reaches the desktop before the
    // desktop starts.
    assert_eq!(window.next(), "keymap German");
    // It goes again as the window gets the keyboard, because another window
    // may have sent the desktop its own.
    window.uses_layout("German");
    assert_eq!(window.next(), "open display");
    assert_eq!(window.next(), "open");
    let shown = |id| {
        [Listed {
            id,
            title: TITLE.into(),
            app_id: String::new(),
            x: 0,
            y: 0,
            width: WIDTH,
            height: HEIGHT,
            focused: true,
        }]
    };
    assert_eq!(compositor.windows(), shown(1));
    let pixels = |id| compositor.pixels(id).map(|shown| shown.pixels);
    let black = vec![0; (WIDTH * HEIGHT * 4) as usize];
    assert_eq!(pixels(1), Some(black));
    // The screen changes, and the window draws the change on its own
    // thread, so this waits for it.
    window.go_on();
    assert_eq!(window.next(), "changed");
    let placed = Some(placed());
    let guard = Instant::now() + HANG;
    while pixels(1) != placed {
        assert!(Instant::now() < guard, "the window never drew the change");
    }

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
    // The window covers the screen at its own size, so the pointer lands
    // where it is.
    assert_eq!(window.next(), "Pointer 3 0 640, 3 1 400");
    // And as you click in the window, before the click.
    window.uses_layout("German");
    assert_eq!(window.next(), "Pointer 1 272 1");
    assert_eq!(window.next(), "Pointer 1 272 0");
    assert_eq!(window.next(), "Keyboard 1 30 1");
    assert_eq!(window.next(), "Keyboard 1 30 0");
    // A wheel turns by its steps.
    compositor.input(vec![event(EV_REL, REL_WHEEL, 2), report]);
    assert_eq!(window.next(), "Pointer 2 8 2");
    // A new layout reaches the desktop while the window is open.
    compositor.layout("fr").unwrap();
    window.uses_layout("French");

    // At a size of its own, the window shows the screen scaled, each pixel
    // the screen's pixel under its center, and the pointer lands on the
    // screen's pixel under it.
    compositor.resize(1, 640, 400);
    let scaled: Vec<u8> = (0..400)
        .flat_map(|y| (0..640).map(move |x| (2 * x + 1) | (2 * y + 1) << 16))
        .flat_map(u32::to_le_bytes)
        .collect();
    let guard = Instant::now() + HANG;
    while pixels(1).as_ref() != Some(&scaled) {
        assert!(Instant::now() < guard, "the window never drew at its size");
    }
    let resized = [Listed {
        width: 640,
        height: 400,
        ..shown(1)[0].clone()
    }];
    assert_eq!(compositor.windows(), resized);
    compositor.input(vec![
        event(EV_ABS, ABS_X, 100),
        event(EV_ABS, ABS_Y, 50),
        report,
    ]);
    assert_eq!(window.next(), "Pointer 3 0 200, 3 1 100");

    // Closed as you would close it, with a key and a button held, which
    // the desktop hears let go of.
    compositor.input(vec![
        event(EV_KEY, BTN_LEFT, 1),
        report,
        event(EV_KEY, KEY_A, 1),
    ]);
    window.uses_layout("French");
    assert_eq!(window.next(), "Pointer 1 272 1");
    assert_eq!(window.next(), "Keyboard 1 30 1");
    compositor.close(1);
    assert_eq!(window.next(), "Pointer 1 272 0");
    assert_eq!(window.next(), "Keyboard 1 30 0");
    assert_eq!(window.next(), "closed");
    assert_eq!(compositor.windows(), []);
    // A second window shows the same screen, and closes once the run's end
    // of the stream hangs up.
    window.go_on();
    assert_eq!(window.next(), "keymap French");
    window.uses_layout("French");
    assert_eq!(window.next(), "open display");
    assert_eq!(window.next(), "open");
    assert_eq!(compositor.windows(), shown(2));
    assert_eq!(pixels(2), placed);
    window.go_on();
    assert_eq!(window.next(), "closed");
    assert_eq!(compositor.windows(), []);
    window.finish();
    let bound = offering.stop();
    assert!(bound.contains("xdg_wm_base"), "{bound:?}");
    for (interface, _) in OFFERED {
        assert!(!bound.contains(interface), "{bound:?}");
    }
    x11.assert_unused();
    compositor.stop();
}

// spec(Run): On Linux, the window needs a Wayland session, and `ap` draws it through Wayland alone.
#[test]
fn ap_says_a_window_needs_a_wayland_socket_when_there_is_none() {
    if let Some(role) = role() {
        return play(&role);
    }
    let directory = Directory::new("ap-window-none");
    let x11 = X11::listen();
    let name = "ap_says_a_window_needs_a_wayland_socket_when_there_is_none";
    let missing = Started::new(name, "fail", |command| {
        command
            .env("XDG_RUNTIME_DIR", &directory.link)
            .env("WAYLAND_DISPLAY", SOCKET)
            .env("DISPLAY", &x11.display);
    });
    // With no `WAYLAND_DISPLAY`, the client tries no socket, so it can't
    // reach this machine's own session through `XDG_RUNTIME_DIR`.
    let unset = Started::new(name, "fail", |command| {
        command
            .env_remove("WAYLAND_DISPLAY")
            .env("DISPLAY", &x11.display);
    });
    for mut started in [missing, unset] {
        let line = started.next();
        assert!(
            line.starts_with("NotFound a window needs a Wayland socket"),
            "{line}"
        );
        started.finish();
    }
    x11.assert_unused();
}

#[test]
fn a_second_window_never_takes_the_descriptor_that_wayland_socket_numbered() {
    if let Some(role) = role() {
        return play(&role);
    }
    let compositor = Compositor::start("ap-window-numbered");
    let connected = UnixStream::connect(compositor.directory.link.join(SOCKET)).unwrap();
    let name = "a_second_window_never_takes_the_descriptor_that_wayland_socket_numbered";
    // The connected socket is the program's standard input, so its number
    // is 0. The compositor's socket is named too, which a later window
    // doesn't look for while `WAYLAND_SOCKET` is set.
    let mut started = Started::new(name, "numbered", |command| {
        command
            .env("WAYLAND_SOCKET", "0")
            .env("XDG_RUNTIME_DIR", &compositor.directory.link)
            .env("WAYLAND_DISPLAY", SOCKET)
            .stdin(OwnedFd::from(connected));
    });
    assert_eq!(started.next(), "keymap English (US)");
    started.uses_layout("English (US)");
    assert_eq!(started.next(), "open display");
    assert_eq!(started.next(), "open");
    assert_eq!(started.next(), "closed");
    // The number names another socket now, which neither `find_socket` nor
    // a second window takes.
    assert_eq!(started.next(), "found Err(NotFound)");
    let line = started.next();
    assert!(
        line.starts_with("NotFound a window needs a Wayland socket"),
        "{line}"
    );
    assert_eq!(started.next(), "kept every other descriptor");
    started.finish();
    compositor.stop();
}

#[test]
fn a_pointer_and_a_keyboard_work_again_each_time_the_session_gets_them_back() {
    if let Some(role) = role() {
        return play(&role);
    }
    let (mut session, mut window) = Session::open(
        "a_pointer_and_a_keyboard_work_again_each_time_the_session_gets_them_back",
        &[Kind::Pointer, Kind::Keyboard],
    );
    assert_eq!(window.next(), "keymap English (US)");
    assert_eq!(window.next(), "open display");
    assert_eq!(window.next(), "open");
    assert_eq!(session.asked_for(), Ok([1, 1]));
    session.hold_both(&mut window);
    for _ in 0..2 {
        // The window gives up each as it goes. The desktop hears what was
        // held on that one let go of, and not what is held on the other.
        session.unplug(Kind::Pointer);
        assert_eq!(session.asked_for(), Ok([0, 1]));
        assert_eq!(window.next(), "Pointer 1 272 0");
        session.unplug(Kind::Keyboard);
        assert_eq!(session.asked_for(), Ok([0, 0]));
        assert_eq!(window.next(), "Keyboard 1 30 0");
        // It asks for a new one each time.
        session.plug(Kind::Pointer);
        assert_eq!(session.asked_for(), Ok([1, 0]));
        session.plug(Kind::Keyboard);
        assert_eq!(session.asked_for(), Ok([1, 1]));
        session.hold_both(&mut window);
    }
    session.close(window);
}

#[test]
fn a_pointer_and_a_keyboard_work_once_a_session_with_neither_gets_them() {
    if let Some(role) = role() {
        return play(&role);
    }
    let (mut session, mut window) = Session::open(
        "a_pointer_and_a_keyboard_work_once_a_session_with_neither_gets_them",
        &[],
    );
    assert_eq!(window.next(), "open display");
    assert_eq!(window.next(), "open");
    assert_eq!(session.asked_for(), Ok([0, 0]));
    session.plug(Kind::Pointer);
    assert_eq!(session.asked_for(), Ok([1, 0]));
    session.plug(Kind::Keyboard);
    assert_eq!(session.asked_for(), Ok([1, 1]));
    // The first keymap reaches the desktop at once.
    assert_eq!(window.next(), "keymap English (US)");
    session.hold_both(&mut window);
    session.close(window);
}

/// A session with one window, whose seat loses its pointer and its keyboard
/// and gets them back. As the protocol asks, Smithay's seat sends nothing to
/// a pointer or a keyboard from before it lost its own. This thread serves
/// the window, only while it waits for something.
struct Session {
    display: Display<Served>,
    client: Client,
    served: Served,
}

/// What the session keeps for the window.
struct Served {
    compositor: CompositorState,
    shm: ShmState,
    xdg_shell: XdgShellState,
    seat_state: SeatState<Self>,
    seat: Seat<Self>,
    shell: Option<ShellClient>,
    toplevel: Option<ToplevelSurface>,
    /// Whether the window has drawn.
    drawn: bool,
    /// Whether the window has yet to answer a ping.
    pinged: bool,
}

impl Session {
    /// Starts this program again to open a window in the test `name`, on a
    /// session whose seat has `devices`, and returns once the window is open.
    fn open(name: &str, devices: &[Kind]) -> (Self, Started) {
        let display: Display<Served> = Display::new().unwrap();
        let mut handle = display.handle();
        let mut seat_state = SeatState::new();
        let served = Served {
            compositor: CompositorState::new::<Served>(&handle),
            shm: ShmState::new::<Served>(&handle, []),
            xdg_shell: XdgShellState::new::<Served>(&handle),
            seat: seat_state.new_wl_seat(&handle, "seat0"),
            seat_state,
            shell: None,
            toplevel: None,
            drawn: false,
            pinged: false,
        };
        let (ours, theirs) = UnixStream::pair().unwrap();
        let client = (handle.insert_client(ours, Arc::new(ClientState::default()))).unwrap();
        let mut session = Self {
            display,
            client,
            served,
        };
        for device in devices {
            session.add(*device);
        }
        let window = Started::new(name, "wait", |command| {
            command
                .env("WAYLAND_SOCKET", "0")
                .stdin(OwnedFd::from(theirs));
        });
        session.serve_until(|session| session.served.drawn);
        // The window answers only once it is open.
        session.caught_up();
        (session, window)
    }

    /// Serves the window until `done`.
    fn serve_until(&mut self, done: impl Fn(&Self) -> bool) {
        let hang = Timespec {
            tv_sec: HANG.as_secs() as i64,
            tv_nsec: 0,
        };
        loop {
            self.display.flush_clients().unwrap();
            if done(self) {
                return;
            }
            assert!(self.asked_for().is_ok(), "the window hung up");
            let backend = self.display.backend();
            let mut polled = [PollFd::from_borrowed_fd(backend.poll_fd(), PollFlags::IN)];
            assert_ne!(poll(&mut polled, Some(&hang)), Ok(0), "the window hangs");
            self.display.dispatch_clients(&mut self.served).unwrap();
        }
    }

    /// Returns once the window has handled what it was sent, and the session
    /// what it asked for then.
    fn caught_up(&mut self) {
        let shell = self.served.shell.as_ref().unwrap();
        shell.send_ping(SERIAL_COUNTER.next_serial()).unwrap();
        self.served.pinged = true;
        self.serve_until(|session| !session.served.pinged);
    }

    fn add(&mut self, device: Kind) {
        let seat = &mut self.served.seat;
        match device {
            Kind::Pointer => drop(seat.add_pointer()),
            Kind::Keyboard => drop(seat.add_keyboard(XkbConfig::default(), 600, 25).unwrap()),
        }
    }

    /// Gives the seat a `device` that it doesn't have.
    fn plug(&mut self, device: Kind) {
        self.add(device);
        self.caught_up();
    }

    /// Takes the seat's `device` away.
    fn unplug(&mut self, device: Kind) {
        match device {
            Kind::Pointer => self.served.seat.remove_pointer(),
            Kind::Keyboard => self.served.seat.remove_keyboard(),
        }
        self.caught_up();
    }

    /// How many pointers, and how many keyboards, the window has asked for
    /// and not given up. An error once the window has hung up.
    fn asked_for(&self) -> Result<[usize; 2], InvalidId> {
        let mut asked = [0; 2];
        let backend = self.display.handle().backend_handle();
        backend.with_all_objects_for(self.client.id(), |object| match object.interface().name {
            "wl_pointer" => asked[0] += 1,
            "wl_keyboard" => asked[1] += 1,
            _ => {}
        })?;
        Ok(asked)
    }

    /// Gives the window the keyboard, moves the pointer over it, and presses
    /// a button and a key, and asserts that the desktop hears each.
    fn hold_both(&mut self, window: &mut Started) {
        let served = &mut self.served;
        let serial = || SERIAL_COUNTER.next_serial();
        let surface = served.toplevel.as_ref().unwrap().wl_surface().clone();
        let keyboard = served.seat.get_keyboard().unwrap();
        let pointer = served.seat.get_pointer().unwrap();
        keyboard.set_focus(served, Some(surface.clone()), serial());
        for location in [(640.0, 400.0), (100.0, 50.0)] {
            let motion = MotionEvent {
                location: location.into(),
                serial: serial(),
                time: 0,
            };
            pointer.motion(served, Some((surface.clone(), (0.0, 0.0).into())), &motion);
        }
        let press = ButtonEvent {
            serial: serial(),
            time: 0,
            button: BTN_LEFT.into(),
            state: ButtonState::Pressed,
        };
        pointer.button(served, &press);
        // XKB counts keys from 8.
        let key = (u32::from(KEY_A) + 8).into();
        keyboard.input::<(), _>(served, key, KeyState::Pressed, serial(), 0, |_, _, _| {
            FilterResult::Forward
        });
        self.caught_up();
        window.uses_layout("English (US)");
        assert_eq!(window.next(), "Pointer 3 0 640, 3 1 400");
        assert_eq!(window.next(), "Pointer 3 0 100, 3 1 50");
        window.uses_layout("English (US)");
        assert_eq!(window.next(), "Pointer 1 272 1");
        assert_eq!(window.next(), "Keyboard 1 30 1");
    }

    /// Closes the window, as you would, with a button and a key held.
    fn close(mut self, mut window: Started) {
        self.served.toplevel.as_ref().unwrap().send_close();
        self.serve_until(|session| session.asked_for().is_err());
        assert_eq!(window.next(), "Pointer 1 272 0");
        assert_eq!(window.next(), "Keyboard 1 30 0");
        assert_eq!(window.next(), "closed");
        window.finish();
    }
}

#[derive(Default)]
struct ClientState {
    compositor: CompositorClientState,
}

impl ClientData for ClientState {}

impl CompositorHandler for Served {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().unwrap().compositor
    }

    /// The window draws once it has the configure that its first commit
    /// asks for.
    fn commit(&mut self, _: &WlSurface) {
        let toplevel = self.toplevel.as_ref().unwrap();
        self.drawn = toplevel.is_initial_configure_sent();
        if !self.drawn {
            toplevel.send_configure();
        }
    }
}

impl BufferHandler for Served {
    fn buffer_destroyed(&mut self, _: &WlBuffer) {}
}

impl ShmHandler for Served {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}

impl XdgShellHandler for Served {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell
    }

    fn new_client(&mut self, shell: ShellClient) {
        self.shell = Some(shell);
    }

    fn client_pong(&mut self, _: ShellClient) {
        self.pinged = false;
    }

    fn new_toplevel(&mut self, toplevel: ToplevelSurface) {
        self.toplevel = Some(toplevel);
    }

    fn new_popup(&mut self, _: PopupSurface, _: PositionerState) {}

    fn grab(&mut self, _: PopupSurface, _: WlSeat, _: Serial) {}

    fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}
}

impl SeatHandler for Served {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
}

delegate_compositor!(Served);
delegate_seat!(Served);
delegate_shm!(Served);
delegate_xdg_shell!(Served);

/// An X server, as far as a client can tell before it speaks, which
/// `display` names.
struct X11 {
    listener: TcpListener,
    display: String,
}

impl X11 {
    fn listen() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Display N listens on TCP port 6000 + N.
        let display = format!("127.0.0.1:{}", port.checked_sub(6000).unwrap());
        Self { listener, display }
    }

    /// Asserts that nothing connected, once each client it was named to
    /// has ended.
    fn assert_unused(self) {
        self.listener.set_nonblocking(true).unwrap();
        let connected = self.listener.accept().map(|(_, from)| from);
        assert!(
            matches!(&connected, Err(error) if error.kind() == io::ErrorKind::WouldBlock),
            "{connected:?}"
        );
    }
}

/// What this program does when a test started it again, if one did.
fn role() -> Option<String> {
    env::var(ROLE).ok()
}

fn say(line: &str) {
    println!("{SAYS}{line}");
}

/// Says what the window asks of the desktop.
struct Said;

impl Desktop for Said {
    fn open_display(&self) {
        say("open display");
    }

    fn send(&self, device: Kind, events: &[InputEvent]) {
        let events: Vec<String> = (events.iter())
            .map(|event| format!("{} {} {}", event.kind, event.code, event.value))
            .collect();
        say(&format!("{device:?} {}", events.join(", ")));
    }

    fn keymap(&self, keymap: &[u8]) {
        say(&format!("keymap {}", layout(keymap)));
    }

    fn select_layout(&self, index: u32, locked: u32) {
        say(&format!("layout {index} {locked}"));
    }
}

/// The name of the first layout in `keymap`, as XKB text names it.
fn layout(keymap: &[u8]) -> String {
    let keymap = String::from_utf8_lossy(keymap);
    let named = (keymap.split_once("name[")).and_then(|(_, rest)| rest.split_once("]=\""));
    let name = named.and_then(|(_, rest)| rest.split_once('"'));
    name.map_or_else(
        || format!("unnamed {}", keymap.len()),
        |(name, _)| name.to_owned(),
    )
}

/// Plays the VMM and the window, one step after each line on standard
/// input, or tries to open a window and says why it can't.
fn play(role: &str) {
    let wait = || io::stdin().lines().next().unwrap().unwrap();
    let (screen, sharing) = Screen::new().unwrap();
    if role == "fail" {
        let error = Window::open(TITLE, &screen, Said).err().unwrap();
        return say(&format!("{:?} {error}", error.kind()));
    }
    if role == "numbered" {
        return twice(&screen);
    }
    let window = Window::open(TITLE, &screen, Said).unwrap();
    say("open");
    if role == "wait" {
        window.wait().unwrap();
        return say("closed");
    }
    wait();
    sharing.file.write_all_at(&placed(), 0).unwrap();
    let mut damage = &sharing.damage;
    for side in [0, 0, WIDTH, HEIGHT] {
        damage.write_all(&side.to_le_bytes()).unwrap();
    }
    say("changed");
    window.wait().unwrap();
    say("closed");
    wait();
    let window = Window::open(TITLE, &screen, Said).unwrap();
    say("open");
    wait();
    drop(sharing);
    window.wait().unwrap();
    say("closed");
}

/// Opens a window through the descriptor that `WAYLAND_SOCKET` numbers,
/// and closes it, which closes the descriptor. Then it puts a socket that
/// nothing answers at that number, and says whether a socket is found, why
/// a second window can't open, and whether that kept the descriptors open.
fn twice(screen: &Screen) {
    let window = Window::open(TITLE, screen, Said).unwrap();
    say("open");
    window.close().unwrap();
    say("closed");
    // A new descriptor takes the lowest free number.
    let other = UnixDatagram::unbound().unwrap();
    let number = env::var("WAYLAND_SOCKET").unwrap();
    assert_eq!(other.as_raw_fd().to_string(), number);
    let open = descriptors();
    say(&format!("found {:?}", find_socket().map_err(|e| e.kind())));
    let error = Window::open(TITLE, screen, Said).err().unwrap();
    say(&format!("{:?} {error}", error.kind()));
    if descriptors() == open {
        say("kept every other descriptor");
    }
    drop(other);
}

/// This process's open descriptors, and the file each one is.
fn descriptors() -> BTreeMap<PathBuf, Option<PathBuf>> {
    let listed = fs::read_dir("/proc/self/fd").unwrap();
    (listed.map(|entry| entry.unwrap().path()))
        .map(|fd| (fd.clone(), fs::read_link(fd).ok()))
        .collect()
}

/// This program, started again to play a role in the test `name`.
struct Started {
    child: Child,
    /// What it says, as a thread reads it.
    said: Receiver<String>,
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
        let (says, said) = mpsc::channel();
        thread::spawn(move || {
            // Skips what the test harness writes.
            for line in lines {
                if let Some(line) = line.unwrap().strip_prefix(SAYS) {
                    let _ = says.send(line.to_owned());
                }
            }
        });
        Self { child, said }
    }

    /// The next thing it says.
    fn next(&mut self) -> String {
        match self.said.recv_timeout(HANG) {
            Ok(said) => said,
            Err(RecvTimeoutError::Timeout) => panic!("it says nothing more"),
            Err(RecvTimeoutError::Disconnected) => {
                panic!("it ended with {}", self.child.wait().unwrap())
            }
        }
    }

    /// Reads that the window has the desktop use the keymap `named`, in its
    /// first layout, with nothing locked.
    fn uses_layout(&mut self, named: &str) {
        assert_eq!(self.next(), format!("keymap {named}"));
        assert_eq!(self.next(), "layout 0 0");
    }

    fn go_on(&mut self) {
        writeln!(self.child.stdin.as_mut().unwrap()).unwrap();
    }

    fn finish(mut self) {
        assert!(self.child.wait().unwrap().success());
    }
}
