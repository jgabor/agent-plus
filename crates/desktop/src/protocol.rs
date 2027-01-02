//! The messages between the guest's init and the desktop's compositor, and the
//! frames that carry them. `guest::protocol`'s messages between the host and
//! the guest take the same frames, and that module says how a frame is made.
//!
//! The init asks the desktop's compositor for what only it knows with a
//! [`ToCompositor`], on a connection of its own to the desktop's Wayland
//! socket. The compositor answers on the same connection, with a
//! [`FromCompositor::Window`] for each window, a [`FromCompositor::Png`] for
//! each part of a window's PNG, or a [`FromCompositor::Tree`] for each part of
//! a window's UI tree, then [`FromCompositor::Done`], or with
//! [`FromCompositor::Refused`]. A request that changes a window, acts on one of
//! its elements, types text, or waits for a window to open, ends with
//! [`FromCompositor::Done`] once the screen settles, or with
//! [`FromCompositor::Unsettled`] at the time limit, after a
//! [`FromCompositor::Opened`] for the window that opened.

use std::io::{self, Read, Write};
use std::time::Duration;

/// The largest body either side reads or writes.
pub const MAX_BODY: usize = 64 * 1024;
/// The most output one frame carries. Half a body leaves room for the tag.
pub const MAX_OUTPUT: usize = MAX_BODY / 2;
/// The most bytes of key names or of text that one computer-use request
/// carries.
pub const MAX_TEXT: usize = 4096;
/// How long the compositor waits for the first window of a program that the
/// init launched.
pub const LAUNCH_WAIT: Duration = Duration::from_secs(10);

/// The one tag whose body may pass [`MAX_BODY`], and the most bytes that such
/// a body holds.
pub type Longer = (u8, usize);

// The tags that `guest::protocol`'s messages take too.
pub const PNG: u8 = 18;
pub const DONE: u8 = 19;
pub const REFUSED: u8 = 20;
pub const UNSETTLED: u8 = 22;
pub const KEYMAP: u8 = 34;

const WINDOWS: u8 = 23;
const CAPTURE: u8 = 24;
const WINDOW: u8 = 25;
const FOCUS: u8 = 26;
const MOVE: u8 = 27;
const CLOSE: u8 = 28;
const LAUNCHED: u8 = 29;
const OPENED: u8 = 30;
const UI_TREE: u8 = 31;
const UI_ACT: u8 = 32;
const TREE: u8 = 33;
const TYPE_TEXT: u8 = 44;

/// Why a frame was refused. The stream can't be trusted after any of these.
#[derive(Debug)]
pub enum ProtocolError {
    Io(io::Error),
    TooLarge(usize),
    UnknownTag(u8),
    Malformed,
}

impl From<io::Error> for ProtocolError {
    fn from(error: io::Error) -> ProtocolError {
        ProtocolError::Io(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Point {
    pub x: u16,
    pub y: u16,
}

/// What the init asks the desktop's compositor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToCompositor {
    /// Lists the windows.
    Windows,
    /// Captures the window with this ID as a PNG.
    Capture(u32),
    /// Raises the window with this ID, and gives it the keyboard.
    Focus(u32),
    /// Moves the window with the ID `window` so its top left corner is at
    /// `to`, and asks it to take `size`, a width and a height of at least 1
    /// each, when one is given.
    Move {
        window: u32,
        to: Point,
        size: Option<(u16, u16)>,
    },
    /// Asks the window with this ID to close.
    Close(u32),
    /// The init started a program in the process group with this ID, and
    /// waits for the first window that a process in that group opens, for
    /// [`LAUNCH_WAIT`] at most.
    Launched(u32),
    /// Reads the UI tree of the window with this ID, as JSON.
    UiTree(u32),
    /// Asks the element with the ID `element`, in the UI tree of the window
    /// with the ID `window`, to take its action named `action`. Each text
    /// is at most [`MAX_TEXT`] bytes, with no NUL.
    UiAct {
        window: u32,
        element: String,
        action: String,
    },
    /// Takes the keymap that the init keeps at [`crate::KEYMAP`]
    /// again, or the default layout when there is none there, and selects
    /// the layout of it that the init keeps at [`crate::LAYOUT`], with the
    /// locks kept there, or its first when there is none there.
    Keymap,
    /// Types this text, of at most [`MAX_TEXT`] bytes, with no NUL, whatever
    /// keys the keyboard layout has. A line feed is the Return key, and a tab
    /// the Tab key.
    Type(String),
}

/// What the desktop's compositor answers the init. It runs as `agent`, so
/// the init checks each value it reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromCompositor {
    /// One of the windows that [`ToCompositor::Windows`] asked for, in
    /// order.
    Window(Window),
    /// A part of the PNG that [`ToCompositor::Capture`] asked for, in order.
    Png(Vec<u8>),
    /// A part of the JSON that [`ToCompositor::UiTree`] asked for, in
    /// order.
    Tree(Vec<u8>),
    /// The ID of the window that [`ToCompositor::Launched`] waited for.
    Opened(u32),
    /// The answer is whole, and the screen settled, if the request waits
    /// for it to.
    Done,
    /// The request was carried out, and the screen was still changing when
    /// the time limit passed.
    Unsettled,
    /// The request wasn't carried out, for this reason.
    Refused(Vec<u8>),
}

/// A window, as the compositor lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    /// What names the window for as long as the compositor runs.
    pub id: u32,
    /// Its title, empty when it has none. At most [`MAX_TEXT`] bytes, with
    /// no NUL.
    pub title: String,
    /// The ID of the app that drew it, empty when it gave none. At most
    /// [`MAX_TEXT`] bytes, with no NUL.
    pub app_id: String,
    /// Where its top left corner is on the screen.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Whether it has the keyboard.
    pub focused: bool,
}

