//! The messages between `ap` on the host and the agent in the guest.
//!
//! A frame is a body length as a little-endian `u32`, then the body: one tag
//! byte and a payload. Each direction has its own type and its own tags, so a
//! request can only travel to the guest. [`ToHost`] reports what happened, and
//! asks the host for three things only: to open a URL, which [`ToHost::Open`]
//! carries on a connection of its own to [`OPEN_PORT`], to carry out a
//! pixel-level computer-use tool on the guest's screen, keyboard, and
//! pointer, which [`ToHost::Computer`] carries on a connection of its own to
//! [`COMPUTER_PORT`], and to call another agent, which [`ToHost::Call`]
//! carries on a connection of its own to [`CALL_PORT`]. The host answers a
//! computer-use tool on the same connection, with [`ToGuest::Png`] for each
//! part of a screenshot, then [`ToGuest::Done`], with
//! [`ToGuest::Unsettled`], with [`ToGuest::NoKey`], or with
//! [`ToGuest::Refused`]. It answers a call on the same connection too: with
//! a [`ToGuest::Agent`] for each agent the guest may call, then
//! [`ToGuest::Done`], with a [`ToGuest::Text`] for each part of what the
//! called agent wrote in its turn, then [`ToGuest::Turn`], with
//! [`ToGuest::Done`] once a run stopped, or with [`ToGuest::Refused`].
//!
//! The host asks the init for a computer-use tool, for an app of yours, with
//! a [`ToGuest::Tool`], on a connection that the init opened to
//! [`TOOL_PORT`]. The init answers there with the frames that the compositor
//! would answer it with, as [`ToHost::Stdout`], then [`ToHost::Exited`], as
//! if a command beside the harness had written them.
//!
//! Inside the guest, the init asks the desktop's compositor for what only it
//! knows with a [`ToCompositor`], on a connection of its own to the
//! desktop's Wayland socket. The compositor answers on the same connection,
//! with a [`FromCompositor::Window`] for each window, a
//! [`FromCompositor::Png`] for each part of a window's PNG, or a
//! [`FromCompositor::Tree`] for each part of a window's UI tree, then
//! [`FromCompositor::Done`], or with [`FromCompositor::Refused`]. A request
//! that changes a window, acts on one of its elements, types text, or waits
//! for a window to open, ends with [`FromCompositor::Done`] once the screen
//! settles, or with [`FromCompositor::Unsettled`] at the time limit, after a
//! [`FromCompositor::Opened`] for the window that opened. Its frames are
//! framed as the host's are.
//!
//! A body holds at most [`MAX_BODY`] bytes, but for one ACP message of a
//! session, [`ToGuest::Acp`] or [`ToHost::Acp`], which holds as many as
//! [`MAX_ACP`]. Its tag says so, so a longer frame of any other kind is
//! refused once its tag arrives, before the rest does.

use std::io::{self, Read, Write};
use std::time::Duration;

/// The largest body either side reads or writes.
pub const MAX_BODY: usize = 64 * 1024;
/// The most output one frame carries. Half a body leaves room for the tag.
pub const MAX_OUTPUT: usize = MAX_BODY / 2;
/// The most bytes of the one ACP message that a frame of a session carries,
/// which are as many as ACP's reader takes.
pub const MAX_ACP: usize = acp::MAX_MESSAGE;
/// The vsock port the init connects to on the host.
pub const PORT: u32 = 1024;
/// The vsock port the agent connects to on the host, once for each command
/// it may be asked to run beside the harness.
pub const EXEC_PORT: u32 = 1025;
/// The vsock port the agent connects to on the host, once, for what the host
/// types into a harness in a terminal, and the terminal's new sizes.
pub const KEYS_PORT: u32 = 1026;
/// The vsock port that a program in the guest connects to on the host, once
/// for each URL it asks the host to open.
pub const OPEN_PORT: u32 = 1027;
/// The vsock port that a program in the guest connects to on the host, once
/// for each computer-use tool it asks the host to carry out.
pub const COMPUTER_PORT: u32 = 1028;
/// The vsock port that a program in the guest connects to on the host, once
/// for each call of another agent that it asks the host for.
pub const CALL_PORT: u32 = 1029;
/// The vsock port that an arm64 desktop guest connects to in order to ask the
/// host's virtio-mem device to grow the guest's memory. Any guest process can
/// connect, so the caller isn't trusted; growing up to the already-mapped
/// desktop limit is already reachable by opening the display.
pub const MEMORY_PORT: u32 = 1030;
/// The vsock port that the init connects to on the host, once for each
/// computer-use tool that an app on the host may ask it for. The host takes
/// one only from a port that [`is_reserved`] in the guest, so the agent
/// can't answer an app in the init's place.
pub const TOOL_PORT: u32 = 1031;
/// Whether only root in the guest can connect from `port`: Linux gives a
/// vsock port below 1024 to no other user.
pub const fn is_reserved(port: u32) -> bool {
    port < 1024
}
/// The most bytes of key names or of text that one computer-use request
/// carries.
pub const MAX_TEXT: usize = 4096;
/// The most bytes of a keyboard layout's keymap, as XKB text, that the
/// guest takes. One with four layouts and a few options is about 84 KB.
pub const MAX_KEYMAP: usize = 256 * 1024;
/// The most bytes of the prompt that one call of another agent carries.
pub const MAX_PROMPT: usize = MAX_OUTPUT;
/// How long the compositor waits for the first window of a program that the
/// init launched.
pub const LAUNCH_WAIT: Duration = Duration::from_secs(10);

const RUN: u8 = 1;
const STDOUT: u8 = 2;
const STDERR: u8 = 3;
const EXITED: u8 = 4;
const READY: u8 = 5;
const START: u8 = 6;
const FAILED: u8 = 7;
const START_IN_TERMINAL: u8 = 8;
const INPUT: u8 = 9;
const RESIZE: u8 = 10;
const EXEC: u8 = 11;
const EXEC_IN_TERMINAL: u8 = 12;
const END_OF_INPUT: u8 = 13;
const TERMINATE: u8 = 14;
const OPEN: u8 = 15;
const CONNECT: u8 = 16;
const COMPUTER: u8 = 17;
const PNG: u8 = 18;
const DONE: u8 = 19;
const REFUSED: u8 = 20;
const OPEN_DISPLAY: u8 = 21;
const UNSETTLED: u8 = 22;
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
const KEYMAP: u8 = 34;
const ACP: u8 = 35;
const SESSION: u8 = 36;
const LAYOUT: u8 = 37;
const CALL: u8 = 38;
const AGENT: u8 = 39;
const TEXT: u8 = 40;
const TURN: u8 = 41;
const MODEL: u8 = 42;
const NO_KEY: u8 = 43;
const TYPE_TEXT: u8 = 44;
const LEFT_OUT: u8 = 45;
const TOOL: u8 = 46;

const HOST_TOOL: u8 = 1;
const COMPOSITOR_TOOL: u8 = 2;
const LAUNCH_TOOL: u8 = 3;

const SCREENSHOT: u8 = 1;
const POINTER_MOVE: u8 = 2;
const CLICK: u8 = 3;
const DRAG: u8 = 4;
const SCROLL: u8 = 5;
const KEY: u8 = 6;
const TYPE: u8 = 7;

const LIST_AGENTS: u8 = 1;
const START_AGENT: u8 = 2;
const MESSAGE_AGENT: u8 = 3;
const WAIT_AGENT: u8 = 4;
const STOP_AGENT: u8 = 5;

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

