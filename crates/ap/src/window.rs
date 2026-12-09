//! A native window on the user's Wayland session, which shows a desktop's
//! screen. It speaks Wayland through `wayrs-client`, which is Rust all the
//! way down to the socket, so the static binary needs no libwayland.
//!
//! The screen is the VMM's copy, which a [`Screen`] shares between the
//! process that runs the guest and the one that shows the window: a memory
//! file, sealed so that it can't shrink, and a stream of messages, each of
//! which says which rectangle of the screen a flush changed. The window
//! reads those strictly, as [`Damage`] says, because the guest drew every
//! pixel, and draws the file scaled to its own size. Its pointer, scaled
//! back to the screen, and its keys, as key positions, go to the desktop's
//! keyboard and pointer. The keymap of your keyboard layout, which your
//! session gives the window's keyboard, goes to the desktop too, and so
//! does the layout of it that your session selects, so that those positions
//! type what they type for you. Its title is the caller's alone.
//!
//! The window runs on a thread of its own. It closes when you close it, when
//! [`Window::close`] closes it, or once the VMM's end of the stream hangs
//! up, because the machine ended.
//!
//! Any number of windows can show one screen at once, in this process or in
//! another. [`Screens`] reads the VMM's stream as a window does, and passes
//! what changed on to a stream of each window's own, so a window that reads
//! slowly holds back no other.

use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::{env, mem, ptr, slice};

use guest::protocol::MAX_KEYMAP;
use vmm::gpu::{DAMAGE, HEIGHT, Rect, SHARED_BYTES, WIDTH};
use vmm::input::{
    ABS_X, ABS_Y, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_ABS, EV_KEY, EV_REL, Event as InputEvent,
    KEYS, Kind, REL_HWHEEL, REL_WHEEL,
};
use wayrs_client::protocol::wl_buffer::WlBuffer;
use wayrs_client::protocol::wl_compositor::WlCompositor;
use wayrs_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayrs_client::protocol::wl_pointer::{self, WlPointer};
use wayrs_client::protocol::wl_seat::{self, WlSeat};
use wayrs_client::protocol::wl_shm::{self, WlShm};
use wayrs_client::protocol::wl_shm_pool::WlShmPool;
use wayrs_client::protocol::wl_surface::WlSurface;
use wayrs_client::{ConnectError, Connection, EventCtx, IoMode};
use wayrs_protocols::xdg_shell::xdg_surface::{self, XdgSurface};
use wayrs_protocols::xdg_shell::xdg_toplevel::{self, XdgToplevel};
use wayrs_protocols::xdg_shell::xdg_wm_base::{self, XdgWmBase};

/// The most bytes of damage messages the window reads at once. More waits
/// for the next read, so a flood holds no more of the window's memory.
const DAMAGE_READ: usize = 64 * DAMAGE;
/// How far a scroll that comes without steps, such as a touchpad's, goes
/// for one step of the wheel, in Wayland's units.
const WHEEL_STEP: f64 = 15.0;

/// Whether a window has taken the descriptor that `WAYLAND_SOCKET` numbers.
/// A process has it once, because the window closes it, as libwayland
/// does, and its number can name another file after that. libwayland
/// unsets the variable, but `wayrs-client` leaves it set, and only a
/// process with one thread can unset it soundly.
static TAKEN: AtomicBool = AtomicBool::new(false);

/// The number in `WAYLAND_SOCKET`, as `wayrs-client` reads it. Whenever
/// there is one, a connection takes that descriptor, and looks for no other
/// socket.
fn numbered() -> Option<RawFd> {
    env::var("WAYLAND_SOCKET").ok()?.parse().ok()
}

/// Why a window finds no socket once an earlier one took the descriptor
/// that `WAYLAND_SOCKET` numbers.
fn taken() -> io::Error {
    let why = "an earlier window took the socket that WAYLAND_SOCKET numbers";
    let error = io::Error::new(io::ErrorKind::NotFound, why);
    needs_socket(ConnectError::Io(error))
}

/// Finds the session's Wayland socket, as a window looks for it, and says
/// whether something listens there. The socket is the connected descriptor
/// that `WAYLAND_SOCKET` numbers, which is left open, or else the file that
/// `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY` name, which takes a connection
/// that closes at once. Once a window has taken the descriptor, there is
/// none while the variable is set. With no socket, the error's kind is
/// `NotFound`.
pub fn find_socket() -> io::Result<()> {
    if let Some(fd) = numbered() {
        if TAKEN.load(Ordering::Relaxed) {
            return Err(taken());
        }
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the kernel writes a `stat` to the pointer, and reads only
        // the number, which needn't be open.
        let found = unsafe { libc::fstat(fd, stat.as_mut_ptr()) } == 0
            // SAFETY: `fstat` succeeded, so it wrote the whole `stat`.
            && unsafe { stat.assume_init() }.st_mode & libc::S_IFMT == libc::S_IFSOCK;
        return match found {
            true => Ok(()),
            false => Err(needs_socket(ConnectError::NotEnoughEnvVars)),
        };
    }
    let (Some(directory), Some(display)) = (
        env::var_os("XDG_RUNTIME_DIR"),
        env::var_os("WAYLAND_DISPLAY"),
    ) else {
        return Err(needs_socket(ConnectError::NotEnoughEnvVars));
    };
    let path = PathBuf::from(directory).join(display);
    match UnixStream::connect(path) {
        Ok(_) => Ok(()),
        Err(error) => Err(needs_socket(ConnectError::Io(error))),
    }
}

/// A desktop's screen, as windows show it: the file that holds it, and the
/// window's end of the stream that says what changed. It outlives each
/// window, so the next one shows what the screen holds.
pub struct Screen {
    file: File,
    damage: UnixStream,
}

/// What the VMM gets of a [`Screen`]: the file to write the screen into, as
/// [`vmm::gpu::Shared`] takes it, and its end of the stream.
pub struct Sharing {
    pub file: File,
    pub damage: UnixStream,
}

