//! An X11 client for `t1`'s checks of XWayland, run in the guest. It opens
//! one window of 300 by 200 pixels on the display that `DISPLAY` names,
//! titled `x11-client`, of the class `x11-client`, and filled with
//! `0x3366cc`, and keeps it until the display hangs up. Like many X11 apps,
//! it doesn't name its process in `_NET_WM_PID`. With `<x> <y> <width>
//! <height>` as its arguments, it then opens an override-redirect window
//! there, as an app opens a menu, filled with `0xcc6633`. Once it has asked
//! X to map its windows, it prints `window <id>`, with the window's ID in
//! decimal, and `menu <id>` for the menu. Then it prints `key <code>
//! <state> <character>` for each key that reaches the window, with the
//! evdev code, which is X's keycode less 8, 1 for a press or 0 for a
//! release, and the Latin-1 character that the key types with no modifier by
//! the core protocol's rules, or `?`. It asks X for that once it has the
//! key, as X11 apps do. Once a button is released over the window, it exits.
//! When it can't connect, it says why, and exits with 2. It speaks X11
//! through `x11rb`'s own connection, which is Rust all the way down.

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
    let menu: Vec<u16> = (std::env::args().skip(1))
        .map(|number| number.parse().expect("a number"))
        .collect();
    let menu = (!menu.is_empty())
        .then(|| <[u16; 4]>::try_from(menu).expect("usage: x11-client [x y width height]"));
    let (connection, screen) = x11rb::connect(None).unwrap_or_else(|error| {
        eprintln!("x11-client: can't connect to the display: {error}");
        std::process::exit(2);
    });
    let root = connection.setup().roots[screen].root;
    let open = |[x, y, width, height]: [u16; 4], aux: &CreateWindowAux| {
        let window = connection.generate_id().unwrap();
        let [x, y] = [x, y].map(|at| i16::try_from(at).unwrap());
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                x,
                y,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                aux,
            )
            .unwrap();
        window
    };
    let events = EventMask::KEY_PRESS
        | EventMask::KEY_RELEASE
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE;
    let window = open(
        [0, 0, 300, 200],
        &CreateWindowAux::new()
            .background_pixel(0x0033_66cc)
            .event_mask(events),
    );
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
    // The menu maps after the window, so X stacks it over the window.
    let menu = menu.map(|place| {
        let aux = CreateWindowAux::new()
            .background_pixel(0x00cc_6633)
            .override_redirect(1);
        let menu = open(place, &aux);
        connection.map_window(menu).unwrap();
        menu
    });
    connection.flush().unwrap();
    println!("window {window}");
    if let Some(menu) = menu {
        println!("menu {menu}");
    }
    let say = |keycode: u8, state: u8| {
        let asked = connection.get_keyboard_mapping(keycode, 1).unwrap();
        // The keysym of a Latin-1 character is its number. A letter with no
        // second keysym beside it stands for its lowercase and its capital.
        let character = match asked.reply().unwrap().keysyms[..] {
            [keysym @ 0x20..=0xff, 0, ..] => {
                let letter = char::from_u32(keysym).unwrap();
                letter.to_lowercase().next().unwrap()
            }
            [keysym @ 0x20..=0xff, ..] => char::from_u32(keysym).unwrap(),
            _ => '?',
        };
        println!("key {} {state} {character}", keycode - 8);
    };
    while let Ok(event) = connection.wait_for_event() {
        match event {
            Event::KeyPress(key) => say(key.detail, 1),
            Event::KeyRelease(key) => say(key.detail, 0),
            Event::ButtonRelease(_) => return,
            _ => {}
        }
    }
}
