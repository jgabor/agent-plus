//! The Model Context Protocol (MCP) server protocol that the guest's built-in
//! server and `ap mcp` share.
//!
//! Its tests read `SPEC.md`.
//!
//! [`answer`], [`read_line`], and [`read_http`] read one JSON-RPC 2.0
//! message, and pick the protocol version from [`VERSIONS`] per request.
//! [`Request::answer`] lists the tools that [`Offered`] enables, validates
//! tool arguments, runs `batch` steps in order, and formats each tool's
//! [`Carried`] result or error as JSON. Transport framing (HTTP in the guest, stdio in `ap mcp`), tool
//! execution, and what a client's [`Message::Cancelled`] stops live in the
//! callers, which supply [`Host`].

#![forbid(unsafe_code)]

pub use acp::Id;
use acp::{Envelope, Error};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use extensions::json::{self, Value};

/// The server's name, which it gives in its answer to `initialize`, and
/// which each adapter registers it under.
pub const NAME: &str = "ap";
/// The most bytes of key names, text, an element's ID, an action's name, or
/// an agent's or a run's name that one tool argument carries.
pub const MAX_TEXT: usize = 4096;
/// The most bytes of the prompt that one call of another agent carries.
pub const MAX_PROMPT: usize = 32 * 1024;
/// The most steps a batch takes.
pub const MAX_STEPS: usize = 32;
/// The versions of MCP the server speaks, newest first.
pub const VERSIONS: [&str; 3] = ["2026-07-28", "2025-11-25", "2025-06-18"];
/// The stateless MCP version carried in per-request `_meta`.
const MODERN: &str = VERSIONS[0];
/// The handshake MCP versions negotiated through `initialize`, newest first.
const LEGACY_VERSIONS: [&str; 2] = ["2025-11-25", "2025-06-18"];
/// JSON-RPC error code when MCP HTTP headers don't match the request body or
/// required headers are missing or malformed (`HeaderMismatch`).
pub const HEADER_MISMATCH: i32 = -32020;
/// JSON-RPC error code when a request names a protocol version the server
/// doesn't speak (`UnsupportedProtocolVersion`).
pub const UNSUPPORTED_PROTOCOL_VERSION: i32 = -32022;

/// Each tool that calls an agent, from SPEC.md's `Agents calling agents`,
/// with its arguments, as `tools/list` lists them.
const AGENT_TOOLS: &str = concat!(
    r#"{"name":"list_agents","description":"Returns the names of the agents you "#,
    r#"may call, as a JSON array, sorted.","#,
    r#""inputSchema":{"type":"object","properties":{},"additionalProperties":false}},"#,
    r#"{"name":"start_agent","description":"Starts a run of the agent, with the "#,
    r#"prompt as its first turn, and returns when that turn ends, as a JSON object "#,
    r#"of run, the run's name, stop, the turn's stop reason, or null while the turn "#,
    r#"goes on, and text, what the agent wrote in the turn so far. The run stays "#,
    r#"open for message_agent until you stop it, or your own run ends.","#,
    r#""inputSchema":{"type":"object","properties":{"agent":{"type":"string","#,
    r#""description":"The agent's name, as list_agents gives it."},"#,
    r#""prompt":{"type":"string"}},"#,
    r#""required":["agent","prompt"],"additionalProperties":false}},"#,
    r#"{"name":"message_agent","description":"Sends the prompt to a run that you "#,
    r#"started, and returns when that turn ends, as start_agent does.","#,
    r#""inputSchema":{"type":"object","properties":{"run":{"type":"string","#,
    r#""description":"The run's name, as start_agent gives it."},"#,
    r#""prompt":{"type":"string"}},"#,
    r#""required":["run","prompt"],"additionalProperties":false}},"#,
    r#"{"name":"wait_agent","description":"Returns when the turn of a run that you "#,
    r#"started ends, as start_agent does. Call it when a turn returned with a null "#,
    r#"stop.","#,
    r#""inputSchema":{"type":"object","properties":{"run":{"type":"string","#,
    r#""description":"The run's name, as start_agent gives it."}},"#,
    r#""required":["run"],"additionalProperties":false}},"#,
    r#"{"name":"stop_agent","description":"Stops a run that you started.","#,
    r#""inputSchema":{"type":"object","properties":{"run":{"type":"string","#,
    r#""description":"The run's name, as start_agent gives it."}},"#,
    r#""required":["run"],"additionalProperties":false}}"#,
);

/// Each computer-use tool in SPEC.md's `OS` tables that the server has,
/// with its arguments, as `tools/list` lists them.
const COMPUTER_TOOLS: &str = concat!(
    r#"{"name":"screenshot","description":"Returns the whole screen as a PNG.","#,
    r#""inputSchema":{"type":"object","properties":{},"additionalProperties":false}},"#,
    r#"{"name":"pointer_move","description":"Moves the pointer. Coordinates are "#,
    r#"screen pixels, counted from the top left corner.","#,
    r#""inputSchema":{"type":"object","properties":{"#,
    r#""x":{"type":"integer","minimum":0},"y":{"type":"integer","minimum":0}},"#,
    r#""required":["x","y"],"additionalProperties":false}},"#,
    r#"{"name":"click","description":"Moves the pointer there and clicks. "#,
    r#"Coordinates are screen pixels, counted from the top left corner.","#,
    r#""inputSchema":{"type":"object","properties":{"#,
    r#""x":{"type":"integer","minimum":0},"y":{"type":"integer","minimum":0},"#,
    r#""button":{"type":"string","enum":["left","middle","right"],"default":"left"},"#,
    r#""count":{"type":"integer","minimum":1,"maximum":3,"default":1,"#,
    r#""description":"2 for a double click, 3 for a triple click"}},"#,
    r#""required":["x","y"],"additionalProperties":false}},"#,
    r#"{"name":"drag","description":"Presses the left button at x and y, moves "#,
    r#"to to_x and to_y, and releases it. Coordinates are screen pixels, counted "#,
    r#"from the top left corner.","#,
    r#""inputSchema":{"type":"object","properties":{"#,
    r#""x":{"type":"integer","minimum":0},"y":{"type":"integer","minimum":0},"#,
    r#""to_x":{"type":"integer","minimum":0},"to_y":{"type":"integer","minimum":0}},"#,
    r#""required":["x","y","to_x","to_y"],"additionalProperties":false}},"#,
    r#"{"name":"scroll","description":"Moves the pointer there, and turns the "#,
    r#"wheel dx steps right and dy steps down, where a negative count turns it "#,
    r#"left or up. Coordinates are screen pixels, counted from the top left "#,
    r#"corner.","#,
    r#""inputSchema":{"type":"object","properties":{"#,
    r#""x":{"type":"integer","minimum":0},"y":{"type":"integer","minimum":0},"#,
    r#""dx":{"type":"integer"},"dy":{"type":"integer"}},"#,
    r#""required":["x","y","dx","dy"],"additionalProperties":false}},"#,
    r#"{"name":"key","description":"Presses the keys in order, and releases "#,
    r#"them in reverse order.","#,
    r#""inputSchema":{"type":"object","properties":{"keys":{"type":"string","#,
    r#""description":"Key names joined by +, such as ctrl+l or Return. ctrl, alt, "#,
    r#"shift, and super name the modifiers, and every other key name is an XKB "#,
    r#"keysym name."}},"required":["keys"],"additionalProperties":false}},"#,
    r#"{"name":"type","description":"Types the text.","#,
    r#""inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"#,
    r#""required":["text"],"additionalProperties":false}},"#,
    r#"{"name":"windows","description":"Lists the windows, each with its ID, title, "#,
    r#"app ID, position, size, and whether it has the keyboard, as a JSON array of "#,
    r#"objects with id, title, app_id, x, y, width, height, and focused. x and y "#,
    r#"are the window's top left corner, in screen pixels.","#,
    r#""inputSchema":{"type":"object","properties":{},"additionalProperties":false}},"#,
    r#"{"name":"launch","description":"Starts the program, with no shell, and "#,
    r#"returns the ID of the first window it opens, or says that none opened "#,
    r#"within 10 seconds, or that the program ended first, with its exit "#,
    r#"status.","#,
    r#""inputSchema":{"type":"object","properties":{"command":{"type":"array","#,
    r#""items":{"type":"string"},"minItems":1,"description":"The program, then "#,
    r#"its arguments."}},"required":["command"],"additionalProperties":false}},"#,
    r#"{"name":"focus","description":"Raises the window and gives it the keyboard.","#,
    r#""inputSchema":{"type":"object","properties":{"window":{"type":"integer","#,
    r#""minimum":1,"maximum":4294967295,"description":"The window's ID, as windows "#,
    r#"gives it."}},"required":["window"],"additionalProperties":false}},"#,
    r#"{"name":"move","description":"Moves the window's top left corner to x and "#,
    r#"y, in screen pixels, and resizes it to width and height when given them. "#,
    r#"The window stays wholly on the screen.","#,
    r#""inputSchema":{"type":"object","properties":{"window":{"type":"integer","#,
    r#""minimum":1,"maximum":4294967295,"description":"The window's ID, as windows "#,
    r#"gives it."},"x":{"type":"integer","minimum":0},"#,
    r#""y":{"type":"integer","minimum":0},"#,
    r#""width":{"type":"integer","minimum":1},"height":{"type":"integer","minimum":1}},"#,
    r#""required":["window","x","y"],"additionalProperties":false}},"#,
    r#"{"name":"close","description":"Asks the window to close, as its own close "#,
    r#"button would.","#,
    r#""inputSchema":{"type":"object","properties":{"window":{"type":"integer","#,
    r#""minimum":1,"maximum":4294967295,"description":"The window's ID, as windows "#,
    r#"gives it."}},"required":["window"],"additionalProperties":false}},"#,
    r#"{"name":"capture","description":"Returns the window as a PNG.","#,
    r#""inputSchema":{"type":"object","properties":{"window":{"type":"integer","#,
    r#""minimum":1,"maximum":4294967295,"description":"The window's ID, as windows "#,
    r#"gives it."}},"required":["window"],"additionalProperties":false}},"#,
    r#"{"name":"ui_tree","description":"Returns the window's UI tree, from its "#,
    r#"app's accessibility data, as a JSON object for the window's element. Each "#,
    r#"element has id, role, name, actions, and children, which are elements, and "#,
    r#"x, y, width, and height in screen pixels when it has a place on the screen. "#,
    r#"A tree past 2000 elements, 64 levels, or a mebibyte of text stops at the "#,
    r#"first element past them, and an element whose children leave some out has "#,
    r#"unread, the number left out.","#,
    r#""inputSchema":{"type":"object","properties":{"window":{"type":"integer","#,
    r#""minimum":1,"maximum":4294967295,"description":"The window's ID, as windows "#,
    r#"gives it."}},"required":["window"],"additionalProperties":false}},"#,
    r#"{"name":"ui_act","description":"Performs one of the element's actions, such "#,
    r#"as pressing a button.","#,
    r#""inputSchema":{"type":"object","properties":{"window":{"type":"integer","#,
    r#""minimum":1,"maximum":4294967295,"description":"The window's ID, as windows "#,
    r#"gives it."},"element":{"type":"string","description":"The element's id, "#,
    r#"as ui_tree gives it."},"action":{"type":"string","description":"One of "#,
    r#"the element's actions, as ui_tree gives them."}},"#,
    r#""required":["window","element","action"],"additionalProperties":false}},"#,
    r#"{"name":"batch","description":"Runs the steps in order as one call, each as "#,
    r#"its own call would, and stops at the first that fails. Each step that sends "#,
    r#"input or changes a window waits for the screen to settle before the next "#,
    r#"starts. Returns how many steps ran, then the last one's result. A step "#,
    r#"can't be batch, or a tool that calls an agent.","#,
    r#""inputSchema":{"type":"object","properties":{"steps":{"type":"array","#,
    r#""minItems":1,"maxItems":32,"items":{"type":"object","properties":{"#,
    r#""name":{"type":"string","description":"The tool's name."},"#,
    r#""arguments":{"type":"object","description":"The tool's arguments."}},"#,
    r#""required":["name"],"additionalProperties":false}}},"#,
    r#""required":["steps"],"additionalProperties":false}}"#,
);

/// The names of the tools that call an agent, in `tools/list` order.
pub const AGENT_TOOL_NAMES: &[&str] = &[
    "list_agents",
    "start_agent",
    "message_agent",
    "wait_agent",
    "stop_agent",
];

/// The names of the computer-use tools, in `tools/list` order.
pub const COMPUTER_TOOL_NAMES: &[&str] = &[
    "screenshot",
    "pointer_move",
    "click",
    "drag",
    "scroll",
    "key",
    "type",
    "windows",
    "launch",
    "focus",
    "move",
    "close",
    "capture",
    "ui_tree",
    "ui_act",
    "batch",
];

/// Which category a tool of `ap`'s own MCP server belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    /// A tool for calling agents (`POLICY` allows an agent).
    Agent,
    /// A computer-use tool (`OS desktop`).
    Computer,
}

/// Which category `name` belongs to on `ap`'s own MCP server, or `None` when
/// the server has no tool with that name.
pub fn tool_kind(name: &str) -> Option<ToolKind> {
    if AGENT_TOOL_NAMES.contains(&name) {
        Some(ToolKind::Agent)
    } else if COMPUTER_TOOL_NAMES.contains(&name) {
        Some(ToolKind::Computer)
    } else {
        None
    }
}

/// Which tools the server offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offered {
    /// The computer-use tools, which a boot with a desktop has.
    pub computer: bool,
    /// The tools that call an agent, which an agent whose `POLICY` allows
    /// an agent has.
    pub agents: bool,
}

impl Offered {
    /// Whether the server offers the tool `name` under `self`.
    pub fn offers(self, name: &str) -> bool {
        match tool_kind(name) {
            Some(ToolKind::Agent) => self.agents,
            Some(ToolKind::Computer) => self.computer,
            None => false,
        }
    }

    /// Whether the server offers any tool at all under `self`.
    pub fn any(self) -> bool {
        self.agents || self.computer
    }

    /// Every tool name offered under `self`, in `tools/list` order.
    pub fn tool_names(self) -> impl Iterator<Item = &'static str> {
        AGENT_TOOL_NAMES
            .iter()
            .filter(move |_| self.agents)
            .chain(COMPUTER_TOOL_NAMES.iter().filter(move |_| self.computer))
            .copied()
    }
}