impl Screen {
    /// A black screen, and what the VMM gets of it.
    pub fn new() -> io::Result<(Screen, Sharing)> {
        let file = memory_file(c"ap-screen", libc::MFD_ALLOW_SEALING, SHARED_BYTES)?;
        // A file that shrank would fault the window that reads past its end.
        let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
        // SAFETY: the call takes plain integers.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let (damage, theirs) = UnixStream::pair()?;
        let sharing = Sharing {
            file: file.try_clone()?,
            damage: theirs,
        };
        Ok((Screen { file, damage }, sharing))
    }
}

/// The file and the window's end of the stream, to send another process.
impl From<Screen> for [OwnedFd; 2] {
    fn from(screen: Screen) -> Self {
        [screen.file.into(), screen.damage.into()]
    }
}

/// The screen another process sent. A window maps the file, so the file
/// must be sealed so that it can't shrink, and hold the whole screen, or
/// reading it could fault.
impl TryFrom<[OwnedFd; 2]> for Screen {
    type Error = io::Error;

    fn try_from([file, damage]: [OwnedFd; 2]) -> io::Result<Self> {
        let file = File::from(file);
        // SAFETY: the call takes plain integers.
        let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
        let sealed = seals >= 0 && seals & libc::F_SEAL_SHRINK != 0;
        if !sealed || file.metadata()?.len() < SHARED_BYTES as u64 {
            return Err(invalid(
                "the screen's file can shrink, or doesn't hold the screen",
            ));
        }
        Ok(Screen {
            file,
            damage: UnixStream::from(damage),
        })
    }
}

/// A desktop's screen, which any number of windows show at once. Each gets
/// a [`Screen`] of its own, whose stream says what changed since it got
/// it. What a window hasn't read yet waits for it, merged into one
/// rectangle, so nothing is held back for it, and it misses nothing.
pub struct Screens {
    file: File,
    /// What each window hasn't heard yet, until the VMM's end of the stream
    /// hangs up, and `None` after.
    windows: Arc<Mutex<Option<Vec<Arc<Changes>>>>>,
}

/// What changed on the screen that one window hasn't heard yet, and
/// whether it hears no more, because its end or the VMM's hung up.
#[derive(Default)]
struct Changes {
    waiting: Mutex<(Option<Rect>, bool)>,
    changed: Condvar,
}

impl Changes {
    fn lock(&self) -> MutexGuard<'_, (Option<Rect>, bool)> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds `rect` to what the window hasn't heard. False once it hears no
    /// more.
    fn add(&self, rect: Rect) -> bool {
        let mut waiting = self.lock();
        if waiting.1 {
            return false;
        }
        waiting.0 = Some(waiting.0.map_or(rect, |waiting| waiting.union(rect)));
        self.changed.notify_all();
        true
    }

    fn end(&self) {
        self.lock().1 = true;
        self.changed.notify_all();
    }