/// What the host asks of the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToGuest {
    /// Runs a program. The first argument names it. Arguments are bytes,
    /// because Linux's are, and can't contain a NUL.
    Run { argv: Vec<Vec<u8>> },
    /// Starts the harness as the user `agent`, as [`crate::agent`] says.
    Start(Start),
    /// Runs a command beside the harness, as `agent`, with the harness's
    /// environment and directory.
    Exec(Exec),
    /// Bytes for the program's input: typed into its terminal, if it has
    /// one.
    Input(Vec<u8>),
    /// The end of a command's input. A program in a terminal ignores it.
    EndOfInput,
    /// The new size of the program's terminal.
    Resize(Size),
    /// Sends the harness `SIGTERM`.
    Terminate,
    /// Connects to this port on the guest's loopback, in place of a command
    /// beside the harness. What [`ToGuest::Input`] carries goes to the
    /// connection, [`ToGuest::EndOfInput`] ends what is sent there, and what
    /// it sends back comes as [`ToHost::Stdout`], as [`crate::agent`] says.
    Connect(u16),
    /// A part of the PNG that a [`Computer::Screenshot`] asked for, in
    /// order, on the request's connection.
    Png(Vec<u8>),
    /// The computer-use request on this connection was carried out. For a
    /// screenshot, the parts before this are the whole PNG. For any other
    /// tool, the screen then settled.
    Done,
    /// The computer-use request on this connection was carried out, and the
    /// screen was still changing when the time limit passed.
    Unsettled,
    /// The [`Computer::Type`] on this connection typed nothing, because a
    /// character of the text isn't printable ASCII, a newline, or a tab, or
    /// has no key in the desktop's keyboard layout, because the text takes
    /// more key presses than the guest is sure to read, or because Caps Lock
    /// is on.
    /// The guest's compositor types the text instead, as
    /// [`ToCompositor::Type`] asks it to.
    NoKey,
    /// The computer-use request on this connection wasn't carried out, for
    /// this reason.
    Refused(Vec<u8>),
    /// Opens the desktop's display, as a program in the guest would, which
    /// starts the desktop if it isn't running. A window on the host sends it
    /// when it opens.
    OpenDisplay,
    /// A part of the keymap of your keyboard layout, as XKB text, which a
    /// window on the host sends when its keyboard gets one. The parts come
    /// in order, each at most [`MAX_OUTPUT`] bytes, and an empty part ends
    /// the keymap. A keymap with no other part is the desktop's default
    /// layout, and one past [`MAX_KEYMAP`] bytes is dropped. A keymap
    /// starts at its first layout.
    Keymap(Vec<u8>),
    /// Selects the layout at this index, from 0, of the last keymap, which
    /// a window on the host sends when your session selects another.
    Layout(u32),
    /// Starts the harness as [`ToGuest::Start`] does, for a session that
    /// the driver talks with, as [`crate::session`] says. A session's
    /// harness has no terminal and no prompt.
    Session(Start, Driver),
    /// One ACP message for the session, as JSON with no line feed.
    Acp(Vec<u8>),
    /// One of the agents that a [`Call::List`] on this connection may call,
    /// whose name is at most [`MAX_TEXT`] bytes, with no NUL.
    Agent(String),
    /// A part of what the called agent wrote in the turn that a call on
    /// this connection asked for, in order.
    Text(Vec<u8>),
    /// The turn that a call on this connection asked for: of the run named
    /// `run`, and with ACP's stop reason `stop` once it ended, or `None`
    /// while it goes on. The [`ToGuest::Text`] parts before it are what the
    /// agent wrote in it. Each value is at most [`MAX_TEXT`] bytes, with no
    /// NUL.
    Turn { run: String, stop: Option<String> },
    /// Carries out a computer-use tool for an app on the host, as the
    /// built-in MCP server does for the agent. It is never a
    /// [`Tool::Call`].
    Tool(Tool),
}

/// What a tool of the built-in MCP server, or of `ap mcp`, asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tool {
    /// A pixel-level tool, which the host carries out.
    Host(Computer),
    /// One of the compositor's own tools, which the compositor answers.
    Compositor(ToCompositor),
    /// Starts the program that the first argument names, with the rest as
    /// its arguments, and waits for its first window.
    Launch(Vec<String>),
    /// Calls an agent, through the host.
    Call(Call),
}

impl Tool {
    /// Which of the three it is, then what [`ToHost::Computer`] carries of
    /// it, the compositor's frame, or the arguments, each ended by a NUL.
    fn payload(&self) -> Result<Vec<u8>, ProtocolError> {
        let (kind, rest) = match self {
            Tool::Host(tool) => (HOST_TOOL, tool.payload()?),
            Tool::Compositor(request) => {
                let mut frame = Vec::new();
                request.write(&mut frame)?;
                (COMPOSITOR_TOOL, frame)
            }
            Tool::Launch(command) => {
                let argv: Vec<_> = (command.iter())
                    .map(|argument| argument.as_bytes().to_vec())
                    .collect();
                (LAUNCH_TOOL, argv_payload(&argv)?)
            }
            Tool::Call(_) => return Err(ProtocolError::Malformed),
        };
        Ok([&[kind], &rest[..]].concat())
    }

    /// Reads what [`Tool::payload`] writes, and nothing else.
    fn read(payload: &[u8]) -> Result<Tool, ProtocolError> {
        let (kind, mut rest) = payload.split_first().ok_or(ProtocolError::Malformed)?;
        match *kind {
            HOST_TOOL => Ok(Tool::Host(Computer::read(rest)?)),
            COMPOSITOR_TOOL => match ToCompositor::read(&mut rest)? {
                Some(request) if rest.is_empty() => Ok(Tool::Compositor(request)),
                _ => Err(ProtocolError::Malformed),
            },
            LAUNCH_TOOL => (read_argv(rest)?.into_iter())
                .map(|argument| String::from_utf8(argument).map_err(|_| ProtocolError::Malformed))
                .collect::<Result<_, _>>()
                .map(Tool::Launch),
            _ => Err(ProtocolError::Malformed),
        }
    }
}

/// How the guest agent talks with a session's harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Driver {
    /// The harness speaks ACP itself, and the driver passes the session's
    /// messages through, as [`crate::session`] says.
    PassThrough(PassThroughConfig),
    /// The harness is Claude Code, and the driver translates its
    /// `stream-json` into ACP, as [`crate::claude`] says.
    Claude,
    /// The harness is Codex's app server, and the driver translates its
    /// messages into ACP, as [`crate::codex`] says.
    Codex,
}

/// Optional configuration that an adapter supplies to
/// [`crate::session::PassThrough`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassThroughConfig {
    /// The ACP sign-in method ID to send in `authenticate`, if any.
    pub auth_method: Option<String>,
    /// The ACP session mode ID to send in `session/set_mode` after
    /// `session/new`, when the harness offers it.
    pub mode: Option<String>,
    /// Configuration options to send in `session/set_config_option` after
    /// `session/new`, in order, each only when the harness offers a matching
    /// option.
    pub config_options: Vec<ConfigSetting>,
    /// When true, answer every harness `session/request_permission` with
    /// `reject_once` inside the driver so none reaches the host.
    pub reject_permissions: bool,
    /// The MCP servers that the harness starts on its own, which the host's
    /// first prompt waits for, as [`crate::session`] says.
    pub servers: Option<Servers>,
    /// `data.errorName` on a `session/new` error that means the harness isn't
    /// signed in, so the driver reports `AUTH_REQUIRED` to prompts.
    pub signed_out_error: Option<String>,
}

/// Where a harness lists the MCP servers that it starts on its own, and
/// where it shows that it has started one. No value holds a NUL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Servers {
    /// The directory of the harness's configuration, which names the servers
    /// of the user and of each plugin, as [`crate::session::server_names`]
    /// and [`crate::session::plugins_off`] read it.
    pub config: String,
    /// The directory where the harness makes the directory that
    /// [`crate::session::server_names`] gives for a server, once it has
    /// started that server.
    pub started: String,
}

/// How [`crate::session::PassThrough`] matches a harness configuration option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigKey {
    /// Match an option whose `id` equals this value.
    Id(String),
    /// Match an option whose `category` equals this value.
    Category(String),
}

/// One configuration option value that an adapter asks
/// [`crate::session::PassThrough`] to set after `session/new`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSetting {
    pub key: ConfigKey,
    pub value: String,
}

const CONFIG_KEY_ID: u8 = 0;
const CONFIG_KEY_CATEGORY: u8 = 1;

impl Driver {
    /// Encodes the driver prefix that precedes a session's [`Start`] payload.
    fn payload(&self) -> Result<Vec<u8>, ProtocolError> {
        match self {
            Driver::PassThrough(config) => {
                let mut out = vec![1, u8::from(config.reject_permissions)];
                for optional in [&config.auth_method, &config.mode, &config.signed_out_error] {
                    if let Some(text) = optional {
                        if !is_name(text.as_bytes()) {
                            return Err(ProtocolError::Malformed);
                        }
                        out.extend_from_slice(text.as_bytes());
                    }
                    out.push(0);
                }
                let count = u32::try_from(config.config_options.len())
                    .map_err(|_| ProtocolError::Malformed)?;
                out.extend_from_slice(&count.to_le_bytes());
                for setting in &config.config_options {
                    let (kind, key) = match &setting.key {
                        ConfigKey::Id(key) => (CONFIG_KEY_ID, key),
                        ConfigKey::Category(key) => (CONFIG_KEY_CATEGORY, key),
                    };
                    if !is_name(key.as_bytes()) {
                        return Err(ProtocolError::Malformed);
                    }
                    check_texts([&setting.value])?;
                    out.push(kind);
                    out.extend_from_slice(key.as_bytes());
                    out.push(0);
                    out.extend_from_slice(setting.value.as_bytes());
                    out.push(0);
                }
                match &config.servers {
                    None => out.push(0),
                    Some(servers) => {
                        check_texts([&servers.config, &servers.started])?;
                        out.push(1);
                        for text in [&servers.config, &servers.started] {
                            out.extend_from_slice(text.as_bytes());
                            out.push(0);
                        }
                    }
                }
                Ok(out)
            }
            Driver::Claude => Ok(vec![2]),
            Driver::Codex => Ok(vec![3]),
        }
    }

