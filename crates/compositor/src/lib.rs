//! The agent's Wayland compositor, built on Smithay. It ships outside `ap`,
//! because it links libxkbcommon, which HARNESS.md's C floor allows here and
//! nowhere else.
//!
//! It serves clients on a socket. Headless, it keeps their windows on a
//! screen that nothing draws. On the guest's devices, it draws them on the
//! virtio-gpu display, and takes the virtio-input keyboard and pointer.
#![cfg(target_os = "linux")]

pub mod blit;
pub mod input;
pub mod screen;

use blit::{Canvas, Format, Image, Rect};
use input::{
    ABS_X, ABS_Y, BUTTONS, EV_ABS, EV_KEY, EV_REL, EV_SYN, REL_HWHEEL, REL_WHEEL, SYN_REPORT,
};
use screen::{SIZE, Screen};
use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::backend::renderer::buffer_dimensions;
use smithay::backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state};
use smithay::desktop::{Space, Window, WindowSurfaceType};
use smithay::input::keyboard::{FilterResult, KeyboardHandle, Keycode, XkbConfig};
use smithay::input::pointer::{AxisFrame, ButtonEvent, MotionEvent, PointerHandle};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::channel::{self, Channel};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{self, EventLoop, InsertError, Interest, LoopSignal, PostAction};
use smithay::reexports::wayland_server::backend::ClientData;
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Display};
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Transform};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    self, CompositorClientState, CompositorHandler, CompositorState, Damage, SurfaceAttributes,
};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{self, ShmHandler, ShmState};
use smithay::{
    delegate_compositor, delegate_output, delegate_seat, delegate_shm, delegate_xdg_shell,
};
use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{mem, slice};

/// A window that a client has mapped: it has a role and a buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub title: Option<String>,
    /// The width and height of its buffer, in pixels.
    pub size: (i32, i32),
}

/// What a caller can ask of a running compositor.
enum Request {
    /// Answers with the mapped windows, oldest first.
    Windows(mpsc::Sender<Vec<WindowInfo>>),
    /// Answers with what the window at this place in that list shows.
    Pixels(usize, mpsc::Sender<Option<Vec<u8>>>),
    /// Takes these events, as from the keyboard and the pointer.
    Input(Vec<input::Event>),
    /// Asks the window at this place in that list to close.
    Close(usize),
    /// Asks the window at this place in that list to take this size.
    Resize(usize, (i32, i32)),
}

/// The compositor serving clients headless on a thread of its own, where
/// nothing draws, and answering what its caller asks.
pub struct Headless {
    requests: channel::Sender<Request>,
    server: JoinHandle<io::Result<()>>,
}

impl Headless {
    /// Serves clients on `socket`.
    pub fn serve(socket: Socket) -> Self {
        let (requests, channel) = channel::channel();
        let server = thread::spawn(move || socket.run(Some(channel), None, None));
        Self { requests, server }
    }

    /// The mapped windows, oldest first, once it has handled everything it
    /// already has.
    pub fn windows(&self) -> Vec<WindowInfo> {
        let (reply, answer) = mpsc::channel();
        self.ask(Request::Windows(reply));
        answer.recv().expect("the compositor ended")
    }

    /// What the buffer of the window at `at` in [`Headless::windows`] shows:
    /// its pixels of four bytes, row by row with no gap between rows, or
    /// `None` for a window that isn't there.
    pub fn pixels(&self, at: usize) -> Option<Vec<u8>> {
        let (reply, answer) = mpsc::channel();
        self.ask(Request::Pixels(at, reply));
        answer.recv().expect("the compositor ended")
    }

    /// Takes these events, as from the keyboard and the pointer.
    pub fn input(&self, events: Vec<input::Event>) {
        self.ask(Request::Input(events));
    }

    /// Asks the window at `at` in [`Headless::windows`] to close, as its
    /// own close button would.
    pub fn close(&self, at: usize) {
        self.ask(Request::Close(at));
    }