    /// Tells the window on `stream` what changed, as it changes, until it
    /// hears no more.
    fn tell(&self, stream: &UnixStream) {
        loop {
            let rect = {
                let mut waiting = self.lock();
                loop {
                    if let Some(rect) = waiting.0.take() {
                        break rect;
                    }
                    if waiting.1 {
                        return;
                    }
                    waiting = self
                        .changed
                        .wait(waiting)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            if (&*stream).write_all(&damage_message(rect)).is_err() {
                return self.end();
            }
        }
    }
}

impl Screens {
    /// Reads what changed on `screen`, the one that the VMM shares, on a
    /// thread of its own, as a window does, until the VMM's end hangs up,
    /// or until it refuses a change, and tells `refused` why.
    pub fn new(screen: Screen, refused: impl FnOnce(String) + Send + 'static) -> io::Result<Self> {
        let Screen { file, damage } = screen;
        let windows = Arc::new(Mutex::new(Some(Vec::new())));
        let told = Arc::clone(&windows);
        thread::Builder::new()
            .name("ap-screens".to_owned())
            .spawn(move || {
                let bad = pass_on(&damage, &told);
                let windows = told.lock().unwrap_or_else(PoisonError::into_inner).take();
                for window in windows.into_iter().flatten() {
                    window.end();
                }
                if let Some(reason) = bad {
                    refused(reason);
                }
            })?;
        Ok(Self { file, windows })
    }

    /// A screen for one more window. Its stream says what changes from now
    /// on, and ends once the VMM's end hangs up, at once if it has.
    pub fn screen(&self) -> io::Result<Screen> {
        let (damage, theirs) = UnixStream::pair()?;
        let file = self.file.try_clone()?;
        let changes = Arc::new(Changes::default());
        let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(windows) = &mut *windows {
            let telling = Arc::clone(&changes);
            thread::Builder::new()
                .name("ap-screen".to_owned())
                .spawn(move || telling.tell(&theirs))?;
            windows.push(changes);
        }
        Ok(Screen { file, damage })
    }
}

/// The message that says `rect` of the screen changed, as the VMM writes
/// it, and [`Damage`] reads it. The VMM's own is private to `vmm`, which
/// the guest's compositor is built from too, so making it public would
/// change the compositor.
fn damage_message(rect: Rect) -> [u8; DAMAGE] {
    let mut message = [0; DAMAGE];
    for (at, field) in [rect.x, rect.y, rect.width, rect.height]
        .into_iter()
        .enumerate()
    {
        message[at * 4..at * 4 + 4].copy_from_slice(&field.to_le_bytes());
    }
    message
}

/// Reads the stream of what changed on the screen, and adds each change to
/// what each window hasn't heard. Returns once the stream ends, with why a
/// change was refused, if one was.
fn pass_on(damage: &UnixStream, windows: &Mutex<Option<Vec<Arc<Changes>>>>) -> Option<String> {
    let mut reader = Damage::default();
    let mut read = vec![0; DAMAGE_READ];
    loop {
        let len = match (&*damage).read(&mut read) {
            Ok(0) => return None,
            Ok(len) => len,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        match reader.read(&read[..len]) {
            Ok(Some(rect)) => {
                let mut windows = windows.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(windows) = &mut *windows {
                    windows.retain(|window| window.add(rect));
                }
            }
            Ok(None) => {}
            Err(reason) => return Some(reason),
        }
    }
}

/// What a window reaches of the desktop it shows.
pub trait Desktop: Send + 'static {
    /// Starts the desktop, if it isn't running.
    fn open_display(&self);
    /// Sends `events` to the keyboard or the pointer, which reports them as
    /// one.
    fn send(&self, device: Kind, events: &[InputEvent]);
    /// Gives the keyboard your layout's keymap, as XKB text of at most
    /// [`MAX_KEYMAP`] bytes, or its default layout for an empty one. A
    /// keymap starts at its first layout.
    fn keymap(&self, keymap: &[u8]);
    /// Selects the layout at `index`, from 0, of the keymap the keyboard
    /// last got, as your session selected it.
    fn select_layout(&self, index: u32);
    /// Tells you what the window did in place of what you asked, on
    /// standard error.
    fn tell(&self, message: &str) {
        crate::output::eprintln(format_args!("ap: {message}"));
    }
}

/// A new file of `len` zero bytes, in memory, which no program runs.
fn memory_file(name: &CStr, flags: libc::c_uint, len: usize) -> io::Result<File> {
    // SAFETY: the name is a C string that outlives the call, and the call
    // takes only it and plain integers.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new, and nothing else owns it.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.set_len(len as u64)?;
    Ok(file)
}

/// Reads the stream of damage messages, as [`vmm::gpu::DAMAGE`] says they
/// are, in pieces of any size. Each rectangle must have a pixel, and lie
/// inside the screen. It holds at most one message's bytes between reads,
/// and what it read comes back as one rectangle.
#[derive(Default)]
pub struct Damage {
    partial: Vec<u8>,
}

impl Damage {
    /// Reads `bytes`, and returns the smallest rectangle that holds each
    /// rectangle they finish, if they finish any, or why one is refused.
    pub fn read(&mut self, mut bytes: &[u8]) -> Result<Option<Rect>, String> {
        let mut changed: Option<Rect> = None;
        while !bytes.is_empty() {
            let take = (DAMAGE - self.partial.len()).min(bytes.len());
            self.partial.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            let Ok(message) = <[u8; DAMAGE]>::try_from(&self.partial[..]) else {
                continue;
            };
            self.partial.clear();
            let field = |at: usize| u32::from_le_bytes(message[at..at + 4].try_into().unwrap());
            let rect = Rect {
                x: field(0),
                y: field(4),
                width: field(8),
                height: field(12),
            };
            let inside = |start: u32, len: u32, size: u32| {
                len > 0 && start.checked_add(len).is_some_and(|end| end <= size)
            };
            if !inside(rect.x, rect.width, WIDTH) || !inside(rect.y, rect.height, HEIGHT) {
                return Err(format!(
                    "a change of {} by {} at {}, {} isn't on the screen",
                    rect.width, rect.height, rect.x, rect.y
                ));
            }
            changed = Some(changed.map_or(rect, |changed| changed.union(rect)));
        }
        Ok(changed)
    }
}

/// An open window, on a thread of its own.
pub struct Window {
    /// Dropped to close the window.
    stop: UnixStream,
    thread: JoinHandle<io::Result<()>>,
}

impl Window {
    /// Opens a window titled `title` on the session's Wayland socket, which
    /// shows `screen` and sends its pointer and keys to `desktop`. Once the
    /// compositor has shown it, it starts the desktop, and returns.
    ///
    /// The socket is the connected descriptor that `WAYLAND_SOCKET` numbers,
    /// which the process's first window takes and closes, as libwayland
    /// does, or else the file that `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY`
    /// name. A later window finds no socket while the variable is set. With
    /// no socket, the error's kind is `NotFound`.
    ///
    /// A screen shows in one window at a time, which reads what changed
    /// on it, so a second opens once the first has closed.
    pub fn open(title: &str, screen: &Screen, desktop: impl Desktop) -> io::Result<Self> {
        let title = CString::new(title)
            .map_err(|_| invalid("a window's title can't hold a NUL character"))?;
        let pixels = Pixels::map(&screen.file, SHARED_BYTES, libc::PROT_READ)?;
        let damage = screen.damage.try_clone()?;
        let mut shown = Shown::open(&title, pixels)?;
        // A keymap that came while the window opened reaches a desktop
        // that starts now before its first program does.
        shown.state.pass_on(&desktop);
        desktop.open_display();
        let (stop, stopped) = UnixStream::pair()?;
        let thread = thread::Builder::new()
            .name("ap-window".to_owned())
            .spawn(move || shown.run(&damage, &stopped, &desktop))?;
        Ok(Self { stop, thread })
    }

    /// Closes the window, if it is still open, and returns once the
    /// compositor has handled it.
    pub fn close(self) -> io::Result<()> {
        let Self { stop, thread } = self;
        drop(stop);
        joined(thread)
    }

    /// Waits until the window closes, because you closed it, or because the
    /// machine ended, and returns once the compositor has handled it.
    pub fn wait(self) -> io::Result<()> {
        let Self { stop, thread } = self;
        let closed = joined(thread);
        drop(stop);
        closed
    }
}

fn joined(thread: JoinHandle<io::Result<()>>) -> io::Result<()> {
    thread
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("the window's thread panicked")))
}

/// The window, as its thread holds it.
struct Shown {
    connection: Connection<State>,
    shm: WlShm,
    wm_base: XdgWmBase,
    surface: WlSurface,
    xdg_surface: XdgSurface,
    toplevel: XdgToplevel,
    /// The screen, as the VMM last wrote it.
    screen: Pixels,
    buffer: Option<Buffer>,
    state: State,
}

