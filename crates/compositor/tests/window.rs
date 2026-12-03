//! Test clients talk to the compositor on a socket of its own, with no
//! display on the host, and the init asks it about their windows.
#![cfg(target_os = "linux")]

mod common;

use common::{Compositor, SOCKET};
use guest::mcp::{self, Carried};
use guest::protocol::{ToCompositor, Window};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;
use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};

/// A client's window, which stays while this lives.
struct Opened {
    queue: EventQueue<Client>,
    client: Client,
    handle: QueueHandle<Client>,
    shm: WlShm,
    surface: WlSurface,
    xdg_surface: XdgSurface,
    /// The configure that the window hasn't acknowledged yet.
    serial: u32,
    toplevel: XdgToplevel,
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
        let shm: WlShm = globals.bind(&handle, 1..=1, ()).unwrap();
        let wm_base: XdgWmBase = globals.bind(&handle, 1..=6, ()).unwrap();
        let surface = wl_compositor.create_surface(&handle, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &handle, ());
        let toplevel = xdg_surface.get_toplevel(&handle, ());
        toplevel.set_title(title.into());
        if let Some(app_id) = app_id {
            toplevel.set_app_id(app_id.into());
        }
        surface.commit();
        let mut client = Client::default();
        let serial = loop {
            if let Some(serial) = client.configured {
                break serial;
            }
            queue.blocking_dispatch(&mut client).unwrap();
        };
        Self {
            queue,
            client,
            handle,
            shm,
            surface,
            xdg_surface,
            serial,
            toplevel,
        }
    }

    /// Shows a buffer of `width` by `height` pixels, each `pixel` as a
    /// little-endian XRGB number, from the file at `pool`. Returns once the
    /// compositor has handled it.
    fn show(&mut self, pool: &Path, width: i32, height: i32, pixel: u32) {
        self.xdg_surface.ack_configure(self.serial);
        let stride = width * 4;
        let size = stride * height;
        let mut pool_file = File::create_new(pool).unwrap();
        let pixels = pixel
            .to_le_bytes()
            .repeat(usize::try_from(width * height).unwrap());
        pool_file.write_all(&pixels).unwrap();
        let pool = self
            .shm
            .create_pool(pool_file.as_fd(), size, &self.handle, ());
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            stride,
            wl_shm::Format::Xrgb8888,
            &self.handle,
            (),
        );
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface.damage_buffer(0, 0, width, height);
        self.surface.commit();
        // The compositor handles a client's requests in order, so it has
        // handled the commit when it answers the round trip.
        self.queue.roundtrip(&mut self.client).unwrap();
    }

    /// Destroys the window. Returns once the compositor has handled it.
    fn close(mut self) {
        self.toplevel.destroy();
        self.xdg_surface.destroy();
        self.surface.destroy();
        self.queue.roundtrip(&mut self.client).unwrap();
    }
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
    let (mut init, theirs) = UnixStream::pair().unwrap();
    compositor.answer_init(theirs);
    request.write(&mut init).unwrap();
    mcp::compositor_answer(&mut init, request)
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
        mcp::compositor_answer(&mut init, ToCompositor::Capture(1)),
        Err("the compositor ended with no answer".to_owned())
    );

    // A closed window's ID names nothing, and the next window gets a new
    // one.
    tall.close();
    let mut next = Opened::new(&compositor, "next", None);
    next.show(&directory.join("next"), 4, 4, 0);
    let listed = ask(&compositor, ToCompositor::Windows);
    let Ok(Carried::Windows(listed)) = listed else {
        panic!("{listed:?}");
    };
    let ids: Vec<u32> = listed.iter().map(|window| window.id).collect();
    assert_eq!(ids, [1, 3]);
    assert_eq!(
        ask(&compositor, ToCompositor::Capture(2)),
        Err("no window has the ID 2".to_owned())
    );

    compositor.stop();
}

#[derive(Default)]
struct Client {
    configured: Option<u32>,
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
        _: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            client.configured = Some(serial);
        }
    }
}

delegate_noop!(Client: WlCompositor);
delegate_noop!(Client: WlShmPool);
delegate_noop!(Client: ignore WlShm);
delegate_noop!(Client: ignore WlSurface);
delegate_noop!(Client: ignore WlBuffer);
delegate_noop!(Client: ignore XdgToplevel);
