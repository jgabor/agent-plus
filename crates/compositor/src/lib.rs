//! The agent's Wayland compositor, built on Smithay. It ships outside `ap`,
//! because it links libxkbcommon, which HARNESS.md's C floor allows here and
//! nowhere else.
//!
//! It serves clients on a socket. Headless, it draws their windows on a
//! screen in memory, which nothing shows. Beside the socket, it serves the
//! accessibility bus, as [`atspi`] says, and keeps each app's connection
//! by the app's process ID. A window's UI tree comes from the connection
//! of the process that opened the window. On the guest's devices, it draws
//! them on the virtio-gpu display, and takes the virtio-input keyboard and
//! pointer.
//!
//! On the guest's devices, a connection to the socket from root is the
//! init's, and not a client's, because the compositor runs as `agent`, and
//! the init is the guest's one program that runs as root. A compositor
//! that runs as root itself, as a test's may, takes every connection as a
//! client's. The init asks
//! for what only the compositor knows there, as `desktop::protocol` says, and
//! [`answer_init`] answers it from a thread of its own, so a slow reader
//! holds back nothing else. Each window has an ID, which the compositor
//! gives it when it opens, from 1 up, and never gives again while it runs.
//! A request that changes a window is answered once the screen settles, as
//! `desktop::screen::Settling` says, which the compositor knows from its own
//! draws.
//!
//! On the guest's devices, the keyboard uses the keymap that the init keeps
//! at `desktop::KEYMAP`, or the default layout when there is none there, and
//! selects the layout of it that the init keeps at `desktop::LAYOUT`, with
//! the locks kept there. It reads them when it starts, and again when the
//! init asks.
//! Headless, it uses the default layout, unless [`Headless::layout`] sets
//! another. It types a text for the init with keymaps of its own, as
//! [`typing`] says, and takes the next key with the keymap from before. An
//! app can take text with no key too, as [`text_input`] says.
//!
//! A window stays wholly on the screen. One that grows, or that is moved
//! where it wouldn't fit, goes as far left and up as it must.
//!
//! A Wayland window's subsurfaces and popups are part of it. The compositor
//! draws them with it, and tells them when to draw their next frame, as it
//! tells the window. A popup goes where its positioner puts it, over the
//! window's older ones. One that wouldn't fit on the screen there flips,
//! slides, or shrinks, as far as its positioner allows, when it opens, when
//! its app repositions it, and, if its positioner is reactive, when its
//! window or the popup it opened from moves. One that asks for a grab, as a
//! menu does, raises its window, and has the keyboard until it closes, through
//! Smithay's grabs. The compositor dismisses it once a click is outside its
//! window, or another window gets the keyboard.
//!
//! On the guest's devices, the compositor starts XWayland as it starts, at
//! display [`X11_DISPLAY`], which the init names in `DISPLAY`, and manages
//! its windows as it does a Wayland client's, through Smithay. An X11
//! window that has the keyboard is given X's input focus too, as its hints
//! allow, and one that is raised goes over the other windows in X too. The
//! window that has the keyboard, itself or through a menu, is the active one:
//! a Wayland window's toplevel is `activated`, and an X11 window's
//! `_NET_WM_STATE` holds `_NET_WM_STATE_FOCUSED`.
//! Smithay binds XWayland's socket itself, at a path and with no
//! abstract name, in place of the one there, so an XWayland that hasn't yet
//! seen its compositor end holds nothing the next one needs. When the
//! compositor is given X11's socket, as the init gives it the one it bound,
//! XWayland listens on that one too, and takes the connections that waited
//! there, such as the one that started the compositor. It listens there
//! only once the window manager owns the `WM_S0` selection, so the window
//! manager sees those connections' windows map. The compositor then
//! holds no copy, so connections that no XWayland can take are refused.
//! Smithay can't take a socket, and runs XWayland as [`XWAYLAND`], by its
//! name, from the `PATH` it is given. So the compositor gives it
//! `desktop::XWAYLAND_DIRECTORY`, where the init links that name to
//! the compositor, which runs the real XWayland with the socket, as
//! [`exec_xwayland`] says. XWayland shows what is drawn in a window only if
//! the root window's children are redirected as it maps, and Smithay's
//! window manager redirects them a round trip after it owns `WM_S0`. So
//! when the compositor is given X11's socket, it redirects them first, on
//! a connection of its own that XWayland takes as it starts, and holds
//! that connection while XWayland runs. Smithay's redirect is then
//! refused, which it only logs.
//!
//! Smithay panics when it can't start a thread, which it does to read what
//! X says as its window manager starts, and to wait for XWayland's end when
//! XWayland's Wayland connection ends. While no thread can start, no window
//! manager starts, and XWayland ends as its last X client leaves. The other
//! panic would come with the display's state locked, and no client could be
//! served after it. So the compositor holds XWayland's end of its Wayland
//! connection too, and the connection outlives XWayland, as
//! [`start_xwayland`] says. What XWayland had drawn then stays in memory,
//! and XWayland stays a zombie, until the compositor ends. Smithay starts
//! one more thread as the first shared memory pool goes away, so the
//! compositor makes that happen before it takes a client, as
//! [`start_dropping_pools`] says. It fails to start when that thread can't.
//!
//! An X11 app's override-redirect windows, such as its menus and tooltips,
//! are its popups. Each shows where X has it, over its window, even when
//! the window is raised, and follows X's moves until it unmaps. They stack
//! over one another as X stacks them, which the compositor asks X on the
//! connection that redirects the root window's children. Without that one,
//! the last to map or change is on top. None has an ID, so the tools don't
//! list it, and a click on it leaves the keyboard where it was. A capture
//! holds it for the window that its `WM_TRANSIENT_FOR` names, or that the
//! menu it names is for. One that names no window is for each window of the
//! same X client, which that connection's setup tells by their X IDs, and
//! without that connection, for none.
#![cfg(target_os = "linux")]

pub mod atspi;
pub mod blit;
pub mod input;
pub mod screen;
mod text_input;
pub mod typing;

use atspi::{App, Element};
use blit::{Canvas, Format, Image, Rect};
use desktop::protocol::{
    FromCompositor, LAUNCH_WAIT, MAX_OUTPUT, MAX_TEXT, Point as Pixel, ToCompositor,
    Window as Listed,
};
use desktop::screen::{
    MAX_MOTION_HINTS, MOTION_HINT_BUFFER_BYTES, MotionHint, Settle, Settling, encode_motion_hints,
    validate_motion_hint,
};
use desktop::text::json_string;
use desktop::{ACCESSIBILITY_BUS, KEYMAP, LAYOUT, X11_DISPLAY, XWAYLAND, XWAYLAND_DIRECTORY};
use input::{
    ABS_X, ABS_Y, BUTTONS, EV_ABS, EV_KEY, EV_LED, EV_REL, EV_SYN, LED_CAPSL, REL_HWHEEL,
    REL_WHEEL, SYN_REPORT,
};
use screen::{SIZE, Screen};
use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::backend::renderer::buffer_dimensions;
use smithay::backend::renderer::utils::{
    RendererSurfaceStateUserData, on_commit_buffer_handler, with_renderer_surface_state,
};
use smithay::desktop::space::RenderZindex;
use smithay::desktop::utils::under_from_surface_tree;
use smithay::desktop::{
    PopupGrab, PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, PopupUngrabStrategy,
    Space, Window, WindowSurface, WindowSurfaceType, find_popup_root_surface,
    get_popup_toplevel_coords,
};
use smithay::input::keyboard::{
    FilterResult, KeyboardHandle, KeyboardTarget, Keycode, KeysymHandle, Layout, ModifiersState,
    XkbConfig, xkb,
};
use smithay::input::pointer::{self, AxisFrame, ButtonEvent, MotionEvent, PointerHandle};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::channel::{self, Channel};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{self, EventLoop, InsertError, Interest, PostAction};
use smithay::reexports::rustix;
use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};
use smithay::reexports::rustix::net::{
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg,
};
use smithay::reexports::wayland_server::backend::ClientData;
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_shm::{self, WlShm};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Display, DisplayHandle, Resource};
use smithay::reexports::x11rb::connection::Connection as _;
use smithay::reexports::x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use smithay::reexports::x11rb::protocol::xproto::ConnectionExt as _;
use smithay::reexports::x11rb::rust_connection::{DefaultStream, RustConnection};
use smithay::utils::{IsAlive, Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size, Transform};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    self, BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, Damage,
    SurfaceAttributes, SurfaceData, TraversalAction,
};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XDG_POPUP_ROLE, XdgPopupSurfaceData,
    XdgPopupSurfaceRoleAttributes, XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{self, ShmHandler, ShmState};
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{Reorder, ResizeEdge, X11SurfaceError, X11Window, XwmId};
use smithay::xwayland::{X11Surface, X11Wm, XWayland, XWaylandClientData, XwmHandler};
use smithay::{
    delegate_compositor, delegate_output, delegate_seat, delegate_shm, delegate_xdg_shell,
    delegate_xwayland_shell,
};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{iter, mem, panic, slice};
use text_input::TextInputs;
use typing::{Action, Part};

/// Where XWayland is in the guest.
const XWAYLAND_PROGRAM: &str = "/usr/bin/Xwayland";
/// The variable that names the descriptor of X11's socket, for
/// [`exec_xwayland`].
const X11_SOCKET: &str = "AP_X11_SOCKET";
/// The variable that names the descriptor of the socket that XWayland
/// takes the compositor's own connection on, for [`exec_xwayland`].
const X11_INIT_SOCKET: &str = "AP_X11_INIT_SOCKET";

/// How long the compositor waits for the init to send its request, or to
/// read the answer.
const INIT_WAIT: Duration = Duration::from_secs(10);

/// How often the screen refreshes, in thousandths of a hertz, as Wayland
/// gives it.
const REFRESH: i32 = 60_000;

/// One refresh of the screen, the least time between two frames that the
/// compositor tells its windows to draw.
const FRAME: Duration = Duration::from_nanos(1_000_000_000_000 / REFRESH as u64);

/// A window's ID, which its [`Window`]'s user data holds. An X11 app's
/// menu or tooltip has none.
struct Id(u32);

/// Whether a window had a buffer when the compositor last looked, which
/// its [`Window`]'s user data holds.
struct Shown(Cell<bool>);

/// How many of the changes that Smithay holds for a surface its client had
/// reported by its last commit, which the surface's data holds. Smithay
/// holds each until a commit attaches a buffer.
struct Reported(Cell<usize>);

/// Where a window was last asked to have its top left corner, which its
/// [`Window`]'s user data holds. It is there whenever it fits.
struct At(Cell<Point<i32, Logical>>);

/// What a window shows: `width` by `height` pixels of four bytes, blue,
/// green, red, and one unused, row by row with no gap between rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Pixels {
    /// The pixels as red, green, and blue, a byte each, as a PNG and the
    /// VMM's copy of the screen hold them.
    pub fn rgb(&self) -> Vec<u8> {
        (self.pixels.as_chunks::<4>().0.iter())
            .flat_map(|[blue, green, red, _]| [*red, *green, *blue])
            .collect()
    }
}

/// Where the compositor draws.
enum Showing {
    /// On the guest's display.
    Display(Screen),
    /// In memory, which holds the pixels of a screen that nothing shows.
    Headless(Vec<u8>),
}

impl Showing {
    /// A black screen in memory.
    fn headless() -> Self {
        Self::Headless(vec![0; (SIZE.0 * SIZE.1 * 4) as usize])
    }

    /// The screen's pixels, to draw on.
    fn canvas(&mut self) -> Canvas<'_> {
        let (stride, pixels) = match self {
            Self::Display(screen) => (screen.stride(), screen.pixels()),
            Self::Headless(pixels) => (SIZE.0 * 4, &mut pixels[..]),
        };
        Canvas {
            pixels,
            width: SIZE.0,
            height: SIZE.1,
            stride,
        }
    }
}

/// A change to a window, which says why it couldn't be made.
type Change = Box<dyn FnOnce(&mut State) -> Result<(), String> + Send>;

/// What a caller can ask of a running compositor.
enum Request {
    /// Answers with the mapped windows, as [`Headless::windows`] gives them.
    Windows(mpsc::Sender<Vec<Listed>>),
    /// Answers with what the window with this ID shows.
    Pixels(u32, mpsc::Sender<Option<Pixels>>),
    /// Takes these events, as from the keyboard and the pointer.
    Input(Vec<input::Event>),
    /// Makes the change, and answers with what became of it.
    Change(Change, mpsc::Sender<Result<(), String>>),
    /// Types the part of a text, as [`State::type_part`] says, and answers
    /// with what that gives.
    Type(Part, mpsc::Sender<Result<bool, String>>),
    /// Answers with the ID of the first window that a process in the
    /// process group with this ID opens, as soon as one has, within
    /// [`LAUNCH_WAIT`].
    Launched(u32, mpsc::Sender<u32>),
    /// Answers with the app that opened the window with this ID, or why
    /// there is none.
    Owner(u32, mpsc::Sender<Result<Owner, String>>),
}

/// The app that opened a window, as the window's UI tree needs it.
struct Owner {
    /// The app's process ID.
    pid: u32,
    /// Where the window's surface has its top left corner on the screen.
    origin: Point<i32, Logical>,
    /// The window's title, which names its element in the app's tree.
    title: String,
}

/// Why a window has no UI tree.
const NO_TREE: &str = "the window's app exposes no UI tree";

/// The apps' connections to the accessibility bus, which the compositor
/// serves itself, as [`atspi`] says, each by the process ID of the app.
#[derive(Default)]
struct Apps(Mutex<Vec<(u32, Arc<Mutex<App>>)>>);

impl Apps {
    /// Keeps `app`, the connection of the process `pid`, in place of any
    /// it had, and drops each connection of a process that has ended.
    fn add(&self, pid: u32, app: App) {
        let mut apps = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        apps.retain(|(other, _)| *other != pid && alive(*other));
        apps.push((pid, Arc::new(Mutex::new(app))));
    }

    /// What `call` gives on the connection of the process `pid`, or why
    /// it failed. A connection that the app closed, or that
    /// [`atspi`] ended, is dropped.
    fn call<T>(&self, pid: u32, call: impl FnOnce(&mut App) -> io::Result<T>) -> Result<T, String> {
        let apps = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let found = apps.iter().find(|(other, _)| *other == pid);
        let app = Arc::clone(&found.ok_or(NO_TREE)?.1);
        drop(apps);
        let called = call(&mut app.lock().unwrap_or_else(PoisonError::into_inner));
        if let Err(error) = &called
            && matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            )
        {
            let mut apps = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            apps.retain(|(_, other)| !Arc::ptr_eq(other, &app));
        }
        called.map_err(|error| error.to_string())
    }
}

/// What reaches a running compositor from outside its event loop: what
/// asks it, and when it drew.
#[derive(Clone)]
struct Handle {
    requests: channel::Sender<Request>,
    drawn: Arc<Drawn>,
    apps: Arc<Apps>,
    /// Where the keymap is that the keyboard uses, and the index of the
    /// layout of it selected, when it uses one.
    keymap: Option<(PathBuf, PathBuf)>,
}

impl Handle {
    /// A handle, and the channel its requests come on.
    fn new() -> (Self, Channel<Request>) {
        let (requests, channel) = channel::channel();
        let handle = Self {
            requests,
            drawn: Arc::default(),
            apps: Arc::default(),
            keymap: None,
        };
        (handle, channel)
    }
}

/// The waits for the screen to settle, each of which hears of every time
/// the compositor draws something new on the screen, as it draws, so that
/// none misses a draw that came while it slept.
#[derive(Default)]
struct Drawn {
    waits: Mutex<Waits>,
    changed: Condvar,
}

/// The waits that [`Drawn`] holds, each by a number of its own.
#[derive(Default)]
struct Waits {
    next: u64,
    each: Vec<(u64, Settling)>,
}

impl Drawn {
    /// The compositor drew something new now.
    fn drew(&self) {
        self.drew_at(Instant::now());
    }

    /// The compositor drew something new at `at`.
    fn drew_at(&self, at: Instant) {
        let mut waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, settling) in &mut waits.each {
            settling.drawn(at);
        }
        self.changed.notify_all();
    }

    /// Waits for the screen to settle after a change made just before, as
    /// [`Settling`] says, and says whether it did before the time limit.
    fn settled(&self) -> FromCompositor {
        let wait = self.start(Instant::now());
        let mut waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
        let settled = loop {
            match Self::at(&waits, wait, Instant::now()) {
                Settle::Settled => break FromCompositor::Done,
                Settle::Unsettled => break FromCompositor::Unsettled,
                Settle::Until(at) => {
                    let left = at.saturating_duration_since(Instant::now());
                    let waited = self.changed.wait_timeout(waits, left);
                    waits = waited.unwrap_or_else(PoisonError::into_inner).0;
                }
            }
        };
        waits.each.retain(|(number, _)| *number != wait);
        settled
    }

    /// Starts a wait after a change at `change`, which hears of each draw
    /// from now on, and returns its number.
    fn start(&self, change: Instant) -> u64 {
        let mut waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
        let number = waits.next;
        waits.next = number.wrapping_add(1);
        waits.each.push((number, Settling::after(change)));
        number
    }

    /// Where the wait numbered `wait` stands at `now`.
    fn at(waits: &Waits, wait: u64, now: Instant) -> Settle {
        (waits.each.iter())
            .find(|(number, _)| *number == wait)
            .map(|(_, settling)| settling.at(now))
            .expect("only the wait itself ends its wait")
    }
}

/// The compositor serving clients headless on a thread of its own, where it
/// draws in memory, and answering what its caller asks.
pub struct Headless {
    handle: Handle,
    server: JoinHandle<io::Result<()>>,
}

impl Headless {
    /// Serves clients on `socket`.
    pub fn serve(socket: Socket) -> Self {
        let (handle, channel) = Handle::new();
        let shared = (Arc::clone(&handle.drawn), Arc::clone(&handle.apps));
        let server = thread::spawn(move || socket.run(channel, shared, None, None, None, None));
        Self { handle, server }
    }