/// What the compositor's events have told the window.
#[derive(Default)]
struct State {
    /// The serial of a configure the window hasn't acknowledged.
    configure: Option<u32>,
    /// The size the last configure asked for, where 0 leaves a side to the
    /// window.
    asked: (i32, i32),
    /// The compositor asked the window to close.
    close: bool,
    /// A frame is drawn that the compositor hasn't shown yet.
    drawing: bool,
    /// The size of the buffer the window shows, which the pointer is
    /// scaled from.
    size: (u32, u32),
    /// How far each scroll has gone past its last whole step, vertical
    /// first.
    wheel: [f64; 2],
    /// Whether each axis's steps came on their own, so the scroll that
    /// comes with them is already passed on.
    stepped: [bool; 2],
    /// The keys and the buttons the desktop has heard pressed and not
    /// released.
    pressed: BTreeSet<u32>,
    buttons: BTreeSet<u16>,
    /// What the pointer and the keys did, for the desktop.
    events: Vec<(Kind, Vec<InputEvent>)>,
    /// The keymap the window's keyboard last got, for the desktop, or why
    /// the desktop doesn't take it.
    keymap: Option<Result<Vec<u8>, String>>,
    /// The layout of the keymap that your session last selected, by its
    /// index from 0, and whether the desktop has yet to hear it. A keymap
    /// starts at its first, for the desktop as for the window.
    layout: (u32, bool),
    /// Whether the seat's pointer and keyboard are bound.
    seated: bool,
}

impl State {
    /// Lets go of each key and button the desktop has heard held, so none
    /// stays down there.
    fn let_go(&mut self) {
        for button in mem::take(&mut self.buttons) {
            let event = InputEvent {
                kind: EV_KEY,
                code: button,
                value: 0,
            };
            self.events.push((Kind::Pointer, vec![event]));
        }
        for key in mem::take(&mut self.pressed) {
            let event = InputEvent {
                kind: EV_KEY,
                code: key as u16,
                value: 0,
            };
            self.events.push((Kind::Keyboard, vec![event]));
        }
    }

    /// Takes the keymap the window's keyboard got, as [`read_keymap`]
    /// read it, for the desktop.
    fn keymap(&mut self, keymap: Result<Vec<u8>, String>) {
        self.keymap = Some(keymap);
        self.layout = (0, false);
    }

    /// Takes the layout of the keymap at `index` that your session
    /// selected, for the desktop, when it is another.
    fn select_layout(&mut self, index: u32) {
        if index != self.layout.0 {
            self.layout = (index, true);
        }
    }

    /// Sends `desktop` your keymap, and the layout of it you selected, and
    /// what the pointer and the keys did.
    fn pass_on(&mut self, desktop: &dyn Desktop) {
        match self.keymap.take() {
            Some(Ok(keymap)) => desktop.keymap(&keymap),
            Some(Err(why)) => {
                desktop.tell(&why);
                desktop.keymap(&[]);
            }
            None => {}
        }
        if mem::take(&mut self.layout.1) {
            desktop.select_layout(self.layout.0);
        }
        for (device, events) in self.events.drain(..) {
            desktop.send(device, &events);
        }
    }
}

impl Shown {
    /// Opens the window, and returns once the compositor has handled its
    /// first buffer.
    fn open(title: &CString, screen: Pixels) -> io::Result<Self> {
        if numbered().is_some() && TAKEN.swap(true, Ordering::Relaxed) {
            return Err(taken());
        }
        let mut connection = Connection::connect().map_err(needs_socket)?;
        connection.blocking_roundtrip()?;
        let compositor: WlCompositor = bind(&mut connection, 4)?;
        let shm: WlShm = bind(&mut connection, 1)?;
        let wm_base = connection
            .bind_singleton_with_cb(1..=6, |ctx: EventCtx<State, XdgWmBase>| {
                if let xdg_wm_base::Event::Ping(serial) = ctx.event {
                    ctx.proxy.pong(ctx.conn, serial);
                }
            })
            .map_err(io::Error::other)?;
        // A session with no seat gets a window that takes no input.
        let _ = connection.bind_singleton_with_cb(1..=5, seat);
        let surface = compositor.create_surface(&mut connection);
        let xdg_surface = wm_base.get_xdg_surface_with_cb(&mut connection, surface, |ctx| {
            if let xdg_surface::Event::Configure(serial) = ctx.event {
                ctx.state.configure = Some(serial);
            }
        });
        let toplevel = xdg_surface.get_toplevel_with_cb(&mut connection, |ctx| match ctx.event {
            xdg_toplevel::Event::Configure(configure) => {
                ctx.state.asked = (configure.width, configure.height);
            }
            xdg_toplevel::Event::Close => ctx.state.close = true,
            _ => {}
        });
        toplevel.set_title(&mut connection, title.clone());
        // A surface gets a buffer only after the compositor's first
        // configure, which answers this commit.
        surface.commit(&mut connection);
        let mut shown = Self {
            connection,
            shm,
            wm_base,
            surface,
            xdg_surface,
            toplevel,
            screen,
            buffer: None,
            state: State::default(),
        };
        while shown.state.configure.is_none() {
            shown.connection.flush(IoMode::Blocking)?;
            shown.connection.recv_events(IoMode::Blocking)?;
            shown.connection.dispatch_events(&mut shown.state);
        }
        shown.configured()?;
        // The compositor handles requests in order, so it has handled the
        // commit when it answers the round trip.
        shown.connection.blocking_roundtrip()?;
        shown.connection.dispatch_events(&mut shown.state);
        Ok(shown)
    }