/// The bytes of a [`Window`] before its title.
const WINDOW_FIELDS: usize = 21;

impl Window {
    /// The ID, the position, and the size, each a little-endian 32-bit
    /// number, whether it has the keyboard as a byte of 0 or 1, then the
    /// title, a NUL, and the app's ID, each UTF-8.
    fn payload(&self) -> Result<Vec<u8>, ProtocolError> {
        check_texts([&self.title, &self.app_id])?;
        let mut payload =
            Vec::with_capacity(WINDOW_FIELDS + 1 + self.title.len() + self.app_id.len());
        payload.extend(self.id.to_le_bytes());
        payload.extend(self.x.to_le_bytes());
        payload.extend(self.y.to_le_bytes());
        payload.extend(self.width.to_le_bytes());
        payload.extend(self.height.to_le_bytes());
        payload.push(u8::from(self.focused));
        payload.extend(self.title.as_bytes());
        payload.push(0);
        payload.extend(self.app_id.as_bytes());
        Ok(payload)
    }

    /// Reads what [`Window::payload`] writes, and nothing else.
    fn read(payload: &[u8]) -> Result<Window, ProtocolError> {
        let (fields, texts) = payload
            .split_first_chunk::<WINDOW_FIELDS>()
            .ok_or(ProtocolError::Malformed)?;
        let number = |at: usize| [fields[at], fields[at + 1], fields[at + 2], fields[at + 3]];
        let focused = match fields[20] {
            0 => false,
            1 => true,
            _ => return Err(ProtocolError::Malformed),
        };
        let mut texts = texts.split(|byte| *byte == 0);
        let (Some(title), Some(app_id), None) = (texts.next(), texts.next(), texts.next()) else {
            return Err(ProtocolError::Malformed);
        };
        Ok(Window {
            id: u32::from_le_bytes(number(0)),
            x: i32::from_le_bytes(number(4)),
            y: i32::from_le_bytes(number(8)),
            width: u32::from_le_bytes(number(12)),
            height: u32::from_le_bytes(number(16)),
            focused,
            title: read_text(title)?,
            app_id: read_text(app_id)?,
        })
    }
}

impl ToCompositor {
    /// Reads one message, or `None` if the stream ended between frames.
    pub fn read(reader: &mut impl Read) -> Result<Option<ToCompositor>, ProtocolError> {
        let Some(body) = read_body(reader, None)? else {
            return Ok(None);
        };
        let (tag, payload) = body.split_first().ok_or(ProtocolError::Malformed)?;
        let id = || read_id(payload);
        Ok(Some(match *tag {
            WINDOWS if payload.is_empty() => ToCompositor::Windows,
            WINDOWS => return Err(ProtocolError::Malformed),
            CAPTURE => ToCompositor::Capture(id()?),
            FOCUS => ToCompositor::Focus(id()?),
            CLOSE => ToCompositor::Close(id()?),
            LAUNCHED => ToCompositor::Launched(id()?),
            UI_TREE => ToCompositor::UiTree(id()?),
            UI_ACT => read_act(payload)?,
            MOVE => read_move(payload)?,
            KEYMAP if payload.is_empty() => ToCompositor::Keymap,
            KEYMAP => return Err(ProtocolError::Malformed),
            TYPE_TEXT => {
                let text = read_text(payload)?;
                check_texts([&text])?;
                ToCompositor::Type(text)
            }
            tag => return Err(ProtocolError::UnknownTag(tag)),
        }))
    }