    /// Asks the window at `at` in [`Headless::windows`] to take the size
    /// `width` by `height`, as a tiling compositor would.
    pub fn resize(&self, at: usize, width: i32, height: i32) {
        self.ask(Request::Resize(at, (width, height)));
    }

    fn ask(&self, request: Request) {
        self.requests.send(request).expect("the compositor ended");
    }

    /// Stops serving, and says how serving ended.
    pub fn stop(self) -> io::Result<()> {
        drop(self.requests);
        self.server.join().expect("the compositor panicked")
    }
}

/// The guest's display, and its keyboard and pointer.
pub struct Devices {
    screen: Screen,
    input: Vec<File>,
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

/// The socket the compositor serves clients on.
pub struct Socket(UnixListener);

impl Socket {
    /// Binds the socket at `path`, so a client can connect as soon as this
    /// returns, before the compositor runs.
    pub fn bind(path: &Path) -> io::Result<Self> {
        UnixListener::bind(path).map(Self)
    }

    /// Serves clients on `devices`, for as long as the process lives, the
    /// client on `first` first, when something else accepted it.
    pub fn serve_on(self, devices: Devices, first: Option<UnixStream>) -> io::Result<()> {
        self.run(None, Some(devices), first)
    }

    fn run(
        self,
        requests: Option<Channel<Request>>,
        devices: Option<Devices>,
        first: Option<UnixStream>,
    ) -> io::Result<()> {
        let mut event_loop: EventLoop<Running> = EventLoop::try_new().map_err(io::Error::other)?;
        let mut display: Display<State> = Display::new().map_err(io::Error::other)?;
        let (screen, inputs) = match devices {
            Some(devices) => (Some(devices.screen), devices.input),
            None => (None, Vec::new()),
        };
        let state = State::new(&display, event_loop.get_signal(), screen)?;
        if let Some(first) = first {
            display
                .handle()
                .insert_client(first, Arc::new(ClientState::default()))?;
        }
        let handle = event_loop.handle();
        let clients = display.backend().poll_fd().try_clone_to_owned()?;
        handle
            .insert_source(readable(clients), |_, _, running: &mut Running| {
                running.display.dispatch_clients(&mut running.state)?;
                Ok(PostAction::Continue)
            })
            .map_err(not_inserted)?;
        self.0.set_nonblocking(true)?;
        handle
            .insert_source(readable(self.0), |_, socket, running: &mut Running| {
                loop {
                    match socket.accept() {
                        Ok((stream, _)) => {
                            running
                                .display
                                .handle()
                                .insert_client(stream, Arc::new(ClientState::default()))?;
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(error) => return Err(error),
                    }
                }
                Ok(PostAction::Continue)
            })
            .map_err(not_inserted)?;
        for device in inputs {
            handle
                .insert_source(readable(device), |_, device, running: &mut Running| {
                    match input::read(device) {
                        Ok(events) => {
                            for event in events {
                                running.state.input(event);
                            }
                            Ok(PostAction::Continue)
                        }
                        Err(error) => {
                            eprintln!("compositor: an input device stopped: {error}");
                            Ok(PostAction::Remove)
                        }
                    }
                })
                .map_err(not_inserted)?;
        }
        if let Some(requests) = requests {
            handle
                .insert_source(requests, |event, _, running| match event {
                    // The caller may have stopped waiting for an answer, which
                    // isn't ours to report.
                    channel::Event::Msg(Request::Windows(reply)) => {
                        let _ = reply.send(running.state.windows());
                    }
                    channel::Event::Msg(Request::Pixels(at, reply)) => {
                        let _ = reply.send(running.state.pixels(at));
                    }
                    channel::Event::Msg(Request::Input(events)) => {
                        for event in events {
                            running.state.input(event);
                        }
                    }
                    channel::Event::Msg(Request::Close(at)) => running.state.close(at),
                    channel::Event::Msg(Request::Resize(at, size)) => {
                        running.state.resize(at, size);
                    }
                    channel::Event::Closed => running.state.stop.stop(),
                })
                .map_err(not_inserted)?;
        }
        let mut running = Running { display, state };
        event_loop.run(None, &mut running, |running| {
            running.state.draw();
            // Smithay's Rust backend drops a client it can't write to, and
            // reports no error here.
            let _ = running.display.flush_clients();
        })?;
        Ok(())
    }
}

impl From<UnixListener> for Socket {
    /// A socket that something else bound, such as the init.
    fn from(listener: UnixListener) -> Self {
        Self(listener)
    }
}

/// A source that wakes the event loop while `fd` has something to read.
fn readable<F: AsFd>(fd: F) -> Generic<F> {
    Generic::new(fd, Interest::READ, calloop::Mode::Level)
}

fn not_inserted<T>(error: InsertError<T>) -> io::Error {
    io::Error::other(error.error)
}

/// What the event loop's callbacks reach.
struct Running {
    display: Display<State>,
    state: State,
}

struct State {
    compositor: CompositorState,
    xdg_shell: XdgShellState,
    shm: ShmState,
    seat_state: SeatState<Self>,
    keyboard: KeyboardHandle<Self>,
    pointer: PointerHandle<Self>,
    output: Output,
    space: Space<Window>,
    stop: LoopSignal,
    /// Where nothing draws when the compositor runs headless.
    screen: Option<Screen>,
    /// What changed on the screen since it was last drawn.
    damage: Vec<Rect>,
    /// Whether a window committed since the screen was last drawn, and so
    /// waits to hear that it can draw again.
    committed: bool,
    started: Instant,
    /// Where the pointer is, and whether it moved since clients last heard.
    cursor: Point<f64, Logical>,
    moved: bool,
    /// Whether the pointer told clients something since its last frame.
    in_frame: bool,
}

impl State {
    fn new(display: &Display<Self>, stop: LoopSignal, screen: Option<Screen>) -> io::Result<Self> {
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
            refresh: 60_000,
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
            shm: ShmState::new::<Self>(&handle, []),
            seat_state,
            keyboard,
            pointer,
            output,
            space,
            stop,
            screen,
            damage: Vec::new(),
            committed: false,
            started: Instant::now(),
            cursor: (0.0, 0.0).into(),
            moved: false,
            in_frame: false,
        })
    }