    /// Shows the screen and passes on the input until the window closes,
    /// and then closes it.
    fn run(
        &mut self,
        damage: &UnixStream,
        stop: &UnixStream,
        desktop: &dyn Desktop,
    ) -> io::Result<()> {
        let mut reader = Damage::default();
        let mut changed: Option<Rect> = None;
        let mut read = vec![0; DAMAGE_READ];
        let result = loop {
            // The connection may hold events it read while it waited for
            // another, and the socket won't wake the poll for those.
            match self.events(desktop) {
                Ok(true) => {}
                Ok(false) => break Ok(()),
                Err(error) => break Err(error),
            }
            if !self.state.drawing
                && let Some(rect) = changed.take()
            {
                self.draw(rect);
            }
            if let Err(error) = self.connection.flush(IoMode::Blocking) {
                break Err(error);
            }
            let mut polled = [pollable(&self.connection), pollable(damage), pollable(stop)];
            // SAFETY: `polled` holds `len` entries, which the kernel writes.
            let ready =
                unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, -1) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break Err(error);
            }
            let [_, damaged, stopped] = polled.map(|polled| polled.revents != 0);
            if stopped {
                break Ok(());
            }
            if damaged {
                match (&*damage).read(&mut read) {
                    // The machine ended.
                    Ok(0) => break Ok(()),
                    Ok(len) => match reader.read(&read[..len]) {
                        Ok(rect) => {
                            changed = match (changed, rect) {
                                (Some(changed), Some(rect)) => Some(changed.union(rect)),
                                (changed, rect) => changed.or(rect),
                            };
                        }
                        Err(reason) => {
                            break Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("the run sent the window a bad change: {reason}"),
                            ));
                        }
                    },
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => break Err(error),
                }
            }
        };
        // A key held as the window closes, such as the one that closed it,
        // isn't released in the window.
        self.state.let_go();
        self.state.pass_on(desktop);
        let closed = self.close();
        result.and(closed)
    }

    /// Reads and handles what the compositor sent, and passes the input on
    /// to `desktop`. False once you close the window.
    fn events(&mut self, desktop: &dyn Desktop) -> io::Result<bool> {
        match self.connection.recv_events(IoMode::NonBlocking) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        self.connection.dispatch_events(&mut self.state);
        self.state.pass_on(desktop);
        if self.state.close {
            return Ok(false);
        }
        if self.state.configure.is_some() {
            self.configured()?;
        }
        Ok(true)
    }

    /// Takes the configure that waits: a buffer of the size it asks for,
    /// or of the screen's, showing all of the screen.
    fn configured(&mut self) -> io::Result<()> {
        let Some(serial) = self.state.configure.take() else {
            return Ok(());
        };
        self.xdg_surface.ack_configure(&mut self.connection, serial);
        let side = |asked: i32, screen: u32| match u32::try_from(asked) {
            Ok(asked) if asked > 0 => asked,
            _ => screen,
        };
        let size = (
            side(self.state.asked.0, WIDTH),
            side(self.state.asked.1, HEIGHT),
        );
        if self
            .buffer
            .as_ref()
            .is_none_or(|buffer| buffer.size != size)
        {
            let buffer = Buffer::new(&mut self.connection, self.shm, size)?;
            if let Some(old) = self.buffer.replace(buffer) {
                old.destroy(&mut self.connection);
            }
            self.state.size = size;
        }
        self.draw(Rect::SCREEN);
        Ok(())
    }

    /// Draws `rect` of the screen into the buffer, scaled, and shows it.
    fn draw(&mut self, rect: Rect) {
        let Some(buffer) = &mut self.buffer else {
            return;
        };
        let (width, height) = buffer.size;
        let drawn = scale(
            self.screen.bytes(),
            buffer.pixels.bytes_mut(),
            width,
            height,
            rect,
        );
        let connection = &mut self.connection;
        self.surface.attach(connection, Some(buffer.buffer), 0, 0);
        let [x, y, w, h] = drawn.map(|side| side as i32);
        self.surface.damage_buffer(connection, x, y, w, h);
        self.surface
            .frame_with_cb(connection, |ctx| ctx.state.drawing = false);
        self.state.drawing = true;
        self.surface.commit(connection);
    }

    /// Closes the window, and returns once the compositor has handled it.
    fn close(&mut self) -> io::Result<()> {
        let connection = &mut self.connection;
        self.toplevel.destroy(connection);
        self.xdg_surface.destroy(connection);
        self.surface.destroy(connection);
        if let Some(buffer) = self.buffer.take() {
            buffer.destroy(connection);
        }
        self.wm_base.destroy(connection);
        connection.blocking_roundtrip()
    }
}

/// Binds the seat's pointer and keyboard, once it says it has them.
fn seat(ctx: EventCtx<State, WlSeat>) {
    let wl_seat::Event::Capabilities(capabilities) = ctx.event else {
        return;
    };
    if ctx.state.seated {
        return;
    }
    ctx.state.seated = true;
    if capabilities.contains(wl_seat::Capability::Pointer) {
        ctx.proxy.get_pointer_with_cb(ctx.conn, pointer);
    }
    if capabilities.contains(wl_seat::Capability::Keyboard) {
        ctx.proxy.get_keyboard_with_cb(ctx.conn, keyboard);
    }
}

/// The screen's pixel under the window's point `(x, y)`, in a window of
/// `size`.
fn on_screen(x: f64, y: f64, size: (u32, u32)) -> (i32, i32) {
    let scaled = |at: f64, window: u32, screen: u32| {
        let at = (at * f64::from(screen) / f64::from(window.max(1))).floor();
        at.clamp(0.0, f64::from(screen - 1)) as i32
    };
    (scaled(x, size.0, WIDTH), scaled(y, size.1, HEIGHT))
}

/// Which of `State::wheel` an axis is, and the code and the sign of its
/// steps for the desktop. Wayland scrolls down for a positive value, and
/// the wheel turns up for a positive step.
fn wheel(axis: wl_pointer::Axis) -> (usize, u16, i32) {
    match axis {
        wl_pointer::Axis::VerticalScroll => (0, REL_WHEEL, -1),
        _ => (1, REL_HWHEEL, 1),
    }
}

fn pointer(ctx: EventCtx<State, WlPointer>) {
    let event = |kind, code, value| InputEvent { kind, code, value };
    let state = ctx.state;
    let events = match ctx.event {
        wl_pointer::Event::Enter(enter) => {
            let (x, y) = on_screen(
                enter.surface_x.as_f64(),
                enter.surface_y.as_f64(),
                state.size,
            );
            vec![event(EV_ABS, ABS_X, x), event(EV_ABS, ABS_Y, y)]
        }
        wl_pointer::Event::Motion(motion) => {
            let (x, y) = on_screen(
                motion.surface_x.as_f64(),
                motion.surface_y.as_f64(),
                state.size,
            );
            vec![event(EV_ABS, ABS_X, x), event(EV_ABS, ABS_Y, y)]
        }
        wl_pointer::Event::Button(button) => {
            let code = match u16::try_from(button.button) {
                Ok(code @ (BTN_LEFT | BTN_RIGHT | BTN_MIDDLE)) => code,
                _ => return,
            };
            let pressed = button.state == wl_pointer::ButtonState::Pressed;
            match pressed {
                true => state.buttons.insert(code),
                false => state.buttons.remove(&code),
            };
            vec![event(EV_KEY, code, i32::from(pressed))]
        }
        // A wheel's steps, which each compositor scrolls by as far as it
        // likes.
        wl_pointer::Event::AxisDiscrete(discrete) => {
            let (axis, code, sign) = wheel(discrete.axis);
            state.stepped[axis] = true;
            if discrete.discrete == 0 {
                return;
            }
            vec![event(EV_REL, code, sign * discrete.discrete)]
        }
        wl_pointer::Event::Axis(scroll) => {
            let (axis, code, sign) = wheel(scroll.axis);
            if mem::take(&mut state.stepped[axis]) {
                return;
            }
            let turned = &mut state.wheel[axis];
            *turned += scroll.value.as_f64();
            let steps = (*turned / WHEEL_STEP).trunc();
            *turned -= steps * WHEEL_STEP;
            if steps == 0.0 {
                return;
            }
            vec![event(EV_REL, code, sign * steps as i32)]
        }
        _ => return,
    };
    state.events.push((Kind::Pointer, events));
}

