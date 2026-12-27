//! A server for the accessibility data that an app serves over AT-SPI. An
//! app finds its accessibility bus where `AT_SPI_BUS_ADDRESS` says, and the
//! compositor serves that address itself, so each app's connection reaches
//! the compositor alone, with no bus in between. The app authenticates, and
//! says Hello, as it would to a bus. Then the compositor reads the tree of
//! the app's elements on that connection, and asks an element to take one
//! of its actions. Every call that the app makes, but Hello, is answered with
//! an error, as a bus with no registry on it would.
//!
//! The app chose every byte that comes back, so a tree is read only up to
//! the first element that would take it past [`MAX_ELEMENTS`],
//! [`MAX_DEPTH`], or [`MAX_TEXT`], in the tree's order, which lists each
//! element before the elements under it. A reply that doesn't parse, a
//! window's element that alone is past [`MAX_TEXT`], an element with more
//! than [`MAX_ACTIONS`], a message larger than [`MAX_MESSAGE`], and an app
//! that doesn't finish answering within [`TIME_LIMIT`] are each an error. So
//! is a window's element that the app no longer has, but the tree only leaves
//! out any other such element. An app connects once, so its connection stays
//! after an error.
//! What the app sent waits until it parses, a message that is too long is
//! passed over, and so is a reply that comes after its call gave up. Only
//! a header that doesn't parse ends the connection, as
//! [`ErrorKind::ConnectionAborted`] says, because what follows it can't be
//! trusted to be the start of a message.
//!
//! `zbus` writes and parses the messages and the lines of the handshake, and
//! this module does its own I/O on a blocking socket, so no async runtime
//! runs in the compositor.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::mem;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use zbus::connection::handshake::{AuthMechanism, Command};
use zbus::message::{Flags, Message, PrimaryHeader, Type};
use zbus::wire::export::serde::Serialize;
use zbus::wire::{DynamicDeserialize, DynamicType, OwnedObjectPath, OwnedVariant};
use zbus::{Guid, OwnedGuid};

/// The time that one call of [`App::accept`], [`App::window`], or
/// [`App::act`] waits for the app at most, in all.
pub const TIME_LIMIT: Duration = Duration::from_secs(5);

/// The most elements that a tree holds.
pub const MAX_ELEMENTS: usize = 2000;

/// The most levels of elements under a window's element.
pub const MAX_DEPTH: usize = 64;

/// The most bytes that a tree's IDs, names, and action names hold together.
pub const MAX_TEXT: usize = 1 << 20;

/// The most actions that an element takes.
pub const MAX_ACTIONS: usize = 32;

/// The longest message that the app may send.
pub const MAX_MESSAGE: usize = 1 << 20;

/// The most bytes of an error's text from the app that an error keeps.
const MAX_ERROR: usize = 256;

/// The longest line that the app may send in the handshake.
const MAX_LINE: usize = 1024;

/// The length of a message's primary header, from which its whole length
/// follows.
const PRIMARY: usize = 16;

/// The path of an app's root element, whose children are its windows'
/// elements.
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const ACTION: &str = "org.a11y.atspi.Action";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const BUS: &str = "org.freedesktop.DBus";
/// The name that the compositor gives each app in its answer to Hello, as
/// a bus gives a connection its unique name. Nothing else names the app.
const UNIQUE_NAME: &str = ":1.0";
/// Where the kernel gives a new random version 4 UUID on each read.
const RANDOM_UUID: &str = "/proc/sys/kernel/random/uuid";

/// `GetExtents` gives a position in the element's window, which is what an
/// app on Wayland knows. The other kinds are the screen's and the parent's.
const IN_WINDOW: u32 = 1;

/// The names of AT-SPI's roles, by their numbers, as libatspi names them.
const ROLES: [&str; 131] = [
    "invalid",
    "accelerator label",
    "alert",
    "animation",
    "arrow",
    "calendar",
    "canvas",
    "check box",
    "check menu item",
    "color chooser",
    "column header",
    "combo box",
    "date editor",
    "desktop icon",
    "desktop frame",
    "dial",
    "dialog",
    "directory pane",
    "drawing area",
    "file chooser",
    "filler",
    "focus traversable",
    "font chooser",
    "frame",
    "glass pane",
    "html container",
    "icon",
    "image",
    "internal frame",
    "label",
    "layered pane",
    "list",
    "list item",
    "menu",
    "menu bar",
    "menu item",
    "option pane",
    "page tab",
    "page tab list",
    "panel",
    "password text",
    "popup menu",
    "progress bar",
    "button",
    "radio button",
    "radio menu item",
    "root pane",
    "row header",
    "scroll bar",
    "scroll pane",
    "separator",
    "slider",
    "spin button",
    "split pane",
    "status bar",
    "table",
    "table cell",
    "table column header",
    "table row header",
    "tearoff menu item",
    "terminal",
    "text",
    "toggle button",
    "tool bar",
    "tool tip",
    "tree",
    "tree table",
    "unknown",
    "viewport",
    "window",
    "extended",
    "header",
    "footer",
    "paragraph",
    "ruler",
    "application",
    "autocomplete",
    "editbar",
    "embedded",
    "entry",
    "chart",
    "caption",
    "document frame",
    "heading",
    "page",
    "section",
    "redundant object",
    "form",
    "link",
    "input method window",
    "table row",
    "tree item",
    "document spreadsheet",
    "document presentation",
    "document text",
    "document web",
    "document email",
    "comment",
    "list box",
    "grouping",
    "image map",
    "notification",
    "info bar",
    "level bar",
    "title bar",
    "block quote",
    "audio",
    "video",
    "definition",
    "article",
    "landmark",
    "log",
    "marquee",
    "math",
    "rating",
    "timer",
    "static",
    "math fraction",
    "math root",
    "subscript",
    "superscript",
    "description list",
    "description term",
    "description value",
    "footnote",
    "content deletion",
    "content insertion",
    "mark",
    "suggestion",
    "push button menu",
    "switch",
];

/// One element of an app's tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// The element's object path, which names it to the app.
    pub id: String,
    /// The name of its role, such as `button`, or `unknown` for a role
    /// that AT-SPI doesn't number.
    pub role: String,
    /// Its name, which may be empty.
    pub name: String,
    /// Its top left corner in its window, when it has a place.
    pub position: Option<(i32, i32)>,
    /// Its width and height, when it has a place.
    pub size: Option<(i32, i32)>,
    /// The names of the actions it takes, in the app's order.
    pub actions: Vec<String>,
    /// The elements under it, as many as the tree's limits let in.
    pub children: Vec<Element>,
    /// How many of the elements under it `children` leaves out, without
    /// those that the app no longer has.
    pub unread: usize,
}

