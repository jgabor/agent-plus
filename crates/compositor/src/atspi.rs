//! A client for the accessibility data that an app serves over AT-SPI, on a
//! D-Bus connection to it alone, with no bus in between. It reads the tree
//! of an app's elements, and asks an element to take one of its actions.
//!
//! The app chose every byte that comes back, so a reply that doesn't parse,
//! a tree past [`MAX_ELEMENTS`], [`MAX_DEPTH`], or [`MAX_TEXT`], an element
//! with more than [`MAX_ACTIONS`], a message larger than [`MAX_MESSAGE`], and
//! an app that doesn't finish answering within [`TIME_LIMIT`] are each an
//! error. After an error, what the app sends next may not parse, so the
//! caller drops the connection, and makes a new one.
//!
//! `zbus` writes and parses the messages and the lines of the handshake, and
//! this module does its own I/O on a blocking socket, so no async runtime
//! runs in the compositor.

use std::io::{self, ErrorKind, Read, Write};
use std::mem;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use zbus::connection::handshake::{AuthMechanism, Command};
use zbus::message::{Message, PrimaryHeader, Type};
use zbus::wire::export::serde::Serialize;
use zbus::wire::{DynamicDeserialize, DynamicType, OwnedObjectPath, OwnedVariant};

/// The time that one call of [`App::connect`], [`App::tree`], or
/// [`App::act`] waits for the app at most, in all.
pub const TIME_LIMIT: Duration = Duration::from_secs(5);

/// The most elements that a tree holds.
pub const MAX_ELEMENTS: usize = 2000;

/// The most levels of elements under the one that a tree starts at.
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

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const ACTION: &str = "org.a11y.atspi.Action";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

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
    /// The elements under it.
    pub children: Vec<Element>,
}

/// What a tree has found so far.
struct Found {
    elements: usize,
    /// The bytes of its IDs, names, and action names.
    text: usize,
}

impl Found {
    /// Counts `bytes` more text, which may take the tree past [`MAX_TEXT`].
    fn text(&mut self, bytes: usize) -> io::Result<()> {
        self.text += bytes;
        if self.text > MAX_TEXT {
            return Err(too_many(format!(
                "the tree holds more than {MAX_TEXT} bytes of text"
            )));
        }
        Ok(())
    }
}

/// A connection to one app.
pub struct App {
    stream: UnixStream,
    /// What the app sent that hasn't been taken yet.
    buffer: Vec<u8>,
    /// When the call in progress gives up.
    deadline: Instant,
}

impl App {
    /// Authenticates to the app at the other end of `stream`, as D-Bus's
    /// `EXTERNAL` mechanism does, with the user this process runs as. The
    /// stream is made blocking.
    pub fn connect(stream: UnixStream) -> io::Result<App> {
        stream.set_nonblocking(false)?;
        let mut app = App {
            stream,
            buffer: Vec::new(),
            deadline: Instant::now() + TIME_LIMIT,
        };
        // SAFETY: `geteuid` takes nothing, and can't fail.
        let user = unsafe { libc::geteuid() }.to_string().into_bytes();
        let auth = Command::Auth(Some(AuthMechanism::External), Some(user));
        app.write(format!("\0{auth}\r\n").as_bytes())?;
        match app.read_line()? {
            Command::Ok(_) => app.write(format!("{}\r\n", Command::Begin).as_bytes())?,
            other => return Err(malformed(format!("the app answered `{other}`"))),
        }
        Ok(app)
    }

    /// Reads the tree of elements that starts at `id`.
    pub fn tree(&mut self, id: &str) -> io::Result<Element> {
        self.deadline = Instant::now() + TIME_LIMIT;
        let mut found = Found {
            elements: 1,
            text: id.len(),
        };
        self.element(id.to_owned(), 0, &mut found)
    }

