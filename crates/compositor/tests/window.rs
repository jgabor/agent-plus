//! Test clients talk to the compositor on a socket of its own, with no
//! display on the host, and the init asks it about their windows.
#![cfg(target_os = "linux")]

mod common;

use ap::window::{Desktop, Screen, Window as ApWindow};
use common::{Compositor, Directory, SOCKET};
use compositor::input::{ABS_X, ABS_Y, EV_ABS, EV_KEY, EV_SYN, Event, SYN_REPORT};
use guest::mcp::{self, Carried};
use guest::protocol::{Point, ToCompositor, Window};
use smithay::input::keyboard::{Keycode, xkb};
use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};
use smithay::reexports::rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{FileExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::slice::from_ref;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{env, fs, mem};
use vmm::gpu::{LIMIT, QUIET};
use vmm::input::{Event as Sent, Kind};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_keyboard::{self, KeyState, WlKeyboard};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{self, ButtonState, WlPointer};
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_subcompositor::WlSubcompositor;
use wayland_client::protocol::wl_subsurface::WlSubsurface;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3;
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::{self, ZwpTextInputV3};
use wayland_protocols::xdg::shell::client::xdg_popup::{self, XdgPopup};
use wayland_protocols::xdg::shell::client::xdg_positioner::{
    Anchor, ConstraintAdjustment, Gravity, XdgPositioner,
};
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::{self, XdgToplevel};
use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};

/// A client's window, which stays while this lives.
struct Opened {
    queue: EventQueue<Client>,
    client: Client,
    handle: QueueHandle<Client>,
    shm: WlShm,
    wl_compositor: WlCompositor,
    subcompositor: WlSubcompositor,
    wm_base: XdgWmBase,
    seat: WlSeat,
    text_inputs: ZwpTextInputManagerV3,
    surface: WlSurface,
    xdg_surface: XdgSurface,
    toplevel: XdgToplevel,
    /// The buffer it last showed.
    buffer: Option<WlBuffer>,
}

impl Opened {
    /// Connects to `compositor`, and opens a toplevel with `title` and
    /// `app_id`, which has no buffer yet. Returns once the compositor has
    /// answered its first commit, so it has seen the toplevel.
    fn new(compositor: &Compositor, title: &str, app_id: Option<&str>) -> Self {
        let path = compositor.directory.link.join(SOCKET);
        let connection = Connection::from_socket(UnixStream::connect(&path).unwrap()).unwrap();
        let (globals, mut queue) = registry_queue_init::<Client>(&connection).unwrap();
        let handle = queue.handle();
        let wl_compositor: WlCompositor = globals.bind(&handle, 1..=6, ()).unwrap();
        let subcompositor: WlSubcompositor = globals.bind(&handle, 1..=1, ()).unwrap();
        let shm: WlShm = globals.bind(&handle, 1..=1, ()).unwrap();
        let wm_base: XdgWmBase = globals.bind(&handle, 1..=6, ()).unwrap();
        let seat: WlSeat = globals.bind(&handle, 1..=5, ()).unwrap();
        let text_inputs: ZwpTextInputManagerV3 = globals.bind(&handle, 1..=1, ()).unwrap();
        let _: WlOutput = globals.bind(&handle, 1..=4, ()).unwrap();
        seat.get_pointer(&handle, ());
        seat.get_keyboard(&handle, ());
        let surface = wl_compositor.create_surface(&handle, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &handle, ());
        let toplevel = xdg_surface.get_toplevel(&handle, ());
        toplevel.set_title(title.into());
        if let Some(app_id) = app_id {
            toplevel.set_app_id(app_id.into());
        }
        surface.commit();
        let mut client = Client::default();
        while !client.configured {
            queue.blocking_dispatch(&mut client).unwrap();
        }
        Self {
            queue,
            client,
            handle,
            shm,
            wl_compositor,
            subcompositor,
            wm_base,
            seat,
            text_inputs,
            surface,
            xdg_surface,
            toplevel,
            buffer: None,
        }
    }

    /// Waits for the compositor to configure the window at another size, and
    /// returns that size, where 0 leaves a side to the client.
    fn resized(&mut self) -> (i32, i32) {
        loop {
            if let Some(size) = self.client.resized.take() {
                return size;
            }
            self.queue.blocking_dispatch(&mut self.client).unwrap();
        }
    }

    /// Waits for the compositor to ask the window to close.
    fn asked_to_close(&mut self) {
        while !self.client.asked_to_close {
            self.queue.blocking_dispatch(&mut self.client).unwrap();
        }
    }

    /// Shows the last buffer again, all of it changed, as a spinner does.
    fn redraw(&mut self, width: i32, height: i32) {
        self.surface.attach(self.buffer.as_ref(), 0, 0);
        self.surface.damage_buffer(0, 0, width, height);
        self.surface.commit();
        self.queue.roundtrip(&mut self.client).unwrap();
    }

    /// Asks to hear when the window may draw again, redraws as
    /// [`Opened::redraw`] does, and waits to hear. Returns the time that
    /// the compositor gave, in milliseconds.
    fn redraw_when_told(&mut self, width: i32, height: i32) -> u32 {
        self.surface.frame(&self.handle, ());
        self.redraw(width, height);
        self.told()
    }

    /// Waits for the compositor to say that a surface may draw again, and
    /// returns the time it gave, in milliseconds. It fails after [`HANG`],
    /// as a guard against a hang.
    fn told(&mut self) -> u32 {
        let until = Instant::now() + HANG;
        loop {
            if let Some(time) = self.client.told.take() {
                return time;
            }
            self.queue.flush().unwrap();
            if let Some(read) = self.queue.prepare_read() {
                let mut polled = libc::pollfd {
                    fd: read.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let left = until.saturating_duration_since(Instant::now()).as_millis();
                let left = libc::c_int::try_from(left).unwrap_or(libc::c_int::MAX);
                // SAFETY: the pointer and count describe `polled`, which
                // outlives the call.
                let ready = unsafe { libc::poll(&raw mut polled, 1, left) };
                assert!(ready > 0, "no surface was told to draw within {HANG:?}");
                read.read().unwrap();
            }
            self.queue.dispatch_pending(&mut self.client).unwrap();
        }
    }

    /// A buffer of `width` by `height` pixels, each `pixel` as a
    /// little-endian XRGB number, from the file at `pool`.
    fn buffer(&self, pool: &Path, width: i32, height: i32, pixel: u32) -> WlBuffer {
        self.buffer_in(wl_shm::Format::Xrgb8888, pool, width, height, pixel)
    }

    /// The buffer that [`Opened::buffer`] gives, in `format`.
    fn buffer_in(
        &self,
        format: wl_shm::Format,
        pool: &Path,
        width: i32,
        height: i32,
        pixel: u32,
    ) -> WlBuffer {
        let stride = width * 4;
        let mut pool_file = File::create_new(pool).unwrap();
        let pixels = pixel
            .to_le_bytes()
            .repeat(usize::try_from(width * height).unwrap());
        pool_file.write_all(&pixels).unwrap();
        let pool = (self.shm).create_pool(pool_file.as_fd(), stride * height, &self.handle, ());
        pool.create_buffer(0, width, height, stride, format, &self.handle, ())
    }

    /// Shows a buffer of `width` by `height` pixels, each `pixel` as a
    /// little-endian XRGB number, from the file at `pool`. Returns once the
    /// compositor has handled it.
    fn show(&mut self, pool: &Path, width: i32, height: i32, pixel: u32) {
        self.show_buffer(self.buffer(pool, width, height, pixel));
    }

    /// Shows `buffer`, and says that everything changed, with no size, as
    /// many apps do. Returns once the compositor has handled it.
    fn show_buffer(&mut self, buffer: WlBuffer) {
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        self.surface.commit();
        self.buffer = Some(buffer);
        // The compositor handles a client's requests in order, so it has
        // handled the commit when it answers the round trip.
        self.queue.roundtrip(&mut self.client).unwrap();
    }

    /// Hears all that the compositor tells the client, once it has handled
    /// everything it already has.
    fn hear(&mut self, compositor: &Compositor) {
        compositor.windows();
        self.queue.roundtrip(&mut self.client).unwrap();
    }

    /// What the pointer told the window since this last asked, once the
    /// compositor has handled everything it already has.
    fn pointed(&mut self, compositor: &Compositor) -> Vec<&'static str> {
        self.hear(compositor);
        mem::take(&mut self.client.pointed)
    }

    /// The surface that has the keyboard, if it is one of the client's, once
    /// the compositor has handled everything it already has.
    fn focus(&mut self, compositor: &Compositor) -> Option<WlSurface> {
        self.hear(compositor);
        self.client.focus.clone()
    }

    /// Whether the window became active, or no longer was, each time that
    /// changed since this last asked, once the compositor has handled
    /// everything it already has.
    fn activated(&mut self, compositor: &Compositor) -> Vec<bool> {
        self.hear(compositor);
        mem::take(&mut self.client.activated)
    }

    /// The popups that the compositor dismissed since this last asked, in
    /// order, once it has handled everything it already has.
    fn dismissed(&mut self, compositor: &Compositor) -> Vec<XdgPopup> {
        self.hear(compositor);
        mem::take(&mut self.client.dismissed)
    }

    /// Makes a popup of `parent`, `width` by `height` at `x` and `y` of it,
    /// as [`Opened::positioned`] does.
    fn popup(
        &mut self,
        parent: &XdgSurface,
        (x, y, width, height): (i32, i32, i32, i32),
        grabs: bool,
    ) -> Popup {
        let placed = positioner(self, x, y, width, height);
        self.positioned(parent, &placed, grabs)
    }

    /// Makes a popup of `parent` where `placed` puts it, which has no buffer
    /// yet, and asks for a grab when `grabs`. Returns once the compositor
    /// has handled its first commit.
    fn positioned(&mut self, parent: &XdgSurface, placed: &XdgPositioner, grabs: bool) -> Popup {
        let (surface, xdg_surface) = self.unassigned();
        let popup = xdg_surface.get_popup(Some(parent), placed, &self.handle, ());
        if grabs {
            popup.grab(&self.seat, self.client.pressed);
        }
        surface.commit();
        self.queue.roundtrip(&mut self.client).unwrap();
        Popup {
            surface,
            xdg_surface,
            popup,
        }
    }

    /// Makes a surface that is no window or popup yet.
    fn unassigned(&self) -> (WlSurface, XdgSurface) {
        let surface = self.wl_compositor.create_surface(&self.handle, ());
        let xdg_surface = (self.wm_base).get_xdg_surface(&surface, &self.handle, ());
        (surface, xdg_surface)
    }

    /// Makes `popup` a popup of `parent`, and waits for nothing.
    fn popup_of(&self, popup: &XdgSurface, parent: &XdgSurface) {
        let placed = positioner(self, 10, 10, 50, 40);
        popup.get_popup(Some(parent), &placed, &self.handle, ());
    }

    /// Shows `buffer` in `popup`, which the compositor just configured.
    /// Returns once the compositor has handled it.
    fn show_popup(&mut self, popup: &Popup, buffer: &WlBuffer) {
        self.client.popup = None;
        popup.surface.attach(Some(buffer), 0, 0);
        popup.surface.commit();
        self.queue.roundtrip(&mut self.client).unwrap();
    }

    /// Opens a menu of `parent`, 50 by 40 at `x` and `y` of it, which asks
    /// for a grab, as a menu does, and shows a buffer from the file at
    /// `pool`.
    fn menu(&mut self, parent: &XdgSurface, (x, y): (i32, i32), pool: &Path) -> Popup {
        let menu = self.popup(parent, (x, y, 50, 40), true);
        let buffer = self.buffer(pool, 50, 40, 0x0077_8899);
        self.show_popup(&menu, &buffer);
        fs::remove_file(pool).unwrap();
        menu
    }

    /// Destroys `popup`. Returns once the compositor has handled it.
    fn close_popup(&mut self, popup: &Popup) {
        popup.popup.destroy();
        popup.xdg_surface.destroy();
        popup.surface.destroy();
        self.queue.roundtrip(&mut self.client).unwrap();
    }