/// What a tree has found so far: the elements read, and the elements under
/// them still to read, which come after them in the tree's order.
struct Found {
    elements: usize,
    /// The bytes of the IDs, names, and action names of the elements read,
    /// and of the IDs of those still to read.
    text: usize,
    /// For each element being read, from the window's element down, the IDs
    /// of the elements under it still to read, in the app's order.
    left: Vec<VecDeque<String>>,
}

impl Found {
    /// Takes `ids`, the elements under the element just read, as the next
    /// ones to read, and keeps room only for those of them that fit now.
    fn push(&mut self, ids: Vec<String>) {
        self.elements += ids.len();
        self.text += ids.iter().map(String::len).sum::<usize>();
        self.left.push(ids.into());
        self.fit();
        if let Some(ids) = self.left.last_mut() {
            ids.shrink_to_fit();
        }
    }

    /// The next element to read under the element being read.
    fn next(&mut self) -> Option<String> {
        self.left.last_mut()?.pop_front()
    }

    /// Counts `bytes` more text of the element being read, and returns
    /// whether it fits.
    fn text(&mut self, bytes: usize) -> bool {
        self.text += bytes;
        self.fit()
    }

    /// Leaves out the elements still to read, the last in the tree's order
    /// first, until the tree is within its limits, and returns whether it
    /// is. Each one left out comes after an element that would take the
    /// tree past them, so the read stops before it.
    fn fit(&mut self) -> bool {
        while self.elements > MAX_ELEMENTS || self.text > MAX_TEXT {
            // The last are under the element nearest the window's.
            let Some(id) = self.left.iter_mut().find_map(VecDeque::pop_back) else {
                return false;
            };
            self.elements -= 1;
            self.text -= id.len();
        }
        true
    }

    /// Leaves out every element still to read, which stops the read.
    fn stop(&mut self) {
        self.left.iter_mut().for_each(VecDeque::clear);
    }
}

/// A connection to one app.
pub struct App {
    stream: UnixStream,
    /// What the app sent that hasn't been taken yet.
    buffer: Vec<u8>,
    /// When the call in progress gives up.
    deadline: Instant,
    /// How long one call of [`App::window`] or [`App::act`] waits for the
    /// app at most, in all, which is [`TIME_LIMIT`].
    limit: Duration,
    /// The bytes still to pass over of a message longer than
    /// [`MAX_MESSAGE`].
    skip: usize,
    /// Whether the app sent a header that doesn't parse, after which no
    /// later message can be found.
    lost: bool,
}

impl App {
    /// Takes the bus's side of the handshake with the app at the other end
    /// of `stream`, which authenticates with D-Bus's `EXTERNAL` mechanism,
    /// and answers its Hello. Any other mechanism is rejected, and so is
    /// passing file descriptors. The stream is made blocking.
    pub fn accept(stream: UnixStream) -> io::Result<App> {
        stream.set_nonblocking(false)?;
        let mut app = App {
            stream,
            buffer: Vec::new(),
            deadline: Instant::now() + TIME_LIMIT,
            limit: TIME_LIMIT,
            skip: 0,
            lost: false,
        };
        // A client starts with one NUL byte, before the first line.
        while app.buffer.is_empty() {
            app.fill()?;
        }
        if app.buffer.remove(0) != 0 {
            return Err(malformed("the app didn't start with a NUL byte"));
        }
        let mut ok = false;
        loop {
            let answer = match app.read_line() {
                Ok(Command::Auth(Some(AuthMechanism::External), _)) => {
                    ok = true;
                    Command::Ok(guid()?)
                }
                Ok(Command::Begin) if ok => break,
                Ok(Command::NegotiateUnixFD) if ok => Command::Error(String::new()),
                Err(error) if error.kind() != ErrorKind::InvalidData => return Err(error),
                _ => {
                    ok = false;
                    Command::Rejected("EXTERNAL".into())
                }
            };
            app.write(format!("{answer}\r\n").as_bytes())?;
        }
        // Messages follow, and the first that a bus's client sends is Hello.
        loop {
            let message = app.read_message()?;
            if app.answer(&message)? {
                return Ok(app);
            }
        }
    }

    /// Reads the tree of the app's window named `title`: the tree of the
    /// first element under the app's root with that name, as an app names
    /// each of its windows' elements by the window's title.
    pub fn window(&mut self, title: &str) -> io::Result<Element> {
        self.deadline = Instant::now() + self.limit;
        let [children] = self.calls([call(ROOT, ACCESSIBLE, "GetChildren", &())?])?;
        let children = body::<Vec<(String, OwnedObjectPath)>>(&children)?;
        if children.len() > MAX_ELEMENTS {
            return Err(too_many(format!(
                "the app has more than {MAX_ELEMENTS} windows"
            )));
        }
        for (_, path) in children {
            let [name] = self.calls([call(&path, PROPERTIES, "Get", &(ACCESSIBLE, "Name"))?])?;
            // Another window can go away before its name is read.
            if unless_gone(property::<String>(&name))?.is_some_and(|name| name == title) {
                let mut found = Found {
                    elements: 1,
                    text: path.len(),
                    left: Vec::new(),
                };
                let window = self.element(path.to_string(), 0, &mut found)?;
                return window.ok_or_else(|| {
                    too_many(format!(
                        "the window's element holds more than {MAX_TEXT} bytes of text"
                    ))
                });
            }
        }
        Err(io::Error::new(
            ErrorKind::NotFound,
            "the app has no element for the window",
        ))
    }