    /// The mapped windows, each with a buffer, by their IDs, once it has
    /// handled everything it already has.
    pub fn windows(&self) -> Vec<Listed> {
        let (reply, answer) = mpsc::channel();
        self.ask(Request::Windows(reply));
        answer.recv().expect("the compositor ended")
    }

    /// What the window with the ID `id` shows, as its own buffers have it,
    /// with its popups, whatever covers it on the screen, or `None` for a
    /// window that isn't there.
    pub fn pixels(&self, id: u32) -> Option<Pixels> {
        let (reply, answer) = mpsc::channel();
        self.ask(Request::Pixels(id, reply));
        answer.recv().expect("the compositor ended")
    }

    /// What the screen shows, once the compositor has drawn everything it
    /// already has.
    pub fn screen(&self) -> Pixels {
        let (reply, answer) = mpsc::channel();
        self.change(Box::new(move |state| {
            state.draw();
            let _ = reply.send(Pixels {
                width: SIZE.0.unsigned_abs(),
                height: SIZE.1.unsigned_abs(),
                pixels: state.screen.canvas().pixels.to_vec(),
            });
            Ok(())
        }));
        answer.recv().expect("the compositor ended")
    }

    /// Answers the init's request on `stream`, as the compositor on the
    /// guest's devices answers a connection from root.
    pub fn answer_init(&self, stream: UnixStream) {
        let handle = self.handle.clone();
        thread::spawn(move || answer_init(stream, &handle));
    }

    /// Takes these events, as from the keyboard and the pointer.
    pub fn input(&self, events: Vec<input::Event>) {
        self.ask(Request::Input(events));
    }

    /// Asks the window with the ID `id` to close, as its own close button
    /// would.
    pub fn close(&self, id: u32) {
        self.change(Box::new(move |state| state.close(id)));
    }

    /// Asks the window with the ID `id` to take the size `width` by
    /// `height`, as a tiling compositor would.
    pub fn resize(&self, id: u32, width: i32, height: i32) {
        self.change(Box::new(move |state| state.resize(id, (width, height))));
    }

    /// Gives the keyboard the layout named `layout`, such as `de`, as a
    /// session on your machine has it, and returns once it has, or says
    /// why it can't.
    pub fn layout(&self, layout: &str) -> Result<(), String> {
        let layout = layout.to_owned();
        self.changed(Box::new(move |state| {
            let config = XkbConfig {
                layout: &layout,
                ..XkbConfig::default()
            };
            let keyboard = state.keyboard.clone();
            (keyboard.set_xkb_config(state, config)).map_err(|error| error.to_string())
        }))
    }

    /// Selects the layout at `index`, from 0, of those the keyboard has, as
    /// a session on your machine switches between its input sources, and
    /// returns once it has.
    pub fn select_layout(&self, index: u32) {
        let _ = self.changed(Box::new(move |state| {
            let locked = state.keyboard.modifier_state().serialized.locked;
            state.select_layout(index, locked);
            Ok(())
        }));
    }

    /// Gives the keyboard the keymap at `keymap`, and the layout of it that
    /// `layout` names, as the compositor on the guest's devices takes them
    /// when the init asks, and returns once it has, or says why it can't.
    pub fn take_keymap(&self, keymap: PathBuf, layout: PathBuf) -> Result<(), String> {
        self.changed(Box::new(move |state| state.take_keymap(&keymap, &layout)))
    }

    /// Makes `change`, and returns what became of it.
    fn changed(&self, change: Change) -> Result<(), String> {
        let (reply, answer) = mpsc::channel();
        self.ask(Request::Change(change, reply));
        answer.recv().expect("the compositor ended")
    }

    /// Makes `change`, with no word of what became of it.
    fn change(&self, change: Change) {
        self.ask(Request::Change(change, mpsc::channel().0));
    }

    fn ask(&self, request: Request) {
        self.handle
            .requests
            .send(request)
            .expect("the compositor ended");
    }

    /// Stops serving, and says how serving ended.
    pub fn stop(self) -> io::Result<()> {
        drop(self.handle);
        self.server.join().expect("the compositor panicked")
    }
}

/// The guest's display, and its keyboard and pointer.
pub struct Devices {
    screen: Screen,
    input: Vec<(File, Vec<input::Event>)>,
}

impl Devices {
    /// Shows a black screen on the DRM device at `card`, and opens each
    /// input device in `input`.
    pub fn open(card: &Path, input: &Path) -> io::Result<Self> {
        Ok(Self {
            screen: Screen::open(card)?,
            input: input::open(input)?,
        })
    }
}

/// The socket the compositor serves clients on, and the accessibility bus
/// it serves beside it, at [`ACCESSIBILITY_BUS`] in the same directory.
pub struct Socket {
    display: UnixListener,
    bus: UnixListener,
}

impl Socket {
    /// Binds the socket at `path`, and the bus beside it, so a client can
    /// connect to either as soon as this returns, before the compositor
    /// runs.
    pub fn bind(path: &Path) -> io::Result<Self> {
        Self::try_from(UnixListener::bind(path)?)
    }

    /// Serves clients on `devices`, for as long as the process lives, the
    /// client on `first` first, when something else accepted it, and X11's
    /// on `x11` too, when given, as the module says. A connection from root
    /// is the init's, as the module says. One that it can't take is dropped,
    /// `first` too.
    pub fn serve_on(
        self,
        devices: Devices,
        first: Option<UnixStream>,
        x11: Option<UnixListener>,
    ) -> io::Result<()> {
        let (mut init, requests) = Handle::new();
        init.keymap = Some((PathBuf::from(KEYMAP), PathBuf::from(LAYOUT)));
        let shared = (Arc::clone(&init.drawn), Arc::clone(&init.apps));
        self.run(requests, shared, Some(init), Some(devices), first, x11)
    }

    /// Serves clients, and the requests on `requests`, and tells `drawn`
    /// each time it draws something new. It serves the accessibility bus at
    /// [`ACCESSIBILITY_BUS`] beside the socket too, and keeps each app's
    /// connection in `apps`. With `init`, a connection from root is the
    /// init's, which asks through `init`. On `devices`, it starts XWayland,
    /// with `x11` when given.
    fn run(
        self,
        requests: Channel<Request>,
        (drawn, apps): (Arc<Drawn>, Arc<Apps>),
        init: Option<Handle>,
        devices: Option<Devices>,
        first: Option<UnixStream>,
        x11: Option<UnixListener>,
    ) -> io::Result<()> {
        let mut event_loop: EventLoop<State> = EventLoop::try_new().map_err(io::Error::other)?;
        let mut display: Display<State> = Display::new().map_err(io::Error::other)?;
        let on_devices = devices.is_some();
        let (screen, inputs) = match devices {
            Some(devices) => (Showing::Display(devices.screen), devices.input),
            None => (Showing::headless(), Vec::new()),
        };
        let mut state = State::new(&display, screen, drawn, init)?;
        start_dropping_pools(&mut state)?;
        if let Some((keymap, layout)) = state.init.as_ref().and_then(|init| init.keymap.clone()) {
            // It says why on standard error.
            let _ = state.take_keymap(&keymap, &layout);
        }
        if let Some(first) = first {
            report(take(&mut state.display, state.init.as_ref(), first));
        }
        let handle = event_loop.handle();
        // Before any request is answered, so XWayland's socket exists once
        // the compositor has answered one.
        if on_devices && let Err(error) = start_xwayland(&handle, &mut state, x11) {
            eprintln!("compositor: can't start XWayland: {error}");
        }
        let clients = display.backend().poll_fd().try_clone_to_owned()?;
        handle
            .insert_source(readable(clients), move |_, _, state: &mut State| {
                display.dispatch_clients(state)?;
                Ok(PostAction::Continue)
            })
            .map_err(not_inserted)?;
        self.display.set_nonblocking(true)?;
        let mut spare = spare_file(&self.display);
        handle
            .insert_source(readable(self.display), move |_, socket, state| {
                accept_each(socket, &mut spare, |stream| {
                    take(&mut state.display, state.init.as_ref(), stream)
                });
                Ok(PostAction::Continue)
            })
            .map_err(not_inserted)?;
        let mut spare = spare_file(&self.bus);
        handle
            .insert_source(readable(self.bus), move |_, bus, _| {
                accept_each(bus, &mut spare, |stream| connected(stream, &apps));
                Ok(PostAction::Continue)
            })
            .map_err(not_inserted)?;
        for (device, axes) in inputs {
            for event in axes {
                state.input(event);
            }
            state.inputs.push(device.try_clone()?);
            handle
                .insert_source(
                    readable(device),
                    |_, device, state: &mut State| match input::read(device) {
                        Ok(events) => {
                            for event in events {
                                state.input(event);
                            }
                            Ok(PostAction::Continue)
                        }
                        Err(error) => {
                            eprintln!("compositor: an input device stopped: {error}");
                            Ok(PostAction::Remove)
                        }
                    },
                )
                .map_err(not_inserted)?;
        }
        handle
            .insert_source(requests, |event, _, state| match event {
                // The caller may have stopped waiting for an answer, which
                // isn't ours to report.
                channel::Event::Msg(Request::Windows(reply)) => {
                    // The host reads the LED once this is answered.
                    state.catch_up();
                    let _ = reply.send(state.windows());
                }
                channel::Event::Msg(Request::Pixels(id, reply)) => {
                    let _ = reply.send(state.pixels(id));
                }
                channel::Event::Msg(Request::Input(events)) => {
                    for event in events {
                        state.input(event);
                    }
                }
                channel::Event::Msg(Request::Change(change, reply)) => {
                    let _ = reply.send(change(state));
                }
                channel::Event::Msg(Request::Type(part, reply)) => {
                    let _ = reply.send(state.type_part(&part));
                }
                channel::Event::Msg(Request::Launched(group, reply)) => {
                    state.launched(group, reply);
                }
                channel::Event::Msg(Request::Owner(id, reply)) => {
                    let _ = reply.send(state.owner(id));
                }
                channel::Event::Closed => state.stopped = true,
            })
            .map_err(not_inserted)?;
        while !state.stopped {
            event_loop.dispatch(state.until_frame(), &mut state)?;
            state.draw();
            state.frame();
            state.light_caps_lock();
            // Smithay's Rust backend drops a client it can't write to, and
            // reports no error here.
            let _ = state.display.flush_clients();
            state.drain_xwayland();
        }
        Ok(())
    }
}