    /// Opens another window of the app, 40 by 40, which belongs to its
    /// first, and shows a buffer from the file at `pool`. Returns once the
    /// compositor has handled it.
    fn dialog(&mut self, pool: &Path) -> (WlSurface, XdgSurface, XdgToplevel) {
        let (surface, xdg_surface) = self.unassigned();
        let toplevel = xdg_surface.get_toplevel(&self.handle, ());
        toplevel.set_parent(Some(&self.toplevel));
        surface.commit();
        self.queue.roundtrip(&mut self.client).unwrap();
        surface.attach(Some(&self.buffer(pool, 40, 40, 0)), 0, 0);
        surface.commit();
        self.queue.roundtrip(&mut self.client).unwrap();
        (surface, xdg_surface, toplevel)
    }

    /// Destroys the window. Returns once the compositor has handled it.
    fn close(mut self) {
        self.toplevel.destroy();
        self.xdg_surface.destroy();
        self.surface.destroy();
        self.queue.roundtrip(&mut self.client).unwrap();
    }
}

/// A popup of a client's window.
struct Popup {
    surface: WlSurface,
    xdg_surface: XdgSurface,
    popup: XdgPopup,
}

#[test]
fn a_client_maps_a_toplevel_with_a_shared_memory_buffer_and_the_compositor_lists_it() {
    let compositor = Compositor::start("compositor-window");
    let mut opened = Opened::new(&compositor, "probe", None);
    // It has seen the toplevel, which has no buffer yet.
    assert_eq!(compositor.windows(), []);

    let (width, height) = (4, 4);
    opened.show(&compositor.directory.link.join("pool"), width, height, 0);
    assert_eq!(
        compositor.windows(),
        [Window {
            id: 1,
            title: "probe".into(),
            app_id: String::new(),
            x: 0,
            y: 0,
            width: width.unsigned_abs(),
            height: height.unsigned_abs(),
            focused: true,
        }]
    );

    compositor.stop();
}

/// What the compositor answers the init's `request`.
fn ask(compositor: &Compositor, request: ToCompositor) -> Result<Carried, String> {
    asking(compositor, request).join().unwrap().0
}

/// Asks the compositor the init's `request` from a thread of its own, which
/// gives what it answers, and how long the answer took.
fn asking(
    compositor: &Compositor,
    request: ToCompositor,
) -> JoinHandle<(Result<Carried, String>, Duration)> {
    let (mut init, theirs) = UnixStream::pair().unwrap();
    compositor.answer_init(theirs);
    thread::spawn(move || {
        let start = Instant::now();
        request.write(&mut init).unwrap();
        (mcp::compositor_answer(&mut init, &request), start.elapsed())
    })
}

/// Each window the compositor lists, as its ID, position, size, and whether
/// it has the keyboard.
fn listed(compositor: &Compositor) -> Vec<(u32, i32, i32, u32, u32, bool)> {
    (compositor.windows().into_iter())
        .map(|window| {
            let Window {
                id,
                x,
                y,
                width,
                height,
                focused,
                ..
            } = window;
            (id, x, y, width, height, focused)
        })
        .collect()
}

/// A move of the window with the ID `window` to `x` and `y`, with `size`.
fn moved(window: u32, x: u16, y: u16, size: Option<(u16, u16)>) -> ToCompositor {
    ToCompositor::Move {
        window,
        to: Point { x, y },
        size,
    }
}

/// The left button, as evdev numbers it.
const BTN_LEFT: u16 = 0x110;

/// One event from the pointer.
fn event(kind: u16, code: u16, value: i32) -> Event {
    Event {
        kind,
        code,
        value,
        time: 0,
    }
}

/// Clicks the left button at `x` and `y`, as the pointer would.
fn click(compositor: &Compositor, x: i32, y: i32) {
    let mut events = vec![event(EV_ABS, ABS_X, x), event(EV_ABS, ABS_Y, y)];
    events.extend(pressed());
    compositor.input(events);
}

/// Drags with the left button from `from` to `to`, as the `drag` tool does.
fn drag(compositor: &Compositor, from: (i32, i32), to: (i32, i32)) {
    compositor.input([moved_and(from, 1), moved_and(to, 0)].concat());
}

/// The pointer's move to `x` and `y`, in a report of its own.
fn moved_to((x, y): (i32, i32)) -> Vec<Event> {
    vec![
        event(EV_ABS, ABS_X, x),
        event(EV_ABS, ABS_Y, y),
        event(EV_SYN, SYN_REPORT, 0),
    ]
}

/// The pointer's move to `to`, and then its left button's press or release,
/// as `value` says, each in a report of its own.
fn moved_and(to: (i32, i32), value: i32) -> Vec<Event> {
    let mut events = moved_to(to);
    events.push(event(EV_KEY, BTN_LEFT, value));
    events.push(event(EV_SYN, SYN_REPORT, 0));
    events
}

/// Clicks the left button where the pointer is, as the kernel reports a
/// click at the pointer's own position, with no motion.
fn press(compositor: &Compositor) {
    compositor.input(pressed());
}

/// The left button's press and release, each in a report of its own.
fn pressed() -> Vec<Event> {
    let report = event(EV_SYN, SYN_REPORT, 0);
    vec![
        event(EV_KEY, BTN_LEFT, 1),
        report,
        event(EV_KEY, BTN_LEFT, 0),
        report,
    ]
}

// spec(OS): | `click` | `x`, `y`, and optionally `button` (`left`, `middle`, or `right`, `left` by default) and `count` (1 by default, 2 for a double click, or 3 for a triple click) | Moves the pointer there and clicks |
#[test]
fn a_click_reaches_the_window_under_a_pointer_that_did_not_move() {
    let compositor = Compositor::start("compositor-pointer");
    let directory = &compositor.directory.link;
    let clicked = ["enter", "press", "release"];
    click(&compositor, 10, 10);

    // A window opens under the pointer.
    let mut under = Opened::new(&compositor, "under", None);
    under.show(&directory.join("under"), 100, 50, 0);
    press(&compositor);
    assert_eq!(under.pointed(&compositor), clicked);

    // A window opens over it.
    let mut over = Opened::new(&compositor, "over", None);
    over.show(&directory.join("over"), 40, 40, 0);
    press(&compositor);
    assert_eq!(over.pointed(&compositor), clicked);
    assert_eq!(under.pointed(&compositor), ["leave"]);

    // The window over it closes.
    over.close();
    press(&compositor);
    assert_eq!(under.pointed(&compositor), clicked);

    // A window opens over it, then moves away.
    let mut moving = Opened::new(&compositor, "moving", None);
    moving.show(&directory.join("moving"), 40, 40, 0);
    press(&compositor);
    assert_eq!(moving.pointed(&compositor), clicked);
    assert_eq!(under.pointed(&compositor), ["leave"]);
    assert_eq!(
        ask(&compositor, moved(3, 200, 200, None)),
        Ok(Carried::Settled)
    );
    press(&compositor);
    assert_eq!(under.pointed(&compositor), clicked);
    assert_eq!(moving.pointed(&compositor), ["leave"]);

    compositor.stop();
}

/// The keys for Caps Lock, `y`, and `1` on a US keyboard, as evdev numbers
/// them.
const KEY_CAPSLOCK: u16 = 58;
const KEY_Y: u16 = 21;
const KEY_1: u16 = 2;

/// Presses the keys in `codes`, one after another.
fn press_keys(compositor: &Compositor, codes: &[u16]) {
    let report = event(EV_SYN, SYN_REPORT, 0);
    let pressed = (codes.iter()).flat_map(|code| {
        let (down, up) = (event(EV_KEY, *code, 1), event(EV_KEY, *code, 0));
        [down, report, up, report]
    });
    compositor.input(pressed.collect());
}

// spec(OS): `type` is the exception, because it types any text: the compositor in the guest, and not the virtual keyboard, types a text with a character that isn't printable ASCII, a newline, or a tab, or that the layout has no keys for.
#[test]
fn a_text_that_no_layout_types_reaches_the_window_and_the_next_key_has_the_layout_before_it() {
    let compositor = Compositor::start("compositor-type");
    compositor.layout("us,de").unwrap();
    compositor.select_layout(1);
    let mut window = Opened::new(&compositor, "type", None);
    window.show(&compositor.directory.link.join("type"), 100, 50, 0);
    // In the German layout, with Caps Lock on, which capitalizes letters
    // and not digits.
    press_keys(&compositor, &[KEY_CAPSLOCK, KEY_Y, KEY_1]);

    // More characters than one keymap has keys for, and more than a window
    // gets before it must catch up.
    let many: String = ('\u{100}'..'\u{200}').collect();
    let text = format!("Grüße 😀\t{many}{}", "äö".repeat(600));
    let typing = asking(&compositor, ToCompositor::Type(text.clone()));
    let mut expected = format!("Z1{text}");
    while !typing.is_finished() {
        window.queue.roundtrip(&mut window.client).unwrap();
    }
    window.queue.roundtrip(&mut window.client).unwrap();
    assert_eq!(window.client.typed, expected);
    assert_eq!(typing.join().unwrap().0, Ok(Carried::Settled));

    press_keys(&compositor, &[KEY_Y, KEY_1, KEY_CAPSLOCK, KEY_Y]);
    expected += "Z1z";

    // A keymap that comes after a text stays, though the text's goes: one
    // whose only key, Y on a US keyboard, gives q.
    let typed = ask(&compositor, ToCompositor::Type("ü".to_owned()));
    assert_eq!(typed, Ok(Carried::Settled));
    let keymap = compositor.directory.link.join("keymap");
    let only = "xkb_keymap { xkb_keycodes { <AD06> = 29; }; xkb_types { }; \
                xkb_compat { }; xkb_symbols { key <AD06> { [ q ] }; }; };";
    std::fs::write(&keymap, only).unwrap();
    let no_layout = compositor.directory.link.join("layout");
    compositor.take_keymap(keymap, no_layout).unwrap();
    press_keys(&compositor, &[KEY_Y]);
    expected += "üq";
    // It answers once it has handled the keys.
    compositor.windows();
    window.queue.roundtrip(&mut window.client).unwrap();
    assert_eq!(window.client.typed, expected);

    compositor.stop();
}

/// The keys for Num Lock, the keypad's 7, and `a`.
const KEY_NUMLOCK: u16 = 69;
const KEY_KP7: u16 = 71;
const KEY_A: u16 = 30;

/// A desktop that `ap`'s window shows, whose compositor takes the keymap and
/// the layout from files, as the init keeps them.
struct Shown {
    compositor: Arc<Compositor>,
    keymap: PathBuf,
    layout: PathBuf,
}

impl Shown {
    fn new(compositor: &Arc<Compositor>) -> Self {
        let directory = &compositor.directory.link;
        Self {
            compositor: Arc::clone(compositor),
            keymap: directory.join("keymap"),
            layout: directory.join("layout"),
        }
    }

    fn take_keymap(&self) {
        let (keymap, layout) = (self.keymap.clone(), self.layout.clone());
        self.compositor.take_keymap(keymap, layout).unwrap();
    }
}

impl Desktop for Shown {
    fn open_display(&self) {}

    fn send(&self, _: Kind, events: &[Sent]) {
        let events = events
            .iter()
            .map(|sent| event(sent.kind, sent.code, sent.value));
        self.compositor.input(events.collect());
    }

    fn keymap(&self, keymap: &[u8]) {
        fs::write(&self.keymap, keymap).unwrap();
        let _ = fs::remove_file(&self.layout);
        self.take_keymap();
    }

    fn select_layout(&self, index: u32, locked: u32) {
        fs::write(&self.layout, format!("{index} {locked}")).unwrap();
        self.take_keymap();
    }
}