fn keyboard(ctx: EventCtx<State, WlKeyboard>) {
    let state = ctx.state;
    match ctx.event {
        wl_keyboard::Event::Key(key)
            if u16::try_from(key.key).is_ok_and(|key| KEYS.contains(&key)) =>
        {
            let pressed = key.state == wl_keyboard::KeyState::Pressed;
            match pressed {
                true => state.pressed.insert(key.key),
                false => state.pressed.remove(&key.key),
            };
            let event = InputEvent {
                kind: EV_KEY,
                code: key.key as u16,
                value: i32::from(pressed),
            };
            state.events.push((Kind::Keyboard, vec![event]));
        }
        // What is held as the window loses the keyboard is let go of.
        wl_keyboard::Event::Leave(_) => state.let_go(),
        wl_keyboard::Event::Keymap(keymap) => state.keymap(match keymap.format {
            wl_keyboard::KeymapFormat::XkbV1 => read_keymap(&File::from(keymap.fd), keymap.size),
            _ => Ok(Vec::new()),
        }),
        // GNOME and KDE put each of your input sources in one keymap, and
        // select one by its group.
        wl_keyboard::Event::Modifiers(modifiers) => state.select_layout(modifiers.group),
        _ => {}
    }
}

/// Reads the keymap of `size` bytes at the start of `file`, as XKB text
/// with no NUL at its end, or says why the desktop doesn't take it. The
/// bound counts the text, and not the NUL that ends it. It reads without
/// moving the file's offset, which other clients share.
fn read_keymap(file: &File, size: u32) -> Result<Vec<u8>, String> {
    let too_large = |len: usize| {
        let (kib, most) = (len.div_ceil(1024), MAX_KEYMAP / 1024);
        Err(format!(
            "your keyboard layout's keymap is {kib} KiB, more than the {most} KiB the desktop \
             takes, so the desktop uses its default layout"
        ))
    };
    let size = size as usize;
    if size > MAX_KEYMAP + 1 {
        return too_large(size);
    }
    let mut keymap = vec![0; size];
    file.read_exact_at(&mut keymap, 0).map_err(|error| {
        format!(
            "can't read your keyboard layout's keymap, so the desktop uses its default \
             layout: {error}"
        )
    })?;
    while keymap.last() == Some(&0) {
        keymap.pop();
    }
    match keymap.len() > MAX_KEYMAP {
        true => too_large(keymap.len()),
        false => Ok(keymap),
    }
}

/// Draws `rect` of `screen`, `WIDTH` by `HEIGHT` pixels of four bytes, into
/// `window`, `width` by `height` of them, scaled: each pixel of the window
/// shows the screen's pixel under its center. Returns the window's part
/// that it drew, as left, top, width, and height.
fn scale(screen: &[u8], window: &mut [u8], width: u32, height: u32, rect: Rect) -> [u32; 4] {
    let start = |at: u32, window: u32, screen: u32| {
        (u64::from(at) * u64::from(window) / u64::from(screen)) as u32
    };
    let end = |at: u32, window: u32, screen: u32| {
        (u64::from(at) * u64::from(window)).div_ceil(u64::from(screen)) as u32
    };
    let (left, right) = (
        start(rect.x, width, WIDTH),
        end(rect.x + rect.width, width, WIDTH),
    );
    let (top, bottom) = (
        start(rect.y, height, HEIGHT),
        end(rect.y + rect.height, height, HEIGHT),
    );
    let under = |at: u32, window: u32, screen: u32| {
        ((u64::from(2 * at + 1) * u64::from(screen)) / (2 * u64::from(window))) as usize
    };
    for y in top..bottom {
        let from = under(y, height, HEIGHT) * WIDTH as usize;
        let to = (y * width) as usize;
        for x in left..right {
            let source = (from + under(x, width, WIDTH)) * 4;
            let target = (to + x as usize) * 4;
            window[target..target + 4].copy_from_slice(&screen[source..source + 4]);
        }
    }
    [left, top, right - left, bottom - top]
}

/// A buffer the window shows, in shared memory of its own.
struct Buffer {
    pool: WlShmPool,
    buffer: WlBuffer,
    pixels: Pixels,
    size: (u32, u32),
}

impl Buffer {
    fn new(connection: &mut Connection<State>, shm: WlShm, size: (u32, u32)) -> io::Result<Self> {
        let too_large = || invalid("a window's buffer is too large");
        let width = i32::try_from(size.0).map_err(|_| too_large())?;
        let height = i32::try_from(size.1).map_err(|_| too_large())?;
        let stride = width.checked_mul(4).ok_or_else(too_large)?;
        let bytes = stride.checked_mul(height).ok_or_else(too_large)?;
        let file = memory_file(c"ap-window", 0, bytes as usize)?;
        let pixels = Pixels::map(&file, bytes as usize, libc::PROT_READ | libc::PROT_WRITE)?;
        let pool = shm.create_pool(connection, file.into(), bytes);
        let buffer = pool.create_buffer(
            connection,
            0,
            width,
            height,
            stride,
            wl_shm::Format::Xrgb8888,
        );
        Ok(Self {
            pool,
            buffer,
            pixels,
            size,
        })
    }

    fn destroy(self, connection: &mut Connection<State>) {
        self.buffer.destroy(connection);
        self.pool.destroy(connection);
    }
}

