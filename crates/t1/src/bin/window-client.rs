//! A Wayland client for `t1`'s compositor checks, run in the guest. It opens
//! one window, asking for 1600 by 300 pixels, or for the width and the
//! height its two arguments give, and fills it with
//! `t1::pattern`, at whatever size the compositor configures. With
//! `inverted` as a third argument, it fills it with the pattern's inverse.
//! Its app ID is `window-client`, and its title is `pattern`, or `inverted`
//! for the inverse, or any other third argument, as it is. With `popup <x>
//! <y> <width> <height>` as its arguments, it asks for the default size, and
//! once it has said `shown`, it opens a popup of `width` by `height` at the
//! window's top left corner, filled with the pattern's inverse. Once the
//! compositor has drawn the popup, it moves the popup to `x` and `y` of the
//! window. With `grow <width> <height>` as its arguments, it asks for the
//! default size, and once it has said `shown`, it asks for `width` by
//! `height` instead, and draws at that size each side that the compositor
//! leaves to it. It speaks Wayland through `wayrs-client`, as `ap`'s window
//! does, which is Rust all the way down. It prints:
//!
//! - `shown <width> <height>`, once the compositor has drawn the window at
//!   the size it last configured, and given it the keyboard, and again once
//!   it has grown.
//! - `active` or `inactive` each time the compositor says that the window
//!   has become so once the client has said `shown`.
//! - `configure <width> <height>` for each configure once it has grown,
//!   with 0 for a side the compositor leaves to it.
//! - `key <code> <state> <keysym>` for each key it gets, with the evdev
//!   code, and the keysym that the key types with no modifier under the
//!   keymap the client last got, in the layout of it last selected: a
//!   letter or a digit of Latin-1 as itself, `Escape`, `Control_L`, and
//!   `ISO_Level3_Shift` as their numbers, another keysym as XKB text gives
//!   it, or `?`. While modifiers are locked, such as Num Lock, ` locked
//!   <mask>` follows, as the compositor last gave their mask.
//! - `keymap <layout>` for each keymap it gets once it has said `shown`,
//!   with the name of the keymap's first layout, which a keymap starts at.
//! - `layout <layout>` each time the compositor selects another layout of
//!   the keymap once the client has said `shown`, with that layout's name.
//! - `button <code> <state> at <x> <y>` for each button it gets, where it
//!   last saw the pointer, in the window's own pixels.
//! - `popup <x> <y> <width> <height>` each time the compositor has drawn
//!   the popup where it last configured it, with that place and size.
//!
//! Once it has seen a key and a button released, has said `popup` twice, or
//! has said `shown` once it has grown, it closes its stdout, and stops
//! itself with `SIGSTOP`, which keeps its window until the machine powers
//! off. When the compositor asks it to close its window, it prints `closed`,
//! and exits.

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
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::mem;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::fs::FileExt;
    use wayrs_client::protocol::wl_buffer::WlBuffer;
    use wayrs_client::protocol::wl_compositor::WlCompositor;
    use wayrs_client::protocol::wl_keyboard::{self, WlKeyboard};
    use wayrs_client::protocol::wl_pointer::{self, WlPointer};
    use wayrs_client::protocol::wl_seat::{self, WlSeat};
    use wayrs_client::protocol::wl_shm::{self, WlShm};
    use wayrs_client::protocol::wl_surface::WlSurface;
    use wayrs_client::{Connection, EventCtx, IoMode};
    use wayrs_protocols::xdg_shell::xdg_popup::{self, XdgPopup};
    use wayrs_protocols::xdg_shell::xdg_positioner::{self, XdgPositioner};
    use wayrs_protocols::xdg_shell::xdg_surface::{self, XdgSurface};
    use wayrs_protocols::xdg_shell::xdg_toplevel;
    use wayrs_protocols::xdg_shell::xdg_wm_base::{self, XdgWmBase};

    /// The size the window asks for without arguments, wider than the
    /// screen.
    const ASKED: (i32, i32) = (1600, 300);

    /// What the client was asked for.
    struct Asked {
        /// The size the window asks for.
        size: (i32, i32),
        /// Whether it fills the window with the pattern's inverse.
        inverted: bool,
        title: CString,
        /// Where the popup moves to, and its size, when it opens one.
        popup: Option<[i32; 4]>,
        /// The size the window asks for once it has said `shown`, when it
        /// grows.
        grown: Option<(i32, i32)>,
    }

    fn asked() -> Asked {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let number = |arg: &String| arg.parse().expect("a number");
        let titled = |title: &str| CString::new(title).expect("a title with no NUL");
        let window = |size, inverted, title| Asked {
            size,
            inverted,
            title: titled(title),
            popup: None,
            grown: None,
        };
        match &args[..] {
            [] => window(ASKED, false, "pattern"),
            [width, height] => window((number(width), number(height)), false, "pattern"),
            [grow, width, height] if grow == "grow" => Asked {
                grown: Some((number(width), number(height))),
                ..window(ASKED, false, "pattern")
            },
            [width, height, inverted] if inverted == "inverted" => {
                window((number(width), number(height)), true, inverted)
            }
            [width, height, title] => window((number(width), number(height)), false, title),
            [popup, place @ ..] if popup == "popup" && place.len() == 4 => Asked {
                popup: Some([0, 1, 2, 3].map(|at| number(&place[at]))),
                ..window(ASKED, false, "pattern")
            },
            _ => panic!(
                "usage: window-client [width height [inverted | title] | popup x y width height \
                 | grow width height]"
            ),
        }
    }

    /// The client's popup.
    struct Popup {
        surface: WlSurface,
        xdg_surface: XdgSurface,
        popup: XdgPopup,
        /// Whether it has a buffer.
        drawn: bool,
        /// Whether it has asked to move.
        moved: bool,
    }

    /// A positioner that puts a popup of `width` by `height` with its top
    /// left corner at `x` and `y` of its parent.
    fn positioner(
        connection: &mut Connection<Client>,
        wm_base: XdgWmBase,
        [x, y, width, height]: [i32; 4],
    ) -> XdgPositioner {
        let positioner = wm_base.create_positioner(connection);
        positioner.set_size(connection, width, height);
        positioner.set_anchor_rect(connection, x, y, 1, 1);
        positioner.set_anchor(connection, xdg_positioner::Anchor::TopLeft);
        positioner.set_gravity(connection, xdg_positioner::Gravity::BottomRight);
        positioner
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
        /// Whether the compositor last said that the window is active.
        active: bool,
        /// The keymap the compositor last gave the keyboard, as XKB text.
        keymap: String,
        /// The layout of the keymap that the compositor last selected, by
        /// its index from 0.
        layout: u32,
        /// The mask of the modifiers that the compositor last said are locked.
        locked: u32,
        /// Whether the client has said `shown` at the size it asks for now.
        said_shown: bool,
        pointer: (f64, f64),
        key_released: bool,
        button_released: bool,
        /// Where the compositor last configured the popup, and its size.
        popup: (i32, i32, i32, i32),
        /// The serial of a configure of the popup that the client hasn't
        /// drawn for yet.
        popup_configure: Option<u32>,
        /// The place and size of the popup when the compositor last said it
        /// drew it, until it is read.
        popup_shown: Option<(i32, i32, i32, i32)>,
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
                let activated = u32::from(xdg_toplevel::State::Activated).to_ne_bytes();
                let (states, _) = configure.states.as_chunks();
                let active = states.contains(&activated);
                if active != ctx.state.active && ctx.state.said_shown {
                    say(if active { "active" } else { "inactive" });
                }
                ctx.state.active = active;
            }
            xdg_toplevel::Event::Close => {
                say("closed");
                std::process::exit(0);
            }
            _ => {}
        });
        let asked = asked();
        let inverted = asked.inverted;
        toplevel.set_title(&mut connection, asked.title);
        toplevel.set_app_id(&mut connection, c"window-client".into());
        surface.commit(&mut connection);

        let mut client = Client::default();
        let mut drawn = (0, 0);
        // The size the window asks for now, and whether it has grown.
        let (mut asking, mut grew) = (asked.size, false);
        let mut popup: Option<Popup> = None;
        while !(client.key_released && client.button_released) {
            connection.flush(IoMode::Blocking).unwrap();
            connection.recv_events(IoMode::Blocking).unwrap();
            connection.dispatch_events(&mut client);
            if let Some(serial) = client.configure.take() {
                xdg_surface.ack_configure(&mut connection, serial);
                if grew {
                    say(&format!("configure {} {}", client.size.0, client.size.1));
                }
                let size = sized(client.size, asking);
                if size == drawn {
                    // Only the window's state changed, which it draws alike.
                    surface.commit(&mut connection);
                } else {
                    drawn = size;
                    show(&mut connection, shm, surface, drawn, inverted);
                }
            }
            if !client.said_shown && client.has_keyboard && client.shown == Some(drawn) {
                client.said_shown = true;
                say(&format!("shown {} {}", drawn.0, drawn.1));
                if grew {
                    break;
                }
                if let Some(grown) = asked.grown {
                    // It says `shown` again once it is drawn at its new size.
                    (asking, grew, client.said_shown) = (grown, true, false);
                    drawn = sized(client.size, asking);
                    show(&mut connection, shm, surface, drawn, inverted);
                }
                if let Some([.., width, height]) = asked.popup {
                    let at = positioner(&mut connection, wm_base, [0, 0, width, height]);
                    popup = Some(open(&mut connection, compositor, wm_base, xdg_surface, at));
                }
            }
            if let (Some(serial), Some(popup)) = (client.popup_configure.take(), &mut popup) {
                popup.xdg_surface.ack_configure(&mut connection, serial);
                let (surface, place @ (_, _, width, height)) = (popup.surface, client.popup);
                if !popup.drawn {
                    let buffer = draw(&mut connection, shm, width, height, true);
                    surface.attach(&mut connection, Some(buffer), 0, 0);
                    surface.damage_buffer(&mut connection, 0, 0, width, height);
                    popup.drawn = true;
                }
                surface.frame_with_cb(&mut connection, move |ctx| {
                    ctx.state.popup_shown = Some(place);
                });
                surface.commit(&mut connection);
            }
            if let (Some((x, y, width, height)), Some(popup)) =
                (client.popup_shown.take(), &mut popup)
            {
                say(&format!("popup {x} {y} {width} {height}"));
                let (Some(to), false) = (asked.popup, popup.moved) else {
                    break;
                };
                let to = positioner(&mut connection, wm_base, to);
                popup.popup.reposition(&mut connection, to, 1);
                popup.moved = true;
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

    /// The size the compositor last `configured`, with the size the window is
    /// `asking` for on a side of 0, which the compositor leaves to it.
    fn sized(configured: (i32, i32), asking: (i32, i32)) -> (i32, i32) {
        let side = |configured: i32, asking: i32| if configured > 0 { configured } else { asking };
        (side(configured.0, asking.0), side(configured.1, asking.1))
    }

    /// Draws the window at `width` by `height`.
    fn show(
        connection: &mut Connection<Client>,
        shm: WlShm,
        surface: WlSurface,
        (width, height): (i32, i32),
        inverted: bool,
    ) {
        let buffer = draw(connection, shm, width, height, inverted);
        surface.attach(connection, Some(buffer), 0, 0);
        surface.damage_buffer(connection, 0, 0, width, height);
        surface.frame_with_cb(connection, move |ctx| {
            ctx.state.shown = Some((width, height));
        });
        surface.commit(connection);
    }

    /// Opens a popup of `parent`, which `positioner` places, with no buffer
    /// yet.
    fn open(
        connection: &mut Connection<Client>,
        compositor: WlCompositor,
        wm_base: XdgWmBase,
        parent: XdgSurface,
        positioner: XdgPositioner,
    ) -> Popup {
        let surface = compositor.create_surface(connection);
        let xdg_surface = wm_base.get_xdg_surface_with_cb(connection, surface, |ctx| {
            if let xdg_surface::Event::Configure(serial) = ctx.event {
                ctx.state.popup_configure = Some(serial);
            }
        });
        let popup = xdg_surface.get_popup_with_cb(connection, Some(parent), positioner, |ctx| {
            if let xdg_popup::Event::Configure(configure) = ctx.event {
                let size = (configure.width, configure.height);
                ctx.state.popup = (configure.x, configure.y, size.0, size.1);
            }
        });
        surface.commit(connection);
        Popup {
            surface,
            xdg_surface,
            popup,
            drawn: false,
            moved: false,
        }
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
            wl_keyboard::Event::Keymap(keymap) => {
                let mut text = vec![0; keymap.size as usize];
                File::from(keymap.fd).read_exact_at(&mut text, 0).unwrap();
                let text = String::from_utf8(text).unwrap();
                ctx.state.keymap = text.trim_end_matches('\0').to_owned();
                ctx.state.layout = 0;
                if ctx.state.said_shown {
                    say(&format!("keymap {}", layout(&ctx.state.keymap, 0)));
                }
            }
            wl_keyboard::Event::Modifiers(modifiers) => {
                ctx.state.locked = modifiers.mods_locked;
                let before = mem::replace(&mut ctx.state.layout, modifiers.group);
                if ctx.state.said_shown && modifiers.group != before {
                    say(&format!(
                        "layout {}",
                        layout(&ctx.state.keymap, modifiers.group)
                    ));
                }
            }
            wl_keyboard::Event::Key(key) => {
                let pressed = key.state == wl_keyboard::KeyState::Pressed;
                let keysym = keysym(&ctx.state.keymap, key.key, ctx.state.layout)
                    .unwrap_or_else(|| "?".into());
                let locked = match ctx.state.locked {
                    0 => String::new(),
                    mask => format!(" locked {mask}"),
                };
                say(&format!(
                    "key {} {} {keysym}{locked}",
                    key.key,
                    u8::from(pressed)
                ));
                ctx.state.key_released |= !pressed;
            }
            _ => {}
        }
    }

    /// The name of the layout at `index`, from 0, in `keymap`, as XKB text
    /// names it in `name[Group1]=`, or in `name[1]=`, as libxkbcommon 1.12
    /// and later write it.
    fn layout(keymap: &str, index: u32) -> &str {
        let group = (index + 1).to_string();
        let named = keymap.lines().find_map(|line| {
            let (named, name) = line.trim().strip_prefix("name[")?.split_once("]=")?;
            let named = named.strip_prefix("Group").unwrap_or(named);
            (named == group).then(|| name.trim_end_matches(';').trim_matches('"'))
        });
        named.unwrap_or("?")
    }

    /// The keysyms other than ASCII letters and digits that keys type with no
    /// modifier in the checks that run this, by the names that
    /// libxkbcommon before 1.12 gives them in XKB text, and the numbers
    /// that later versions give.
    const NUMBERED: [(&str, &str); 6] = [
        ("Escape", "0xff1b"),
        ("Control_L", "0xffe3"),
        ("ISO_Level3_Shift", "0xfe03"),
        ("odiaeresis", "0xf6"),
        ("udiaeresis", "0xfc"),
        ("ssharp", "0xdf"),
    ];

    /// The keysym that the key with the evdev code `code` types with no
    /// modifier in the layout at `layout`, from 0, of `keymap`: the first in
    /// the key's list of symbols for that layout. A list that `symbols[2]=`
    /// names counts, and the bracket of that name doesn't. A key with fewer
    /// lists than that wraps around to its first, as XKB does. XKB text
    /// gives a keysym as a number, as libxkbcommon 1.12 and later write it,
    /// or by its name, as earlier versions do. A letter or a digit of Latin-1
    /// is its own character, and a name in [`NUMBERED`] is its number, so that
    /// either form gives the same.
    fn keysym(keymap: &str, code: u32, layout: u32) -> Option<String> {
        let keysym = named_keysym(keymap, code, layout)?;
        let keysym = (NUMBERED.iter())
            .find(|(name, _)| *name == keysym)
            .map_or(keysym, |(_, number)| number);
        let number = keysym
            .strip_prefix("0x")
            .map(|hex| u32::from_str_radix(hex, 16));
        match number.and_then(Result::ok).and_then(char::from_u32) {
            Some(character @ ..='\u{ff}') if character.is_alphanumeric() => {
                Some(character.to_string())
            }
            _ => Some(keysym.to_owned()),
        }
    }

    /// The keysym that [`keysym`] finds, as XKB text gives it.
    fn named_keysym(keymap: &str, code: u32, layout: u32) -> Option<&str> {
        let code = format!("= {};", code + 8);
        let name = keymap.lines().find_map(|line| {
            let name = line.trim().strip_suffix(&code)?.trim();
            name.strip_prefix('<')?.strip_suffix('>')
        })?;
        let mut rest = &keymap[keymap.find(&format!("key <{name}>"))?..];
        rest = &rest[..rest.find("};")?];
        let (mut lists, mut actions) = (Vec::new(), false);
        while let Some(open) = rest.find('[') {
            let close = open + rest[open..].find(']')?;
            let (before, inside) = (&rest[..open], &rest[open + 1..close]);
            rest = &rest[close + 1..];
            if rest.starts_with('=') {
                // A group's number names the list after it, which may hold
                // the key's actions, and not its keysyms.
                actions = before.trim_end().ends_with("actions");
            } else if !mem::take(&mut actions) {
                lists.push(inside);
            }
        }
        let list = lists.get(layout as usize % lists.len().max(1))?;
        list.split(',').next().map(str::trim)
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

    #[cfg(test)]
    mod tests {
        use super::keysym;

        /// Lines of the German keymap as libxkbcommon 1.6 writes it, with
        /// its keysyms by their names: those of the keys that
        /// `desktop_window.rs` presses.
        const NAMES: &str = r#"xkb_keymap {
xkb_keycodes "(unnamed)" {
	minimum = 8;
	maximum = 708;
	<ESC>                = 9;
	<AD01>               = 24;
	<AD06>               = 29;
	<LCTL>               = 37;
	<AB01>               = 52;
	<LVL3>               = 92;
	alias <LatQ>         = <AD01>;
};

xkb_symbols "(unnamed)" {
	name[Group1]="German";

	key <ESC>                {	[          Escape ] };
	key <AD01>               {	[               q,               Q,              at,     Greek_OMEGA ] };
	key <AD06>               {	[               z,               Z,       leftarrow,             yen ] };
	key <LCTL>               {	[       Control_L ] };
	key <AB01>               {	[               y,               Y,  guillemetright,           U203A ] };
	key <LVL3>               {	[ ISO_Level3_Shift ] };
};

};
"#;

        /// The lines of the same keys as libxkbcommon 1.13 writes them,
        /// with its keysyms as numbers.
        const NUMBERS: &str = r#"xkb_keymap {
xkb_keycodes "evdev_aliases(qwertz)" {
	minimum = 8;
	maximum = 709;
	<ESC> = 9;
	<AD01> = 24;
	<AD06> = 29;
	<LCTL> = 37;
	<AB01> = 52;
	<LVL3> = 92;
	alias <LatQ> = <AD01>;
};

xkb_symbols "pc_de_inet(evdev)" {
	name[1]="German";

	key <ESC> {	[ 0xff1b ] };
	key <AD01> {	[ 0x71, 0x51, 0x40, 0x7d9 ] };
	key <AD06> {	[ 0x7a, 0x5a, 0x8fb, 0xa5 ] };
	key <LCTL> {	[ 0xffe3 ] };
	key <AB01> {	[ 0x79, 0x59, 0xbb, 0x100203a ] };
	key <LVL3> {	[ 0xfe03 ] };
};

};
"#;

        #[test]
        fn a_key_gives_the_same_keysym_whether_the_keymap_names_it_or_numbers_it() {
            for (code, expected) in [
                (1, "0xff1b"),
                (16, "q"),
                (21, "z"),
                (29, "0xffe3"),
                (44, "y"),
                (84, "0xfe03"),
            ] {
                for (form, keymap) in [("names", NAMES), ("numbers", NUMBERS)] {
                    let keysym = keysym(keymap, code, 0);
                    assert_eq!(keysym.as_deref(), Some(expected), "{code} with {form}");
                }
            }
        }

        /// The lines of a keymap of two layouts, US English and German, as
        /// libxkbcommon 1.13 writes them, of keys that each has, and of one
        /// that only the first has.
        const TWO: &str = r#"xkb_keymap {
xkb_keycodes "evdev_aliases(qwerty)" {
	<ESC> = 9;
	<AD06> = 29;
	<AB01> = 52;
};

xkb_types "complete" {
	type "ONE_LEVEL" {
		level_name[1]= "Any";
	};
};

xkb_symbols "pc_us_de_2_inet(evdev)" {
	name[1]="English (US)";
	name[2]="German";

	key <ESC> {	[ 0xff1b ] };
	key <AD06> {
		symbols[1]= [ 0x79, 0x59 ],
		actions[1]= [ NoAction(), NoAction() ],
		symbols[2]= [ 0x7a, 0x5a, 0x8fb, 0xa5 ]
	};
	key <AB01> {
		type[2]= "FOUR_LEVEL",
		symbols[1]= [ 0x7a, 0x5a ],
		symbols[2]= [ 0x79, 0x59, 0xbb, 0x100203a ]
	};
};

};
"#;

        #[test]
        fn a_key_gives_its_keysym_in_the_layout_selected() {
            for (layout, name, expected) in [
                (0, "English (US)", ["0xff1b", "y", "z"]),
                (1, "German", ["0xff1b", "z", "y"]),
            ] {
                assert_eq!(super::layout(TWO, layout), name);
                for (code, expected) in [1, 21, 44].into_iter().zip(expected) {
                    let keysym = keysym(TWO, code, layout);
                    assert_eq!(keysym.as_deref(), Some(expected), "{code} in {name}");
                }
            }
            assert_eq!(super::layout(NAMES, 0), "German");
            assert_eq!(super::layout(TWO, 2), "?");
        }
    }
}