// spec(Run): On Linux, the desktop's Num Lock and Caps Lock become as they are in your session when the window gets your keyboard, and when you click in it or either changes while it has your keyboard.
#[test]
fn the_locks_of_your_session_are_those_of_the_desktop_in_its_window() {
    let reached = Directory::new("compositor-locks");
    let environment = [
        ("XDG_RUNTIME_DIR", reached.link.as_os_str()),
        ("WAYLAND_DISPLAY", OsStr::new(SOCKET)),
    ];
    let name = "the_locks_of_your_session_are_those_of_the_desktop_in_its_window";
    if !alone(name, &environment) {
        return;
    }
    let session = Compositor::start("compositor-locks-session");
    let socket = Path::new(&env::var_os("XDG_RUNTIME_DIR").unwrap()).join(SOCKET);
    symlink(session.directory.link.join(SOCKET), socket).unwrap();
    let desktop = Arc::new(Compositor::start("compositor-locks-desktop"));
    let mut app = Opened::new(&desktop, "app", None);
    app.show(&desktop.directory.link.join("app"), 100, 50, 0);
    // What the app types, each time it has got `a` in either case.
    let mut typed = Vec::new();
    let mut hear = || {
        while !app.client.typed.ends_with(['a', 'A']) {
            app.queue.blocking_dispatch(&mut app.client).unwrap();
        }
        typed.push(mem::take(&mut app.client.typed));
    };

    // Num Lock is on before the window opens, and no app hears its key.
    press_keys(&session, &[KEY_NUMLOCK]);
    // It answers once it has handled the key.
    session.windows();
    let (screen, _sharing) = Screen::new().unwrap();
    let window = ApWindow::open("ap", &screen, Shown::new(&desktop)).unwrap();
    press_keys(&session, &[KEY_KP7, KEY_A]);
    hear();
    // Each lock changes with its key.
    press_keys(&session, &[KEY_NUMLOCK, KEY_CAPSLOCK, KEY_KP7, KEY_A]);
    hear();

    // Caps Lock goes off while another window has the keyboard.
    let mut other = Opened::new(&session, "other", None);
    other.show(&session.directory.link.join("other"), 100, 50, 0);
    press_keys(&session, &[KEY_CAPSLOCK]);
    session.windows();
    other.close();
    press_keys(&session, &[KEY_A]);
    hear();

    // An agent turns it on in the desktop, until you click in the window.
    press_keys(&desktop, &[KEY_CAPSLOCK, KEY_A]);
    hear();
    click(&session, 10, 10);
    press_keys(&session, &[KEY_A]);
    hear();

    assert_eq!(typed, ["7a", "A", "a", "A", "a"]);
    window.close().unwrap();
    session.stop();
    Arc::into_inner(desktop).unwrap().stop();
}

// spec(OS): `type` is the exception, because it types any text: the compositor in the guest, and not the virtual keyboard, types a text with a character that isn't printable ASCII, a newline, or a tab, or that the layout has no keys for.
#[test]
fn an_app_gets_a_character_past_u_ffff_as_text_while_it_takes_text() {
    let compositor = Compositor::start("compositor-text-input");
    let directory = &compositor.directory.link;
    let mut window = Opened::new(&compositor, "text", None);
    // What `window` got of the text, and what its text input heard.
    let typed = |window: &mut Opened, text: &str| {
        let typed = ask(&compositor, ToCompositor::Type(text.to_owned()));
        assert_eq!(typed, Ok(Carried::Settled));
        window.queue.roundtrip(&mut window.client).unwrap();
        let client = &mut window.client;
        (
            mem::take(&mut client.typed),
            mem::take(&mut client.text_input).join(" "),
        )
    };
    let got = |typed: &str, heard: &str| (typed.to_owned(), heard.to_owned());

    // One of its text inputs is there before the window has the keyboard,
    // and the other comes after. It takes no text until it asks.
    let input = (window.text_inputs).get_text_input(&window.seat, &window.handle, ());
    window.show(&directory.join("text"), 100, 50, 0);
    let late = (window.text_inputs).get_text_input(&window.seat, &window.handle, ());
    window.queue.roundtrip(&mut window.client).unwrap();
    assert_eq!(typed(&mut window, "漢😀"), got("漢😀", "enter enter"));
    late.destroy();

    // It asks with its first commit, and its second changes nothing.
    input.enable();
    input.commit();
    input.commit();
    window.queue.roundtrip(&mut window.client).unwrap();
    assert_eq!(typed(&mut window, "漢😀a𠀀"), got("漢<😀>a<𠀀>", "2 2"));

    // Past 48 different characters, Shift releases before text input and
    // resumes for the shifted key after it.
    let prefix: String = ('\u{100}'..'\u{131}').collect();
    let mixed = format!("{prefix}😀\u{131}");
    assert_eq!(
        typed(&mut window, &mixed),
        got(&format!("{prefix}<😀>\u{131}"), "2")
    );

    // Another app's window, which has no text input, takes the keyboard.
    // What the first asks for meanwhile counts for nothing, even once it
    // commits it with the keyboard back, so it asks again.
    let mut other = Opened::new(&compositor, "other", None);
    other.show(&directory.join("other"), 40, 40, 0);
    input.enable();
    input.commit();
    input.enable();
    window.queue.roundtrip(&mut window.client).unwrap();
    assert_eq!(typed(&mut other, "😀"), got("😀", ""));
    let focused = ask(&compositor, ToCompositor::Focus(1));
    assert_eq!(focused, Ok(Carried::Settled));
    input.commit();
    window.queue.roundtrip(&mut window.client).unwrap();
    assert_eq!(typed(&mut window, "😀"), got("😀", "leave enter"));
    input.enable();
    input.commit();
    window.queue.roundtrip(&mut window.client).unwrap();
    assert_eq!(typed(&mut window, "😀"), got("<😀>", "5"));

    // It takes no more.
    input.disable();
    input.commit();
    window.queue.roundtrip(&mut window.client).unwrap();
    assert_eq!(typed(&mut window, "😀"), got("😀", ""));

    compositor.stop();
}

// spec(OS): | `drag` | `x`, `y`, `to_x`, and `to_y` | Presses the left button at one point, moves to the other, and releases it |
#[test]
fn a_click_where_a_drag_ended_reaches_the_window_under_the_pointer() {
    let compositor = Compositor::start("compositor-drag");
    let directory = &compositor.directory.link;
    let mut from = Opened::new(&compositor, "from", None);
    from.show(&directory.join("from"), 100, 50, 0);
    let mut to = Opened::new(&compositor, "to", None);
    to.show(&directory.join("to"), 40, 40, 0);
    assert_eq!(
        ask(&compositor, moved(2, 200, 200, None)),
        Ok(Carried::Settled)
    );

    drag(&compositor, (10, 10), (210, 210));
    press(&compositor);
    assert_eq!(to.pointed(&compositor), ["enter", "press", "release"]);
    // While the button is held, the window the drag started in hears the
    // move once, and nothing more.
    assert_eq!(
        from.pointed(&compositor),
        ["enter", "press", "motion", "release", "leave"]
    );

    compositor.stop();
}

// spec(OS): | `focus` | `window` | Raises the window and gives it the keyboard |
// spec(OS): | `move` | `window`, `x`, and `y`, and optionally `width` and `height` together | Moves the window, and resizes it when given a size |
// spec(OS): | `close` | `window` | Asks the window to close, as its own close button would |
// spec(OS): Every tool that sends input or changes a window waits this way, the pixel-level tools too, and each step of a batch waits before the next one starts.
// spec(OS): `move` keeps the window's place among the windows over and under it.
// spec(OS): `move` refuses a point off the screen, and cuts a size larger than the screen's to the screen's.
// spec(OS): A window stays wholly on the screen, so one that is moved or grows where it wouldn't fit goes as far left and up as it must.
#[test]
fn the_init_focuses_moves_and_closes_a_window_once_the_screen_settles() {
    let compositor = Compositor::start("compositor-change");
    let directory = &compositor.directory.link;
    let mut under = Opened::new(&compositor, "under", None);
    under.show(&directory.join("under"), 100, 50, 0x0011_2233);
    let mut over = Opened::new(&compositor, "over", None);
    over.show(&directory.join("over"), 40, 40, 0x00aa_bbcc);
    assert_eq!(
        listed(&compositor),
        [(1, 0, 0, 100, 50, false), (2, 0, 0, 40, 40, true)]
    );

    // Focus raises the first, and gives it the keyboard, once nothing has
    // been drawn for a quiet time.
    let (focused, took) = asking(&compositor, ToCompositor::Focus(1)).join().unwrap();
    assert_eq!(focused, Ok(Carried::Settled));
    assert!(took >= QUIET, "{took:?}");
    assert_eq!(
        listed(&compositor),
        [(1, 0, 0, 100, 50, true), (2, 0, 0, 40, 40, false)]
    );

    // A move of the second leaves it under the first, so a click where
    // both are goes to the first.
    let (moved_under, took) = asking(&compositor, moved(2, 50, 10, None)).join().unwrap();
    assert_eq!(moved_under, Ok(Carried::Settled));
    assert!(took >= QUIET, "{took:?}");
    click(&compositor, 60, 20);
    assert_eq!(
        listed(&compositor),
        [(1, 0, 0, 100, 50, true), (2, 50, 10, 40, 40, false)]
    );

    // A window moved where it wouldn't fit stays wholly on the screen, and
    // a point off the screen is refused.
    assert_eq!(
        ask(&compositor, moved(1, 1279, 799, None)),
        Ok(Carried::Settled)
    );
    assert_eq!(listed(&compositor)[0], (1, 1180, 750, 100, 50, true));
    for (x, y) in [(1280, 0), (0, 800)] {
        assert_eq!(
            ask(&compositor, moved(1, x, y, None)),
            Err(format!("({x}, {y}) is outside the 1280 by 800 screen"))
        );
    }

    // A move with a size asks the window to take it, no larger than the
    // screen, and places it as that size fits.
    let resizing = asking(&compositor, moved(2, 1200, 700, Some((200, 150))));
    assert_eq!(over.resized(), (200, 150));
    over.show(&directory.join("resized"), 200, 150, 0x00aa_bbcc);
    assert_eq!(resizing.join().unwrap().0, Ok(Carried::Settled));
    assert_eq!(listed(&compositor)[1], (2, 1080, 650, 200, 150, false));
    let cut = asking(&compositor, moved(2, 0, 0, Some((u16::MAX, 1))));
    assert_eq!(over.resized(), (1280, 1));
    over.show(&directory.join("cut"), 1280, 1, 0x00aa_bbcc);
    assert_eq!(cut.join().unwrap().0, Ok(Carried::Settled));
    assert_eq!(listed(&compositor)[1], (2, 0, 0, 1280, 1, false));

    // A window that grows past the screen's edge moves left as far as it
    // must.
    assert_eq!(
        ask(&compositor, moved(2, 1000, 0, Some((100, 1)))),
        Ok(Carried::Settled)
    );
    assert_eq!(over.resized(), (100, 1));
    over.show(&directory.join("grown"), 400, 1, 0x00aa_bbcc);
    assert_eq!(listed(&compositor)[1], (2, 880, 0, 400, 1, false));

    // Close asks the window to close, which it does.
    assert_eq!(
        ask(&compositor, ToCompositor::Close(2)),
        Ok(Carried::Settled)
    );
    over.asked_to_close();
    over.close();
    assert_eq!(listed(&compositor), [(1, 1180, 750, 100, 50, true)]);

    // Each fails for a window that isn't there.
    for request in [
        ToCompositor::Focus(2),
        moved(2, 0, 0, None),
        ToCompositor::Close(2),
    ] {
        assert_eq!(
            ask(&compositor, request.clone()),
            Err("no window has the ID 2".to_owned()),
            "{request:?}"
        );
    }

    compositor.stop();
}

// spec(OS): If the screen is still changing 3 seconds after the action sent its last input, as with a video or a spinner, the action returns anyway and says so.
#[test]
fn a_change_to_a_window_that_keeps_drawing_returns_at_the_limit_and_says_so() {
    let compositor = Compositor::start("compositor-spinner");
    let mut spinner = Opened::new(&compositor, "spinner", None);
    spinner.show(&compositor.directory.link.join("spinner"), 8, 8, 0);
    let sent = Instant::now();
    let focusing = asking(&compositor, ToCompositor::Focus(1));
    let (done, finished) = mpsc::channel();
    let watching = thread::spawn(move || {
        let answer = focusing.join().unwrap();
        done.send(Instant::now()).unwrap();
        answer
    });
    // Each redraw, as when it started and when the compositor had drawn
    // it, until the answer comes.
    let mut redraws = vec![(sent, sent)];
    let answered = loop {
        if let Ok(answered) = finished.try_recv() {
            break answered;
        }
        let began = Instant::now();
        spinner.redraw(8, 8);
        redraws.push((began, Instant::now()));
    };
    redraws.retain(|(began, _)| *began < answered);
    redraws.push((answered, answered));
    // The longest the compositor could have gone without drawing.
    let gap = (redraws.windows(2))
        .map(|pair| pair[1].1.duration_since(pair[0].0))
        .max()
        .unwrap_or_default();
    let (answer, took) = watching.join().unwrap();
    assert!(
        [Ok(Carried::Settled), Ok(Carried::Unsettled)].contains(&answer),
        "{answer:?}"
    );
    if gap < QUIET {
        assert_eq!(answer, Ok(Carried::Unsettled), "{gap:?}");
    }
    if answer == Ok(Carried::Unsettled) {
        assert!(took >= LIMIT, "{took:?}");
    }
    compositor.stop();
}

