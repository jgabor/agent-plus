//! A Wayland client for `t1`'s compositor checks, run in the guest. It opens
//! one window, asking for 1600 by 300 pixels, or for the width and the
//! height its two arguments give, and fills it with
//! `t1::pattern`, at whatever size the compositor configures. With
//! `inverted` as a third argument, it fills it with the pattern's inverse.
//! Its app ID is `window-client`, and its title is `pattern`, or `inverted`
//! for the inverse, or any other third argument, as it is. It speaks
//! Wayland through `wayrs-client`, as `ap`'s window does, which is Rust all
//! the way down. It prints:
//!
//! - `shown <width> <height>`, once the compositor has drawn the window at
//!   the size it last configured, and given it the keyboard.
//! - `key <code> <state>` for each key it gets, with the evdev code.
//! - `button <code> <state> at <x> <y>` for each button it gets, where it
//!   last saw the pointer, in the window's own pixels.
//!
//! Once it has seen a key and a button released, it closes its stdout, and
//! stops itself with `SIGSTOP`, which keeps its window until the machine
//! powers off. When the compositor asks it to close its window, it prints
//! `closed`, and exits.

/// This runs only in the Linux guest.
#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    client::main();
}

#[cfg(target_os = "linux")]
mod client {
    use std::ffi::CString;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::fd::{FromRawFd, OwnedFd};
    use wayrs_client::protocol::wl_buffer::WlBuffer;
    use wayrs_client::protocol::wl_compositor::WlCompositor;
    use wayrs_client::protocol::wl_keyboard::{self, WlKeyboard};
    use wayrs_client::protocol::wl_pointer::{self, WlPointer};
    use wayrs_client::protocol::wl_seat::{self, WlSeat};
    use wayrs_client::protocol::wl_shm::{self, WlShm};
    use wayrs_client::{Connection, EventCtx, IoMode};
    use wayrs_protocols::xdg_shell::xdg_surface;
    use wayrs_protocols::xdg_shell::xdg_toplevel;
    use wayrs_protocols::xdg_shell::xdg_wm_base::{self, XdgWmBase};

    /// The size the window asks for without arguments, wider than the
    /// screen.
    const ASKED: (i32, i32) = (1600, 300);

    /// The size the window asks for, whether it fills it with the
    /// pattern's inverse, and its title.
    fn asked() -> ((i32, i32), bool, CString) {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let number = |arg: &String| arg.parse().expect("a width and a height");
        let titled = |title: &str| CString::new(title).expect("a title with no NUL");
        match &args[..] {
            [] => (ASKED, false, titled("pattern")),
            [width, height] => ((number(width), number(height)), false, titled("pattern")),
            [width, height, inverted] if inverted == "inverted" => {
                ((number(width), number(height)), true, titled(inverted))
            }
            [width, height, title] => ((number(width), number(height)), false, titled(title)),
            _ => panic!("usage: window-client [width height [inverted | title]]"),
        }
    }

    #[derive(Default)]
    struct Client {
        /// The size of the last configure, where 0 leaves a side to the
        /// client.
        size: (i32, i32),
        /// The serial of a configure the client hasn't drawn for yet.
        configure: Option<u32>,
        /// The size of the last frame the compositor said it drew.
        shown: Option<(i32, i32)>,
        has_keyboard: bool,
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
        let mut connection = Connection::<Client>::connect().expect("the compositor's socket");
        connection.blocking_roundtrip().unwrap();
        let compositor: WlCompositor = connection.bind_singleton(1..=6).unwrap();
        let shm: WlShm = connection.bind_singleton(1..=1).unwrap();
        let wm_base = connection
            .bind_singleton_with_cb(1..=6, |ctx: EventCtx<Client, XdgWmBase>| {
                if let xdg_wm_base::Event::Ping(serial) = ctx.event {
                    ctx.proxy.pong(ctx.conn, serial);
                }
            })
            .unwrap();
        connection
            .bind_singleton_with_cb(1..=9, |ctx: EventCtx<Client, WlSeat>| {
                if let wl_seat::Event::Capabilities(_) = ctx.event {
                    ctx.proxy.get_keyboard_with_cb(ctx.conn, keyboard);
                    ctx.proxy.get_pointer_with_cb(ctx.conn, pointer);
                }
            })
            .unwrap();
        let surface = compositor.create_surface(&mut connection);
        let xdg_surface = wm_base.get_xdg_surface_with_cb(&mut connection, surface, |ctx| {
            if let xdg_surface::Event::Configure(serial) = ctx.event {
                ctx.state.configure = Some(serial);
            }
        });
        let toplevel = xdg_surface.get_toplevel_with_cb(&mut connection, |ctx| match ctx.event {
            xdg_toplevel::Event::Configure(configure) => {
                ctx.state.size = (configure.width, configure.height);
            }
            xdg_toplevel::Event::Close => {
                say("closed");
                std::process::exit(0);
            }
            _ => {}
        });
        let (asked, inverted, title) = asked();
        toplevel.set_title(&mut connection, title);
        toplevel.set_app_id(&mut connection, c"window-client".into());
        surface.commit(&mut connection);