    fn read(payload: &[u8]) -> Result<(Driver, &[u8]), ProtocolError> {
        let (tag, rest) = payload.split_first().ok_or(ProtocolError::Malformed)?;
        match *tag {
            1 => {
                let (flags, rest) = rest.split_first().ok_or(ProtocolError::Malformed)?;
                let reject_permissions = match *flags {
                    0 => false,
                    1 => true,
                    _ => return Err(ProtocolError::Malformed),
                };
                let (auth, rest) = split_nul(rest)?;
                let auth_method = (!auth.is_empty()).then(|| read_name(auth)).transpose()?;
                let (mode, rest) = split_nul(rest)?;
                let mode = (!mode.is_empty()).then(|| read_name(mode)).transpose()?;
                let (signed_out, rest) = split_nul(rest)?;
                let signed_out_error = (!signed_out.is_empty())
                    .then(|| read_name(signed_out))
                    .transpose()?;
                let (count, mut rest) = rest
                    .split_first_chunk::<4>()
                    .ok_or(ProtocolError::Malformed)?;
                let count = u32::from_le_bytes(*count);
                let mut config_options = Vec::new();
                for _ in 0..count {
                    let (kind, after_kind) = rest.split_first().ok_or(ProtocolError::Malformed)?;
                    let (key, after_key) = split_nul(after_kind)?;
                    let (value, after_value) = split_nul(after_key)?;
                    let key = read_name(key)?;
                    let key = match *kind {
                        CONFIG_KEY_ID => ConfigKey::Id(key),
                        CONFIG_KEY_CATEGORY => ConfigKey::Category(key),
                        _ => return Err(ProtocolError::Malformed),
                    };
                    let value = read_text(value)?;
                    config_options.push(ConfigSetting { key, value });
                    rest = after_value;
                }
                let (has_servers, rest) = rest.split_first().ok_or(ProtocolError::Malformed)?;
                let (servers, rest) = match *has_servers {
                    0 => (None, rest),
                    1 => {
                        let (config, rest) = split_nul(rest)?;
                        let (started, rest) = split_nul(rest)?;
                        let servers = Servers {
                            config: read_text(config)?,
                            started: read_text(started)?,
                        };
                        (Some(servers), rest)
                    }
                    _ => return Err(ProtocolError::Malformed),
                };
                Ok((
                    Driver::PassThrough(PassThroughConfig {
                        auth_method,
                        mode,
                        config_options,
                        reject_permissions,
                        servers,
                        signed_out_error,
                    }),
                    rest,
                ))
            }
            2 => Ok((Driver::Claude, rest)),
            3 => Ok((Driver::Codex, rest)),
            _ => Err(ProtocolError::Malformed),
        }
    }
}

/// Splits `bytes` at its first NUL, returning what precedes it and what follows.
fn split_nul(bytes: &[u8]) -> Result<(&[u8], &[u8]), ProtocolError> {
    let at = bytes
        .iter()
        .position(|byte| *byte == 0)
        .ok_or(ProtocolError::Malformed)?;
    Ok((&bytes[..at], &bytes[at + 1..]))
}

/// A command to run beside the harness. Arguments can't contain a NUL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exec {
    /// The command, and its arguments.
    pub argv: Vec<Vec<u8>>,
    /// The size of the terminal the command runs in. Without one, it runs
    /// with pipes.
    pub terminal: Option<Size>,
}

/// A terminal's size, in characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub rows: u16,
    pub columns: u16,
}

impl Size {
    fn to_bytes(self) -> [u8; 4] {
        let [a, b] = self.rows.to_le_bytes();
        let [c, d] = self.columns.to_le_bytes();
        [a, b, c, d]
    }

    fn from_bytes(bytes: &[u8; 4]) -> Size {
        Size {
            rows: u16::from_le_bytes([bytes[0], bytes[1]]),
            columns: u16::from_le_bytes([bytes[2], bytes[3]]),
        }
    }
}

/// How to start the harness. No value holds a NUL, because each one reaches
/// `execve` or `chdir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    /// The harness and its arguments, without the prompt.
    pub argv: Vec<Vec<u8>>,
    /// The harness's whole environment. A key is not empty and has no `=`.
    pub env: Vec<(Vec<u8>, Vec<u8>)>,
    /// The directory the harness starts in.
    pub directory: Vec<u8>,
    /// Where each share is mounted, in the order the host lists them. The
    /// share at index `i` is the device that [`crate::share::tag`] names
    /// for `i`.
    pub shares: Vec<Share>,
    /// The files the guest writes in the run's root before it mounts any
    /// share, as [`crate::agent`] says.
    pub files: Vec<GuestFile>,
    /// The files the guest writes once the shares are mounted, each only
    /// where nothing is at its path, as [`crate::agent`] says.
    pub absent_files: Vec<GuestFile>,
    /// The run's certificate authority, in PEM, which the guest trusts as
    /// [`crate::agent`] says. Empty when there is none.
    pub authority: Vec<u8>,
    /// The directory, which is absolute, that the harness keeps the
    /// transcripts of its conversations in, when its output can lack some of
    /// what the model answered, as [`crate::antigravity`] says. Only a
    /// harness with pipes takes it, and a session doesn't.
    pub transcripts: Option<Vec<u8>>,
    /// The MCP servers that the harness holds its first turn for, whose wait
    /// the guest ends, as [`crate::held`] says. It takes [`Start::transcripts`]
    /// to tell when the wait is over.
    pub servers: Option<Servers>,
    /// The directory and format that the harness keeps this run's session file
    /// in, when the guest reads the run's turns from it, as
    /// [`crate::transcript`] says. A session doesn't take it.
    pub session_files: Option<SessionFiles>,
    /// How the guest replays a finished headless or interactive run's
    /// transcript through the harness's ACP server, as [`crate::replay`] says.
    /// A session doesn't take it, and neither does a start with
    /// `session_files`.
    pub replay: Option<Replay>,
    /// The prompt, which follows the last argument. `None` takes the one the
    /// agent was built with.
    pub prompt: Option<Vec<u8>>,
    /// The size of the terminal the harness starts in. Without one, it
    /// starts with pipes.
    pub terminal: Option<Size>,
}

/// How the guest translates session files in [`SessionFiles::directory`], as
/// [`crate::transcript`] says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionFormat {
    /// Pass-through `.acp.jsonl` messages only.
    PassThrough,
    /// Claude Code `<session-id>.jsonl` files (and `.acp.jsonl`).
    Claude,
    /// Codex `rollout-<time>-<id>.jsonl` files (and `.acp.jsonl`), in a
    /// directory for each day.
    Codex,
}

impl SessionFormat {
    fn tag(self) -> &'static [u8] {
        match self {
            SessionFormat::PassThrough => b"passthrough",
            SessionFormat::Claude => b"claude",
            SessionFormat::Codex => b"codex",
        }
    }

    fn from_tag(tag: &[u8]) -> Result<SessionFormat, ProtocolError> {
        match tag {
            b"passthrough" => Ok(SessionFormat::PassThrough),
            b"claude" => Ok(SessionFormat::Claude),
            b"codex" => Ok(SessionFormat::Codex),
            _ => Err(ProtocolError::Malformed),
        }
    }
}

/// Where a headless or interactive harness keeps this run's session files,
/// and which format the guest translates there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFiles {
    /// The absolute guest directory where the harness writes its session
    /// files.
    pub directory: Vec<u8>,
    /// Which harness format the guest reads in [`Self::directory`].
    pub format: SessionFormat,
}