/// Checks that the screen shows `expected` at each `x` and `y`, as an RGB
/// number.
#[track_caller]
fn assert_screen(compositor: &Compositor, expected: impl Fn(i32, i32) -> u32) {
    let screen = compositor.screen();
    assert_eq!((screen.width, screen.height), (1280, 800));
    let places = (0..800).flat_map(|y| (0..1280).map(move |x| (x, y)));
    for ((x, y), pixel) in places.zip(screen.pixels.as_chunks::<4>().0) {
        let shown = u32::from_le_bytes(*pixel) & 0x00ff_ffff;
        assert!(
            shown == expected(x, y),
            "{shown:06x} at {x}, {y}, not {:06x}",
            expected(x, y)
        );
    }
}

// spec(OS): **Settled results.** An action returns once the screen has stopped changing, which is when the compositor has drawn nothing new for 250 milliseconds.
#[test]
fn a_window_that_draws_under_one_that_hides_it_does_not_keep_an_action_waiting() {
    let compositor = Compositor::start("compositor-covered");
    let directory = &compositor.directory.link;
    let mut under = Opened::new(&compositor, "under", None);
    // It changes size with its colour, as a window that lays itself out
    // again does.
    let frames = [
        (
            under.buffer(&directory.join("small"), 60, 40, 0x0011_2233),
            60,
        ),
        (
            under.buffer(&directory.join("large"), 90, 40, 0x0044_5566),
            90,
        ),
    ];
    under.show_buffer(frames[0].0.clone());
    let mut over = Opened::new(&compositor, "over", None);
    // The second says that it's opaque only by its opaque region, as an app
    // that draws its own shadows does.
    let opaque = over.buffer(&directory.join("opaque"), 100, 80, 0x00aa_bbcc);
    let format = wl_shm::Format::Argb8888;
    let shadowed = over.buffer_in(format, &directory.join("shadowed"), 100, 80, 0xffcc_bbaa);
    let region = over.wl_compositor.create_region(&over.handle, ());
    region.add(0, 0, 95, 80);
    for (cover, region, shown) in [
        (opaque, None, 0x00aa_bbcc),
        (shadowed, Some(&region), 0x00cc_bbaa),
    ] {
        over.surface.set_opaque_region(region);
        over.show_buffer(cover);
        let focusing = asking(&compositor, ToCompositor::Focus(2));
        let mut last = 0;
        for next in [1, 0].into_iter().cycle() {
            under.surface.frame(&under.handle, ());
            // The window on top says that a part with no area changed.
            over.surface.damage(50, 20, 0, 0);
            over.surface.commit();
            over.queue.roundtrip(&mut over.client).unwrap();
            under.show_buffer(frames[next].0.clone());
            under.told();
            last = next;
            if focusing.is_finished() {
                break;
            }
        }
        assert_eq!(focusing.join().unwrap().0, Ok(Carried::Settled));
        let covered = |x, y| {
            if (0..100).contains(&x) && y < 80 {
                shown
            } else {
                0
            }
        };
        assert_screen(&compositor, covered);

        // What it drew last shows once the other moves away.
        let (width, colour) = (frames[last].1, [0x0011_2233, 0x0044_5566][last]);
        let behind = |x, y| if x < width && y < 40 { colour } else { 0 };
        assert_eq!(
            ask(&compositor, moved(2, 200, 0, None)),
            Ok(Carried::Settled)
        );
        assert_screen(&compositor, |x, y| covered(x - 200, y).max(behind(x, y)));
        assert_eq!(ask(&compositor, moved(2, 0, 0, None)), Ok(Carried::Settled));
        assert_screen(&compositor, covered);
    }

    // And once the other closes.
    under.show_buffer(frames[1].0.clone());
    under.show_buffer(frames[0].0.clone());
    assert_screen(
        &compositor,
        |x, y| if x < 100 && y < 80 { 0x00cc_bbaa } else { 0 },
    );
    over.close();
    assert_screen(
        &compositor,
        |x, y| if x < 60 && y < 40 { 0x0011_2233 } else { 0 },
    );
    compositor.stop();
}

// spec(OS): **Settled results.** An action returns once the screen has stopped changing, which is when the compositor has drawn nothing new for 250 milliseconds.
#[test]
fn a_window_that_draws_under_one_that_hides_part_of_it_redraws_the_rest() {
    let compositor = Compositor::start("compositor-part-covered");
    let directory = &compositor.directory.link;
    let mut under = Opened::new(&compositor, "under", None);
    under.show(&directory.join("first"), 100, 80, 0x0010_2030);
    let mut over = Opened::new(&compositor, "over", None);
    over.show(&directory.join("opaque"), 40, 50, 0x00aa_bbcc);
    assert_eq!(
        ask(&compositor, moved(2, 30, 20, None)),
        Ok(Carried::Settled)
    );
    under.show(&directory.join("second"), 100, 80, 0x0040_5060);
    assert_screen(&compositor, |x, y| match (x, y) {
        (30..70, 20..70) => 0x00aa_bbcc,
        (0..100, 0..80) => 0x0040_5060,
        _ => 0,
    });

    // One whose pixels are half see-through, with no opaque region, hides
    // nothing.
    let half = over.buffer_in(
        wl_shm::Format::Argb8888,
        &directory.join("half"),
        40,
        50,
        0x8080_8080,
    );
    over.show_buffer(half.clone());
    under.show(&directory.join("third"), 100, 80, 0x0020_4060);
    // Each channel is half of 0x20, 0x40, or 0x60, and 0x80 more.
    assert_screen(&compositor, |x, y| match (x, y) {
        (30..70, 20..70) => 0x0090_a0b0,
        (0..100, 0..80) => 0x0020_4060,
        _ => 0,
    });

    // Nor does one that says it's opaque in a buffer that it scaled, which
    // the screen shows as it is.
    let region = over.wl_compositor.create_region(&over.handle, ());
    region.add(0, 0, 20, 25);
    over.surface.set_opaque_region(Some(&region));
    over.surface.set_buffer_scale(2);
    over.show_buffer(half);
    under.show(&directory.join("fourth"), 100, 80, 0x0010_2030);
    assert_screen(&compositor, |x, y| match (x, y) {
        (30..70, 20..70) => 0x0088_9098,
        (0..100, 0..80) => 0x0010_2030,
        _ => 0,
    });
    compositor.stop();
}

// spec(OS): **Settled results.** An action returns once the screen has stopped changing, which is when the compositor has drawn nothing new for 250 milliseconds.
#[test]
fn a_change_that_a_window_reports_with_no_buffer_is_drawn_once() {
    let compositor = Compositor::start("compositor-no-buffer");
    let pool = compositor.directory.link.join("window");
    let mut opened = Opened::new(&compositor, "window", None);
    opened.show(&pool, 8, 8, 0x0011_2233);

    // It draws in the buffer that it already shows.
    let changed = 0x00aa_bbcc_u32.to_le_bytes().repeat(8 * 8);
    let shown = File::options().write(true).open(&pool).unwrap();
    shown.write_all_at(&changed, 0).unwrap();
    opened.surface.damage_buffer(0, 0, 8, 8);
    opened.surface.commit();
    opened.queue.roundtrip(&mut opened.client).unwrap();
    assert_screen(
        &compositor,
        |x, y| {
            if x < 8 && y < 8 { 0x00aa_bbcc } else { 0 }
        },
    );

    // Then it only asks to hear of each frame.
    let focusing = asking(&compositor, ToCompositor::Focus(1));
    while !focusing.is_finished() {
        opened.surface.frame(&opened.handle, ());
        opened.surface.commit();
        opened.told();
    }
    assert_eq!(focusing.join().unwrap().0, Ok(Carried::Settled));
    compositor.stop();
}

#[test]
fn a_window_that_attaches_a_buffer_has_all_that_it_reported_redrawn() {
    let compositor = Compositor::start("compositor-late-buffer");
    let directory = &compositor.directory.link;
    let mut opened = Opened::new(&compositor, "window", None);
    opened.show(&directory.join("first"), 90, 40, 0x0011_2233);
    // Two parts change before the buffer that has them comes, and the last
    // changes with it.
    for x in [0, 30] {
        opened.surface.damage_buffer(x, 0, 30, 40);
        opened.surface.commit();
        opened.queue.roundtrip(&mut opened.client).unwrap();
    }
    let second = opened.buffer(&directory.join("second"), 90, 40, 0x00aa_bbcc);
    opened.surface.attach(Some(&second), 0, 0);
    opened.surface.damage_buffer(60, 0, 30, 40);
    opened.surface.commit();
    opened.queue.roundtrip(&mut opened.client).unwrap();
    assert_screen(
        &compositor,
        |x, y| {
            if x < 90 && y < 40 { 0x00aa_bbcc } else { 0 }
        },
    );
    compositor.stop();
}

// spec(OS): The screen refreshes 60 times a second, and the compositor tells a window when to draw its next frame no more often than that.
#[test]
fn a_window_that_draws_each_frame_it_is_told_to_hears_at_most_once_a_refresh() {
    let compositor = Compositor::start("compositor-frames");
    let mut spinner = Opened::new(&compositor, "spinner", None);
    spinner.show(&compositor.directory.link.join("spinner"), 8, 8, 0);
    let times: Vec<u32> = (0..10).map(|_| spinner.redraw_when_told(8, 8)).collect();
    // The screen's refresh, as the compositor tells each client, in
    // thousandths of a hertz.
    assert_eq!(spinner.client.refresh, 60_000);
    let refresh = Duration::from_secs(1) / 60;
    // No run of frames comes within as many refreshes, though the times are
    // whole milliseconds, which can hide up to one.
    for (first, earlier) in times.iter().enumerate() {
        for (frames, later) in (1..).zip(&times[first + 1..]) {
            let apart = Duration::from_millis(u64::from(later.wrapping_sub(*earlier)));
            assert!(
                apart + Duration::from_millis(1) > refresh * frames,
                "{times:?}"
            );
        }
    }
    compositor.stop();
}

/// A positioner that puts a popup of `width` by `height` with its top left
/// corner at `x` and `y` of its parent.
fn positioner(opened: &Opened, x: i32, y: i32, width: i32, height: i32) -> XdgPositioner {
    let positioner = opened.wm_base.create_positioner(&opened.handle, ());
    positioner.set_size(width, height);
    positioner.set_anchor_rect(x, y, 1, 1);
    positioner.set_anchor(Anchor::TopLeft);
    positioner.set_gravity(Gravity::BottomRight);
    positioner
}

// spec(OS): A capture holds the window's popups too, as far as they lie over the window.
#[test]
fn a_window_s_subsurface_and_popup_are_told_when_to_draw_and_captured_with_it() {
    let compositor = Compositor::start("compositor-popup");
    let directory = &compositor.directory.link;
    let mut window = Opened::new(&compositor, "menus", None);
    window.show(&directory.join("window"), 100, 80, 0x0011_2233);
    let handle = window.handle.clone();

    // A subsurface, 20 by 10 at 10 and 20 of the window, which draws apart
    // from it.
    let inner = window.wl_compositor.create_surface(&handle, ());
    let subsurface = (window.subcompositor).get_subsurface(&inner, &window.surface, &handle, ());
    subsurface.set_position(10, 20);
    subsurface.set_desync();
    let buffer = window.buffer(&directory.join("subsurface"), 20, 10, 0x0044_5566);
    inner.attach(Some(&buffer), 0, 0);
    inner.commit();
    window.surface.frame(&handle, ());
    window.surface.commit();
    window.told();
    // Once nothing else waits to hear, a commit to it alone hears when it
    // may draw again.
    inner.frame(&handle, ());
    inner.commit();
    window.told();

    // A popup that its positioner puts at 70 and 50 of the window, 50 by
    // 40, which reaches past the window's corner. Its first commit gets
    // the place and the size.
    let popup = window.popup(&window.xdg_surface.clone(), (70, 50, 50, 40), false);
    assert_eq!(window.client.popup.take(), Some((70, 50, 50, 40)));
    let buffer = window.buffer(&directory.join("popup"), 50, 40, 0x0077_8899);
    popup.surface.frame(&handle, ());
    window.show_popup(&popup, &buffer);
    window.told();

    // The popup is the window's, and not a window of its own, and the
    // window keeps its size.
    assert_eq!(listed(&compositor), [(1, 0, 0, 100, 80, true)]);
    // A capture has the subsurface, and the popup over the window.
    let Ok(Carried::Png(png)) = ask(&compositor, ToCompositor::Capture(1)) else {
        panic!("no capture of the window");
    };
    let mut expected = Vec::new();
    for y in 0..80 {
        for x in 0..100 {
            expected.extend(match (x, y) {
                (70.., 50..) => [0x77, 0x88, 0x99],
                (10..30, 20..30) => [0x44, 0x55, 0x66],
                _ => [0x11, 0x22, 0x33],
            });
        }
    }
    assert!(decoded(&png) == (expected, 100, 80));

    // A reposition gets the new place.
    (popup.popup).reposition(&positioner(&window, 5, 15, 50, 40), 7);
    window.queue.roundtrip(&mut window.client).unwrap();
    assert_eq!(window.client.repositioned.take(), Some(7));
    assert_eq!(window.client.popup.take(), Some((5, 15, 50, 40)));
    compositor.stop();
}