    /// Asks the element `id` to take the action named `action`.
    pub fn act(&mut self, id: &str, action: &str) -> io::Result<()> {
        self.deadline = Instant::now() + TIME_LIMIT;
        let names = self.actions(id)?;
        let Some(index) = names.iter().position(|name| name == action) else {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                format!("the element takes no action `{action}`"),
            ));
        };
        let [done] = self.calls([call(id, ACTION, "DoAction", &(index as i32))?])?;
        if body::<bool>(&done)? {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "the app didn't take the action `{action}`"
            )))
        }
    }

    /// Reads the element `id`, `depth` levels under the one the tree starts
    /// at, and the elements under it. `found` counts this one, and its ID.
    fn element(&mut self, id: String, depth: usize, found: &mut Found) -> io::Result<Element> {
        let (mut element, paths) = self.one(id, depth, found)?;
        element.children = paths
            .into_iter()
            .map(|path| self.element(path, depth + 1, found))
            .collect::<io::Result<_>>()?;
        Ok(element)
    }

    /// Reads the element `id` without the elements under it, and returns
    /// their IDs. What the app sent drops here, before they are read, so each
    /// level of the tree holds only what `found` counts.
    fn one(
        &mut self,
        id: String,
        depth: usize,
        found: &mut Found,
    ) -> io::Result<(Element, Vec<String>)> {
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
        found.text(name.len())?;
        let children = body::<Vec<(String, OwnedObjectPath)>>(&children)?;
        found.elements += children.len();
        if found.elements > MAX_ELEMENTS {
            return Err(too_many(format!(
                "the tree holds more than {MAX_ELEMENTS} elements"
            )));
        }
        if !children.is_empty() && depth == MAX_DEPTH {
            return Err(too_many(format!(
                "the tree is more than {MAX_DEPTH} levels deep"
            )));
        }
        found.text(children.iter().map(|(_, path)| path.len()).sum())?;
        let (position, size) = if interfaces.iter().any(|i| i == COMPONENT) {
            let (x, y, width, height) = body::<(i32, i32, i32, i32)>(&extents)?;
            (Some((x, y)), Some((width, height)))
        } else {
            (None, None)
        };
        let actions = if interfaces.iter().any(|i| i == ACTION) {
            self.action_names(&id, &count)?
        } else {
            Vec::new()
        };
        found.text(actions.iter().map(String::len).sum())?;
        let element = Element {
            id,
            role: role.to_owned(),
            name,
            position,
            size,
            actions,
            children: Vec::new(),
        };
        // A reference also names the app's connection to a bus, and there is
        // none here.
        let paths = children.into_iter().map(|(_, path)| path.to_string());
        Ok((element, paths.collect()))
    }

    /// The names of the actions that the element `id` takes, by their
    /// indexes.
    fn actions(&mut self, id: &str) -> io::Result<Vec<String>> {
        let [count] = self.calls([call(id, PROPERTIES, "Get", &(ACTION, "NActions"))?])?;
        self.action_names(id, &count)
    }

    /// The names of the actions that the element `id` takes, given `count`,
    /// the reply that counts them.
    fn action_names(&mut self, id: &str, count: &Message) -> io::Result<Vec<String>> {
        let count = property::<i32>(count)?;
        let count = usize::try_from(count)
            .map_err(|_| malformed(format!("the element takes {count} actions")))?;
        if count > MAX_ACTIONS {
            return Err(too_many(format!(
                "the element takes more than {MAX_ACTIONS} actions"
            )));
        }
        (0..count as i32)
            .map(|index| {
                let [name] = self.calls([call(id, ACTION, "GetName", &index)?])?;
                body::<String>(&name)
            })
            .collect()
    }

    /// Sends the calls together, and returns the replies to them in the same
    /// order. A message that answers none of them is passed over.
    fn calls<const N: usize>(&mut self, calls: [Message; N]) -> io::Result<[Message; N]> {
        for message in &calls {
            self.write(message.data().bytes())?;
        }
        let mut replies = [const { None }; N];
        while replies.iter().any(Option::is_none) {
            let message = self.read_message()?;
            if !matches!(message.message_type(), Type::MethodReturn | Type::Error) {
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

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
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
    fn read_message(&mut self) -> io::Result<Message> {
        while self.buffer.len() < PRIMARY {
            self.fill()?;
        }
        let (_, len) = PrimaryHeader::parse_with_len(&self.buffer[..PRIMARY]).map_err(malformed)?;
        if len > MAX_MESSAGE {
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

    /// The time left before the deadline, or an error once it has passed.
    fn left(&self) -> io::Result<Duration> {
        match self.deadline.checked_duration_since(Instant::now()) {
            Some(left) if !left.is_zero() => Ok(left),
            _ => Err(late()),
        }
    }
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

/// The body of `reply`, or the error that the app answered with.
fn body<T: for<'d> DynamicDeserialize<'d>>(reply: &Message) -> io::Result<T> {
    if reply.message_type() == Type::Error {
        let header = reply.header();
        let name = header.error_name().map_or("an error", |name| name.as_str());
        let mut text = reply.body().deserialize::<String>().unwrap_or_default();
        if text.len() > MAX_ERROR {
            text.truncate(text.floor_char_boundary(MAX_ERROR));
            text.push('…');
        }
        return Err(io::Error::other(format!("the app answered {name}: {text}")));
    }
    reply.body().deserialize().map_err(malformed)
}

/// The value of the property that `reply` holds.
fn property<T: TryFrom<OwnedVariant, Error = zbus::Error>>(reply: &Message) -> io::Result<T> {
    T::try_from(body::<OwnedVariant>(reply)?).map_err(malformed)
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
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread;
    use zbus::connection::{self, Connection};
    use zbus::{Guid, interface};

    const ROOT: &str = "/org/a11y/atspi/accessible/root";
    const BUTTON: &str = "/org/a11y/atspi/accessible/1";
    const PANEL: &str = "/org/a11y/atspi/accessible/2";

    /// What the served app holds for one of its objects.
    #[derive(Clone, Default)]
    struct Node {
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
        done: Sender<i32>,
    }

    // From at-spi2-core's xml/Action.xml.
    #[interface(name = "org.a11y.atspi.Action")]
    impl Action {
        #[zbus(property)]
        fn n_actions(&self) -> i32 {
            self.names.len() as i32
        }

        fn get_name(&self, index: i32) -> String {
            self.names[index as usize].to_owned()
        }

        fn do_action(&self, index: i32) -> bool {
            self.done.send(index).unwrap();
            true
        }
    }

    /// An app that serves `objects` at their paths, on a connection to it
    /// alone, its end of which zbus serves, and the indexes of the actions
    /// that it is asked to take.
    fn serve(objects: &[(&'static str, Node)]) -> (App, Connection, Receiver<i32>) {
        let (theirs, ours) = UnixStream::pair().unwrap();
        let client = thread::spawn(move || App::connect(ours));
        let (done, acted) = mpsc::channel();
        let mut app = connection::Builder::unix_stream(theirs)
            .server(Guid::generate())
            .p2p();
        for (path, node) in objects {
            app = app.serve_at(*path, Accessible(node.clone()));
            if let Some(extents) = node.extents {
                app = app.serve_at(*path, Component(extents));
            }
            if !node.actions.is_empty() {
                let names = node.actions.clone();
                let done = done.clone();
                app = app.serve_at(*path, Action { names, done });
            }
        }
        let app = zbus::block_on(app.build()).unwrap();
        (client.join().unwrap().unwrap(), app, acted)
    }

    /// A window with a button that takes two actions, and a panel with no
    /// place, whose role AT-SPI doesn't number.
    fn window() -> [(&'static str, Node); 3] {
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
        [(ROOT, root), (BUTTON, button), (PANEL, panel)]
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
        };
        let panel = Element {
            id: PANEL.to_owned(),
            role: "unknown".to_owned(),
            name: String::new(),
            position: None,
            size: None,
            actions: Vec::new(),
            children: Vec::new(),
        };
        let window = Element {
            id: ROOT.to_owned(),
            role: "frame".to_owned(),
            name: "Demo".to_owned(),
            position: Some((0, 0)),
            size: Some((640, 480)),
            actions: Vec::new(),
            children: vec![button, panel],
        };
        assert_eq!(app.tree(ROOT).unwrap(), window);
    }

    #[test]
    fn an_element_is_asked_for_an_action_by_that_actions_index() {
        let (mut app, _served, acted) = serve(&window());
        app.act(BUTTON, "press").unwrap();
        assert_eq!(acted.recv().unwrap(), 1);
        let error = app.act(BUTTON, "toss").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound, "{error}");
        app.act(BUTTON, "click").unwrap();
        assert_eq!(acted.recv().unwrap(), 0);
    }

    #[test]
    fn a_tree_with_more_elements_than_the_limit_is_an_error() {
        let root = Node {
            children: vec![BUTTON; MAX_ELEMENTS],
            ..Node::default()
        };
        let (mut app, _served, _) = serve(&[(ROOT, root), (BUTTON, Node::default())]);
        let error = app.tree(ROOT).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded, "{error}");
    }

    #[test]
    fn a_tree_deeper_than_the_limit_is_an_error() {
        // The element is its own child, so the tree never ends.
        let looped = Node {
            children: vec![ROOT],
            ..Node::default()
        };
        let (mut app, _served, _) = serve(&[(ROOT, looped)]);
        let error = app.tree(ROOT).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded, "{error}");
        assert!(error.to_string().contains("levels deep"), "{error}");
    }

    #[test]
    fn a_tree_with_more_text_than_the_limit_is_an_error() {
        // Each name fits in a message, but not both in a tree.
        let name = "x".repeat(MAX_TEXT / 2 + 1).leak();
        let root = Node {
            name,
            children: vec![BUTTON],
            ..Node::default()
        };
        let button = Node {
            name,
            ..Node::default()
        };
        let (mut app, _served, _) = serve(&[(ROOT, root), (BUTTON, button)]);
        let error = app.tree(ROOT).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded, "{error}");
        assert!(error.to_string().contains("text"), "{error}");
    }

    #[test]
    fn an_element_with_more_actions_than_the_limit_is_an_error() {
        let root = Node {
            actions: vec!["click"; MAX_ACTIONS + 1],
            ..Node::default()
        };
        let (mut app, _served, _) = serve(&[(ROOT, root.clone())]);
        let error = app.tree(ROOT).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded, "{error}");
        let (mut app, _served, acted) = serve(&[(ROOT, root)]);
        let error = app.act(ROOT, "click").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded, "{error}");
        assert!(acted.try_recv().is_err());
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
    }

    /// Takes the client's side of the handshake on `stream`, as an app
    /// would, and returns what comes after it.
    fn accept(stream: UnixStream) -> BufReader<UnixStream> {
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        reader.read_until(b'\n', &mut line).unwrap();
        assert!(line.starts_with(b"\0AUTH EXTERNAL "), "{line:?}");
        let ok = Command::Ok(Guid::generate().into());
        reader
            .get_mut()
            .write_all(format!("{ok}\r\n").as_bytes())
            .unwrap();
        line.clear();
        reader.read_until(b'\n', &mut line).unwrap();
        assert_eq!(line, b"BEGIN\r\n");
        reader
    }

    /// The next call that comes on `reader`, until the client closes the
    /// connection.
    fn next_call(reader: &mut BufReader<UnixStream>) -> Option<Message> {
        let mut bytes = vec![0; PRIMARY];
        reader.read_exact(&mut bytes).ok()?;
        let (_, len) = PrimaryHeader::parse_with_len(&bytes).unwrap();
        bytes.resize(len, 0);
        reader.read_exact(&mut bytes[PRIMARY..]).ok()?;
        Some(Message::from_parts(bytes, &mut Vec::new()).unwrap())
    }

    /// An app that answers each call with what `answer` makes of it.
    fn answering(mut answer: impl FnMut(&Message) -> Vec<u8> + Send + 'static) -> App {
        let (theirs, ours) = UnixStream::pair().unwrap();
        thread::spawn(move || {
            let mut reader = accept(theirs);
            while let Some(call) = next_call(&mut reader) {
                if reader.get_mut().write_all(&answer(&call)).is_err() {
                    break;
                }
            }
        });
        App::connect(ours).unwrap()
    }

    #[test]
    fn a_reply_that_does_not_parse_is_an_error() {
        let mut app = answering(|_| vec![b'X'; 64]);
        let error = app.tree(ROOT).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{error}");

        // A reply whose body has another type than the method's.
        let mut app = answering(|call| {
            let reply = Message::method_return(&call.header()).build(&"a string");
            reply.unwrap().data().bytes().to_vec()
        });
        let error = app.tree(ROOT).unwrap_err();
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
        let error = app.tree(ROOT).unwrap_err().to_string();
        let text = error.split_once(": ").unwrap().1;
        assert!(text.ends_with('…'), "{error}");
        assert!(text.len() <= MAX_ERROR + '…'.len_utf8(), "{error}");
    }

    #[test]
    fn a_message_longer_than_the_limit_is_an_error() {
        let mut app = answering(|call| {
            let long = "x".repeat(MAX_MESSAGE);
            let reply = Message::method_return(&call.header()).build(&long);
            reply.unwrap().data().bytes().to_vec()
        });
        let error = app.tree(ROOT).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded, "{error}");
    }

    #[test]
    fn an_app_that_does_not_answer_in_time_is_an_error() {
        let (theirs, ours) = UnixStream::pair().unwrap();
        let app = thread::spawn(move || accept(theirs));
        let mut client = App::connect(ours).unwrap();
        // The app keeps its end open, and never answers.
        let _app = app.join().unwrap();
        let started = Instant::now();
        let error = client.tree(ROOT).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
        assert!(started.elapsed() >= TIME_LIMIT);
    }
}