    fn windows(&self) -> Vec<WindowInfo> {
        self.surfaces()
            .map(ToplevelSurface::wl_surface)
            .filter_map(|surface| {
                Some(WindowInfo {
                    size: buffer_size(surface)?,
                    title: compositor::with_states(surface, |states| {
                        let data = states.data_map.get::<XdgToplevelSurfaceData>()?;
                        data.lock().ok()?.title.clone()
                    }),
                })
            })
            .collect()
    }

    /// The mapped windows' surfaces, in the order [`State::windows`] gives
    /// them.
    fn surfaces(&self) -> impl Iterator<Item = &ToplevelSurface> {
        (self.space.elements())
            .filter_map(Window::toplevel)
            .filter(|toplevel| buffer_size(toplevel.wl_surface()).is_some())
    }

    /// What the buffer of the window at `at` shows, as [`Request::Pixels`]
    /// says.
    fn pixels(&self, at: usize) -> Option<Vec<u8>> {
        let surface = self.surfaces().nth(at)?.wl_surface().clone();
        let (width, height) = buffer_size(&surface)?;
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
        draw_surface(&mut canvas, &surface, (0, 0).into(), whole);
        Some(pixels)
    }

    /// Asks the window at `at` to close.
    fn close(&self, at: usize) {
        if let Some(toplevel) = self.surfaces().nth(at) {
            toplevel.send_close();
        }
    }

    fn resize(&self, at: usize, size: (i32, i32)) {
        if let Some(toplevel) = self.surfaces().nth(at) {
            toplevel.with_pending_state(|state| state.size = Some(size.into()));
            toplevel.send_configure();
        }
    }

    /// Where `window`'s surface has its top left corner on the screen.
    fn origin(&self, window: &Window) -> Option<Point<i32, Logical>> {
        Some(self.space.element_location(window)? - window.geometry().loc)
    }