// spec(OS): A Wayland window's newest popup shows over its others.
#[test]
fn a_window_s_newest_popup_shows_over_its_others_and_gets_the_click() {
    let compositor = Compositor::start("compositor-newest");
    let directory = &compositor.directory.link;
    let mut window = Opened::new(&compositor, "menus", None);
    window.show(&directory.join("window"), 100, 80, 0);
    let parent = window.xdg_surface.clone();
    // The first channel of the pixel where every popup below overlaps, and
    // the surface that gets a click there.
    let topmost = |window: &mut Opened| {
        let Ok(Carried::Png(png)) = ask(&compositor, ToCompositor::Capture(1)) else {
            panic!("no capture of the window");
        };
        let (pixels, ..) = decoded(&png);
        click(&compositor, 45, 35);
        window.hear(&compositor);
        (pixels[(35 * 100 + 45) * 3], window.client.under.clone())
    };

    let tooltip = window.popup(&parent, (10, 10, 50, 40), false);
    let buffer = window.buffer(&directory.join("tooltip"), 50, 40, 0x0011_1111);
    window.show_popup(&tooltip, &buffer);
    assert_eq!(topmost(&mut window), (0x11, Some(tooltip.surface.clone())));

    let menu = window.popup(&parent, (20, 20, 50, 40), false);
    let buffer = window.buffer(&directory.join("menu"), 50, 40, 0x0022_2222);
    window.show_popup(&menu, &buffer);
    assert_eq!(topmost(&mut window), (0x22, Some(menu.surface.clone())));

    // The older one's own popup is newer than both.
    let nested = window.popup(&tooltip.xdg_surface, (20, 15, 50, 40), false);
    let buffer = window.buffer(&directory.join("nested"), 50, 40, 0x0033_3333);
    window.show_popup(&nested, &buffer);
    assert_eq!(topmost(&mut window), (0x33, Some(nested.surface.clone())));

    window.close_popup(&nested);
    assert_eq!(topmost(&mut window), (0x22, Some(menu.surface.clone())));
    compositor.stop();
}

// spec(OS): A Wayland app's popup that wouldn't fit on the screen there flips, slides, or shrinks to fit, as far as its app allows.
#[test]
fn a_popup_that_would_not_fit_on_the_screen_goes_as_its_positioner_asks() {
    let compositor = Compositor::start("compositor-constrained");
    let directory = &compositor.directory.link;
    let mut window = Opened::new(&compositor, "menus", None);
    window.show(&directory.join("window"), 100, 80, 0);
    // The window is in the screen's bottom right corner.
    let corner = ask(&compositor, moved(1, 1180, 720, None));
    assert_eq!(corner, Ok(Carried::Settled));
    assert_eq!(listed(&compositor), [(1, 1180, 720, 100, 80, true)]);

    // A menu under a button at 10 and 20 of the window, 30 by 10, would
    // reach 10 past the screen's bottom edge, and flips over the button.
    let under = |window: &Opened, adjustment| {
        let placed = positioner(window, 10, 20, 50, 60);
        placed.set_anchor_rect(10, 20, 30, 10);
        placed.set_anchor(Anchor::BottomLeft);
        placed.set_constraint_adjustment(adjustment);
        placed
    };
    let placed = under(&window, ConstraintAdjustment::FlipY);
    let menu = window.positioned(&window.xdg_surface.clone(), &placed, false);
    assert_eq!(window.client.popup.take(), Some((10, -40, 50, 60)));
    let buffer = window.buffer(&directory.join("menu"), 50, 60, 0);
    window.show_popup(&menu, &buffer);

    // A submenu at the menu's right would reach 10 past the screen's right
    // edge, and flips to the menu's left.
    let placed = positioner(&window, 0, 0, 50, 40);
    placed.set_anchor_rect(0, 0, 50, 10);
    placed.set_anchor(Anchor::TopRight);
    placed.set_constraint_adjustment(ConstraintAdjustment::FlipX);
    let submenu = window.positioned(&menu.xdg_surface, &placed, false);
    assert_eq!(window.client.popup.take(), Some((-50, 0, 50, 40)));
    window.close_popup(&submenu);

    // A reposition goes as its own positioner asks. One that allows nothing
    // stays past the edge.
    for (adjustment, expected) in [
        (ConstraintAdjustment::FlipY, (10, -40, 50, 60)),
        (ConstraintAdjustment::SlideY, (10, 20, 50, 60)),
        (ConstraintAdjustment::ResizeY, (10, 30, 50, 50)),
        (ConstraintAdjustment::empty(), (10, 30, 50, 60)),
    ] {
        (menu.popup).reposition(&under(&window, adjustment), 7);
        window.queue.roundtrip(&mut window.client).unwrap();
        assert_eq!(window.client.repositioned.take(), Some(7));
        assert_eq!(window.client.popup.take(), Some(expected), "{adjustment:?}");
    }
    compositor.stop();
}

// spec(OS): When its window moves, a Wayland app's popup is fitted to the screen again if its app asks for that.
#[test]
fn a_popup_that_asks_for_it_is_fitted_to_the_screen_again_when_its_window_moves() {
    let compositor = Compositor::start("compositor-reactive");
    let directory = &compositor.directory.link;
    let mut window = Opened::new(&compositor, "menus", None);
    window.show(&directory.join("window"), 100, 80, 0);
    let parent = window.xdg_surface.clone();
    let buffer = window.buffer(&directory.join("menu"), 50, 60, 0);
    // A popup under a button at `x` and `y` of its parent, 30 by 10, which
    // flips over the button where it wouldn't fit under it.
    let under = |window: &Opened, (x, y), (width, height), reactive: bool| {
        let placed = positioner(window, x, y, width, height);
        placed.set_anchor_rect(x, y, 30, 10);
        placed.set_anchor(Anchor::BottomLeft);
        placed.set_constraint_adjustment(ConstraintAdjustment::FlipY);
        if reactive {
            placed.set_reactive();
        }
        placed
    };
    let go = |window: &mut Opened, x, y| {
        let gone = ask(&compositor, moved(1, x, y, None));
        assert_eq!(gone, Ok(Carried::Settled));
        window.hear(&compositor);
        window.client.popup.take()
    };

    // A menu whose app doesn't ask stays where it is under its button, past
    // the screen's bottom edge.
    let placed = under(&window, (10, 20), (50, 60), false);
    let menu = window.positioned(&parent, &placed, false);
    assert_eq!(window.client.popup.take(), Some((10, 30, 50, 60)));
    window.show_popup(&menu, &buffer);
    assert_eq!(go(&mut window, 1180, 720), None);
    window.close_popup(&menu);
    assert_eq!(go(&mut window, 0, 0), None);

    // One whose app asks hears nothing while it still fits, and flips over
    // the button once it doesn't.
    let placed = under(&window, (10, 20), (50, 60), true);
    let menu = window.positioned(&parent, &placed, false);
    assert_eq!(window.client.popup.take(), Some((10, 30, 50, 60)));
    window.show_popup(&menu, &buffer);
    assert_eq!(go(&mut window, 200, 100), None);
    assert_eq!(go(&mut window, 1180, 720), Some((10, -40, 50, 60)));

    // Until the menu's app draws it there, a submenu under its button at 0
    // and 20 of the menu would reach past the bottom edge, and flips. It
    // goes under the button once the menu has moved up.
    let inner = under(&window, (0, 20), (40, 40), true);
    let submenu = window.positioned(&menu.xdg_surface, &inner, false);
    assert_eq!(window.client.popup.take(), Some((0, -20, 40, 40)));
    let small = window.buffer(&directory.join("submenu"), 40, 40, 0);
    window.show_popup(&submenu, &small);
    assert_eq!(window.client.popup.take(), None);
    window.show_popup(&menu, &buffer);
    assert_eq!(window.client.popup.take(), Some((0, 30, 40, 40)));
    window.close_popup(&submenu);

    // The menu goes back under its button when there is room again.
    assert_eq!(go(&mut window, 0, 0), Some((10, 30, 50, 60)));
    window.close_popup(&menu);

    // One that its app hasn't drawn yet as the window moves is fitted once
    // it does.
    let menu = window.positioned(&parent, &placed, false);
    assert_eq!(window.client.popup.take(), Some((10, 30, 50, 60)));
    assert_eq!(go(&mut window, 1180, 720), None);
    window.show_popup(&menu, &buffer);
    assert_eq!(window.client.popup.take(), Some((10, -40, 50, 60)));
    compositor.stop();
}

// spec(OS): A window's app is told that the window is active while the window or one of its menus has the keyboard, and at no other time.
#[test]
fn a_window_is_active_while_it_or_its_menu_has_the_keyboard() {
    let compositor = Compositor::start("compositor-active");
    let directory = &compositor.directory.link;
    let pool = &directory.join("menu");
    let mut window = Opened::new(&compositor, "menus", None);
    assert!(window.activated(&compositor).is_empty());
    window.show(&directory.join("window"), 100, 80, 0);
    assert_eq!(window.activated(&compositor), [true]);

    // Its app hears of no change as a menu takes the keyboard from the
    // window, and gives it back.
    let parent = window.xdg_surface.clone();
    click(&compositor, 20, 20);
    window.hear(&compositor);
    let menu = window.menu(&parent, (10, 10), pool);
    assert_eq!(window.focus(&compositor), Some(menu.surface.clone()));
    window.close_popup(&menu);
    assert_eq!(window.focus(&compositor), Some(window.surface.clone()));
    let menu = window.menu(&parent, (10, 10), pool);
    assert!(window.activated(&compositor).is_empty());

    // Another window takes the keyboard from the menu, and a menu of the
    // first takes it back.
    let mut other = Opened::new(&compositor, "other", None);
    other.show(&directory.join("other"), 40, 40, 0);
    assert_eq!(other.activated(&compositor), [true]);
    assert_eq!(window.activated(&compositor), [false]);
    window.close_popup(&menu);
    window.menu(&parent, (10, 10), pool);
    assert_eq!(window.activated(&compositor), [true]);
    assert_eq!(other.activated(&compositor), [false]);
    compositor.stop();
}

