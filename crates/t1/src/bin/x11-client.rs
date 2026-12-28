//! An X11 client for `t1`'s checks of XWayland, run in the guest. It opens
//! one window of 300 by 200 pixels on the display that `DISPLAY` names,
//! titled `x11-client`, of the class `x11-client`, and filled with
//! `0x3366cc`, and keeps it until the display hangs up. Like some X11 apps,
//! it ends its title with a NUL, and puts another string after its class.
//! Like many, it doesn't name its process in `_NET_WM_PID`. With `<width>
//! <height>` after any menu arguments, it opens a second window of that size,
//! like the first but filled with `0x9933cc`. Once it has asked X to map its
//! windows, it prints `window <id>` for each window, with its ID in decimal.
//! With `grab` before its other arguments, it grabs the X server before it
//! opens its windows, and lets go only as it exits after a click, as old drag
//! code does.
//! When any `<x> <y> <width> <height>` arguments are given, it then waits
//! until its windows are mapped, opens an override-redirect window for each,
//! as an app opens a menu, the first filled with `0xcc6633` and the second
//! with `0x66cc33`, and prints `menu <id>` for each menu. When a client
//! message for a menu reaches it, it moves that menu to the x and y that the
//! message's data starts with, and raises it over the others if the number
//! after them isn't 0. It prints `key <code> <state> <character>` for each
//! key that reaches a window, with the evdev code, which is X's keycode less
//! 8, 1 for a press or 0 for a release, and the Latin-1 character that the
//! key types, alone or with Shift, by the core protocol's rules, or `?`. It
//! asks X for that once it has the key, as X11 apps do. Once a button is
//! released over a window, it prints `click <x> <y>`, counted from the
//! window's top left corner, and exits. When it can't connect, it says why,
//! and exits with 2. It speaks X11 through `x11rb`'s own connection, which is
//! Rust all the way down.

/// This runs only in the Linux guest.
#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        AtomEnum, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask, KeyButMask,
        KeyPressEvent, PropMode, StackMode, WindowClass,
    };
    use x11rb::wrapper::ConnectionExt as _;

    const NAME: &[u8] = b"x11-client\0";
    let mut args = std::env::args().skip(1).peekable();
    let grab = args.next_if(|arg| arg == "grab").is_some();
    let numbers: Vec<u16> = args
        .map(|number| number.parse().expect("a number"))
        .collect();
    let (menus, rest) = numbers.as_chunks::<4>();
    let second: Option<[u16; 2]> = rest.try_into().ok();
    assert!(
        menus.len() <= 2 && (second.is_some() || rest.is_empty()),
        "usage: x11-client [grab] [x y width height [x y width height]] [width height]"
    );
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
        | EventMask::BUTTON_RELEASE
        | EventMask::STRUCTURE_NOTIFY;
    let atom = |name: &[u8]| {
        connection
            .intern_atom(false, name)
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let (net_wm_name, utf8) = (atom(b"_NET_WM_NAME"), atom(b"UTF8_STRING"));
    if grab {
        connection.grab_server().unwrap();
    }
    let sizes = [[300, 200]].into_iter().chain(second);
    let windows: Vec<u32> = (sizes.zip([0x0033_66cc, 0x0099_33cc]))
        .map(|([width, height], color)| {
            let aux = CreateWindowAux::new()
                .background_pixel(color)
                .event_mask(events);
            let window = open([0, 0, width, height], &aux);
            let set = |property, kind, value: &[u8]| {
                (connection.change_property8(PropMode::REPLACE, window, property, kind, value))
                    .unwrap();
            };
            set(AtomEnum::WM_NAME.into(), AtomEnum::STRING.into(), NAME);
            set(net_wm_name, utf8, NAME);
            // The instance, the class, then one more, each ending in a NUL.
            set(
                AtomEnum::WM_CLASS.into(),
                AtomEnum::STRING.into(),
                b"instance\0x11-client\0more\0",
            );
            connection.map_window(window).unwrap();
            window
        })
        .collect();
    connection.flush().unwrap();
    for window in &windows {
        println!("window {window}");
    }
    if !menus.is_empty() {
        // The window manager has put each window in a frame by the time it
        // maps, so X stacks the menus, which open after them, over the frames.
        let mut waiting = windows.clone();
        while !waiting.is_empty() {
            if let Event::MapNotify(event) = connection.wait_for_event().unwrap() {
                waiting.retain(|id| *id != event.window);
            }
        }
    }
    // Each menu opens after the windows and the menu before it, so X stacks
    // it over them.
    let menus: Vec<u32> = (menus.iter().zip([0x00cc_6633, 0x0066_cc33]))
        .map(|(place, color)| {
            let aux = CreateWindowAux::new()
                .background_pixel(color)
                .override_redirect(1);
            let menu = open(*place, &aux);
            connection.map_window(menu).unwrap();
            menu
        })
        .collect();
    if !menus.is_empty() {
        connection.flush().unwrap();
    }
    for menu in &menus {
        println!("menu {menu}");
    }
    let say = |key: KeyPressEvent, state: u8| {
        let asked = connection.get_keyboard_mapping(key.detail, 1).unwrap();
        let shift = key.state.contains(KeyButMask::SHIFT);
        // The keysym of a Latin-1 character is its number. A letter with no
        // second keysym beside it stands for its lowercase and its capital.
        let character = match asked.reply().unwrap().keysyms[..] {
            [keysym @ 0x20..=0xff, 0, ..] => {
                let letter = char::from_u32(keysym).unwrap();
                match shift {
                    true => letter.to_uppercase().next().unwrap(),
                    false => letter.to_lowercase().next().unwrap(),
                }
            }
            [_, keysym @ 0x20..=0xff, ..] if shift => char::from_u32(keysym).unwrap(),
            [keysym @ 0x20..=0xff, ..] if !shift => char::from_u32(keysym).unwrap(),
            _ => '?',
        };
        println!("key {} {state} {character}", key.detail - 8);
    };
    while let Ok(event) = connection.wait_for_event() {
        match event {
            Event::KeyPress(key) => say(key, 1),
            Event::KeyRelease(key) => say(key, 0),
            Event::ButtonRelease(button) => {
                if grab {
                    connection.ungrab_server().unwrap();
                    connection.flush().unwrap();
                }
                println!("click {} {}", button.event_x, button.event_y);
                return;
            }
            Event::ClientMessage(message) if menus.contains(&message.window) => {
                let [x, y, raise, ..] = message.data.as_data32();
                let [x, y] = [x, y].map(|at| i32::try_from(at).unwrap());
                let mut to = ConfigureWindowAux::new().x(x).y(y);
                if raise != 0 {
                    to = to.stack_mode(StackMode::ABOVE);
                }
                connection.configure_window(message.window, &to).unwrap();
                connection.flush().unwrap();
            }
            _ => {}
        }
    }
}