/// Starts the thread on which Smithay drops each shared memory pool. Smithay
/// starts it once in the life of the process, as the first pool goes away.
/// When it can't, it panics, and does so again for each later pool. So this
/// makes a pool that goes away at once, on a display that serves nothing
/// else, before the compositor has a client that the panic would cost.
fn start_dropping_pools(state: &mut State) -> io::Result<()> {
    let mut unserved = Display::<State>::new().map_err(io::Error::other)?;
    let (served, client_end) = UnixStream::pair()?;
    let mut handle = unserved.handle();
    let client = handle.insert_client(served, Arc::new(()))?;
    let shm =
        (client.create_resource::<WlShm, (), State>(&handle, 1, ())).map_err(io::Error::other)?;
    // Each message is its object's ID, its length in bytes over its request's
    // number, and its arguments. `create_pool`, request 0, makes the client's
    // first object, whose ID is 2, one byte long. `destroy` is request 1.
    let requests = [shm.id().protocol_id(), 16 << 16, 2, 1, 2, (8 << 16) | 1];
    let requests = requests.map(u32::to_ne_bytes);
    let memory = memfd_create("pool", MemfdFlags::CLOEXEC)?;
    let sent = [memory.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    control.push(SendAncillaryMessage::ScmRights(&sent));
    let bytes = [io::IoSlice::new(requests.as_flattened())];
    sendmsg(&client_end, &bytes, &mut control, SendFlags::empty())?;
    // It counts none for a client that made an error, as when Smithay can't
    // map the pool.
    match unserved.dispatch_clients(state)? {
        2 => Ok(()),
        _ => Err(io::Error::other("Smithay refused a shared memory pool")),
    }
}

/// Starts XWayland at display [`X11_DISPLAY`], and on `x11` too, when
/// given, as the module says, and manages its windows once it is ready.
/// Without `x11`, Smithay runs it by the name [`XWAYLAND`], which the
/// loader's default search finds in `/usr/bin`, because the compositor has
/// no `PATH`.
///
/// Smithay makes XWayland's Wayland connection itself, and its client's data
/// is what starts a thread as that ends. So Smithay makes it on a display
/// that serves nothing, and XWayland is told to use another, which is a
/// client of the compositor's display with the same data.
fn start_xwayland(
    handle: &calloop::LoopHandle<'static, State>,
    state: &mut State,
    x11: Option<UnixListener>,
) -> io::Result<()> {
    let (wayland, xwayland_end) = UnixStream::pair()?;
    let mut inherited = vec![xwayland_end.as_raw_fd()];
    // Smithay sets it too, before it takes these.
    let mut env = vec![("WAYLAND_SOCKET", xwayland_end.as_raw_fd().to_string())];
    let init = x11.as_ref().map(|_| autobound()).transpose()?;
    // It waits there until XWayland takes it, as XWayland starts.
    let mut early = (init.as_ref())
        .map(|init| UnixStream::connect_addr(&init.local_addr()?))
        .transpose()?;
    if let (Some(x11), Some(init)) = (&x11, &init) {
        inherited.extend([x11.as_raw_fd(), init.as_raw_fd()]);
        env.push(("PATH", XWAYLAND_DIRECTORY.to_owned()));
        env.push((X11_SOCKET, x11.as_raw_fd().to_string()));
        env.push((X11_INIT_SOCKET, init.as_raw_fd().to_string()));
    }
    // XWayland inherits them, and the compositor starts nothing else.
    for socket in inherited {
        // SAFETY: `fcntl` with `F_SETFD` takes no pointer.
        if unsafe { libc::fcntl(socket, libc::F_SETFD, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let unserved = Display::<State>::new().map_err(io::Error::other)?.handle();
    let (xwayland, client) = XWayland::spawn(
        &unserved,
        X11_DISPLAY,
        env,
        false,
        Stdio::null(),
        Stdio::inherit(),
        |_| (),
    )?;
    // It never drops, because Smithay starts a thread as it does.
    let mut xwayland = mem::ManuallyDrop::new(xwayland);
    // XWayland holds the only copies now.
    drop((x11, init));
    // XWayland writes to this pipe once it is ready, or closes it as it
    // ends. Smithay's own source takes a closed pipe for one that isn't
    // ready yet, and wakes the loop without end, so the compositor waits
    // for the pipe itself, once.
    let ready = xwayland.poll_fd().try_clone_to_owned()?;
    let data =
        (unserved.backend_handle().get_client_data(client.id())).map_err(io::Error::other)?;
    let client = state.display.insert_client(wayland, data)?;
    state.xwayland_end = Some(xwayland_end);
    let windows = handle.clone();
    handle
        .insert_source(readable(ready), move |_, pipe, state: &mut State| {
            match xwayland.take_socket() {
                Ok(Some(x11_socket)) => {
                    let early = early.take();
                    match manage_windows(&windows, early, x11_socket, &client) {
                        Ok((redirect, wm)) => {
                            state.redirect = redirect;
                            state.xwm = Some(wm);
                        }
                        // XWayland ends, with no X client left.
                        Err(error) => {
                            eprintln!("compositor: can't manage XWayland's windows: {error}");
                            state.end_xwayland();
                        }
                    }
                }
                // XWayland writes the number and the newline apart.
                Ok(None) if !hung_up(pipe.as_fd()) => return Ok(PostAction::Continue),
                _ => {
                    eprintln!("compositor: XWayland ended as it started");
                    state.end_xwayland();
                }
            }
            Ok(PostAction::Remove)
        })
        .map_err(not_inserted)?;
    Ok(())
}

/// Starts the window manager on `x11`, its connection to XWayland, which is
/// `client`, once the root window's children are redirected on `early`, when
/// given. Returns what [`redirect_children`] does, and the window manager.
fn manage_windows(
    handle: &calloop::LoopHandle<'static, State>,
    early: Option<UnixStream>,
    x11: UnixStream,
    client: &Client,
) -> Result<(Option<RustConnection>, X11Wm), Box<dyn std::error::Error>> {
    let redirect = early.map(redirect_children).transpose()?;
    // Before the window manager owns `WM_S0`, so XWayland has taken no app's
    // connection, which would keep it from ending. After the redirect,
    // because XWayland ends only as a client that finished connecting leaves.
    let _ = thread::Builder::new().spawn(|| {})?.join();
    // Something else may have taken the last thread since.
    let started = panic::AssertUnwindSafe(|| X11Wm::start_wm(handle.clone(), x11, client.clone()));
    let wm = panic::catch_unwind(started).map_err(|_| "Smithay panicked")??;
    Ok((redirect, wm))
}

/// A socket that listens at an abstract address that the kernel picks, so
/// that no address an earlier XWayland still holds is in its way.
fn autobound() -> io::Result<UnixListener> {
    // SAFETY: `socket` and `listen` take no pointer. `bind` reads only the
    // family from `family`, as the size given says, which outlives the
    // call, and that size makes the kernel pick the address. The new
    // descriptor is owned here alone.
    unsafe {
        let socket = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if socket < 0 {
            return Err(io::Error::last_os_error());
        }
        let socket = OwnedFd::from_raw_fd(socket);
        let family = libc::AF_UNIX as libc::sa_family_t;
        let size = mem::size_of::<libc::sa_family_t>() as libc::socklen_t;
        if libc::bind(socket.as_raw_fd(), (&raw const family).cast(), size) < 0
            || libc::listen(socket.as_raw_fd(), 1) < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(UnixListener::from(socket))
    }
}

/// Speaks X11 on `stream`, a connection that XWayland takes as it starts,
/// and redirects the root window's children through it, as the window
/// manager would, so that each window that maps from then on has a surface
/// that shows what is drawn in it. Returns the connection, which holds the
/// redirect while it lasts.
fn redirect_children(stream: UnixStream) -> Result<RustConnection, Box<dyn std::error::Error>> {
    let (stream, _) = DefaultStream::from_unix_stream(stream)?;
    let connection = RustConnection::connect_to_stream(stream, 0)?;
    let root = connection.setup().roots[0].root;
    (connection.composite_redirect_subwindows(root, Redirect::MANUAL)?).check()?;
    Ok(connection)
}

/// Runs the real XWayland, where Smithay runs the compositor as
/// [`XWAYLAND`], with `args`, the arguments Smithay gave. It listens on the
/// socket that [`X11_SOCKET`] names too, and takes connections from its
/// start on the one that [`X11_INIT_SOCKET`] names, when they name one.
/// XWayland gets the environment that Smithay gave, less `PATH` and those
/// two, as it would without the sockets. Returns only if that fails.
pub fn exec_xwayland(args: impl IntoIterator<Item = std::ffi::OsString>) -> io::Error {
    let mut command = Command::new(XWAYLAND_PROGRAM);
    command.arg0(XWAYLAND).args(args);
    if let Some(socket) = std::env::var_os(X11_SOCKET) {
        command.arg("-listenfd").arg(socket);
    }
    if let Some(socket) = std::env::var_os(X11_INIT_SOCKET) {
        command.arg("-initfd").arg(socket);
    }
    (command.env_remove("PATH").env_remove(X11_SOCKET))
        .env_remove(X11_INIT_SOCKET)
        .exec()
}

/// Whether nothing writes to the pipe `pipe` any more, and nothing is left
/// to read from it.
fn hung_up(pipe: BorrowedFd) -> bool {
    let mut polled = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the pointer and count describe `polled`, which outlives the
    // call.
    let ready = unsafe { libc::poll(&raw mut polled, 1, 0) };
    ready == 1 && polled.revents & libc::POLLHUP != 0 && polled.revents & libc::POLLIN == 0
}

impl TryFrom<UnixListener> for Socket {
    type Error = io::Error;

    /// A socket that something else bound, such as the init, and the bus
    /// beside it, which this binds in place of what was there, as a
    /// compositor that ran before may have left it. An app that waits for
    /// the display before it starts its accessibility finds the bus there.
    fn try_from(display: UnixListener) -> io::Result<Self> {
        let address = display.local_addr()?;
        let path = (address.as_pathname())
            .and_then(Path::parent)
            .ok_or_else(|| io::Error::other("the compositor's socket has no directory"))?
            .join(ACCESSIBILITY_BUS);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let bus = UnixListener::bind(&path)?;
        bus.set_nonblocking(true)?;
        Ok(Self { display, bus })
    }
}

/// Whether the process `pid` is there, which it is too when it runs as
/// another user, whom no signal can reach.
fn alive(pid: u32) -> bool {
    // SAFETY: `kill` takes no pointer, and signal 0 sends nothing.
    let signaled = unsafe { libc::kill(pid as i32, 0) };
    signaled == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Takes an app's connection to the accessibility bus on a thread of its
/// own, because the handshake waits for the app, and keeps it in `apps` by
/// the app's process ID. A connection whose handshake fails, or that no
/// thread can start for, is dropped.
fn connected(stream: UnixStream, apps: &Arc<Apps>) -> io::Result<()> {
    let pid = u32::try_from(peer(&stream)?.pid).map_err(io::Error::other)?;
    let apps = Arc::clone(apps);
    thread::Builder::new().spawn(move || {
        if let Ok(app) = App::accept(stream) {
            apps.add(pid, app);
        }
    })?;
    Ok(())
}

/// A source that wakes the event loop while `fd` has something to read.
fn readable<F: AsFd>(fd: F) -> Generic<F> {
    Generic::new(fd, Interest::READ, calloop::Mode::Level)
}

/// Hands each connection waiting on `listener` to `take`, until none is
/// left. It drops a connection that it can't accept, or that `take` can't
/// take, and says why on standard error, so the others are served. A
/// connection it can't accept, as when the process has no file free, waits,
/// and wakes the event loop again at once. So it closes `spare`, which it
/// keeps open for this, accepts that connection and closes it, and opens
/// `spare` again.
fn accept_each(
    listener: &UnixListener,
    spare: &mut Option<OwnedFd>,
    mut take: impl FnMut(UnixStream) -> io::Result<()>,
) {
    // Something else can take the file that closing `spare` freed before
    // `spare` opens again, and then it opens on a later wake instead.
    if spare.is_none() {
        *spare = spare_file(listener);
    }
    loop {
        let taken = match listener.accept() {
            Ok((stream, _)) => take(stream),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
            Err(error) => {
                *spare = None;
                let dropped = listener.accept().is_ok();
                *spare = spare_file(listener);
                // The connection still waits, and the event loop comes
                // back to it.
                if !dropped {
                    return;
                }
                Err(error)
            }
        };
        report(taken);
    }
}

/// Says on standard error why a connection was dropped, if it was.
fn report(taken: io::Result<()>) {
    if let Err(error) = taken {
        eprintln!("compositor: dropped a connection: {error}");
    }
}

/// A file to keep open beside `listener`, for [`accept_each`] to close when
/// the process has no other free.
fn spare_file(listener: &UnixListener) -> Option<OwnedFd> {
    listener.as_fd().try_clone_to_owned().ok()
}

fn not_inserted<T>(error: InsertError<T>) -> io::Error {
    io::Error::other(error.error)
}

/// Takes a connection to the socket: the init's, which asks through `init`,
/// when `init` is given and it comes from root, and the compositor doesn't
/// run as root, or else a client's. The init's connection is dropped when no
/// thread can start for it.
fn take(display: &mut DisplayHandle, init: Option<&Handle>, stream: UnixStream) -> io::Result<()> {
    match init {
        // SAFETY: `geteuid` takes nothing, and can't fail.
        Some(init) if peer(&stream)?.uid == 0 && unsafe { libc::geteuid() } != 0 => {
            let init = init.clone();
            thread::Builder::new().spawn(move || answer_init(stream, &init))?;
        }
        _ => {
            display.insert_client(stream, Arc::new(ClientState::default()))?;
        }
    }
    Ok(())
}

/// Who the process at the other end of `stream` was when it connected: its
/// process ID, user, and group.
fn peer(stream: &UnixStream) -> io::Result<libc::ucred> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the kernel writes at most `len` bytes to `credentials`, which
    // is that large, and both outlive the call.
    let got = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &raw mut len,
        )
    };
    match got {
        0 if len as usize == mem::size_of::<libc::ucred>() => Ok(credentials),
        0 => Err(io::Error::other("the kernel gave no peer credentials")),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Answers the init's one request on `stream`, which asks the event loop
/// through `handle`, as `desktop::protocol` says, and closes the connection.
/// A window that the event loop captures becomes a PNG here, and a change
/// waits here for the screen to settle, off the event loop. The init is
/// trusted no more than it must be: a request that doesn't come within
/// [`INIT_WAIT`], or that the protocol refuses, closes the connection with
/// no answer.
fn answer_init(mut stream: UnixStream, handle: &Handle) {
    let timed = (stream.set_read_timeout(Some(INIT_WAIT)))
        .and_then(|()| stream.set_write_timeout(Some(INIT_WAIT)));
    let (Ok(()), Ok(Some(request))) = (timed, ToCompositor::read(&mut stream)) else {
        return;
    };
    let Some(answers) = answer(request, handle) else {
        return;
    };
    for answer in answers {
        if answer.write(&mut stream).is_err() {
            return;
        }
    }
}

/// What answers `request`, which asks the event loop through `handle`, or
/// `None` if the event loop ended first.
fn answer(request: ToCompositor, handle: &Handle) -> Option<Vec<FromCompositor>> {
    let ask = |request: Request| handle.requests.send(request).ok();
    let changed = |change: Change| {
        let (reply, answer) = mpsc::channel();
        ask(Request::Change(change, reply))?;
        Some(match answer.recv().ok()? {
            Ok(()) => vec![handle.drawn.settled()],
            Err(reason) => vec![FromCompositor::Refused(reason.into_bytes())],
        })
    };
    match request {
        ToCompositor::Windows => {
            let (reply, answer) = mpsc::channel();
            ask(Request::Windows(reply))?;
            let windows = answer.recv().ok()?;
            Some(
                (windows.into_iter())
                    .map(FromCompositor::Window)
                    .chain([FromCompositor::Done])
                    .collect(),
            )
        }
        ToCompositor::Capture(id) => {
            let (reply, answer) = mpsc::channel();
            ask(Request::Pixels(id, reply))?;
            Some(match answer.recv().ok()? {
                None => vec![FromCompositor::Refused(missing(id).into_bytes())],
                Some(pixels) => {
                    let png = desktop::png::png(&pixels.rgb(), pixels.width, pixels.height);
                    (png.chunks(MAX_OUTPUT))
                        .map(|part| FromCompositor::Png(part.to_vec()))
                        .chain([FromCompositor::Done])
                        .collect()
                }
            })
        }
        ToCompositor::Focus(id) => changed(Box::new(move |state| state.focus(id))),
        ToCompositor::Close(id) => changed(Box::new(move |state| state.close(id))),
        ToCompositor::Move { window, to, size } => {
            changed(Box::new(move |state| state.move_window(window, to, size)))
        }
        ToCompositor::Launched(group) => {
            let (reply, answer) = mpsc::channel();
            ask(Request::Launched(group, reply))?;
            Some(match answer.recv_timeout(LAUNCH_WAIT) {
                Ok(id) => vec![FromCompositor::Opened(id), handle.drawn.settled()],
                Err(RecvTimeoutError::Timeout) => {
                    let seconds = LAUNCH_WAIT.as_secs();
                    let reason = format!("no window opened within {seconds} seconds");
                    vec![FromCompositor::Refused(reason.into_bytes())]
                }
                Err(RecvTimeoutError::Disconnected) => return None,
            })
        }
        ToCompositor::UiTree(id) => {
            let (reply, answer) = mpsc::channel();
            ask(Request::Owner(id, reply))?;
            let tree = answer.recv().ok()?.and_then(|owner| {
                let element = handle
                    .apps
                    .call(owner.pid, |app| app.window(&owner.title))?;
                Ok(tree_json(&element, owner.origin))
            });
            Some(match tree {
                Ok(tree) => (tree.as_bytes().chunks(MAX_OUTPUT))
                    .map(|part| FromCompositor::Tree(part.to_vec()))
                    .chain([FromCompositor::Done])
                    .collect(),
                Err(reason) => vec![FromCompositor::Refused(reason.into_bytes())],
            })
        }
        ToCompositor::Keymap => {
            let Some((keymap, layout)) = handle.keymap.clone() else {
                let reason = "this compositor keeps no keymap";
                return Some(vec![FromCompositor::Refused(reason.into())]);
            };
            changed(Box::new(move |state| {
                // A lock's own key changes the lock too, and would undo what
                // the init keeps if it came after.
                state.catch_up();
                state.take_keymap(&keymap, &layout)
            }))
        }
        ToCompositor::Type(text) => {
            // How many events the window may not have read yet.
            let mut unread = 0;
            for part in typing::parts(&text) {
                let length = part.events();
                if unread + length > typing::MOST {
                    handle.drawn.settled();
                    unread = 0;
                }
                let (reply, answer) = mpsc::channel();
                ask(Request::Type(part, reply))?;
                match answer.recv().ok()? {
                    Ok(before_next) => unread += if before_next { typing::MOST } else { length },
                    Err(reason) => return Some(vec![FromCompositor::Refused(reason.into_bytes())]),
                }
            }
            Some(vec![handle.drawn.settled()])
        }
        ToCompositor::UiAct {
            window,
            element,
            action,
        } => {
            let (reply, answer) = mpsc::channel();
            ask(Request::Owner(window, reply))?;
            let acted = answer
                .recv()
                .ok()?
                .and_then(|owner| (handle.apps).call(owner.pid, |app| app.act(&element, &action)));
            Some(match acted {
                Ok(()) => vec![handle.drawn.settled()],
                Err(reason) => vec![FromCompositor::Refused(reason.into_bytes())],
            })
        }
    }
}

/// `element`'s tree as JSON: an object with its `id`, `role`, `name`,
/// `x`, `y`, `width`, and `height` on the screen, when it has a place, its
/// `actions`, its `children`, each an object of the same kind, and
/// `unread`, when `children` leaves some out. `origin` is where the
/// window's surface has its top left corner on the screen.
fn tree_json(element: &Element, origin: Point<i32, Logical>) -> String {
    let place = match (element.position, element.size) {
        (Some((x, y)), Some((width, height))) => format!(
            r#""x":{},"y":{},"width":{width},"height":{height},"#,
            origin.x.saturating_add(x),
            origin.y.saturating_add(y),
        ),
        _ => String::new(),
    };
    let actions: Vec<String> = element.actions.iter().map(|a| json_string(a)).collect();
    let children: Vec<String> = (element.children.iter())
        .map(|child| tree_json(child, origin))
        .collect();
    let unread = match element.unread {
        0 => String::new(),
        unread => format!(r#","unread":{unread}"#),
    };
    format!(
        r#"{{"id":{},"role":{},"name":{},{place}"actions":[{}],"children":[{}]{unread}}}"#,
        json_string(&element.id),
        json_string(&element.role),
        json_string(&element.name),
        actions.join(","),
        children.join(","),
    )
}

/// Why the compositor can't do anything with the window with the ID `id`.
fn missing(id: u32) -> String {
    format!("no window has the ID {id}")
}

/// The keyboard's keymap before the compositor typed a text, as XKB text,
/// and its modifiers then, with the layout selected.
struct BeforeTyping {
    keymap: String,
    modifiers: ModifiersState,
}

/// What the event loop's callbacks reach.
struct State {
    compositor: CompositorState,
    xdg_shell: XdgShellState,
    xwayland_shell: XWaylandShellState,
    /// XWayland's end of its Wayland connection, which the compositor holds
    /// too, as the module says, while XWayland runs.
    xwayland_end: Option<UnixStream>,
    /// The same, once XWayland has ended.
    ended_xwayland: Option<UnixStream>,
    /// What manages XWayland's windows, once XWayland is ready. It stays
    /// when XWayland ends, because Smithay asks for it as it handles what
    /// XWayland had already sent.
    xwm: Option<X11Wm>,
    /// The connection that redirects the root window's children, from
    /// before the window manager starts, as the module says. The redirect
    /// goes with it. Only [`State::place_menu`] reads from it, so the 32 bytes
    /// that X sends every client for each new keymap wait there until then.
    redirect: Option<RustConnection>,
    shm: ShmState,
    seat_state: SeatState<Self>,
    keyboard: KeyboardHandle<Self>,
    /// The keymap that the keyboard last took from the init, as XKB text,
    /// or `None` while it has the default layout.
    keymap: Option<String>,
    /// What the keyboard goes back to before the next key that isn't a
    /// text's, once it has typed one.
    before_typing: Option<BeforeTyping>,
    /// The input devices, for the keyboard's Caps Lock LED.
    inputs: Vec<File>,
    /// Whether that LED is on, once the compositor has set it.
    caps_lock_lit: Option<bool>,
    text_inputs: TextInputs,
    seat: Seat<Self>,
    pointer: PointerHandle<Self>,
    output: Output,
    space: Space<Window>,
    /// The windows' popups.
    popups: PopupManager,
    /// The open menus that have the keyboard, each a popup that asked for a
    /// grab, and the window that they are all part of.
    grabbed: Option<(Window, PopupGrab<Self>)>,
    /// Whether the compositor's caller has gone, so it stops serving.
    stopped: bool,
    screen: Showing,
    /// What clients said changed in their surfaces since the screen was last
    /// drawn, each from its surface's top left corner.
    damage: Vec<(WlSurface, Rectangle<i32, Logical>)>,
    /// Each surface on the screen when it was last drawn, as
    /// [`State::on_screen`] gives them.
    places: Vec<Placed<WlSurface>>,
    /// Whether a window committed since the compositor last told its
    /// windows to draw their next frame, and so waits to hear it.
    committed: bool,
    /// When the compositor may next tell its windows to draw their next
    /// frame, one [`FRAME`] after it last did.
    next_frame: Instant,
    started: Instant,
    /// Where the pointer is.
    cursor: Point<f64, Logical>,
    /// The surface that was under the pointer, and where its top left
    /// corner was, when the compositor last told the pointer where it is.
    under: Option<(WlSurface, Point<f64, Logical>)>,
    /// The pointer's buttons that are down.
    held: BTreeSet<u16>,
    /// Whether the pointer told clients something since its last frame.
    in_frame: bool,
    /// The ID the next window gets.
    next_id: u32,
    /// What clients connect to, which knows who each one is.
    display: DisplayHandle,
    /// What to tell each time the compositor draws something new.
    drawn: Arc<Drawn>,
    /// What a connection from the init asks through, when the compositor
    /// takes one.
    init: Option<Handle>,
    /// The process groups whose first window something waits for, until
    /// when, and where its ID goes.
    launches: Vec<(u32, Instant, mpsc::Sender<u32>)>,
}

impl State {
    fn new(
        display: &Display<Self>,
        screen: Showing,
        drawn: Arc<Drawn>,
        init: Option<Handle>,
    ) -> io::Result<Self> {
        let handle = display.handle();
        let mut seat_state = SeatState::new();
        let mut seat: Seat<Self> = seat_state.new_wl_seat(&handle, "seat0");
        let keyboard = seat
            .add_keyboard(XkbConfig::default(), 600, 25)
            .map_err(io::Error::other)?;
        let pointer = seat.add_pointer();
        let output = Output::new(
            "Agent+".to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Agent+".to_owned(),
                model: "screen".to_owned(),
            },
        );
        let mode = Mode {
            size: SIZE.into(),
            refresh: REFRESH,
        };
        output.create_global::<Self>(&handle);
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        let mut space = Space::default();
        space.map_output(&output, (0, 0));
        Ok(Self {
            compositor: CompositorState::new::<Self>(&handle),
            xdg_shell: XdgShellState::new::<Self>(&handle),
            xwayland_shell: XWaylandShellState::new::<Self>(&handle),
            xwayland_end: None,
            ended_xwayland: None,
            xwm: None,
            redirect: None,
            shm: ShmState::new::<Self>(&handle, []),
            seat_state,
            keyboard,
            keymap: None,
            before_typing: None,
            inputs: Vec::new(),
            caps_lock_lit: None,
            text_inputs: TextInputs::new(&handle),
            seat,
            pointer,
            output,
            space,
            popups: PopupManager::default(),
            grabbed: None,
            stopped: false,
            screen,
            damage: Vec::new(),
            places: Vec::new(),
            committed: false,
            next_frame: Instant::now(),
            started: Instant::now(),
            cursor: (0.0, 0.0).into(),
            under: None,
            held: BTreeSet::new(),
            in_frame: false,
            next_id: 1,
            display: handle,
            drawn,
            init,
            launches: Vec::new(),
        })
    }

    /// The mapped windows, each with a buffer, by their IDs: where each is,
    /// its [`size`], and whether it has the keyboard, itself or through a
    /// menu.
    fn windows(&self) -> Vec<Listed> {
        let focus = self.keyboard.current_focus();
        let focused =
            (focus.as_ref().and_then(surface_of)).and_then(|surface| self.window_with(&surface));
        let mut windows: Vec<Listed> = (self.mapped())
            .filter_map(|(id, window)| {
                let at = self.space.element_location(window)?;
                let (width, height) = size(window);
                let (title, app_id) = names(window);
                Some(Listed {
                    id,
                    title: bounded(title),
                    app_id: bounded(app_id),
                    x: at.x,
                    y: at.y,
                    width: width.unsigned_abs(),
                    height: height.unsigned_abs(),
                    focused: focused.as_ref() == Some(window),
                })
            })
            .collect();
        windows.sort_by_key(|window| window.id);
        windows
    }

    /// The mapped windows that have a buffer, with their IDs.
    fn mapped(&self) -> impl Iterator<Item = (u32, &Window)> {
        (self.space.elements()).filter_map(|window| {
            buffer_size(&surface_of(window)?)?;
            Some((window.user_data().get::<Id>()?.0, window))
        })
    }

    /// The mapped window with the ID `id`.
    fn window(&self, id: u32) -> Option<&Window> {
        let mut mapped = self.mapped();
        mapped.find_map(|(mine, window)| (mine == id).then_some(window))
    }

    /// What the window with the ID `id` shows, as [`Headless::pixels`]
    /// says: its geometry, at its [`size`], drawn from its own buffers over
    /// black, and over it an X11 window's menus and tooltips.
    fn pixels(&self, id: u32) -> Option<Pixels> {
        let window = self.window(id)?;
        let corner = self.space.element_location(window)?;
        let (width, height) = size(window);
        if width <= 0 || height <= 0 {
            return None;
        }
        let len = i64::from(width) * i64::from(height) * 4;
        let mut pixels = vec![0; usize::try_from(len).ok()?];
        let mut canvas = Canvas {
            pixels: &mut pixels,
            width,
            height,
            stride: width * 4,
        };
        let whole = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let menus = (self.menus())
            .filter(|(menu, _)| (window.x11_surface()).is_some_and(|x11| self.is_for(menu, x11)))
            .map(|(_, menu)| menu);
        for (surface, place) in iter::once(window)
            .chain(menus)
            .flat_map(|window| self.placed(window))
        {
            draw_surface(&mut canvas, &surface, place.loc - corner, whole);
        }
        Some(Pixels {
            width: width.unsigned_abs(),
            height: height.unsigned_abs(),
            pixels,
        })
    }

    /// The mapped window with the ID `id`, or why there is none.
    fn found(&self, id: u32) -> Result<Window, String> {
        self.window(id).cloned().ok_or_else(|| missing(id))
    }

    /// Asks the window with the ID `id` to close.
    fn close(&mut self, id: u32) -> Result<(), String> {
        let window = self.found(id)?;
        if let Some(toplevel) = window.toplevel() {
            toplevel.send_close();
        }
        if let Some(x11) = window.x11_surface() {
            (x11.close()).map_err(|error| format!("can't ask the window to close: {error}"))?;
        }
        Ok(())
    }

    /// Asks the window with the ID `id` to take `size`.
    fn resize(&mut self, id: u32, size: (i32, i32)) -> Result<(), String> {
        let window = self.found(id)?;
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|state| state.size = Some(size.into()));
            toplevel.send_configure();
        }
        if let Some(x11) = window.x11_surface() {
            (self.resize_x11(x11, size.into()))
                .map_err(|error| format!("can't resize the window: {error}"))?;
        }
        Ok(())
    }

    /// Gives the X11 window `x11` the size `size` where it is, which it
    /// takes at once, and draws at later, and keeps it wholly on the screen.
    fn resize_x11(
        &mut self,
        x11: &X11Surface,
        size: Size<i32, Logical>,
    ) -> Result<(), X11SurfaceError> {
        x11.configure(Rectangle::new(x11.geometry().loc, size))?;
        if let Some(window) = self.x11_window(x11) {
            self.place(&window);
        }
        Ok(())
    }

    /// Gives the keyboard the keymap at `keymap`, as XKB text, or the
    /// default layout when there is none there, and selects the layout of
    /// it whose index, from 0, `layout` holds as decimal text, with the mask
    /// of its modifiers that are locked after a space. With none there, it
    /// selects the first, with none locked. A keymap the same as the one the
    /// keyboard has stays as it is, so that its state is what clients last
    /// heard. Taking it again would start that again, and Smithay tells
    /// clients nothing of a keymap they have, so they would go on with the
    /// old, and not hear the layout selected after it when that is the first.
    /// It gives the default layout, and says why on standard error, when
    /// the keymap can't be read or doesn't compile, and selects the first
    /// layout, with none locked, and says why, when `layout` can't be read.
    fn take_keymap(&mut self, keymap: &Path, layout: &Path) -> Result<(), String> {
        self.restore_keymap()?;
        let read = match fs::read_to_string(keymap) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("can't read your keyboard layout's keymap: {error}")),
            Ok(keymap) => Ok(Some(keymap)),
        };
        let keyboard = self.keyboard.clone();
        let taken = match read {
            Ok(keymap) if keymap == self.keymap => Ok(()),
            Ok(Some(keymap)) => match keyboard.set_keymap_from_string(self, keymap.clone()) {
                Ok(()) => {
                    self.keymap = Some(keymap);
                    Ok(())
                }
                Err(error) => self.take_default(Err(format!(
                    "your keyboard layout's keymap doesn't compile: {error}"
                ))),
            },
            Ok(None) => self.take_default(Ok(())),
            Err(reason) => self.take_default(Err(reason)),
        };
        let selected = match fs::read_to_string(layout) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((0, 0)),
            Err(error) => Err(format!("can't read the layout you selected: {error}")),
            Ok(selected) => (selected.split_once(' '))
                .and_then(|(index, locked)| Some((index.parse().ok()?, locked.parse().ok()?)))
                .ok_or_else(|| {
                    format!("the layout you selected, {selected:?}, isn't an index and a mask")
                }),
        };
        let (index, locked) = *selected.as_ref().unwrap_or(&(0, 0));
        self.select_layout(index, locked);
        (taken.and(selected.map(drop))).inspect_err(|reason| eprintln!("compositor: {reason}"))
    }

    /// Gives the keyboard the default layout, in place of a keymap that
    /// `taken` says why it didn't take, if it says.
    fn take_default(&mut self, taken: Result<(), String>) -> Result<(), String> {
        self.keymap = None;
        let keyboard = self.keyboard.clone();
        let default = keyboard.set_xkb_config(self, XkbConfig::default());
        default.map_err(|error| error.to_string()).and(taken)
    }

    /// Selects the keyboard's layout at `index`, from 0, and has Caps Lock
    /// and Num Lock on or off as `locked`, a mask of its keymap's modifiers,
    /// has them. Tells the client with the keyboard when that changes either.
    fn select_layout(&mut self, index: u32, locked: u32) {
        let keyboard = self.keyboard.clone();
        let (caps_lock, num_lock) = keyboard.with_xkb_state(self, |xkb| {
            let xkb = xkb.xkb().lock().unwrap_or_else(PoisonError::into_inner);
            // SAFETY: the keymap doesn't outlive `xkb`.
            let mut state = xkb::State::new(unsafe { xkb.keymap() });
            state.update_mask(0, 0, locked, 0, 0, 0);
            let is_locked = |name: &str| state.mod_name_is_active(name, xkb::STATE_MODS_LOCKED);
            (is_locked(xkb::MOD_NAME_CAPS), is_locked(xkb::MOD_NAME_NUM))
        });
        let select = |state: &mut Self| {
            keyboard.with_xkb_state(state, |mut xkb| xkb.set_layout(Layout(index)));
        };
        select(self);
        let before = keyboard.modifier_state();
        if (caps_lock, num_lock) == (before.caps_lock, before.num_lock) {
            return;
        }
        // Smithay goes back to the first layout with this, and still tells
        // clients of the one before, so that has to be the one selected.
        keyboard.set_modifier_state(ModifiersState {
            caps_lock,
            num_lock,
            ..before
        });
        select(self);
        // Smithay tells the client of a layout that changed, and of no lock.
        if let Some(focus) = keyboard.current_focus() {
            let (seat, serial) = (self.seat.clone(), SERIAL_COUNTER.next_serial());
            focus.modifiers(&seat, self, keyboard.modifier_state(), serial);
        }
    }

    /// Types `part` with its own keymap, which the keyboard keeps until
    /// [`State::restore_keymap`], and returns whether the window with the
    /// keyboard must catch up before the next part. An X11 app reads a key
    /// by the keymap that X has when the app asks for it, and not by the one
    /// it was pressed with, as a Wayland client does. Caps Lock is off
    /// meanwhile, so it changes no character. A character past U+FFFF goes
    /// as text to an app that takes text, because Chromium before version
    /// 160 cuts the one a key gives to 16 bits. The others go as keys, which
    /// a page can act on.
    fn type_part(&mut self, part: &Part) -> Result<bool, String> {
        let keyboard = self.keyboard.clone();
        if self.before_typing.is_none() {
            let keymap = keyboard.with_xkb_state(self, |xkb| {
                let xkb = xkb.xkb().lock().unwrap_or_else(PoisonError::into_inner);
                // SAFETY: the keymap doesn't outlive `xkb`.
                unsafe { xkb.keymap() }.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
            });
            let modifiers = keyboard.modifier_state();
            self.before_typing = Some(BeforeTyping { keymap, modifiers });
        }
        (keyboard.set_keymap_from_string(self, part.keymap.clone()))
            .map_err(|error| format!("can't type the text: {error}"))?;
        let time = event_time();
        let focus = keyboard.current_focus();
        let text_surface = (focus.as_ref())
            .and_then(surface_of)
            .filter(|surface| self.text_inputs.takes(surface));
        for action in part.actions(text_surface.is_some()) {
            match action {
                Action::Key(code, state) => self.key(code, state, time),
                Action::Text(character) => {
                    if let Some(surface) = &text_surface {
                        self.text_inputs.give(surface, &character.to_string());
                    }
                }
            }
        }
        Ok(focus.is_some_and(|focus| focus.target().is_err()))
    }

    /// Gives the keyboard back the keymap it had before
    /// [`State::type_part`], with its layout and its locks, if it typed. The
    /// next key that isn't a text's does this, and not the end of the text,
    /// so that an X11 app has until then to read the text's last keys.
    fn restore_keymap(&mut self) -> Result<(), String> {
        let Some(BeforeTyping { keymap, modifiers }) = self.before_typing.take() else {
            return Ok(());
        };
        let keyboard = self.keyboard.clone();
        (keyboard.set_keymap_from_string(self, keymap))
            .map_err(|error| format!("can't put your keyboard layout back: {error}"))?;
        // A key that was held then may be up now, so only the locks are put
        // back.
        let before = modifiers.serialized;
        self.select_layout(before.layout_effective, before.locked);
        Ok(())
    }

    /// Has the keyboard's LED say whether Caps Lock is on for the next key
    /// that isn't a text's. The host reads it there, and leaves a text to the
    /// compositor while it is on. The kernel sets the LED too, by its own
    /// count of the presses of the key that is Caps Lock on a US keyboard,
    /// which can differ from the keymap's.
    fn light_caps_lock(&mut self) {
        let modifiers = match &self.before_typing {
            Some(before) => before.modifiers,
            None => self.keyboard.modifier_state(),
        };
        let on = modifiers.caps_lock;
        if self.caps_lock_lit.replace(on) == Some(on) {
            return;
        }
        for device in &self.inputs {
            if let Err(error) = input::light_caps_lock(device, on) {
                eprintln!("compositor: can't set the Caps Lock LED: {error}");
            }
        }
    }

    /// Takes what the input devices have waiting, and then sets the Caps
    /// Lock LED, so that the LED counts every key pressed so far.
    fn catch_up(&mut self) {
        for index in 0..self.inputs.len() {
            // The event loop reads the device too, and reports its error.
            for event in input::read(&self.inputs[index]).unwrap_or_default() {
                self.input(event);
            }
        }
        self.light_caps_lock();
    }

    /// Raises the window with the ID `id`, and gives it the keyboard.
    fn focus(&mut self, id: u32) -> Result<(), String> {
        let window = self.found(id)?;
        self.focus_window(&window);
        Ok(())
    }

    /// Moves the window with the ID `id` to `to`, as [`State::place`]
    /// says, and asks it to take `size`, no larger than the screen, when
    /// one is given, which places it again once it does. A point off the
    /// screen is refused, as the host refuses one.
    fn move_window(&mut self, id: u32, to: Pixel, size: Option<(u16, u16)>) -> Result<(), String> {
        let window = self.found(id)?;
        let (x, y) = (i32::from(to.x), i32::from(to.y));
        if x >= SIZE.0 || y >= SIZE.1 {
            let (width, height) = SIZE;
            return Err(format!(
                "({x}, {y}) is outside the {width} by {height} screen"
            ));
        }
        if let Some((width, height)) = size {
            let size = (i32::from(width).min(SIZE.0), i32::from(height).min(SIZE.1));
            self.resize(id, size)?;
        }
        if let Some(at) = window.user_data().get::<At>() {
            at.0.set((x, y).into());
        }
        self.place(&window);
        self.refit(&window);
        Ok(())
    }

    /// Puts `window` with its top left corner where it was last asked to
    /// be, or as far left and up of it as the window needs to be wholly on
    /// the screen at its [`size`], and keeps its place among the windows
    /// over and under it.
    fn place(&mut self, window: &Window) {
        let Some(at) = window.user_data().get::<At>() else {
            return;
        };
        let (at, (width, height)) = (at.0.get(), size(window));
        let to: Point<i32, Logical> = (
            at.x.min(SIZE.0 - width).max(0),
            at.y.min(SIZE.1 - height).max(0),
        )
            .into();
        if self.space.element_location(window) == Some(to) {
            return;
        }
        let over: Vec<Window> = (self.space.elements())
            .skip_while(|other| *other != window)
            .skip(1)
            .cloned()
            .collect();
        self.space.map_element(window.clone(), to, false);
        for other in &over {
            self.space.raise_element(other, false);
        }
        // X11 apps place what they open from where X says the window is.
        // An error means XWayland has gone, and the window with it.
        if let Some(x11) = window.x11_surface() {
            let _ = x11.configure(Rectangle::new(to, x11.geometry().size));
        }
    }

    /// Fits each open popup of `window` whose positioner is reactive to the
    /// screen again, now that the window or a popup of it may have moved, and
    /// tells its app when that changes the popup's place or size.
    fn refit(&self, window: &Window) {
        for (popup, _) in self.popups_of(window) {
            let PopupKind::Xdg(popup) = popup else {
                continue;
            };
            let positioner = popup.with_pending_state(|state| state.positioner);
            if positioner.reactive && popup.is_initial_configure_sent() {
                self.position(&popup, positioner);
                // An error means that its app hasn't drawn it since it made
                // the positioner reactive, and it is fitted once it does.
                let _ = popup.send_pending_configure();
            }
        }
    }

    /// Puts `popup` where `positioner` asks, adjusted as it allows so that
    /// the popup fits on the screen. A popup with no window shows nowhere, so
    /// it isn't adjusted.
    fn position(&self, popup: &PopupSurface, positioner: PositionerState) {
        let window = self.window_with(popup.wl_surface());
        let at = window.and_then(|window| self.space.element_location(&window));
        let geometry = match at {
            // A positioner counts from the popup's parent, which can be
            // another popup.
            Some(at) => {
                let parent = at + get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
                let screen = Rectangle::new(Point::default() - parent, SIZE.into());
                positioner.get_unconstrained_geometry(screen)
            }
            None => positioner.get_geometry(),
        };
        popup.with_pending_state(|state| {
            state.geometry = geometry;
            state.positioner = positioner;
        });
    }

    /// Answers on `reply` with the ID of the first window that a process in
    /// the process group `group` opens: the one with the lowest ID that is
    /// open now, or else the next that opens within [`LAUNCH_WAIT`].
    fn launched(&mut self, group: u32, reply: mpsc::Sender<u32>) {
        let now = Instant::now();
        self.launches.retain(|(_, until, _)| *until > now);
        let first = (self.mapped())
            .filter(|(_, window)| self.group(window) == Some(group))
            .map(|(id, _)| id)
            .min();
        match first {
            Some(id) => drop(reply.send(id)),
            None => self.launches.push((group, now + LAUNCH_WAIT, reply)),
        }
    }

    /// Answers each wait for `window`'s process group, which just opened
    /// it, with its ID.
    fn opened(&mut self, window: &Window) {
        let (Some(group), Some(id)) = (self.group(window), window.user_data().get::<Id>()) else {
            return;
        };
        self.launches.retain(|(waited, _, reply)| {
            if *waited == group {
                // The waiter may have stopped waiting, which isn't ours to
                // report.
                let _ = reply.send(id.0);
            }
            *waited != group
        });
    }

    /// The process group of the process that opened `window`.
    fn group(&self, window: &Window) -> Option<u32> {
        // SAFETY: `getpgid` takes no pointer.
        let group = unsafe { libc::getpgid(self.pid(window)? as i32) };
        u32::try_from(group).ok()
    }

    /// The ID of the process that opened `window`. For an X11 window,
    /// XWayland draws it, and the process is the X11 client that XWayland
    /// says made it, whether or not the client says so itself.
    fn pid(&self, window: &Window) -> Option<u32> {
        if let Some(x11) = window.x11_surface() {
            // Smithay gives 0 when it can't ask XWayland.
            return x11.get_client_pid().ok().filter(|&pid| pid != 0);
        }
        let client = surface_of(window)?.client()?;
        let pid = client.get_credentials(&self.display).ok()?.pid;
        u32::try_from(pid).ok()
    }

    /// The app that opened the window with the ID `id`, or why there is
    /// none.
    fn owner(&self, id: u32) -> Result<Owner, String> {
        let window = self.found(id)?;
        Ok(Owner {
            pid: self.pid(&window).ok_or(NO_TREE)?,
            origin: self.origin(&window).ok_or_else(|| missing(id))?,
            title: names(&window).0.unwrap_or_default(),
        })
    }

    /// Where `window`'s surface has its top left corner on the screen.
    fn origin(&self, window: &Window) -> Option<Point<i32, Logical>> {
        Some(self.space.element_location(window)? - window.geometry().loc)
    }

    /// Redraws what changed since the screen was last drawn: what
    /// [`State::damage`] holds, and what [`moved`] finds, as far as either
    /// is [`visible`]. A change that isn't draws nothing.
    fn draw(&mut self) {
        let places = self.on_screen();
        // A surface that isn't on the screen now changed where it was, which
        // `moved` finds.
        let reported = mem::take(&mut self.damage);
        let reported = reported.into_iter().filter_map(|(surface, area)| {
            let index = places.iter().position(|(shown, _)| *shown == surface)?;
            Some((within(places[index].1, area)?, &places[index + 1..]))
        });
        let damage: Vec<Rect> = reported
            .chain(moved(&self.places, &places))
            .flat_map(|(area, over)| visible(area, over))
            .map(rect)
            .collect();
        let prev_places = mem::replace(&mut self.places, places);
        if damage.is_empty() {
            return;
        }
        self.drawn.drew();
        let mut hints = window_move_hints(&prev_places, &self.places);
        if let Showing::Display(screen) = &mut self.screen
            && screen.has_hint_buffer()
            && hints.len() < MAX_MOTION_HINTS
        {
            let stride = screen.stride();
            collect_scroll_hints(
                screen.pixels(),
                stride,
                &prev_places,
                &self.places,
                &damage,
                &mut hints,
            );
        }
        let mut canvas = self.screen.canvas();
        for clip in &damage {
            blit::clear(&mut canvas, *clip);
            for (surface, place) in &self.places {
                draw_surface(&mut canvas, surface, place.loc, *clip);
            }
        }
        if let Showing::Display(screen) = &mut self.screen {
            if !hints.is_empty() {
                const _: () = assert!(screen::HINT_BUFFER_BYTES == MOTION_HINT_BUFFER_BYTES);
                let mut buf = [0u8; MOTION_HINT_BUFFER_BYTES];
                encode_motion_hints(&hints, &mut buf);
                let _ = screen.send_hint_bytes(&buf);
            }
            if let Err(error) = screen.flush(&damage) {
                eprintln!("compositor: can't flush the screen: {error}");
            }
        }
    }

    /// Each surface on the screen, bottom first, so that each covers the
    /// ones under it, with its place there.
    fn on_screen(&self) -> Vec<Placed<WlSurface>> {
        (self.space.elements())
            .flat_map(|window| self.placed(window))
            .collect()
    }

    /// Each surface that `window` draws on, bottom first, with its place on
    /// the screen: its own surface and that one's subsurfaces, then its
    /// popups, each with its own subsurfaces.
    fn placed(&self, window: &Window) -> Vec<Placed<WlSurface>> {
        let Some(origin) = self.origin(window) else {
            return Vec::new();
        };
        let mut places = Vec::new();
        if let Some(root) = surface_of(window) {
            tree(&root, origin, &mut places);
            for (popup, at) in self.popups_of(window) {
                tree(popup.wl_surface(), origin + at, &mut places);
            }
        }
        places
    }

    /// The popups of `window`, bottom first, each with where its surface is
    /// from the top left corner of the window's own surface. Smithay gives
    /// them in another order, but a newer popup goes over each older one.
    fn popups_of(&self, window: &Window) -> Vec<(PopupKind, Point<i32, Logical>)> {
        let Some(root) = surface_of(window) else {
            return Vec::new();
        };
        let corner = window.geometry().loc;
        let mut popups: Vec<_> = PopupManager::popups_for_surface(&root)
            .map(|(popup, at)| {
                let at = corner + at - popup.geometry().loc;
                (popup, at)
            })
            .collect();
        // Smithay's shell keeps every popup, oldest first.
        let oldest_first = self.xdg_shell.popup_surfaces();
        popups.sort_by_key(|(popup, _)| {
            (oldest_first.iter()).position(|other| other.wl_surface() == popup.wl_surface())
        });
        popups
    }

    /// Tells each window to draw its next frame, when one has committed
    /// since the compositor last did, and that was a [`FRAME`] ago or more.
    /// A window that draws each frame it is told to so draws at most once a
    /// refresh.
    fn frame(&mut self) {
        let now = Instant::now();
        if !self.committed || now < self.next_frame {
            return;
        }
        self.committed = false;
        self.next_frame = now + FRAME;
        let time = now.duration_since(self.started);
        for window in self.space.elements() {
            window.send_frame(&self.output, time, Some(Duration::ZERO), |_, _| {
                Some(self.output.clone())
            });
        }
    }

    /// How long the event loop may wait for something to happen: until the
    /// next frame, while a window waits to hear it, and otherwise for as
    /// long as it takes.
    fn until_frame(&self) -> Option<Duration> {
        (self.committed).then(|| self.next_frame.saturating_duration_since(Instant::now()))
    }

    /// The surface under the screen's point `at`, and where that surface's
    /// top left corner is.
    fn surface_under(&self, at: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        let (window, location) = self.space.element_under(at)?;
        let at = at - location.to_f64();
        let popup = (self.popups_of(window).iter().rev()).find_map(|(popup, place)| {
            under_from_surface_tree(popup.wl_surface(), at, *place, WindowSurfaceType::ALL)
        });
        let own = WindowSurfaceType::TOPLEVEL | WindowSurfaceType::SUBSURFACE;
        let (surface, offset) = popup.or_else(|| window.surface_under(at, own))?;
        Some((surface, (offset + location).to_f64()))
    }

    /// Presses or releases the key with the evdev code `code`.
    fn key(&mut self, code: u16, state: KeyState, time: u32) {
        let keycode = Keycode::new(u32::from(code) + 8);
        let serial = SERIAL_COUNTER.next_serial();
        self.keyboard
            .clone()
            .input::<(), _>(self, keycode, state, serial, time, |_, _, _| {
                FilterResult::Forward
            });
    }

    /// Takes one event from the keyboard or the pointer.
    fn input(&mut self, event: input::Event) {
        let input::Event {
            kind,
            code,
            value,
            time,
        } = event;
        match (kind, code) {
            (EV_ABS, ABS_X) => {
                self.cursor.x = f64::from(value.clamp(0, SIZE.0 - 1));
            }
            (EV_ABS, ABS_Y) => {
                self.cursor.y = f64::from(value.clamp(0, SIZE.1 - 1));
            }
            (EV_KEY, button) if BUTTONS.contains(&button) => {
                self.move_pointer(time);
                let state = if value == 0 {
                    ButtonState::Released
                } else {
                    ButtonState::Pressed
                };
                if state == ButtonState::Pressed {
                    self.focus_under_pointer();
                }
                let event = ButtonEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                    button: u32::from(button),
                    state,
                };
                self.pointer.clone().button(self, &event);
                match state {
                    ButtonState::Pressed => self.held.insert(button),
                    ButtonState::Released => self.held.remove(&button),
                };
                self.in_frame = true;
            }
            // A value of 2 is the kernel's repeat, which clients make
            // themselves.
            (EV_KEY, key) if value != 2 => {
                let state = if value == 0 {
                    KeyState::Released
                } else {
                    KeyState::Pressed
                };
                if let Err(reason) = self.restore_keymap() {
                    eprintln!("compositor: {reason}");
                }
                self.key(key, state, time);
            }
            (EV_REL, REL_WHEEL | REL_HWHEEL) => {
                self.move_pointer(time);
                // The wheel turns up for a positive step, and Wayland scrolls
                // down for a positive value.
                let (axis, steps) = match code {
                    REL_WHEEL => (Axis::Vertical, value.saturating_neg()),
                    _ => (Axis::Horizontal, value),
                };
                let frame = AxisFrame::new(time)
                    .source(AxisSource::Wheel)
                    .value(axis, f64::from(steps) * 15.0)
                    .v120(axis, steps.saturating_mul(120));
                self.pointer.clone().axis(self, frame);
                self.in_frame = true;
            }
            (EV_LED, LED_CAPSL) => self.caps_lock_lit = Some(value != 0),
            (EV_SYN, SYN_REPORT) => {
                self.move_pointer(time);
                if mem::take(&mut self.in_frame) {
                    self.pointer.clone().frame(self);
                }
            }
            _ => {}
        }
    }

    /// Tells clients where the pointer is, if it moved since they last
    /// heard, or a window opened, closed, or moved under it. While a button
    /// is held, the surface the press started on keeps the pointer, and
    /// hears only of a move, but the pointer goes to any surface of an open
    /// menu's app. Once the button is released, the pointer goes to the
    /// surface under it. While a menu is open, no other app hears of it.
    fn move_pointer(&mut self, time: u32) {
        let mut under = self.surface_under(self.cursor);
        // Smithay holds the pointer only for a press with no menu open.
        let menus = (self.grabbed.as_ref()).and_then(|(window, _)| surface_of(window));
        let on_menus_app = menus.is_some_and(|menus| is_on_app(under.as_ref(), &menus));
        let held = !self.held.is_empty() && !on_menus_app;
        if held {
            under = (self.under.clone()).filter(|(surface, _)| surface.is_alive());
        }
        let focus = self.pointer.current_focus();
        let stale =
            under != self.under || focus.as_ref() != under.as_ref().map(|(surface, _)| surface);
        if self.cursor == self.pointer.current_location() && (held || !stale) {
            return;
        }
        let event = MotionEvent {
            location: self.cursor,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        };
        self.under.clone_from(&under);
        self.pointer.clone().motion(self, under, &event);
        self.in_frame = true;
    }

    /// Raises the window under the pointer, and gives it the keyboard. An
    /// X11 app's menu or tooltip takes neither. The menus of any other window
    /// are dismissed.
    fn focus_under_pointer(&mut self) {
        let under = self.space.element_under(self.cursor);
        let window = under.map(|(window, _)| window.clone());
        self.dismiss_menus(window.as_ref());
        let Some(window) = window else {
            return;
        };
        if (window.x11_surface()).is_some_and(X11Surface::is_override_redirect) {
            return;
        }
        self.focus_window(&window);
    }

    /// Raises `window`, and gives it the keyboard. X sends a click to its
    /// own topmost window, so X's windows then take the screen's order, but
    /// for menus and tooltips, which the window manager doesn't stack. Each
    /// window only ever moves down, to just under the one over it, so a menu
    /// stays over the windows it was over.
    fn focus_window(&mut self, window: &Window) {
        self.space.raise_element(window, false);
        if let Some(xwm) = self.xwm.as_mut().filter(|_| window.is_x11()) {
            let from_top = (self.space.elements().rev()).filter_map(Window::x11_surface);
            // An error means XWayland has gone, and its windows with it.
            let _ = xwm.update_stacking_order_downwards(from_top);
        }
        self.give_keyboard(Some(window));
    }

    /// Gives `window` the keyboard, once it has a surface, or takes it from
    /// the one that has it if that is `None`, and dismisses the menus of any
    /// other. An open menu of its own keeps the keyboard. A menu has the
    /// keyboard only for a window that was given it here, so this also
    /// activates `window`, and no other. It does so first, so an app has
    /// heard whether its window is active when the keyboard comes or goes.
    fn give_keyboard(&mut self, window: Option<&Window>) {
        if window.is_none_or(|window| surface_of(window).is_some()) {
            self.dismiss_menus(window);
            for other in self.space.elements() {
                other.set_activated(Some(other) == window);
                // One that has no configure yet learns it with its first.
                if let Some(toplevel) = other.toplevel()
                    && toplevel.is_initial_configure_sent()
                {
                    toplevel.send_pending_configure();
                }
            }
            let focus = window.cloned().map(Focus::Window);
            (self.keyboard.clone()).set_focus(self, focus, SERIAL_COUNTER.next_serial());
        }
    }

    /// Takes `window` off the screen, and passes the keyboard on, as
    /// [`State::pass_keyboard`] says.
    fn unmap(&mut self, window: &Window) {
        self.space.unmap_elem(window);
        self.pass_keyboard(window);
    }

    /// If `gone`, a window that is on the screen no more, has the keyboard,
    /// itself or through a menu, raises the window that its app says it
    /// belongs to, or else the topmost one left, and gives it the keyboard.
    /// No window gets it if none is left.
    fn pass_keyboard(&mut self, gone: &Window) {
        let on_menu = (self.grabbed.as_ref()).is_some_and(|(window, _)| window == gone);
        if !on_menu && self.keyboard.current_focus() != Some(Focus::Window(gone.clone())) {
            return;
        }
        let owns = |window: &&Window| match (gone.underlying_surface(), window.underlying_surface())
        {
            (WindowSurface::Wayland(gone), WindowSurface::Wayland(window)) => {
                gone.parent().as_ref() == Some(window.wl_surface())
            }
            (WindowSurface::X11(gone), WindowSurface::X11(window)) => {
                gone.is_transient_for() == Some(window.window_id())
            }
            _ => false,
        };
        let left = || self.mapped().map(|(_, window)| window);
        let next = left().find(owns).or_else(|| left().last()).cloned();
        match next {
            Some(next) => self.focus_window(&next),
            None => self.give_keyboard(None),
        }
    }

    /// Dismisses the open menus, unless they are `keep`'s.
    fn dismiss_menus(&mut self, keep: Option<&Window>) {
        if let Some((window, menus)) = &mut self.grabbed
            && Some(&*window) != keep
        {
            menus.ungrab(PopupUngrabStrategy::All);
            self.menus_closed();
        }
    }

    /// Gives the keyboard to the topmost menu that is still open, or else
    /// back to the menus' window, and ends their grabs.
    fn menus_closed(&mut self) {
        let Some((_, menus)) = &self.grabbed else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        match menus.current_grab() {
            topmost @ Some(Focus::Menu(_)) => {
                self.keyboard.clone().set_focus(self, topmost, serial);
            }
            // The pointer's grab ends the keyboard's with it, and tells the
            // app under the pointer where it is, in a frame of its own.
            _ => {
                self.grabbed = None;
                let pointer = self.pointer.clone();
                pointer.unset_grab(self, serial, event_time());
                pointer.frame(self);
            }
        }
    }

    /// Gives a new window an ID, and opens it at the screen's top left
    /// corner.
    fn add(&mut self, window: Window) {
        window.user_data().insert_if_missing(|| Id(self.next_id));
        (window.user_data()).insert_if_missing(|| At(Cell::new((0, 0).into())));
        (window.user_data()).insert_if_missing(|| Shown(Cell::new(false)));
        self.next_id = self.next_id.saturating_add(1);
        self.space.map_element(window, (0, 0), false);
    }

    /// Gives `window` the keyboard, and answers each wait for its process
    /// group, when it has a buffer and had none when the compositor last
    /// looked. When it had one and has none, its app hid it, and it passes
    /// the keyboard on.
    fn show(&mut self, window: &Window) {
        let has = surface_of(window).as_ref().and_then(buffer_size).is_some();
        let Some(shown) = window.user_data().get::<Shown>() else {
            return;
        };
        match (shown.0.replace(has), has) {
            (false, true) => {
                self.give_keyboard(Some(window));
                self.opened(window);
            }
            (true, false) => self.pass_keyboard(window),
            _ => {}
        }
    }

    /// The mapped window, Wayland or X11, that `surface` is part of: the
    /// surface it draws on, or a subsurface or a popup of that, or of one of
    /// those.
    fn window_with(&self, surface: &WlSurface) -> Option<Window> {
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        if let Some(popup) = self.popups.find_popup(&root) {
            root = find_popup_root_surface(&popup).ok()?;
        }
        (self.space.elements())
            .find(|window| window.wl_surface().as_deref() == Some(&root))
            .cloned()
    }

    /// The mapped window of the X11 window `x11`, found by its IDs, because
    /// Smithay takes no X11 window that X destroyed as equal to any.
    fn x11_window(&self, x11: &X11Surface) -> Option<Window> {
        let ids = |x11: &X11Surface| (x11.xwm_id(), x11.window_id());
        (self.space.elements())
            .find(|window| window.x11_surface().map(ids) == Some(ids(x11)))
            .cloned()
    }

    /// The X11 apps' menus and tooltips on the screen, bottom first.
    fn menus(&self) -> impl Iterator<Item = (&X11Surface, &Window)> {
        (self.space.elements()).filter_map(|window| {
            let x11 = window.x11_surface()?;
            x11.is_override_redirect().then_some((x11, window))
        })
    }

    /// Whether `menu`, an X11 app's menu or tooltip, is for the window
    /// `x11`, as the module says.
    fn is_for(&self, menu: &X11Surface, x11: &X11Surface) -> bool {
        let mut named = menu.is_transient_for();
        // Menus that name each other in a circle name no window, so this
        // follows no more names than there are menus.
        for _ in self.menus() {
            let Some((menu, _)) = (self.menus()).find(|(menu, _)| Some(menu.window_id()) == named)
            else {
                break;
            };
            named = menu.is_transient_for();
        }
        let mut windows = self.mapped().filter_map(|(_, window)| window.x11_surface());
        if let Some(window) = windows.find(|window| Some(window.window_id()) == named) {
            return window.window_id() == x11.window_id();
        }
        // X gives each client IDs that differ from any other client's
        // outside this mask.
        self.redirect.as_ref().is_some_and(|redirect| {
            let mask = redirect.setup().resource_id_mask;
            menu.window_id() | mask == x11.window_id() | mask
        })
    }

    /// Puts `menu`, an X11 app's menu or tooltip, at `at`, and stacks it
    /// among the others as X does. X says what it is right over as it
    /// moves, but that may be a window that doesn't show, so the compositor
    /// asks for the whole stack, when there is more than one to stack.
    fn place_menu(&mut self, menu: Window, at: Point<i32, Logical>) {
        self.space.map_element(menu, at, false);
        let menus: Vec<(X11Window, Window)> = (self.menus())
            .map(|(x11, menu)| (x11.window_id(), menu.clone()))
            .collect();
        let Some(redirect) = self.redirect.as_ref().filter(|_| menus.len() > 1) else {
            return;
        };
        let root = redirect.setup().roots[0].root;
        let asked = redirect.query_tree(root).map(|asked| asked.reply());
        // An error means XWayland has gone, and the windows with it.
        let Ok(Ok(tree)) = asked else {
            return;
        };
        // What else X sent waits there, and would pile up.
        while let Ok(Some(_)) = redirect.poll_for_event() {}
        // X gives the root window's children bottom first.
        for id in tree.children {
            if let Some((_, menu)) = menus.iter().find(|(menu, _)| *menu == id) {
                self.space.raise_element(menu, false);
            }
        }
    }

    /// Has [`State::drain_xwayland`] read XWayland's end of its Wayland
    /// connection from now on. XWayland has ended, or does so once no X client
    /// is left.
    fn end_xwayland(&mut self) {
        if let Some(end) = self.xwayland_end.take() {
            // It fails only for a descriptor that isn't open.
            let _ = end.set_nonblocking(true);
            self.ended_xwayland = Some(end);
        }
    }

    /// Throws away what the compositor sent XWayland once it ended, such as
    /// a new keymap, because Smithay's Rust backend drops a client that reads
    /// nothing.
    fn drain_xwayland(&mut self) {
        if let Some(end) = &mut self.ended_xwayland {
            while matches!(end.read(&mut [0; 4096]), Ok(1..)) {}
        }
    }

    /// Takes `x11` off the screen.
    fn unmap_x11(&mut self, x11: &X11Surface) {
        if let Some(window) = self.x11_window(x11) {
            self.unmap(&window);
        }
    }
}