// spec(OS): A Wayland app's menu that asks for a grab raises its window, and has the keyboard while it is open.
// spec(OS): Once it closes, the menu that it opened from has the keyboard, or else its window.
#[test]
fn a_menu_that_asks_for_a_grab_has_the_keyboard_until_it_closes() {
    let compositor = Compositor::start("compositor-menu");
    let pool = &compositor.directory.link.join("menu");
    let mut window = Opened::new(&compositor, "menus", None);
    window.show(&compositor.directory.link.join("window"), 100, 80, 0);
    let (parent, surface) = (window.xdg_surface.clone(), window.surface.clone());
    let one = [(1, 0, 0, 100, 80, true)];
    assert_eq!(window.focus(&compositor), Some(surface.clone()));

    // A popup that asks for no grab, as a tooltip, leaves the keyboard.
    let tooltip = window.popup(&parent, (10, 10, 50, 40), false);
    assert_eq!(window.focus(&compositor), Some(surface.clone()));
    window.close_popup(&tooltip);

    // A menu that opens under a pointer that doesn't move gets the keys, and
    // the next click.
    click(&compositor, 20, 20);
    assert_eq!(window.pointed(&compositor), ["enter", "press", "release"]);
    let menu = window.menu(&parent, (10, 10), pool);
    assert_eq!(window.focus(&compositor), Some(menu.surface.clone()));
    assert_eq!(listed(&compositor), one);
    press_keys(&compositor, &[KEY_Y]);
    assert_eq!(window.focus(&compositor), Some(menu.surface.clone()));
    assert_eq!(window.client.typed, "y");
    press(&compositor);
    let on_menu = ["leave", "enter", "press", "release"];
    assert_eq!(window.pointed(&compositor), on_menu);

    // A menu that opens from it, for the same click, takes the keyboard, and
    // gives it back.
    let submenu = window.menu(&menu.xdg_surface, (60, 0), pool);
    assert_eq!(window.focus(&compositor), Some(submenu.surface.clone()));
    press_keys(&compositor, &[KEY_Y]);
    assert_eq!(window.focus(&compositor), Some(submenu.surface.clone()));
    window.close_popup(&submenu);
    assert_eq!(window.focus(&compositor), Some(menu.surface.clone()));
    window.close_popup(&menu);
    assert_eq!(window.focus(&compositor), Some(surface.clone()));
    assert_eq!(listed(&compositor), one);
    window.pointed(&compositor);
    press(&compositor);
    assert_eq!(window.pointed(&compositor), ["enter", "press", "release"]);

    // A menu that opens while the button is held gets the release over it.
    compositor.input(moved_and((5, 5), 1));
    assert_eq!(window.pointed(&compositor), ["motion", "press"]);
    let menu = window.menu(&parent, (10, 10), pool);
    compositor.input(moved_and((20, 20), 0));
    assert_eq!(window.pointed(&compositor), ["leave", "enter", "release"]);
    window.close_popup(&menu);
    assert!(window.dismissed(&compositor).is_empty());

    // A menu of a window under another, as `ui_act` can open, raises its
    // window, so a click where both windows are goes to it.
    let mut over = Opened::new(&compositor, "over", None);
    over.show(&compositor.directory.link.join("over"), 100, 80, 0);
    assert_eq!(over.focus(&compositor), Some(over.surface.clone()));
    let menu = window.menu(&parent, (10, 10), pool);
    assert_eq!(window.focus(&compositor), Some(menu.surface.clone()));
    assert_eq!(over.focus(&compositor), None);
    window.close_popup(&menu);
    window.pointed(&compositor);
    click(&compositor, 5, 70);
    assert_eq!(window.pointed(&compositor), ["enter", "press", "release"]);
    compositor.stop();
}

// spec(OS): A click outside the menu's window and that window's menus closes the menu, and goes where it would without one.
// spec(OS): A click in the menu's window goes to the app, which decides whether the menu closes.
// spec(OS): While a menu is open, the pointer reaches no other app's window until a click there closes the menu.
// spec(OS): A menu closes too once another window gets the keyboard.
// spec(OS): While a button is held, the pointer reaches only the app that it was pressed in, and another app's menu that asks for a grab closes at once.
#[test]
fn a_click_outside_a_menu_s_window_and_another_window_s_focus_dismiss_the_menu() {
    let compositor = Compositor::start("compositor-dismiss");
    let directory = &compositor.directory.link;
    let pool = &directory.join("menu");
    let mut window = Opened::new(&compositor, "menus", None);
    window.show(&directory.join("window"), 100, 80, 0);
    let (parent, surface) = (window.xdg_surface.clone(), window.surface.clone());
    let mut other = Opened::new(&compositor, "other", None);
    other.show(&directory.join("other"), 40, 40, 0);
    let away = ask(&compositor, moved(2, 200, 200, None));
    assert_eq!(away, Ok(Carried::Settled));
    // Opens a menu once the app hears of a click in its window.
    let open = |window: &mut Opened| {
        click(&compositor, 5, 70);
        window.hear(&compositor);
        window.menu(&parent, (10, 10), pool)
    };

    // A click in the menu's window goes to the app, and so does one in a
    // menu that lies past the window's edge. Neither dismisses a menu.
    let menu = open(&mut window);
    let submenu = window.menu(&menu.xdg_surface, (60, 0), pool);
    window.pointed(&compositor);
    click(&compositor, 6, 70);
    assert_eq!(window.pointed(&compositor), ["motion", "press", "release"]);
    click(&compositor, 115, 20);
    let on_menu = ["leave", "enter", "press", "release"];
    assert_eq!(window.pointed(&compositor), on_menu);
    assert!(window.dismissed(&compositor).is_empty());
    assert_eq!(window.focus(&compositor), Some(submenu.surface.clone()));

    // One where no window is dismisses each menu, the topmost first, and the
    // window has the keyboard again.
    click(&compositor, 600, 600);
    let both = [submenu.popup.clone(), menu.popup.clone()];
    assert_eq!(window.dismissed(&compositor), both);
    assert_eq!(window.focus(&compositor), Some(surface.clone()));

    // A menu of a dismissed one, which the app opened before it heard, is
    // dismissed at once.
    let late = window.popup(&menu.xdg_surface, (60, 0, 50, 40), true);
    assert_eq!(window.dismissed(&compositor), from_ref(&late.popup));
    assert_eq!(window.focus(&compositor), Some(surface.clone()));
    for popup in [&late, &submenu, &menu] {
        window.close_popup(popup);
    }

    // One on another window dismisses the menu, and reaches that window,
    // which gets the keyboard.
    let menu = open(&mut window);
    assert_eq!(window.focus(&compositor), Some(menu.surface.clone()));
    other.pointed(&compositor);
    compositor.input(moved_to((210, 210)));
    assert!(other.pointed(&compositor).is_empty());
    press(&compositor);
    assert_eq!(other.pointed(&compositor), ["enter", "press", "release"]);
    assert_eq!(other.focus(&compositor), Some(other.surface.clone()));
    assert_eq!(window.dismissed(&compositor), from_ref(&menu.popup));
    assert_eq!(window.focus(&compositor), None);
    window.close_popup(&menu);
    assert_eq!(other.focus(&compositor), Some(other.surface.clone()));

    // A press in the menu's window keeps the pointer with its app until the
    // button is up over another window, while the menu stays open.
    let mut menu = open(&mut window);
    compositor.input(moved_and((6, 70), 1));
    window.pointed(&compositor);
    other.pointed(&compositor);
    compositor.input(moved_and((210, 210), 0));
    assert_eq!(window.pointed(&compositor), ["motion", "release", "leave"]);
    assert!(other.pointed(&compositor).is_empty());
    assert!(window.dismissed(&compositor).is_empty());

    // So it does when the app closes the menu before the pointer leaves its
    // window, or after.
    for closes_first in [true, false] {
        compositor.input(moved_and((6, 70), 1));
        window.hear(&compositor);
        if !closes_first {
            compositor.input(moved_to((210, 210)));
            window.hear(&compositor);
        }
        window.close_popup(&menu);
        if closes_first {
            compositor.input(moved_to((210, 210)));
        }
        window.pointed(&compositor);
        assert!(other.pointed(&compositor).is_empty());
        compositor.input(moved_and((210, 210), 0));
        assert_eq!(window.pointed(&compositor), ["release", "leave"]);
        assert_eq!(other.pointed(&compositor), ["enter"]);
        menu = open(&mut window);
        other.pointed(&compositor);
    }
    window.close_popup(&menu);

    // A menu that asks for a grab while the button is held where no window
    // is, or on another app's window, is dismissed, and that window gets the
    // release.
    for (at, heard) in [
        ((600, 600), &[][..]),
        ((210, 210), &["enter", "press", "release"]),
    ] {
        compositor.input(moved_and(at, 1));
        window.hear(&compositor);
        let denied = window.popup(&parent, (10, 10, 50, 40), true);
        assert_eq!(window.dismissed(&compositor), from_ref(&denied.popup));
        assert_eq!(window.client.popup, None);
        window.close_popup(&denied);
        compositor.input(moved_and(at, 0));
        assert_eq!(other.pointed(&compositor), heard);
    }
    assert_eq!(other.focus(&compositor), Some(other.surface.clone()));

    // The `focus` tool dismisses the menu for another window, and not for
    // its own.
    let menu = open(&mut window);
    let own = ask(&compositor, ToCompositor::Focus(1));
    assert_eq!(own, Ok(Carried::Settled));
    assert!(window.dismissed(&compositor).is_empty());
    assert_eq!(window.focus(&compositor), Some(menu.surface.clone()));
    let another = ask(&compositor, ToCompositor::Focus(2));
    assert_eq!(another, Ok(Carried::Settled));
    assert_eq!(window.dismissed(&compositor), from_ref(&menu.popup));
    assert_eq!(other.focus(&compositor), Some(other.surface.clone()));
    window.close_popup(&menu);

    // A window that opens gets the keyboard, and dismisses the menu.
    let menu = open(&mut window);
    let mut opened = Opened::new(&compositor, "opened", None);
    opened.show(&directory.join("opened"), 40, 40, 0);
    assert_eq!(opened.focus(&compositor), Some(opened.surface.clone()));
    assert_eq!(window.dismissed(&compositor), from_ref(&menu.popup));
    window.close_popup(&menu);

    // A window that goes away with its menu open leaves the pointer and the
    // keyboard to the rest.
    let menu = open(&mut window);
    assert_eq!(window.focus(&compositor), Some(menu.surface.clone()));
    window.close();
    assert_eq!(opened.focus(&compositor), Some(opened.surface.clone()));
    other.pointed(&compositor);
    click(&compositor, 210, 210);
    assert_eq!(other.pointed(&compositor), ["enter", "press", "release"]);
    assert_eq!(other.focus(&compositor), Some(other.surface.clone()));

    // One that goes away while a button is held on it leaves the release to
    // no other.
    compositor.input(moved_and((20, 20), 1));
    opened.hear(&compositor);
    assert_eq!(opened.client.pointed.last(), Some(&"press"));
    opened.close();
    other.pointed(&compositor);
    compositor.input(moved_and((210, 210), 0));
    assert_eq!(other.pointed(&compositor), ["enter"]);
    compositor.stop();
}

// spec(OS): When the window that has the keyboard closes, or its app hides it, the window that its app says it belongs to is raised and gets the keyboard, or else the topmost window left gets it.
// spec(OS): Any other window that closes leaves the keyboard where it was.
#[test]
fn another_window_gets_the_keyboard_once_the_one_that_has_it_closes_or_hides() {
    let compositor = Compositor::start("compositor-closed");
    let directory = &compositor.directory.link;
    let mut main = Opened::new(&compositor, "main", None);
    main.show(&directory.join("main"), 100, 80, 0);
    let mut over = Opened::new(&compositor, "over", None);
    over.show(&directory.join("over"), 40, 40, 0);
    let focused = || -> Vec<(u32, bool)> {
        (compositor.windows().iter())
            .map(|window| (window.id, window.focused))
            .collect()
    };

    // The main window's dialog closes. The main window is under the other
    // app's, and gets the keyboard and the keys, and a click where both are.
    let (surface, xdg_surface, toplevel) = main.dialog(&directory.join("dialog"));
    assert_eq!(main.focus(&compositor), Some(surface.clone()));
    toplevel.destroy();
    xdg_surface.destroy();
    surface.destroy();
    assert_eq!(main.focus(&compositor), Some(main.surface.clone()));
    assert_eq!(focused(), [(1, true), (2, false)]);
    press_keys(&compositor, &[KEY_Y]);
    main.hear(&compositor);
    assert_eq!(main.client.typed, "y");
    click(&compositor, 10, 10);
    // The key's report told it of the pointer, before the click moved it.
    let clicked = ["enter", "motion", "press", "release"];
    assert_eq!(main.pointed(&compositor), clicked);

    // A window that doesn't have the keyboard closes.
    let mut other = Opened::new(&compositor, "other", None);
    other.show(&directory.join("other"), 40, 40, 0);
    let main_again = ask(&compositor, ToCompositor::Focus(1));
    assert_eq!(main_again, Ok(Carried::Settled));
    main.activated(&compositor);
    other.close();
    assert_eq!(main.focus(&compositor), Some(main.surface.clone()));
    assert!(main.activated(&compositor).is_empty());

    // The main window belongs to none, and hides, then shows and closes.
    main.surface.attach(None, 0, 0);
    main.surface.commit();
    assert_eq!(main.focus(&compositor), None);
    assert_eq!(over.focus(&compositor), Some(over.surface.clone()));
    assert_eq!(focused(), [(2, true)]);
    press_keys(&compositor, &[KEY_Y]);
    over.hear(&compositor);
    assert_eq!(over.client.typed, "y");
    main.surface.commit();
    main.queue.roundtrip(&mut main.client).unwrap();
    main.redraw(100, 80);
    assert_eq!(main.focus(&compositor), Some(main.surface.clone()));
    assert_eq!(over.focus(&compositor), None);
    main.close();
    assert_eq!(over.focus(&compositor), Some(over.surface.clone()));

    // The last window closes, and the next one to open gets the keyboard.
    over.close();
    let mut next = Opened::new(&compositor, "next", None);
    next.show(&directory.join("next"), 40, 40, 0);
    assert_eq!(next.focus(&compositor), Some(next.surface.clone()));

    // It hides, with no other left to get the keyboard, and is active no
    // more.
    assert_eq!(next.activated(&compositor), [true]);
    next.surface.attach(None, 0, 0);
    next.surface.commit();
    assert_eq!(next.focus(&compositor), None);
    assert_eq!(next.activated(&compositor), [false]);
    compositor.stop();
}