/// The tools a step of a batch can be.
const COMPUTER: Offered = Offered {
    computer: true,
    agents: false,
};

/// A point on the screen, counted in pixels from the top left corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Point {
    /// Horizontal offset from the left edge of the screen, in pixels.
    pub x: u16,
    /// Vertical offset from the top edge of the screen, in pixels.
    pub y: u16,
}

/// A mouse button for `click`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

/// A window, as `windows` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    /// What names the window for as long as the compositor runs.
    pub id: u32,
    /// Its title, empty when it has none.
    pub title: String,
    /// The ID of the app that drew it, empty when it gave none.
    pub app_id: String,
    /// Horizontal offset of its top left corner on the screen, in pixels.
    pub x: i32,
    /// Vertical offset of its top left corner on the screen, in pixels.
    pub y: i32,
    /// Its width, in pixels.
    pub width: u32,
    /// Its height, in pixels.
    pub height: u32,
    /// Whether it has the keyboard.
    pub focused: bool,
}

/// What a tool asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tool {
    /// Returns the whole screen as a PNG.
    Screenshot,
    /// Moves the pointer to this point.
    PointerMove(Point),
    /// Moves the pointer to `at` and clicks `button` `count` times (1 to 3).
    Click {
        at: Point,
        button: Button,
        count: u8,
    },
    /// Presses the left button at `from`, moves to `to`, and releases it.
    Drag { from: Point, to: Point },
    /// Moves the pointer to `at` and turns the wheel `dx` steps right and
    /// `dy` steps down.
    Scroll { at: Point, dx: i16, dy: i16 },
    /// Presses the `+`-joined key names in order and releases them in reverse.
    Key(String),
    /// Types this text, with line endings normalized to `\n`.
    Type(String),
    /// Lists the open windows.
    Windows,
    /// Starts the program named by the first element with the rest as its
    /// arguments, and waits for its first window.
    Launch(Vec<String>),
    /// Raises the window with this ID and gives it the keyboard.
    Focus(u32),
    /// Moves the window's top left corner to `to`, and resizes it to `size`
    /// when given.
    Move {
        window: u32,
        to: Point,
        size: Option<(u16, u16)>,
    },
    /// Asks the window with this ID to close.
    Close(u32),
    /// Captures the window with this ID as a PNG.
    Capture(u32),
    /// Returns the accessibility UI tree of the window with this ID as JSON.
    UiTree(u32),
    /// Performs `action` on `element` in the window with ID `window`.
    UiAct {
        window: u32,
        element: String,
        action: String,
    },
    /// Lists the agents the caller may call.
    ListAgents,
    /// Starts a run of `agent` with `prompt` as its first turn.
    StartAgent { agent: String, prompt: String },
    /// Sends `prompt` to the run named `run`.
    MessageAgent { run: String, prompt: String },
    /// Waits for the turn of the run named `run` to end.
    WaitAgent { run: String },
    /// Stops the run named `run`.
    StopAgent { run: String },
}

/// What became of a tool that was carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Carried {
    /// A screenshot's PNG, or a window's.
    Png(Vec<u8>),
    /// The windows, in the order the compositor gave them.
    Windows(Vec<Window>),
    /// A window's UI tree, as JSON.
    Tree(String),
    /// The tool sent its input, or changed a window, and the screen
    /// settled.
    Settled,
    /// The tool sent its input, or changed a window, and the screen was
    /// still changing when the time limit passed.
    Unsettled,
    /// The window with this ID opened, and the screen settled, if
    /// `settled`.
    Opened { window: u32, settled: bool },
    /// The agents the caller may call, in the order the host gave them.
    Agents(Vec<String>),
    /// A turn of the called run named `run`, with ACP's stop reason `stop`
    /// once it ended, or `None` while it goes on, and `text`, what the
    /// agent wrote in it so far.
    Turn {
        run: String,
        stop: Option<String>,
        text: String,
    },
    /// The called run stopped.
    Stopped,
}

/// Carries out a tool, or says why it wasn't.
pub type Host<'a> = &'a dyn Fn(&Tool) -> Result<Carried, String>;

/// One HTTP request header that MCP's streamable HTTP transport carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Header<'a> {
    /// The header wasn't sent.
    #[default]
    Missing,
    /// The header was sent with this value, with HTTP optional whitespace
    /// trimmed.
    Present(&'a str),
    /// The header was sent more than once, or wasn't valid UTF-8.
    Malformed,
}

/// The MCP HTTP headers of one streamable HTTP `POST` request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HttpHeaders<'a> {
    /// `MCP-Protocol-Version`
    pub protocol_version: Header<'a>,
    /// `Mcp-Method`
    pub method: Header<'a>,
    /// `Mcp-Name`
    pub name: Header<'a>,
}

/// A JSON-RPC answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// A result or a legacy-era error, for a request the server read.
    /// Over HTTP, answered with `200 OK`.
    Result(String),
    /// An error that refuses the request: a malformed message (with a `null`
    /// ID), an unsupported protocol version, a header mismatch, or a
    /// `2026-07-28` request missing required `_meta`. Over HTTP, answered
    /// with `400 Bad Request`.
    Refused(String),
    /// A `2026-07-28` request for a method the server doesn't implement
    /// (`-32601`). Over HTTP, answered with `404 Not Found`.
    NotFound(String),
}

impl Answer {
    /// The JSON-RPC message as JSON, for transports without HTTP statuses.
    pub fn json(&self) -> &str {
        match self {
            Answer::Result(json) | Answer::Refused(json) | Answer::NotFound(json) => json,
        }
    }
}

/// The answer to the JSON-RPC message in `body`, or `None` for one that
/// takes none: a notification, or a client's answer.
pub fn answer(body: &[u8], offered: Offered, host: Host) -> Option<Answer> {
    match read_line(body) {
        Message::Request(request) => Some(request.answer(offered, host)),
        Message::Answered(answer) => Some(answer),
        Message::Cancelled(_) | Message::Quiet => None,
    }
}

/// Reads the JSON-RPC message in `line`, for a transport without HTTP headers,
/// such as stdio (`ap mcp`).
pub fn read_line(line: &[u8]) -> Message {
    read(line, None)
}

/// Reads the JSON-RPC message in `body` from an HTTP `POST` carrying
/// `headers`.
pub fn read_http(body: &[u8], headers: HttpHeaders<'_>) -> Message {
    read(body, Some(headers))
}

/// What a client's JSON-RPC message is to the server.
#[derive(Debug)]
pub enum Message {
    /// A request, which [`Request::answer`] answers.
    Request(Request),
    /// A message that this answers, whatever the server offers, because it
    /// can't be served.
    Answered(Answer),
    /// `notifications/cancelled`, by which a client gives up on its request
    /// with this ID. It takes no answer.
    Cancelled(Id),
    /// Any other message that takes no answer.
    Quiet,
}

/// A request that the server serves.
#[derive(Debug)]
pub struct Request {
    pub id: Id,
    /// Whether it is served as `2026-07-28` says, and not as the older
    /// versions do.
    pub modern: bool,
    method: String,
    params: Option<Value>,
}

impl Request {
    /// Whether it asks for `initialize`, with which a client of an older
    /// version starts.
    pub fn initializes(&self) -> bool {
        !self.modern && self.method == "initialize"
    }

    /// Whether it calls a tool, so that its answer may take a while.
    pub fn calls_tool(&self) -> bool {
        self.method == "tools/call"
    }

    /// The answer, with the tools `offered`, which `host` carries out.
    pub fn answer(&self, offered: Offered, host: Host) -> Answer {
        let (id, method, params) = (&self.id, self.method.as_str(), self.params.as_ref());
        let result = match (method, self.modern) {
            ("server/discover", true) => Ok(discover()),
            ("initialize", false) => Ok(initialize(params)),
            ("ping", false) => Ok("{}".to_owned()),
            ("tools/list", modern) => Ok(tools(offered, modern)),
            ("tools/call", modern) => call(params, offered, host, modern),
            (_, modern) => {
                let message = format!("no method is named {method:?}");
                let error = error(id, Error::METHOD_NOT_FOUND, &message);
                return match modern {
                    true => Answer::NotFound(error),
                    false => Answer::Result(error),
                };
            }
        };
        Answer::Result(match result {
            Ok(result) => ok(id, &result),
            Err((code, message)) => error(id, code, &message),
        })
    }
}

/// What `_meta` in `params` says about `io.modelcontextprotocol/protocolVersion`.
enum MetaVersion<'a> {
    /// No `_meta`, or `_meta` has no `io.modelcontextprotocol/protocolVersion`.
    Absent,
    /// `_meta` is present, and isn't a JSON object.
    NotObject,
    /// `_meta` names this protocol version.
    Named(&'a str),
    /// `_meta` is malformed (repeated key or non-string version).
    Invalid(&'static str),
}

fn read_meta_version(params: Option<&Value>) -> MetaVersion<'_> {
    let Some(meta) = params.and_then(|params| params.get("_meta")) else {
        return MetaVersion::Absent;
    };
    let Value::Object(members) = meta else {
        return MetaVersion::NotObject;
    };
    if json::repeated(members).is_some() {
        return MetaVersion::Invalid("params._meta has a repeated key");
    }
    match meta.get("io.modelcontextprotocol/protocolVersion") {
        None => MetaVersion::Absent,
        Some(Value::String(version)) => MetaVersion::Named(version),
        Some(_) => MetaVersion::Invalid("io.modelcontextprotocol/protocolVersion is text"),
    }
}

/// The ID of the request that `notifications/cancelled` with `params` gives
/// up on, if it names one.
fn cancelled(params: Option<&Value>) -> Option<Id> {
    match params?.get("requestId")? {
        Value::String(id) => Some(Id::String(id.clone())),
        Value::Number(id) => id.parse().ok().map(Id::Number),
        _ => None,
    }
}

/// Reads the message in `body`, which came with the headers `http` if it came
/// over HTTP.
fn read(body: &[u8], http: Option<HttpHeaders<'_>>) -> Message {
    let refused = |answer| Message::Answered(Answer::Refused(answer));
    let http_version = http.map(|h| h.protocol_version).unwrap_or(Header::Missing);
    let message = std::str::from_utf8(body).ok().and_then(json::parse);
    let Some(message) = message else {
        let error = error(&Id::Null, Error::PARSE, "the body isn't JSON");
        return refused(error);
    };
    // MCP's IDs are never null.
    let (id, method, params) = match Envelope::read(message) {
        Ok(Envelope::Request { id, method, params }) if id != Id::Null => (id, method, params),
        Ok(Envelope::Notification { method, params }) => {
            if let Some(refusal) = refuse_bad_http_version(&Id::Null, http_version) {
                return Message::Answered(refusal);
            }
            if http_version == Header::Present(MODERN)
                && let Some(headers) = http
                && let Err(reason) =
                    validate_modern_headers(headers, &method, params.as_ref(), true)
            {
                return refused(error(&Id::Null, HEADER_MISMATCH, &reason));
            }
            return match method.as_str() {
                "notifications/cancelled" => {
                    cancelled(params.as_ref()).map_or(Message::Quiet, Message::Cancelled)
                }
                _ => Message::Quiet,
            };
        }
        Ok(Envelope::Response { id, .. }) if id != Id::Null => {
            return refuse_bad_http_version(&Id::Null, http_version)
                .map_or(Message::Quiet, Message::Answered);
        }
        _ => {
            let message = "the body isn't a JSON-RPC 2.0 message";
            return refused(error(&Id::Null, Error::INVALID_REQUEST, message));
        }
    };
    if let Some(refusal) = refuse_bad_http_version(&id, http_version) {
        return Message::Answered(refusal);
    }
    let http_modern = http_version == Header::Present(MODERN);
    match &params {
        None => {}
        Some(Value::Object(members)) if json::repeated(members).is_none() => {}
        Some(_) => {
            let err = error(&id, Error::INVALID_PARAMS, "params is an object");
            return Message::Answered(if http_modern {
                Answer::Refused(err)
            } else {
                Answer::Result(err)
            });
        }
    }
    let version_mismatch = |header: &str, body: &str| {
        refused(error(
            &id,
            HEADER_MISMATCH,
            &format!(
                "Header mismatch: MCP-Protocol-Version header '{header}' does not match body value '{body}'"
            ),
        ))
    };
    let modern = match (http_version, read_meta_version(params.as_ref())) {
        (Header::Present(MODERN), MetaVersion::Named(MODERN)) => true,
        (Header::Present(MODERN), MetaVersion::Named(other)) => {
            return version_mismatch(MODERN, other);
        }
        (Header::Present(MODERN), MetaVersion::Absent | MetaVersion::NotObject) => {
            return refused(error(
                &id,
                Error::INVALID_PARAMS,
                "params._meta needs io.modelcontextprotocol/protocolVersion",
            ));
        }
        (_, MetaVersion::Invalid(reason)) => {
            return refused(error(&id, Error::INVALID_PARAMS, reason));
        }
        (Header::Present(legacy), MetaVersion::Named(MODERN)) => {
            return version_mismatch(legacy, MODERN);
        }
        (Header::Missing, MetaVersion::Named(MODERN)) => true,
        (_, MetaVersion::Named(other)) => {
            return refused(unsupported_version(&id, other));
        }
        (_, MetaVersion::Absent | MetaVersion::NotObject) => false,
    };

    if modern {
        if let Err(reason) = validate_client_capabilities(params.as_ref()) {
            return refused(error(&id, Error::INVALID_PARAMS, reason));
        }
        if let Some(headers) = http
            && let Err(reason) =
                validate_modern_headers(headers, &method, params.as_ref(), http_modern)
        {
            return refused(error(&id, HEADER_MISMATCH, &reason));
        }
    }
    Message::Request(Request {
        id,
        modern,
        method,
        params,
    })
}

/// Refuses an HTTP request whose `MCP-Protocol-Version` header is malformed
/// or names a version the server doesn't speak.
fn refuse_bad_http_version(id: &Id, version: Header<'_>) -> Option<Answer> {
    match version {
        Header::Missing => None,
        Header::Malformed => Some(Answer::Refused(error(
            id,
            HEADER_MISMATCH,
            "Header mismatch: malformed MCP-Protocol-Version header",
        ))),
        Header::Present(version) if !valid_header_value(version) => Some(Answer::Refused(error(
            id,
            HEADER_MISMATCH,
            "Header mismatch: MCP-Protocol-Version contains invalid characters",
        ))),
        Header::Present(version) if VERSIONS.contains(&version) => None,
        Header::Present(version) => Some(Answer::Refused(unsupported_version(id, version))),
    }
}