/// Whether `under`, what the pointer is on, is a surface of the app whose
/// surface is `app`.
fn is_on_app(under: Option<&(WlSurface, Point<f64, Logical>)>, app: &WlSurface) -> bool {
    under.is_some_and(|(surface, _)| surface.id().same_client_as(&app.id()))
}

/// The surface that `target`, a window or what has the keyboard, draws on,
/// which an X11 window has once XWayland has associated one with it.
fn surface_of(target: &impl WaylandFocus) -> Option<WlSurface> {
    let surface = target.wl_surface()?.into_owned();
    surface.is_alive().then_some(surface)
}

/// Adds `surface`, with its top left corner at `at`, and its subsurfaces,
/// to `surfaces`, in the order they stack, bottom first, each with its
/// place, which has the size of its buffer, because that is what is drawn.
/// A surface with no buffer isn't shown, and nor are its subsurfaces.
fn tree(surface: &WlSurface, at: Point<i32, Logical>, surfaces: &mut Vec<Placed<WlSurface>>) {
    // A subsurface's view holds where it is in its parent.
    let place = |states: &SurfaceData, parent: &Point<i32, Logical>| {
        let state = states.data_map.get::<RendererSurfaceStateUserData>()?;
        let state = state.lock().ok()?;
        let size = buffer_dimensions(state.buffer()?)?;
        let at = *parent + state.view()?.offset;
        Some(Rectangle::new(at, (size.w, size.h).into()))
    };
    compositor::with_surface_tree_upward(
        surface,
        at,
        |_, states, parent| match place(states, parent) {
            Some(place) => TraversalAction::DoChildren(place.loc),
            None => TraversalAction::SkipChildren,
        },
        |surface, states, parent| {
            if let Some(place) = place(states, parent) {
                surfaces.push((surface.clone(), place));
            }
        },
        |_, _, _| true,
    );
}