/// The process group that this test runs in, and each client of its opens
/// its windows from.
fn own_group() -> u32 {
    // SAFETY: `getpgrp` takes nothing, and can't fail.
    u32::try_from(unsafe { libc::getpgrp() }).unwrap()
}

// spec(OS): The first window that a process in that group opens is the program's, and `launch` waits 10 seconds at most for it.
#[test]
fn the_init_learns_the_first_window_a_process_group_opens_once_the_screen_settles() {
    let compositor = Compositor::start("compositor-launched");
    let directory = &compositor.directory.link;
    let group = own_group();
    let launched = asking(&compositor, ToCompositor::Launched(group));
    let mut first = Opened::new(&compositor, "first", None);
    first.show(&directory.join("first"), 8, 8, 0);
    let (answer, took) = launched.join().unwrap();
    assert_eq!(
        answer,
        Ok(Carried::Opened {
            window: 1,
            settled: true
        })
    );
    assert!(took >= QUIET, "{took:?}");
    // A window the group opened already is its first.
    let mut second = Opened::new(&compositor, "second", None);
    second.show(&directory.join("second"), 8, 8, 0);
    assert_eq!(
        ask(&compositor, ToCompositor::Launched(group)),
        Ok(Carried::Opened {
            window: 1,
            settled: true
        })
    );
    compositor.stop();
}

/// The pixels of `png`, as red, green, and blue, and its size.
fn decoded(png: &[u8]) -> (Vec<u8>, u32, u32) {
    let mut reader = png::Decoder::new(io::Cursor::new(png)).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!(info.color_type, png::ColorType::Rgb);
    pixels.truncate(info.buffer_size());
    (pixels, info.width, info.height)
}

/// The windows the compositor answers the init's `windows` with.
fn windows(compositor: &Compositor) -> Vec<Window> {
    let listed = ask(compositor, ToCompositor::Windows);
    let Ok(Carried::Windows(listed)) = listed else {
        panic!("{listed:?}");
    };
    listed
}

/// The window the compositor lists with the ID `id`, if it lists one.
fn listing(compositor: &Compositor, id: u32) -> Option<Window> {
    windows(compositor)
        .into_iter()
        .find(|window| window.id == id)
}

// spec(OS): | `windows` | none | Lists the windows, each with its ID, title, app ID, position, size, and whether it has the keyboard |
// spec(OS): | `capture` | `window` | Returns the window as a PNG |
// spec(OS): The compositor numbers windows from 1 as they open, and never reuses a number while it runs.
// spec(OS): `capture` draws the window from its own pixels, so a window under another comes back whole.
// spec(OS): A window's size in both is no larger than the screen's.
#[test]
fn the_init_lists_the_windows_and_captures_one_from_its_own_buffer() {
    let compositor = Compositor::start("compositor-init");
    let directory = &compositor.directory.link;
    assert_eq!(
        ask(&compositor, ToCompositor::Windows),
        Ok(Carried::Windows(Vec::new()))
    );
    let mut wide = Opened::new(&compositor, "wide", Some("org.example.wide"));
    // The first ignores the size the compositor gives it, and stays wider
    // than the screen.
    wide.show(&directory.join("wide"), 1400, 16, 0x0011_2233);
    // The second opens at the same corner, over the first, and takes the
    // keyboard.
    let mut tall = Opened::new(&compositor, "tall", None);
    tall.show(&directory.join("tall"), 8, 32, 0x00aa_bbcc);
    let window = |id, title: &str, app_id: &str, width, height, focused| Window {
        id,
        title: title.into(),
        app_id: app_id.into(),
        x: 0,
        y: 0,
        width,
        height,
        focused,
    };
    assert_eq!(
        ask(&compositor, ToCompositor::Windows),
        Ok(Carried::Windows(vec![
            window(1, "wide", "org.example.wide", 1280, 16, false),
            window(2, "tall", "", 8, 32, true),
        ]))
    );

    // Each capture is the window's own pixels, though the second covers
    // part of the first, at the size the list gives.
    for (id, (width, height), rgb) in [
        (1, (1280, 16), [0x11, 0x22, 0x33]),
        (2, (8, 32), [0xaa, 0xbb, 0xcc]),
    ] {
        let Ok(Carried::Png(png)) = ask(&compositor, ToCompositor::Capture(id)) else {
            panic!("no capture of {id}");
        };
        let expected = rgb.repeat(width as usize * height as usize);
        assert_eq!(decoded(&png), (expected, width, height), "{id}");
    }
    assert_eq!(
        ask(&compositor, ToCompositor::Capture(3)),
        Err("no window has the ID 3".to_owned())
    );

    // A request the protocol refuses gets no answer.
    let (mut init, theirs) = UnixStream::pair().unwrap();
    compositor.answer_init(theirs);
    init.write_all(&[2, 0, 0, 0, 24, 1]).unwrap();
    assert_eq!(
        mcp::compositor_answer(&mut init, &ToCompositor::Capture(1)),
        Err("the compositor ended with no answer".to_owned())
    );

    // A closed window's ID names nothing, and the next window gets a new
    // one.
    tall.close();
    let mut next = Opened::new(&compositor, "next", None);
    next.show(&directory.join("next"), 4, 4, 0);
    let ids: Vec<u32> = windows(&compositor)
        .iter()
        .map(|window| window.id)
        .collect();
    assert_eq!(ids, [1, 3]);
    assert_eq!(
        ask(&compositor, ToCompositor::Capture(2)),
        Err("no window has the ID 2".to_owned())
    );

    compositor.stop();
}

// spec(OS): | `windows` | none | Lists the windows, each with its ID, title, app ID, position, size, and whether it has the keyboard |
// spec(OS): | `focus` | `window` | Raises the window and gives it the keyboard |
// spec(OS): | `move` | `window`, `x`, and `y`, and optionally `width` and `height` together | Moves the window, and resizes it when given a size |
// spec(OS): | `close` | `window` | Asks the window to close, as its own close button would |
// spec(OS): | `capture` | `window` | Returns the window as a PNG |
#[test]
fn the_init_acts_on_a_launched_window_by_its_id_until_it_closes() {
    let compositor = Compositor::start("compositor-objects");
    let directory = &compositor.directory.link;
    let launching = asking(&compositor, ToCompositor::Launched(own_group()));
    let mut launched = Opened::new(&compositor, "launched", Some("org.example.launched"));
    let (width, height) = (64, 48);
    launched.show(&directory.join("launched"), width, height, 0x0011_2233);
    let Ok(Carried::Opened { window: id, .. }) = launching.join().unwrap().0 else {
        panic!("launch gave no window");
    };
    // Another window opens over it, and takes the keyboard.
    let mut other = Opened::new(&compositor, "other", None);
    other.show(&directory.join("other"), 100, 100, 0x00aa_bbcc);

    // The list has the launched window by its ID, and the other by the
    // next one.
    let found = listing(&compositor, id).expect("the list has no launched window");
    assert_eq!(
        (found.title.as_str(), found.app_id.as_str(), found.focused),
        ("launched", "org.example.launched", false)
    );
    let other_id = id + 1;
    assert_eq!(listing(&compositor, other_id).unwrap().title, "other");

    // Focus gives it the keyboard.
    assert_eq!(
        ask(&compositor, ToCompositor::Focus(id)),
        Ok(Carried::Settled)
    );
    assert!(listing(&compositor, id).unwrap().focused);
    assert!(!listing(&compositor, other_id).unwrap().focused);

    // Move puts it where it was asked to go.
    assert_eq!(
        ask(&compositor, moved(id, 300, 200, None)),
        Ok(Carried::Settled)
    );
    let found = listing(&compositor, id).unwrap();
    assert_eq!((found.x, found.y), (300, 200));

    // Capture gives the window alone, at its own size, not the screen's.
    let Ok(Carried::Png(png)) = ask(&compositor, ToCompositor::Capture(id)) else {
        panic!("no capture of {id}");
    };
    let (pixels, captured_width, captured_height) = decoded(&png);
    let size = (width.unsigned_abs(), height.unsigned_abs());
    assert_eq!((captured_width, captured_height), size);
    assert!(pixels == [0x11, 0x22, 0x33].repeat((size.0 * size.1) as usize));

    // Close asks it to close, and once it has, the list doesn't have it.
    assert_eq!(
        ask(&compositor, ToCompositor::Close(id)),
        Ok(Carried::Settled)
    );
    launched.asked_to_close();
    launched.close();
    assert_eq!(listing(&compositor, id), None);
    assert!(listing(&compositor, other_id).is_some());

    compositor.stop();
}

// spec(OS): A window whose app exposes no tree is a tool error.
#[test]
fn the_compositor_serves_the_accessibility_bus_and_a_window_with_no_app_on_it_has_no_tree() {
    let compositor = Compositor::start("compositor-ui");
    let directory = &compositor.directory.link;
    // Apps reach the bus beside the display's socket.
    UnixStream::connect(directory.join(guest::agent::ACCESSIBILITY_BUS)).unwrap();
    let mut window = Opened::new(&compositor, "plain", None);
    window.show(&directory.join("plain"), 4, 4, 0);
    let no_tree = Err("the window's app exposes no UI tree".to_owned());
    assert_eq!(ask(&compositor, ToCompositor::UiTree(1)), no_tree);
    let act = |window| ToCompositor::UiAct {
        window,
        element: "/org/a11y/atspi/accessible/1".to_owned(),
        action: "press".to_owned(),
    };
    assert_eq!(ask(&compositor, act(1)), no_tree);
    let missing = Err("no window has the ID 2".to_owned());
    assert_eq!(ask(&compositor, ToCompositor::UiTree(2)), missing);
    assert_eq!(ask(&compositor, act(2)), missing);
    compositor.stop();
}

/// Set when this program runs again for one test alone, because the test
/// lowers a limit that belongs to the whole process, or needs an environment
/// of its own.
const ALONE: &str = "COMPOSITOR_WINDOW_TEST_ALONE";
const HANG: Duration = Duration::from_secs(60);

/// Whether this program runs for one test alone. When it doesn't, it runs
/// again for the test `name` alone, with `environment` added to its own, and
/// the test must pass there.
fn alone(name: &str, environment: &[(&str, &OsStr)]) -> bool {
    if env::var_os(ALONE).is_some() {
        return true;
    }
    let alone = (Command::new(env::current_exe().unwrap()))
        .args(["--exact", name])
        .env(ALONE, "")
        .envs(environment.iter().copied())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&alone.stdout);
    let errors = String::from_utf8_lossy(&alone.stderr);
    assert!(
        alone.status.success() && said.contains(" 1 passed"),
        "{said}{errors}"
    );
    false
}