/// Checks that `params._meta["io.modelcontextprotocol/clientCapabilities"]` is
/// a JSON object with no repeated keys, as `2026-07-28` requires.
fn validate_client_capabilities(params: Option<&Value>) -> Result<(), &'static str> {
    let caps = params
        .and_then(|params| params.get("_meta"))
        .and_then(|meta| meta.get("io.modelcontextprotocol/clientCapabilities"));
    match caps {
        Some(Value::Object(members)) if json::repeated(members).is_none() => Ok(()),
        Some(Value::Object(_)) => {
            Err("io.modelcontextprotocol/clientCapabilities has a repeated key")
        }
        Some(_) => Err("io.modelcontextprotocol/clientCapabilities is an object"),
        None => Err("params._meta needs io.modelcontextprotocol/clientCapabilities"),
    }
}

/// Checks that every byte in an HTTP header value is RFC 9110 field-value
/// visible ASCII (`0x21..=0x7E`), space (`0x20`), or tab (`0x09`).
fn valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| matches!(byte, b'\t' | b' '..=b'~'))
}

/// Decodes an `Mcp-Name` header value, handling the `=?base64?...?=` sentinel.
fn decode_header_name(raw: &str) -> Result<String, &'static str> {
    if !valid_header_value(raw) {
        return Err("Header mismatch: Mcp-Name contains invalid characters");
    }
    if let Some(encoded) = raw
        .strip_prefix("=?base64?")
        .and_then(|rest| rest.strip_suffix("?="))
    {
        let decoded = STANDARD
            .decode(encoded)
            .map_err(|_| "Header mismatch: Mcp-Name has invalid base64 encoding")?;
        String::from_utf8(decoded)
            .map_err(|_| "Header mismatch: Mcp-Name decoded bytes aren't UTF-8")
    } else {
        Ok(raw.to_owned())
    }
}

/// Validates `Mcp-Method` and `Mcp-Name` against the JSON-RPC body. When
/// `required` is true (an HTTP request whose `MCP-Protocol-Version` header
/// names `2026-07-28`), missing standard headers are rejected; otherwise only
/// headers that were sent are validated.
fn validate_modern_headers(
    headers: HttpHeaders<'_>,
    method: &str,
    params: Option<&Value>,
    required: bool,
) -> Result<(), String> {
    match headers.method {
        Header::Missing if required => {
            return Err("Header mismatch: missing Mcp-Method header".to_owned());
        }
        Header::Missing => {}
        Header::Malformed => {
            return Err("Header mismatch: malformed Mcp-Method header".to_owned());
        }
        Header::Present(header_method) => {
            if !valid_header_value(header_method) {
                return Err("Header mismatch: Mcp-Method contains invalid characters".to_owned());
            }
            if header_method != method {
                return Err(format!(
                    "Header mismatch: Mcp-Method header value '{header_method}' does not match body value '{method}'"
                ));
            }
        }
    }
    let expected_name = match method {
        "tools/call" | "prompts/get" => params
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str),
        "resources/read" => params
            .and_then(|params| params.get("uri"))
            .and_then(Value::as_str),
        _ => None,
    };
    match (expected_name, headers.name) {
        (_, Header::Malformed) => Err("Header mismatch: malformed Mcp-Name header".to_owned()),
        (Some(_), Header::Missing) if required => {
            Err("Header mismatch: missing Mcp-Name header".to_owned())
        }
        (Some(expected), Header::Present(raw)) => {
            let decoded = decode_header_name(raw).map_err(str::to_owned)?;
            if decoded != expected {
                return Err(format!(
                    "Header mismatch: Mcp-Name header value '{decoded}' does not match body value '{expected}'"
                ));
            }
            Ok(())
        }
        (None, Header::Present(_))
            if matches!(method, "tools/call" | "prompts/get" | "resources/read") =>
        {
            Err("Header mismatch: Mcp-Name header does not match body".to_owned())
        }
        _ => Ok(()),
    }
}

/// A JSON-RPC result response, for the request `id`, as JSON.
fn ok(id: &Id, result: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#)
}

/// A JSON-RPC error, for the request `id`, as JSON.
pub fn error(id: &Id, code: i32, message: &str) -> String {
    let message = json::string(message);
    format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{code},"message":{message}}}}}"#)
}

/// MCP's `UnsupportedProtocolVersionError` (`-32022`), listing `2026-07-28`
/// alone and echoing `requested`.
fn unsupported_version(id: &Id, requested: &str) -> String {
    let requested = json::string(requested);
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{UNSUPPORTED_PROTOCOL_VERSION},"message":"Unsupported protocol version","data":{{"supported":["{MODERN}"],"requested":{requested}}}}}}}"#
    )
}

/// Per-response `_meta` identifying the server in `2026-07-28` results.
fn server_info_meta() -> String {
    format!(
        r#"{{"io.modelcontextprotocol/serverInfo":{{"name":"{NAME}","version":"{}"}}}}"#,
        env!("CARGO_PKG_VERSION")
    )
}

/// What `server/discover` answers in `2026-07-28`.
fn discover() -> String {
    format!(
        r#"{{"resultType":"complete","supportedVersions":["{MODERN}"],"capabilities":{{"tools":{{}}}},"ttlMs":0,"cacheScope":"private","_meta":{}}}"#,
        server_info_meta()
    )
}

/// What `initialize` answers in the legacy form: the version the client asked
/// for if that is `2025-11-25` or `2025-06-18`, or else `2025-11-25`.
fn initialize(params: Option<&Value>) -> String {
    let asked = params.and_then(|params| params.get("protocolVersion"));
    let asked = asked.and_then(Value::as_str);
    let version = (LEGACY_VERSIONS.iter())
        .find(|version| Some(**version) == asked)
        .unwrap_or(&LEGACY_VERSIONS[0]);
    format!(
        r#"{{"protocolVersion":"{version}","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"{NAME}","version":"{}"}}}}"#,
        env!("CARGO_PKG_VERSION")
    )
}