/// A surface with its place on the screen, among others, bottom first.
type Placed<S> = (S, Rectangle<i32, Logical>);

/// Where the screen changed from `before` to `after`, which hold each
/// surface's place, bottom first: each place in `before` that `after`
/// doesn't have, each in `after` that `before` didn't have, and where two
/// surfaces that kept their places changed which is on top. That is where
/// each surface was and is that appeared, went, moved, or changed size,
/// and where one went over or under another. Each comes with the surfaces
/// that were or are over it, which can hide the change. Where one of those
/// changed too, that is a change of its own.
fn moved<'a, S: PartialEq>(
    before: &'a [Placed<S>],
    after: &'a [Placed<S>],
) -> impl Iterator<Item = (Rectangle<i32, Logical>, &'a [Placed<S>])> {
    let only_in = |places: &'a [Placed<S>], others: &'a [Placed<S>]| {
        (places.iter().enumerate())
            .filter(|(_, place)| !others.contains(place))
            .map(|(index, place)| (place.1, &places[index + 1..]))
    };
    // Each place in both, bottom first as it was, with its index in `after`.
    let kept: Vec<_> = (before.iter())
        .filter_map(|place| Some((place.1, after.iter().position(|other| other == place)?)))
        .collect();
    let mut swapped = Vec::new();
    for (index, (under, under_now)) in kept.iter().enumerate() {
        for (over, over_now) in &kept[index + 1..] {
            if over_now < under_now {
                let shared = under.intersection(*over);
                swapped.extend(shared.map(|shared| (shared, &after[under_now + 1..])));
            }
        }
    }
    (only_in(before, after).chain(only_in(after, before))).chain(swapped)
}