    /// Asks the element `id` to take the action named `action`.
    pub fn act(&mut self, id: &str, action: &str) -> io::Result<()> {
        self.deadline = Instant::now() + self.limit;
        let [count] = self.calls([call(id, PROPERTIES, "Get", &(ACTION, "NActions"))?])?;
        let mut found = None;
        for index in 0..action_count(&count)? {
            if self.action_name(id, index)? == action {
                found.get_or_insert(index);
            }
        }
        let Some(index) = found else {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                format!("the element takes no action `{action}`"),
            ));
        };
        let [done] = self.calls([call(id, ACTION, "DoAction", &index)?])?;
        if body::<bool>(&done)? {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "the app didn't take the action `{action}`"
            )))
        }
    }

    /// Reads the element `id`, `depth` levels under the window's element,
    /// and the elements under it, up to the first element that doesn't fit
    /// in the tree's limits, which stops the read. `found` counts this one,
    /// and its ID. Returns `None` when this one is that first element, and an
    /// error of [`ErrorKind::NotFound`] when the app no longer has it. Those
    /// under it that the app no longer has are left out.
    fn element(
        &mut self,
        id: String,
        depth: usize,
        found: &mut Found,
    ) -> io::Result<Option<Element>> {
        let Some((mut element, ids)) = self.one(id, found)? else {
            return Ok(None);
        };
        let mut under = ids.len();
        if depth == MAX_DEPTH && under > 0 {
            // The first element under it is too deep.
            found.stop();
        } else {
            found.push(ids);
            // An element that doesn't fit leaves none still to read.
            while let Some(id) = found.next() {
                match unless_gone(self.element(id, depth + 1, found))? {
                    Some(child) => element.children.extend(child),
                    None => under -= 1,
                }
            }
            found.left.pop();
        }
        element.unread = under - element.children.len();
        Ok(Some(element))
    }

    /// Reads the element `id` without the elements under it, and returns
    /// their IDs, or `None` when it doesn't fit in the tree's limits. What
    /// the app sent drops here, and `found` keeps only the IDs that fit, so
    /// the tree holds only what `found` counts.
    fn one(&mut self, id: String, found: &mut Found) -> io::Result<Option<(Element, Vec<String>)>> {
        // The calls for the `Component` and `Action` interfaces go too, so
        // that most elements take one round trip. An element without one of
        // them answers its call with an error, which is passed over.
        let [interfaces, role, name, children, extents, count] = self.calls([
            call(&id, ACCESSIBLE, "GetInterfaces", &())?,
            call(&id, ACCESSIBLE, "GetRole", &())?,
            call(&id, PROPERTIES, "Get", &(ACCESSIBLE, "Name"))?,
            call(&id, ACCESSIBLE, "GetChildren", &())?,
            call(&id, COMPONENT, "GetExtents", &IN_WINDOW)?,
            call(&id, PROPERTIES, "Get", &(ACTION, "NActions"))?,
        ])?;
        let interfaces = body::<Vec<String>>(&interfaces)?;
        let role = body::<u32>(&role)?;
        let role = ROLES.get(role as usize).copied().unwrap_or("unknown");
        let name = property::<String>(&name)?;
        let children = body::<Vec<(String, OwnedObjectPath)>>(&children)?;
        let (position, size) = if interfaces.iter().any(|i| i == COMPONENT) {
            let (x, y, width, height) = body::<(i32, i32, i32, i32)>(&extents)?;
            (Some((x, y)), Some((width, height)))
        } else {
            (None, None)
        };
        let count = if interfaces.iter().any(|i| i == ACTION) {
            action_count(&count)?
        } else {
            0
        };
        if !found.text(name.len()) {
            return Ok(None);
        }
        // Each name can be as long as a message, so it counts as it comes.
        let mut actions = Vec::new();
        for index in 0..count {
            let action = self.action_name(&id, index)?;
            if !found.text(action.len()) {
                return Ok(None);
            }
            actions.push(action);
        }
        let element = Element {
            id,
            role: role.to_owned(),
            name,
            position,
            size,
            actions,
            children: Vec::new(),
            unread: 0,
        };
        // A reference also names the app's connection to a bus, and there is
        // none here.
        let paths = children.into_iter().map(|(_, path)| path.to_string());
        Ok(Some((element, paths.collect())))
    }

    /// The name of the action that the element `id` takes at `index`.
    fn action_name(&mut self, id: &str, index: i32) -> io::Result<String> {
        let [name] = self.calls([call(id, ACTION, "GetName", &index)?])?;
        body(&name)
    }

    /// Sends the calls together, and returns the replies to them in the same
    /// order. A call from the app is answered, as [`App::answer`] says, and
    /// any other message that answers none of them is passed over.
    fn calls<const N: usize>(&mut self, calls: [Message; N]) -> io::Result<[Message; N]> {
        for message in &calls {
            self.write(message.data().bytes())?;
        }
        let mut replies = [const { None }; N];
        while replies.iter().any(Option::is_none) {
            let message = self.read_message()?;
            if !matches!(message.message_type(), Type::MethodReturn | Type::Error) {
                self.answer(&message)?;
                continue;
            }
            let serial = message.header().reply_serial();
            if let Some(at) = calls
                .iter()
                .position(|call| Some(call.primary_header().serial_num()) == serial)
            {
                replies[at] = Some(message);
            }
        }
        Ok(replies.map(|reply| reply.expect("each call has its reply")))
    }

    /// Answers `message`, when it is a call from the app that expects an
    /// answer: Hello with the app's unique name, as a bus would, and any
    /// other call with an error. Returns whether it answered Hello.
    fn answer(&mut self, message: &Message) -> io::Result<bool> {
        let header = message.header();
        if message.message_type() != Type::MethodCall
            || message
                .primary_header()
                .flags()
                .contains(Flags::NO_REPLY_EXPECTED)
        {
            return Ok(false);
        }
        let hello = header.interface().is_some_and(|name| name == BUS)
            && header.member().is_some_and(|name| name == "Hello");
        let reply = match hello {
            true => Message::method_return(&header).build(&UNIQUE_NAME),
            false => Message::error(&header, "org.freedesktop.DBus.Error.UnknownMethod")
                .build(&"the compositor serves no method here"),
        };
        let reply = reply.map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))?;
        self.write(reply.data().bytes())?;
        Ok(hello)
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.check_lost()?;
        self.stream.set_write_timeout(Some(self.left()?))?;
        self.stream.write_all(bytes).map_err(timed_out)
    }

    /// Reads one line of the handshake.
    fn read_line(&mut self) -> io::Result<Command> {
        loop {
            if let Some(end) = self.buffer.windows(2).position(|pair| pair == b"\r\n") {
                let rest = self.buffer.split_off(end + 2);
                let line = mem::replace(&mut self.buffer, rest);
                let line = str::from_utf8(&line[..end]).map_err(malformed)?;
                return line.parse().map_err(malformed);
            }
            if self.buffer.len() > MAX_LINE {
                return Err(too_many(format!(
                    "the app sent a line longer than {MAX_LINE} bytes"
                )));
            }
            self.fill()?;
        }
    }

    /// Reads one message.
    /// A message longer than [`MAX_MESSAGE`] is an error, and is passed over
    /// as it comes, so the next can be read.
    fn read_message(&mut self) -> io::Result<Message> {
        while self.skip > 0 {
            if self.buffer.is_empty() {
                self.fill()?;
            }
            let passed = self.skip.min(self.buffer.len());
            self.buffer.drain(..passed);
            self.skip -= passed;
        }
        while self.buffer.len() < PRIMARY {
            self.fill()?;
        }
        let (_, len) = match PrimaryHeader::parse_with_len(&self.buffer[..PRIMARY]) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.lost = true;
                return Err(io::Error::new(
                    ErrorKind::ConnectionAborted,
                    format!("the app sent a header that doesn't parse: {error}"),
                ));
            }
        };
        if len > MAX_MESSAGE {
            self.skip = len;
            return Err(too_many(format!("the app sent a message of {len} bytes")));
        }
        while self.buffer.len() < len {
            self.fill()?;
        }
        let rest = self.buffer.split_off(len);
        let bytes = mem::replace(&mut self.buffer, rest);
        Message::from_parts(bytes, &mut Vec::new()).map_err(malformed)
    }

    /// Reads what the app has sent, or waits for it to send something.
    fn fill(&mut self) -> io::Result<()> {
        self.check_lost()?;
        self.stream.set_read_timeout(Some(self.left()?))?;
        let mut chunk = [0; 8192];
        match self.stream.read(&mut chunk) {
            Ok(0) => Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "the app closed the connection",
            )),
            Ok(read) => {
                self.buffer.extend_from_slice(&chunk[..read]);
                Ok(())
            }
            // A timeout that ends early leaves the deadline to `left`.
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// An error once the app sent a header that doesn't parse.
    fn check_lost(&self) -> io::Result<()> {
        match self.lost {
            true => Err(io::Error::new(
                ErrorKind::ConnectionAborted,
                "the app's connection was dropped after a header that doesn't parse",
            )),
            false => Ok(()),
        }
    }

    /// The time left before the deadline, or an error once it has passed.
    fn left(&self) -> io::Result<Duration> {
        match self.deadline.checked_duration_since(Instant::now()) {
            Some(left) if !left.is_zero() => Ok(left),
            _ => Err(late()),
        }
    }
}