/// How the guest replays a finished headless or interactive run's transcript
/// through the harness's ACP server, as [`crate::replay`] says. No value holds
/// a NUL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replay {
    /// The ACP server and its arguments (e.g. `["/usr/local/bin/agy", "acp"]`).
    pub argv: Vec<Vec<u8>>,
    /// Environment adjustments on top of the run's environment: `Some(value)`
    /// sets or overrides the variable, and `None` removes it. A key is not
    /// empty and has no `=`.
    pub env: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// The ACP sign-in method ID to send in `authenticate` before
    /// `session/list` and `session/load`, if configured.
    pub auth_method: Option<String>,
    /// Whether to read `ap/model` from the `model`-category entry's
    /// `currentValue` in `session/load`'s `configOptions`.
    pub read_model: bool,
    /// Whether this run resumed an existing session (`--resume`), so replay
    /// captures a pre-run baseline and keeps only newly added turns.
    pub resume: bool,
    /// Whether the guest may already hold sessions from earlier runs (e.g.
    /// `PERSIST sessions`, `PERSIST home`, or `--resume`), so replay takes a
    /// pre-run snapshot of existing session IDs and timestamps.
    pub has_prior_sessions: bool,
    /// The session ID the host resolved for `--resume`, if known on the host.
    pub resumed_session: Option<String>,
    /// Where the host doesn't know that ID, the command that prints it in the
    /// guest, before the harness starts. No argument is empty.
    pub find_resumed: Vec<Vec<u8>>,
    /// Absolute guest file paths that each replay pass snapshots before
    /// starting the ACP server and restores (or removes if absent before) once
    /// the server exits, so offline authentication cannot clobber kept state.
    pub preserve_files: Vec<Vec<u8>>,
}

/// A share, as the guest mounts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    /// The guest path, which is absolute.
    pub path: Vec<u8>,
    /// For a file share, the file's name in the share's root. The guest
    /// mounts that one file at `path`.
    pub file: Option<Vec<u8>>,
    /// For a directory share, the paths beneath `path` that show what the
    /// run's root has at them, not the share's, as [`crate::agent`] says.
    /// Each is relative.
    pub from_image: Vec<Vec<u8>>,
    /// Whether the share holds the upper layer of an overlay on `path`,
    /// with what the run's root has there below it, in place of being
    /// mounted there itself, as [`crate::agent`] says.
    pub overlay: bool,
}

/// What a [`Share`]'s third string holds when the share holds an overlay's
/// upper layer.
const OVERLAY: &[u8] = b"overlay";

impl Share {
    /// Whether every value can reach `mount`: an absolute path, a file that
    /// is one name, and paths from the image that are each a relative path
    /// of one or more names. A file share has no paths from the image, and
    /// holds no overlay.
    fn is_valid(&self) -> bool {
        let one_name = |name: &[u8]| {
            !name.is_empty() && !name.contains(&b'/') && name != b"." && name != b".."
        };
        let relative = |path: &Vec<u8>| path.split(|byte| *byte == b'/').all(one_name);
        self.path.starts_with(b"/")
            && self.file.as_deref().is_none_or(one_name)
            && self.from_image.iter().all(relative)
            && (self.file.is_none() || (self.from_image.is_empty() && !self.overlay))
    }
}

/// A file the guest writes, where and when [`Start`] says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestFile {
    /// The guest path, which is absolute.
    pub path: Vec<u8>,
    pub contents: Vec<u8>,
}

/// What the guest tells the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToHost {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    /// The program ended with this status: its exit code, 126 if it couldn't
    /// be executed, 127 if it wasn't found, or 128+n for signal n.
    Exited(u8),
    /// The init is up, on a kernel with this release.
    Ready(Vec<u8>),
    /// The harness couldn't start, for this reason.
    Failed(Vec<u8>),
    /// Asks the host to open this URL. The guest chose every byte.
    Open(Vec<u8>),
    /// Asks the host to carry out a pixel-level computer-use tool. The guest
    /// chose every byte, so the host checks each value before it acts.
    Computer(Computer),
    /// One ACP message from the session, or of a turn that the guest read in
    /// the harness's session file, as JSON with no line feed. The guest chose
    /// every byte.
    Acp(Vec<u8>),
    /// The guest left out something of the harness's session file, because
    /// it doesn't know what it is or can't read it.
    LeftOut,
    /// Asks the host to call another agent. The guest chose every byte, so
    /// the host checks each value before it acts.
    Call(Call),
    /// The model that a session's harness reported as the session started.
    /// The guest chose every byte, so the host checks it before acting on it.
    Model(Vec<u8>),
}

/// A tool of SPEC.md's `Agents calling agents`, and its arguments. Each
/// agent's and run's name is from 1 to [`MAX_TEXT`] bytes of UTF-8, with no
/// NUL, and each prompt at most [`MAX_PROMPT`] bytes of UTF-8. The reader
/// checks nothing more of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    /// Lists the agents the caller may call.
    List,
    /// Starts a run of `agent`, with `prompt` as its first turn.
    Start { agent: String, prompt: String },
    /// Sends `prompt` to the run named `run`.
    Message { run: String, prompt: String },
    /// Waits for the turn of the run named `run` to end.
    Wait { run: String },
    /// Stops the run named `run`.
    Stop { run: String },
}

impl Call {
    /// The tool, then the agent's or the run's name, then for a call with a
    /// prompt, a NUL and the prompt.
    fn payload(&self) -> Result<Vec<u8>, ProtocolError> {
        let (tool, name, prompt) = match self {
            Call::List => return Ok(vec![LIST_AGENTS]),
            Call::Start { agent, prompt } => (START_AGENT, agent, Some(prompt)),
            Call::Message { run, prompt } => (MESSAGE_AGENT, run, Some(prompt)),
            Call::Wait { run } => (WAIT_AGENT, run, None),
            Call::Stop { run } => (STOP_AGENT, run, None),
        };
        if !is_name(name.as_bytes()) || prompt.is_some_and(|prompt| prompt.len() > MAX_PROMPT) {
            return Err(ProtocolError::Malformed);
        }
        let mut payload = [&[tool], name.as_bytes()].concat();
        if let Some(prompt) = prompt {
            payload.push(0);
            payload.extend_from_slice(prompt.as_bytes());
        }
        Ok(payload)
    }

    /// Reads what [`Call::payload`] writes, and nothing else.
    fn read(payload: &[u8]) -> Result<Call, ProtocolError> {
        let (tool, rest) = payload.split_first().ok_or(ProtocolError::Malformed)?;
        let prompted = || {
            let at = (rest.iter().position(|byte| *byte == 0)).ok_or(ProtocolError::Malformed)?;
            let prompt = &rest[at + 1..];
            if prompt.len() > MAX_PROMPT {
                return Err(ProtocolError::Malformed);
            }
            let prompt =
                String::from_utf8(prompt.to_vec()).map_err(|_| ProtocolError::Malformed)?;
            Ok((read_name(&rest[..at])?, prompt))
        };
        Ok(match *tool {
            LIST_AGENTS if rest.is_empty() => Call::List,
            START_AGENT => {
                let (agent, prompt) = prompted()?;
                Call::Start { agent, prompt }
            }
            MESSAGE_AGENT => {
                let (run, prompt) = prompted()?;
                Call::Message { run, prompt }
            }
            WAIT_AGENT => Call::Wait {
                run: read_name(rest)?,
            },
            STOP_AGENT => Call::Stop {
                run: read_name(rest)?,
            },
            _ => return Err(ProtocolError::Malformed),
        })
    }
}

/// Whether `name` can name an agent or a run in a [`Call`]: from 1 to
/// [`MAX_TEXT`] bytes, with no NUL.
pub fn is_name(name: &[u8]) -> bool {
    (1..=MAX_TEXT).contains(&name.len()) && !name.contains(&0)
}