/// What `tools/list` answers: the tools `offered`, those that call an agent
/// first.
fn tools(offered: Offered, modern: bool) -> String {
    let lists = [
        (offered.agents, AGENT_TOOLS),
        (offered.computer, COMPUTER_TOOLS),
    ];
    let listed: Vec<&str> = (lists.into_iter())
        .filter(|(offered, tools)| *offered && !tools.is_empty())
        .map(|(_, tools)| tools)
        .collect();
    if modern {
        format!(
            r#"{{"resultType":"complete","tools":[{}],"ttlMs":0,"cacheScope":"private","_meta":{}}}"#,
            listed.join(","),
            server_info_meta()
        )
    } else {
        format!(r#"{{"tools":[{}]}}"#, listed.join(","))
    }
}

/// What `tools/call` answers: the tool's result, a tool error, or a
/// JSON-RPC error for a call that names no tool the server offers.
fn call(
    params: Option<&Value>,
    offered: Offered,
    host: Host,
    modern: bool,
) -> Result<String, (i32, String)> {
    let name = params.and_then(|params| params.get("name"));
    let Some(name) = name.and_then(Value::as_str) else {
        return Err((
            Error::INVALID_PARAMS,
            "tools/call needs the tool's name".to_owned(),
        ));
    };
    let arguments = params.and_then(|params| params.get("arguments"));
    let result = match name {
        "batch" if offered.computer => batch(arguments, offered, host),
        _ => carried(name, arguments, offered, host)
            .map_err(|reason| (Error::INVALID_PARAMS, reason))?,
    };
    Ok(result.json(modern))
}

/// What a tool's call returns: the items of its content, as JSON, and
/// whether it failed.
struct Outcome {
    content: String,
    failed: bool,
}

impl Outcome {
    /// A result that says `text`, and fails if `failed`.
    fn text(text: &str, failed: bool) -> Outcome {
        let text = json::string(text);
        Outcome {
            content: format!(r#"{{"type":"text","text":{text}}}"#),
            failed,
        }
    }

    /// The result as JSON, with `isError` when it failed, and `resultType`
    /// plus server metadata in `2026-07-28`.
    fn json(&self, modern: bool) -> String {
        let failed = if self.failed {
            r#","isError":true"#
        } else {
            ""
        };
        if modern {
            format!(
                r#"{{"resultType":"complete","content":[{}]{failed},"_meta":{}}}"#,
                self.content,
                server_info_meta()
            )
        } else {
            format!(r#"{{"content":[{}]{failed}}}"#, self.content)
        }
    }
}

/// Carries out the tool `name` with `arguments`, and returns its result, a
/// tool error for a bad argument or a refusal, or why no tool that is
/// `offered` has that name.
fn carried(
    name: &str,
    arguments: Option<&Value>,
    offered: Offered,
    host: Host,
) -> Result<Outcome, String> {
    let request = match tool(name, arguments, offered) {
        None => return Err(format!("no tool is named {name:?}")),
        Some(Err(reason)) => return Ok(Outcome::text(&reason, true)),
        Some(Ok(request)) => request,
    };
    let done = |text: &str| Outcome::text(text, false);
    Ok(match host(&request) {
        Ok(Carried::Png(png)) => Outcome {
            content: format!(
                r#"{{"type":"image","data":"{}","mimeType":"image/png"}}"#,
                STANDARD.encode(png)
            ),
            failed: false,
        },
        Ok(Carried::Windows(windows)) => done(&windows_json(&windows)),
        Ok(Carried::Tree(tree)) => done(&tree),
        Ok(Carried::Settled) => done(&format!("Done. {SETTLED}")),
        Ok(Carried::Unsettled) => done(&format!("Done. {UNSETTLED}")),
        Ok(Carried::Opened { window, settled }) => done(&format!(
            "Opened window {window}. {}",
            if settled { SETTLED } else { UNSETTLED }
        )),
        Ok(Carried::Agents(mut agents)) => {
            agents.sort();
            let each: Vec<String> = agents.iter().map(|agent| json::string(agent)).collect();
            done(&format!("[{}]", each.join(",")))
        }
        Ok(Carried::Turn { run, stop, text }) => done(&format!(
            r#"{{"run":{},"stop":{},"text":{}}}"#,
            json::string(&run),
            stop.map_or_else(|| "null".to_owned(), |stop| json::string(&stop)),
            json::string(&text)
        )),
        Ok(Carried::Stopped) => done("The run stopped."),
        Err(reason) => Outcome::text(&reason, true),
    })
}

/// What `batch` returns. It carries out each step in turn, as its own call
/// would, so a step that sends input waits for the screen before the next
/// starts, until a step fails. A step that names no computer-use tool, or
/// names `batch`, fails, so no batch waits on an agent's turn. The result
/// is a text that says how many steps ran, the failed one included, and
/// how many there are, and then the last step's result, and fails when that
/// step failed. Steps that aren't a list of steps are a bad argument, and
/// run nothing.
fn batch(arguments: Option<&Value>, offered: Offered, host: Host) -> Outcome {
    let steps = Arguments::read("batch", &["steps"], arguments).and_then(|read| read.steps());
    let steps = match steps {
        Ok(steps) => steps,
        Err(reason) => return Outcome::text(&reason, true),
    };
    let mut ran = 0;
    let last = loop {
        let (name, arguments) = steps[ran];
        ran += 1;
        let outcome = match name {
            "batch" => Outcome::text("a step can't be batch", true),
            _ if offered.agents && agent_tool(name, None).is_some() => {
                Outcome::text("a step can't call an agent", true)
            }
            _ => carried(name, arguments, COMPUTER, host)
                .unwrap_or_else(|reason| Outcome::text(&reason, true)),
        };
        if outcome.failed || ran == steps.len() {
            break outcome;
        }
    };
    let plural = if steps.len() == 1 { "" } else { "s" };
    let count = Outcome::text(
        &format!("Ran {ran} of {} step{plural}.", steps.len()),
        false,
    );
    Outcome {
        content: format!("{},{}", count.content, last.content),
        failed: last.failed,
    }
}

/// What a tool that waits says when the screen settled, and when it didn't.
const SETTLED: &str = "The screen settled.";
const UNSETTLED: &str = "The screen was still changing when the time limit passed.";

/// `windows` as JSON: an array of objects, each with a window's `id`,
/// `title`, `app_id`, `x`, `y`, `width`, `height`, and `focused`.
fn windows_json(windows: &[Window]) -> String {
    let each: Vec<String> = (windows.iter())
        .map(|window| {
            format!(
                r#"{{"id":{},"title":{},"app_id":{},"x":{},"y":{},"width":{},"height":{},"focused":{}}}"#,
                window.id,
                json::string(&window.title),
                json::string(&window.app_id),
                window.x,
                window.y,
                window.width,
                window.height,
                window.focused
            )
        })
        .collect();
    format!("[{}]", each.join(","))
}

/// What the tool `name` asks for with `arguments`, or why the arguments are
/// wrong, or `None` if no tool that is `offered` has that name.
fn tool(name: &str, arguments: Option<&Value>, offered: Offered) -> Option<Result<Tool, String>> {
    let computer = (offered.computer).then(|| computer_tool(name, arguments));
    let agents = || (offered.agents).then(|| agent_tool(name, arguments));
    computer.flatten().or_else(|| agents().flatten())
}

/// What the tool that calls an agent named `name` asks for with
/// `arguments`, or why the arguments are wrong, or `None` if no such tool
/// has that name.
fn agent_tool(name: &str, arguments: Option<&Value>) -> Option<Result<Tool, String>> {
    let names: &[&str] = match name {
        "list_agents" => &[],
        "start_agent" => &["agent", "prompt"],
        "message_agent" => &["run", "prompt"],
        "wait_agent" | "stop_agent" => &["run"],
        _ => return None,
    };
    Some(
        Arguments::read(name, names, arguments).and_then(|arguments| {
            Ok(match name {
                "list_agents" => Tool::ListAgents,
                "start_agent" => Tool::StartAgent {
                    agent: arguments.name("agent")?,
                    prompt: arguments.prompt()?,
                },
                "message_agent" => Tool::MessageAgent {
                    run: arguments.name("run")?,
                    prompt: arguments.prompt()?,
                },
                "wait_agent" => Tool::WaitAgent {
                    run: arguments.name("run")?,
                },
                _ => Tool::StopAgent {
                    run: arguments.name("run")?,
                },
            })
        }),
    )
}

/// What the computer-use tool `name` asks for with `arguments`, or why the
/// arguments are wrong, or `None` if no such tool has that name.
fn computer_tool(name: &str, arguments: Option<&Value>) -> Option<Result<Tool, String>> {
    let names: &[&str] = match name {
        "windows" => &[],
        "launch" => &["command"],
        "focus" | "close" | "capture" | "ui_tree" => &["window"],
        "ui_act" => &["window", "element", "action"],
        "move" => &["window", "x", "y", "width", "height"],
        "screenshot" => &[],
        "pointer_move" => &["x", "y"],
        "click" => &["x", "y", "button", "count"],
        "drag" => &["x", "y", "to_x", "to_y"],
        "scroll" => &["x", "y", "dx", "dy"],
        "key" => &["keys"],
        "type" => &["text"],
        _ => return None,
    };
    Some(
        Arguments::read(name, names, arguments).and_then(|arguments| {
            let at = || -> Result<Point, String> {
                let x = arguments.number("x", 0, u16::MAX.into(), None)?;
                let y = arguments.number("y", 0, u16::MAX.into(), None)?;
                Ok(point(x, y))
            };
            let steps = |name| arguments.number(name, i16::MIN.into(), i16::MAX.into(), None);
            let window = || -> Result<u32, String> {
                Ok(arguments.number("window", 1, u32::MAX.into(), None)? as u32)
            };
            Ok(match name {
                "windows" => Tool::Windows,
                "launch" => Tool::Launch(arguments.texts("command")?),
                "focus" => Tool::Focus(window()?),
                "move" => Tool::Move {
                    window: window()?,
                    to: at()?,
                    size: arguments.size()?,
                },
                "close" => Tool::Close(window()?),
                "capture" => Tool::Capture(window()?),
                "ui_tree" => Tool::UiTree(window()?),
                "ui_act" => Tool::UiAct {
                    window: window()?,
                    element: arguments.text("element")?,
                    action: arguments.text("action")?,
                },
                "screenshot" => Tool::Screenshot,
                "pointer_move" => Tool::PointerMove(at()?),
                "click" => Tool::Click {
                    at: at()?,
                    button: arguments.button()?,
                    count: arguments.number("count", 1, 3, Some(1))? as u8,
                },
                "drag" => Tool::Drag {
                    from: at()?,
                    to: point(
                        arguments.number("to_x", 0, u16::MAX.into(), None)?,
                        arguments.number("to_y", 0, u16::MAX.into(), None)?,
                    ),
                },
                "scroll" => Tool::Scroll {
                    at: at()?,
                    dx: steps("dx")? as i16,
                    dy: steps("dy")? as i16,
                },
                "key" => Tool::Key(arguments.text("keys")?),
                _ => Tool::Type(lines(&arguments.text("text")?)?),
            })
        }),
    )
}

/// `text` to type, with each line's end, a line feed, a carriage return, or
/// the two together, as one line feed. No key types any other control
/// character but a tab, so text with one is refused.
fn lines(text: &str) -> Result<String, String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    match (text.chars()).find(|c| c.is_control() && !matches!(c, '\n' | '\t')) {
        Some(control) => Err(format!(
            "text has the control character {control:?}, which no key types"
        )),
        None => Ok(text),
    }
}

/// A point from coordinates that [`Arguments::number`] has kept to a
/// `u16`'s range.
fn point(x: i64, y: i64) -> Point {
    Point {
        x: x as u16,
        y: y as u16,
    }
}

/// A tool's arguments, each of a name the tool takes.
struct Arguments<'a> {
    tool: &'a str,
    members: &'a [(String, Value)],
}

impl<'a> Arguments<'a> {
    /// The arguments of `tool`, which takes `names`, from `arguments`, which
    /// a call may leave out.
    fn read(
        tool: &'a str,
        names: &[&str],
        arguments: Option<&'a Value>,
    ) -> Result<Arguments<'a>, String> {
        let members = match arguments {
            None | Some(Value::Null) => &[][..],
            Some(Value::Object(members)) => members,
            Some(_) => return Err(format!("{tool}'s arguments are an object")),
        };
        if let Some(name) = json::repeated(members) {
            return Err(format!("{tool} was given {name} twice"));
        }
        match (members.iter()).find(|(name, _)| !names.contains(&name.as_str())) {
            Some((name, _)) => Err(format!("{tool} takes no argument named {name:?}")),
            None => Ok(Arguments { tool, members }),
        }
    }

    fn get(&self, name: &str) -> Option<&'a Value> {
        (self.members.iter())
            .find(|(member, _)| member == name)
            .map(|(_, value)| value)
    }

    /// The whole number `name`, from `min` to `max`, or `default` when it
    /// is left out.
    fn number(&self, name: &str, min: i64, max: i64, default: Option<i64>) -> Result<i64, String> {
        let wrong = || format!("{name} is a whole number from {min} to {max}");
        match self.get(name) {
            None => default.ok_or_else(|| format!("{} needs {name}", self.tool)),
            Some(value) => (acp::integer(value))
                .filter(|number| (min..=max).contains(number))
                .ok_or_else(wrong),
        }
    }

    /// The text `name`, of at most [`MAX_TEXT`] bytes.
    fn text(&self, name: &str) -> Result<String, String> {
        self.text_of_at_most(name, MAX_TEXT)
    }

    /// The text `name`, of at most `most` bytes.
    fn text_of_at_most(&self, name: &str, most: usize) -> Result<String, String> {
        match self.get(name) {
            None => Err(format!("{} needs {name}", self.tool)),
            Some(Value::String(text)) if text.len() <= most => Ok(text.clone()),
            Some(Value::String(_)) => Err(format!("{name} is at most {most} bytes")),
            Some(_) => Err(format!("{name} is text")),
        }
    }

    /// The name of an agent or a run, `name`: from 1 to [`MAX_TEXT`]
    /// bytes, with no NUL.
    fn name(&self, name: &str) -> Result<String, String> {
        match self.get(name) {
            Some(Value::String(text))
                if !(1..=MAX_TEXT).contains(&text.len()) || text.contains('\0') =>
            {
                Err(format!("{name} is from 1 to {MAX_TEXT} bytes, with no NUL"))
            }
            _ => self.text(name),
        }
    }

    /// The prompt, of at most [`MAX_PROMPT`] bytes.
    fn prompt(&self) -> Result<String, String> {
        self.text_of_at_most("prompt", MAX_PROMPT)
    }

    /// The list of text `name`, with one or more items, each of at most
    /// [`MAX_TEXT`] bytes, with no NUL, as a program's arguments are.
    fn texts(&self, name: &str) -> Result<Vec<String>, String> {
        let wrong = || {
            format!(
                "{name} is a list of one or more texts, each of at most {MAX_TEXT} bytes with no NUL"
            )
        };
        match self.get(name) {
            None => Err(format!("{} needs {name}", self.tool)),
            Some(Value::Array(items)) if !items.is_empty() => (items.iter())
                .map(|item| match item {
                    Value::String(text) if text.len() <= MAX_TEXT && !text.contains('\0') => {
                        Ok(text.clone())
                    }
                    _ => Err(wrong()),
                })
                .collect(),
            Some(_) => Err(wrong()),
        }
    }

    /// A batch's `steps`: from 1 to [`MAX_STEPS`], each an object with a
    /// tool's `name`, and its `arguments` if it has any, as `tools/call`
    /// gives them.
    fn steps(&self) -> Result<Vec<(&'a str, Option<&'a Value>)>, String> {
        let wrong = || {
            format!(
                "steps is a list of 1 to {MAX_STEPS} steps, each an object with a tool's name, \
                 and its arguments if it has any"
            )
        };
        let items = match self.get("steps") {
            None => return Err(format!("{} needs steps", self.tool)),
            Some(Value::Array(items)) if (1..=MAX_STEPS).contains(&items.len()) => items,
            Some(_) => return Err(wrong()),
        };
        (items.iter())
            .map(|item| {
                let step = Arguments::read("step", &["name", "arguments"], Some(item))
                    .map_err(|_| wrong())?;
                match step.get("name") {
                    Some(Value::String(name)) => Ok((name.as_str(), step.get("arguments"))),
                    _ => Err(wrong()),
                }
            })
            .collect()
    }

    /// The size that `width` and `height` give, each from 1 to 65535, or
    /// `None` when both are left out.
    fn size(&self) -> Result<Option<(u16, u16)>, String> {
        let side = |name| {
            self.number(name, 1, u16::MAX.into(), None)
                .map(|side| side as u16)
        };
        match (self.get("width"), self.get("height")) {
            (None, None) => Ok(None),
            (Some(_), Some(_)) => Ok(Some((side("width")?, side("height")?))),
            _ => Err(format!("{} takes width and height together", self.tool)),
        }
    }

    /// A click's button, left when it is left out.
    fn button(&self) -> Result<Button, String> {
        match self.get("button") {
            None => Ok(Button::Left),
            Some(Value::String(button)) if button == "left" => Ok(Button::Left),
            Some(Value::String(button)) if button == "middle" => Ok(Button::Middle),
            Some(Value::String(button)) if button == "right" => Ok(Button::Right),
            Some(_) => Err("button is left, middle, or right".to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A window's UI tree, as the compositor gives it.
    const TREE: &str = r#"{"id":"/a","role":"push button","name":"Go","x":1,"y":2,"width":3,"height":4,"actions":["press"],"children":[]}"#;

    /// A host and a compositor that keep each request. The host refuses a
    /// point past 1279, as the real one does, and the compositor has the
    /// windows [`windows`] gives, and refuses to capture or change any
    /// other. Window 1's tree is [`TREE`], whose elements take only
    /// `press`. A program named `/opens` opens window 3, one named `/spins`
    /// opens it as the screen goes on changing, and any other opens none.
    #[derive(Default)]
    struct FakeHost(RefCell<Vec<Tool>>);

    impl FakeHost {
        fn carry_out(&self, tool: &Tool) -> Result<Carried, String> {
            self.0.borrow_mut().push(tool.clone());
            match tool {
                Tool::Screenshot => Ok(Carried::Png(b"\x89PNG".to_vec())),
                Tool::PointerMove(Point { x: 1280.., .. }) => {
                    Err("(1280, 0) is outside the 1280 by 800 screen".to_owned())
                }
                // Text that starts a spinner.
                Tool::Type(text) if text == "spin" => Ok(Carried::Unsettled),
                Tool::PointerMove(_)
                | Tool::Click { .. }
                | Tool::Drag { .. }
                | Tool::Scroll { .. }
                | Tool::Key(_)
                | Tool::Type(_) => Ok(Carried::Settled),
                Tool::Windows => Ok(Carried::Windows(windows())),
                Tool::Capture(1 | 2) => Ok(Carried::Png(b"\x89PNG window".to_vec())),
                Tool::Focus(1 | 2) | Tool::Close(1 | 2) | Tool::Move { window: 1 | 2, .. } => {
                    Ok(Carried::Settled)
                }
                Tool::Capture(id)
                | Tool::Focus(id)
                | Tool::Close(id)
                | Tool::Move { window: id, .. } => Err(format!("no window has the ID {id}")),
                Tool::UiTree(1) => Ok(Carried::Tree(TREE.to_owned())),
                Tool::UiAct {
                    window: 1, action, ..
                } if action == "press" => Ok(Carried::Settled),
                Tool::UiAct {
                    window: 1, action, ..
                } => Err(format!("the element takes no action `{action}`")),
                Tool::UiTree(id) | Tool::UiAct { window: id, .. } => {
                    Err(format!("no window has the ID {id}"))
                }
                Tool::Launch(command) => match command[0].as_str() {
                    "/opens" | "/spins" => Ok(Carried::Opened {
                        window: 3,
                        settled: command[0] == "/opens",
                    }),
                    _ => Err("no window opened within 10 seconds".to_owned()),
                },
                Tool::ListAgents => Ok(Carried::Agents(vec![
                    "tester".to_owned(),
                    "reviewer".to_owned(),
                ])),
                Tool::StopAgent { .. } => Ok(Carried::Stopped),
                Tool::StartAgent { .. } | Tool::MessageAgent { .. } | Tool::WaitAgent { .. } => {
                    Ok(Carried::Turn {
                        run: "ab12cd34".to_owned(),
                        stop: Some("end_turn".to_owned()),
                        text: "Done.".to_owned(),
                    })
                }
            }
        }
    }

    /// The tools of a boot with a desktop, whose agent may call no agent.
    const DESKTOP: Offered = COMPUTER;
    /// The tools of a boot with no desktop, whose agent may call an agent.
    const CALLING: Offered = Offered {
        computer: false,
        agents: true,
    };

    /// Two windows, the second with a title that JSON escapes.
    fn windows() -> Vec<Window> {
        let first = Window {
            id: 1,
            title: String::new(),
            app_id: String::new(),
            x: 0,
            y: 0,
            width: 640,
            height: 200,
            focused: false,
        };
        let second = Window {
            id: 2,
            title: "a \"b\"\n".to_owned(),
            app_id: "org.example".to_owned(),
            x: -5,
            y: 10,
            width: 1280,
            height: 800,
            focused: true,
        };
        vec![first, second]
    }

    fn call(id: u32, tool: &str, arguments: &str) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
        )
    }

    fn answer_offering(body: &str, offered: Offered, host: Host) -> Answer {
        answer(body.as_bytes(), offered, host).unwrap_or_else(|| panic!("no answer for {body}"))
    }

    fn result_offering(body: &str, offered: Offered, host: Host) -> Value {
        let Answer::Result(json) = answer_offering(body, offered, host) else {
            panic!("refused: {body}");
        };
        let parsed = json::parse(&json).unwrap();
        parsed
            .get("result")
            .unwrap_or_else(|| panic!("{parsed:?}"))
            .clone()
    }

    fn result(body: &str) -> Value {
        let host = FakeHost::default();
        result_offering(body, DESKTOP, &|request| host.carry_out(request))
    }

    fn results_offering(bodies: &[String], offered: Offered, host: Host) -> Vec<Value> {
        (bodies.iter().zip(1..))
            .map(|(body, id)| {
                let Answer::Result(json) = answer_offering(body, offered, host) else {
                    panic!("refused: {body}");
                };
                let parsed = json::parse(&json).unwrap();
                assert_eq!(text(&parsed, &["id"]), id.to_string(), "{json}");
                parsed
                    .get("result")
                    .unwrap_or_else(|| panic!("{json}"))
                    .clone()
            })
            .collect()
    }

    fn results(bodies: &[String], host: &FakeHost) -> Vec<Value> {
        (bodies.iter())
            .map(|body| result_offering(body, DESKTOP, &|request| host.carry_out(request)))
            .collect()
    }

    fn text(value: &Value, path: &[&str]) -> String {
        let mut value = value;
        for name in path {
            value = match name.parse::<usize>() {
                Ok(index) => &value.as_array().unwrap()[index],
                Err(_) => value
                    .get(name)
                    .unwrap_or_else(|| panic!("{name} in {value:?}")),
            };
        }
        match value {
            Value::String(text) | Value::Number(text) => text.clone(),
            Value::Bool(true) => "true".to_owned(),
            other => panic!("{other:?}"),
        }
    }

    // spec(ap mcp): A request whose `_meta` names no version is served in the form that `2025-11-25` and `2025-06-18` share, whether or not `initialize` came before it.
    // spec(ap mcp): In that form, `initialize` is answered with the version that it asks for if that is `2025-11-25` or `2025-06-18`, and with `2025-11-25` if it asks for any other, such as `2025-03-26`.
    #[test]
    fn initialize_names_the_server_and_the_version_the_client_asked_for() {
        let asked = |version: &str| {
            result(&format!(
                r#"{{"jsonrpc":"2.0","id":"a","method":"initialize","params":{{"protocolVersion":"{version}","capabilities":{{}},"clientInfo":{{"name":"c","version":"1"}}}}}}"#
            ))
        };
        assert_eq!(
            text(&asked("2025-11-25"), &["protocolVersion"]),
            "2025-11-25"
        );
        let answer = asked("2025-06-18");
        assert_eq!(text(&answer, &["protocolVersion"]), "2025-06-18");
        assert_eq!(text(&answer, &["serverInfo", "name"]), "ap");
        assert_eq!(
            answer.get("capabilities"),
            Some(&Value::Object(vec![(
                "tools".to_owned(),
                Value::Object(Vec::new())
            )]))
        );
        for other in ["2025-03-26", "2026-07-28", "1999-01-01"] {
            assert_eq!(
                text(&asked(other), &["protocolVersion"]),
                "2025-11-25",
                "{other}"
            );
        }
        // Without initialize, a request whose _meta names no version (even with
        // another _meta key such as progressToken) is served in the legacy form.
        let list = result(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{"progressToken":1}}}"#,
        );
        assert!(list.get("tools").is_some());
        assert_eq!(list.get("resultType"), None);
        assert_eq!(list.get("ttlMs"), None);
        assert_eq!(list.get("cacheScope"), None);
        assert_eq!(list.get("_meta"), None);
        // server/discover is not a legacy method.
        let host = FakeHost::default();
        let Answer::Result(body) = answer_offering(
            r#"{"jsonrpc":"2.0","id":2,"method":"server/discover"}"#,
            DESKTOP,
            &|tool| host.carry_out(tool),
        ) else {
            panic!("expected legacy method-not-found result");
        };
        let parsed = json::parse(&body).unwrap();
        assert_eq!(text(&parsed, &["error", "code"]), "-32601");
    }

    // spec(ap mcp): A request whose `_meta` names `2026-07-28` is served as that version says, whatever came before it.
    // spec(ap mcp): A request whose `_meta` names any other version is answered with MCP's `Unsupported protocol version` error.
    // spec(ap mcp): That error and the answer to `server/discover` list `2026-07-28` alone, because a client asks for the other two with `initialize`.
    #[test]
    fn meta_version_picks_2026_07_28_or_returns_unsupported_protocol_version() {
        assert_eq!(VERSIONS, ["2026-07-28", "2025-11-25", "2025-06-18"]);
        let meta_2026 = concat!(
            r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","#,
            r#""io.modelcontextprotocol/clientCapabilities":{}}"#
        );
        let discover = result(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{{{meta_2026}}}}}"#
        ));
        assert_eq!(text(&discover, &["resultType"]), "complete");
        assert_eq!(
            discover.get("supportedVersions"),
            Some(&Value::Array(vec![Value::String("2026-07-28".to_owned())]))
        );
        assert_eq!(
            discover.get("capabilities"),
            Some(&Value::Object(vec![(
                "tools".to_owned(),
                Value::Object(Vec::new())
            )]))
        );
        assert_eq!(discover.get("serverInfo"), None);
        assert_eq!(text(&discover, &["ttlMs"]), "0");
        assert_eq!(text(&discover, &["cacheScope"]), "private");
        assert_eq!(
            text(
                &discover,
                &["_meta", "io.modelcontextprotocol/serverInfo", "name"]
            ),
            "ap"
        );
        assert_eq!(
            text(
                &discover,
                &["_meta", "io.modelcontextprotocol/serverInfo", "version"]
            ),
            env!("CARGO_PKG_VERSION")
        );

        // tools/list and tools/call in 2026-07-28 carry resultType, caching hints (for
        // tools/list), and serverInfo in _meta, and work without clientInfo.
        let list = result(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{{meta_2026}}}}}"#
        ));
        assert_eq!(text(&list, &["resultType"]), "complete");
        assert_eq!(text(&list, &["ttlMs"]), "0");
        assert_eq!(text(&list, &["cacheScope"]), "private");
        assert!(list.get("tools").and_then(Value::as_array).is_some());
        assert_eq!(
            text(
                &list,
                &["_meta", "io.modelcontextprotocol/serverInfo", "name"]
            ),
            "ap"
        );

        let called = result(&format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"screenshot","arguments":{{}},{meta_2026}}}}}"#
        ));
        assert_eq!(text(&called, &["resultType"]), "complete");
        assert_eq!(text(&called, &["content", "0", "type"]), "image");
        assert_eq!(
            text(
                &called,
                &["_meta", "io.modelcontextprotocol/serverInfo", "name"]
            ),
            "ap"
        );

        let failed = result(&format!(
            r#"{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"pointer_move","arguments":{{"x":1280,"y":0}},{meta_2026}}}}}"#
        ));
        assert_eq!(text(&failed, &["resultType"]), "complete");
        assert_eq!(text(&failed, &["isError"]), "true");
        assert_eq!(
            text(
                &failed,
                &["_meta", "io.modelcontextprotocol/serverInfo", "name"]
            ),
            "ap"
        );

        // Missing clientCapabilities in 2026-07-28 is -32602.
        let host = FakeHost::default();
        let missing_caps = r#"{"jsonrpc":"2.0","id":5,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#;
        let Answer::Refused(body) = answer_offering(missing_caps, DESKTOP, &|t| host.carry_out(t))
        else {
            panic!("expected refused for missing clientCapabilities");
        };
        let parsed = json::parse(&body).unwrap();
        assert_eq!(text(&parsed, &["id"]), "5");
        assert_eq!(text(&parsed, &["error", "code"]), "-32602");

        // Any other version in _meta returns UnsupportedProtocolVersionError (-32022)
        // listing 2026-07-28 alone and echoing the requested version.
        for other in ["2025-11-25", "2025-06-18", "2025-03-26", "v999.0.0"] {
            let sent = format!(
                r#"{{"jsonrpc":"2.0","id":6,"method":"server/discover","params":{{"_meta":{{"io.modelcontextprotocol/protocolVersion":"{other}","io.modelcontextprotocol/clientCapabilities":{{}}}}}}}}"#
            );
            let Answer::Refused(body) = answer_offering(&sent, DESKTOP, &|t| host.carry_out(t))
            else {
                panic!("expected refused for {other}");
            };
            let parsed = json::parse(&body).unwrap();
            assert_eq!(text(&parsed, &["id"]), "6", "{other}");
            assert_eq!(text(&parsed, &["error", "code"]), "-32022", "{other}");
            assert_eq!(
                text(&parsed, &["error", "message"]),
                "Unsupported protocol version",
                "{other}"
            );
            assert_eq!(
                parsed.get("error").unwrap().get("data"),
                Some(&Value::Object(vec![
                    (
                        "supported".to_owned(),
                        Value::Array(vec![Value::String("2026-07-28".to_owned())])
                    ),
                    ("requested".to_owned(), Value::String(other.to_owned())),
                ])),
                "{other}"
            );
        }

        // Removed legacy methods (initialize, ping, etc.) are unknown in 2026-07-28.
        for removed in [
            "initialize",
            "ping",
            "logging/setLevel",
            "resources/subscribe",
            "resources/unsubscribe",
            "unknown/method",
        ] {
            let sent = format!(
                r#"{{"jsonrpc":"2.0","id":7,"method":"{removed}","params":{{{meta_2026}}}}}"#
            );
            let Answer::NotFound(body) = answer_offering(&sent, DESKTOP, &|t| host.carry_out(t))
            else {
                panic!("expected not found for {removed}");
            };
            let parsed = json::parse(&body).unwrap();
            assert_eq!(text(&parsed, &["id"]), "7", "{removed}");
            assert_eq!(text(&parsed, &["error", "code"]), "-32601", "{removed}");
        }
    }

    /// The tool names in each of the tool tables under SPEC.md's `OS`, in
    /// order: the pixel-level tools first, then the compositor's. It reads
    /// SPEC.md when it runs, because the journey counts each `include_str!`
    /// in a crate it builds as an input of its binaries.
    fn os_tables() -> Vec<Vec<String>> {
        let spec =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../SPEC.md")).unwrap();
        let os = spec.split("\n### OS\n").nth(1).unwrap();
        let os = os.split("\n### ").next().unwrap();
        let tables = os.split("| Tool | Arguments | What it does |\n").skip(1);
        let names = |table: &str| -> Vec<String> {
            (table.lines())
                .skip(1)
                .take_while(|row| row.starts_with('|'))
                .map(|row| row.split('`').nth(1).unwrap().to_owned())
                .collect()
        };
        tables.map(names).collect()
    }

    /// What `tools/list` answers with the tools `offered`: each tool's
    /// name, the arguments it takes, and the ones it needs.
    fn listed(offered: Offered) -> Vec<(String, Vec<String>, Vec<String>)> {
        let sent = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let result = result_offering(sent, offered, &|tool| panic!("{tool:?}"));
        let tools = result.get("tools");
        (tools.unwrap().as_array().unwrap().iter())
            .map(|tool| {
                let schema = tool.get("inputSchema").unwrap();
                let names = |value: Option<&Value>| -> Vec<String> {
                    match value {
                        Some(Value::Object(members)) => {
                            members.iter().map(|(name, _)| name.clone()).collect()
                        }
                        Some(Value::Array(values)) => (values.iter())
                            .map(|value| value.as_str().unwrap().to_owned())
                            .collect(),
                        _ => Vec::new(),
                    }
                };
                (
                    text(tool, &["name"]),
                    names(schema.get("properties")),
                    names(schema.get("required")),
                )
            })
            .collect()
    }

    // spec(OS): **Computer use.** In the `desktop` tier, the guest's built-in MCP server (see [Agents calling agents](#agents-calling-agents)) gives every harness computer-use tools for the agent's own desktop.
    #[test]
    fn tools_list_names_each_computer_use_tool_and_its_arguments() {
        let tools = listed(DESKTOP);
        let owned = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        let tool = |name: &str, all: &[&str], required: &[&str]| {
            (name.to_owned(), owned(all), owned(required))
        };
        assert_eq!(
            tools,
            [
                tool("screenshot", &[], &[]),
                tool("pointer_move", &["x", "y"], &["x", "y"]),
                tool("click", &["x", "y", "button", "count"], &["x", "y"]),
                tool(
                    "drag",
                    &["x", "y", "to_x", "to_y"],
                    &["x", "y", "to_x", "to_y"]
                ),
                tool("scroll", &["x", "y", "dx", "dy"], &["x", "y", "dx", "dy"]),
                tool("key", &["keys"], &["keys"]),
                tool("type", &["text"], &["text"]),
                tool("windows", &[], &[]),
                tool("launch", &["command"], &["command"]),
                tool("focus", &["window"], &["window"]),
                tool(
                    "move",
                    &["window", "x", "y", "width", "height"],
                    &["window", "x", "y"]
                ),
                tool("close", &["window"], &["window"]),
                tool("capture", &["window"], &["window"]),
                tool("ui_tree", &["window"], &["window"]),
                tool(
                    "ui_act",
                    &["window", "element", "action"],
                    &["window", "element", "action"]
                ),
                tool("batch", &["steps"], &["steps"]),
            ]
        );

        // They are every tool in SPEC.md's two tables, and the compositor's
        // table adds its nine beside the pixel-level ones.
        let tables = os_tables();
        let listed: Vec<&String> = tools.iter().map(|(name, ..)| name).collect();
        assert_eq!(listed, tables.iter().flatten().collect::<Vec<_>>());
        assert_eq!(tables.len(), 2);
        assert_eq!(
            tables[1],
            [
                "windows", "launch", "focus", "move", "close", "capture", "ui_tree", "ui_act",
                "batch"
            ]
        );
    }

    /// Each row of the tool table under SPEC.md's `Agents calling agents`:
    /// the tool's name, and the arguments that its second column names.
    fn calling_table() -> Vec<(String, Vec<String>)> {
        let spec =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../SPEC.md")).unwrap();
        let section = spec.split("\n### Agents calling agents\n").nth(1).unwrap();
        let section = section.split("\n## ").next().unwrap();
        let table = section
            .split("| Tool | Arguments | What it does |\n")
            .nth(1)
            .unwrap();
        (table.lines())
            .skip(1)
            .take_while(|row| row.starts_with('|'))
            .map(|row| {
                let cells: Vec<&str> = row.split('|').collect();
                let name = cells[1].split('`').nth(1).unwrap().to_owned();
                let quoted = cells[2].split('`').skip(1).step_by(2);
                (name, quoted.map(str::to_owned).collect())
            })
            .collect()
    }

    // spec(Agents calling agents): The guest's built-in MCP server lets the agent list, start, and message the agents that [`POLICY`](#policy) allows.
    // spec(Agents calling agents): | `list_agents` | none | Returns the names of the agents it may call, as a JSON array, sorted |
    // spec(Agents calling agents): | `start_agent` | `agent` and `prompt` | Starts a run of the agent, with the prompt as its first turn, and returns when that turn ends |
    // spec(Agents calling agents): | `message_agent` | `run` and `prompt` | Sends the prompt to a run that this agent started, and returns when that turn ends |
    // spec(Agents calling agents): | `wait_agent` | `run` | Returns when the turn of a run that this agent started ends |
    // spec(Agents calling agents): | `stop_agent` | `run` | Stops a run that this agent started, as `ap stop` does |
    #[test]
    fn tools_list_names_each_tool_that_calls_an_agent_and_its_arguments() {
        let table = calling_table();
        let names: Vec<&str> = table.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "list_agents",
                "start_agent",
                "message_agent",
                "wait_agent",
                "stop_agent"
            ]
        );
        // Each takes the arguments its row names, and needs each of them.
        let expected: Vec<(String, Vec<String>, Vec<String>)> = (table.into_iter())
            .map(|(name, arguments)| (name, arguments.clone(), arguments))
            .collect();
        assert_eq!(listed(CALLING), expected);
        // With a desktop, they come before the computer-use tools.
        let both = listed(Offered {
            computer: true,
            agents: true,
        });
        assert_eq!(both[..expected.len()], expected[..]);
        assert_eq!(both[expected.len()..], listed(DESKTOP)[..]);
    }

    // spec(Agents calling agents): | `list_agents` | none | Returns the names of the agents it may call, as a JSON array, sorted |
    #[test]
    fn each_tool_that_calls_an_agent_asks_the_host_for_its_call() {
        let host = FakeHost::default();
        let calls = [
            call(1, "list_agents", "{}"),
            call(
                2,
                "start_agent",
                r#"{"agent":"reviewer","prompt":"Review \"it\".\n"}"#,
            ),
            call(3, "message_agent", r#"{"run":"ab12cd34","prompt":""}"#),
            call(4, "wait_agent", r#"{"run":"ab12cd34"}"#),
            call(5, "stop_agent", r#"{"run":"ab12cd34"}"#),
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"list_agents"}}"#
                .to_owned(),
        ];
        let results = results_offering(&calls, CALLING, &|tool| host.carry_out(tool));
        let run = || "ab12cd34".to_owned();
        assert_eq!(
            *host.0.borrow(),
            [
                Tool::ListAgents,
                Tool::StartAgent {
                    agent: "reviewer".to_owned(),
                    prompt: "Review \"it\".\n".to_owned(),
                },
                Tool::MessageAgent {
                    run: run(),
                    prompt: String::new(),
                },
                Tool::WaitAgent { run: run() },
                Tool::StopAgent { run: run() },
                Tool::ListAgents,
            ]
        );
        let turn = r#"{"run":"ab12cd34","stop":"end_turn","text":"Done."}"#;
        let said = [
            r#"["reviewer","tester"]"#,
            turn,
            turn,
            turn,
            "The run stopped.",
            r#"["reviewer","tester"]"#,
        ];
        assert_eq!(results.len(), said.len());
        for (result, said) in results.iter().zip(said) {
            assert_eq!(text(result, &["content", "0", "text"]), said);
            assert_eq!(result.get("isError"), None);
        }
    }

    // spec(Agents calling agents): A `prompt` longer than 32 KiB is an error, and starts or messages nothing.
    #[test]
    fn a_bad_argument_to_a_tool_that_calls_an_agent_is_a_tool_error_and_asks_the_host_nothing() {
        let host = FakeHost::default();
        let long = "x".repeat(MAX_TEXT + 1);
        let prompt = "x".repeat(MAX_PROMPT + 1);
        let calls = [
            (
                call(1, "list_agents", r#"{"agent":"a"}"#),
                "list_agents takes no argument named \"agent\"",
            ),
            (
                call(2, "start_agent", r#"{"prompt":"p"}"#),
                "start_agent needs agent",
            ),
            (
                call(3, "start_agent", r#"{"agent":"a"}"#),
                "start_agent needs prompt",
            ),
            (
                call(4, "start_agent", r#"{"agent":"","prompt":"p"}"#),
                "agent is from 1 to 4096 bytes, with no NUL",
            ),
            (
                call(5, "start_agent", r#"{"agent":"a\u0000b","prompt":"p"}"#),
                "agent is from 1 to 4096 bytes, with no NUL",
            ),
            (
                call(
                    6,
                    "start_agent",
                    &format!(r#"{{"agent":"{long}","prompt":"p"}}"#),
                ),
                "agent is from 1 to 4096 bytes, with no NUL",
            ),
            (
                call(7, "start_agent", r#"{"agent":1,"prompt":"p"}"#),
                "agent is text",
            ),
            (
                call(
                    8,
                    "message_agent",
                    &format!(r#"{{"run":"r","prompt":"{prompt}"}}"#),
                ),
                "prompt is at most 32768 bytes",
            ),
            (
                call(9, "message_agent", r#"{"run":"r","prompt":["p"]}"#),
                "prompt is text",
            ),
            (call(10, "wait_agent", "{}"), "wait_agent needs run"),
            (
                call(11, "stop_agent", r#"{"run":""}"#),
                "run is from 1 to 4096 bytes, with no NUL",
            ),
            (
                call(
                    12,
                    "start_agent",
                    &format!(r#"{{"agent":"a","prompt":"{prompt}"}}"#),
                ),
                "prompt is at most 32768 bytes",
            ),
        ];
        let sent: Vec<String> = calls.iter().map(|(sent, _)| sent.clone()).collect();
        let results = results_offering(&sent, CALLING, &|tool| host.carry_out(tool));
        assert_eq!(results.len(), calls.len());
        for (result, (_, said)) in results.iter().zip(calls) {
            assert_eq!(text(result, &["content", "0", "text"]), said);
            assert_eq!(text(result, &["isError"]), "true");
        }
        assert!(host.0.borrow().is_empty());
        // The longest prompt reaches the host.
        let prompt = &prompt[1..];
        assert_eq!(prompt.len(), 32 * 1024);
        let sent = [call(
            1,
            "start_agent",
            &format!(r#"{{"agent":"a","prompt":"{prompt}"}}"#),
        )];
        let results = results_offering(&sent, CALLING, &|tool| host.carry_out(tool));
        assert_eq!(results[0].get("isError"), None, "{:?}", results[0]);
        let started = Tool::StartAgent {
            agent: "a".to_owned(),
            prompt: prompt.to_owned(),
        };
        assert_eq!(*host.0.borrow(), [started]);
    }

    // spec(Agents calling agents): The caller can send prompts and read results, but this server gives it no way to change the called agent's configuration.
    #[test]
    fn no_tool_that_calls_an_agent_takes_an_argument_that_configures_it() {
        // Each tool takes names and a prompt, and nothing else.
        for (tool, arguments, _) in listed(CALLING) {
            let others: Vec<&String> = (arguments.iter())
                .filter(|argument| !["agent", "run", "prompt"].contains(&argument.as_str()))
                .collect();
            assert!(others.is_empty(), "{tool} takes {others:?}");
        }
        // An argument that would configure the called agent, as a run's
        // options or an Agentfile's lines do, is a tool error, and asks the
        // host nothing.
        let host = FakeHost::default();
        let configures = ["share", "network", "cwd", "env", "model", "mode", "policy"];
        let tools = [
            ("start_agent", r#""agent":"a","prompt":"p""#),
            ("message_agent", r#""run":"r","prompt":"p""#),
        ];
        let mut sent = Vec::new();
        let mut said = Vec::new();
        for (id, (setting, (tool, arguments))) in (1..).zip(
            configures
                .iter()
                .flat_map(|setting| tools.map(|tool| (setting, tool))),
        ) {
            sent.push(call(
                id,
                tool,
                &format!(r#"{{{arguments},"{setting}":"+"}}"#),
            ));
            said.push(format!("{tool} takes no argument named {setting:?}"));
        }
        let results = results_offering(&sent, CALLING, &|tool| host.carry_out(tool));
        assert_eq!(results.len(), said.len());
        for (result, said) in results.iter().zip(said) {
            assert_eq!(text(result, &["content", "0", "text"]), said);
            assert_eq!(text(result, &["isError"]), "true");
        }
        assert!(host.0.borrow().is_empty());
    }

    // spec(Agents calling agents): When `POLICY` allows no agent, as with no `POLICY` line or `POLICY -`, the server offers none of these tools, so a model's context holds no tool that can only fail.
    #[test]
    fn when_the_agent_may_call_no_agent_the_server_offers_none_of_the_tools_that_call_one() {
        let calling: Vec<String> = (calling_table().into_iter())
            .map(|(name, _)| name)
            .collect();
        let desktop = listed(DESKTOP);
        for name in &calling {
            assert!(
                !desktop.iter().any(|(tool, ..)| tool == name),
                "{name}: {desktop:?}"
            );
        }
        // Calling one is calling a tool the server doesn't have, and asks
        // the host nothing, in a batch too.
        let host = FakeHost::default();
        for name in &calling {
            let Answer::Result(body) =
                answer_offering(&call(1, name, r#"{"run":"r"}"#), DESKTOP, &|tool| {
                    host.carry_out(tool)
                })
            else {
                panic!("{name}");
            };
            let answer = json::parse(&body).unwrap();
            assert_eq!(text(&answer, &["error", "code"]), "-32602", "{name}");
            assert_eq!(
                text(&answer, &["error", "message"]),
                format!("no tool is named {name:?}")
            );
            let steps = [step(name, r#"{"run":"r"}"#)];
            let ran = results(&[batch(2, &steps)], &host);
            assert_eq!(
                text(&ran[0], &["content", "1", "text"]),
                format!("no tool is named {name:?}")
            );
        }
        assert!(host.0.borrow().is_empty());
        // And a boot with no desktop offers no computer-use tool beside
        // them.
        let only: Vec<String> = (listed(CALLING).into_iter())
            .map(|(name, ..)| name)
            .collect();
        assert_eq!(only, calling);
        let Answer::Result(body) =
            answer_offering(&call(1, "screenshot", "{}"), CALLING, &|tool| {
                host.carry_out(tool)
            })
        else {
            panic!("expected result");
        };
        let answer = json::parse(&body).unwrap();
        assert_eq!(text(&answer, &["error", "code"]), "-32602");
        let Answer::Result(body) =
            answer_offering(&batch(2, &[step("screenshot", "{}")]), CALLING, &|tool| {
                host.carry_out(tool)
            })
        else {
            panic!("expected result");
        };
        let answer = json::parse(&body).unwrap();
        assert_eq!(
            text(&answer, &["error", "message"]),
            "no tool is named \"batch\""
        );
        assert!(host.0.borrow().is_empty());
    }

    // spec(OS): A step that names no tool, names `batch` or a tool that calls an agent, or has a bad argument, fails like a step that the host refuses.
    #[test]
    fn a_step_of_a_batch_can_t_call_an_agent() {
        let both = Offered {
            computer: true,
            agents: true,
        };
        let host = FakeHost::default();
        for (name, arguments) in calling_table() {
            let arguments: Vec<String> = (arguments.iter())
                .map(|argument| format!(r#""{argument}":"a""#))
                .collect();
            let steps = [step(&name, &format!("{{{}}}", arguments.join(",")))];
            let ran = results_offering(&[batch(1, &steps)], both, &|tool| host.carry_out(tool));
            assert_eq!(
                text(&ran[0], &["content", "1", "text"]),
                "a step can't call an agent"
            );
            assert_eq!(text(&ran[0], &["isError"]), "true");
        }
        assert!(host.0.borrow().is_empty());
    }

    /// A step of a batch that calls `tool` with `arguments`.
    fn step(tool: &str, arguments: &str) -> String {
        format!(r#"{{"name":"{tool}","arguments":{arguments}}}"#)
    }

    /// A call of `batch` with `steps`.
    fn batch(id: u32, steps: &[String]) -> String {
        call(
            id,
            "batch",
            &format!(r#"{{"steps":[{}]}}"#, steps.join(",")),
        )
    }

    /// The items of a result's content.
    fn content(result: &Value) -> &[Value] {
        result.get("content").unwrap().as_array().unwrap()
    }

    // spec(OS): | `batch` | `steps`, each a tool's name and its arguments | Runs the steps in order as one call, stops at the first that fails, and returns how many ran and the last one's result |
    // spec(OS): `batch` takes from 1 to 32 steps, each an object with a tool's `name`, and its `arguments` if it has any.
    // spec(OS): The result of a batch that ran starts with a text that says how many steps ran, the one that failed included, and how many were given.
    // spec(OS): The last step's result follows, as that tool's own call returns it, and the batch fails when that step fails.
    #[test]
    fn a_batch_runs_its_steps_in_order_and_returns_the_count_and_the_last_step_s_result() {
        let host = FakeHost::default();
        let steps = [
            step("pointer_move", r#"{"x":100,"y":200}"#),
            step("click", r#"{"x":1,"y":2}"#),
            step("type", r#"{"text":"Hi"}"#),
            step("key", r#"{"keys":"Return"}"#),
            r#"{"name":"screenshot"}"#.to_owned(),
        ];
        let answered = results(&[batch(1, &steps)], &host);
        let at = |x, y| Point { x, y };
        assert_eq!(
            *host.0.borrow(),
            [
                Tool::PointerMove(at(100, 200)),
                Tool::Click {
                    at: at(1, 2),
                    button: Button::Left,
                    count: 1
                },
                Tool::Type("Hi".to_owned()),
                Tool::Key("Return".to_owned()),
                Tool::Screenshot,
            ]
        );
        let result = &answered[0];
        assert_eq!(result.get("isError"), None, "{result:?}");
        assert_eq!(text(result, &["content", "0", "type"]), "text");
        assert_eq!(text(result, &["content", "0", "text"]), "Ran 5 of 5 steps.");
        assert_eq!(text(result, &["content", "1", "type"]), "image");
        assert_eq!(text(result, &["content", "1", "mimeType"]), "image/png");
        assert_eq!(
            text(result, &["content", "1", "data"]),
            STANDARD.encode(b"\x89PNG")
        );
        assert_eq!(content(result).len(), 2, "{result:?}");

        // After the count, the last step's result is what that tool's own
        // call returns, whichever tool it is, and only one step says so.
        let lasts = [
            ("screenshot", "{}"),
            ("capture", r#"{"window":2}"#),
            ("windows", "{}"),
            ("launch", r#"{"command":["/spins"]}"#),
            ("type", r#"{"text":"spin"}"#),
            ("move", r#"{"window":1,"x":0,"y":0}"#),
        ];
        for (tool, arguments) in lasts {
            let alone = &results(&[call(1, tool, arguments)], &FakeHost::default())[0];
            let sent = batch(
                2,
                &[step("click", r#"{"x":1,"y":2}"#), step(tool, arguments)],
            );
            let batched = &results(&[sent], &FakeHost::default())[0];
            assert_eq!(
                text(batched, &["content", "0", "text"]),
                "Ran 2 of 2 steps.",
                "{tool}"
            );
            assert_eq!(&content(batched)[1..], content(alone), "{tool}");
            assert_eq!(batched.get("isError"), None, "{tool}");
        }
        let one = &results(&[batch(3, &[step("windows", "{}")])], &FakeHost::default())[0];
        assert_eq!(text(one, &["content", "0", "text"]), "Ran 1 of 1 step.");

        // The most steps a batch takes all run.
        let host = FakeHost::default();
        let most = &results(&[batch(4, &vec![step("windows", "{}"); MAX_STEPS])], &host)[0];
        assert_eq!(host.0.borrow().len(), MAX_STEPS);
        assert_eq!(text(most, &["content", "0", "text"]), "Ran 32 of 32 steps.");
    }

    // spec(OS): | `batch` | `steps`, each a tool's name and its arguments | Runs the steps in order as one call, stops at the first that fails, and returns how many ran and the last one's result |
    // spec(OS): A step that names no tool, names `batch` or a tool that calls an agent, or has a bad argument, fails like a step that the host refuses.
    // spec(OS): The result of a batch that ran starts with a text that says how many steps ran, the one that failed included, and how many were given.
    // spec(OS): The last step's result follows, as that tool's own call returns it, and the batch fails when that step fails.
    #[test]
    fn a_batch_stops_at_the_first_step_that_fails() {
        let click = || step("click", r#"{"x":1,"y":2}"#);
        let clicked = Tool::Click {
            at: Point { x: 1, y: 2 },
            button: Button::Left,
            count: 1,
        };
        let typing = step("type", r#"{"text":"never"}"#);
        let inner = format!(r#"{{"steps":[{}]}}"#, click());
        let failing = [
            (
                r#"{"name":"undo"}"#.to_owned(),
                "no tool is named \"undo\"",
                1,
            ),
            (
                step("pointer_move", r#"{"x":1}"#),
                "pointer_move needs y",
                1,
            ),
            (step("click", "[1]"), "click's arguments are an object", 1),
            (step("batch", &inner), "a step can't be batch", 1),
            (
                step("pointer_move", r#"{"x":1280,"y":0}"#),
                "(1280, 0) is outside the 1280 by 800 screen",
                2,
            ),
            (
                step("focus", r#"{"window":99}"#),
                "no window has the ID 99",
                2,
            ),
        ];
        for (failing, reason, asked) in failing {
            let host = FakeHost::default();
            let sent = batch(1, &[click(), failing.clone(), typing.clone()]);
            let result = &results(&[sent], &host)[0];
            // The host was asked for the click, and for the failing step if
            // the host refused it, and never for what came after.
            let seen = host.0.borrow();
            assert_eq!(seen.len(), asked, "{failing}: {seen:?}");
            assert_eq!(seen[0], clicked, "{failing}");
            assert_eq!(text(result, &["isError"]), "true", "{failing}");
            assert_eq!(content(result).len(), 2, "{failing}: {result:?}");
            assert_eq!(text(result, &["content", "0", "text"]), "Ran 2 of 3 steps.");
            assert_eq!(text(result, &["content", "1", "text"]), reason, "{failing}");
        }

        // A first step that fails runs nothing after it.
        let host = FakeHost::default();
        let sent = batch(1, &[step("focus", r#"{"window":99}"#), typing]);
        let result = &results(&[sent], &host)[0];
        assert_eq!(host.0.borrow().len(), 1);
        assert_eq!(text(result, &["content", "0", "text"]), "Ran 1 of 2 steps.");
        assert_eq!(text(result, &["isError"]), "true");

        // A step whose screen is still changing hasn't failed.
        let host = FakeHost::default();
        let sent = batch(1, &[step("type", r#"{"text":"spin"}"#), click()]);
        let result = &results(&[sent], &host)[0];
        assert_eq!(host.0.borrow().len(), 2);
        assert_eq!(text(result, &["content", "0", "text"]), "Ran 2 of 2 steps.");
        assert_eq!(result.get("isError"), None);
    }

    #[test]
    fn each_tool_asks_the_host_for_its_request() {
        let host = FakeHost::default();
        let calls = [
            call(1, "screenshot", "{}"),
            call(2, "pointer_move", r#"{"x":100,"y":200}"#),
            call(3, "click", r#"{"x":1,"y":2}"#),
            call(4, "click", r#"{"x":3,"y":4,"button":"right","count":2}"#),
            call(5, "drag", r#"{"x":10,"y":20,"to_x":1279,"to_y":799}"#),
            call(6, "scroll", r#"{"x":0,"y":0,"dx":-2,"dy":3}"#),
            call(7, "key", r#"{"keys":"ctrl+l"}"#),
            call(8, "type", r#"{"text":"Hi \"you\"\n"}"#),
            call(9, "type", r#"{"text":"spin"}"#),
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"screenshot"}}"#
                .to_owned(),
        ];
        let results = results_offering(&calls, DESKTOP, &|tool| host.carry_out(tool));
        let at = |x, y| Point { x, y };
        assert_eq!(
            *host.0.borrow(),
            [
                Tool::Screenshot,
                Tool::PointerMove(at(100, 200)),
                Tool::Click {
                    at: at(1, 2),
                    button: Button::Left,
                    count: 1
                },
                Tool::Click {
                    at: at(3, 4),
                    button: Button::Right,
                    count: 2
                },
                Tool::Drag {
                    from: at(10, 20),
                    to: at(1279, 799)
                },
                Tool::Scroll {
                    at: at(0, 0),
                    dx: -2,
                    dy: 3
                },
                Tool::Key("ctrl+l".to_owned()),
                Tool::Type("Hi \"you\"\n".to_owned()),
                Tool::Type("spin".to_owned()),
                Tool::Screenshot,
            ]
        );
        let screenshot = &results[0];
        assert_eq!(text(screenshot, &["content", "0", "type"]), "image");
        assert_eq!(text(screenshot, &["content", "0", "mimeType"]), "image/png");
        assert_eq!(text(screenshot, &["content", "0", "data"]), "iVBORw==");
        let unsettled = "Done. The screen was still changing when the time limit passed.";
        for (result, said) in results[1..9].iter().zip(
            ["Done. The screen settled."; 7]
                .into_iter()
                .chain([unsettled]),
        ) {
            assert_eq!(text(result, &["content", "0", "text"]), said);
            assert_eq!(result.get("isError"), None);
        }
    }

    // spec(OS): `type` types a line feed, a carriage return, and the two together as one newline each, and refuses a text with any other control character but a tab.
    #[test]
    fn type_types_each_line_s_end_as_one_newline_and_refuses_other_control_characters() {
        let host = FakeHost::default();
        let calls = [
            call(1, "type", r#"{"text":"ü\r\n\ra\n\r\n\tb"}"#),
            call(2, "type", r#"{"text":"a\u001bb"}"#),
            call(3, "type", r#"{"text":"\u0000"}"#),
            call(4, "type", r#"{"text":"\u0085"}"#),
        ];
        let results = results(&calls, &host);
        let typed = Tool::Type("ü\n\na\n\n\tb".to_owned());
        assert_eq!(*host.0.borrow(), [typed]);
        let refused: Vec<(String, String)> = (results[1..].iter())
            .map(|result| {
                let reason = text(result, &["content", "0", "text"]);
                (text(result, &["isError"]), reason)
            })
            .collect();
        let reasons = [r"'\u{1b}'", r"'\0'", r"'\u{85}'"].map(|control| {
            let reason = format!("text has the control character {control}, which no key types");
            ("true".to_owned(), reason)
        });
        assert_eq!(refused, reasons);
    }

    // spec(OS): `windows` returns a JSON array, with an object for each window, whose fields are `id`, `title`, `app_id`, `x`, `y`, `width`, `height`, and `focused`.
    #[test]
    fn windows_lists_each_window_as_json_and_capture_returns_one_as_a_png() {
        let host = FakeHost::default();
        let calls = [
            call(1, "windows", "{}"),
            call(2, "capture", r#"{"window":2}"#),
            call(3, "capture", r#"{"window":4294967295}"#),
        ];
        let results = results(&calls, &host);
        assert_eq!(
            *host.0.borrow(),
            [Tool::Windows, Tool::Capture(2), Tool::Capture(u32::MAX)]
        );
        let listed = json::parse(&text(&results[0], &["content", "0", "text"])).unwrap();
        let fields = ["id", "title", "app_id", "x", "y", "width", "height"];
        let each: Vec<Vec<String>> = (listed.as_array().unwrap().iter())
            .map(|window| {
                let mut values: Vec<String> = fields.map(|name| text(window, &[name])).to_vec();
                values.push(format!("{:?}", window.get("focused").unwrap()));
                assert_eq!(window.as_object().unwrap().len(), 8, "{window:?}");
                values
            })
            .collect();
        let owned = |values: &[&str]| -> Vec<String> {
            values.iter().map(|value| value.to_string()).collect()
        };
        assert_eq!(
            each,
            [
                owned(&["1", "", "", "0", "0", "640", "200", "Bool(false)"]),
                owned(&[
                    "2",
                    "a \"b\"\n",
                    "org.example",
                    "-5",
                    "10",
                    "1280",
                    "800",
                    "Bool(true)"
                ]),
            ]
        );
        assert_eq!(results[0].get("isError"), None);
        assert_eq!(text(&results[1], &["content", "0", "type"]), "image");
        assert_eq!(
            text(&results[1], &["content", "0", "mimeType"]),
            "image/png"
        );
        assert_eq!(
            text(&results[1], &["content", "0", "data"]),
            STANDARD.encode(b"\x89PNG window")
        );
        assert_eq!(text(&results[2], &["isError"]), "true");
        assert_eq!(
            text(&results[2], &["content", "0", "text"]),
            "no window has the ID 4294967295"
        );
    }

    // spec(OS): | `click` | `x`, `y`, and optionally `button` (`left`, `middle`, or `right`, `left` by default) and `count` (1 by default, 2 for a double click, or 3 for a triple click) | Moves the pointer there and clicks |
    #[test]
    fn click_takes_a_count_of_1_2_or_3_and_refuses_any_other() {
        let host = FakeHost::default();
        let click = |count: i64| call(1, "click", &format!(r#"{{"x":1,"y":2,"count":{count}}}"#));
        results(&[1, 2, 3].map(click), &host);
        let asked = [1, 2, 3].map(|count| Tool::Click {
            at: Point { x: 1, y: 2 },
            button: Button::Left,
            count,
        });
        assert_eq!(*host.0.borrow(), asked);

        // 257 is 1 in the byte that the host is asked with.
        let host = FakeHost::default();
        let refused: Vec<(String, String)> = (results(&[-1, 0, 4, 257].map(click), &host).iter())
            .map(|result| {
                let reason = text(result, &["content", "0", "text"]);
                (text(result, &["isError"]), reason)
            })
            .collect();
        let refusal = ("true".into(), "count is a whole number from 1 to 3".into());
        assert_eq!(refused, vec![refusal; 4]);
        assert_eq!(*host.0.borrow(), []);

        // The tool's schema tells the agent the same.
        let tools = json::parse(&format!("[{COMPUTER_TOOLS}]")).unwrap();
        let click = (tools.as_array().unwrap().iter())
            .find(|tool| text(tool, &["name"]) == "click")
            .unwrap();
        let said = |field| text(click, &["inputSchema", "properties", "count", field]);
        assert_eq!((said("minimum"), said("maximum")), ("1".into(), "3".into()));
        assert_eq!(
            said("description"),
            "2 for a double click, 3 for a triple click"
        );
    }

    // spec(OS): | `move` | `window`, `x`, and `y`, and optionally `width` and `height` together | Moves the window, and resizes it when given a size |
    // spec(OS): `batch` takes from 1 to 32 steps, each an object with a tool's `name`, and its `arguments` if it has any.
    // spec(OS): Steps that don't fit this are a bad argument, and none of them runs.
    #[test]
    fn a_bad_argument_is_a_tool_error_and_asks_the_host_nothing() {
        let host = FakeHost::default();
        let calls = [
            ("pointer_move", r#"{"x":1}"#, "pointer_move needs y"),
            (
                "pointer_move",
                r#"{"x":"1","y":1}"#,
                "x is a whole number from 0 to 65535",
            ),
            (
                "pointer_move",
                r#"{"x":-1,"y":1}"#,
                "x is a whole number from 0 to 65535",
            ),
            (
                "pointer_move",
                r#"{"x":65536,"y":1}"#,
                "x is a whole number from 0 to 65535",
            ),
            (
                "pointer_move",
                r#"{"x":1.5,"y":1}"#,
                "x is a whole number from 0 to 65535",
            ),
            (
                "pointer_move",
                r#"{"x":1,"y":1,"z":1}"#,
                "pointer_move takes no argument named \"z\"",
            ),
            (
                "pointer_move",
                r#"{"x":1,"y":1,"x":2}"#,
                "pointer_move was given x twice",
            ),
            (
                "pointer_move",
                "[1,1]",
                "pointer_move's arguments are an object",
            ),
            (
                "click",
                r#"{"x":1,"y":1,"button":"fourth"}"#,
                "button is left, middle, or right",
            ),
            (
                "scroll",
                r#"{"x":1,"y":1,"dx":0,"dy":32768}"#,
                "dy is a whole number from -32768 to 32767",
            ),
            ("key", r#"{"keys":["ctrl","l"]}"#, "keys is text"),
            (
                "screenshot",
                r#"{"all":true}"#,
                "screenshot takes no argument named \"all\"",
            ),
            ("capture", "{}", "capture needs window"),
            (
                "capture",
                r#"{"window":0}"#,
                "window is a whole number from 1 to 4294967295",
            ),
            (
                "capture",
                r#"{"window":4294967296}"#,
                "window is a whole number from 1 to 4294967295",
            ),
            (
                "windows",
                r#"{"window":1}"#,
                "windows takes no argument named \"window\"",
            ),
            ("focus", "{}", "focus needs window"),
            (
                "close",
                r#"{"window":-1}"#,
                "window is a whole number from 1 to 4294967295",
            ),
            ("move", r#"{"window":1,"x":0}"#, "move needs y"),
            (
                "move",
                r#"{"window":1,"x":0,"y":65536}"#,
                "y is a whole number from 0 to 65535",
            ),
            (
                "move",
                r#"{"window":1,"x":0,"y":0,"width":10}"#,
                "move takes width and height together",
            ),
            (
                "move",
                r#"{"window":1,"x":0,"y":0,"width":0,"height":10}"#,
                "width is a whole number from 1 to 65535",
            ),
            (
                "move",
                r#"{"window":1,"x":0,"y":0,"width":10,"height":65536}"#,
                "height is a whole number from 1 to 65535",
            ),
            ("launch", "{}", "launch needs command"),
            ("launch", r#"{"command":[]}"#, COMMAND),
            ("launch", r#"{"command":"ls -l"}"#, COMMAND),
            ("launch", r#"{"command":["ls",1]}"#, COMMAND),
            ("launch", r#"{"command":["a\u0000b"]}"#, COMMAND),
            ("ui_tree", "{}", "ui_tree needs window"),
            (
                "ui_act",
                r#"{"window":1,"element":"/a"}"#,
                "ui_act needs action",
            ),
            (
                "ui_act",
                r#"{"window":1,"element":1,"action":"press"}"#,
                "element is text",
            ),
            ("batch", "{}", "batch needs steps"),
            (
                "batch",
                r#"{"steps":[],"all":1}"#,
                "batch takes no argument named \"all\"",
            ),
            ("batch", r#"{"steps":[]}"#, STEPS),
            ("batch", r#"{"steps":{"name":"windows"}}"#, STEPS),
            ("batch", r#"{"steps":["windows"]}"#, STEPS),
            ("batch", r#"{"steps":[{"arguments":{}}]}"#, STEPS),
            ("batch", r#"{"steps":[{"name":1}]}"#, STEPS),
            (
                "batch",
                r#"{"steps":[{"name":"windows","after":1}]}"#,
                STEPS,
            ),
            (
                "batch",
                r#"{"steps":[{"name":"windows","name":"windows"}]}"#,
                STEPS,
            ),
            // A bad step after a good one: the steps are read before any
            // runs.
            ("batch", r#"{"steps":[{"name":"windows"},2]}"#, STEPS),
        ];
        let mut sent: Vec<String> = (calls.iter().zip(1..))
            .map(|((tool, arguments, _), id)| call(id, tool, arguments))
            .collect();
        sent.push(call(
            99,
            "type",
            &format!(r#"{{"text":"{}"}}"#, "a".repeat(MAX_TEXT + 1)),
        ));
        sent.push(call(
            100,
            "launch",
            &format!(r#"{{"command":["{}"]}}"#, "a".repeat(MAX_TEXT + 1)),
        ));
        sent.push(call(
            102,
            "ui_act",
            &format!(
                r#"{{"window":1,"element":"{}","action":"press"}}"#,
                "a".repeat(MAX_TEXT + 1)
            ),
        ));
        let windows = vec![r#"{"name":"windows"}"#; MAX_STEPS + 1].join(",");
        sent.push(call(101, "batch", &format!(r#"{{"steps":[{windows}]}}"#)));
        let answers = results(&sent, &host);
        assert_eq!(*host.0.borrow(), []);
        let mut reasons = calls.map(|(_, _, reason)| reason.to_owned()).to_vec();
        reasons.push(format!("text is at most {MAX_TEXT} bytes"));
        reasons.push(COMMAND.to_owned());
        reasons.push(format!("element is at most {MAX_TEXT} bytes"));
        reasons.push(STEPS.to_owned());
        let seen: Vec<String> = (answers.iter())
            .map(|result| {
                assert_eq!(text(result, &["isError"]), "true", "{result:?}");
                text(result, &["content", "0", "text"])
            })
            .collect();
        assert_eq!(seen, reasons);
    }

    /// Why `launch` refuses a command that isn't a program and its
    /// arguments.
    const COMMAND: &str =
        "command is a list of one or more texts, each of at most 4096 bytes with no NUL";

    /// Why `batch` refuses steps that aren't a list of steps.
    const STEPS: &str = "steps is a list of 1 to 32 steps, each an object with a tool's name, \
         and its arguments if it has any";

    // spec(OS): | `launch` | `command`, a program and its arguments | Starts the program as `agent`, with no shell, and returns the ID of the first window it opens, or says that none opened within 10 seconds |
    // spec(OS): | `focus` | `window` | Raises the window and gives it the keyboard |
    // spec(OS): | `move` | `window`, `x`, and `y`, and optionally `width` and `height` together | Moves the window, and resizes it when given a size |
    // spec(OS): | `close` | `window` | Asks the window to close, as its own close button would |
    #[test]
    fn the_window_tools_ask_the_compositor_and_say_what_the_screen_did() {
        let host = FakeHost::default();
        let calls = [
            call(1, "launch", r#"{"command":["/opens","a b; c",""]}"#),
            call(2, "launch", r#"{"command":["/spins"]}"#),
            call(3, "launch", r#"{"command":["/none"]}"#),
            call(4, "focus", r#"{"window":1}"#),
            call(5, "move", r#"{"window":2,"x":65535,"y":0}"#),
            call(
                6,
                "move",
                r#"{"window":2,"x":5,"y":6,"width":65535,"height":1}"#,
            ),
            call(7, "close", r#"{"window":1}"#),
            call(8, "focus", r#"{"window":4294967295}"#),
        ];
        let answers = results(&calls, &host);
        let launched =
            |command: &[&str]| Tool::Launch(command.iter().map(|arg| arg.to_string()).collect());
        let moved = |x, y, size| Tool::Move {
            window: 2,
            to: Point { x, y },
            size,
        };
        assert_eq!(
            *host.0.borrow(),
            [
                launched(&["/opens", "a b; c", ""]),
                launched(&["/spins"]),
                launched(&["/none"]),
                Tool::Focus(1),
                moved(u16::MAX, 0, None),
                moved(5, 6, Some((u16::MAX, 1))),
                Tool::Close(1),
                Tool::Focus(u32::MAX),
            ]
        );
        let said: Vec<(String, bool)> = (answers.iter())
            .map(|result| {
                let failed = result.get("isError").is_some();
                (text(result, &["content", "0", "text"]), failed)
            })
            .collect();
        let settled = "Done. The screen settled.".to_owned();
        assert_eq!(
            said,
            [
                ("Opened window 3. The screen settled.".to_owned(), false),
                (
                    "Opened window 3. The screen was still changing when the time limit passed."
                        .to_owned(),
                    false
                ),
                ("no window opened within 10 seconds".to_owned(), true),
                (settled.clone(), false),
                (settled.clone(), false),
                (settled.clone(), false),
                (settled, false),
                ("no window has the ID 4294967295".to_owned(), true),
            ]
        );
    }

    #[test]
    fn the_ui_tools_ask_the_compositor_and_ui_act_says_what_the_screen_did() {
        let host = FakeHost::default();
        let calls = [
            call(1, "ui_tree", r#"{"window":1}"#),
            call(2, "ui_tree", r#"{"window":2}"#),
            call(
                3,
                "ui_act",
                r#"{"window":1,"element":"/a","action":"press"}"#,
            ),
            call(
                4,
                "ui_act",
                r#"{"window":1,"element":"/a","action":"toss"}"#,
            ),
        ];
        let answers = results(&calls, &host);
        let act = |action: &str| Tool::UiAct {
            window: 1,
            element: "/a".to_owned(),
            action: action.to_owned(),
        };
        assert_eq!(
            *host.0.borrow(),
            [Tool::UiTree(1), Tool::UiTree(2), act("press"), act("toss")]
        );
        let said: Vec<(String, bool)> = (answers.iter())
            .map(|result| {
                let failed = result.get("isError").is_some();
                (text(result, &["content", "0", "text"]), failed)
            })
            .collect();
        assert_eq!(
            said,
            [
                (TREE.to_owned(), false),
                ("no window has the ID 2".to_owned(), true),
                ("Done. The screen settled.".to_owned(), false),
                ("the element takes no action `toss`".to_owned(), true),
            ]
        );
    }

    #[test]
    fn the_host_s_refusal_is_a_tool_error() {
        let host = FakeHost::default();
        let answers = results(&[call(1, "pointer_move", r#"{"x":1280,"y":0}"#)], &host);
        assert_eq!(text(&answers[0], &["isError"]), "true");
        assert_eq!(
            text(&answers[0], &["content", "0", "text"]),
            "(1280, 0) is outside the 1280 by 800 screen"
        );
    }

    #[test]
    fn an_unknown_tool_or_method_and_bad_params_are_json_rpc_errors() {
        let host = FakeHost::default();
        let error = |sent: &str| {
            let Answer::Result(body) = answer_offering(sent, DESKTOP, &|tool| host.carry_out(tool))
            else {
                panic!("refused: {sent}");
            };
            let parsed = json::parse(&body).unwrap();
            (text(&parsed, &["id"]), text(&parsed, &["error", "code"]))
        };
        assert_eq!(
            error(&call(1, "undo", "{}")),
            ("1".to_owned(), "-32602".to_owned())
        );
        let sent = r#"{"jsonrpc":"2.0","id":"x","method":"resources/list"}"#;
        assert_eq!(error(sent), ("x".to_owned(), "-32601".to_owned()));
        let sent = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":[1]}"#;
        assert_eq!(error(sent), ("2".to_owned(), "-32602".to_owned()));
        let sent = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{}}"#;
        assert_eq!(error(sent), ("3".to_owned(), "-32602".to_owned()));
        let sent = r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#;
        assert_eq!(result(sent), Value::Object(Vec::new()));
        let sent = r#"{"jsonrpc":"2.0","id":5,"method":"ping","params":null}"#;
        assert_eq!(result(sent), Value::Object(Vec::new()));
    }

    #[test]
    fn a_notification_and_a_client_s_answer_take_no_answer() {
        let host = FakeHost::default();
        for sent in [
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":1,"message":"no"}}"#,
        ] {
            assert_eq!(
                answer(sent.as_bytes(), DESKTOP, &|tool| host.carry_out(tool)),
                None,
                "{sent}"
            );
        }
    }

    #[test]
    fn a_cancelled_notification_names_the_request_it_gives_up_on() {
        let read = |params: &str| {
            let body = format!(r#"{{"jsonrpc":"2.0","method":"notifications/cancelled"{params}}}"#);
            assert_eq!(
                answer(body.as_bytes(), DESKTOP, &|tool| panic!("{tool:?}")),
                None
            );
            match read_http(body.as_bytes(), HttpHeaders::default()) {
                Message::Cancelled(id) => Some(id),
                Message::Quiet => None,
                other => panic!("{other:?}"),
            }
        };
        let text = Id::String("7".to_owned());
        assert_eq!(read(r#","params":{"requestId":"7"}"#), Some(text));
        assert_eq!(read(r#","params":{"requestId":7}"#), Some(Id::Number(7)));
        for none in ["", r#","params":{}"#, r#","params":{"requestId":null}"#] {
            assert_eq!(read(none), None, "{none}");
        }
    }

    /// JSON-RPC 2.0 answers a message that isn't a request with a `null`
    /// ID, even one whose ID it read. A client's answer with both a result
    /// and an error, or an error that isn't one, isn't a message, and MCP's
    /// IDs are never null.
    #[test]
    fn a_refused_message_is_answered_with_a_null_id() {
        let host = FakeHost::default();
        for sent in [
            r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":"a"}"#,
            r#"{"jsonrpc":"2.0","id":2,"result":{},"error":{"code":1,"message":"no"}}"#,
            r#"{"jsonrpc":"2.0","id":3,"error":{"code":1.5,"message":"no"}}"#,
            r#"{"jsonrpc":"2.0","id":null,"result":{}}"#,
        ] {
            let Answer::Refused(body) =
                answer_offering(sent, DESKTOP, &|tool| host.carry_out(tool))
            else {
                panic!("expected refused: {sent}");
            };
            let parsed = json::parse(&body).unwrap();
            assert_eq!(parsed.get("id"), Some(&Value::Null), "{sent}");
        }
    }

    #[test]
    fn a_message_that_is_not_a_request_is_refused_with_its_error_code() {
        let host = FakeHost::default();
        let refused = [
            ("{", Error::PARSE),
            ("\u{ff}", Error::PARSE),
            ("[]", Error::INVALID_REQUEST),
            (
                r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
                Error::INVALID_REQUEST,
            ),
            (r#"{"id":1,"method":"ping"}"#, Error::INVALID_REQUEST),
            (
                r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
                Error::INVALID_REQUEST,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
                Error::INVALID_REQUEST,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":7}"#,
                Error::INVALID_REQUEST,
            ),
            (r#"{"jsonrpc":"2.0","id":1}"#, Error::INVALID_REQUEST),
            (
                r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#,
                Error::INVALID_REQUEST,
            ),
        ];
        for (sent, code) in refused {
            let Answer::Refused(body) =
                answer_offering(sent, DESKTOP, &|tool| host.carry_out(tool))
            else {
                panic!("expected refused: {sent}");
            };
            let parsed = json::parse(&body).unwrap();
            assert_eq!(
                text(&parsed, &["error", "code"]),
                code.to_string(),
                "{sent}"
            );
        }
    }

    #[test]
    fn offered_tool_names_match_tools_list_for_every_combination() {
        let host = FakeHost::default();
        for agents in [false, true] {
            for computer in [false, true] {
                let offered = Offered { computer, agents };
                let Answer::Result(body) = answer_offering(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
                    offered,
                    &|tool| host.carry_out(tool),
                ) else {
                    panic!("expected tools/list result");
                };
                let parsed = json::parse(&body).unwrap();
                let listed: Vec<&str> = parsed
                    .get("result")
                    .and_then(|r| r.get("tools"))
                    .and_then(Value::as_array)
                    .unwrap()
                    .iter()
                    .map(|t| t.get("name").and_then(Value::as_str).unwrap())
                    .collect();
                let names: Vec<&str> = offered.tool_names().collect();
                assert_eq!(names, listed, "{offered:?}");
                assert_eq!(offered.any(), !listed.is_empty(), "{offered:?}");
                for &name in AGENT_TOOL_NAMES.iter().chain(COMPUTER_TOOL_NAMES) {
                    assert_eq!(offered.offers(name), listed.contains(&name), "{name}");
                }
                assert!(!offered.offers("no_such_tool"));
            }
        }
    }
}