/// A new GUID for the server's side of a handshake, from the kernel's random
/// UUID.
fn guid() -> io::Result<OwnedGuid> {
    let uuid = std::fs::read_to_string(RANDOM_UUID)?;
    let hex: String = uuid.trim().split('-').collect();
    Guid::try_from(hex).map(OwnedGuid::from).map_err(malformed)
}

/// A call of `member` of `interface` on the object at `path`.
fn call(
    path: &str,
    interface: &str,
    member: &str,
    body: &(impl Serialize + DynamicType),
) -> io::Result<Message> {
    Message::method_call(path, member)
        .interface(interface)
        .build(body)
        .map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))
}

/// What the app answered about an object, or `None` when it no longer has the
/// object.
fn unless_gone<T>(answer: io::Result<T>) -> io::Result<Option<T>> {
    match answer {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        answer => answer.map(Some),
    }
}

/// The body of `reply`, or the error that the app answered with, which is
/// [`ErrorKind::NotFound`] when the app has no such object.
fn body<T: for<'d> DynamicDeserialize<'d>>(reply: &Message) -> io::Result<T> {
    if reply.message_type() == Type::Error {
        let header = reply.header();
        let name = header.error_name().map_or("an error", |name| name.as_str());
        let mut text = reply.body().deserialize::<String>().unwrap_or_default();
        if text.len() > MAX_ERROR {
            text.truncate(text.floor_char_boundary(MAX_ERROR));
            text.push('…');
        }
        let kind = match name {
            // GLib's D-Bus server, which GTK 4 serves its elements with, has
            // no other name for an object that it doesn't have.
            "org.freedesktop.DBus.Error.UnknownObject"
            | "org.freedesktop.DBus.Error.UnknownMethod" => ErrorKind::NotFound,
            _ => ErrorKind::Other,
        };
        let text = format!("the app answered {name}: {text}");
        return Err(io::Error::new(kind, text));
    }
    reply.body().deserialize().map_err(malformed)
}

/// The value of the property that `reply` holds.
fn property<T: TryFrom<OwnedVariant, Error = zbus::Error>>(reply: &Message) -> io::Result<T> {
    T::try_from(body::<OwnedVariant>(reply)?).map_err(malformed)
}

/// How many actions an element takes, from `reply`, which counts them.
fn action_count(reply: &Message) -> io::Result<i32> {
    let count = property::<i32>(reply)?;
    if count < 0 {
        return Err(malformed(format!("the element takes {count} actions")));
    }
    if count > MAX_ACTIONS as i32 {
        return Err(too_many(format!(
            "the element takes more than {MAX_ACTIONS} actions"
        )));
    }
    Ok(count)
}

fn malformed(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, error)
}

fn too_many(text: String) -> io::Error {
    io::Error::new(ErrorKind::QuotaExceeded, text)
}

fn late() -> io::Error {
    io::Error::new(
        ErrorKind::TimedOut,
        format!("the app didn't answer within {TIME_LIMIT:?}"),
    )
}

