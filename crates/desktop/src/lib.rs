//! What the guest's desktop compositor shares with the crates that `ap` is
//! built from.
//!
//! The compositor runs from an OS layer, which a merge has to publish again
//! when anything that the compositor is built from changes. So the compositor
//! uses no other crate here, and this one depends on none. It holds only what
//! the compositor uses. What only the other crates use belongs in them.

use std::os::fd::RawFd;

pub mod input;
pub mod png;
pub mod protocol;
pub mod screen;
pub mod text;

/// The name of the accessibility bus in the agent's runtime directory, which
/// the compositor serves beside its Wayland socket, and which
/// `AT_SPI_BUS_ADDRESS` names for each program that `launch` starts.
pub const ACCESSIBILITY_BUS: &str = "at-spi-bus";
/// The number of the X11 display that the compositor's XWayland serves,
/// which `DISPLAY` names.
pub const X11_DISPLAY: u32 = 0;
/// The descriptor that the compositor gets the socket of display
/// [`X11_DISPLAY`] as, from the init.
pub const X11_SOCKET_FD: RawFd = 3;
/// The name that Smithay runs XWayland by.
pub const XWAYLAND: &str = "Xwayland";
/// The directory that holds only [`XWAYLAND`], a link to the compositor,
/// which the compositor runs XWayland through, as it says.
pub const XWAYLAND_DIRECTORY: &str = "/run/ap-xwayland";
/// Where the init keeps the keymap of your keyboard layout, as XKB text,
/// which the compositor reads. Only root can write there.
pub const KEYMAP: &str = "/run/ap-keymap";
/// Where the init keeps the index, from 0, of the layout of [`KEYMAP`] that
/// you selected, and the mask of the keymap's modifiers that you have locked,
/// such as Num Lock, as decimal text with a space between them. The
/// compositor reads it with the keymap. With none there, the keymap's first
/// is selected, and nothing is locked. Only root can write there.
pub const LAYOUT: &str = "/run/ap-layout";