        let mut client = Client::default();
        let (mut drawn, mut said_shown) = ((0, 0), false);
        while !(client.key_released && client.button_released) {
            connection.flush(IoMode::Blocking).unwrap();
            connection.recv_events(IoMode::Blocking).unwrap();
            connection.dispatch_events(&mut client);
            if let Some(serial) = client.configure.take() {
                xdg_surface.ack_configure(&mut connection, serial);
                let width = if client.size.0 > 0 {
                    client.size.0
                } else {
                    asked.0
                };
                let height = if client.size.1 > 0 {
                    client.size.1
                } else {
                    asked.1
                };
                let buffer = draw(&mut connection, shm, width, height, inverted);
                surface.attach(&mut connection, Some(buffer), 0, 0);
                surface.damage_buffer(&mut connection, 0, 0, width, height);
                surface.frame_with_cb(&mut connection, move |ctx| {
                    ctx.state.shown = Some((width, height));
                });
                surface.commit(&mut connection);
                drawn = (width, height);
            }
            if !said_shown && client.has_keyboard && client.shown == Some(drawn) {
                said_shown = true;
                say(&format!("shown {} {}", drawn.0, drawn.1));
            }
        }
        // The init reads stdout to its end, and then waits for the client to
        // stop, which tells it the client is done. Stopped, the client keeps
        // its window until the machine powers off, so that the screen the
        // host reads at the end still shows it.
        // SAFETY: descriptor 1 is stdout, which nothing writes to after this.
        drop(unsafe { OwnedFd::from_raw_fd(1) });
        // SAFETY: `raise` takes no pointer.
        unsafe { libc::raise(libc::SIGSTOP) };
    }

    /// A buffer of `width` by `height` that holds the pattern, or its
    /// inverse. It stays the client's until the client ends.
    fn draw(
        connection: &mut Connection<Client>,
        shm: WlShm,
        width: i32,
        height: i32,
        inverted: bool,
    ) -> WlBuffer {
        let stride = width * 4;
        let mask = if inverted { 0x00ff_ffff } else { 0 };
        let mut pixels = Vec::new();
        for y in 0..height.unsigned_abs() {
            for x in 0..width.unsigned_abs() {
                pixels.extend((t1::pattern(x, y) ^ mask).to_le_bytes());
            }
        }
        // The compositor maps the pool to read it, which needs a file opened
        // to read too.
        let mut pool_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(format!("/tmp/pool-{width}x{height}-{inverted}"))
            .unwrap();
        pool_file.write_all(&pixels).unwrap();
        let pool = shm.create_pool(connection, OwnedFd::from(pool_file), stride * height);
        let buffer = pool.create_buffer(
            connection,
            0,
            width,
            height,
            stride,
            wl_shm::Format::Xrgb8888,
        );
        pool.destroy(connection);
        buffer
    }

    fn keyboard(ctx: EventCtx<Client, WlKeyboard>) {
        match ctx.event {
            wl_keyboard::Event::Enter(_) => ctx.state.has_keyboard = true,
            wl_keyboard::Event::Key(key) => {
                let pressed = key.state == wl_keyboard::KeyState::Pressed;
                say(&format!("key {} {}", key.key, u8::from(pressed)));
                ctx.state.key_released |= !pressed;
            }
            _ => {}
        }
    }

    fn pointer(ctx: EventCtx<Client, WlPointer>) {
        match ctx.event {
            wl_pointer::Event::Enter(enter) => {
                ctx.state.pointer = (enter.surface_x.as_f64(), enter.surface_y.as_f64());
            }
            wl_pointer::Event::Motion(motion) => {
                ctx.state.pointer = (motion.surface_x.as_f64(), motion.surface_y.as_f64());
            }
            wl_pointer::Event::Button(button) => {
                let pressed = button.state == wl_pointer::ButtonState::Pressed;
                let (x, y) = ctx.state.pointer;
                say(&format!(
                    "button {} {} at {x} {y}",
                    button.button,
                    u8::from(pressed)
                ));
                ctx.state.button_released |= !pressed;
            }
            _ => {}
        }
    }
}
