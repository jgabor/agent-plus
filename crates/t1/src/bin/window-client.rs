//! A Wayland client for `t1`'s compositor check, run in the guest. It opens
//! one window, asking for 1600 by 300 pixels, and fills it with
//! `t1::pattern`, at whatever size the compositor configures. It prints:
//!
//! - `shown <width> <height>`, once the compositor has drawn the window at
//!   the size it last configured, and given it the keyboard.
//! - `key <code> <state>` for each key it gets, with the evdev code.
//! - `button <code> <state> at <x> <y>` for each button it gets, where it
//!   last saw the pointer, in the window's own pixels.
//!
//! It ends once it has seen a key and a button released.

/// This runs only in the Linux guest.
#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    client::main();
}

#[cfg(target_os = "linux")]
mod client {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::fd::AsFd;
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::wl_buffer::WlBuffer;
    use wayland_client::protocol::wl_callback::{self, WlCallback};
    use wayland_client::protocol::wl_compositor::WlCompositor;
    use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
    use wayland_client::protocol::wl_pointer::{self, WlPointer};
    use wayland_client::protocol::wl_registry::WlRegistry;
    use wayland_client::protocol::wl_seat::WlSeat;
    use wayland_client::protocol::wl_shm::{self, WlShm};
    use wayland_client::protocol::wl_shm_pool::WlShmPool;
    use wayland_client::protocol::wl_surface::WlSurface;
    use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
    use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
    use wayland_protocols::xdg::shell::client::xdg_toplevel::{self, XdgToplevel};
    use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};

    /// The size the window asks for, wider than the screen.
    const ASKED: (i32, i32) = (1600, 300);

    #[derive(Default)]
    struct Client {
        /// The size of the last configure, where 0 leaves a side to the client.
        size: (i32, i32),
        /// The serial of a configure the client hasn't drawn for yet.
        configure: Option<u32>,
        /// The size the client last drew at.
        drawn: (i32, i32),
        /// The size of the last frame the compositor said it drew.
        shown: Option<(i32, i32)>,
        has_keyboard: bool,
        said_shown: bool,
        pointer: (f64, f64),
        key_released: bool,
        button_released: bool,
    }

    fn say(line: &str) {
        let mut stdout = std::io::stdout();
        // The init reads the whole line, so it goes out in one write.
        let _ = stdout.write_all(format!("{line}\n").as_bytes());
        let _ = stdout.flush();
    }

    pub fn main() {
        let connection = Connection::connect_to_env().expect("the compositor's socket");
        let (globals, mut queue) = registry_queue_init::<Client>(&connection).unwrap();
        let handle = queue.handle();
        let compositor: WlCompositor = globals.bind(&handle, 1..=6, ()).unwrap();
        let shm: WlShm = globals.bind(&handle, 1..=1, ()).unwrap();
        let wm_base: XdgWmBase = globals.bind(&handle, 1..=6, ()).unwrap();
        let _seat: WlSeat = globals.bind(&handle, 1..=9, ()).unwrap();
        let surface = compositor.create_surface(&handle, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &handle, ());
        let toplevel = xdg_surface.get_toplevel(&handle, ());
        toplevel.set_title("pattern".into());
        surface.commit();

        let mut client = Client::default();
        let mut buffers = Vec::new();
        while !(client.key_released && client.button_released) {
            queue.blocking_dispatch(&mut client).unwrap();
            if let Some(serial) = client.configure.take() {
                xdg_surface.ack_configure(serial);
                let width = if client.size.0 > 0 {
                    client.size.0
                } else {
                    ASKED.0
                };
                let height = if client.size.1 > 0 {
                    client.size.1
                } else {
                    ASKED.1
                };
                let buffer = draw(&shm, &handle, width, height);
                surface.attach(Some(&buffer), 0, 0);
                surface.damage_buffer(0, 0, width, height);
                surface.frame(&handle, (width, height));
                surface.commit();
                client.drawn = (width, height);
                // A buffer stays the client's until the window is gone.
                buffers.push(buffer);
            }
            if !client.said_shown && client.has_keyboard && client.shown == Some(client.drawn) {
                client.said_shown = true;
                say(&format!("shown {} {}", client.drawn.0, client.drawn.1));
            }
        }
    }

    /// A buffer of `width` by `height` that holds the pattern.
    fn draw(shm: &WlShm, handle: &QueueHandle<Client>, width: i32, height: i32) -> WlBuffer {
        let stride = width * 4;
        let mut pixels = Vec::new();
        for y in 0..height.unsigned_abs() {
            for x in 0..width.unsigned_abs() {
                pixels.extend(t1::pattern(x, y).to_le_bytes());
            }
        }
        let path = format!("/tmp/pool-{width}x{height}");
        // The compositor maps the pool to read it, which needs a file opened
        // to read too.
        let mut pool_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        pool_file.write_all(&pixels).unwrap();
        let pool = shm.create_pool(pool_file.as_fd(), stride * height, handle, ());
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            stride,
            wl_shm::Format::Xrgb8888,
            handle,
            (),
        );
        pool.destroy();
        buffer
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
                client.configure = Some(serial);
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
            if let xdg_toplevel::Event::Configure { width, height, .. } = event {
                client.size = (width, height);
            }
        }
    }

    impl Dispatch<WlCallback, (i32, i32)> for Client {
        fn event(
            client: &mut Self,
            _: &WlCallback,
            event: wl_callback::Event,
            size: &(i32, i32),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_callback::Event::Done { .. } = event {
                client.shown = Some(*size);
            }
        }
    }

    impl Dispatch<WlSeat, ()> for Client {
        fn event(
            _: &mut Self,
            seat: &WlSeat,
            event: <WlSeat as wayland_client::Proxy>::Event,
            _: &(),
            _: &Connection,
            handle: &QueueHandle<Self>,
        ) {
            if let wayland_client::protocol::wl_seat::Event::Capabilities { .. } = event {
                seat.get_keyboard(handle, ());
                seat.get_pointer(handle, ());
            }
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
                wl_keyboard::Event::Enter { .. } => client.has_keyboard = true,
                wl_keyboard::Event::Key { key, state, .. } => {
                    let pressed = state == WEnum::Value(wl_keyboard::KeyState::Pressed);
                    say(&format!("key {key} {}", u8::from(pressed)));
                    client.key_released |= !pressed;
                }
                _ => {}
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
            match event {
                wl_pointer::Event::Enter {
                    surface_x,
                    surface_y,
                    ..
                }
                | wl_pointer::Event::Motion {
                    surface_x,
                    surface_y,
                    ..
                } => client.pointer = (surface_x, surface_y),
                wl_pointer::Event::Button { button, state, .. } => {
                    let pressed = state == WEnum::Value(wl_pointer::ButtonState::Pressed);
                    let (x, y) = client.pointer;
                    say(&format!("button {button} {} at {x} {y}", u8::from(pressed)));
                    client.button_released |= !pressed;
                }
                _ => {}
            }
        }
    }

    delegate_noop!(Client: WlCompositor);
    delegate_noop!(Client: WlShmPool);
    delegate_noop!(Client: ignore WlShm);
    delegate_noop!(Client: ignore WlSurface);
    delegate_noop!(Client: ignore WlBuffer);
}