/// A read or a write that its time limit stopped is late.
fn timed_out(error: io::Error) -> io::Error {
    match error.kind() {
        ErrorKind::WouldBlock | ErrorKind::TimedOut => late(),
        _ => error,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread;
    use zbus::connection::{self, Connection};
    use zbus::interface;
    use zbus::wire::Variant;

    const WINDOW: &str = "/org/a11y/atspi/accessible/0";
    const BUTTON: &str = "/org/a11y/atspi/accessible/1";
    const PANEL: &str = "/org/a11y/atspi/accessible/2";

    /// What the served app holds for one of its objects.
    #[derive(Clone, Default)]
    pub(crate) struct Node {
        role: u32,
        name: &'static str,
        /// Its place in its window, for an object with the `Component`
        /// interface.
        extents: Option<(i32, i32, i32, i32)>,
        /// Its actions' names, for an object with the `Action` interface.
        actions: Vec<&'static str>,
        children: Vec<&'static str>,
    }

    struct Accessible(Node);

    // The methods and properties that the reader needs, with at-spi2-core's
    // names and signatures from its xml/Accessible.xml.
    #[interface(name = "org.a11y.atspi.Accessible")]
    impl Accessible {
        #[zbus(property)]
        fn name(&self) -> String {
            self.0.name.to_owned()
        }

        fn get_role(&self) -> u32 {
            self.0.role
        }

        fn get_children(&self) -> Vec<(String, OwnedObjectPath)> {
            let child = |path: &&str| (String::new(), OwnedObjectPath::try_from(*path).unwrap());
            self.0.children.iter().map(child).collect()
        }

        fn get_interfaces(&self) -> Vec<String> {
            let mut interfaces = vec![ACCESSIBLE.to_owned()];
            if self.0.extents.is_some() {
                interfaces.push(COMPONENT.to_owned());
            }
            if !self.0.actions.is_empty() {
                interfaces.push(ACTION.to_owned());
            }
            interfaces
        }
    }

    struct Component((i32, i32, i32, i32));

    // From at-spi2-core's xml/Component.xml.
    #[interface(name = "org.a11y.atspi.Component")]
    impl Component {
        /// The extents in the window, and elsewhere somewhere else, so that
        /// the reader is seen to ask for the window's.
        /// A tuple of one tuple, so that the reply is one structure,
        /// `(iiii)`, as at-spi2-core has it, and not four integers.
        fn get_extents(&self, coord_type: u32) -> ((i32, i32, i32, i32),) {
            let (x, y, width, height) = self.0;
            match coord_type {
                IN_WINDOW => ((x, y, width, height),),
                _ => ((x + 1000, y + 1000, width, height),),
            }
        }
    }

    struct Action {
        names: Vec<&'static str>,
        asked: Sender<(&'static str, i32)>,
    }

    // From at-spi2-core's xml/Action.xml.
    #[interface(name = "org.a11y.atspi.Action")]
    impl Action {
        #[zbus(property)]
        fn n_actions(&self) -> i32 {
            self.names.len() as i32
        }

        fn get_name(&self, index: i32) -> String {
            // Most tests drop the receiver, as they don't check these calls.
            let _ = self.asked.send(("GetName", index));
            self.names[index as usize].to_owned()
        }

        fn do_action(&self, index: i32) -> bool {
            self.asked.send(("DoAction", index)).unwrap();
            true
        }
    }

    /// An app that serves `objects` at their paths, on its connection to the
    /// compositor as its bus, which zbus makes as a bus's client, and each
    /// call that it gets about one action, with the action's index. Unless
    /// `objects` has the app's root, its root has the first object as its one
    /// window.
    pub(crate) fn serve(
        objects: &[(&'static str, Node)],
    ) -> (App, Connection, Receiver<(&'static str, i32)>) {
        let (theirs, ours) = UnixStream::pair().unwrap();
        let compositor = thread::spawn(move || App::accept(ours));
        let (asked, calls) = mpsc::channel();
        let mut app = connection::Builder::unix_stream(theirs);
        if !objects.iter().any(|(path, _)| *path == ROOT) {
            let root = Node {
                role: 75,
                children: vec![objects[0].0],
                ..Node::default()
            };
            app = app.serve_at(ROOT, Accessible(root));
        }
        for (path, node) in objects {
            app = app.serve_at(*path, Accessible(node.clone()));
            if let Some(extents) = node.extents {
                app = app.serve_at(*path, Component(extents));
            }
            if !node.actions.is_empty() {
                let names = node.actions.clone();
                let asked = asked.clone();
                app = app.serve_at(*path, Action { names, asked });
            }
        }
        let app = zbus::block_on(app.build()).unwrap();
        (compositor.join().unwrap().unwrap(), app, calls)
    }

    /// A window with a button that takes two actions, and a panel with no
    /// place, whose role AT-SPI doesn't number.
    pub(crate) fn window() -> [(&'static str, Node); 3] {
        let root = Node {
            role: 23,
            name: "Demo",
            extents: Some((0, 0, 640, 480)),
            children: vec![BUTTON, PANEL],
            ..Node::default()
        };
        let button = Node {
            role: 43,
            name: "OK",
            extents: Some((10, 20, 80, 30)),
            actions: vec!["click", "press"],
            ..Node::default()
        };
        let panel = Node {
            role: 999,
            ..Node::default()
        };
        [(WINDOW, root), (BUTTON, button), (PANEL, panel)]
    }

    #[test]
    fn the_reader_returns_each_element_with_its_role_name_place_and_actions() {
        let (mut app, _served, _) = serve(&window());
        let button = Element {
            id: BUTTON.to_owned(),
            role: "button".to_owned(),
            name: "OK".to_owned(),
            position: Some((10, 20)),
            size: Some((80, 30)),
            actions: vec!["click".to_owned(), "press".to_owned()],
            children: Vec::new(),
            unread: 0,
        };
        let panel = Element {
            id: PANEL.to_owned(),
            role: "unknown".to_owned(),
            name: String::new(),
            position: None,
            size: None,
            actions: Vec::new(),
            children: Vec::new(),
            unread: 0,
        };
        let window = Element {
            id: WINDOW.to_owned(),
            role: "frame".to_owned(),
            name: "Demo".to_owned(),
            position: Some((0, 0)),
            size: Some((640, 480)),
            actions: Vec::new(),
            children: vec![button, panel],
            unread: 0,
        };
        assert_eq!(app.window("Demo").unwrap(), window);
    }

    // spec(OS): A window's element is the one that its app names with the window's title, so two windows of one app with the same title both give the first one's tree.
    #[test]
    fn a_window_s_element_is_the_one_under_the_root_named_by_its_title() {
        const SAME: &str = "/org/a11y/atspi/accessible/3";
        let [window, button, panel] = window();
        let same = (SAME, window.1.clone());
        let root = Node {
            role: 75,
            children: vec![PANEL, WINDOW, SAME],
            ..Node::default()
        };
        let (mut app, _served, _) = serve(&[(ROOT, root), window, button, panel, same]);
        // Of two named alike, the first.
        assert_eq!(app.window("Demo").unwrap().id, WINDOW);
        assert_eq!(app.window("").unwrap().id, PANEL);
        let error = app.window("Other").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound, "{error}");
    }

    #[test]
    fn an_element_is_asked_for_an_action_by_that_actions_index() {
        let (mut app, _served, calls) = serve(&window());
        let taken = || {
            let taken = calls.try_iter().filter(|(call, _)| *call == "DoAction");
            taken.map(|(_, index)| index).collect::<Vec<_>>()
        };
        app.act(BUTTON, "press").unwrap();
        assert_eq!(taken(), [1]);
        let error = app.act(BUTTON, "toss").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound, "{error}");
        assert_eq!(taken(), []);
        app.act(BUTTON, "click").unwrap();
        assert_eq!(taken(), [0]);
    }

    // spec(OS): When a tree has more than 2000 elements, more than 64 levels under the window's element, or more than a mebibyte of text in its IDs, names, and actions, `ui_tree` returns the elements that come before the first one that would take it past one of those limits, in the order its JSON lists them.
    // spec(OS): An element whose `children` leaves out some of the elements under it has `unread` too, the number that it leaves out.
    #[test]
    fn a_tree_past_the_element_limit_is_read_up_to_the_first_element_that_does_not_fit() {
        // The panel's last child is the first element past the limit, and the
        // button after the panel comes after it.
        let root = Node {
            children: vec![PANEL, BUTTON],
            ..Node::default()
        };
        let panel = Node {
            children: vec![BUTTON; MAX_ELEMENTS - 1],
            ..Node::default()
        };
        let objects = [(WINDOW, root), (PANEL, panel), (BUTTON, Node::default())];
        let (mut app, _served, _) = serve(&objects);
        // A guard against a hang, far past the second that this read takes,
        // so that a busy machine can't make it late.
        app.limit = Duration::from_secs(60);
        let window = app.window("").unwrap();
        let [panel] = &window.children[..] else {
            panic!("{:?}", window.children);
        };
        assert_eq!(window.unread, 1);
        assert_eq!(panel.id, PANEL);
        assert_eq!(panel.children.len(), MAX_ELEMENTS - 2);
        assert_eq!(panel.unread, 1);
    }

    // spec(OS): When a tree has more than 2000 elements, more than 64 levels under the window's element, or more than a mebibyte of text in its IDs, names, and actions, `ui_tree` returns the elements that come before the first one that would take it past one of those limits, in the order its JSON lists them.
    // spec(OS): An element whose `children` leaves out some of the elements under it has `unread` too, the number that it leaves out.
    #[test]
    fn a_tree_past_the_depth_limit_is_read_up_to_the_first_element_too_deep() {
        // The element is its own child, between two buttons, so the tree
        // never ends.
        let looped = Node {
            children: vec![BUTTON, WINDOW, BUTTON],
            ..Node::default()
        };
        let (mut app, _served, _) = serve(&[(WINDOW, looped), (BUTTON, Node::default())]);
        let mut element = app.window("").unwrap();
        // Each level leaves out its last button, which comes after the first
        // element too deep, though it isn't too deep itself.
        for _ in 0..MAX_DEPTH {
            assert_eq!(element.unread, 1);
            let [button, child] = <[Element; 2]>::try_from(element.children).unwrap();
            assert_eq!(button.id, BUTTON);
            element = child;
        }
        // The element 64 levels under the window's has only elements too deep
        // under it.
        assert_eq!(element.children, []);
        assert_eq!(element.unread, 3);
    }

    // spec(OS): When a tree has more than 2000 elements, more than 64 levels under the window's element, or more than a mebibyte of text in its IDs, names, and actions, `ui_tree` returns the elements that come before the first one that would take it past one of those limits, in the order its JSON lists them.
    // spec(OS): An element whose `children` leaves out some of the elements under it has `unread` too, the number that it leaves out.
    #[test]
    fn a_tree_past_the_text_limit_is_read_up_to_the_first_element_that_does_not_fit() {
        // The window's element and the button hold the text, `MAX_TEXT` bytes
        // and `extra` more with the elements' IDs. Returns the IDs that the
        // window's element has under it, and its `unread`.
        let read = |extra: usize| {
            let ids = WINDOW.len() + 2 * PANEL.len() + BUTTON.len();
            let name = "x".repeat(MAX_TEXT / 2).leak();
            let root = Node {
                name,
                children: vec![PANEL, BUTTON, PANEL],
                ..Node::default()
            };
            let button = Node {
                name: "x".repeat(MAX_TEXT - name.len() - ids + extra).leak(),
                ..Node::default()
            };
            let objects = [(WINDOW, root), (BUTTON, button), (PANEL, Node::default())];
            let (mut app, _served, _) = serve(&objects);
            let window = app.window(name).unwrap();
            let read: Vec<String> = window.children.into_iter().map(|child| child.id).collect();
            (read, window.unread)
        };
        // At the limit, the whole tree fits.
        let (ids, unread) = read(0);
        assert_eq!(ids, [PANEL, BUTTON, PANEL]);
        assert_eq!(unread, 0);
        // A byte past it, the last panel is the first element that doesn't fit.
        let (ids, unread) = read(1);
        assert_eq!(ids, [PANEL, BUTTON]);
        assert_eq!(unread, 1);
        // Then the button, so the panel after it is left out, though it
        // would fit.
        let (ids, unread) = read(PANEL.len() + 1);
        assert_eq!(ids, [PANEL]);
        assert_eq!(unread, 2);
    }

    // spec(OS): When a tree has more than 2000 elements, more than 64 levels under the window's element, or more than a mebibyte of text in its IDs, names, and actions, `ui_tree` returns the elements that come before the first one that would take it past one of those limits, in the order its JSON lists them.
    #[test]
    fn an_elements_actions_are_read_up_to_the_first_name_that_does_not_fit() {
        // Returns the calls that the button under the window's element, which
        // is named `title`, gets about its actions, and what the read returns.
        let half: &str = "x".repeat(MAX_TEXT / 2).leak();
        let read = |title, name, actions| {
            let root = Node {
                name: title,
                children: vec![BUTTON],
                ..Node::default()
            };
            let button = Node {
                name,
                actions,
                ..Node::default()
            };
            let (mut app, _served, calls) = serve(&[(WINDOW, root), (BUTTON, button)]);
            let window = app.window(title);
            (calls.try_iter().collect::<Vec<_>>(), window)
        };
        // The second of its three actions' names fits alone, but not with the
        // first.
        let (calls, window) = read("", "", vec![half, half, "press"]);
        assert_eq!(calls, [("GetName", 0), ("GetName", 1)]);
        let window = window.unwrap();
        assert_eq!((window.children, window.unread), (vec![], 1));
        // Its own name doesn't fit, so none of its actions' names are read.
        let (calls, window) = read(half, half, vec!["click"]);
        assert_eq!(calls, []);
        let window = window.unwrap();
        assert_eq!((window.children, window.unread), (vec![], 1));
        // An element with too many actions is an error all the same.
        let (calls, window) = read(half, half, vec!["click"; MAX_ACTIONS + 1]);
        assert_eq!(calls, []);
        let error = window.unwrap_err();
        assert!(error.to_string().contains("actions"), "{error}");
    }

    #[test]
    fn a_tree_keeps_room_only_for_the_elements_still_to_read_that_fit() {
        let mut found = Found {
            elements: 1,
            text: 0,
            left: Vec::new(),
        };
        // Ten times as many as fit, which one message can hold.
        found.push(vec![String::new(); 10 * MAX_ELEMENTS]);
        let ids = &found.left[0];
        assert_eq!(ids.len(), MAX_ELEMENTS - 1);
        assert!(ids.capacity() < 2 * MAX_ELEMENTS, "{}", ids.capacity());
    }

    // spec(OS): A window whose element alone holds more than a mebibyte of text is a tool error, and so is an element that takes more than 32 actions, or an app that doesn't finish answering within 5 seconds.
    #[test]
    fn a_window_whose_element_alone_holds_more_text_than_the_limit_is_an_error() {
        // Its name and its action's name each fit in a message, but not both
        // in a tree.
        let name = "x".repeat(MAX_TEXT / 2).leak();
        let root = Node {
            name,
            actions: vec![name],
            ..Node::default()
        };
        let (mut app, _served, _) = serve(&[(WINDOW, root)]);
        let error = app.window(name).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded, "{error}");
        assert!(error.to_string().contains("text"), "{error}");
    }

    // spec(OS): A window whose element alone holds more than a mebibyte of text is a tool error, and so is an element that takes more than 32 actions, or an app that doesn't finish answering within 5 seconds.
    #[test]
    fn an_element_with_more_actions_than_the_limit_is_an_error() {
        let root = Node {
            actions: vec!["click"; MAX_ACTIONS + 1],
            ..Node::default()
        };
        let (mut app, _served, _) = serve(&[(WINDOW, root.clone())]);
        let error = app.window("").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded, "{error}");
        let (mut app, _served, calls) = serve(&[(WINDOW, root)]);
        let error = app.act(WINDOW, "click").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded, "{error}");
        assert!(calls.try_recv().is_err());
    }

    #[test]
    fn an_error_that_the_app_answers_is_an_error() {
        let (mut app, _served, _) = serve(&window());
        // The panel has no `Action` interface.
        let error = app.act(PANEL, "click").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Other, "{error}");
        assert!(
            error.to_string().contains("org.freedesktop.DBus.Error"),
            "{error}"
        );
        // One about an element under the window's fails the whole tree.
        let failed = "org.freedesktop.DBus.Error.Failed";
        let mut app = listing(failed, &[WINDOW], &[FADING]);
        let error = app.window(WINDOW).unwrap_err();
        assert!(error.to_string().contains(failed), "{error}");
    }

    /// Takes the client's side of the handshake on `stream`, and says Hello,
    /// as an app does on its bus, and returns what comes after the answer.
    fn connect(stream: UnixStream) -> BufReader<UnixStream> {
        let mut reader = BufReader::new(stream);
        let auth = Command::Auth(Some(AuthMechanism::External), Some(b"1000".to_vec()));
        let writer = reader.get_mut();
        writer
            .write_all(format!("\0{auth}\r\n").as_bytes())
            .unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("OK "), "{line:?}");
        let hello = Message::method_call("/org/freedesktop/DBus", "Hello")
            .interface(BUS)
            .destination(BUS)
            .build(&())
            .unwrap();
        let writer = reader.get_mut();
        writer.write_all(b"BEGIN\r\n").unwrap();
        writer.write_all(hello.data().bytes()).unwrap();
        let name = next_message(&mut reader).unwrap();
        assert_eq!(name.body().deserialize::<String>().unwrap(), UNIQUE_NAME);
        reader
    }

    /// The next message that comes on `reader`, until the other end closes
    /// the connection.
    fn next_message(reader: &mut BufReader<UnixStream>) -> Option<Message> {
        let mut bytes = vec![0; PRIMARY];
        reader.read_exact(&mut bytes).ok()?;
        let (_, len) = PrimaryHeader::parse_with_len(&bytes).unwrap();
        bytes.resize(len, 0);
        reader.read_exact(&mut bytes[PRIMARY..]).ok()?;
        Some(Message::from_parts(bytes, &mut Vec::new()).unwrap())
    }

    /// An app that answers each call with what `answer` makes of it.
    pub(crate) fn answering(mut answer: impl FnMut(&Message) -> Vec<u8> + Send + 'static) -> App {
        let (theirs, ours) = UnixStream::pair().unwrap();
        thread::spawn(move || {
            let mut reader = connect(theirs);
            while let Some(call) = next_message(&mut reader) {
                if reader.get_mut().write_all(&answer(&call)).is_err() {
                    break;
                }
            }
        });
        App::accept(ours).unwrap()
    }

    /// An element that goes away once it has said that it takes one action.
    const FADING: &str = "/org/a11y/atspi/accessible/3";

    /// The path that at-spi2-core lists for a child that is missing.
    const NULL: &str = "/org/a11y/atspi/null";

    /// An app that lists `windows`, and lists `children` under the window's
    /// element, which is named by its path, as each element is. It has only
    /// the window's element, the button, the panel, and, until it is asked for
    /// its action's name, [`FADING`], and it answers a call to any other object
    /// with the error `gone`.
    fn listing(gone: &'static str, windows: &[&'static str], children: &[&'static str]) -> App {
        let (windows, children) = (windows.to_vec(), children.to_vec());
        answering(move |call| {
            let header = call.header();
            let path = header.path().unwrap().as_str();
            let member = header.member().unwrap().as_str();
            let under = match path {
                ROOT => &windows[..],
                WINDOW => &children[..],
                _ => &[],
            };
            let reply = Message::method_return(&header);
            let reply = match (path, member) {
                (ROOT | WINDOW | BUTTON | PANEL | FADING, "GetChildren") => {
                    let child = |path: &&str| ("", OwnedObjectPath::try_from(*path).unwrap());
                    reply.build(&under.iter().map(child).collect::<Vec<_>>())
                }
                (WINDOW | BUTTON | PANEL, "GetInterfaces") => reply.build(&vec![ACCESSIBLE]),
                (FADING, "GetInterfaces") => reply.build(&vec![ACCESSIBLE, ACTION]),
                (WINDOW | BUTTON | PANEL | FADING, "GetRole") => reply.build(&0u32),
                (WINDOW | BUTTON | PANEL | FADING, "Get") => {
                    let (interface, _) = call.body().deserialize::<(String, String)>().unwrap();
                    match &interface[..] {
                        ACTION => reply.build(&Variant::from(1)),
                        _ => reply.build(&Variant::from(path)),
                    }
                }
                _ => Message::error(&header, gone).build(&"no such object"),
            };
            reply.unwrap().data().bytes().to_vec()
        })
    }

    // spec(OS): `ui_tree` leaves out an element that the app lists but no longer has, as when it goes away while the tree is read.
    #[test]
    fn an_element_that_goes_away_is_left_out_and_the_rest_are_read() {
        const GONE: &str = "/org/a11y/atspi/accessible/4";
        // at-spi2-core and Qt answer with the first, and GTK 4 with the second.
        for error in [
            "org.freedesktop.DBus.Error.UnknownObject",
            "org.freedesktop.DBus.Error.UnknownMethod",
        ] {
            for gone in [GONE, NULL, FADING] {
                // Another window's element goes away before its name is read.
                let mut app = listing(error, &[GONE, WINDOW], &[BUTTON, gone, PANEL]);
                let window = app.window(WINDOW).unwrap();
                let ids: Vec<&str> = window.children.iter().map(|child| &child.id[..]).collect();
                assert_eq!(ids, [BUTTON, PANEL], "{error} {gone}");
                assert_eq!(window.unread, 0, "{error} {gone}");
            }
        }
    }

    // spec(OS): Such an element counts toward those limits, but not in `unread`.
    #[test]
    fn an_element_that_goes_away_counts_toward_the_limits_but_not_in_unread() {
        // With the window's element, the last button is one element too many.
        let mut children = vec![BUTTON; MAX_ELEMENTS];
        children[0] = NULL;
        let gone = "org.freedesktop.DBus.Error.UnknownObject";
        let mut app = listing(gone, &[WINDOW], &children);
        // A guard against a hang, as for the element limit.
        app.limit = Duration::from_secs(60);
        let window = app.window(WINDOW).unwrap();
        assert_eq!(window.children.len(), MAX_ELEMENTS - 2);
        assert_eq!(window.unread, 1);
    }

    // spec(OS): A window whose own element goes away is a tool error.
    #[test]
    fn a_window_whose_own_element_goes_away_is_an_error() {
        let gone = "org.freedesktop.DBus.Error.UnknownObject";
        let mut app = listing(gone, &[FADING], &[]);
        let error = app.window(FADING).unwrap_err();
        assert!(error.to_string().contains(gone), "{error}");
    }

    #[test]
    fn a_reply_that_does_not_parse_is_an_error() {
        // A header that doesn't parse leaves no way to find the next
        // message, so the connection ends.
        let mut app = answering(|_| vec![b'X'; 64]);
        let error = app.window("").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionAborted, "{error}");
        let error = app.window("").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionAborted, "{error}");

        // A reply whose body has another type than the method's.
        let mut app = answering(|call| {
            let reply = Message::method_return(&call.header()).build(&"a string");
            reply.unwrap().data().bytes().to_vec()
        });
        let error = app.window("").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{error}");
    }

    #[test]
    fn an_apps_long_error_text_is_cut_at_a_character() {
        // 600 bytes of three-byte characters, none of which ends at the cut.
        let text = "€".repeat(200);
        let mut app = answering(move |call| {
            let reply = Message::error(&call.header(), "org.example.Error").build(&text);
            reply.unwrap().data().bytes().to_vec()
        });
        let error = app.window("").unwrap_err().to_string();
        let text = error.split_once(": ").unwrap().1;
        assert!(text.ends_with('…'), "{error}");
        assert!(text.len() <= MAX_ERROR + '…'.len_utf8(), "{error}");
    }

    #[test]
    fn a_message_longer_than_the_limit_is_an_error_and_the_next_is_read() {
        let mut first = true;
        let mut app = answering(move |call| {
            let reply = match mem::take(&mut first) {
                true => Message::method_return(&call.header()).build(&"x".repeat(MAX_MESSAGE)),
                false => Message::error(&call.header(), "org.example.Error").build(&"no"),
            };
            reply.unwrap().data().bytes().to_vec()
        });
        let error = app.window("").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded, "{error}");
        // The long message is passed over, and the app's next answer read.
        let error = app.window("").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Other, "{error}");
        assert!(error.to_string().contains("org.example.Error"), "{error}");
    }

    // spec(OS): A window whose element alone holds more than a mebibyte of text is a tool error, and so is an element that takes more than 32 actions, or an app that doesn't finish answering within 5 seconds.
    #[test]
    fn an_app_that_does_not_answer_in_time_is_an_error() {
        let (theirs, ours) = UnixStream::pair().unwrap();
        let app = thread::spawn(move || connect(theirs));
        let mut compositor = App::accept(ours).unwrap();
        // The app keeps its end open, and never answers.
        let _app = app.join().unwrap();
        let started = Instant::now();
        let error = compositor.window("").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
        assert!(started.elapsed() >= TIME_LIMIT);
    }

    #[test]
    fn an_app_that_does_not_say_hello_in_time_is_an_error() {
        let (theirs, ours) = UnixStream::pair().unwrap();
        let app = thread::spawn(move || {
            let mut reader = BufReader::new(theirs);
            let auth = Command::Auth(Some(AuthMechanism::External), None);
            let writer = reader.get_mut();
            writer
                .write_all(format!("\0{auth}\r\n").as_bytes())
                .unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            reader.get_mut().write_all(b"BEGIN\r\n").unwrap();
            reader
        });
        let started = Instant::now();
        let error = App::accept(ours).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
        assert!(started.elapsed() >= TIME_LIMIT);
        drop(app.join().unwrap());
    }

    #[test]
    fn the_handshake_takes_only_external_and_no_file_descriptors() {
        let (theirs, ours) = UnixStream::pair().unwrap();
        let app = thread::spawn(move || {
            let mut reader = BufReader::new(theirs);
            let mut answers = Vec::new();
            let lines = [
                "\0AUTH ANONYMOUS\r\n",
                "AUTH EXTERNAL 31303030\r\n",
                "NEGOTIATE_UNIX_FD\r\n",
            ];
            for line in lines {
                reader.get_mut().write_all(line.as_bytes()).unwrap();
                let mut answer = String::new();
                reader.read_line(&mut answer).unwrap();
                answers.push(answer);
            }
            let hello = Message::method_call("/org/freedesktop/DBus", "Hello")
                .interface(BUS)
                .build(&())
                .unwrap();
            reader.get_mut().write_all(b"BEGIN\r\n").unwrap();
            reader.get_mut().write_all(hello.data().bytes()).unwrap();
            next_message(&mut reader).unwrap();
            answers
        });
        App::accept(ours).unwrap();
        let answers = app.join().unwrap();
        assert_eq!(answers[0], "REJECTED EXTERNAL\r\n");
        assert!(answers[1].starts_with("OK "), "{answers:?}");
        assert_eq!(answers[2], "ERROR\r\n");
    }

    #[test]
    fn each_call_from_the_app_is_answered_with_an_error() {
        let (theirs, ours) = UnixStream::pair().unwrap();
        let app = thread::spawn(move || {
            let mut reader = connect(theirs);
            // An app embeds itself in the registry's desktop, which no
            // registry answers here.
            let embed = Message::method_call(ROOT, "Embed")
                .interface("org.a11y.atspi.Socket")
                .build(&())
                .unwrap();
            reader.get_mut().write_all(embed.data().bytes()).unwrap();
            loop {
                let message = next_message(&mut reader).unwrap();
                if message.message_type() == Type::Error {
                    break message.header().error_name().unwrap().to_string();
                }
                let reply = Message::method_return(&message.header()).build(&vec!["x".to_owned()]);
                reader
                    .get_mut()
                    .write_all(reply.unwrap().data().bytes())
                    .unwrap();
            }
        });
        let mut compositor = App::accept(ours).unwrap();
        // Each reply is malformed, but the app's call is answered first.
        compositor.window("").unwrap_err();
        assert_eq!(
            app.join().unwrap(),
            "org.freedesktop.DBus.Error.UnknownMethod"
        );
    }
}