    /// Marks `window`'s whole rectangle as changed.
    fn damage_window(&mut self, window: &Window) {
        if let Some(bbox) = self.space.element_bbox(window) {
            self.damage.push(rect(bbox));
        }
    }

    /// Redraws what changed, and tells each window it can draw again.
    fn draw(&mut self) {
        if !self.committed && self.damage.is_empty() {
            return;
        }
        let damage = mem::take(&mut self.damage);
        // Bottom first, so that each window covers the ones under it.
        let windows: Vec<(WlSurface, Point<i32, Logical>)> = (self.space.elements())
            .filter_map(|window| {
                let surface = window.toplevel()?.wl_surface().clone();
                Some((surface, self.origin(window)?))
            })
            .collect();
        if let Some(screen) = &mut self.screen {
            let stride = screen.stride();
            let mut canvas = Canvas {
                pixels: screen.pixels(),
                width: SIZE.0,
                height: SIZE.1,
                stride,
            };
            for clip in &damage {
                blit::clear(&mut canvas, *clip);
                for (surface, origin) in &windows {
                    draw_surface(&mut canvas, surface, *origin, *clip);
                }
            }
            if let Err(error) = screen.flush(&damage) {
                eprintln!("compositor: can't flush the screen: {error}");
            }
        }
        if mem::take(&mut self.committed) {
            let time = self.started.elapsed();
            for window in self.space.elements() {
                window.send_frame(&self.output, time, Some(Duration::ZERO), |_, _| {
                    Some(self.output.clone())
                });
            }
        }
    }

    /// The surface under the screen's point `at`, and where that surface's
    /// top left corner is.
    fn surface_under(&self, at: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        let (window, location) = self.space.element_under(at)?;
        let (surface, offset) =
            window.surface_under(at - location.to_f64(), WindowSurfaceType::ALL)?;
        Some((surface, (offset + location).to_f64()))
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
                self.moved = true;
            }
            (EV_ABS, ABS_Y) => {
                self.cursor.y = f64::from(value.clamp(0, SIZE.1 - 1));
                self.moved = true;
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
                let keycode = Keycode::new(u32::from(key) + 8);
                let serial = SERIAL_COUNTER.next_serial();
                self.keyboard.clone().input::<(), _>(
                    self,
                    keycode,
                    state,
                    serial,
                    time,
                    |_, _, _| FilterResult::Forward,
                );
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
            (EV_SYN, SYN_REPORT) => {
                self.move_pointer(time);
                if mem::take(&mut self.in_frame) {
                    self.pointer.clone().frame(self);
                }
            }
            _ => {}
        }
    }

    /// Tells clients where the pointer moved, if it did.
    fn move_pointer(&mut self, time: u32) {
        if !mem::take(&mut self.moved) {
            return;
        }
        let event = MotionEvent {
            location: self.cursor,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        };
        let focus = self.surface_under(self.cursor);
        self.pointer.clone().motion(self, focus, &event);
        self.in_frame = true;
    }

    /// Raises the window under the pointer, and gives it the keyboard.
    fn focus_under_pointer(&mut self) {
        let Some((window, _)) = self.space.element_under(self.cursor) else {
            return;
        };
        let window = window.clone();
        self.space.raise_element(&window, false);
        self.damage_window(&window);
        if let Some(toplevel) = window.toplevel() {
            let surface = toplevel.wl_surface().clone();
            self.keyboard
                .clone()
                .set_focus(self, Some(surface), SERIAL_COUNTER.next_serial());
        }
    }
}

