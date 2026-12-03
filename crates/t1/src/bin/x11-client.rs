//! An X11 client for `t1`'s check of XWayland, run in the guest. It opens
//! one window of 300 by 200 pixels on the display that `DISPLAY` names,
//! titled `x11-client`, of the class `x11-client`, with its process ID as
//! `_NET_WM_PID`, and keeps it until the display hangs up. It speaks X11
//! through `x11rb`'s own connection, which is Rust all the way down.

/// This runs only in the Linux guest.
#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ConnectionExt, CreateWindowAux, PropMode, WindowClass,
    };
    use x11rb::wrapper::ConnectionExt as _;

    const NAME: &[u8] = b"x11-client";
    let (connection, screen) = x11rb::connect(None).expect("the display that DISPLAY names");
    let root = connection.setup().roots[screen].root;
    let window = connection.generate_id().unwrap();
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
            &CreateWindowAux::new().background_pixel(0x0033_66cc),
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
    let (pid, net_wm_name, utf8) = (
        atom(b"_NET_WM_PID"),
        atom(b"_NET_WM_NAME"),
        atom(b"UTF8_STRING"),
    );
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
    (connection.change_property32(
        PropMode::REPLACE,
        window,
        pid,
        AtomEnum::CARDINAL,
        &[std::process::id()],
    ))
    .unwrap();
    connection.map_window(window).unwrap();
    connection.flush().unwrap();
    while connection.wait_for_event().is_ok() {}
}