/// A pixel-level computer-use tool, as SPEC.md's `OS` names it, and its
/// arguments. Coordinates are screen pixels, counted from the top left
/// corner, and the reader doesn't know the screen's size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Computer {
    Screenshot,
    PointerMove(Point),
    /// Clicks `count` times.
    Click {
        at: Point,
        button: Button,
        count: u8,
    },
    /// Presses the left button at one point, and releases it at the other.
    Drag {
        from: Point,
        to: Point,
    },
    /// Turns the wheel `dx` steps right and `dy` steps down, where a negative
    /// count turns it left or up.
    Scroll {
        at: Point,
        dx: i16,
        dy: i16,
    },
    /// Key names joined by `+`, such as `ctrl+l`. At most [`MAX_TEXT`]
    /// bytes.
    Key(String),
    /// Text to type. At most [`MAX_TEXT`] bytes.
    Type(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Point {
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

impl Computer {
    /// The tool, then its arguments: each coordinate and count of steps a
    /// little-endian 16-bit number, the button and the click's count a
    /// byte each, and key names and text as UTF-8.
    fn payload(&self) -> Result<Vec<u8>, ProtocolError> {
        let point = |point: &Point| [point.x.to_le_bytes(), point.y.to_le_bytes()].concat();
        let text = |tool: u8, text: &String| match text.len() <= MAX_TEXT {
            true => Ok([&[tool], text.as_bytes()].concat()),
            false => Err(ProtocolError::TooLarge(text.len())),
        };
        Ok(match self {
            Computer::Screenshot => vec![SCREENSHOT],
            Computer::PointerMove(at) => [&[POINTER_MOVE], &point(at)[..]].concat(),
            Computer::Click { at, button, count } => {
                let button = match button {
                    Button::Left => 0,
                    Button::Middle => 1,
                    Button::Right => 2,
                };
                [&[CLICK], &point(at)[..], &[button, *count]].concat()
            }
            Computer::Drag { from, to } => [&[DRAG], &point(from)[..], &point(to)].concat(),
            Computer::Scroll { at, dx, dy } => {
                let steps = [dx.to_le_bytes(), dy.to_le_bytes()].concat();
                [&[SCROLL], &point(at)[..], &steps].concat()
            }
            Computer::Key(keys) => text(KEY, keys)?,
            Computer::Type(typed) => text(TYPE, typed)?,
        })
    }

    /// Reads what [`Computer::payload`] writes, and nothing else.
    fn read(payload: &[u8]) -> Result<Computer, ProtocolError> {
        let (tool, rest) = payload.split_first().ok_or(ProtocolError::Malformed)?;
        let numbers = |count: usize| read_numbers(rest, &[count]);
        let text = || match rest.len() <= MAX_TEXT {
            true => String::from_utf8(rest.to_vec()).map_err(|_| ProtocolError::Malformed),
            false => Err(ProtocolError::Malformed),
        };
        let point = |x, y| Point { x, y };
        Ok(match *tool {
            SCREENSHOT if rest.is_empty() => Computer::Screenshot,
            POINTER_MOVE => match numbers(2)?[..] {
                [x, y] => Computer::PointerMove(point(x, y)),
                _ => return Err(ProtocolError::Malformed),
            },
            CLICK => {
                let [x0, x1, y0, y1, button, count] = rest else {
                    return Err(ProtocolError::Malformed);
                };
                let button = match button {
                    0 => Button::Left,
                    1 => Button::Middle,
                    2 => Button::Right,
                    _ => return Err(ProtocolError::Malformed),
                };
                Computer::Click {
                    at: point(
                        u16::from_le_bytes([*x0, *x1]),
                        u16::from_le_bytes([*y0, *y1]),
                    ),
                    button,
                    count: *count,
                }
            }
            DRAG => match numbers(4)?[..] {
                [x, y, to_x, to_y] => Computer::Drag {
                    from: point(x, y),
                    to: point(to_x, to_y),
                },
                _ => return Err(ProtocolError::Malformed),
            },
            SCROLL => match numbers(4)?[..] {
                [x, y, dx, dy] => Computer::Scroll {
                    at: point(x, y),
                    dx: dx as i16,
                    dy: dy as i16,
                },
                _ => return Err(ProtocolError::Malformed),
            },
            KEY => Computer::Key(text()?),
            TYPE => Computer::Type(text()?),
            _ => return Err(ProtocolError::Malformed),
        })
    }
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
    /// Takes the keymap that the init keeps at [`crate::agent::KEYMAP`]
    /// again, or the default layout when there is none there, and selects
    /// the layout of it that the init keeps at [`crate::agent::LAYOUT`], or
    /// its first when there is none there.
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
        let Some(body) = read_body(reader, false)? else {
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
            ToCompositor::Windows => write_frame(writer, WINDOWS, &[]),
            ToCompositor::Capture(id) => write_frame(writer, CAPTURE, &id.to_le_bytes()),
            ToCompositor::Focus(id) => write_frame(writer, FOCUS, &id.to_le_bytes()),
            ToCompositor::Close(id) => write_frame(writer, CLOSE, &id.to_le_bytes()),
            ToCompositor::Launched(group) => write_frame(writer, LAUNCHED, &group.to_le_bytes()),
            ToCompositor::UiTree(id) => write_frame(writer, UI_TREE, &id.to_le_bytes()),
            ToCompositor::Keymap => write_frame(writer, KEYMAP, &[]),
            ToCompositor::Type(text) => {
                check_texts([text])?;
                write_frame(writer, TYPE_TEXT, text.as_bytes())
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
                write_frame(writer, UI_ACT, &payload.concat())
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
                write_frame(writer, MOVE, &payload)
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
fn check_texts<'a>(texts: impl IntoIterator<Item = &'a String>) -> Result<(), ProtocolError> {
    match (texts.into_iter()).all(|text| text.len() <= MAX_TEXT && !text.contains('\0')) {
        true => Ok(()),
        false => Err(ProtocolError::Malformed),
    }
}

/// `text` as UTF-8 of at most [`MAX_TEXT`] bytes.
fn read_text(text: &[u8]) -> Result<String, ProtocolError> {
    match text.len() <= MAX_TEXT {
        true => String::from_utf8(text.to_vec()).map_err(|_| ProtocolError::Malformed),
        false => Err(ProtocolError::Malformed),
    }
}

/// `name` as a name that [`is_name`] takes, in UTF-8.
fn read_name(name: &[u8]) -> Result<String, ProtocolError> {
    match is_name(name) {
        true => String::from_utf8(name.to_vec()).map_err(|_| ProtocolError::Malformed),
        false => Err(ProtocolError::Malformed),
    }
}

/// A little-endian 32-bit number that is all of `payload`, such as a
/// window's ID.
fn read_id(payload: &[u8]) -> Result<u32, ProtocolError> {
    match payload.try_into() {
        Ok(id) => Ok(u32::from_le_bytes(id)),
        Err(_) => Err(ProtocolError::Malformed),
    }
}

/// The little-endian 16-bit numbers that are all of `payload`, when it
/// holds one of the `counts`.
fn read_numbers(payload: &[u8], counts: &[usize]) -> Result<Vec<u16>, ProtocolError> {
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
        let Some(body) = read_body(reader, false)? else {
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
            FromCompositor::Window(window) => write_frame(writer, WINDOW, &window.payload()?),
            FromCompositor::Png(part) => write_frame(writer, PNG, part),
            FromCompositor::Tree(part) => write_frame(writer, TREE, part),
            FromCompositor::Opened(id) => write_frame(writer, OPENED, &id.to_le_bytes()),
            FromCompositor::Done => write_frame(writer, DONE, &[]),
            FromCompositor::Unsettled => write_frame(writer, UNSETTLED, &[]),
            FromCompositor::Refused(reason) => write_frame(writer, REFUSED, reason),
        }
    }
}

impl ToGuest {
    /// Reads one message, or `None` if the stream ended between frames.
    pub fn read(reader: &mut impl Read) -> Result<Option<ToGuest>, ProtocolError> {
        let Some(body) = read_body(reader, true)? else {
            return Ok(None);
        };
        let (tag, payload) = body.split_first().ok_or(ProtocolError::Malformed)?;
        match *tag {
            RUN => Ok(Some(ToGuest::Run {
                argv: read_argv(payload)?,
            })),
            EXEC => Ok(Some(ToGuest::Exec(Exec {
                argv: read_argv(payload)?,
                terminal: None,
            }))),
            EXEC_IN_TERMINAL => {
                let (size, rest) = payload
                    .split_first_chunk::<4>()
                    .ok_or(ProtocolError::Malformed)?;
                Ok(Some(ToGuest::Exec(Exec {
                    argv: read_argv(rest)?,
                    terminal: Some(Size::from_bytes(size)),
                })))
            }
            END_OF_INPUT if payload.is_empty() => Ok(Some(ToGuest::EndOfInput)),
            END_OF_INPUT => Err(ProtocolError::Malformed),
            TERMINATE if payload.is_empty() => Ok(Some(ToGuest::Terminate)),
            TERMINATE => Err(ProtocolError::Malformed),
            OPEN_DISPLAY if payload.is_empty() => Ok(Some(ToGuest::OpenDisplay)),
            OPEN_DISPLAY => Err(ProtocolError::Malformed),
            KEYMAP => Ok(Some(ToGuest::Keymap(payload.to_vec()))),
            LAYOUT => Ok(Some(ToGuest::Layout(read_id(payload)?))),
            TOOL => Ok(Some(ToGuest::Tool(Tool::read(payload)?))),
            CONNECT => match payload.try_into() {
                Ok(port) => Ok(Some(ToGuest::Connect(u16::from_le_bytes(port)))),
                Err(_) => Err(ProtocolError::Malformed),
            },
            START => Ok(Some(ToGuest::Start(read_start(payload, None)?))),
            START_IN_TERMINAL => {
                let (size, rest) = payload
                    .split_first_chunk::<4>()
                    .ok_or(ProtocolError::Malformed)?;
                let start = read_start(rest, Some(Size::from_bytes(size)))?;
                Ok(Some(ToGuest::Start(start)))
            }
            SESSION => {
                let (driver, rest) = Driver::read(payload)?;
                match read_start(rest, None)? {
                    Start {
                        prompt: Some(_), ..
                    }
                    | Start {
                        session_files: Some(_),
                        ..
                    }
                    | Start {
                        replay: Some(_), ..
                    } => Err(ProtocolError::Malformed),
                    start => Ok(Some(ToGuest::Session(start, driver))),
                }
            }
            ACP => Ok(Some(ToGuest::Acp(payload.to_vec()))),
            INPUT => Ok(Some(ToGuest::Input(payload.to_vec()))),
            PNG => Ok(Some(ToGuest::Png(payload.to_vec()))),
            DONE if payload.is_empty() => Ok(Some(ToGuest::Done)),
            DONE => Err(ProtocolError::Malformed),
            UNSETTLED if payload.is_empty() => Ok(Some(ToGuest::Unsettled)),
            UNSETTLED => Err(ProtocolError::Malformed),
            NO_KEY if payload.is_empty() => Ok(Some(ToGuest::NoKey)),
            NO_KEY => Err(ProtocolError::Malformed),
            REFUSED => Ok(Some(ToGuest::Refused(payload.to_vec()))),
            AGENT => Ok(Some(ToGuest::Agent(read_name(payload)?))),
            TEXT => Ok(Some(ToGuest::Text(payload.to_vec()))),
            TURN => {
                let (run, stop) = match payload.iter().position(|byte| *byte == 0) {
                    Some(at) => (&payload[..at], Some(read_name(&payload[at + 1..])?)),
                    None => (payload, None),
                };
                Ok(Some(ToGuest::Turn {
                    run: read_name(run)?,
                    stop,
                }))
            }
            RESIZE => match payload.try_into() {
                Ok(size) => Ok(Some(ToGuest::Resize(Size::from_bytes(size)))),
                Err(_) => Err(ProtocolError::Malformed),
            },
            tag => Err(ProtocolError::UnknownTag(tag)),
        }
    }

    pub fn write(&self, writer: &mut impl Write) -> Result<(), ProtocolError> {
        match self {
            ToGuest::Run { argv } => write_frame(writer, RUN, &argv_payload(argv)?),
            ToGuest::Exec(exec) => match exec.terminal {
                None => write_frame(writer, EXEC, &argv_payload(&exec.argv)?),
                Some(size) => {
                    let payload = [&size.to_bytes()[..], &argv_payload(&exec.argv)?].concat();
                    write_frame(writer, EXEC_IN_TERMINAL, &payload)
                }
            },
            ToGuest::EndOfInput => write_frame(writer, END_OF_INPUT, &[]),
            ToGuest::Start(start) => match start.terminal {
                None => write_frame(writer, START, &start_payload(start)?),
                Some(size) => {
                    let payload = [&size.to_bytes()[..], &start_payload(start)?].concat();
                    write_frame(writer, START_IN_TERMINAL, &payload)
                }
            },
            ToGuest::Session(start, driver) => {
                if start.terminal.is_some()
                    || start.prompt.is_some()
                    || start.session_files.is_some()
                    || start.replay.is_some()
                {
                    return Err(ProtocolError::Malformed);
                }
                let payload = [&driver.payload()?[..], &start_payload(start)?].concat();
                write_frame(writer, SESSION, &payload)
            }
            ToGuest::Acp(message) => write_frame(writer, ACP, message),
            ToGuest::Input(bytes) => write_frame(writer, INPUT, bytes),
            ToGuest::Resize(size) => write_frame(writer, RESIZE, &size.to_bytes()),
            ToGuest::Terminate => write_frame(writer, TERMINATE, &[]),
            ToGuest::OpenDisplay => write_frame(writer, OPEN_DISPLAY, &[]),
            ToGuest::Keymap(part) => write_frame(writer, KEYMAP, part),
            ToGuest::Layout(index) => write_frame(writer, LAYOUT, &index.to_le_bytes()),
            ToGuest::Connect(port) => write_frame(writer, CONNECT, &port.to_le_bytes()),
            ToGuest::Tool(tool) => write_frame(writer, TOOL, &tool.payload()?),
            ToGuest::Png(part) => write_frame(writer, PNG, part),
            ToGuest::Done => write_frame(writer, DONE, &[]),
            ToGuest::Unsettled => write_frame(writer, UNSETTLED, &[]),
            ToGuest::NoKey => write_frame(writer, NO_KEY, &[]),
            ToGuest::Refused(reason) => write_frame(writer, REFUSED, reason),
            ToGuest::Agent(name) if is_name(name.as_bytes()) => {
                write_frame(writer, AGENT, name.as_bytes())
            }
            ToGuest::Text(part) => write_frame(writer, TEXT, part),
            ToGuest::Turn { run, stop } => {
                let mut payload = run.as_bytes().to_vec();
                if let Some(stop) = stop {
                    payload.push(0);
                    payload.extend_from_slice(stop.as_bytes());
                }
                let names = std::iter::once(run).chain(stop);
                match names.into_iter().all(|name| is_name(name.as_bytes())) {
                    true => write_frame(writer, TURN, &payload),
                    false => Err(ProtocolError::Malformed),
                }
            }
            ToGuest::Agent(_) => Err(ProtocolError::Malformed),
        }
    }
}

/// The frames of `messages`, in order. A message that [`ToGuest::write`]
/// refuses, such as one too long for a frame, is left out, so a caller makes
/// only messages that it writes.
pub fn frames(messages: &[ToGuest]) -> Vec<u8> {
    let mut frames = Vec::new();
    for message in messages {
        let _ = message.write(&mut frames);
    }
    frames
}

/// Arguments, each ending with a NUL. There is at least one.
fn argv_payload(argv: &[Vec<u8>]) -> Result<Vec<u8>, ProtocolError> {
    if argv.is_empty() || argv.iter().any(|arg| arg.contains(&0)) {
        return Err(ProtocolError::Malformed);
    }
    let mut payload = Vec::new();
    for arg in argv {
        payload.extend_from_slice(arg);
        payload.push(0);
    }
    Ok(payload)
}

fn read_argv(payload: &[u8]) -> Result<Vec<Vec<u8>>, ProtocolError> {
    let args = payload.strip_suffix(&[0]).ok_or(ProtocolError::Malformed)?;
    Ok(args.split(|byte| *byte == 0).map(<[u8]>::to_vec).collect())
}

/// A start's payload: the number of arguments, of variables, of shares, of
/// files, of files written only when absent, of replay arguments (0 when there
/// is no replay), and of replay environment adjustments, each a little-endian
/// `u32`, then the arguments, the variables as `key=value`, each share's
/// guest path, its file's name, which is empty for a directory, `overlay`
/// for an overlay's share and nothing for any other, and each of its paths
/// from the image, then an empty string, each file's guest path and
/// contents, each file's written only when absent likewise, the directory,
/// the run's certificate authority, the transcripts' directory, the servers'
/// configuration directory (followed by where they show as started when
/// non-empty), and then the session files' directory (followed by its format
/// name when non-empty), each empty when there is none, the replay fields when
/// `replay_argc > 0` (arguments, environment adjustments as `key=value` or
/// `key` to unset, flags `r`/`m`/`p`, auth method, resumed session ID, the
/// command that finds it, and absolute paths to preserve across each pass, the
/// last two each ended by an empty string), and the prompt if there is one.
/// Every string ends with a NUL. A start in a terminal has its own tag, and the
/// terminal's rows and columns, each a little-endian `u16`, before the payload.
fn start_payload(start: &Start) -> Result<Vec<u8>, ProtocolError> {
    let valid_replay = |replay: &Replay| {
        !replay.argv.is_empty()
            && replay.env.iter().all(|(key, _)| is_key(key))
            && (replay.auth_method.as_deref()).is_none_or(|method| is_name(method.as_bytes()))
            && (replay.resumed_session.as_deref()).is_none_or(|id| is_name(id.as_bytes()))
            && (replay.resumed_session.is_none() || replay.resume)
            && (replay.find_resumed.is_empty()
                || (replay.resume && replay.resumed_session.is_none()))
            && !replay.find_resumed.iter().any(Vec::is_empty)
            && replay
                .preserve_files
                .iter()
                .all(|path| path.starts_with(b"/"))
    };
    if start.argv.is_empty()
        || start.env.iter().any(|(key, _)| !is_key(key))
        || !start.shares.iter().all(Share::is_valid)
        || !(start.files.iter().chain(&start.absent_files)).all(|file| file.path.starts_with(b"/"))
        || start
            .transcripts
            .as_deref()
            .is_some_and(|path| !path.starts_with(b"/"))
        || start
            .session_files
            .as_ref()
            .is_some_and(|sf| !sf.directory.starts_with(b"/"))
        || (start.servers.as_ref()).is_some_and(|servers| !servers.config.starts_with('/'))
        || (start.session_files.is_some() && start.replay.is_some())
        || start.replay.as_ref().is_some_and(|r| !valid_replay(r))
    {
        return Err(ProtocolError::Malformed);
    }
    let count = |n: usize| u32::try_from(n).map_err(|_| ProtocolError::Malformed);
    let (replay_argc, replay_envc) = match &start.replay {
        Some(replay) => (replay.argv.len(), replay.env.len()),
        None => (0, 0),
    };
    let mut payload = Vec::new();
    payload.extend_from_slice(&count(start.argv.len())?.to_le_bytes());
    payload.extend_from_slice(&count(start.env.len())?.to_le_bytes());
    payload.extend_from_slice(&count(start.shares.len())?.to_le_bytes());
    payload.extend_from_slice(&count(start.files.len())?.to_le_bytes());
    payload.extend_from_slice(&count(start.absent_files.len())?.to_le_bytes());
    payload.extend_from_slice(&count(replay_argc)?.to_le_bytes());
    payload.extend_from_slice(&count(replay_envc)?.to_le_bytes());
    let variables = start
        .env
        .iter()
        .map(|(key, value)| [key.as_slice(), b"=", value].concat());
    let mut replay_strings = Vec::new();
    if let Some(replay) = &start.replay {
        replay_strings.extend(replay.argv.iter().cloned());
        for (key, value) in &replay.env {
            match value {
                Some(value) => replay_strings.push([key.as_slice(), b"=", value].concat()),
                None => replay_strings.push(key.clone()),
            }
        }
        let mut flags = Vec::with_capacity(3);
        if replay.resume {
            flags.push(b'r');
        }
        if replay.read_model {
            flags.push(b'm');
        }
        if replay.has_prior_sessions {
            flags.push(b'p');
        }
        replay_strings.push(flags);
        replay_strings.push(
            replay
                .auth_method
                .as_deref()
                .unwrap_or_default()
                .as_bytes()
                .to_vec(),
        );
        replay_strings.push(
            replay
                .resumed_session
                .as_deref()
                .unwrap_or_default()
                .as_bytes()
                .to_vec(),
        );
        replay_strings.extend(replay.find_resumed.iter().cloned());
        replay_strings.push(Vec::new());
        replay_strings.extend(replay.preserve_files.iter().cloned());
        replay_strings.push(Vec::new());
    }
    let server_strings: Vec<Vec<u8>> = match &start.servers {
        Some(servers) => vec![
            servers.config.clone().into_bytes(),
            servers.started.clone().into_bytes(),
        ],
        None => vec![Vec::new()],
    };
    let session_file_strings: Vec<Vec<u8>> = match &start.session_files {
        Some(sf) => vec![sf.directory.clone(), sf.format.tag().to_vec()],
        None => vec![Vec::new()],
    };
    let strings = (start.argv.iter().cloned())
        .chain(variables)
        .chain(start.shares.iter().flat_map(|share| {
            let overlay = if share.overlay { OVERLAY } else { b"" };
            [
                share.path.clone(),
                share.file.clone().unwrap_or_default(),
                overlay.to_vec(),
            ]
            .into_iter()
            .chain(share.from_image.iter().cloned())
            .chain([Vec::new()])
        }))
        .chain(
            (start.files.iter().chain(&start.absent_files))
                .flat_map(|file| [file.path.clone(), file.contents.clone()]),
        )
        .chain([
            start.directory.clone(),
            start.authority.clone(),
            start.transcripts.clone().unwrap_or_default(),
        ])
        .chain(server_strings)
        .chain(session_file_strings)
        .chain(replay_strings)
        .chain(start.prompt.clone());
    for text in strings {
        if text.contains(&0) {
            return Err(ProtocolError::Malformed);
        }
        payload.extend_from_slice(&text);
        payload.push(0);
    }
    Ok(payload)
}

fn read_start(payload: &[u8], terminal: Option<Size>) -> Result<Start, ProtocolError> {
    let (argc, rest) = payload
        .split_first_chunk::<4>()
        .ok_or(ProtocolError::Malformed)?;
    let (envc, rest) = rest
        .split_first_chunk::<4>()
        .ok_or(ProtocolError::Malformed)?;
    let (sharec, rest) = rest
        .split_first_chunk::<4>()
        .ok_or(ProtocolError::Malformed)?;
    let (argc, envc) = (u32::from_le_bytes(*argc), u32::from_le_bytes(*envc));
    let (filec, rest) = rest
        .split_first_chunk::<4>()
        .ok_or(ProtocolError::Malformed)?;
    let (absentc, rest) = rest
        .split_first_chunk::<4>()
        .ok_or(ProtocolError::Malformed)?;
    let (replay_argc, rest) = rest
        .split_first_chunk::<4>()
        .ok_or(ProtocolError::Malformed)?;
    let (replay_envc, rest) = rest
        .split_first_chunk::<4>()
        .ok_or(ProtocolError::Malformed)?;
    let sharec = u32::from_le_bytes(*sharec);
    let filec = u32::from_le_bytes(*filec);
    let absentc = u32::from_le_bytes(*absentc);
    let replay_argc = u32::from_le_bytes(*replay_argc);
    let replay_envc = u32::from_le_bytes(*replay_envc);
    if replay_argc == 0 && replay_envc != 0 {
        return Err(ProtocolError::Malformed);
    }
    let strings = rest.strip_suffix(&[0]).ok_or(ProtocolError::Malformed)?;
    let mut strings = strings.split(|byte| *byte == 0).map(<[u8]>::to_vec);
    // The counts come from the other side, so nothing is reserved for them.
    let argv: Vec<Vec<u8>> = strings.by_ref().take(argc as usize).collect();
    let mut env = Vec::new();
    for variable in strings.by_ref().take(envc as usize) {
        let at = variable.iter().position(|byte| *byte == b'=');
        let at = at.ok_or(ProtocolError::Malformed)?;
        env.push((variable[..at].to_vec(), variable[at + 1..].to_vec()));
    }
    let mut shares = Vec::new();
    for _ in 0..sharec {
        let (Some(path), Some(file), Some(overlay)) =
            (strings.next(), strings.next(), strings.next())
        else {
            return Err(ProtocolError::Malformed);
        };
        let file = (!file.is_empty()).then_some(file);
        let overlay = match &overlay[..] {
            b"" => false,
            OVERLAY => true,
            _ => return Err(ProtocolError::Malformed),
        };
        // The paths from the image end with an empty string, which no path
        // is.
        let mut from_image = Vec::new();
        loop {
            match strings.next() {
                None => return Err(ProtocolError::Malformed),
                Some(path) if path.is_empty() => break,
                Some(path) => from_image.push(path),
            }
        }
        shares.push(Share {
            path,
            file,
            from_image,
            overlay,
        });
    }
    let files = read_files(&mut strings, filec)?;
    let absent_files = read_files(&mut strings, absentc)?;
    let directory = strings.next().ok_or(ProtocolError::Malformed)?;
    let authority = strings.next().ok_or(ProtocolError::Malformed)?;
    let path = |text: Option<Vec<u8>>| match text.ok_or(ProtocolError::Malformed)? {
        path if path.is_empty() => Ok(None),
        path if path.starts_with(b"/") => Ok(Some(path)),
        _ => Err(ProtocolError::Malformed),
    };
    let transcripts = path(strings.next())?;
    let servers = match path(strings.next())? {
        None => None,
        Some(config) => {
            let started = strings.next().ok_or(ProtocolError::Malformed)?;
            Some(Servers {
                config: read_text(&config)?,
                started: read_text(&started)?,
            })
        }
    };
    let session_files = match path(strings.next())? {
        None => None,
        Some(directory) => {
            let tag = strings.next().ok_or(ProtocolError::Malformed)?;
            let format = SessionFormat::from_tag(&tag)?;
            Some(SessionFiles { directory, format })
        }
    };
    let replay = if replay_argc == 0 {
        None
    } else {
        if session_files.is_some() {
            return Err(ProtocolError::Malformed);
        }
        let replay_argv: Vec<Vec<u8>> = strings.by_ref().take(replay_argc as usize).collect();
        if replay_argv.len() != replay_argc as usize {
            return Err(ProtocolError::Malformed);
        }
        let mut replay_env = Vec::new();
        for variable in strings.by_ref().take(replay_envc as usize) {
            match variable.iter().position(|byte| *byte == b'=') {
                Some(at) => {
                    let key = variable[..at].to_vec();
                    if !is_key(&key) {
                        return Err(ProtocolError::Malformed);
                    }
                    replay_env.push((key, Some(variable[at + 1..].to_vec())));
                }
                None => {
                    if !is_key(&variable) {
                        return Err(ProtocolError::Malformed);
                    }
                    replay_env.push((variable, None));
                }
            }
        }
        if replay_env.len() != replay_envc as usize {
            return Err(ProtocolError::Malformed);
        }
        let flags = strings.next().ok_or(ProtocolError::Malformed)?;
        let (resume, read_model, has_prior_sessions) = match &flags[..] {
            b"" => (false, false, false),
            b"r" => (true, false, false),
            b"m" => (false, true, false),
            b"p" => (false, false, true),
            b"rm" => (true, true, false),
            b"rp" => (true, false, true),
            b"mp" => (false, true, true),
            b"rmp" => (true, true, true),
            _ => return Err(ProtocolError::Malformed),
        };
        let auth = strings.next().ok_or(ProtocolError::Malformed)?;
        let auth_method = (!auth.is_empty()).then(|| read_name(&auth)).transpose()?;
        let resumed = strings.next().ok_or(ProtocolError::Malformed)?;
        let resumed_session = (!resumed.is_empty())
            .then(|| read_name(&resumed))
            .transpose()?;
        let mut find_resumed = Vec::new();
        loop {
            match strings.next().ok_or(ProtocolError::Malformed)? {
                argument if argument.is_empty() => break,
                argument => find_resumed.push(argument),
            }
        }
        let (is_known, is_found) = (resumed_session.is_some(), !find_resumed.is_empty());
        if (is_known || is_found) && !resume || is_known && is_found {
            return Err(ProtocolError::Malformed);
        }
        let mut preserve_files = Vec::new();
        loop {
            match strings.next() {
                None => return Err(ProtocolError::Malformed),
                Some(path) if path.is_empty() => break,
                Some(path) if path.starts_with(b"/") => preserve_files.push(path),
                Some(_) => return Err(ProtocolError::Malformed),
            }
        }
        Some(Replay {
            argv: replay_argv,
            env: replay_env,
            auth_method,
            read_model,
            resume,
            has_prior_sessions,
            resumed_session,
            find_resumed,
            preserve_files,
        })
    };
    let prompt = strings.next();
    let complete = argv.len() == argc as usize
        && env.len() == envc as usize
        && shares.len() == sharec as usize;
    if !complete || argv.is_empty() || strings.next().is_some() {
        return Err(ProtocolError::Malformed);
    }
    if env.iter().any(|(key, _)| !is_key(key)) || !shares.iter().all(Share::is_valid) {
        return Err(ProtocolError::Malformed);
    }
    Ok(Start {
        argv,
        env,
        directory,
        shares,
        files,
        absent_files,
        authority,
        transcripts,
        servers,
        session_files,
        replay,
        prompt,
        terminal,
    })
}

/// `count` files, each a guest path, which is absolute, and its contents.
fn read_files(
    strings: &mut impl Iterator<Item = Vec<u8>>,
    count: u32,
) -> Result<Vec<GuestFile>, ProtocolError> {
    let mut files = Vec::new();
    for _ in 0..count {
        let (Some(path), Some(contents)) = (strings.next(), strings.next()) else {
            return Err(ProtocolError::Malformed);
        };
        if !path.starts_with(b"/") {
            return Err(ProtocolError::Malformed);
        }
        files.push(GuestFile { path, contents });
    }
    Ok(files)
}

fn is_key(key: &[u8]) -> bool {
    !key.is_empty() && !key.contains(&b'=')
}

impl ToHost {
    /// Reads one message, or `None` if the stream ended between frames.
    pub fn read(reader: &mut impl Read) -> Result<Option<ToHost>, ProtocolError> {
        let Some(body) = read_body(reader, true)? else {
            return Ok(None);
        };
        let (tag, payload) = body.split_first().ok_or(ProtocolError::Malformed)?;
        match (*tag, payload) {
            (STDOUT, output) => Ok(Some(ToHost::Stdout(output.to_vec()))),
            (STDERR, output) => Ok(Some(ToHost::Stderr(output.to_vec()))),
            (EXITED, [status]) => Ok(Some(ToHost::Exited(*status))),
            (EXITED, _) => Err(ProtocolError::Malformed),
            (READY, release) => Ok(Some(ToHost::Ready(release.to_vec()))),
            (FAILED, reason) => Ok(Some(ToHost::Failed(reason.to_vec()))),
            (OPEN, url) => Ok(Some(ToHost::Open(url.to_vec()))),
            (COMPUTER, request) => Ok(Some(ToHost::Computer(Computer::read(request)?))),
            (ACP, message) => Ok(Some(ToHost::Acp(message.to_vec()))),
            (LEFT_OUT, []) => Ok(Some(ToHost::LeftOut)),
            (LEFT_OUT, _) => Err(ProtocolError::Malformed),
            (CALL, call) => Ok(Some(ToHost::Call(Call::read(call)?))),
            (MODEL, model) => Ok(Some(ToHost::Model(model.to_vec()))),
            (tag, _) => Err(ProtocolError::UnknownTag(tag)),
        }
    }

    pub fn write(&self, writer: &mut impl Write) -> Result<(), ProtocolError> {
        match self {
            ToHost::Stdout(output) => write_frame(writer, STDOUT, output),
            ToHost::Stderr(output) => write_frame(writer, STDERR, output),
            ToHost::Exited(status) => write_frame(writer, EXITED, &[*status]),
            ToHost::Ready(release) => write_frame(writer, READY, release),
            ToHost::Failed(reason) => write_frame(writer, FAILED, reason),
            ToHost::Open(url) => write_frame(writer, OPEN, url),
            ToHost::Computer(request) => write_frame(writer, COMPUTER, &request.payload()?),
            ToHost::Acp(message) => write_frame(writer, ACP, message),
            ToHost::LeftOut => write_frame(writer, LEFT_OUT, &[]),
            ToHost::Call(call) => write_frame(writer, CALL, &call.payload()?),
            ToHost::Model(model) => write_frame(writer, MODEL, model),
        }
    }
}

/// The length is checked before anything is allocated for the body. Only
/// an ACP message, which may come when `acp` says so, may pass
/// [`MAX_BODY`], so a longer frame is checked again once its tag arrives.
fn read_body(reader: &mut impl Read, acp: bool) -> Result<Option<Vec<u8>>, ProtocolError> {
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
    if length > if acp { most(ACP) } else { MAX_BODY } {
        return Err(ProtocolError::TooLarge(length));
    }
    let mut tag = vec![0; length.min(1)];
    reader.read_exact(&mut tag)?;
    if tag.first().is_some_and(|tag| length > most(*tag)) {
        return Err(ProtocolError::TooLarge(length));
    }
    let mut body = tag;
    body.resize(length, 0);
    reader.read_exact(&mut body[length.min(1)..])?;
    Ok(Some(body))
}

/// The most bytes that a body with this tag holds.
fn most(tag: u8) -> usize {
    match tag {
        ACP => 1 + MAX_ACP,
        _ => MAX_BODY,
    }
}

fn write_frame(writer: &mut impl Write, tag: u8, payload: &[u8]) -> Result<(), ProtocolError> {
    let length = payload.len() + 1;
    if length > most(tag) {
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