/// Draws `surface`'s shared-memory buffer, if it has one, with its top
/// left corner at `origin`, inside `clip` only.
fn draw_surface(canvas: &mut Canvas, surface: &WlSurface, origin: Point<i32, Logical>, clip: Rect) {
    with_renderer_surface_state(surface, |state| {
        let buffer = state.buffer()?;
        shm::with_buffer_contents(buffer, |pool, len, data| {
            let format = match data.format {
                wl_shm::Format::Argb8888 => Format::Argb8888,
                wl_shm::Format::Xrgb8888 => Format::Xrgb8888,
                _ => return,
            };
            // SAFETY: Smithay maps the pool for `len` bytes, and keeps it
            // mapped while this runs. The client can write to it meanwhile,
            // which changes only the pixels drawn.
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
            blit::blit(canvas, &image, (origin.x, origin.y), clip);
        })
        .ok()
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

/// The size of the surface's buffer, or `None` while it has none.
fn buffer_size(surface: &WlSurface) -> Option<(i32, i32)> {
    let size = with_renderer_surface_state(surface, |state| buffer_dimensions(state.buffer()?))??;
    Some((size.w, size.h))
}

/// The rectangles of `surface` that its client said this commit changed.
/// The screen's scale is 1, and buffers aren't transformed, so the
/// buffer's coordinates are the surface's.
fn reported_damage(surface: &WlSurface) -> Vec<Rect> {
    compositor::with_states(surface, |states| {
        let mut attributes = states.cached_state.get::<SurfaceAttributes>();
        (attributes.current().damage.iter())
            .map(|damage| match damage {
                Damage::Surface(area) => rect(*area),
                Damage::Buffer(area) => rect(*area),
            })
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
        match client.get_data::<ClientState>() {
            Some(state) => &state.compositor,
            None => unreachable!("every client is inserted with a ClientState"),
        }
    }

    fn commit(&mut self, surface: &WlSurface) {
        // The buffer handler takes the damage, so it's read first.
        let reported = reported_damage(surface);
        on_commit_buffer_handler::<Self>(surface);
        let window = self
            .space
            .elements()
            .find(|window| window.toplevel().is_some_and(|t| t.wl_surface() == surface))
            .cloned();
        let Some(window) = window else {
            return;
        };
        let before = self.space.element_bbox(&window);
        window.on_commit();
        let after = self.space.element_bbox(&window);
        if let Some(toplevel) = window.toplevel() {
            if !toplevel.is_initial_configure_sent() {
                toplevel.send_configure();
            } else {
                // A window keeps the size it asks for, but no side longer
                // than the screen's. Its geometry leaves out the shadows a
                // client draws around it. A side of 0 stays the client's.
                let size = window.geometry().size;
                let longer = |side: i32, screen: i32| if side > screen { screen } else { 0 };
                let limit = (longer(size.w, SIZE.0), longer(size.h, SIZE.1));
                if limit != (0, 0) {
                    toplevel.with_pending_state(|state| state.size = Some(limit.into()));
                    toplevel.send_pending_configure();
                }
            }
        }
        let mapped = before.is_some_and(|before| before.is_empty())
            && after.is_some_and(|after| !after.is_empty());
        if before == after {
            if let Some(origin) = self.origin(&window) {
                self.damage.extend(reported.into_iter().map(|area| Rect {
                    x: area.x.saturating_add(origin.x),
                    y: area.y.saturating_add(origin.y),
                    ..area
                }));
            }
        } else {
            self.damage
                .extend(before.into_iter().chain(after).map(rect));
        }
        if mapped {
            self.keyboard.clone().set_focus(
                self,
                Some(surface.clone()),
                SERIAL_COUNTER.next_serial(),
            );
        }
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
        self.space
            .map_element(Window::new_wayland_window(surface), (0, 0), false);
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let window = self
            .space
            .elements()
            .find(|window| window.toplevel() == Some(&surface))
            .cloned();
        if let Some(window) = window {
            self.damage_window(&window);
            self.space.unmap_elem(&window);
        }
    }

    fn new_popup(&mut self, _: PopupSurface, _: PositionerState) {}

    fn grab(&mut self, _: PopupSurface, _: WlSeat, _: Serial) {}

    fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}
}

impl SeatHandler for State {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
}

impl OutputHandler for State {}

delegate_compositor!(State);
delegate_output!(State);
delegate_seat!(State);
delegate_shm!(State);
delegate_xdg_shell!(State);