/// `area`, which counts from the top left corner of a surface at `place`,
/// as a part of the screen, and as far as it is in that surface.
fn within(
    place: Rectangle<i32, Logical>,
    area: Rectangle<i32, Logical>,
) -> Option<Rectangle<i32, Logical>> {
    let at = (
        place.loc.x.saturating_add(area.loc.x),
        place.loc.y.saturating_add(area.loc.y),
    );
    Rectangle::new(at.into(), area.size).intersection(place)
}

/// The parts of `area` that are on the screen, and that no surface in
/// `over` hides. A surface hides what is under its opaque parts, which are
/// all of a buffer with no alpha, and otherwise what its client says. A
/// client that scaled or transformed its buffer, which is drawn as it is,
/// says so of other pixels than those drawn, so its surface hides nothing.
fn visible(
    area: Rectangle<i32, Logical>,
    over: &[Placed<WlSurface>],
) -> Vec<Rectangle<i32, Logical>> {
    let screen = Rectangle::from_size(SIZE.into());
    let mut left: Vec<_> = area.intersection(screen).into_iter().collect();
    for (surface, place) in over {
        if left.is_empty() {
            break;
        }
        with_renderer_surface_state(surface, |state| {
            if state.buffer_scale() != 1 || state.buffer_transform() != Transform::Normal {
                return;
            }
            let opaque = state.opaque_regions().unwrap_or_default().iter();
            let hidden = opaque.filter_map(|area| within(*place, *area));
            left = Rectangle::subtract_rects_many_in_place(mem::take(&mut left), hidden);
        });
    }
    left
}

/// Bounded window-move motion hints for surfaces that kept their size and
/// moved to a different position between `before` and `after`.
fn window_move_hints<S: PartialEq>(before: &[Placed<S>], after: &[Placed<S>]) -> Vec<MotionHint> {
    let mut hints = Vec::new();
    for (surface, new_rect) in after {
        if hints.len() >= MAX_MOTION_HINTS {
            break;
        }
        let Some((_, old_rect)) = before.iter().find(|(s, _)| s == surface) else {
            continue;
        };
        if old_rect.size != new_rect.size || old_rect.loc == new_rect.loc {
            continue;
        }
        let dx = new_rect.loc.x.saturating_sub(old_rect.loc.x);
        let dy = new_rect.loc.y.saturating_sub(old_rect.loc.y);
        let x0 = new_rect.loc.x.clamp(0, SIZE.0);
        let y0 = new_rect.loc.y.clamp(0, SIZE.1);
        let x1 = new_rect
            .loc
            .x
            .saturating_add(new_rect.size.w)
            .clamp(x0, SIZE.0);
        let y1 = new_rect
            .loc
            .y
            .saturating_add(new_rect.size.h)
            .clamp(y0, SIZE.1);
        if x1 - x0 < 16 || y1 - y0 < 16 {
            continue;
        }
        if let Some(hint) = validate_motion_hint(MotionHint {
            x: x0 as u32,
            y: y0 as u32,
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
            dx,
            dy,
        }) {
            hints.push(hint);
        }
    }
    hints
}

/// Minimum width/height in pixels of a damaged stationary surface region to
/// probe for vertical or horizontal scrolling.
const MIN_SCROLL_SPAN: i32 = 64;
/// Maximum scroll displacement (in pixels) probed per frame.
const MAX_SCROLL_SHIFT: i32 = 256;

/// Probes damaged stationary surfaces against the previous screen framebuffer
/// `prev_screen` to emit bounded scroll hints before the new frame is blitted.
fn collect_scroll_hints(
    prev_screen: &[u8],
    screen_stride: i32,
    before: &[Placed<WlSurface>],
    after: &[Placed<WlSurface>],
    damage: &[Rect],
    hints: &mut Vec<MotionHint>,
) {
    let screen_rect = Rectangle::new((0, 0).into(), SIZE.into());
    for (surface, place) in after {
        if hints.len() >= MAX_MOTION_HINTS {
            break;
        }
        // Only stationary surfaces (moved surfaces already got window-move hints).
        if !before.iter().any(|(s, old)| s == surface && old == place) {
            continue;
        }
        let Some(visible) = place.intersection(screen_rect) else {
            continue;
        };
        let mut damaged: Option<Rectangle<i32, Logical>> = None;
        for d in damage {
            let dr = Rectangle::new((d.x, d.y).into(), (d.width, d.height).into());
            if let Some(hit) = visible.intersection(dr) {
                damaged = Some(match damaged {
                    Some(cur) => cur.merge(hit),
                    None => hit,
                });
            }
        }
        let Some(area) = damaged else {
            continue;
        };
        if area.size.w < MIN_SCROLL_SPAN || area.size.h < MIN_SCROLL_SPAN {
            continue;
        }
        let found = with_surface_image(surface, |new_img| {
            if new_img.width <= 0
                || new_img.height <= 0
                || new_img.stride < new_img.width.saturating_mul(4)
            {
                return None;
            }
            detect_scroll_hint(
                prev_screen,
                screen_stride,
                new_img,
                (place.loc.x, place.loc.y),
                rect(area),
            )
        })
        .flatten();
        if let Some(hint) = found {
            hints.push(hint);
        }
    }
}

/// Bounded scanline probe (up to `2 * MAX_SCROLL_SHIFT` shifts per axis across
/// 3 contrasting scanlines) detecting an integer vertical or horizontal scroll
/// shift between `prev_screen` (`SIZE` xrgb8888) and a stationary surface's new
/// buffer `new_img` placed at `origin`, inside on-screen `area`.
fn detect_scroll_hint(
    prev_screen: &[u8],
    screen_stride: i32,
    new_img: &Image<'_>,
    origin: (i32, i32),
    area: Rect,
) -> Option<MotionHint> {
    if screen_stride < SIZE.0 * 4 || area.width < MIN_SCROLL_SPAN || area.height < MIN_SCROLL_SPAN {
        return None;
    }
    let rx = area.x.clamp(0, SIZE.0);
    let ry = area.y.clamp(0, SIZE.1);
    let rw = area.x.saturating_add(area.width).clamp(rx, SIZE.0) - rx;
    let rh = area.y.saturating_add(area.height).clamp(ry, SIZE.1) - ry;
    if rw < MIN_SCROLL_SPAN || rh < MIN_SCROLL_SPAN {
        return None;
    }
    let s_stride = screen_stride as usize;
    let n_stride = usize::try_from(new_img.stride).ok()?;

    let prev_px = |sx: i32, sy: i32| -> Option<u32> {
        if sx < 0 || sy < 0 || sx >= SIZE.0 || sy >= SIZE.1 {
            return None;
        }
        let off = sy as usize * s_stride + sx as usize * 4;
        let bytes: [u8; 4] = prev_screen.get(off..off + 4)?.try_into().ok()?;
        Some(u32::from_le_bytes(bytes) & 0x00ff_ffff)
    };
    let new_px = |sx: i32, sy: i32| -> Option<u32> {
        let bx = sx - origin.0;
        let by = sy - origin.1;
        if bx < 0 || by < 0 || bx >= new_img.width || by >= new_img.height {
            return None;
        }
        let off = by as usize * n_stride + bx as usize * 4;
        let bytes: [u8; 4] = new_img.pixels.get(off..off + 4)?.try_into().ok()?;
        Some(u32::from_le_bytes(bytes) & 0x00ff_ffff)
    };

    // Probe vertical scroll first (terminals, browsers, editors), then horizontal.
    if let Some(dy) = probe_scroll_axis(
        (ry, rh),
        (rx, rw),
        |main, cross| new_px(cross, main),
        |main, cross| prev_px(cross, main),
    ) {
        return validate_motion_hint(MotionHint {
            x: rx as u32,
            y: ry as u32,
            width: rw as u32,
            height: rh as u32,
            dx: 0,
            dy,
        });
    }
    if let Some(dx) = probe_scroll_axis((rx, rw), (ry, rh), new_px, prev_px) {
        return validate_motion_hint(MotionHint {
            x: rx as u32,
            y: ry as u32,
            width: rw as u32,
            height: rh as u32,
            dx,
            dy: 0,
        });
    }
    None
}

