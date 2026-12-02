//! A native window on the user's Wayland session, drawn from shared memory.
//! It speaks Wayland through `wayrs-client`, which is Rust all the way down
//! to the socket, so the static binary needs no libwayland.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use wayrs_client::protocol::wl_buffer::WlBuffer;
use wayrs_client::protocol::wl_compositor::WlCompositor;
use wayrs_client::protocol::wl_shm::{self, WlShm};
use wayrs_client::protocol::wl_shm_pool::WlShmPool;
use wayrs_client::protocol::wl_surface::WlSurface;
use wayrs_client::{ConnectError, Connection, EventCtx, IoMode};
use wayrs_protocols::xdg_shell::xdg_surface::{self, XdgSurface};
use wayrs_protocols::xdg_shell::xdg_toplevel::XdgToplevel;
use wayrs_protocols::xdg_shell::xdg_wm_base::{self, XdgWmBase};

/// The color the buffer is filled with, as `xrgb8888`.
const FILL: u32 = 0x0020_2020;

/// An open window, showing one buffer.
pub struct Window {
    connection: Connection<State>,
    wm_base: XdgWmBase,
    surface: WlSurface,
    xdg_surface: XdgSurface,
    toplevel: XdgToplevel,
    pool: WlShmPool,
    buffer: WlBuffer,
}

/// What the compositor's events have told the window.
#[derive(Default)]
struct State {
    /// The serial of the first configure, once it has come.
    configured: Option<u32>,
}

impl Window {
    /// Opens a window titled `title` on the session's Wayland socket, and
    /// shows a `width` by `height` buffer in it. It returns once the
    /// compositor has handled the buffer.
    ///
    /// The socket is the connected descriptor that `WAYLAND_SOCKET` numbers,
    /// which the window takes and closes, as libwayland does, or else the
    /// file that `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY` name. With no
    /// socket, the error's kind is `NotFound`.
    pub fn open(title: &str, width: u32, height: u32) -> io::Result<Self> {
        let title = CString::new(title)
            .map_err(|_| invalid("a window's title can't hold a NUL character"))?;
        let size = Size::new(width, height)?;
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

        let surface = compositor.create_surface(&mut connection);
        let xdg_surface = wm_base.get_xdg_surface_with_cb(&mut connection, surface, |ctx| {
            if let xdg_surface::Event::Configure(serial) = ctx.event {
                ctx.state.configured.get_or_insert(serial);
            }
        });
        let toplevel = xdg_surface.get_toplevel(&mut connection);
        toplevel.set_title(&mut connection, title);
        // A surface gets a buffer only after the compositor's first
        // configure, which answers this commit.
        surface.commit(&mut connection);
        let mut state = State::default();
        let serial = loop {
            if let Some(serial) = state.configured {
                break serial;
            }
            connection.flush(IoMode::Blocking)?;
            connection.recv_events(IoMode::Blocking)?;
            connection.dispatch_events(&mut state);
        };
        xdg_surface.ack_configure(&mut connection, serial);

        let memory = size.fill()?;
        let pool = shm.create_pool(&mut connection, memory.into(), size.bytes);
        let buffer = pool.create_buffer(
            &mut connection,
            0,
            size.width,
            size.height,
            size.stride,
            wl_shm::Format::Xrgb8888,
        );
        surface.attach(&mut connection, Some(buffer), 0, 0);
        surface.damage_buffer(&mut connection, 0, 0, size.width, size.height);
        surface.commit(&mut connection);
        // The compositor handles requests in order, so it has handled the
        // commit when it answers the round trip.
        connection.blocking_roundtrip()?;
        connection.dispatch_events(&mut state);
        Ok(Self {
            connection,
            wm_base,
            surface,
            xdg_surface,
            toplevel,
            pool,
            buffer,
        })
    }

    /// Closes the window, and returns once the compositor has handled it.
    pub fn close(mut self) -> io::Result<()> {
        let connection = &mut self.connection;
        self.toplevel.destroy(connection);
        self.xdg_surface.destroy(connection);
        self.surface.destroy(connection);
        self.buffer.destroy(connection);
        self.pool.destroy(connection);
        self.wm_base.destroy(connection);
        connection.blocking_roundtrip()
    }
}

/// A buffer's size, checked to fit Wayland's signed integers.
struct Size {
    width: i32,
    height: i32,
    stride: i32,
    bytes: i32,
}

impl Size {
    fn new(width: u32, height: u32) -> io::Result<Self> {
        let too_large = || invalid("a window's buffer is too large");
        if width == 0 || height == 0 {
            return Err(invalid("a window's buffer needs a width and a height"));
        }
        let width = i32::try_from(width).map_err(|_| too_large())?;
        let height = i32::try_from(height).map_err(|_| too_large())?;
        let stride = width.checked_mul(4).ok_or_else(too_large)?;
        let bytes = stride.checked_mul(height).ok_or_else(too_large)?;
        Ok(Self {
            width,
            height,
            stride,
            bytes,
        })
    }

    /// Shared memory that holds a buffer of this size, filled.
    fn fill(&self) -> io::Result<File> {
        // SAFETY: the name is a C string that outlives the call, and the
        // call takes only it and plain integers.
        let fd = unsafe { libc::memfd_create(c"ap-window".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the descriptor is new, and nothing else owns it.
        let mut file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let row: Vec<u8> = (0..self.width).flat_map(|_| FILL.to_le_bytes()).collect();
        for _ in 0..self.height {
            file.write_all(&row)?;
        }
        Ok(file)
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

    #[test]
    fn a_buffer_needs_a_width_and_a_height_that_fit_wayland_s_integers() {
        let kind = |width, height| Size::new(width, height).err().map(|e| e.kind());
        assert_eq!(kind(1, 1), None);
        assert_eq!(kind(0, 1), Some(io::ErrorKind::InvalidInput));
        assert_eq!(kind(1, 0), Some(io::ErrorKind::InvalidInput));
        // The largest buffer whose bytes fit an `int32`.
        assert_eq!(kind(i32::MAX as u32 / 4, 1), None);
        assert_eq!(
            kind(i32::MAX as u32 / 4 + 1, 1),
            Some(io::ErrorKind::InvalidInput)
        );
        assert_eq!(kind(1 << 15, 1 << 14), Some(io::ErrorKind::InvalidInput));
        assert_eq!(kind(u32::MAX, 1), Some(io::ErrorKind::InvalidInput));
    }

    #[test]
    fn a_title_with_a_nul_character_is_refused_before_any_connection() {
        let error = Window::open("a\0b", 1, 1).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