#[test]
fn the_compositor_drops_a_connection_it_has_no_file_for_and_serves_the_rest() {
    if !alone(
        "the_compositor_drops_a_connection_it_has_no_file_for_and_serves_the_rest",
        &[],
    ) {
        return;
    }
    let compositor = Compositor::start("compositor-no-file");
    let directory = &compositor.directory.link;
    let mut first = Opened::new(&compositor, "first", None);
    first.show(&directory.join("first"), 4, 4, 0);
    assert_eq!(titles(&compositor), ["first"]);
    for socket in [SOCKET, guest::agent::ACCESSIBILITY_BUS] {
        let limit = one_more_file();
        // The client takes the last file, and holds it, so the compositor
        // has none for its end of the connection.
        let _client = dropped(&directory.join(socket));
        // It has finished with the connection, and opened its spare file
        // again, so no file is free for the next one it can't accept.
        assert_eq!(titles(&compositor), ["first"], "{socket}");
        assert!(File::open("/dev/null").is_err(), "{socket}");
        setrlimit(Resource::Nofile, limit).unwrap();
    }
    let mut second = Opened::new(&compositor, "second", None);
    second.show(&directory.join("second"), 4, 4, 0);
    assert_eq!(titles(&compositor), ["first", "second"]);
    compositor.stop();
}

#[test]
fn the_compositor_drops_a_connection_it_has_no_thread_for_and_serves_the_rest() {
    if !alone(
        "the_compositor_drops_a_connection_it_has_no_thread_for_and_serves_the_rest",
        &[],
    ) {
        return;
    }
    let compositor = Compositor::start("compositor-no-thread");
    let directory = &compositor.directory.link;
    let limit = no_thread(&compositor);
    dropped(&directory.join(guest::agent::ACCESSIBILITY_BUS));
    setrlimit(Resource::Nproc, limit).unwrap();
    let mut window = Opened::new(&compositor, "after", None);
    window.show(&directory.join("after"), 4, 4, 0);
    assert_eq!(titles(&compositor), ["after"]);
    compositor.stop();
}

/// Smithay starts a thread as the first pool of its process goes away.
#[test]
fn the_compositor_serves_on_when_its_first_pool_goes_away_and_no_thread_can_start() {
    if !alone(
        "the_compositor_serves_on_when_its_first_pool_goes_away_and_no_thread_can_start",
        &[],
    ) {
        return;
    }
    let compositor = Compositor::start("compositor-no-pool-thread");
    let mut first = Opened::new(&compositor, "first", None);
    let limit = no_thread(&compositor);
    let memory = memfd_create("pool", MemfdFlags::CLOEXEC).unwrap();
    let pool = (first.shm).create_pool(memory.as_fd(), 4, &first.handle, ());
    pool.destroy();
    first.queue.roundtrip(&mut first.client).unwrap();
    let mut second = Opened::new(&compositor, "second", None);
    second.show(&compositor.directory.link.join("second"), 4, 4, 0);
    assert_eq!(titles(&compositor), ["second"]);
    setrlimit(Resource::Nproc, limit).unwrap();
    compositor.stop();
}

/// Smithay follows a popup's parents to its window, however far they lead.
#[test]
fn the_compositor_serves_on_when_a_popup_is_its_own_parent() {
    let compositor = Compositor::start("compositor-own-parent");
    let directory = &compositor.directory.link;
    let mut other = Opened::new(&compositor, "other", None);
    other.show(&directory.join("other"), 100, 80, 0);
    let mut app = Opened::new(&compositor, "app", None);
    app.show(&directory.join("app"), 100, 80, 0);
    // Once `popup` commits, the compositor still answers its app and the
    // other one, and lists both.
    let mut serves = |app: &mut Opened, popup: &WlSurface| {
        popup.commit();
        app.surface.frame(&app.handle, ());
        app.surface.commit();
        app.told();
        other.redraw(100, 80);
        assert_eq!(titles(&compositor), ["other", "app"]);
    };

    let (surface, own) = app.unassigned();
    app.popup_of(&own, &own);
    serves(&mut app, &surface);

    // Two popups that are each other's.
    let (surface, first) = app.unassigned();
    let (_, second) = app.unassigned();
    app.popup_of(&second, &first);
    app.popup_of(&first, &second);
    serves(&mut app, &surface);

    // An open menu that becomes a popup of its own submenu too.
    let pool = directory.join("menu");
    let menu = app.menu(&app.xdg_surface.clone(), (10, 10), &pool);
    let submenu = app.menu(&menu.xdg_surface, (10, 10), &pool);
    app.popup_of(&menu.xdg_surface, &submenu.xdg_surface);
    serves(&mut app, &menu.surface);
    serves(&mut app, &submenu.surface);
    compositor.stop();
}

/// Keeps this process from starting a thread, once `compositor` has started
/// the one that it can't start without, and returns the limit as it was.
fn no_thread(compositor: &Compositor) -> Rlimit {
    // It answers only once it has started.
    compositor.windows();
    let limit = getrlimit(Resource::Nproc);
    let none = Rlimit {
        current: Some(0),
        ..limit
    };
    setrlimit(Resource::Nproc, none).unwrap();
    // Root has no such limit, so this can't run as root.
    let started = thread::Builder::new().spawn(|| {});
    assert!(started.is_err(), "a thread started past the limit");
    limit
}

/// Connects to `socket`, checks that the compositor drops the connection,
/// and returns the client's end, whose file stays open while it is held.
fn dropped(socket: &Path) -> UnixStream {
    let mut client = UnixStream::connect(socket).unwrap();
    // A guard against a hang, far past the moment a drop takes.
    client.set_read_timeout(Some(HANG)).unwrap();
    let read = client.read(&mut [0]);
    assert!(matches!(read, Ok(0)), "{socket:?}: {read:?}");
    client
}

/// The title of each window, once the compositor has handled what it
/// already has.
fn titles(compositor: &Compositor) -> Vec<String> {
    let windows = compositor.windows().into_iter();
    windows.map(|window| window.title).collect()
}

/// Lowers this process's limit on open files, so that it can open one
/// more and no others, and returns the limit as it was. The compositor's
/// spare files stay below the limit while no two files below them have
/// closed since they opened.
fn one_more_file() -> Rlimit {
    let limit = getrlimit(Resource::Nofile);
    let one_more = File::open("/dev/null").unwrap();
    // A process opens a file at the lowest number that is free, and only
    // below its limit.
    let lowest = File::open("/dev/null").unwrap().as_raw_fd();
    let lowered = Rlimit {
        current: Some(u64::try_from(lowest).unwrap()),
        ..limit
    };
    setrlimit(Resource::Nofile, lowered).unwrap();
    drop(one_more);
    limit
}

#[derive(Default)]
struct Client {
    /// Whether the compositor has configured a surface, each of which the
    /// client acknowledges as it hears it.
    configured: bool,
    /// The size of the window's last configure.
    size: (i32, i32),
    /// That size, when it changed, until it is read.
    resized: Option<(i32, i32)>,
    /// Whether the window's last configure said it is active.
    active: bool,
    /// Each change of that, in order.
    activated: Vec<bool>,
    asked_to_close: bool,
    /// What the pointer told the window: `enter`, `leave`, `motion`,
    /// `press`, and `release`.
    pointed: Vec<&'static str>,
    /// The client's surface that the pointer last entered.
    under: Option<WlSurface>,
    /// The serial of the last press of a button.
    pressed: u32,
    /// The client's surface that has the keyboard.
    focus: Option<WlSurface>,
    /// The popups that the compositor dismissed, in order.
    dismissed: Vec<XdgPopup>,
    /// The keyboard, under the keymap it last got, with the modifiers and
    /// the layout it was last told of.
    keyboard: Option<xkb::State>,
    /// What the keys pressed in the window type, as libxkbcommon has it,
    /// and, in angle brackets, each text it got with no key.
    typed: String,
    /// The text that the next `done` gives the window.
    committed: String,
    /// What the window's text input heard: `enter`, `leave`, and the serial
    /// of each `done`.
    text_input: Vec<String>,
    /// The time the compositor gave when it last said the window may draw
    /// again, until it is read.
    told: Option<u32>,
    /// How often the screen refreshes, as the compositor said, in
    /// thousandths of a hertz.
    refresh: i32,
    /// Where the compositor last configured a popup, and its size, until
    /// it is read.
    popup: Option<(i32, i32, i32, i32)>,
    /// The token of the last reposition the compositor answered, until it
    /// is read.
    repositioned: Option<u32>,
}

impl Dispatch<XdgPopup, ()> for Client {
    fn event(
        client: &mut Self,
        popup: &XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_popup::Event::Configure {
                x,
                y,
                width,
                height,
            } => client.popup = Some((x, y, width, height)),
            xdg_popup::Event::Repositioned { token } => client.repositioned = Some(token),
            xdg_popup::Event::PopupDone => client.dismissed.push(popup.clone()),
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, ()> for Client {
    fn event(
        client: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode { refresh, .. } = event {
            client.refresh = refresh;
        }
    }
}

impl Dispatch<WlCallback, ()> for Client {
    fn event(
        client: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { callback_data } = event {
            client.told = Some(callback_data);
        }
    }
}

impl Dispatch<WlPointer, ()> for Client {
    fn event(
        client: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let heard = match event {
            wl_pointer::Event::Enter { surface, .. } => {
                client.under = Some(surface);
                "enter"
            }
            wl_pointer::Event::Leave { .. } => "leave",
            wl_pointer::Event::Motion { .. } => "motion",
            wl_pointer::Event::Button { state, serial, .. } => match state.into_result() {
                Ok(ButtonState::Pressed) => {
                    client.pressed = serial;
                    "press"
                }
                _ => "release",
            },
            _ => return,
        };
        client.pointed.push(heard);
    }
}

impl Dispatch<WlKeyboard, ()> for Client {
    fn event(
        client: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { fd, size, .. } => {
                let mut text = vec![0; size as usize];
                File::from(fd).read_exact_at(&mut text, 0).unwrap();
                let text = String::from_utf8(text).unwrap();
                let keymap = common::compiled(text.trim_end_matches('\0'));
                client.keyboard = Some(xkb::State::new(&keymap));
            }
            wl_keyboard::Event::Enter { surface, .. } => client.focus = Some(surface),
            wl_keyboard::Event::Leave { .. } => client.focus = None,
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                let keyboard = client.keyboard.as_mut().unwrap();
                keyboard.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
            }
            wl_keyboard::Event::Key { key, state, .. } => {
                if matches!(state.into_result(), Ok(KeyState::Pressed)) {
                    let keyboard = client.keyboard.as_ref().unwrap();
                    client.typed += &keyboard.key_get_utf8(Keycode::new(key + 8));
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpTextInputV3, ()> for Client {
    fn event(
        client: &mut Self,
        _: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_text_input_v3::Event::Enter { .. } => client.text_input.push("enter".into()),
            zwp_text_input_v3::Event::Leave { .. } => client.text_input.push("leave".into()),
            zwp_text_input_v3::Event::CommitString { text } => {
                client.committed = text.unwrap_or_default();
            }
            zwp_text_input_v3::Event::Done { serial } => {
                client.typed += &format!("<{}>", mem::take(&mut client.committed));
                client.text_input.push(serial.to_string());
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgToplevel, ()> for Client {
    fn event(
        client: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                if client.size != (width, height) {
                    client.size = (width, height);
                    client.resized = Some(client.size);
                }
                let activated = u32::from(xdg_toplevel::State::Activated).to_ne_bytes();
                let (states, _) = states.as_chunks();
                if client.active != states.contains(&activated) {
                    client.active = !client.active;
                    client.activated.push(client.active);
                }
            }
            xdg_toplevel::Event::Close => client.asked_to_close = true,
            _ => {}
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Client {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as wayland_client::Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgWmBase, ()> for Client {
    fn event(
        _: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for Client {
    fn event(
        client: &mut Self,
        surface: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            client.configured = true;
        }
    }
}

delegate_noop!(Client: WlCompositor);
delegate_noop!(Client: ZwpTextInputManagerV3);
delegate_noop!(Client: WlSubcompositor);
delegate_noop!(Client: WlSubsurface);
delegate_noop!(Client: XdgPositioner);
delegate_noop!(Client: WlShmPool);
delegate_noop!(Client: ignore WlShm);
delegate_noop!(Client: ignore WlSeat);
delegate_noop!(Client: WlRegion);
delegate_noop!(Client: ignore WlSurface);
delegate_noop!(Client: ignore WlBuffer);