    pub fn write(&self, writer: &mut impl Write) -> Result<(), ProtocolError> {
        match self {
            ToCompositor::Windows => say(writer, WINDOWS, &[]),
            ToCompositor::Capture(id) => say(writer, CAPTURE, &id.to_le_bytes()),
            ToCompositor::Focus(id) => say(writer, FOCUS, &id.to_le_bytes()),
            ToCompositor::Close(id) => say(writer, CLOSE, &id.to_le_bytes()),
            ToCompositor::Launched(group) => say(writer, LAUNCHED, &group.to_le_bytes()),
            ToCompositor::UiTree(id) => say(writer, UI_TREE, &id.to_le_bytes()),
            ToCompositor::Keymap => say(writer, KEYMAP, &[]),
            ToCompositor::Type(text) => {
                check_texts([text])?;
                say(writer, TYPE_TEXT, text.as_bytes())
            }
            ToCompositor::UiAct {
                window,
                element,
                action,
            } => {
                check_texts([element, action])?;
                let payload = [
                    &window.to_le_bytes()[..],
                    element.as_bytes(),
                    b"\0",
                    action.as_bytes(),
                ];
                say(writer, UI_ACT, &payload.concat())
            }
            ToCompositor::Move { window, to, size } => {
                let mut payload = window.to_le_bytes().to_vec();
                payload.extend(to.x.to_le_bytes());
                payload.extend(to.y.to_le_bytes());
                if let Some((width, height)) = size {
                    if *width == 0 || *height == 0 {
                        return Err(ProtocolError::Malformed);
                    }
                    payload.extend(width.to_le_bytes());
                    payload.extend(height.to_le_bytes());
                }
                say(writer, MOVE, &payload)
            }
        }
    }
}

/// Reads a [`ToCompositor::UiAct`]'s payload: the window's ID as a
/// little-endian 32-bit number, then the element's ID, a NUL, and the
/// action's name, each UTF-8 of at most [`MAX_TEXT`] bytes.
fn read_act(payload: &[u8]) -> Result<ToCompositor, ProtocolError> {
    let (window, texts) = (payload.split_first_chunk::<4>()).ok_or(ProtocolError::Malformed)?;
    let mut texts = texts.split(|byte| *byte == 0);
    let (Some(element), Some(action), None) = (texts.next(), texts.next(), texts.next()) else {
        return Err(ProtocolError::Malformed);
    };
    Ok(ToCompositor::UiAct {
        window: u32::from_le_bytes(*window),
        element: read_text(element)?,
        action: read_text(action)?,
    })
}

/// Fails unless each of `texts` is at most [`MAX_TEXT`] bytes, with no NUL,
/// as a frame that holds them NUL-separated needs.
pub fn check_texts<'a>(texts: impl IntoIterator<Item = &'a String>) -> Result<(), ProtocolError> {
    match (texts.into_iter()).all(|text| text.len() <= MAX_TEXT && !text.contains('\0')) {
        true => Ok(()),
        false => Err(ProtocolError::Malformed),
    }
}

/// `text` as UTF-8 of at most [`MAX_TEXT`] bytes.
pub fn read_text(text: &[u8]) -> Result<String, ProtocolError> {
    match text.len() <= MAX_TEXT {
        true => String::from_utf8(text.to_vec()).map_err(|_| ProtocolError::Malformed),
        false => Err(ProtocolError::Malformed),
    }
}

/// A little-endian 32-bit number that is all of `payload`, such as a
/// window's ID.
pub fn read_id(payload: &[u8]) -> Result<u32, ProtocolError> {
    match payload.try_into() {
        Ok(id) => Ok(u32::from_le_bytes(id)),
        Err(_) => Err(ProtocolError::Malformed),
    }
}

/// The little-endian 16-bit numbers that are all of `payload`, when it
/// holds one of the `counts`.
pub fn read_numbers(payload: &[u8], counts: &[usize]) -> Result<Vec<u16>, ProtocolError> {
    match counts.contains(&(payload.len() / 2)) && payload.len().is_multiple_of(2) {
        true => Ok((payload.as_chunks().0.iter())
            .map(|pair| u16::from_le_bytes(*pair))
            .collect()),
        false => Err(ProtocolError::Malformed),
    }
}