/// Probes one axis (`main_start..main_start + main_len`) for an integer scroll
/// shift `delta` (`new(m, c) == prev(m - delta, c)`), verifying both overall
/// and non-background pixel agreement across multiple contrasting scanlines.
fn probe_scroll_axis(
    (main_start, main_len): (i32, i32),
    (cross_start, cross_len): (i32, i32),
    new_at: impl Fn(i32, i32) -> Option<u32>,
    prev_at: impl Fn(i32, i32) -> Option<u32>,
) -> Option<i32> {
    const PROBES: usize = 32;
    let cross_coords: [i32; PROBES] = std::array::from_fn(|i| {
        cross_start + cross_len / 8 + ((cross_len * 3 / 4) * i as i32) / (PROBES as i32 - 1)
    });

    // Collect up to 3 contrasting (non-uniform) scanlines near the middle.
    let mut lines: [(i32, [u32; PROBES], u32, usize); 3] = [(0, [0; PROBES], 0, 0); 3];
    let mut line_count = 0usize;
    let mid = main_start + main_len / 2;
    for step in 0..24i32 {
        if line_count == lines.len() {
            break;
        }
        let m = if step % 2 == 0 {
            mid + (step / 2) * 7
        } else {
            mid - ((step + 1) / 2) * 7
        };
        if m < main_start + 8 || m >= main_start + main_len - 8 {
            continue;
        }
        let mut samples = [0u32; PROBES];
        let mut ok = true;
        for (i, &c) in cross_coords.iter().enumerate() {
            match new_at(m, c) {
                Some(p) => samples[i] = p,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        // Estimate the dominant (background) pixel on this line and require at least
        // 2 non-background pixels so sparse text lines still have real ink anchors.
        let bg = dominant_color(&samples);
        let Some(anchor_idx) = samples.iter().position(|&p| p != bg) else {
            continue;
        };
        if samples.iter().filter(|&&p| p != bg).count() < 2 {
            continue;
        }
        lines[line_count] = (m, samples, bg, anchor_idx);
        line_count += 1;
    }
    if line_count == 0 {
        return None;
    }

    let (m0, ref row0, bg0, anchor0) = lines[0];
    let anchor_cross = cross_coords[anchor0];
    let anchor_val = row0[anchor0];
    let max_shift = (main_len / 2).min(MAX_SCROLL_SHIFT);

    let mut best: Option<(usize, i32)> = None;
    for mag in 1..=max_shift {
        for delta in [-mag, mag] {
            let ref_m0 = m0 - delta;
            if ref_m0 < main_start || ref_m0 >= main_start + main_len {
                continue;
            }
            if prev_at(ref_m0, anchor_cross) != Some(anchor_val) {
                continue;
            }
            let Some(mut score) = line_match_score(ref_m0, &cross_coords, row0, bg0, &prev_at)
            else {
                continue;
            };
            // Verify every additional contrasting scanline that stays in bounds.
            let mut verified = 0usize;
            let mut total_probes = PROBES;
            let mut ok = true;
            for &(mi, ref row_i, bg_i, _) in &lines[1..line_count] {
                let ref_mi = mi - delta;
                if ref_mi < main_start || ref_mi >= main_start + main_len {
                    continue;
                }
                if let Some(s) = line_match_score(ref_mi, &cross_coords, row_i, bg_i, &prev_at) {
                    score += s;
                    total_probes += PROBES;
                    verified += 1;
                } else {
                    ok = false;
                    break;
                }
            }
            if ok && (verified > 0 || line_count == 1) {
                if score == total_probes {
                    return Some(delta);
                }
                if best.is_none_or(|(best_score, _)| score > best_score) {
                    best = Some((score, delta));
                }
            }
        }
    }
    best.map(|(_, delta)| delta)
}

/// Returns the most frequent color in `samples` (Boyer-Moore majority vote),
/// used to separate background from foreground ink pixels.
fn dominant_color(samples: &[u32]) -> u32 {
    let mut cand = samples[0];
    let mut count = 0usize;
    for &p in samples {
        if count == 0 {
            cand = p;
            count = 1;
        } else if p == cand {
            count += 1;
        } else {
            count -= 1;
        }
    }
    cand
}

/// Returns total matched samples if `samples` match `prev_at(ref_main, c)` on
/// at least 90% of all probes AND at least 75% of foreground (non-`bg`) probes.
fn line_match_score(
    ref_main: i32,
    cross_coords: &[i32],
    samples: &[u32],
    bg: u32,
    prev_at: &impl Fn(i32, i32) -> Option<u32>,
) -> Option<usize> {
    let mut matched = 0usize;
    let mut fg_total = 0usize;
    let mut fg_matched = 0usize;
    for (&c, &want) in cross_coords.iter().zip(samples) {
        let hit = prev_at(ref_main, c) == Some(want);
        if hit {
            matched += 1;
        }
        if want != bg {
            fg_total += 1;
            if hit {
                fg_matched += 1;
            }
        }
    }
    (matched * 10 >= samples.len() * 9 && fg_total > 0 && fg_matched * 4 >= fg_total * 3)
        .then_some(matched)
}

/// Runs `f` with `surface`'s shared-memory image if it has an `Argb8888` or
/// `Xrgb8888` buffer attached.
fn with_surface_image<R>(surface: &WlSurface, f: impl FnOnce(&Image) -> R) -> Option<R> {
    with_renderer_surface_state(surface, |state| {
        let buffer = state.buffer()?;
        shm::with_buffer_contents(buffer, |pool, len, data| {
            let format = match data.format {
                wl_shm::Format::Argb8888 => Format::Argb8888,
                wl_shm::Format::Xrgb8888 => Format::Xrgb8888,
                _ => return None,
            };
            // SAFETY: Smithay maps the pool for `len` bytes, and keeps it
            // mapped while this runs. The client can write to it meanwhile,
            // which changes only the pixels read.
            let pool = unsafe { slice::from_raw_parts(pool, len) };
            let pixels = usize::try_from(data.offset)
                .ok()
                .and_then(|offset| pool.get(offset..))
                .unwrap_or_default();
            let image = Image {
                pixels,
                width: data.width,
                height: data.height,
                stride: data.stride,
                format,
            };
            Some(f(&image))
        })
        .ok()
        .flatten()
    })
    .flatten()
}

/// Draws `surface`'s shared-memory buffer, if it has one, with its top
/// left corner at `origin`, inside `clip` only.
fn draw_surface(canvas: &mut Canvas, surface: &WlSurface, origin: Point<i32, Logical>, clip: Rect) {
    with_surface_image(surface, |image| {
        blit::blit(canvas, image, (origin.x, origin.y), clip);
    });
}

fn rect<Kind>(rectangle: Rectangle<i32, Kind>) -> Rect {
    Rect {
        x: rectangle.loc.x,
        y: rectangle.loc.y,
        width: rectangle.size.w,
        height: rectangle.size.h,
    }
}

/// A window's size, as its client's geometry gives it, which leaves out the
/// shadows a client draws around it, with no side longer than the screen's.
fn size(window: &Window) -> (i32, i32) {
    let size = window.geometry().size;
    (size.w.min(SIZE.0), size.h.min(SIZE.1))
}

/// The title and the app ID that `window` set, each `None` until it sets
/// one, and neither with a NUL. An X11 window's class stands for its app ID.
fn names(window: &Window) -> (Option<String>, Option<String>) {
    if let Some(x11) = window.x11_surface() {
        return (Some(before_nul(x11.title())), Some(before_nul(x11.class())));
    }
    let Some(toplevel) = window.toplevel() else {
        return (None, None);
    };
    compositor::with_states(toplevel.wl_surface(), |states| {
        let data = states.data_map.get::<XdgToplevelSurfaceData>()?;
        let data = data.lock().ok()?;
        Some((data.title.clone(), data.app_id.clone()))
    })
    .unwrap_or_default()
}

/// What `then` makes of Smithay's data for the popup that `surface` is, or
/// `None` when it isn't one.
fn popup_data<T>(
    surface: &WlSurface,
    then: impl FnOnce(&mut XdgPopupSurfaceRoleAttributes) -> T,
) -> Option<T> {
    compositor::with_states(surface, |states| {
        let data = states.data_map.get::<XdgPopupSurfaceData>()?;
        Some(then(&mut *data.lock().ok()?))
    })
}

/// `text` up to its first NUL. An X11 app can end its title with one, and
/// can put more strings after its class, each after a NUL.
fn before_nul(mut text: String) -> String {
    text.truncate(text.find('\0').unwrap_or(text.len()));
    text
}

/// `text`, or nothing, cut to at most [`MAX_TEXT`] bytes, as the init
/// takes it.
fn bounded(text: Option<String>) -> String {
    let mut text = text.unwrap_or_default();
    text.truncate(text.floor_char_boundary(MAX_TEXT));
    text
}

/// The time now, in milliseconds, as evdev has it, whose clock is the
/// system's.
fn event_time() -> u32 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_millis() as u32
}

/// The size of the surface's buffer, or `None` while it has none.
fn buffer_size(surface: &WlSurface) -> Option<(i32, i32)> {
    let size = with_renderer_surface_state(surface, |state| buffer_dimensions(state.buffer()?))??;
    Some((size.w, size.h))
}

/// The rectangles of `surface` that its client said this commit changed,
/// without those that have no area, whose sides a client can make 0 or less.
/// A commit that attaches a buffer has all that the client reported since
/// the last that did, because the new buffer is what shows those changes.
/// The screen's scale is 1, and buffers aren't transformed, so the
/// buffer's coordinates are the surface's.
fn reported_damage(surface: &WlSurface) -> Vec<Rectangle<i32, Logical>> {
    compositor::with_states(surface, |states| {
        let mut attributes = states.cached_state.get::<SurfaceAttributes>();
        let SurfaceAttributes { buffer, damage, .. } = attributes.current();
        let attaches = matches!(buffer, Some(BufferAssignment::NewBuffer(_)));
        let reported = (states.data_map).get_or_insert(|| Reported(Cell::new(0)));
        // Smithay lets go of them all once it takes a new buffer.
        let old = (reported.0).replace(if attaches { 0 } else { damage.len() });
        (damage.iter().skip(if attaches { 0 } else { old }))
            .map(|damage| match damage {
                Damage::Surface(area) => *area,
                Damage::Buffer(Rectangle { loc, size }) => {
                    Rectangle::new((loc.x, loc.y).into(), (size.w, size.h).into())
                }
            })
            .filter(|area| area.size.w > 0 && area.size.h > 0)
            .collect()
    })
}

#[derive(Default)]
struct ClientState {
    compositor: CompositorClientState,
}

impl ClientData for ClientState {}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(xwayland) = client.get_data::<XWaylandClientData>() {
            return &xwayland.compositor_state;
        }
        match client.get_data::<ClientState>() {
            Some(state) => &state.compositor,
            None => unreachable!("every client but XWayland is inserted with a ClientState"),
        }
    }

    fn commit(&mut self, surface: &WlSurface) {
        // The buffer handler takes the damage, so it's read first.
        let reported = reported_damage(surface);
        on_commit_buffer_handler::<Self>(surface);
        self.popups.commit(surface);
        // A popup learns its place when it first commits, as a window
        // learns its size.
        if let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface)
            && !popup.is_initial_configure_sent()
        {
            let positioner = popup.with_pending_state(|state| state.positioner);
            self.position(&popup, positioner);
            // A popup's first configure is never refused.
            let _ = popup.send_configure();
        }
        let Some(window) = self.window_with(surface) else {
            return;
        };
        window.on_commit();
        if let Some(toplevel) = window.toplevel() {
            if !toplevel.is_initial_configure_sent() {
                toplevel.send_configure();
            } else {
                // A window keeps the size it asks for, but no side longer
                // than the screen's. Its geometry leaves out the shadows a
                // client draws around it. A side no longer than the
                // screen's keeps the size it was last configured to, where
                // 0 leaves it to the client, so a window limited on one side
                // stays limited there as it grows on the other.
                let size = window.geometry().size;
                if size.w > SIZE.0 || size.h > SIZE.1 {
                    toplevel.with_pending_state(|state| {
                        let had = state.size.unwrap_or_default();
                        let side =
                            |side: i32, screen: i32, had| if side > screen { screen } else { had };
                        let limit = (side(size.w, SIZE.0, had.w), side(size.h, SIZE.1, had.h));
                        state.size = Some(limit.into());
                    });
                    toplevel.send_pending_configure();
                }
            }
        }
        // The next draw sees where the surface is, and where each of the
        // window's surfaces moved.
        (self.damage).extend(reported.into_iter().map(|area| (surface.clone(), area)));
        self.place(&window);
        self.refit(&window);
        self.show(&window);
        self.committed = true;
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _: &WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        // A new window opens at the screen's top left corner, and learns the
        // largest size it can have.
        surface.with_pending_state(|state| state.bounds = Some(SIZE.into()));
        self.add(Window::new_wayland_window(surface));
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let window = self
            .space
            .elements()
            .find(|window| window.toplevel() == Some(&surface))
            .cloned();
        if let Some(window) = window {
            self.unmap(&window);
        }
    }

    /// A popup learns its place when it first commits.
    fn new_popup(&mut self, popup: PopupSurface, _: PositionerState) {
        // Popups that name each other in a circle name no window, and Smithay
        // would follow them forever. Only a new popup can close a circle, so
        // that one gets no parent.
        let mut parents = iter::successors(popup.get_parent_surface(), |parent| {
            popup_data(parent, |data| data.parent.clone()).flatten()
        });
        if parents.any(|parent| parent == *popup.wl_surface()) {
            popup_data(popup.wl_surface(), |data| data.parent = None);
        }
        // A popup with no parent, or whose parent has gone, which is an error,
        // shows nowhere.
        let _ = self.popups.track_popup(PopupKind::Xdg(popup));
    }

    /// The popup's window is raised, and the popup gets the keyboard, and its
    /// app keeps the pointer, until it closes. A popup of a menu that was
    /// dismissed before its app heard is dismissed too, and so is one that
    /// asks while a button is held that wasn't pressed on its app.
    fn grab(&mut self, popup: PopupSurface, _: WlSeat, serial: Serial) {
        let orphan = popup.get_parent_surface().is_none_or(|parent| {
            compositor::get_role(&parent) == Some(XDG_POPUP_ROLE)
                && self.popups.find_popup(&parent).is_none()
        });
        let busy = !self.held.is_empty() && !is_on_app(self.under.as_ref(), popup.wl_surface());
        let window = (self.window_with(popup.wl_surface())).filter(|_| !orphan && !busy);
        let popup = PopupKind::Xdg(popup);
        let Some(window) = window else {
            // An error means that its window has gone, and it shows nowhere.
            let _ = find_popup_root_surface(&popup)
                .and_then(|root| PopupManager::dismiss_popup(&root, &popup));
            return;
        };
        self.focus_window(&window);
        let root = Focus::Window(window.clone());
        // Smithay has told the app of an error.
        let Ok(menus) = (self.popups).grab_popup(root, popup, &self.seat, serial) else {
            return;
        };
        let topmost = menus.current_grab();
        let (keyboard, pointer) = (self.keyboard.clone(), self.pointer.clone());
        // The grabs of the first menu hold for each that opens from it.
        if self.grabbed.is_none() {
            keyboard.set_grab(self, PopupKeyboardGrab::new(&menus), serial);
            let grab = PopupPointerGrab::new(&menus);
            pointer.set_grab(self, grab, serial, pointer::Focus::Keep);
            self.grabbed = Some((window, menus));
        }
        keyboard.set_focus(self, topmost, serial);
    }

    fn reposition_request(&mut self, popup: PopupSurface, positioner: PositionerState, token: u32) {
        self.position(&popup, positioner);
        popup.send_repositioned(token);
    }

    /// The next draw sees where the popup was.
    fn popup_destroyed(&mut self, _: PopupSurface) {
        self.popups.cleanup();
        self.menus_closed();
    }
}

/// What has the keyboard: a window, Wayland or X11, or an open menu of a
/// Wayland window. Smithay gives an X11 window X's input focus as its
/// surface takes the keyboard, as the window's hints allow, so X sends it
/// the keys wherever the pointer is.
#[derive(Clone, Debug, PartialEq)]
enum Focus {
    Window(Window),
    Menu(Box<PopupKind>),
}

impl Focus {
    /// The surface of a Wayland window or a menu, or else the X11 window.
    fn target(&self) -> Result<&WlSurface, &X11Surface> {
        match self {
            Self::Window(window) => match window.underlying_surface() {
                WindowSurface::Wayland(toplevel) => Ok(toplevel.wl_surface()),
                WindowSurface::X11(x11) => Err(x11),
            },
            Self::Menu(popup) => Ok(popup.wl_surface()),
        }
    }
}

impl IsAlive for Focus {
    fn alive(&self) -> bool {
        match self {
            Self::Window(window) => window.alive(),
            Self::Menu(popup) => popup.alive(),
        }
    }
}

impl WaylandFocus for Focus {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            Self::Window(window) => window.wl_surface(),
            Self::Menu(popup) => Some(Cow::Borrowed(popup.wl_surface())),
        }
    }
}

impl From<PopupKind> for Focus {
    fn from(popup: PopupKind) -> Self {
        Self::Menu(Box::new(popup))
    }
}

/// Smithay turns the window of a menu into what the pointer is on.
impl From<Focus> for WlSurface {
    fn from(focus: Focus) -> Self {
        match focus.target() {
            Ok(surface) => surface.clone(),
            Err(_) => unreachable!("only a Wayland window has menus that grab"),
        }
    }
}

impl KeyboardTarget<State> for Focus {
    fn enter(
        &self,
        seat: &Seat<State>,
        state: &mut State,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        match self.target() {
            Ok(surface) => {
                KeyboardTarget::enter(surface, seat, state, keys, serial);
                state.text_inputs.enter(surface);
            }
            Err(x11) => KeyboardTarget::enter(x11, seat, state, keys, serial),
        }
    }

    fn leave(&self, seat: &Seat<State>, state: &mut State, serial: Serial) {
        match self.target() {
            Ok(surface) => {
                KeyboardTarget::leave(surface, seat, state, serial);
                state.text_inputs.leave(surface);
            }
            Err(x11) => KeyboardTarget::leave(x11, seat, state, serial),
        }
    }

    fn key(
        &self,
        seat: &Seat<State>,
        state: &mut State,
        key: KeysymHandle<'_>,
        pressed: KeyState,
        serial: Serial,
        time: u32,
    ) {
        match self.target() {
            Ok(surface) => {
                KeyboardTarget::key(surface, seat, state, key, pressed, serial, time);
            }
            Err(x11) => {
                KeyboardTarget::key(x11, seat, state, key, pressed, serial, time);
            }
        }
    }

    fn modifiers(
        &self,
        seat: &Seat<State>,
        state: &mut State,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        match self.target() {
            Ok(surface) => {
                KeyboardTarget::modifiers(surface, seat, state, modifiers, serial);
            }
            Err(x11) => KeyboardTarget::modifiers(x11, seat, state, modifiers, serial),
        }
    }
}

impl SeatHandler for State {
    type KeyboardFocus = Focus;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
}

impl OutputHandler for State {}

impl XWaylandShellHandler for State {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell
    }

    /// XWayland may commit the surface's buffer before it says which X11
    /// window the surface is, so the window may show now, and wait to be
    /// told it can draw again, as for a commit.
    fn surface_associated(&mut self, _: XwmId, _: WlSurface, x11: X11Surface) {
        if let Some(window) = self.x11_window(&x11) {
            self.show(&window);
            self.committed = true;
        }
    }
}

/// X11 windows open as Wayland windows do: at the screen's top left corner,
/// at the size they ask for, with no side longer than the screen's. The
/// compositor keeps where each is, as it does a Wayland window's, so a
/// request to move one is refused.
impl XwmHandler for State {
    fn xwm_state(&mut self, _: XwmId) -> &mut X11Wm {
        (self.xwm.as_mut()).expect("only a running window manager sends events")
    }

    fn new_window(&mut self, _: XwmId, _: X11Surface) {}

    fn new_override_redirect_window(&mut self, _: XwmId, _: X11Surface) {}

    fn map_window_request(&mut self, _: XwmId, x11: X11Surface) {
        let size = x11.geometry().size;
        let size = (size.w.min(SIZE.0), size.h.min(SIZE.1));
        // An error means XWayland has gone, and the window with it.
        if x11.set_mapped(true).is_err()
            || (x11.configure(Rectangle::new((0, 0).into(), size.into()))).is_err()
        {
            return;
        }
        self.add(Window::new_x11_window(x11));
    }

    /// An X11 app's menu or tooltip shows where X put it, with no ID. Its
    /// z-index keeps it over the windows in the space, which sorts them by
    /// it, so raising its window doesn't cover it.
    fn mapped_override_redirect_window(&mut self, _: XwmId, x11: X11Surface) {
        let at = x11.geometry().loc;
        let window = Window::new_x11_window(x11);
        window.override_z_index(RenderZindex::Overlay.into());
        self.place_menu(window, at);
    }

    fn unmapped_window(&mut self, _: XwmId, x11: X11Surface) {
        if !x11.is_override_redirect() {
            // It loses the keyboard, and X keeps its state for when its app
            // maps it again.
            let _ = x11.set_activated(false);
            let _ = x11.set_mapped(false);
        }
        self.unmap_x11(&x11);
    }

    fn destroyed_window(&mut self, _: XwmId, x11: X11Surface) {
        self.unmap_x11(&x11);
    }

    fn configure_request(
        &mut self,
        _: XwmId,
        x11: X11Surface,
        _: Option<i32>,
        _: Option<i32>,
        width: Option<u32>,
        height: Option<u32>,
        _: Option<Reorder>,
    ) {
        let mut size = x11.geometry().size;
        let side = |asked: Option<u32>, had: i32, screen: i32| {
            asked.map_or(had, |asked| {
                i32::try_from(asked).unwrap_or(screen).min(screen)
            })
        };
        size.w = side(width, size.w, SIZE.0);
        size.h = side(height, size.h, SIZE.1);
        // An error means XWayland has gone, and the window with it.
        let _ = self.resize_x11(&x11, size);
    }