/// A shared mapping of a file's first bytes, unmapped on drop.
struct Pixels {
    start: *mut u8,
    len: usize,
}

// SAFETY: the mapping belongs to this value alone in this process.
unsafe impl Send for Pixels {}

impl Pixels {
    fn map(file: &File, len: usize, protection: libc::c_int) -> io::Result<Self> {
        // SAFETY: a null hint lets the kernel pick an unused range, so this
        // can't replace an existing mapping.
        let start = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                protection,
                libc::MAP_SHARED,
                file.as_fd().as_raw_fd(),
                0,
            )
        };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            start: start.cast(),
            len,
        })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping holds `len` readable bytes while this lives.
        // Another process can write them meanwhile, which changes only the
        // pixels drawn. The file is sealed against shrinking, so none of
        // them faults.
        unsafe { slice::from_raw_parts(self.start, self.len) }
    }

    /// Only for a mapping that can be written.
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `bytes`, and the caller mapped it writable, and
        // borrows this mutably.
        unsafe { slice::from_raw_parts_mut(self.start, self.len) }
    }
}

impl Drop for Pixels {
    fn drop(&mut self) {
        // SAFETY: `start` and `len` are the range `mmap` returned, and this
        // value owns it.
        unsafe { libc::munmap(self.start.cast(), self.len) };
    }
}

fn pollable(fd: &impl AsRawFd) -> libc::pollfd {
    libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }
}

/// Binds the compositor's one global of type `P`, at `version`, which the
/// compositor must offer.
fn bind<P: wayrs_client::object::Proxy>(
    connection: &mut Connection<State>,
    version: u32,
) -> io::Result<P> {
    connection
        .bind_singleton(version..=version)
        .map_err(io::Error::other)
}

