//! The agent's Wayland compositor, built on Smithay. It ships outside `ap`,
//! because it links libxkbcommon, which HARNESS.md's C floor allows here and
//! nowhere else.
//!
//! It has no backend yet: it serves clients on a socket, and keeps their
//! windows on a screen that nothing draws.
#![cfg(target_os = "linux")]

use smithay::backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state};
use smithay::desktop::{Space, Window};
use smithay::input::{SeatHandler, SeatState};
use smithay::reexports::calloop::channel::{self, Channel};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{EventLoop, Interest, LoopSignal, Mode, PostAction};
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Display, ListeningSocket};
use smithay::utils::Serial;
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    self, CompositorClientState, CompositorHandler, CompositorState,
};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::{delegate_compositor, delegate_shm, delegate_xdg_shell};
use std::io;
use std::path::Path;
use std::sync::{Arc, mpsc};

/// A window that a client has mapped: it has a role and a buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub title: Option<String>,
}

/// What a caller can ask of a running compositor.
pub enum Request {
    /// Answers with the mapped windows, oldest first.
    Windows(mpsc::Sender<Vec<WindowInfo>>),
}

/// The socket the compositor serves clients on.
pub struct Socket(ListeningSocket);

impl Socket {
    /// Binds the socket at `path`, so a client can connect as soon as this
    /// returns, before the compositor runs.
    pub fn bind(path: &Path) -> io::Result<Self> {
        ListeningSocket::bind_absolute(path.to_path_buf())
            .map(Self)
            .map_err(|e| io::Error::other(e.to_string()))
    }

    /// Serves clients and answers `requests` until every sender of
    /// `requests` is gone.
    pub fn serve(self, requests: Channel<Request>) -> io::Result<()> {
        let mut event_loop: EventLoop<Running> = EventLoop::try_new().map_err(io::Error::other)?;
        let mut display: Display<State> = Display::new().map_err(io::Error::other)?;
        let state = State::new(&display, event_loop.get_signal());
        let handle = event_loop.handle();
        let clients = display.backend().poll_fd().try_clone_to_owned()?;
        handle
            .insert_source(
                Generic::new(clients, Interest::READ, Mode::Level),
                |_, _, running: &mut Running| {
                    running.display.dispatch_clients(&mut running.state)?;
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| io::Error::other(e.to_string()))?;
        handle
            .insert_source(
                Generic::new(self.0, Interest::READ, Mode::Level),
                |_, socket, running: &mut Running| {
                    while let Some(stream) = socket.accept()? {
                        running
                            .display
                            .handle()
                            .insert_client(stream, Arc::new(ClientState::default()))?;
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| io::Error::other(e.to_string()))?;
        handle
            .insert_source(requests, |event, _, running| match event {
                channel::Event::Msg(Request::Windows(reply)) => {
                    // The caller may have stopped waiting, which isn't ours to
                    // report.
                    let _ = reply.send(running.state.windows());
                }
                channel::Event::Closed => running.state.stop.stop(),
            })
            .map_err(|e| io::Error::other(e.to_string()))?;
        let mut running = Running { display, state };
        let mut flushed = Ok(());
        event_loop.run(None, &mut running, |running| {
            if let Err(e) = running.display.flush_clients() {
                flushed = Err(e);
                running.state.stop.stop();
            }
        })?;
        flushed
    }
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
    seat: SeatState<Self>,
    space: Space<Window>,
    stop: LoopSignal,
}

impl State {
    fn new(display: &Display<Self>, stop: LoopSignal) -> Self {
        let handle = display.handle();
        Self {
            compositor: CompositorState::new::<Self>(&handle),
            xdg_shell: XdgShellState::new::<Self>(&handle),
            shm: ShmState::new::<Self>(&handle, []),
            seat: SeatState::new(),
            space: Space::default(),
            stop,
        }
    }

    fn windows(&self) -> Vec<WindowInfo> {
        self.space
            .elements()
            .filter_map(Window::toplevel)
            .map(ToplevelSurface::wl_surface)
            .filter(|surface| has_buffer(surface))
            .map(|surface| WindowInfo {
                title: compositor::with_states(surface, |states| {
                    let data = states.data_map.get::<XdgToplevelSurfaceData>()?;
                    data.lock().ok()?.title.clone()
                }),
            })
            .collect()
    }
}

fn has_buffer(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false)
}

#[derive(Default)]
struct ClientState {
    compositor: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _: ClientId) {}
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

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
        on_commit_buffer_handler::<Self>(surface);
        let window = self
            .space
            .elements()
            .find(|window| window.toplevel().is_some_and(|t| t.wl_surface() == surface));
        if let Some(window) = window {
            window.on_commit();
            if let Some(toplevel) = window.toplevel()
                && !toplevel.is_initial_configure_sent()
            {
                toplevel.send_configure();
            }
        }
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
            self.space.unmap_elem(&window);
        }
    }

    fn new_popup(&mut self, _: PopupSurface, _: PositionerState) {}

    fn grab(&mut self, _: PopupSurface, _: WlSeat, _: Serial) {}

    fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}
}

/// The xdg shell needs a seat's types, though nothing makes a seat yet.
impl SeatHandler for State {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat
    }
}

delegate_compositor!(State);
delegate_shm!(State);
delegate_xdg_shell!(State);