    /// X moved, resized, or restacked an X11 app's menu or tooltip, as its
    /// app asked. One that hasn't mapped shows where X has it as it maps.
    fn configure_notify(
        &mut self,
        _: XwmId,
        x11: X11Surface,
        place: Rectangle<i32, Logical>,
        _: Option<X11Window>,
    ) {
        if x11.is_override_redirect()
            && let Some(menu) = self.x11_window(&x11)
        {
            self.place_menu(menu, place.loc);
        }
    }

    fn resize_request(&mut self, _: XwmId, _: X11Surface, _: u32, _: ResizeEdge) {}

    fn move_request(&mut self, _: XwmId, _: X11Surface, _: u32) {}

    /// XWayland has ended, and its windows with it.
    fn disconnected(&mut self, _: XwmId) {
        self.redirect = None;
        self.end_xwayland();
        let x11: Vec<Window> = (self.space.elements())
            .filter(|window| window.is_x11())
            .cloned()
            .collect();
        for window in &x11 {
            self.space.unmap_elem(window);
        }
        // Only now, so that none of them passes the keyboard to another.
        for window in &x11 {
            self.pass_keyboard(window);
        }
    }
}

delegate_compositor!(State);
delegate_output!(State);
delegate_seat!(State);
delegate_shm!(State);
delegate_xdg_shell!(State);
delegate_xwayland_shell!(State);

#[cfg(test)]
mod tests {
    use super::*;
    use desktop::screen::QUIET;

    // XWayland writes its display number and the newline after it apart,
    // so a pipe it has written only part to hasn't hung up.
    #[test]
    fn a_pipe_hangs_up_once_its_writer_has_gone_and_nothing_is_left_in_it() {
        use std::io::{Read, Write};
        let (mut reader, mut writer) = io::pipe().unwrap();
        assert!(!hung_up(reader.as_fd()));
        writer.write_all(b"0").unwrap();
        let mut number = [0];
        reader.read_exact(&mut number).unwrap();
        assert!(!hung_up(reader.as_fd()));
        writer.write_all(b"\n").unwrap();
        drop(writer);
        assert!(!hung_up(reader.as_fd()));
        reader.read_exact(&mut number).unwrap();
        // A process that another test spawns holds a copy of the writer
        // until it runs its program, so the test reads to the end, which
        // comes once that copy has gone too.
        assert_eq!(reader.read(&mut number).unwrap(), 0);
        assert!(hung_up(reader.as_fd()));
    }

    #[test]
    fn the_caps_lock_led_is_the_keymap_s_whatever_the_kernel_or_a_text_does() {
        use std::io::{Read, Write};
        const KEY_CAPSLOCK: u16 = 58;
        let display = Display::new().unwrap();
        let mut state = State::new(&display, Showing::headless(), Arc::default(), None).unwrap();
        // The other end stands in for the keyboard and the kernel.
        let (device, mut keyboard) = UnixStream::pair().unwrap();
        for end in [&device, &keyboard] {
            end.set_nonblocking(true).unwrap();
        }
        state.inputs.push(File::from(OwnedFd::from(device)));
        let report = (EV_SYN, SYN_REPORT, 0);
        let press = [
            (EV_KEY, KEY_CAPSLOCK, 1),
            report,
            (EV_KEY, KEY_CAPSLOCK, 0),
            report,
        ];
        let led = |on| [(EV_LED, LED_CAPSL, on), report];
        // What the compositor writes once it has read `events`.
        let mut answer = |state: &mut State, events: &[(u16, u16, i32)]| {
            for (kind, code, value) in events {
                let event = input::to_bytes(*kind, *code, *value);
                keyboard.write_all(&event).unwrap();
            }
            state.catch_up();
            let mut written = [0; input::EVENT * 4];
            let len = match keyboard.read(&mut written) {
                Ok(len) => len,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => 0,
                Err(error) => panic!("{error}"),
            };
            input::Event::parse(&written[..len])
                .map(|event| (event.kind, event.code, event.value))
                .collect::<Vec<_>>()
        };

        assert_eq!(answer(&mut state, &[]), led(0), "as it starts");
        assert_eq!(answer(&mut state, &press), led(1));
        assert_eq!(answer(&mut state, &led(1)), [], "the kernel's echo");
        assert_eq!(answer(&mut state, &led(0)), led(1), "the kernel's count");
        // Caps Lock is off in a text's own keymap, and on again after it.
        for part in typing::parts("é") {
            state.type_part(&part).unwrap();
        }
        assert!(!state.keyboard.modifier_state().caps_lock);
        assert_eq!(answer(&mut state, &[]), [], "after a text");
        assert_eq!(answer(&mut state, &press), led(0));
    }

    // spec(OS): **Settled results.** An action returns once the screen has stopped changing, which is when the compositor has drawn nothing new for 250 milliseconds.
    #[test]
    fn a_wait_hears_of_each_draw_though_it_looks_only_after_both() {
        let drawn = Drawn::default();
        let change = Instant::now();
        let wait = drawn.start(change);
        // Two draws, never a quiet time apart, come before the wait looks.
        // The second comes more than a quiet time after the change, so a
        // wait that heard only it would think the screen had settled.
        let (first, second) = (change + QUIET * 2 / 3, change + QUIET * 4 / 3);
        drawn.drew_at(first);
        drawn.drew_at(second);
        let waits = drawn.waits.lock().unwrap();
        assert_eq!(
            Drawn::at(&waits, wait, second),
            Settle::Until(second + QUIET)
        );
        assert_eq!(Drawn::at(&waits, wait, second + QUIET), Settle::Settled);
    }

    // spec(OS): An X11 window's app ID is its class, and its title and class each end before their first NUL.
    #[test]
    fn a_window_whose_x11_texts_hold_a_nul_reaches_the_init() {
        let listed = |title: &str, class: &str| {
            let [title, app_id] =
                [title, class].map(|text| bounded(Some(before_nul(text.to_owned()))));
            let window = FromCompositor::Window(Listed {
                id: 1,
                title,
                app_id,
                x: 0,
                y: 0,
                width: 300,
                height: 200,
                focused: true,
            });
            let mut frame = Vec::new();
            window.write(&mut frame).unwrap();
            match FromCompositor::read(&mut &frame[..]).unwrap() {
                Some(FromCompositor::Window(read)) => (read.title, read.app_id),
                other => panic!("{other:?}"),
            }
        };
        let texts = |title: &str, app_id: &str| (title.to_owned(), app_id.to_owned());
        assert_eq!(listed("Term\0", "XTerm\0more"), texts("Term", "XTerm"));
        assert_eq!(listed("\0Term", "XTerm"), texts("", "XTerm"));
    }

    // spec(OS): `ui_tree` returns a JSON object for the window's element, whose fields are `id`, `role`, `name`, `actions`, and `children`, which holds an object of the same kind for each element under it.
    #[test]
    fn a_tree_is_json_with_each_place_on_the_screen() {
        let element = |id: &str, place: Option<(i32, i32)>, children| Element {
            id: id.to_owned(),
            role: "push button".to_owned(),
            name: "Say \"hi\"".to_owned(),
            position: place,
            size: place.map(|_| (80, 30)),
            actions: vec!["press".to_owned()],
            children,
            unread: 0,
        };
        let tree = element(
            "/a/1",
            Some((10, 20)),
            vec![element("/a/2", None, Vec::new())],
        );
        assert_eq!(
            tree_json(&tree, (100, -5).into()),
            concat!(
                r#"{"id":"/a/1","role":"push button","name":"Say \"hi\"","#,
                r#""x":110,"y":15,"width":80,"height":30,"actions":["press"],"children":["#,
                r#"{"id":"/a/2","role":"push button","name":"Say \"hi\"","#,
                r#""actions":["press"],"children":[]}]}"#,
            )
        );
    }

    // spec(OS): An element whose `children` leaves out some of the elements under it has `unread` too, the number that it leaves out.
    #[test]
    fn an_element_that_leaves_out_elements_under_it_says_how_many() {
        let element = |id: &str, children, unread| Element {
            id: id.to_owned(),
            role: "panel".to_owned(),
            name: String::new(),
            position: None,
            size: None,
            actions: Vec::new(),
            children,
            unread,
        };
        let tree = element(
            "/a/1",
            vec![
                element("/a/2", Vec::new(), 0),
                element("/a/3", Vec::new(), 3),
            ],
            1,
        );
        assert_eq!(
            tree_json(&tree, (0, 0).into()),
            concat!(
                r#"{"id":"/a/1","role":"panel","name":"","actions":[],"children":["#,
                r#"{"id":"/a/2","role":"panel","name":"","actions":[],"children":[]},"#,
                r#"{"id":"/a/3","role":"panel","name":"","actions":[],"children":[],"unread":3}"#,
                r#"],"unread":1}"#,
            )
        );
    }

    /// A place on the screen, `width` by `height` at `x` and `y`.
    fn place(x: i32, y: i32, width: i32, height: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (width, height).into())
    }

    #[test]
    fn what_moved_is_where_each_surface_that_came_went_moved_or_grew_was_and_is() {
        let before = [
            ('a', place(0, 0, 10, 10)),
            ('b', place(5, 5, 2, 2)),
            ('c', place(20, 0, 4, 4)),
            ('d', place(0, 30, 3, 3)),
        ];
        let after = [
            ('a', place(0, 0, 10, 10)),
            ('b', place(6, 5, 2, 2)),
            ('d', place(0, 30, 3, 4)),
            ('e', place(40, 0, 1, 1)),
            // Another surface where one went.
            ('f', place(20, 0, 4, 4)),
        ];
        // Each with the surfaces that were or are over it.
        let expected = [
            (place(5, 5, 2, 2), &before[2..]),
            (place(20, 0, 4, 4), &before[3..]),
            (place(0, 30, 3, 3), &[]),
            (place(6, 5, 2, 2), &after[2..]),
            (place(0, 30, 3, 4), &after[3..]),
            (place(40, 0, 1, 1), &after[4..]),
            (place(20, 0, 4, 4), &[]),
        ];
        assert_eq!(moved(&before, &after).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn what_moved_is_where_two_surfaces_that_changed_which_is_on_top_overlap() {
        let (a, b, c) = (place(0, 0, 10, 10), place(5, 5, 10, 10), place(8, 0, 4, 4));
        // `a` goes over `b` and `c`, `c` stays over `b`, and `d` over all.
        let before = [('a', a), ('b', b), ('c', c), ('d', a)];
        let after = [('b', b), ('c', c), ('a', a), ('d', a)];
        let expected = [
            (place(5, 5, 5, 5), &after[3..]),
            (place(8, 0, 2, 4), &after[3..]),
        ];
        assert_eq!(moved(&before, &after).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn an_app_is_found_by_its_process_until_it_closes_its_connection() {
        let apps = Apps::default();
        let me = std::process::id();
        assert_eq!(apps.call(me, |_| Ok(())), Err(NO_TREE.to_owned()));
        let (app, served, _) = atspi::tests::serve(&atspi::tests::window());
        apps.add(me, app);
        let tree = apps.call(me, |app| app.window("Demo")).unwrap();
        assert_eq!(tree.name, "Demo");
        // An app's error leaves its connection.
        assert!(apps.call(me, |app| app.window("Other")).is_err());
        assert!(apps.call(me, |app| app.window("Demo")).is_ok());
        zbus::block_on(served.close()).unwrap();
        let closed = apps.call(me, |app| app.window("Demo")).unwrap_err();
        assert_ne!(closed, NO_TREE, "{closed}");
        assert_eq!(apps.call(me, |_| Ok(())), Err(NO_TREE.to_owned()));
    }

    #[test]
    fn an_app_whose_header_does_not_parse_is_dropped() {
        let apps = Apps::default();
        let me = std::process::id();
        apps.add(me, atspi::tests::answering(|_| vec![b'X'; 64]));
        let error = apps.call(me, |app| app.window("")).unwrap_err();
        assert_ne!(error, NO_TREE, "{error}");
        assert_eq!(apps.call(me, |_| Ok(())), Err(NO_TREE.to_owned()));
    }

    #[test]
    fn a_process_that_runs_as_another_user_is_alive() {
        // The test doesn't run as root, so it can't signal init.
        // SAFETY: `geteuid` takes nothing, and can't fail.
        if unsafe { libc::geteuid() } != 0 {
            assert!(alive(1));
        }
        assert!(alive(std::process::id()));
    }

    #[test]
    fn a_new_connection_drops_the_ones_of_processes_that_ended() {
        let apps = Apps::default();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let ended = child.id();
        child.wait().unwrap();
        let (app, _served, _) = atspi::tests::serve(&atspi::tests::window());
        apps.add(ended, app);
        let (app, _again, _) = atspi::tests::serve(&atspi::tests::window());
        apps.add(std::process::id(), app);
        assert_eq!(apps.call(ended, |_| Ok(())), Err(NO_TREE.to_owned()));
    }

    #[test]
    fn a_spare_file_that_did_not_open_again_opens_on_the_next_wake() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::SocketAddr;
        let name = format!("compositor-spare-{}", std::process::id());
        let address = SocketAddr::from_abstract_name(name).unwrap();
        let listener = UnixListener::bind_addr(&address).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut spare = None;
        accept_each(&listener, &mut spare, |_| Ok(()));
        assert!(spare.is_some());
    }

    #[test]
    fn window_move_hints_track_translations_and_ignore_resizes_or_stationary_windows() {
        let before = [
            ('a', place(100, 120, 300, 200)),
            ('b', place(50, 50, 200, 100)),
            ('c', place(400, 300, 150, 150)),
        ];
        let after = [
            // Moved by (+44, -20)
            ('a', place(144, 100, 300, 200)),
            // Stationary
            ('b', place(50, 50, 200, 100)),
            // Resized (ignored)
            ('c', place(400, 300, 180, 150)),
        ];
        assert_eq!(
            window_move_hints(&before, &after),
            vec![MotionHint {
                x: 144,
                y: 100,
                width: 300,
                height: 200,
                dx: 44,
                dy: -20,
            }]
        );
    }

    #[test]
    fn scroll_probe_detects_vertical_and_horizontal_shifts_and_ignores_flat_frames() {
        let stride = SIZE.0 * 4;
        let mut prev = vec![0u8; (SIZE.0 * SIZE.1 * 4) as usize];
        // Draw non-periodic text-like glyph pattern inside `(100..500, 100..400)`.
        for y in 100..400i32 {
            for x in 100..500i32 {
                let mut hash =
                    (x as u32).wrapping_mul(0x9e37_79b1) ^ (y as u32).wrapping_mul(0x85eb_ca77);
                hash ^= hash >> 16;
                hash = hash.wrapping_mul(0x7feb_352d);
                hash ^= hash >> 15;
                let ink = ((hash >> 24) < 64) && ((y % 11) < 6);
                let color: u32 = if ink { 0x00e0_e8f0 } else { 0x0018_1c24 };
                let off = (y * SIZE.0 + x) as usize * 4;
                prev[off..off + 4].copy_from_slice(&color.to_le_bytes());
            }
        }

        // Scroll up by 19 pixels (`dy = -19`).
        let (win_w, win_h) = (400i32, 300i32);
        let mut scrolled_v = vec![0u8; (win_w * win_h * 4) as usize];
        for y in 0..win_h {
            for x in 0..win_w {
                let sy = y + 19;
                let dst = (y * win_w + x) as usize * 4;
                if sy < win_h {
                    let src = ((100 + sy) * SIZE.0 + (100 + x)) as usize * 4;
                    scrolled_v[dst..dst + 4].copy_from_slice(&prev[src..src + 4]);
                } else {
                    scrolled_v[dst..dst + 4].copy_from_slice(&0x0018_1c24_u32.to_le_bytes());
                }
            }
        }
        let img_v = Image {
            pixels: &scrolled_v,
            width: win_w,
            height: win_h,
            stride: win_w * 4,
            format: Format::Xrgb8888,
        };
        let area = Rect {
            x: 100,
            y: 100,
            width: win_w,
            height: win_h,
        };
        assert_eq!(
            detect_scroll_hint(&prev, stride, &img_v, (100, 100), area),
            Some(MotionHint {
                x: 100,
                y: 100,
                width: 400,
                height: 300,
                dx: 0,
                dy: -19,
            })
        );

        // Scroll right by 23 pixels (`dx = +23`).
        let mut scrolled_h = vec![0u8; (win_w * win_h * 4) as usize];
        for y in 0..win_h {
            for x in 0..win_w {
                let sx = x - 23;
                let dst = (y * win_w + x) as usize * 4;
                if sx >= 0 {
                    let src = ((100 + y) * SIZE.0 + (100 + sx)) as usize * 4;
                    scrolled_h[dst..dst + 4].copy_from_slice(&prev[src..src + 4]);
                } else {
                    scrolled_h[dst..dst + 4].copy_from_slice(&0x0018_1c24_u32.to_le_bytes());
                }
            }
        }
        let img_h = Image {
            pixels: &scrolled_h,
            width: win_w,
            height: win_h,
            stride: win_w * 4,
            format: Format::Xrgb8888,
        };
        assert_eq!(
            detect_scroll_hint(&prev, stride, &img_h, (100, 100), area),
            Some(MotionHint {
                x: 100,
                y: 100,
                width: 400,
                height: 300,
                dx: 23,
                dy: 0,
            })
        );

        // Uniform solid surface produces no scroll hint.
        let flat = vec![0x40u8; (win_w * win_h * 4) as usize];
        let img_flat = Image {
            pixels: &flat,
            width: win_w,
            height: win_h,
            stride: win_w * 4,
            format: Format::Xrgb8888,
        };
        assert_eq!(
            detect_scroll_hint(&prev, stride, &img_flat, (100, 100), area),
            None
        );
    }
}