/// A socket that is missing, or that nothing listens on, is none.
fn needs_socket(e: ConnectError) -> io::Error {
    let none = match &e {
        ConnectError::NotEnoughEnvVars => true,
        ConnectError::Io(e) => matches!(
            e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        ),
    };
    match (none, e) {
        (true, e) => io::Error::new(
            io::ErrorKind::NotFound,
            format!("a window needs a Wayland socket, and has none: {e}"),
        ),
        (false, ConnectError::Io(e)) => e,
        (false, e) => io::Error::other(e),
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(x: u32, y: u32, width: u32, height: u32) -> Vec<u8> {
        [x, y, width, height]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect()
    }

    fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn damage_comes_back_as_the_rectangle_that_holds_each_change() {
        let mut damage = Damage::default();
        assert_eq!(damage.read(&[]), Ok(None));
        assert_eq!(
            damage.read(&message(1, 2, 3, 4)),
            Ok(Some(rect(1, 2, 3, 4)))
        );
        let both = [message(10, 20, 5, 5), message(100, 0, 1, 1)].concat();
        assert_eq!(damage.read(&both), Ok(Some(rect(10, 0, 91, 25))));
        let screen = message(0, 0, WIDTH, HEIGHT);
        assert_eq!(damage.read(&screen), Ok(Some(Rect::SCREEN)));
    }

    #[test]
    fn a_message_in_pieces_is_read_once_it_is_whole() {
        let mut damage = Damage::default();
        let whole = message(7, 8, 9, 10);
        for piece in whole[..DAMAGE - 1].chunks(5) {
            assert_eq!(damage.read(piece), Ok(None));
        }
        let rest = [&whole[DAMAGE - 1..], &message(0, 0, 1, 1)[..3]].concat();
        assert_eq!(damage.read(&rest), Ok(Some(rect(7, 8, 9, 10))));
        assert_eq!(damage.partial.len(), 3, "it holds no more than a message");
    }

    #[test]
    fn a_change_with_no_pixel_or_off_the_screen_is_refused() {
        for refused in [
            message(0, 0, 0, 1),
            message(0, 0, 1, 0),
            message(WIDTH, 0, 1, 1),
            message(0, HEIGHT, 1, 1),
            message(1, 0, WIDTH, 1),
            message(0, 1, 1, HEIGHT),
            message(u32::MAX, 0, 2, 1),
            message(0, u32::MAX, 1, u32::MAX),
        ] {
            let mut damage = Damage::default();
            let read = damage.read(&[message(0, 0, 1, 1), refused.clone()].concat());
            assert!(
                read.as_ref()
                    .is_err_and(|reason| reason.contains("isn't on the screen")),
                "{refused:?}: {read:?}"
            );
        }
    }

    /// A screen whose pixel at each place says where it is.
    fn placed() -> Vec<u8> {
        (0..HEIGHT)
            .flat_map(|y| (0..WIDTH).map(move |x| x | y << 16))
            .flat_map(u32::to_le_bytes)
            .collect()
    }

    fn pixel(window: &[u8], width: u32, x: u32, y: u32) -> u32 {
        let at = ((y * width + x) * 4) as usize;
        u32::from_le_bytes(window[at..at + 4].try_into().unwrap())
    }

    // spec(Run): The window scales the screen to its own size.
    #[test]
    fn the_screen_is_drawn_at_the_window_s_size() {
        let screen = placed();
        // The same size, half, and twice.
        for (width, height) in [
            (WIDTH, HEIGHT),
            (WIDTH / 2, HEIGHT / 2),
            (WIDTH * 2, HEIGHT * 2),
        ] {
            let mut window = vec![0; (width * height * 4) as usize];
            let drawn = scale(&screen, &mut window, width, height, Rect::SCREEN);
            assert_eq!(drawn, [0, 0, width, height]);
            for (x, y) in [
                (0, 0),
                (width - 1, 0),
                (0, height - 1),
                (width / 3, height / 5),
            ] {
                // The screen's pixel under the window pixel's center.
                let center =
                    |at: u32, window: u32, screen: u32| (2 * at + 1) * screen / (2 * window);
                let under = center(x, width, WIDTH) | center(y, height, HEIGHT) << 16;
                assert_eq!(
                    pixel(&window, width, x, y),
                    under,
                    "{width}x{height} at {x}, {y}"
                );
            }
        }
    }

    #[test]
    fn a_change_redraws_the_window_s_part_that_shows_it() {
        let screen = placed();
        let (width, height) = (WIDTH / 2, HEIGHT / 2);
        let mut window = vec![0; (width * height * 4) as usize];
        let drawn = scale(&screen, &mut window, width, height, rect(101, 51, 10, 10));
        assert_eq!(drawn, [50, 25, 6, 6]);
        assert_eq!(pixel(&window, width, 49, 30), 0, "left of the change");
        assert_eq!(pixel(&window, width, 50, 25), 101 | 51 << 16);
        assert_eq!(pixel(&window, width, 55, 30), 111 | 61 << 16);
        assert_eq!(pixel(&window, width, 56, 31), 0, "past the change");
    }

    #[test]
    fn the_pointer_lands_on_the_screen_s_pixel_under_it() {
        let size = (WIDTH / 2, HEIGHT * 2);
        assert_eq!(on_screen(0.0, 0.0, size), (0, 0));
        assert_eq!(on_screen(10.5, 10.5, size), (21, 5));
        let (right, bottom) = (f64::from(size.0), f64::from(size.1));
        assert_eq!(on_screen(right, bottom, size), (1279, 799));
        assert_eq!(on_screen(-3.0, bottom + 9.0, size), (0, 799));
    }

    struct Nothing;

    impl Desktop for Nothing {
        fn open_display(&self) {}
        fn send(&self, _: Kind, _: &[InputEvent]) {}
        fn keymap(&self, _: &[u8]) {}
        fn select_layout(&self, _: u32) {}
    }

    /// A desktop that keeps what the window asks of it.
    #[derive(Default)]
    struct Kept(std::sync::Mutex<Vec<String>>);

    impl Desktop for Kept {
        fn open_display(&self) {}
        fn send(&self, _: Kind, _: &[InputEvent]) {}
        fn keymap(&self, keymap: &[u8]) {
            let keymap = format!("keymap {}", String::from_utf8_lossy(keymap));
            self.0.lock().unwrap().push(keymap);
        }
        fn select_layout(&self, index: u32) {
            self.0.lock().unwrap().push(format!("layout {index}"));
        }
        fn tell(&self, message: &str) {
            self.0.lock().unwrap().push(message.to_owned());
        }
    }

    /// A file that holds `keymap`, as a session's keyboard gives it.
    fn keymap_file(keymap: &[u8]) -> File {
        let file = memory_file(c"keymap", 0, keymap.len()).unwrap();
        file.write_all_at(keymap, 0).unwrap();
        file
    }

    #[test]
    fn your_keymap_reaches_the_desktop_without_its_nul() {
        let keymap = b"xkb_keymap {};\0";
        let file = keymap_file(keymap);
        assert_eq!(
            read_keymap(&file, keymap.len() as u32),
            Ok(b"xkb_keymap {};".to_vec())
        );
        let kept = Kept::default();
        let mut state = State {
            keymap: Some(read_keymap(&file, keymap.len() as u32)),
            ..State::default()
        };
        state.pass_on(&kept);
        assert_eq!(*kept.0.lock().unwrap(), ["keymap xkb_keymap {};"]);
    }

    #[test]
    fn the_layout_you_select_reaches_the_desktop_after_its_keymap() {
        let kept = Kept::default();
        let mut state = State::default();
        // A keymap starts at its first layout, so selecting that is no news.
        state.keymap(Ok(b"one".to_vec()));
        state.select_layout(0);
        state.pass_on(&kept);
        state.select_layout(1);
        state.select_layout(1);
        state.pass_on(&kept);
        // A new keymap starts at its first layout again, so the second,
        // selected before, is news.
        state.keymap(Ok(b"two".to_vec()));
        state.select_layout(1);
        state.pass_on(&kept);
        state.select_layout(1);
        state.pass_on(&kept);
        let told = ["keymap one", "layout 1", "keymap two", "layout 1"];
        assert_eq!(*kept.0.lock().unwrap(), told);
    }

    // spec(Run): If your layout's keymap is larger than 256 KiB, `ap` says so, and the desktop uses its default layout.
    #[test]
    fn a_keymap_past_the_bound_is_refused_and_the_desktop_uses_its_default_layout() {
        assert_eq!(MAX_KEYMAP, 256 * 1024);
        // The largest, with the NUL that ends it.
        let mut largest = vec![b'x'; MAX_KEYMAP];
        largest.push(0);
        let file = keymap_file(&largest);
        let read = read_keymap(&file, largest.len() as u32);
        assert_eq!(read, Ok(largest[..MAX_KEYMAP].to_vec()));
        for size in [MAX_KEYMAP + 2, MAX_KEYMAP + 1] {
            let file = keymap_file(&vec![b'x'; size]);
            assert!(read_keymap(&file, size as u32).is_err(), "{size}");
        }
        let file = keymap_file(&vec![b'x'; MAX_KEYMAP + 1]);
        let read = read_keymap(&file, MAX_KEYMAP as u32 + 1);
        let kept = Kept::default();
        let mut state = State {
            keymap: Some(read),
            ..State::default()
        };
        state.pass_on(&kept);
        assert_eq!(
            *kept.0.lock().unwrap(),
            [
                "your keyboard layout's keymap is 257 KiB, more than the 256 KiB the desktop \
                 takes, so the desktop uses its default layout",
                "keymap ",
            ]
        );
    }

    #[test]
    fn a_title_with_a_nul_character_is_refused_before_any_connection() {
        let (screen, _sharing) = Screen::new().unwrap();
        let error = Window::open("a\0b", &screen, Nothing).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_screen_starts_black_and_can_t_shrink_or_grow() {
        let (screen, sharing) = Screen::new().unwrap();
        assert_eq!(sharing.file.metadata().unwrap().len(), SHARED_BYTES as u64);
        assert!(sharing.file.set_len(SHARED_BYTES as u64 - 1).is_err());
        assert!(sharing.file.set_len(SHARED_BYTES as u64 + 1).is_err());
        let pixels = Pixels::map(&screen.file, SHARED_BYTES, libc::PROT_READ).unwrap();
        assert!(pixels.bytes().iter().all(|byte| *byte == 0));
    }
}
