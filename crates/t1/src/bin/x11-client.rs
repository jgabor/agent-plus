//! An X11 client for `t1`'s checks of XWayland, run in the guest. It opens
//! one window of 300 by 200 pixels on the display that `DISPLAY` names,
//! titled `x11-client`, of the class `x11-client`, and keeps it until the
//! display hangs up. Like many X11 apps, it doesn't name its process in
//! `_NET_WM_PID`. Once it has asked X to map the window, it prints `window
//! <id>`, with the window's ID in decimal. Then it prints `key <code>
//! <state>` for each key that reaches the window, with the evdev code,
//! which is X's keycode less 8, and 1 for a press or 0 for a release. Once
//! a button is released over the window, it exits. When it can't connect,
//! it says why, and exits with 2. It speaks X11 through `x11rb`'s own
//! connection, which is Rust all the way down.

/// This runs only in the Linux guest.
#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        AtomEnum, ConnectionExt, CreateWindowAux, EventMask, PropMode, WindowClass,
    };
    use x11rb::wrapper::ConnectionExt as _;

    const NAME: &[u8] = b"x11-client";
    let (connection, screen) = x11rb::connect(None).unwrap_or_else(|error| {
        eprintln!("x11-client: can't connect to the display: {error}");
        std::process::exit(2);
    });
    let root = connection.setup().roots[screen].root;
    let window = connection.generate_id().unwrap();
    let events = EventMask::KEY_PRESS
        | EventMask::KEY_RELEASE
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE;
    connection
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            300,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .background_pixel(0x0033_66cc)
                .event_mask(events),
        )
        .unwrap();
    let atom = |name: &[u8]| {
        connection
            .intern_atom(false, name)
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let (net_wm_name, utf8) = (atom(b"_NET_WM_NAME"), atom(b"UTF8_STRING"));
    let set = |property, kind, value: &[u8]| {
        (connection.change_property8(PropMode::REPLACE, window, property, kind, value)).unwrap();
    };
    set(AtomEnum::WM_NAME.into(), AtomEnum::STRING.into(), NAME);
    set(net_wm_name, utf8, NAME);
    // The instance, then the class, each ending in a NUL.
    set(
        AtomEnum::WM_CLASS.into(),
        AtomEnum::STRING.into(),
        b"x11-client\0x11-client\0",
    );
    connection.map_window(window).unwrap();
    connection.flush().unwrap();
    println!("window {window}");
    while let Ok(event) = connection.wait_for_event() {
        match event {
            Event::KeyPress(key) => println!("key {} 1", key.detail - 8),
            Event::KeyRelease(key) => println!("key {} 0", key.detail - 8),
            Event::ButtonRelease(_) => return,
            _ => {}
        }
    }
}