/// Reads a [`ToCompositor::Move`]'s payload: the window's ID as a
/// little-endian 32-bit number, then the point, and the size if it has
/// one, each side a little-endian 16-bit number. Neither side of a size is
/// 0.
fn read_move(payload: &[u8]) -> Result<ToCompositor, ProtocolError> {
    let (window, rest) = (payload.split_first_chunk::<4>()).ok_or(ProtocolError::Malformed)?;
    let sides = read_numbers(rest, &[2, 4])?;
    let size = match sides[2..] {
        [] => None,
        [width, height] if width > 0 && height > 0 => Some((width, height)),
        _ => return Err(ProtocolError::Malformed),
    };
    Ok(ToCompositor::Move {
        window: u32::from_le_bytes(*window),
        to: Point {
            x: sides[0],
            y: sides[1],
        },
        size,
    })
}

impl FromCompositor {
    /// Reads one message, or `None` if the stream ended between frames.
    pub fn read(reader: &mut impl Read) -> Result<Option<FromCompositor>, ProtocolError> {
        let Some(body) = read_body(reader, None)? else {
            return Ok(None);
        };
        let (tag, payload) = body.split_first().ok_or(ProtocolError::Malformed)?;
        match (*tag, payload) {
            (WINDOW, window) => Ok(Some(FromCompositor::Window(Window::read(window)?))),
            (PNG, part) => Ok(Some(FromCompositor::Png(part.to_vec()))),
            (TREE, part) => Ok(Some(FromCompositor::Tree(part.to_vec()))),
            (OPENED, id) => Ok(Some(FromCompositor::Opened(read_id(id)?))),
            (DONE, []) => Ok(Some(FromCompositor::Done)),
            (UNSETTLED, []) => Ok(Some(FromCompositor::Unsettled)),
            (DONE | UNSETTLED, _) => Err(ProtocolError::Malformed),
            (REFUSED, reason) => Ok(Some(FromCompositor::Refused(reason.to_vec()))),
            (tag, _) => Err(ProtocolError::UnknownTag(tag)),
        }
    }

    pub fn write(&self, writer: &mut impl Write) -> Result<(), ProtocolError> {
        match self {
            FromCompositor::Window(window) => say(writer, WINDOW, &window.payload()?),
            FromCompositor::Png(part) => say(writer, PNG, part),
            FromCompositor::Tree(part) => say(writer, TREE, part),
            FromCompositor::Opened(id) => say(writer, OPENED, &id.to_le_bytes()),
            FromCompositor::Done => say(writer, DONE, &[]),
            FromCompositor::Unsettled => say(writer, UNSETTLED, &[]),
            FromCompositor::Refused(reason) => say(writer, REFUSED, reason),
        }
    }
}

/// Writes a frame of the compositor's, none of which may pass [`MAX_BODY`].
fn say(writer: &mut impl Write, tag: u8, payload: &[u8]) -> Result<(), ProtocolError> {
    write_frame(writer, tag, payload, None)
}

/// The length is checked before anything is allocated for the body. Only
/// a body with the tag of `longer` may pass [`MAX_BODY`], so a longer frame is
/// checked again once its tag arrives. Gives `None` if the stream ended
/// between frames.
pub fn read_body(
    reader: &mut impl Read,
    longer: Option<Longer>,
) -> Result<Option<Vec<u8>>, ProtocolError> {
    let mut header = [0; 4];
    let mut filled = 0;
    while filled < header.len() {
        match reader.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    let length = u32::from_le_bytes(header) as usize;
    if length > longer.map_or(MAX_BODY, |(_, most)| most) {
        return Err(ProtocolError::TooLarge(length));
    }
    let mut tag = vec![0; length.min(1)];
    reader.read_exact(&mut tag)?;
    if tag.first().is_some_and(|tag| length > most(*tag, longer)) {
        return Err(ProtocolError::TooLarge(length));
    }
    let mut body = tag;
    body.resize(length, 0);
    reader.read_exact(&mut body[length.min(1)..])?;
    Ok(Some(body))
}

/// The most bytes that a body with this tag holds.
fn most(tag: u8, longer: Option<Longer>) -> usize {
    match longer {
        Some((long, most)) if long == tag => most,
        _ => MAX_BODY,
    }
}

/// Writes a frame, if its body is no longer than [`read_body`] takes.
pub fn write_frame(
    writer: &mut impl Write,
    tag: u8,
    payload: &[u8],
    longer: Option<Longer>,
) -> Result<(), ProtocolError> {
    let length = payload.len() + 1;
    if length > most(tag, longer) {
        return Err(ProtocolError::TooLarge(length));
    }
    let mut frame = Vec::with_capacity(length + 4);
    frame.extend_from_slice(&(length as u32).to_le_bytes());
    frame.push(tag);
    frame.extend_from_slice(payload);
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}
