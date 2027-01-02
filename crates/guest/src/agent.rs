//! Runs what the host asks for, and streams back what happens.
//!
//! [`serve`] waits for each program before it reads the next request. While
//! a program runs, [`linux::spawn`] reaps every child of the process, so
//! orphans don't stay zombies, and nothing else in it may wait for a child
//! meanwhile.
//!
//! A [`Start`] runs the harness as the user `agent`, whom [`add_account`]
//! adds to the guest's root first, with the environment and directory the
//! host gives it. Each share the host serves is mounted first, where the
//! host says. Its prompt is its last argument: the host's, or else the
//! one the agent was built with. Before any share is mounted, the run's
//! certificate authority joins the end of the root's [`BUNDLE`], and each of
//! [`BUNDLE_VARIABLES`] names the bundle, in place of any value `ENV` gave.
//! A root with Chromium's [`CHROMIUM`] directory gets the authority in
//! Chromium's [`POLICY`] too, because Chromium ignores the bundle.
//! Each file the host gives is written in the root then too, once `agent`
//! has its home, in place of what was there, and belongs to `agent`.
//!
//! A share can instead hold the upper layer of an overlay on its path, with
//! what the root has there below it, as [`linux::mount_overlay_share`]
//! mounts it. Those are mounted before every other share, so each other
//! share shows over them. Before them, the root gets each other share's
//! mountpoint where it can have one, so an overlay that doesn't hide it
//! shows it from below, and keeps none. One that hides it gets a mountpoint
//! of its own, and the next run that mounts the overlay removes it. `agent`
//! owns the directories made above one in its home. A share or a path from
//! the image beneath an overlay fails when the overlay has a symlink on the
//! way to it, or a file above it.
//!
//! A directory share can list paths beneath it that show the image's own
//! files, not the share's. Before it mounts any share, the guest keeps
//! what the root has at each of those paths, and skips a path the root
//! doesn't have. Once the share is mounted, it binds each one back over its
//! path, and makes an empty file or directory in the share for it to cover
//! where the share has none, with the directories above it. What the agent
//! writes there stays in the run's root.
//!
//! Once the shares are mounted, the working directory is resolved, and when
//! it resolves to another path, each file is written again, through the
//! handle it was written with, with what a [`Resolved`] gives for that path.
//! Then each file the host gives to write only when absent is written, with
//! what a [`Resolved`] gives too, where nothing is at its path, and belongs
//! to `agent`. A share's files already do. Each file written in the root
//! beneath an overlay is written the same way, because the overlay shows
//! the agent's own file in its place once the agent keeps one. Where the
//! agent keeps a regular file at its path, what a [`Resolved`] gives for
//! the working directory, and then for the path that resolves to, replaces
//! it by rename, under the lock that a [`SaveLock`] names.
//!
//! A start with a terminal runs the harness in a new one, which it gets as
//! its controlling terminal, and owns. What the terminal shows goes to the
//! host as standard output. What the host types, and the terminal's new
//! sizes, come on a connection of their own to
//! [`KEYS_PORT`](crate::protocol::KEYS_PORT), so a harness that doesn't read
//! them holds back only them. A harness with pipes has an empty input.
//! When the start says where it keeps its transcripts, what it leaves out of
//! its answer follows its output, as [`Transcripts`] says. When it says
//! where the harness keeps the run's session file, the host gets the run's
//! turns from it, as [`Follower`] says.
//! A [`ToGuest::Session`] starts the harness as a start with pipes does,
//! but with no prompt, and runs a session of it, as [`session`] says.
//! In each case, another thread is then the channel's only reader, and waits
//! for a [`ToGuest::Terminate`], which it takes as a request to send the
//! harness `SIGTERM`, or a [`ToGuest::OpenDisplay`], which it takes as a
//! request to connect to the desktop's Wayland socket, as a program would,
//! and close the connection, which starts a desktop that isn't running.
//! It keeps the last keymap that [`ToGuest::Keymap`] brings at [`KEYMAP`],
//! and the layout and the locks that [`ToGuest::Layout`] brings at [`LAYOUT`],
//! where the compositor reads them when it starts, and tells a running
//! compositor to read them again.
//! Once the harness ends, nothing more is served.
//!
//! Once the harness has started, the agent keeps one connection of its own
//! open to the host's [`EXEC_PORT`](crate::protocol::EXEC_PORT), and waits there for an [`Exec`]. When
//! one arrives, it opens the next connection, and runs the command on this
//! one, beside the harness, as `agent` with the harness's environment and
//! directory. Each command has its own connection, so one that doesn't read
//! its input, or whose output isn't read, holds back only itself. A
//! [`ToGuest::Connect`] there takes the connection in place of a command, as
//! [`relay`] says. In a boot with a desktop, it keeps one open to the host's
//! [`TOOL_PORT`] in the same way, and carries out the
//! [`ToGuest::Tool`] that arrives there, as [`mcp::answer_app`] says.
//!
//! Before the harness starts, the init binds its own program at [`OPENER`],
//! in place of what the root had there. A harness that opens a URL runs it,
//! by that name or through `BROWSER`, and it asks the host to open the URL,
//! as [`ask_to_open`] says.
//!
//! In a boot with a desktop, which the kernel command line names the
//! compositor of, the init makes the desktop's Wayland socket before the
//! harness starts, at [`DISPLAY`] in [`RUNTIME_DIRECTORY`], and names it in
//! the harness's environment, so every command beside the harness has it
//! too. It makes the socket of X11's display [`X11_DISPLAY`] in
//! [`X11_SOCKETS`] too, and names that display in the environment. It
//! starts no compositor yet. When a program first connects to either, it
//! adds the rest of the guest's memory, and starts the compositor as
//! `agent`, with the Wayland socket as its standard input, a Wayland
//! connection, which it accepts, as its standard output, and the X11
//! socket as descriptor 3, and starts nothing else. It accepts no X11
//! connection, because XWayland, which the compositor starts, takes those
//! from the socket. `agent` owns the display and input devices, so the
//! compositor can draw on and read them, and so can any other program of
//! the agent's, which can keep the compositor from the display. When the
//! compositor ends, the init binds the X11 socket again, and the next
//! connection to either starts it again. A compositor that fails takes the
//! Wayland connection and the X11 socket along, with the connections that
//! wait on it.
//! Before the harness starts, the init also serves the built-in MCP server,
//! as [`mcp`] says, and writes a random machine id at [`MACHINE_ID`], in
//! place of what the root had there, so that a program can start a D-Bus
//! session bus. A boot with no desktop has none of them, but for the
//! built-in MCP server in a boot whose kernel command line says the agent
//! may call an agent, as [`crate::root`] says, which offers only the tools
//! that call one.
//!
//! The init doesn't change user itself. std spawns a program that changes
//! user through a Unix socket, and the guest kernel has none. So the init
//! starts its own program as [`AS_AGENT`], which becomes `agent` in
//! [`exec_as_agent`] and then execs the harness, or as [`EXEC_AS_AGENT`]
//! for a command beside it, or as [`EXEC_OFFLINE`] for one with no network.

use crate::antigravity::Transcripts;
use crate::claude_trace;
use crate::held::{self, HELD_WITHIN, Held};
use crate::linux::{
    self, O_NOFOLLOW, O_NONBLOCK, bytes_waiting, program_has_ended, readable_within,
};
use crate::mcp;
use crate::protocol::{
    Driver, EXEC_PORT, Exec, GuestFile, KEYS_PORT, MAX_BODY, MAX_KEYMAP, MAX_OUTPUT, OPEN_PORT,
    PassThroughConfig, ProtocolError, Replay, Servers, SessionFiles, SessionFormat, Size, Start,
    TOOL_PORT, ToCompositor, ToGuest, ToHost,
};
use crate::replay;
use crate::session::{self, Drive, Out};
use crate::transcript::Follower;
pub use desktop::{
    ACCESSIBILITY_BUS, KEYMAP, LAYOUT, X11_DISPLAY, X11_SOCKET_FD, XWAYLAND, XWAYLAND_DIRECTORY,
};
use extensions::json::Value;
use extensions::plugin::{ANTIGRAVITY, GEMINI, ROOT};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, IsTerminal, PipeReader, PipeWriter, Read, Write};
use std::mem;
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{
    FileExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown, fchown, lchown, symlink,
};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const NOT_EXECUTABLE: u8 = 126;
const NOT_FOUND: u8 = 127;
const SIGNALED: u8 = 128;

/// The agent's home directory.
pub const HOME: &str = "/home/agent";
/// The agent's user and group id. They are fixed, so no layer chooses them,
/// and the build can give the agent what a layer puts in its home.
pub const ID: u32 = 1000;
const PASSWD: &str = "agent:x:1000:1000:agent:/home/agent:/bin/sh";
const GROUP: &str = "agent:x:1000:";
/// Where the build puts the agent's prompt.
const PROMPT: &str = "/etc/ap/prompt";
/// The bundle of certificate authorities that Debian's `ca-certificates`
/// keeps, which the run's authority joins.
pub const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
/// The directory where Debian's `chromium` keeps its settings.
pub const CHROMIUM: &str = "/etc/chromium";
/// The policy, in [`CHROMIUM`], that has Chromium trust the run's
/// authority, through its `CACertificates` policy.
pub const POLICY: &str = "/etc/chromium/policies/managed/ap-authority.json";
/// The directory whose each file Debian's `chromium` sources before it
/// starts Chromium.
const CHROMIUM_SETTINGS: &str = "/etc/chromium.d";
/// The file in [`CHROMIUM_SETTINGS`] that has a Chromium with
/// `AT_SPI_BUS_ADDRESS` in its environment, as `launch` gives it, serve
/// its pages' accessibility too, which Chromium leaves out unless asked.
pub const CHROMIUM_ACCESSIBILITY: &str = "/etc/chromium.d/ap-accessibility";
/// The variables that SPEC.md's SECRET section names, which each name
/// [`BUNDLE`], because many tools ignore the system store. Every adapter
/// keeps them, so no `ENV` or `SECRET` sets one.
pub const BUNDLE_VARIABLES: [&str; 5] = [
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
];
/// The name the init's own program runs under to start the harness.
pub const AS_AGENT: &str = "ap-as-agent";
/// The name the init's own program runs under to start a command beside the
/// harness.
pub const EXEC_AS_AGENT: &str = "ap-exec-as-agent";
/// The name the init's own program runs under to start a command beside the
/// harness that has no network.
pub const EXEC_OFFLINE: &str = "ap-exec-offline";
/// The init's own program, which exec can reach after the root moves.
const SELF: &str = "/proc/self/exe";
/// Where the init binds its own program for a harness that opens a URL. It
/// is first on the harness's `PATH`, and the host names it in `BROWSER`.
pub const OPENER: &str = "/usr/local/bin/xdg-open";

/// Where a desktop's programs find its Wayland socket, as `XDG_RUNTIME_DIR`
/// names it. It belongs to `agent`.
pub const RUNTIME_DIRECTORY: &str = "/run/user/1000";
/// The name of the desktop's Wayland socket in [`RUNTIME_DIRECTORY`], as
/// `WAYLAND_DISPLAY` gives it.
pub const DISPLAY: &str = "wayland-0";
/// Where D-Bus, and any other program, reads the machine's id. Each boot
/// with a desktop writes its own.
const MACHINE_ID: &str = "/etc/machine-id";
/// Where the kernel gives a new random version 4 UUID on each read.
const RANDOM_UUID: &str = "/proc/sys/kernel/random/uuid";
/// Where X11's display sockets are. Anyone may add a socket there, and only
/// its owner may remove it, as on any system with X11.
const X11_SOCKETS: &str = "/tmp/.X11-unix";
/// The display device that the compositor draws on.
const DISPLAY_DEVICE: &str = "/dev/dri/card0";
/// Where the keyboard and the pointer that the compositor reads are.
const INPUT_DEVICES: &str = "/dev/input";
/// Whether a compositor runs, or is starting, so that it reads
/// [`KEYMAP`] and [`LAYOUT`] again when they change.
static COMPOSITOR_RUNS: AtomicBool = AtomicBool::new(false);

/// Output waiting to be sent. The bound stops a program from filling the
/// guest's memory faster than the host reads.
const QUEUE: usize = 4;
/// How long a terminal, or a relay's connection, must stay quiet, once its
/// program has ended, before what it holds is taken as complete, in
/// milliseconds.
const QUIET: i32 = 50;
/// The most a terminal is read once its program has ended, so a background
/// job that keeps writing can't hold back the status. It counts bytes, not
/// time, so a host that reads slowly loses nothing.
const LAST_OUTPUT: usize = 1 << 20;
/// How long the agent waits to offer the host a connection again, after one
/// couldn't open, or ended before the host asked for anything. The host
/// refuses one while it holds as many as it can, and a command beside the
/// harness that ends frees one.
const OFFER_RETRY: Duration = Duration::from_millis(100);
/// How long the harness's status waits, once the harness has ended, for the
/// host to take what each relay has left. A host that doesn't, because your
/// client doesn't read, or a server that doesn't go quiet, holds the status
/// no longer. After a stop, it counts from the stop, so a harness that ends
/// within the host's grace for a stop still gets its status to the host in
/// time.
const RELAY_WAIT: Duration = Duration::from_secs(5);

/// What is left to read once a program has ended.
#[derive(Clone, Copy)]
enum Left {
    /// A pipe counts what it holds.
    Counted,
    /// A terminal holds more than it counts, and a connection's server can
    /// still be sending, so each is read until it goes quiet, for at most
    /// this many bytes, which can be [`usize::MAX`] where something else
    /// bounds it.
    UntilQuiet(usize),
}

/// A channel whose reading can move to another thread, which a harness in a
/// terminal needs.
pub trait Split: Read + Write {
    /// A reader of everything the host sends from now on. Nothing else
    /// reads the channel afterwards.
    fn split_reader(&mut self) -> io::Result<Box<dyn Read + Send>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl Split for File {
    fn split_reader(&mut self) -> io::Result<Box<dyn Read + Send>> {
        Ok(Box::new(self.try_clone()?))
    }
}

/// Opens a new connection to this port on the host.
pub type Connect = fn(u32) -> io::Result<File>;

/// What a file the host gave holds instead, when it holds these contents and
/// the working directory is at this path, or `None` when it holds the same.
/// The contents are the host's, or those of the file the agent keeps in
/// place of it.
pub type Resolved = fn(&GuestFile, &[u8], &[u8]) -> Option<Vec<u8>>;

/// The guest path of the directory that the harness makes as its lock while
/// it saves this file, or `None` when no other run can save the file.
pub type SaveLock = fn(&GuestFile) -> Option<&'static str>;

/// Serves requests until the host hangs up, or until a harness has ended.
/// With `connect`, a harness that starts can have commands run beside it,
/// and a harness in a terminal can take keys. Without it, a harness in a
/// terminal fails to start. `resolved` gives what the host's files hold
/// when the working directory resolves to another path, and `save_lock` the
/// lock for a file that the agent keeps.
///
/// A refused frame ends the service. The caller powers off, and a program
/// still running goes with the machine.
pub fn serve(
    channel: &mut impl Split,
    connect: Option<Connect>,
    resolved: Resolved,
    save_lock: SaveLock,
) -> Result<(), ProtocolError> {
    while let Some(request) = ToGuest::read(channel)? {
        let (mut start, driver) = match request {
            ToGuest::Run { argv } => {
                let (program, args) = argv.split_first().ok_or(ProtocolError::Malformed)?;
                let mut command = Command::new(OsStr::from_bytes(program));
                command.args(args.iter().map(|arg| OsStr::from_bytes(arg)));
                run(
                    command,
                    channel,
                    FromHost::Nothing,
                    exec_refused,
                    None,
                    Kept::default(),
                )?;
                continue;
            }
            ToGuest::Start(start) => (start, None),
            ToGuest::Session(start, driver) => (start, Some(driver)),
            // A command beside the harness, or a tool for an app, comes on
            // its own connection, and only a program that runs takes the
            // rest. The answer to a computer-use request, or to a call, comes
            // on the request's own connection, and the time before the init
            // is ready.
            ToGuest::Exec(_)
            | ToGuest::Connect(_)
            | ToGuest::Tool(_)
            | ToGuest::Input(_)
            | ToGuest::EndOfInput
            | ToGuest::Resize(_)
            | ToGuest::Terminate
            | ToGuest::OpenDisplay
            | ToGuest::Keymap(_)
            | ToGuest::Layout { .. }
            | ToGuest::Png(_)
            | ToGuest::Done
            | ToGuest::Unsettled
            | ToGuest::NoKey
            | ToGuest::Refused(_)
            | ToGuest::Agent(_)
            | ToGuest::Text(_)
            | ToGuest::Turn { .. }
            | ToGuest::Time(_)
            | ToGuest::Acp(_) => {
                return Err(ProtocolError::Malformed);
            }
        };
        let started = trusted(&mut start)
            .and_then(|()| desktop(&mut start.env))
            .and_then(|desktop| {
                let relays = Relays::new(RELAY_WAIT)
                    .map_err(|error| format!("can't relay connections: {error}"))?;
                let context = Arc::new(Context {
                    env: start.env.clone(),
                    directory: start.directory.clone(),
                    relays,
                });
                let calls = linux::calls()
                    .map_err(|error| format!("can't read the kernel command line: {error}"))?;
                let offered = mcp::Offered {
                    computer: desktop,
                    agents: calls,
                };
                if desktop || calls {
                    serve_mcp(offered, Arc::clone(&context))?;
                }
                if desktop && connect.is_some() {
                    offer(TOOL_PORT, Arc::clone(&context), linux::connect_reserved);
                }
                let command = harness(&start, driver.is_some(), resolved, save_lock)?;
                Ok((command, context))
            });
        // Before anything of the agent's starts, and once what it writes in is mounted.
        // The run goes on without a transcript of its turns.
        let follower = (start.session_files.as_ref())
            .filter(|_| started.is_ok())
            .and_then(|files| session_follower(files, &start.directory, &start.argv));
        // Start listening for `ap stop` before any pre-run replay snapshot so
        // `ap stop` ends a stalled snapshot promptly as well as the harness
        // and post-exit replay.
        let mut stop_target = None;
        let replay = match (&started, start.replay.clone()) {
            (Ok((_, context)), Some(config)) => {
                let target = Arc::new(Mutex::new(StopTarget::default()));
                feed(
                    channel.split_reader()?,
                    Input::Empty,
                    Arc::clone(&target),
                    Some(context.relays.stops()),
                );
                stop_target = Some(target);
                prepare_replay(config, Arc::clone(context))
            }
            _ => None,
        };
        if let (Ok((_, context)), Some(connect)) = (&started, connect) {
            offer(EXEC_PORT, Arc::clone(context), connect);
        }
        // The protocol gives a session no terminal.
        match (started, start.terminal, driver) {
            (Ok((command, context)), _, Some(driver)) => {
                let relays = Some(&context.relays);
                let projects = held::projects(&start.directory, &start.argv);
                return session(
                    command,
                    &start.directory,
                    &projects,
                    driver,
                    channel,
                    relays,
                );
            }
            (Ok((command, context)), None, None) => {
                let from_host = match stop_target {
                    Some(target) => FromHost::Watched(target),
                    None => FromHost::Stop(channel.split_reader()?),
                };
                let relays = Some(&context.relays);
                let transcripts = (start.transcripts.as_deref())
                    .map(|path| Transcripts::before_run(Path::new(OsStr::from_bytes(path))));
                let kept = Kept {
                    held: (start.servers.clone().zip(transcripts.clone())).map(
                        |(servers, transcripts)| Held {
                            servers,
                            directories: held::projects(&start.directory, &start.argv),
                            transcripts,
                        },
                    ),
                    transcripts,
                    follower,
                    replay,
                };
                return run(command, channel, from_host, harness_refused, relays, kept);
            }
            (Ok((command, context)), Some(size), None) => {
                let keys = connect
                    .ok_or_else(|| io::Error::from(io::ErrorKind::Unsupported))
                    .and_then(|connect| connect(KEYS_PORT));
                let keys = match keys {
                    Ok(keys) => keys,
                    Err(error) => {
                        let reason = format!("can't take the terminal's keys: {error}");
                        return ToHost::Failed(reason.into_bytes()).write(channel);
                    }
                };
                let stops = match stop_target {
                    Some(target) => TerminalStops::Watched(target),
                    None => TerminalStops::Reader(channel.split_reader()?),
                };
                return run_in_terminal(
                    command,
                    size,
                    channel,
                    keys,
                    stops,
                    harness_refused,
                    Some(&context.relays),
                    follower,
                    replay,
                );
            }
            (Err(reason), ..) => ToHost::Failed(reason.into_bytes()).write(channel)?,
        }
    }
    Ok(())
}

/// Runs a session of the harness that `command` starts, with `directory` as
/// its working directory, and `projects`, from [`held::projects`], as its
/// workspace, which `driver` talks with, as [`crate::session`] says. The ACP
/// messages that the host sends on `channel` go to the driver, and so does the
/// harness's standard output. What the harness writes to standard error goes to
/// the host as it is. The end of the host's input, or its hanging up, ends the
/// harness's input. Once the harness has ended, and the host has taken what
/// each of `relays` has left, as [`Relays`] says, the host gets the harness's
/// status, or why its session couldn't open.
pub fn session(
    command: Command,
    directory: &[u8],
    projects: &[PathBuf],
    driver: Driver,
    channel: &mut impl Split,
    relays: Option<&Relays>,
) -> Result<(), ProtocolError> {
    let from_host = channel.split_reader()?;
    // Before the harness starts, because it starts the servers as it does.
    let added = match &driver {
        Driver::PassThrough(PassThroughConfig {
            servers: Some(servers),
            ..
        }) => add_project_servers(servers, projects)
            .inspect_err(|error| eprintln!("ap: can't add the project's MCP servers: {error}"))
            .ok()
            .flatten(),
        _ => None,
    };
    let cwd = String::from_utf8_lossy(directory).into_owned();
    let from_host = FromHost::Session(from_host, Box::new(driver), cwd, added);
    let kept = Kept::default();
    run(command, channel, from_host, harness_refused, relays, kept)
}

/// What a command beside the harness shares with it.
struct Context {
    env: Vec<(Vec<u8>, Vec<u8>)>,
    directory: Vec<u8>,
    relays: Relays,
}

/// The connections that [`relay`] passes on beside the harness. When the
/// harness ends, each sends what is left on its connection, and the
/// harness's status waits for the host to take it, for at most `wait`,
/// counted from a stop if one came first.
pub struct Relays {
    /// Closes when the harness ends.
    ended: PipeReader,
    /// The other end of `ended`, and what each relay holds a copy of until
    /// the host has taken everything it sent. The harness's end lets go of
    /// both.
    running: Mutex<Option<(PipeWriter, Sender<()>)>>,
    /// Ends once each copy is let go.
    finished: Mutex<Receiver<()>>,
    /// When the host first asked the harness to stop.
    stopped: Arc<OnceLock<Instant>>,
    wait: Duration,
}

impl Relays {
    fn new(wait: Duration) -> io::Result<Relays> {
        let (ended, ending) = io::pipe()?;
        let (running, finished) = mpsc::channel();
        Ok(Relays {
            ended,
            running: Mutex::new(Some((ending, running))),
            finished: Mutex::new(finished),
            stopped: Arc::default(),
            wait,
        })
    }

    /// Where [`feed`] records a stop.
    fn stops(&self) -> Arc<OnceLock<Instant>> {
        Arc::clone(&self.stopped)
    }

    /// Whether the host asked the harness to stop with [`ToGuest::Terminate`].
    fn was_stopped(&self) -> bool {
        self.stopped.get().is_some()
    }

    fn running(&self) -> MutexGuard<'_, Option<(PipeWriter, Sender<()>)>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What a relay holds until the host has taken everything it sent, so
    /// the harness's status waits for it, or `None` once the harness has
    /// ended.
    fn start(&self) -> Option<Sender<()>> {
        self.running().as_ref().map(|(_, running)| running.clone())
    }

    /// Tells each relay that the harness has ended, and waits for the host
    /// to take what each has left, for at most `wait`, counted from a stop
    /// if one came first.
    fn end(&self) {
        drop(self.running().take());
        let since_stop = self.stopped.get().map_or(Duration::ZERO, Instant::elapsed);
        let finished = self.finished.lock().unwrap_or_else(PoisonError::into_inner);
        // Nothing is sent: it ends once each relay has let go of its copy.
        let _ = finished.recv_timeout(self.wait.saturating_sub(since_stop));
    }
}

/// Opens a connection to `port` on the host, and does what it asks for
/// there, after opening the next one: on [`EXEC_PORT`], it runs a command, or
/// relays a connection, and on [`TOOL_PORT`], it carries out a tool for an
/// app. One that can't open, or that ends before the host asks for anything,
/// is offered again [`OFFER_RETRY`] later.
fn offer(port: u32, context: Arc<Context>, connect: Connect) {
    thread::spawn(move || {
        let (mut channel, request) = loop {
            if let Ok(mut channel) = connect(port)
                && let Ok(Some(
                    request @ (ToGuest::Exec(_) | ToGuest::Connect(_) | ToGuest::Tool(_)),
                )) = ToGuest::read(&mut channel)
            {
                break (channel, request);
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "nothing tells the guest when the host can take a connection again"
            )]
            thread::sleep(OFFER_RETRY);
        };
        offer(port, Arc::clone(&context), connect);
        // A host that hung up has nobody left to tell.
        let _ = match request {
            ToGuest::Exec(exec) => run_exec(&exec, &context, &mut channel),
            ToGuest::Connect(port) => relay(port, &mut channel, &context.relays),
            ToGuest::Tool(tool) => {
                mcp::answer_app(&tool, &mut channel, &|command| launch(command, &context))
            }
            _ => Ok(()),
        };
    });
}

/// Connects to `port` on the guest's loopback, over IPv4 and then IPv6, and
/// relays bytes between that connection and the host's on `channel`,
/// without reading them. [`ToGuest::Input`] goes to the connection, and
/// [`ToGuest::EndOfInput`] ends what is sent there. What the connection
/// sends goes to the host as [`ToHost::Stdout`], and its end as
/// [`ToHost::Exited`] with 0. When the host hangs up, the connection ends
/// both ways. A connection that can't be made is [`ToHost::Failed`].
///
/// When the harness ends, what is left on the connection is sent, read until
/// it goes quiet as a terminal is, and then its end. The host hangs up once
/// it has taken that, and the harness's status waits for it, as [`Relays`]
/// says.
fn relay(port: u16, channel: &mut impl Split, relays: &Relays) -> Result<(), ProtocolError> {
    let running = relays.start();
    let loopback = [
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
    ];
    let connection = match TcpStream::connect(&loopback[..]) {
        Ok(connection) => connection,
        Err(error) => {
            let reason = format!("can't connect to port {port}: {error}");
            return ToHost::Failed(reason.into_bytes()).write(channel);
        }
    };
    let mut from_host = channel.split_reader()?;
    let mut to_guest = Some(connection.try_clone()?);
    let ending = connection.try_clone()?;
    let ended = relays.ended.try_clone()?;
    thread::spawn(move || {
        let _running = running;
        while let Ok(Some(message)) = ToGuest::read(&mut from_host) {
            match message {
                // A connection that no longer reads drops the rest, so the
                // host is never held back.
                ToGuest::Input(bytes) => {
                    if let Some(open) = &mut to_guest
                        && open.write_all(&bytes).is_err()
                    {
                        to_guest = None;
                    }
                }
                ToGuest::EndOfInput => {
                    if let Some(open) = to_guest.take() {
                        let _ = open.shutdown(Shutdown::Write);
                    }
                }
                _ => break,
            }
        }
        let _ = ending.shutdown(Shutdown::Both);
    });
    let (updates, received) = sync_channel(QUEUE);
    // No count cuts an answer short. The harness's status waits for this
    // for `RELAY_WAIT` at most, and the guest powers off after it.
    let left = Left::UntilQuiet(usize::MAX);
    forward(connection, ToHost::Stdout, left, updates, ended);
    drain(&received, |output| output.write(channel))?;
    ToHost::Exited(0).write(channel)
}

/// Runs `exec` as `agent`, with `context`'s environment and directory, and
/// streams back what it does.
fn run_exec(exec: &Exec, context: &Context, channel: &mut File) -> Result<(), ProtocolError> {
    let argv = exec.argv.iter().map(|arg| OsStr::from_bytes(arg));
    let command = beside_harness(argv, context);
    match exec.terminal {
        None => {
            let input = channel.try_clone()?;
            run(
                command,
                channel,
                FromHost::Input(input),
                exec_refused,
                None,
                Kept::default(),
            )
        }
        Some(size) => {
            let keys = channel.try_clone()?;
            run_in_terminal(
                command,
                size,
                channel,
                keys,
                TerminalStops::None,
                exec_refused,
                None,
                None,
                None,
            )
        }
    }
}

/// What runs `argv` as `agent`, with `context`'s environment and
/// directory, as a command beside the harness.
fn beside_harness(argv: impl IntoIterator<Item = impl AsRef<OsStr>>, context: &Context) -> Command {
    let mut command = Command::new(SELF);
    command
        .arg0(EXEC_AS_AGENT)
        .args(argv)
        .env_clear()
        .envs(
            (context.env.iter())
                .map(|(key, value)| (OsStr::from_bytes(key), OsStr::from_bytes(value))),
        )
        .current_dir(OsStr::from_bytes(&context.directory));
    command
}

fn exec_refused(error: &io::Error) -> ToHost {
    ToHost::Exited(status_of_failure(error))
}

fn harness_refused(error: &io::Error) -> ToHost {
    ToHost::Failed(format!("can't start the harness: {error}").into_bytes())
}

/// Adds the run's authority, if `start` has one, to the guest's bundle and
/// Chromium's policy, as [`trust`] says, and names the bundle in the
/// harness's environment. It runs before any share
/// is mounted, so the bundle can only be in the run's own root.
fn trusted(start: &mut Start) -> Result<(), String> {
    if start.authority.is_empty() {
        return Ok(());
    }
    trust(Path::new("/"), &start.authority)
        .map_err(|error| format!("can't add the run's certificate authority: {error}"))?;
    name_bundle(&mut start.env);
    Ok(())
}

/// Adds `authority`, a certificate in PEM, to the end of [`BUNDLE`] in the
/// root at `root`, and makes the bundle if it has none. When the root has
/// [`CHROMIUM`], it also writes [`POLICY`] there, with the authority as
/// Chromium's only `CACertificates`, in place of what it held. A bundle or a
/// policy that is a symlink is refused.
pub fn trust(root: &Path, authority: &[u8]) -> io::Result<()> {
    let bundle = open_in(root, BUNDLE, File::options().read(true).append(true))?;
    let len = bundle.metadata()?.len();
    let mut last = *b"\n";
    if len > 0 {
        bundle.read_exact_at(&mut last, len - 1)?;
    }
    let newline: &[u8] = if last[0] == b'\n' { b"" } else { b"\n" };
    (&bundle).write_all(&[newline, authority].concat())?;
    if !root.join(CHROMIUM.trim_start_matches('/')).is_dir() {
        return Ok(());
    }
    // The policy takes the certificate's DER in base64, which is the PEM's
    // lines between its first and last. The authority is one certificate,
    // which the host made, so its base64 needs no escape in JSON.
    let der: Vec<u8> = (authority.split(|byte| *byte == b'\n'))
        .filter(|line| !line.starts_with(b"-----"))
        .flat_map(|line| line.trim_ascii())
        .copied()
        .collect();
    let policy = [&br#"{"CACertificates":[""#[..], &der, b"\"]}\n"].concat();
    open_in(root, POLICY, File::options().write(true).truncate(true))?.write_all(&policy)
}

/// Opens `path` in the root at `root` as `options` say, and makes it, and
/// the directories above it, if it has none. A new file has mode 644, and a
/// path that is a symlink is refused.
fn open_in(
    root: &Path,
    path: impl AsRef<OsStr>,
    options: &mut fs::OpenOptions,
) -> io::Result<File> {
    let path = path.as_ref().as_bytes();
    let slashes = path.iter().take_while(|byte| **byte == b'/').count();
    let path = root.join(OsStr::from_bytes(&path[slashes..]));
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    options
        .create(true)
        .mode(0o644)
        .custom_flags(O_NOFOLLOW)
        .open(&path)
}

/// Writes `file` in the root at `root`, in place of what its path held, and
/// returns it open, as [`open_in`] opens it.
pub fn place(root: &Path, file: &GuestFile) -> io::Result<File> {
    let path = OsStr::from_bytes(&file.path);
    let mut written = open_in(root, path, File::options().write(true).truncate(true))?;
    written.write_all(&file.contents)?;
    Ok(written)
}

/// Replaces what `file` holds with `contents`.
fn rewrite(file: &File, contents: &[u8]) -> io::Result<()> {
    file.set_len(0)?;
    file.write_all_at(contents, 0)
}

/// Writes `contents` at `path`, with `mode`, and gives it to `agent` when
/// owned by root. It is written whole beside `path` first, and renamed there,
/// so another run that shares the directory never finds it part written. With
/// `over`, it replaces what is at `path`. Without, it is placed only if
/// nothing is there, not even a symlink. Returns whether it was placed.
pub(crate) fn place_by_rename(
    path: &Path,
    contents: &[u8],
    mode: u32,
    over: bool,
) -> io::Result<bool> {
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let unique = fs::read_to_string(RANDOM_UUID)?;
    let mut beside = OsString::from(".");
    beside.push(name);
    beside.push(format!(".{}", unique.trim()));
    let beside = path.with_file_name(beside);
    let mut written = File::options()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&beside)?;
    let placed = written.write_all(contents).and_then(|()| {
        written.set_permissions(fs::Permissions::from_mode(mode))?;
        if written.metadata()?.uid() == 0 {
            fchown(&written, Some(ID), Some(ID))?;
        }
        match over {
            true => fs::rename(&beside, path),
            false => linux::rename_unless_there(&beside, path),
        }
    });
    match placed {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            fs::remove_file(&beside).map(|()| false)
        }
        Err(error) => {
            let _ = fs::remove_file(&beside);
            Err(error)
        }
        Ok(()) => Ok(true),
    }
}

/// Adds to the file the agent keeps at `path`, in place of `file`, what
/// `resolved` gives for each of `directories` in turn. The file is replaced
/// by rename, as Claude Code replaces it, and keeps its mode. A path that
/// isn't a regular file stays as it is, even a symlink to one. Returns
/// whether anything was at `path`.
///
/// With `lock`, another run can save the file at any time, so a file that
/// needs an addition is read again under the lock at that path. It stays as
/// it is when the lock isn't free within that time.
fn add_to_kept(
    path: &Path,
    file: &GuestFile,
    directories: &[&[u8]],
    resolved: Resolved,
    lock: Option<(&str, Duration)>,
) -> io::Result<bool> {
    let mut held = None;
    loop {
        let kept = match open_unfollowed(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) if error.raw_os_error() == Some(linux::ELOOP) => return Ok(true),
            kept => kept?,
        };
        let metadata = kept.metadata()?;
        if !metadata.is_file() {
            return Ok(true);
        }
        let mut contents = Vec::new();
        (&kept).read_to_end(&mut contents)?;
        let mut changed = false;
        for directory in directories {
            if let Some(added) = resolved(file, &contents, directory) {
                contents = added;
                changed = true;
            }
        }
        if !changed {
            return Ok(true);
        }
        let Some((lock, within)) = lock.filter(|_| held.is_none()) else {
            place_by_rename(path, &contents, metadata.mode() & 0o777, true)?;
            return Ok(true);
        };
        held = LockDirectory::take(Path::new(lock), within)?;
        if held.is_none() {
            return Ok(true);
        }
    }
}

/// How long a [`LockDirectory`] goes without a new time of change before it
/// counts as one that a killed run left. Claude Code 2.1.323 waits as long,
/// and gives a lock it holds a new time every 5 seconds.
const LOCK_LEFT_AFTER: Duration = Duration::from_secs(10);

/// How long a run that starts waits for a [`LockDirectory`]. It is well past
/// [`LOCK_LEFT_AFTER`], so only a lock that another run goes on holding, or
/// one with a time to come, outlasts it.
const LOCK_FREE_WITHIN: Duration = Duration::from_secs(30);

/// Whether a [`LockDirectory`] whose time of change is `changed` is, at
/// `now`, one that a killed run left. One with a time to come isn't.
fn lock_is_left(changed: SystemTime, now: SystemTime) -> bool {
    (now.duration_since(changed)).is_ok_and(|age| age > LOCK_LEFT_AFTER)
}

/// How often [`LockDirectory::take`] tries again.
const LOCK_EVERY: Duration = Duration::from_millis(10);

/// A lock that a harness's processes take by making a directory, as Claude
/// Code does. It is removed when this is dropped.
struct LockDirectory<'a>(&'a Path);

impl LockDirectory<'_> {
    /// Makes the lock at `path`, once no other process holds it, or returns
    /// `None` once `within` has passed. It is held for a moment, so nothing
    /// gives it a new time.
    fn take(path: &Path, within: Duration) -> io::Result<Option<LockDirectory<'_>>> {
        let until = Instant::now() + within;
        loop {
            match fs::create_dir(path) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                made => return made.map(|()| Some(LockDirectory(path))),
            }
            let changed = fs::symlink_metadata(path).and_then(|lock| lock.modified());
            if changed.is_ok_and(|changed| lock_is_left(changed, SystemTime::now())) {
                let _ = fs::remove_dir(path);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "another guest can hold the lock, and a share passes on no watch, so only another try says that it is free"
            )]
            thread::sleep(left.min(LOCK_EVERY));
        }
    }
}

impl Drop for LockDirectory<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir(self.0);
    }
}

/// Opens `path` to read, without following a symlink at its end, so an
/// open of one fails with `ELOOP`, and without waiting on a FIFO.
pub(crate) fn open_unfollowed(path: &Path) -> io::Result<File> {
    (File::options().read(true))
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
}

/// What the root has at each of `paths` beneath `directory`, with the path
/// it is shown at again. A path it doesn't have is skipped.
fn keep_from_image(directory: &Path, paths: &[Vec<u8>]) -> Result<Vec<(PathBuf, File)>, String> {
    let mut kept = Vec::new();
    for name in paths {
        let path = directory.join(OsStr::from_bytes(name));
        match linux::open_path(&path, true) {
            Ok(image) => kept.push((path, image)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "can't keep the image's {}: {error}",
                    path.display()
                ));
            }
        }
    }
    Ok(kept)
}

/// Fails unless each name from an overlay in `overlays` down to `path`, as
/// far as there is one, is neither a symlink nor, above `path`, a file. An
/// overlay keeps what an earlier run left in it, and the guest mounts and
/// binds as root, so a symlink there would take a mount anywhere. No
/// process of the agent's runs yet, so nothing changes between the check
/// and the mount.
fn plain_beneath(path: &Path, overlays: &[&Path]) -> io::Result<()> {
    for overlay in overlays {
        let Ok(beneath) = path.strip_prefix(overlay) else {
            continue;
        };
        let mut at = overlay.to_path_buf();
        let mut names = beneath.components().peekable();
        while let Some(name) = names.next() {
            at.push(name);
            let kind = match fs::symlink_metadata(&at) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                kind => kind?.file_type(),
            };
            if kind.is_symlink() || (names.peek().is_some() && !kind.is_dir()) {
                let what = if kind.is_symlink() {
                    "a symlink"
                } else {
                    "a file"
                };
                return Err(io::Error::other(format!(
                    "the agent's {} has {what} at {}",
                    overlay.display(),
                    at.display()
                )));
            }
        }
    }
    Ok(())
}

/// Makes what a share mounts on at `target`, with the directories above it,
/// where nothing is there: a directory, or an empty file for a `file` share.
/// It gives `agent` each directory it makes above it in the home, so the
/// harness can keep its state beside the share. With an overlay on the home,
/// it first names what it makes there in `made`, which is the overlay's
/// [`share::MADE`], for [`remove_made`].
///
/// [`share::MADE`]: crate::share::MADE
fn make_mountpoint(target: &Path, file: bool, made: Option<&File>) -> io::Result<()> {
    let home = Path::new(HOME);
    let missing: Vec<&Path> = (target.ancestors())
        .take_while(|path| path.starts_with(home) && *path != home && !path.exists())
        .collect();
    if let Some(mut made) = made.filter(|_| !missing.is_empty()) {
        let names = missing.iter().map(|path| path.as_os_str().as_bytes());
        let names: Vec<u8> = names.flat_map(|name| [name, b"\0"].concat()).collect();
        made.write_all(&names)?;
    }
    if let Some(directory) = if file { target.parent() } else { Some(target) } {
        fs::create_dir_all(directory)?;
    }
    if file && !target.exists() {
        File::create(target)?;
    }
    for above in missing.iter().skip(1) {
        match lchown(above, Some(ID), Some(ID)) {
            // A symlink on the way led into another share, which keeps the
            // owner of what it holds.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
            given => given?,
        }
    }
    Ok(())
}

/// Removes from the overlay at `overlay` what an earlier run's
/// [`make_mountpoint`] named in `made`, and then those names. It leaves what
/// the agent has put something in, or something else in place of. The overlay
/// itself removes each, so what it hides of the root stays hidden.
fn remove_made(overlay: &Path, mut made: &File) -> io::Result<()> {
    let mut names = Vec::new();
    made.read_to_end(&mut names)?;
    let mut paths: Vec<&Path> = (names.split(|byte| *byte == 0))
        .filter(|name| !name.is_empty())
        .map(|name| Path::new(OsStr::from_bytes(name)))
        .filter(|path| plain_beneath(path, &[overlay]).is_ok())
        .collect();
    // What is in a directory goes before it.
    paths.sort();
    for path in paths.into_iter().rev() {
        let removed = fs::symlink_metadata(path).and_then(|there| match there.is_dir() {
            true => fs::remove_dir(path),
            false if there.is_file() && there.len() == 0 => fs::remove_file(path),
            false => Ok(()),
        });
        match removed {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                ) => {}
            removed => removed?,
        }
    }
    if !names.is_empty() {
        made.set_len(0)?;
    }
    Ok(())
}

/// Binds `image` over `target`, which it makes, empty, if nothing is there,
/// with the directories above it. A symlink there is refused, because a
/// bind would follow it.
fn show_from_image(image: &File, target: &Path) -> io::Result<()> {
    // The handle holds what is checked, so nothing can swap a symlink in.
    let open = || linux::open_path(target, false);
    let handle = match open() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let made = match image.metadata()?.is_dir() {
                true => fs::create_dir(target),
                false => File::create_new(target).map(drop),
            };
            match made {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                made => made?,
            }
            open()?
        }
        opened => opened?,
    };
    if handle.metadata()?.is_symlink() {
        return Err(io::Error::other("the share has a symlink there"));
    }
    linux::bind(image, &handle)
}

/// Sets each of [`BUNDLE_VARIABLES`] in `env` to [`BUNDLE`], in place of
/// any value it had.
pub fn name_bundle(env: &mut Vec<(Vec<u8>, Vec<u8>)>) {
    set(env, &BUNDLE_VARIABLES.map(|name| (name, BUNDLE)));
}

/// Sets each name in `variables` in `env` to its value, in place of any
/// value it had.
fn set(env: &mut Vec<(Vec<u8>, Vec<u8>)>, variables: &[(&str, &str)]) {
    env.retain(|(key, _)| !variables.iter().any(|(name, _)| key == name.as_bytes()));
    for (name, value) in variables {
        env.push((name.as_bytes().to_vec(), value.as_bytes().to_vec()));
    }
}

/// In a boot with a desktop, writes its machine id, makes its Wayland
/// socket, names it in `env`, and starts the compositor on the socket's
/// first connection, as the module says. Returns whether the boot has a
/// desktop. A boot with no desktop changes nothing.
fn desktop(env: &mut Vec<(Vec<u8>, Vec<u8>)>) -> Result<bool, String> {
    let compositor = linux::compositor()
        .map_err(|error| format!("can't read the kernel command line: {error}"))?;
    let Some(compositor) = compositor else {
        return Ok(false);
    };
    machine_id().map_err(|error| format!("can't write the machine id: {error}"))?;
    accessible_chromium(Path::new("/"))
        .map_err(|error| format!("can't write {CHROMIUM_ACCESSIBILITY}: {error}"))?;
    let socket =
        display_socket().map_err(|error| format!("can't make the desktop's socket: {error}"))?;
    let x11 = x11_socket().map_err(|error| format!("can't make X11's socket: {error}"))?;
    xwayland_link(&compositor)
        .map_err(|error| format!("can't link {XWAYLAND_DIRECTORY}/Xwayland: {error}"))?;
    name_display(env);
    thread::spawn(move || start_on_connection(&socket, Some(x11), &compositor));
    Ok(true)
}

/// Writes [`MACHINE_ID`] in the guest's root, in place of what it held, as
/// systemd writes a random one: a version 4 UUID's 32 lowercase hex digits,
/// and a newline. A path that is a symlink is refused.
fn machine_id() -> io::Result<()> {
    let uuid = fs::read_to_string(RANDOM_UUID)?;
    let id: String = uuid.trim().split('-').collect();
    open_in(
        Path::new("/"),
        MACHINE_ID,
        File::options().write(true).truncate(true),
    )?
    .write_all(format!("{id}\n").as_bytes())
}

/// Writes [`CHROMIUM_ACCESSIBILITY`] in the root at `root`, in place of
/// what it held, when the root has [`CHROMIUM_SETTINGS`]. A path that is a
/// symlink is refused.
pub fn accessible_chromium(root: &Path) -> io::Result<()> {
    if !root
        .join(CHROMIUM_SETTINGS.trim_start_matches('/'))
        .is_dir()
    {
        return Ok(());
    }
    // An `if`, because a sourced file that ends with a failed test fails
    // the script that sources it under `set -e`.
    let script = concat!(
        "if [ -n \"$AT_SPI_BUS_ADDRESS\" ]; then\n",
        "  export CHROMIUM_FLAGS=\"$CHROMIUM_FLAGS --force-renderer-accessibility\"\n",
        "fi\n",
    );
    open_in(
        root,
        CHROMIUM_ACCESSIBILITY,
        File::options().write(true).truncate(true),
    )?
    .write_all(script.as_bytes())
}

/// Serves the built-in MCP server, as [`mcp`] says, with the tools
/// `offered`, which launches each program as `context` says, as a command
/// beside the harness.
fn serve_mcp(offered: mcp::Offered, context: Arc<Context>) -> Result<(), String> {
    mcp::start(offered, move |tool, client| {
        mcp::carry_out(tool, client, &|command| launch(command, &context))
    })
    .map_err(|error| format!("can't serve the built-in MCP server: {error}"))
}

/// Starts `command` as `agent`, as a command beside the harness runs, with
/// `context`'s environment and directory, but in a process group of its
/// own, with an empty input, and with its output going nowhere. Its
/// environment names the compositor's accessibility bus too, as
/// `AT_SPI_BUS_ADDRESS`, and has `ACCESSIBILITY_ENABLED`, which Chromium
/// reads, so the compositor can read its windows' UI trees. Returns the
/// group's ID, which is the program's process ID, and where
/// [`linux::spawn`]'s reaper sends its status once it ends.
fn launch(
    command: &[String],
    context: &Context,
) -> io::Result<(u32, Receiver<io::Result<ExitStatus>>)> {
    let bus = format!("unix:path={RUNTIME_DIRECTORY}/{ACCESSIBILITY_BUS}");
    let (child, status) = linux::spawn(
        beside_harness(command, context)
            .env("AT_SPI_BUS_ADDRESS", bus)
            .env("ACCESSIBILITY_ENABLED", "1")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )?;
    Ok((child.id(), status))
}

/// Makes [`RUNTIME_DIRECTORY`] and the socket in it, and gives both, the
/// display device, and the input devices to `agent`. Makes
/// [`X11_SOCKETS`] too.
fn display_socket() -> io::Result<UnixListener> {
    make_directory(Path::new(X11_SOCKETS))?;
    fs::set_permissions(X11_SOCKETS, fs::Permissions::from_mode(0o1777))?;
    let directory = Path::new(RUNTIME_DIRECTORY);
    make_directory(directory)?;
    chown(directory, Some(ID), Some(ID))?;
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    let path = directory.join(DISPLAY);
    remove_if_there(&path)?;
    let socket = UnixListener::bind(&path)?;
    chown(&path, Some(ID), Some(ID))?;
    chown(DISPLAY_DEVICE, Some(ID), Some(ID))?;
    for device in fs::read_dir(INPUT_DEVICES)? {
        chown(device?.path(), Some(ID), Some(ID))?;
    }
    Ok(socket)
}

/// The path of the socket of display [`X11_DISPLAY`], in [`X11_SOCKETS`].
pub fn x11_socket_path() -> PathBuf {
    Path::new(X11_SOCKETS).join(format!("X{X11_DISPLAY}"))
}

/// Binds the socket at [`x11_socket_path`], in place of what is there, and
/// gives it to `agent`. Smithay, in the compositor, replaces it with
/// XWayland's own as XWayland starts, which it can do only to a socket of
/// `agent`'s.
fn x11_socket() -> io::Result<UnixListener> {
    let path = x11_socket_path();
    remove_if_there(&path)?;
    let socket = UnixListener::bind(&path)?;
    // Nothing of the agent's can swap the path meanwhile, because the
    // socket is root's until here, in a directory where only its owner may
    // remove it.
    lchown(&path, Some(ID), Some(ID))?;
    Ok(socket)
}

/// Makes [`XWAYLAND_DIRECTORY`], and in it [`XWAYLAND`], a link to
/// `compositor`, in place of what was there.
fn xwayland_link(compositor: &Path) -> io::Result<()> {
    make_directory(Path::new(XWAYLAND_DIRECTORY))?;
    let link = Path::new(XWAYLAND_DIRECTORY).join(XWAYLAND);
    remove_if_there(&link)?;
    symlink(compositor, link)
}

/// Removes the file at `path`, unless nothing is there.
fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// Makes the directory `path`, and the ones it is in, unless it is there,
/// and refuses one that is a symlink, which would hand its target to the
/// agent.
fn make_directory(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    if !fs::symlink_metadata(path)?.is_dir() {
        let path = path.display();
        return Err(io::Error::other(format!("{path} isn't a directory")));
    }
    Ok(())
}

/// Connects to the desktop's Wayland socket, and closes the connection. The
/// first connection starts the compositor, as [`start_on_connection`] says,
/// and a running compositor takes it as a client that left.
fn open_display() -> io::Result<()> {
    UnixStream::connect(Path::new(RUNTIME_DIRECTORY).join(DISPLAY)).map(drop)
}

/// Keeps `keymap` at [`KEYMAP`], in place of the one kept before, or keeps
/// none for an empty one, and keeps no layout at [`LAYOUT`], because a
/// keymap starts at its first. Then tells a running compositor to read them
/// again, as [`keep_layout`] does.
fn keep_keymap(keymap: &[u8]) {
    let kept = keep(KEYMAP, keymap).and_then(|()| remove_if_there(Path::new(LAYOUT)));
    read_again(kept);
}

/// Keeps `index` and `locked` at [`LAYOUT`], in place of those kept before,
/// and tells a running compositor to read them again with the keymap. A
/// compositor that isn't running reads them when it starts, so nothing starts
/// one here.
fn keep_layout(index: u32, locked: u32) {
    read_again(keep(LAYOUT, format!("{index} {locked}").as_bytes()));
}

/// Keeps `bytes` at `path`, in place of what was there, or keeps nothing
/// there for none.
fn keep(path: &str, bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return remove_if_there(Path::new(path));
    }
    // A compositor that reads it meanwhile reads it whole.
    let new = format!("{path}.new");
    let mut options = File::options();
    let written = open_in(Path::new("/"), &new, options.write(true).truncate(true));
    (written.and_then(|mut file| file.write_all(bytes))).and_then(|()| fs::rename(&new, path))
}

/// Tells a running compositor to read the keymap and the layout again, once
/// they are `kept`, or says why they aren't.
fn read_again(kept: io::Result<()>) {
    if let Err(error) = kept {
        eprintln!("ap: can't keep your keyboard layout: {error}");
        return;
    }
    if COMPOSITOR_RUNS.load(Ordering::SeqCst) {
        // The compositor says itself why it can't take the keymap, so its
        // answer says nothing the init needs.
        drop(thread::spawn(|| {
            let socket = UnixStream::connect(Path::new(RUNTIME_DIRECTORY).join(DISPLAY));
            if let Ok(mut socket) = socket {
                let _ = ToCompositor::Keymap.write(&mut socket);
            }
        }));
    }
}

/// Sets `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` in `env` to name the
/// desktop's socket, and `DISPLAY` to name XWayland's display, in place of
/// any value they had.
pub fn name_display(env: &mut Vec<(Vec<u8>, Vec<u8>)>) {
    set(
        env,
        &[
            ("WAYLAND_DISPLAY", DISPLAY),
            ("XDG_RUNTIME_DIR", RUNTIME_DIRECTORY),
            ("DISPLAY", &format!(":{X11_DISPLAY}")),
        ],
    );
}

/// Waits for a connection to the Wayland socket `socket`, or to the X11
/// socket `x11`, then adds the guest's memory, and runs `compositor` as
/// `agent`, with both sockets, and the Wayland connection, which it
/// accepts, until it ends. Then binds the X11 socket again, and waits for
/// the next. Each start takes a Wayland connection, or the X11 socket with
/// the connections that wait on it, which go with a compositor that fails,
/// so a compositor that can't start never starts again for nothing. When it
/// can't be run at all, the init closes the sockets, so no program waits
/// for it.
fn start_on_connection(socket: &UnixListener, mut x11: Option<UnixListener>, compositor: &Path) {
    loop {
        let ready = match &x11 {
            Some(x11) => linux::readable([socket.as_fd(), x11.as_fd()]).map(|[wayland, _]| wayland),
            None => linux::readable([socket.as_fd()]).map(|[wayland]| wayland),
        };
        // The compositor makes the Wayland socket non-blocking, so a
        // connection is waited for above.
        let first = match ready.and_then(|wayland| wayland.then(|| socket.accept()).transpose()) {
            Ok(first) => first.map(|(first, _)| first),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => {
                eprintln!("ap: can't wait for the desktop's first program: {error}");
                return;
            }
        };
        if let Err(error) = linux::grow_memory() {
            eprintln!("ap: can't add the desktop's memory: {error}");
        }
        // Before it starts, so that a keymap kept meanwhile reaches it.
        COMPOSITOR_RUNS.store(true, Ordering::SeqCst);
        let started = socket.try_clone().and_then(|socket| {
            let mut command = Command::new(SELF);
            command
                .arg0(EXEC_AS_AGENT)
                .arg(compositor)
                .env_clear()
                .stdin(OwnedFd::from(socket))
                .stdout(first.map_or_else(Stdio::null, |first| OwnedFd::from(first).into()));
            if let Some(x11) = x11.take() {
                // SAFETY: the hook makes only calls that are safe between a
                // fork and an exec, as `inherit_as` says. It holds the
                // init's copy of the socket, which goes with the command.
                unsafe {
                    command.pre_exec(move || linux::inherit_as(x11.as_fd(), X11_SOCKET_FD));
                }
            }
            linux::spawn(&mut command)
        });
        let ended = started.map(|(_, ended)| drop(ended.recv()));
        COMPOSITOR_RUNS.store(false, Ordering::SeqCst);
        if let Err(error) = ended {
            eprintln!("ap: can't start the compositor: {error}");
            return;
        }
        x11 = (x11_socket())
            .inspect_err(|error| eprintln!("ap: can't make X11's socket again: {error}"))
            .ok();
    }
}

/// The harness's command, as `agent`, or why it can't start. `resolved`
/// gives what the host's files hold when the working directory resolves to
/// another path, and `save_lock` the lock for a file that the agent keeps.
fn harness(
    start: &Start,
    session: bool,
    resolved: Resolved,
    save_lock: SaveLock,
) -> Result<Command, String> {
    add_account(Path::new("/")).map_err(|error| format!("can't add the user agent: {error}"))?;
    // Before the shares, so the program is in the run's own root.
    place_opener().map_err(|error| format!("can't put {OPENER} in place: {error}"))?;
    // After the account, which makes the home, and before the shares, so a
    // file can only be in the run's own root.
    let mut written = Vec::new();
    for file in &start.files {
        let path = OsStr::from_bytes(&file.path).to_string_lossy();
        let handle = place(Path::new("/"), file)
            .and_then(|handle| fchown(&handle, Some(ID), Some(ID)).map(|()| handle))
            .map_err(|error| format!("can't write {path}: {error}"))?;
        written.push(handle);
    }
    // After the account, which would try to give the agent a share's root.
    // The overlays first, so every other share shows over them.
    let shares = start.shares.iter().enumerate();
    let (overlays, others): (Vec<_>, Vec<_>) = shares.partition(|(_, share)| share.overlay);
    let mounted: Vec<&Path> = (overlays.iter())
        .map(|(_, share)| Path::new(OsStr::from_bytes(&share.path)))
        .collect();
    let shares: Vec<_> = overlays.into_iter().chain(others).collect();
    // Before any mount, so each is what the root has, and none is what a
    // share or a kept home has.
    let images = (shares.iter())
        .map(|(_, share)| {
            keep_from_image(Path::new(OsStr::from_bytes(&share.path)), &share.from_image)
        })
        .collect::<Result<Vec<_>, _>>()?;
    // After the images, which skip what the root doesn't have, and before
    // the overlays, so an overlay shows a share's mountpoint from the root
    // below it, and its upper layer, which the host keeps, gets none. Where
    // the root can't have one, or the overlay hides it, the loop below makes
    // it.
    for (_, share) in shares.iter().filter(|(_, share)| !share.overlay) {
        let path = Path::new(OsStr::from_bytes(&share.path));
        let _ = make_mountpoint(path, share.file.is_some(), None);
    }
    let mut made = None;
    for ((index, share), kept) in shares.into_iter().zip(images) {
        let path = Path::new(OsStr::from_bytes(&share.path));
        let tag = crate::share::tag(index);
        let mut mount = || {
            if share.overlay {
                let names = linux::mount_overlay_share(&tag, path)?;
                remove_made(path, &names)?;
                made = Some(names);
                return Ok(());
            }
            plain_beneath(path, &mounted)?;
            make_mountpoint(path, share.file.is_some(), made.as_ref())?;
            match &share.file {
                None => linux::mount_share(&tag, path),
                Some(name) => linux::mount_file_share(&tag, OsStr::from_bytes(name), path),
            }
        };
        mount().map_err(|error: io::Error| {
            format!("can't mount the share at {}: {error}", path.display())
        })?;
        for (target, image) in kept {
            plain_beneath(&target, &mounted)
                .and_then(|()| show_from_image(&image, &target))
                .map_err(|error| format!("can't show the image's {}: {error}", target.display()))?;
        }
    }
    let directory = OsStr::from_bytes(&start.directory);
    if !fs::metadata(directory).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(format!(
            "the working directory {} isn't a directory",
            directory.to_string_lossy()
        ));
    }
    // A symlink on the way, in the root or in a share, resolves only now.
    // The handles keep each file in the run's own root.
    let real = fs::canonicalize(directory).map_err(|error| {
        let shown = directory.to_string_lossy();
        format!("can't resolve the working directory {shown}: {error}")
    })?;
    let moved = real.as_os_str() != directory;
    let resolve = |file| {
        moved
            .then(|| resolved(file, &file.contents, real.as_os_str().as_bytes()))
            .flatten()
    };
    for (file, handle) in start.files.iter().zip(&written) {
        if let Some(contents) = resolve(file) {
            let path = OsStr::from_bytes(&file.path).to_string_lossy();
            rewrite(handle, &contents).map_err(|error| format!("can't write {path}: {error}"))?;
        }
    }
    // A file the agent keeps gets what the run adds to it, for the
    // working directory, and for the path that resolves to. One written in
    // the root beneath an overlay is one the agent can keep there.
    let mut directories = vec![directory.as_bytes()];
    if moved {
        directories.push(real.as_os_str().as_bytes());
    }
    let beneath = (start.files.iter()).filter(|file| {
        let path = Path::new(OsStr::from_bytes(&file.path));
        mounted.iter().any(|overlay| path.starts_with(overlay))
    });
    for file in start.absent_files.iter().chain(beneath) {
        let contents = resolve(file);
        let contents = contents.as_deref().unwrap_or(&file.contents);
        let path = Path::new(OsStr::from_bytes(&file.path));
        let lock = save_lock(file).map(|lock| (lock, LOCK_FREE_WITHIN));
        let write = || -> io::Result<()> {
            if place_by_rename(path, contents, 0o644, false)?
                || add_to_kept(path, file, &directories, resolved, lock)?
            {
                return Ok(());
            }
            // Something removed the kept file between the two.
            place_by_rename(path, contents, 0o644, false).map(drop)
        };
        write().map_err(|error| format!("can't write {}: {error}", path.display()))?;
    }
    // A session takes its prompts as ACP's.
    let prompt = match &start.prompt {
        _ if session => Vec::new(),
        Some(prompt) => prompt.clone(),
        None => match fs::read(PROMPT) {
            Ok(prompt) => prompt,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(format!("can't read the prompt: {error}")),
        },
    };
    if prompt.is_empty() && start.terminal.is_none() && !session {
        return Err("a run without a terminal needs a prompt".to_owned());
    }
    let program = OsStr::from_bytes(start.argv.first().ok_or("the harness has no program")?);
    match fs::metadata(program) {
        Ok(metadata) if metadata.is_file() && metadata.mode() & 0o111 != 0 => {}
        _ => {
            return Err(format!(
                "the harness {} isn't an executable file",
                program.to_string_lossy()
            ));
        }
    }
    let mut command = Command::new(SELF);
    command
        .arg0(AS_AGENT)
        .args(start.argv.iter().map(|arg| OsStr::from_bytes(arg)))
        .args((!prompt.is_empty()).then(|| OsStr::from_bytes(&prompt)))
        .env_clear()
        .envs(
            (start.env.iter())
                .map(|(key, value)| (OsStr::from_bytes(key), OsStr::from_bytes(value))),
        )
        .current_dir(directory);
    Ok(command)
}

/// Binds the init's own program at [`OPENER`], in place of what the root had
/// there, which it removes first, so that a symlink there leads nowhere.
fn place_opener() -> io::Result<()> {
    let path = Path::new(OPENER);
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    remove_if_there(path)?;
    File::options()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(path)?;
    let program = linux::open_path(Path::new(SELF), true)?;
    linux::bind(&program, &linux::open_path(path, false)?)
}

/// What [`OPENER`] does, with the arguments after its name: it asks the host
/// to open the one URL it is given, on a connection of its own to
/// [`OPEN_PORT`], and waits for the host to take it. The host checks the URL
/// and asks you, so the bytes go as they are. Returns the status to exit
/// with: 0 once the host took the request, which doesn't mean it opened the
/// URL, and 1 if it didn't.
pub fn ask_to_open(args: &[OsString]) -> u8 {
    let [url] = args else {
        eprintln!("usage: xdg-open url");
        return 1;
    };
    let asked = linux::connect_to_host(OPEN_PORT).and_then(|mut host| {
        ToHost::Open(url.as_bytes().to_vec())
            .write(&mut host)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        // The host hangs up once it has the request.
        io::copy(&mut host, &mut io::sink()).map(drop)
    });
    match asked {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("xdg-open: can't ask the host to open the URL: {error}");
            1
        }
    }
}

/// Becomes `agent`, with no other groups, and execs `argv`. A terminal on
/// standard input becomes the controlling terminal of a new session, and the
/// agent's, as a login's does. Returns only if that fails.
pub fn exec_as_agent(argv: &[OsString]) -> io::Error {
    let Some((program, args)) = argv.split_first() else {
        return io::Error::new(io::ErrorKind::InvalidInput, "no program to run");
    };
    let stdin = io::stdin();
    if stdin.is_terminal()
        && let Err(error) =
            linux::take_terminal().and_then(|()| fchown(stdin.as_fd(), Some(ID), Some(ID)))
    {
        return error;
    }
    // As root, std drops every supplementary group before it changes user.
    Command::new(program).args(args).uid(ID).gid(ID).exec()
}

/// Leaves the guest's network, and then does what [`exec_as_agent`] does.
pub fn exec_offline(argv: &[OsString]) -> io::Error {
    match linux::leave_network() {
        Ok(()) => exec_as_agent(argv),
        Err(error) => error,
    }
}

/// Adds the user `agent` to the root at `root`, unless it has one, and gives
/// it its home directory and the directories directly in it, such as the
/// harness configuration directories its adapter makes, so the harness can
/// keep its state there. Files don't change owner, because changing a file in
/// a layer copies it to the writable layer.
pub fn add_account(root: &Path) -> io::Result<()> {
    let etc = root.join("etc");
    fs::create_dir_all(&etc)?;
    for (file, line) in [("passwd", PASSWD), ("group", GROUP)] {
        let path = etc.join(file);
        let text = match fs::read(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        if let Some(text) = with_agent(&text, line) {
            fs::write(&path, text)?;
        }
    }
    let home = root.join(HOME.trim_start_matches('/'));
    make_directory(&home)?;
    chown(&home, Some(ID), Some(ID))?;
    for entry in fs::read_dir(&home)? {
        let entry = entry?;
        // `file_type` doesn't follow a symlink, which would hand its target
        // to the agent.
        if entry.file_type()?.is_dir() {
            chown(entry.path(), Some(ID), Some(ID))?;
        }
    }
    Ok(())
}

/// `passwd` or `group` with `line` added, or `None` if it already names
/// `agent`.
pub fn with_agent(text: &[u8], line: &str) -> Option<Vec<u8>> {
    if text
        .split(|byte| *byte == b'\n')
        .any(|entry| entry.starts_with(b"agent:"))
    {
        return None;
    }
    let mut text = text.to_vec();
    if !text.is_empty() && !text.ends_with(b"\n") {
        text.push(b'\n');
    }
    text.extend_from_slice(line.as_bytes());
    text.push(b'\n');
    Some(text)
}

enum Update {
    Output(ToHost),
    Ended(io::Result<ExitStatus>),
    /// An ACP message of a session's from the host, or `None` at the end of
    /// the host's input.
    Acp(Option<Vec<u8>>),
    /// The wait that a session's driver asked for with [`Out::Await`] ended.
    ServersStarted,
}

/// Coordinates `ToGuest::Terminate` delivery between [`feed`] and a harness
/// that may not have spawned yet (for example while a pre-run replay snapshot
/// runs).
#[derive(Default)]
struct StopTarget {
    pid: Option<u32>,
    stopped: bool,
}

impl StopTarget {
    fn for_pid(pid: u32) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            pid: Some(pid),
            stopped: false,
        }))
    }

    fn bind_pid(target: &Mutex<Self>, pid: u32) {
        let already_stopped = {
            let mut guard = target.lock().unwrap_or_else(PoisonError::into_inner);
            guard.pid = Some(pid);
            guard.stopped
        };
        if already_stopped {
            let _ = linux::terminate(pid);
        }
    }

    fn signal(target: &Mutex<Self>) {
        let pid = {
            let mut guard = target.lock().unwrap_or_else(PoisonError::into_inner);
            guard.stopped = true;
            guard.pid
        };
        if let Some(pid) = pid {
            let _ = linux::terminate(pid);
        }
    }
}

/// How [`run_in_terminal`] receives `ToGuest::Terminate`.
enum TerminalStops {
    /// It doesn't, because the program is a command of `ap exec`, whose
    /// hanging up closes the terminal.
    None,
    Reader(Box<dyn Read + Send>),
    Watched(Arc<Mutex<StopTarget>>),
}

/// What the host sends while a program with pipes runs.
enum FromHost {
    /// Nothing, and the program's input is empty.
    Nothing,
    /// The program's input, until the host ends it. Once the host hangs up,
    /// nothing reads the program's output any more.
    Input(File),
    /// Only a request to stop, and the program's input is empty.
    Stop(Box<dyn Read + Send>),
    /// A stop reader is already running on `StopTarget`, and the program's
    /// input is empty.
    Watched(Arc<Mutex<StopTarget>>),
    /// A session's ACP messages, which the driver takes, with the session's
    /// working directory, and the servers to take out of the harness's file
    /// once they have started.
    Session(
        Box<dyn Read + Send>,
        Box<Driver>,
        String,
        Option<AddedServers>,
    ),
}

/// Where [`feed`] puts what the host sends for a program.
enum Input {
    /// Nowhere.
    Empty,
    /// Into its standard input.
    Stdin(ChildStdin),
    /// To the session's driver, as [`Update::Acp`], until [`converse`] takes
    /// the sender away, once the program has ended. A sender that this
    /// holds while it reads the host would keep the updates from ending.
    Session(Arc<Mutex<Option<SyncSender<Update>>>>),
}

impl Input {
    /// Ends what the program takes from the host.
    fn end(self) {
        if let Input::Session(updates) = self {
            pass(&updates, Update::Acp(None));
        }
    }
}

/// Sends `update` while `updates` still takes them. The sender is cloned so
/// that a full queue doesn't block [`converse`] when it takes it away.
fn pass(updates: &Mutex<Option<SyncSender<Update>>>, update: Update) {
    let sender = updates
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(sender) = sender {
        let _ = sender.send(update);
    }
}

/// What the guest reads in the files that a harness keeps of its run, or
/// replays through its ACP server once it exits.
#[derive(Default)]
struct Kept {
    /// What it left out of its output.
    transcripts: Option<Transcripts>,
    /// Its wait for its MCP servers.
    held: Option<Held>,
    /// The run's turns.
    follower: Option<Follower>,
    /// ACP replay configuration and optional `--resume` baseline.
    replay: Option<ReplayRun>,
}

/// Prepared ACP replay state for a headless or interactive run.
struct ReplayRun {
    config: Replay,
    context: Arc<Context>,
    cwd: String,
    /// Pre-run session snapshot, or `None` if capturing the snapshot failed
    /// (in which case post-exit replay reports `ToHost::LeftOut` instead of
    /// guessing and duplicating older sessions).
    snapshot: Option<replay::Snapshot>,
}

/// Builds `argv`, which is one of the commands of `replay`, as `agent` in
/// `context`, with no network, because a harness reports to its maker as it
/// starts.
fn replay_command(argv: &[Vec<u8>], replay: &Replay, context: &Context) -> Command {
    let mut command = beside_harness(argv.iter().map(|arg| OsStr::from_bytes(arg)), context);
    command.arg0(EXEC_OFFLINE);
    for (key, value) in &replay.env {
        let key = OsStr::from_bytes(key);
        match value {
            Some(value) => command.env(key, OsStr::from_bytes(value)),
            None => command.env_remove(key),
        };
    }
    command
}

fn replay_options(config: &Replay, cwd: &str, read_model: bool) -> replay::Options {
    replay::Options {
        cwd: cwd.to_owned(),
        auth_method: config.auth_method.clone(),
        read_model,
        resume: config.resume,
        target_session: config.resumed_session.clone(),
        preserve_files: config
            .preserve_files
            .iter()
            .map(|p| PathBuf::from(OsStr::from_bytes(p)))
            .collect(),
    }
}

/// Prepares ACP replay before the harness starts, capturing a pre-run
/// snapshot whenever the guest may already hold sessions (`PERSIST sessions`,
/// `PERSIST home`, or `--resume`) so only sessions and turns added by this run
/// are emitted. Finding the session that the run resumes takes from the time
/// that the snapshot has.
fn prepare_replay(mut config: Replay, context: Arc<Context>) -> Option<ReplayRun> {
    let dir = Path::new(OsStr::from_bytes(&context.directory));
    let resolved = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let cwd = resolved.to_string_lossy().into_owned();
    let limit = replay::limit(replay::BEFORE_RUN, &context.env);
    let started = Instant::now();
    let stop = || context.relays.was_stopped();
    if !config.find_resumed.is_empty() {
        let command = replay_command(&config.find_resumed, &config, &context);
        config.resumed_session = replay::find_session(command, limit, stop);
    }
    let snapshot = if config.has_prior_sessions || config.resume || config.resumed_session.is_some()
    {
        let options = replay_options(&config, &cwd, false);
        replay::snapshot_with_stop(
            replay_command(&config.argv, &config, &context),
            &options,
            limit.saturating_sub(started.elapsed()),
            stop,
        )
    } else {
        Some(replay::Snapshot::empty())
    };
    Some(ReplayRun {
        config,
        context,
        cwd,
        snapshot,
    })
}

/// Runs post-exit ACP replay and streams each emitted message to the host.
/// Stops promptly if `relays` records a stop request, and reports
/// `ToHost::LeftOut` when the pre-run snapshot or post-exit replay failed,
/// timed out, was interrupted, or left messages out.
fn emit_replay(
    replay_run: &ReplayRun,
    relays: Option<&Relays>,
    channel: &mut impl Write,
) -> Result<(), ProtocolError> {
    let Some(snapshot) = &replay_run.snapshot else {
        ToHost::LeftOut.write(channel)?;
        return Ok(());
    };
    let options = replay_options(
        &replay_run.config,
        &replay_run.cwd,
        replay_run.config.read_model,
    );
    let mut write_error: Option<ProtocolError> = None;
    let outcome = replay::stream_with_stop(
        replay_command(
            &replay_run.config.argv,
            &replay_run.config,
            &replay_run.context,
        ),
        &options,
        snapshot,
        replay::limit(replay::AFTER_RUN, &replay_run.context.env),
        || relays.is_some_and(Relays::was_stopped),
        |message| match ToHost::Acp(message).write(channel) {
            Ok(()) => true,
            Err(error) => {
                write_error = Some(error);
                false
            }
        },
    );
    if let Some(error) = write_error {
        return Err(error);
    }
    if !outcome.completed || outcome.left_out {
        ToHost::LeftOut.write(channel)?;
    }
    Ok(())
}

/// Resolves the watched session-file directory for `session_files`, and the
/// name of a folder beside it to watch too, if there is one. Claude Code
/// writes a new session under the folder of the working directory that
/// `directory` resolves to. A folder that `session_files` names for any other
/// directory holds the session that the run resumes, which Claude Code goes on
/// writing there.
fn resolve_session_files(
    session_files: &SessionFiles,
    directory: &[u8],
) -> (PathBuf, Option<OsString>) {
    let raw = PathBuf::from(OsStr::from_bytes(&session_files.directory));
    if session_files.format != SessionFormat::Claude {
        return (raw, None);
    }
    let dir = Path::new(OsStr::from_bytes(directory));
    let real = fs::canonicalize(dir);
    let (Some(dir), Ok(Some(real))) = (dir.to_str(), real.as_ref().map(|real| real.to_str()))
    else {
        return (raw, None);
    };
    let (Some(named), Some(above)) = (raw.file_name(), raw.parent()) else {
        return (raw, None);
    };
    let [dir, real] = [dir, real].map(claude_trace::session_directory);
    let resumed = (named != dir.as_str() && named != real.as_str()).then(|| named.to_owned());
    (above.join(real), resumed)
}

/// Follows the session files of a harness that hasn't started, whose command
/// line will be `argv` and working directory `directory`. Says why on standard
/// error if it can't.
fn session_follower(
    session_files: &SessionFiles,
    directory: &[u8],
    argv: &[Vec<u8>],
) -> Option<Follower> {
    let (path, resumed) = resolve_session_files(session_files, directory);
    let failed = |path: &Path, error: &io::Error| {
        eprintln!(
            "ap: can't follow the sessions in {}: {error}",
            path.display()
        );
    };
    let mut follower = Follower::before_run(&path, session_files.format)
        .inspect_err(|error| failed(&path, error))
        .ok()?;
    if let Some(folder) = resumed
        && let Err(error) = follower.also_beside(&folder)
    {
        failed(&path.with_file_name(folder), &error);
    }
    follower.resumes(argv);
    Some(follower)
}

/// Passes the turns that `follower` reads to `updates`, until the program
/// has `ended`.
fn follow(
    follower: Option<Follower>,
    updates: &SyncSender<Update>,
    ended: &PipeReader,
) -> io::Result<()> {
    if let Some(follower) = follower {
        let updates = updates.clone();
        follower.follow(ended.try_clone()?, move |message| {
            updates.send(Update::Output(message)).is_ok()
        });
    }
    Ok(())
}

/// Runs `command`, and streams back its output and status. Its input is
/// what the host sends `from_host`. If it can't be spawned, `refused` says
/// what to report instead. Its status waits for `relays`, and for what the
/// guest reads in what it `kept`, as [`report`] says.
fn run(
    mut command: Command,
    channel: &mut impl Write,
    from_host: FromHost,
    refused: fn(&io::Error) -> ToHost,
    relays: Option<&Relays>,
    kept: Kept,
) -> Result<(), ProtocolError> {
    // Both ends close on exec, so the program can't hold this open.
    let (ended, ended_writer) = io::pipe()?;
    command
        .stdin(match from_host {
            FromHost::Input(_) | FromHost::Session(..) => Stdio::piped(),
            FromHost::Nothing | FromHost::Stop(_) | FromHost::Watched(_) => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, status) = match linux::spawn(&mut command) {
        Ok(spawned) => spawned,
        Err(error) => return refused(&error).write(channel),
    };
    let (updates, received) = sync_channel(QUEUE);
    let stopped = relays.map(Relays::stops);
    let mut session = None;
    match from_host {
        FromHost::Nothing => {}
        FromHost::Watched(target) => StopTarget::bind_pid(&target, child.id()),
        FromHost::Input(input) => {
            let stdin = child.stdin.take().map_or(Input::Empty, Input::Stdin);
            let target = StopTarget::for_pid(child.id());
            let_go_once_hung_up(input.try_clone()?, ended.try_clone()?, &ended_writer)?;
            feed(Box::new(input), stdin, target, stopped);
        }
        FromHost::Stop(input) => feed(
            input,
            Input::Empty,
            StopTarget::for_pid(child.id()),
            stopped,
        ),
        FromHost::Session(input, driver, cwd, added) => {
            let passed = Arc::new(Mutex::new(Some(updates.clone())));
            feed(
                input,
                Input::Session(Arc::clone(&passed)),
                StopTarget::for_pid(child.id()),
                stopped,
            );
            let driver = session::start(*driver, &cwd);
            session = Some((driver, passed, write_lines(child.stdin.take()), added));
        }
    }
    if let Some(stdout) = child.stdout.take() {
        let ended = ended.try_clone()?;
        forward(
            stdout,
            ToHost::Stdout,
            Left::Counted,
            updates.clone(),
            ended,
        );
    }
    if let Some(stderr) = child.stderr.take() {
        let ended = ended.try_clone()?;
        forward(
            stderr,
            ToHost::Stderr,
            Left::Counted,
            updates.clone(),
            ended,
        );
    }
    follow(kept.follower, &updates, &ended)?;
    if let Some(held) = kept.held {
        let (harness, ended) = (child.id(), ended.try_clone()?);
        thread::spawn(move || held.end_after(HELD_WITHIN, session::SERVERS_WITHIN, harness, ended));
    }
    drop(ended);
    wait(status, updates, ended_writer);
    match session {
        None => report(
            &received,
            channel,
            relays,
            kept.transcripts.as_ref(),
            kept.replay.as_ref(),
        ),
        Some((driver, passed, to_harness, added)) => {
            let harness = (&to_harness, added);
            converse(&received, channel, driver, passed, harness, relays)
        }
    }
}

/// Writes each line that comes to the program's input, until a `None` comes
/// or nothing can, and then closes it. A line the program doesn't read yet
/// waits in memory, so that the program's output, which the driver answers,
/// never waits for its input.
pub(crate) fn write_lines(stdin: Option<ChildStdin>) -> Sender<Option<Vec<u8>>> {
    let (lines, received) = mpsc::channel::<Option<Vec<u8>>>();
    thread::spawn(move || {
        let Some(mut stdin) = stdin else {
            return;
        };
        while let Ok(Some(line)) = received.recv() {
            if stdin.write_all(&line).is_err() {
                return;
            }
        }
    });
    lines
}

/// Passes a session's messages between the host and the program through
/// `driver`, which sends the program's first lines, and sends what the
/// program writes to standard error. It takes `added` out of the program's
/// file once the servers have started. Once the program has ended, it sends
/// what the program left, then, once the host has taken what each of
/// `relays` has left, its status, or why its session couldn't open.
fn converse(
    received: &Receiver<Update>,
    channel: &mut impl Write,
    (mut driver, mut sent): (Box<dyn Drive>, Vec<Out>),
    passed: Arc<Mutex<Option<SyncSender<Update>>>>,
    (to_harness, mut added): (&Sender<Option<Vec<u8>>>, Option<AddedServers>),
    relays: Option<&Relays>,
) -> Result<(), ProtocolError> {
    let (mut status, mut failed) = (None, None);
    loop {
        for out in sent {
            match out {
                // A program that has ended takes nothing more.
                Out::Harness(line) => drop(to_harness.send(Some(line))),
                Out::Host(message) => ToHost::Acp(message).write(channel)?,
                Out::Model(model) => ToHost::Model(start_of(model)).write(channel)?,
                Out::Failed(reason) => {
                    failed.get_or_insert(reason);
                    drop(to_harness.send(None));
                }
                Out::End => drop(to_harness.send(None)),
                Out::Await(servers) => {
                    await_servers(servers, added.take(), Arc::clone(&passed));
                }
            }
        }
        sent = match received.recv() {
            Ok(Update::Output(ToHost::Stdout(output))) => driver.harness_output(&output),
            Ok(Update::Output(output)) => {
                output.write(channel)?;
                Vec::new()
            }
            Ok(Update::Acp(Some(message))) => driver.host_message(&message),
            Ok(Update::Acp(None)) => driver.host_ended(),
            Ok(Update::ServersStarted) => driver.servers_started(),
            Ok(Update::Ended(ended)) => {
                status = Some(ended?);
                // The updates end once the forwarding threads finish.
                passed.lock().unwrap_or_else(PoisonError::into_inner).take();
                Vec::new()
            }
            Err(_) => break,
        };
    }
    let status = status.ok_or_else(|| io::Error::other("the program's waiter stopped"))?;
    for out in driver.harness_ended() {
        match out {
            Out::Host(message) => ToHost::Acp(message).write(channel)?,
            Out::Failed(reason) => {
                failed.get_or_insert(reason);
            }
            Out::Harness(_) | Out::Model(_) | Out::End | Out::Await(_) => {}
        }
    }
    if let Some(relays) = relays {
        relays.end();
    }
    match failed {
        Some(reason) => ToHost::Failed(start_of(reason)).write(channel),
        None => ToHost::Exited(status_of_exit(status)).write(channel),
    }
}

/// As much of the start of `text`, whose length the harness chose, as a frame
/// holds beside its tag, so that a long one reaches the host instead of
/// failing the channel. It is cut between two characters.
fn start_of(mut text: String) -> Vec<u8> {
    text.truncate(text.floor_char_boundary(MAX_BODY - 1));
    text.into_bytes()
}

/// How often [`wait_for_servers`] looks for the servers' directories.
const SERVERS_EVERY: Duration = Duration::from_millis(10);

/// Waits on a thread of its own for [`wait_for_servers`], for
/// [`session::SERVERS_WITHIN`], takes `added` out of the harness's file, and
/// then passes [`Update::ServersStarted`] to `updates`.
fn await_servers(
    servers: Servers,
    added: Option<AddedServers>,
    updates: Arc<Mutex<Option<SyncSender<Update>>>>,
) {
    thread::spawn(move || {
        wait_for_servers(&servers, session::SERVERS_WITHIN);
        if let Some(Err(error)) = added.map(AddedServers::take_out) {
            eprintln!("ap: can't take the project's MCP servers out: {error}");
        }
        pass(&updates, Update::ServersStarted);
    });
}

/// Returns once each server that [`configured_servers`] finds in
/// `servers.config`, and whose tools the model is offered, has its directory
/// in `servers.started`, or once `within` has passed.
pub fn wait_for_servers(servers: &Servers, within: Duration) {
    let until = Instant::now() + within;
    let started = Path::new(&servers.started);
    let directories: Vec<PathBuf> = (configured_servers(Path::new(&servers.config)).iter())
        .filter(|(_, server)| session::server_offered(server))
        .map(|(name, _)| started.join(name))
        .collect();
    while !directories.iter().all(|directory| directory.is_dir()) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "the harness says nothing when a server starts, and neither its directory nor their parent need exist yet, so a look every few milliseconds costs less than a watch on each level"
        )]
        thread::sleep(left.min(SERVERS_EVERY));
    }
}

/// Each server that a headless Antigravity 1.5.30 starts, by the name of its
/// directory in `servers.started`: those that [`configured_servers`] finds,
/// and those that [`project_servers`] finds for `directories`. Where two have the same
/// name, both are here, and only one starts. One that is off is here too,
/// because Antigravity's own wait counts it.
pub(crate) fn listed_servers(servers: &Servers, directories: &[PathBuf]) -> Vec<(String, Value)> {
    let config = Path::new(&servers.config);
    let mut listed = configured_servers(config);
    match as_agent(|| project_servers(config, directories)) {
        Ok(projects) => listed.extend(projects),
        Err(error) => eprintln!("ap: can't read the project's MCP servers: {error}"),
    }
    listed.retain(|(name, _)| session::names_directory(name));
    listed
}

/// Each server that the harness starts on its own, by the name of its
/// directory, from its configuration directory `config`: the user's, and those
/// of each plugin that isn't turned off. Each file is read without following a
/// symlink, and one that can't be read at once names nothing, so no FIFO
/// the agent put there holds the session up.
fn configured_servers(config: &Path) -> Vec<(String, Value)> {
    let read = |file: PathBuf| contents(open_unfollowed(&file));
    let file = extensions::mcp::Format::Antigravity.file();
    let mut found = session::named_servers(&read(config.join(file)), None);
    let off = session::plugins_off(&read(config.join("config.json")));
    let plugins = fs::read_dir(config.join("plugins"));
    for plugin in plugins.into_iter().flatten().flatten() {
        if let Ok(name) = plugin.file_name().into_string()
            && !off.contains(&name)
        {
            let servers = read(plugin.path().join(file));
            found.extend(session::named_servers(&servers, Some(&name)));
        }
    }
    found.retain(|(name, _)| session::names_directory(name));
    found
}

/// What `file` holds, to [`MAX_BODY`], or nothing, if it can't be read, or
/// isn't a regular file.
fn contents(file: io::Result<File>) -> Vec<u8> {
    let mut contents = Vec::new();
    let read = file.and_then(|file| match file.metadata()?.is_file() {
        true => file.take(MAX_BODY as u64).read_to_end(&mut contents),
        false => Ok(0),
    });
    if read.is_err() {
        contents.clear();
    }
    contents
}

/// The servers that [`add_project_servers`] added to a harness's file.
pub struct AddedServers {
    path: PathBuf,
    file: File,
    /// What the file held, or `None` if there was none.
    before: Option<Vec<u8>>,
}

impl AddedServers {
    /// Puts the harness's file back as it was. Rewrites in place rather than
    /// renaming because the file can be bind-mounted. Antigravity 1.5.30 keeps
    /// the servers it has started, or is starting, because the project's own
    /// files still name them, and from then on only those files count.
    pub fn take_out(self) -> io::Result<()> {
        match &self.before {
            Some(before) => rewrite(&self.file, before),
            None => fs::remove_file(&self.path),
        }
    }
}

/// Adds the servers of the projects at `directories` to the user's in
/// `servers.config`, so that the harness starts them as it starts those, and
/// [`wait_for_servers`] waits for them. Antigravity 1.5.30 on its own starts
/// them only once it takes a prompt, whose model requests don't list them,
/// and nothing else that `agy acp` takes starts them. A name that a server of
/// the user's or of a plugin of the user's has isn't added, because the
/// harness runs that one. Of the project's own with one name, the first runs,
/// and the last one's `disabled` counts. Returns `None` if there is nothing to
/// add.
///
/// The file is in the run's own root, even over a kept home, because SPEC.md
/// reserves its path, so nothing on the host sees what is added.
pub fn add_project_servers(
    servers: &Servers,
    directories: &[PathBuf],
) -> io::Result<Option<AddedServers>> {
    let config = Path::new(&servers.config);
    let taken = configured_servers(config);
    let mut added: Vec<(String, Vec<(String, Value)>)> = Vec::new();
    for (name, server) in as_agent(|| project_servers(config, directories))? {
        let disabled = !session::server_offered(&server);
        let Value::Object(server) = server else {
            continue;
        };
        if taken.iter().any(|(taken, _)| *taken == name) {
            continue;
        }
        match added.iter_mut().find(|(first, _)| *first == name) {
            None => added.push((name, server)),
            // The first one runs, and the last one turns it on or off.
            Some((_, first)) => {
                first.retain(|(key, _)| key != "disabled");
                first.push(("disabled".to_owned(), Value::Bool(disabled)));
            }
        }
    }
    if added.is_empty() {
        return Ok(None);
    }
    let path = config.join(extensions::mcp::Format::Antigravity.file());
    let before = match open_unfollowed(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        file => {
            let mut before = Vec::new();
            file?.take(MAX_BODY as u64 + 1).read_to_end(&mut before)?;
            if before.len() > MAX_BODY {
                return Ok(None);
            }
            Some(before)
        }
    };
    let added = (added.into_iter())
        .map(|(name, server)| (name, Value::Object(server)))
        .collect();
    // A longer file would name nothing to `configured_servers`, so the first
    // prompt would wait for none of the user's servers either.
    let with = session::with_servers(before.as_deref().unwrap_or(b"{}"), added)
        .filter(|with| with.len() <= MAX_BODY);
    let Some(with) = with else {
        return Ok(None);
    };
    if before.is_none() {
        make_mountpoint(&path, true, None)?;
    }
    let file = (File::options().write(true))
        .custom_flags(O_NOFOLLOW)
        .open(&path)?;
    let added = AddedServers { path, file, before };
    if let Err(error) = rewrite(&added.file, &with) {
        added.take_out()?;
        return Err(error);
    }
    Ok(Some(added))
}

/// What `read` returns on a thread of its own, which opens each file as
/// `agent`, so nothing in the agent's files leads it to one that the agent
/// can't open. Every other thread stays root.
fn as_agent<T: Send>(read: impl FnOnce() -> T + Send) -> io::Result<T> {
    thread::scope(|scope| {
        let reading = thread::Builder::new()
            .spawn_scoped(scope, || linux::open_files_as(ID).map(|()| read()))?;
        (reading.join()).unwrap_or_else(|_| Err(io::Error::other("the reading thread panicked")))
    })
}

/// The directories where Antigravity 1.5.30 looks for a project's servers, in
/// each directory of its workspace.
const PROJECT_DIRECTORIES: [&str; 4] = [".agent", ".agents", "_agent", "_agents"];

/// Whether Antigravity 1.5.30 takes `directory` for the top of a repository:
/// its `.git` is a file, or a directory with a `HEAD`, or leads to either.
fn has_git(directory: &Path) -> bool {
    let git = directory.join(".git");
    fs::metadata(&git).is_ok_and(|found| !found.is_dir() || git.join("HEAD").exists())
}

/// The servers that Antigravity 1.5.30 starts for the projects at
/// `directories`, by the name it gives each, with the one it runs first where
/// two have the same name. Its files are in each of [`PROJECT_DIRECTORIES`],
/// in each of `directories` and in each one above it up to the first that
/// [`has_git`], if one does: an `mcp_config.json`, and the one that
/// [`session::ProjectPlugin::servers`] names for each plugin in `plugins`,
/// unless `config` turns that plugin off.
///
/// Antigravity reads the first `mcp_config.json`, and a plugin's manifest,
/// only where the file is, in the end, in one of `directories` or in the
/// repository that holds it. It reads the file with a plugin's servers
/// anywhere, so the callers read [`as_agent`].
fn project_servers(config: &Path, directories: &[PathBuf]) -> Vec<(String, Value)> {
    // A FIFO there holds nothing up.
    let read = |path: PathBuf| {
        File::options()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open(path)
    };
    let file = extensions::mcp::Format::Antigravity.file();
    let mut agents: Vec<PathBuf> = Vec::new();
    let mut workspace: Vec<PathBuf> = Vec::new();
    for directory in directories {
        let top = directory.ancestors().position(has_git).unwrap_or(0);
        for (up, above) in directory.ancestors().take(top + 1).enumerate() {
            agents.extend(PROJECT_DIRECTORIES.map(|name| above.join(name)));
            if up == 0 || up == top {
                workspace.extend(fs::canonicalize(above));
            }
        }
    }
    let read_inside = |path: PathBuf| {
        let real = fs::canonicalize(path)?;
        match workspace.iter().any(|root| real.starts_with(root)) {
            true => read(real),
            false => Err(io::ErrorKind::PermissionDenied.into()),
        }
    };
    agents.sort_by_cached_key(|agents| session::url_order(agents.as_os_str().as_bytes()));
    agents.dedup();
    let off = session::plugins_off(&contents(open_unfollowed(&config.join("config.json"))));
    let mut servers: Vec<(String, Value)> = (agents.iter())
        .flat_map(|agents| session::named_servers(&contents(read_inside(agents.join(file))), None))
        .collect();
    let mut loaded = Vec::new();
    for agents in &agents {
        let plugins = fs::read_dir(agents.join("plugins")).into_iter().flatten();
        let mut plugins: Vec<PathBuf> = plugins.flatten().map(|plugin| plugin.path()).collect();
        plugins.sort();
        for plugin in plugins {
            let folder = plugin.file_name().and_then(OsStr::to_str);
            let (Some(folder), Some(directory)) = (folder, plugin.to_str()) else {
                continue;
            };
            // The first one there decides, even if it can't be read.
            let manifest = ([ANTIGRAVITY, GEMINI, ROOT].into_iter())
                .map(|manifest| plugin.join(manifest))
                .find(|manifest| fs::symlink_metadata(manifest).is_ok());
            if let Some(manifest) = manifest
                && !off.iter().any(|off| off == folder)
                && let Some(manifest) =
                    session::project_plugin(&contents(read_inside(manifest)), folder)
                && !loaded.contains(&manifest.name)
            {
                loaded.push(manifest.name);
                let format = manifest.servers;
                let config = contents(read(plugin.join(format.file())));
                servers.extend(session::project_plugin_servers(
                    &config, format, folder, directory,
                ));
            }
        }
    }
    servers
}

/// Passes what the host sends to the program's input, as `input` says, and
/// signals `target` with `SIGTERM` when the host asks, until the host hangs
/// up. Once the program stops reading, the rest of its input is dropped, so
/// the host is never held back. When the host first asks, `stopped` records
/// it.
fn feed(
    mut from_host: Box<dyn Read + Send>,
    mut input: Input,
    target: Arc<Mutex<StopTarget>>,
    stopped: Option<Arc<OnceLock<Instant>>>,
) {
    thread::spawn(move || {
        let mut keymap = Some(Vec::new());
        while let Ok(Some(message)) = ToGuest::read(&mut from_host) {
            match message {
                ToGuest::Input(bytes) => {
                    if let Input::Stdin(stdin) = &mut input
                        && stdin.write_all(&bytes).is_err()
                    {
                        input = Input::Empty;
                    }
                }
                ToGuest::Acp(message) => {
                    if let Input::Session(updates) = &input {
                        pass(updates, Update::Acp(Some(message)));
                    }
                }
                ToGuest::EndOfInput => mem::replace(&mut input, Input::Empty).end(),
                ToGuest::Terminate => {
                    if let Some(stopped) = &stopped {
                        stopped.get_or_init(Instant::now);
                    }
                    // A program that has ended has nothing to stop.
                    StopTarget::signal(&target);
                }
                // A boot with no desktop has no socket, and nothing to start.
                // A connection the compositor never takes holds up nothing
                // that follows.
                ToGuest::OpenDisplay => drop(thread::spawn(open_display)),
                ToGuest::Keymap(part) => {
                    if let Some(whole) = keymap_part(&mut keymap, &part) {
                        keep_keymap(&whole);
                    }
                }
                ToGuest::Layout { index, locked } => keep_layout(index, locked),
                _ => break,
            }
        }
        input.end();
    });
}

/// Adds `part` of a keymap to `so_far`, the parts before it, which is `None`
/// once they pass [`MAX_KEYMAP`] bytes. Returns the whole keymap at the
/// empty part that ends it, unless it passed the bound, and starts the next.
fn keymap_part(so_far: &mut Option<Vec<u8>>, part: &[u8]) -> Option<Vec<u8>> {
    if part.is_empty() {
        return so_far.replace(Vec::new());
    }
    *so_far = so_far
        .take()
        .filter(|before| before.len() + part.len() <= MAX_KEYMAP);
    if let Some(before) = so_far {
        before.extend_from_slice(part);
    }
    None
}

/// Runs `command` in a new terminal of this size, and streams back what the
/// terminal shows and the status. What the host sends `keys` meanwhile
/// reaches the terminal, and a request to stop on `stops` sends the program
/// `SIGTERM`. With [`TerminalStops::None`], the terminal closes once `keys`
/// ends. The status waits for `relays`, as [`report`] says, and for the turns
/// that `follower` reads.
#[expect(clippy::too_many_arguments, reason = "each is one part of the run")]
fn run_in_terminal(
    mut command: Command,
    size: Size,
    channel: &mut impl Write,
    keys: File,
    stops: TerminalStops,
    refused: fn(&io::Error) -> ToHost,
    relays: Option<&Relays>,
    follower: Option<Follower>,
    replay: Option<ReplayRun>,
) -> Result<(), ProtocolError> {
    let opened = linux::open_terminal(size).and_then(|pair| {
        // For `type_all`. `send_some` allows for it.
        linux::never_block(pair.0.as_fd())?;
        Ok(pair)
    });
    let (controller, terminal) = match opened {
        Ok(pair) => pair,
        Err(error) => {
            let reason = format!("can't open a terminal: {error}");
            return ToHost::Failed(reason.into_bytes()).write(channel);
        }
    };
    let (ended, ended_writer) = io::pipe()?;
    let hung_up = match stops {
        TerminalStops::None => Some(ended_writer.try_clone()?),
        TerminalStops::Reader(_) | TerminalStops::Watched(_) => None,
    };
    // The harness takes the terminal as its controlling one itself, in
    // `exec_as_agent`. Doing it here, between fork and exec, would make std
    // fork through a Unix socket, which the guest kernel doesn't have.
    command
        .stdin(terminal.try_clone()?)
        .stdout(terminal.try_clone()?)
        .stderr(terminal);
    let spawned = linux::spawn(&mut command);
    // The terminal must close here, so that it ends with the program's last
    // use of it.
    drop(command);
    let (child, status) = match spawned {
        Ok(spawned) => spawned,
        Err(error) => return refused(&error).write(channel),
    };

    let (updates, received) = sync_channel(QUEUE);
    follow(follower, &updates, &ended)?;
    forward(
        controller.try_clone()?,
        ToHost::Stdout,
        Left::UntilQuiet(LAST_OUTPUT),
        updates.clone(),
        ended,
    );
    type_into(keys, controller, hung_up);
    match stops {
        TerminalStops::None => {}
        TerminalStops::Reader(stops) => {
            feed(
                stops,
                Input::Empty,
                StopTarget::for_pid(child.id()),
                relays.map(Relays::stops),
            );
        }
        TerminalStops::Watched(target) => StopTarget::bind_pid(&target, child.id()),
    }
    wait(status, updates, ended_writer);
    report(&received, channel, relays, None, replay.as_ref())
}

/// Passes what the host types to the terminal, and resizes it, until the
/// host sends something else or hangs up. The end of input changes nothing,
/// as a terminal's own input has no end. While the program doesn't read, the
/// typing waits, which holds back the host in turn. Then it tells `hung_up`,
/// so that [`forward`] lets go of the terminal too, which closes it.
fn type_into(mut from_host: File, mut terminal: File, hung_up: Option<PipeWriter>) {
    thread::spawn(move || {
        while let Ok(Some(message)) = ToGuest::read(&mut from_host) {
            let typed = match message {
                ToGuest::Input(bytes) => type_all(&bytes, &mut terminal, from_host.as_fd()),
                ToGuest::Resize(size) => linux::resize(terminal.as_fd(), size),
                ToGuest::EndOfInput => Ok(()),
                _ => break,
            };
            if typed.is_err() {
                break;
            }
        }
        if let Some(hung_up) = hung_up {
            tell(hung_up);
        }
    });
}

/// Tells `hung_up` once the host hangs up, so that [`forward`] lets go of the
/// program's output, and its next write there gets `SIGPIPE`. `ended` ends
/// the wait with the program. [`feed`] can't tell it, because an input that
/// the program doesn't read holds it back.
fn let_go_once_hung_up(from_host: File, ended: PipeReader, hung_up: &PipeWriter) -> io::Result<()> {
    let hung_up = hung_up.try_clone()?;
    thread::spawn(move || {
        if linux::wait_readable_or_hung_up(ended.as_fd(), from_host.as_fd()).is_ok() {
            tell(hung_up);
        }
    });
    Ok(())
}

/// Types `bytes` as the terminal has room for them. Fails if the terminal
/// closes, or if the host hangs up while there is no room, because the
/// program may never read.
fn type_all(mut bytes: &[u8], terminal: &mut File, from_host: BorrowedFd) -> io::Result<()> {
    while !bytes.is_empty() {
        if !linux::has_room_unless_hung_up(terminal.as_fd(), from_host)? {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        match terminal.write(bytes) {
            Ok(typed) => bytes = &bytes[typed..],
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Sends the program's output as it arrives, then, if it succeeds, what
/// `transcripts` has of the model's answer that it left out of its standard
/// output, or why that can't be told, as [`Transcripts::unprinted`] says.
/// Then it sends the program's status, once the host has taken what each of
/// `relays` has left, as [`Relays`] says.
fn report(
    received: &Receiver<Update>,
    channel: &mut impl Write,
    relays: Option<&Relays>,
    transcripts: Option<&Transcripts>,
    replay: Option<&ReplayRun>,
) -> Result<(), ProtocolError> {
    let mut printed = Vec::new();
    let mut send = |output: ToHost| {
        if let (Some(_), ToHost::Stdout(bytes)) = (transcripts, &output) {
            printed.extend_from_slice(bytes);
        }
        output.write(channel)
    };
    let status = loop {
        match received.recv() {
            Ok(Update::Output(output)) => send(output)?,
            Ok(Update::Ended(status)) => break status?,
            // Only a session takes the host's ACP messages, and waits for
            // its servers, in `converse`.
            Ok(Update::Acp(_) | Update::ServersStarted) => {}
            Err(_) => return Err(io::Error::other("the program's waiter stopped").into()),
        }
    };
    drain(received, send)?;
    if let (Some(transcripts), true) = (transcripts, status.success()) {
        match transcripts.unprinted(&printed) {
            Ok(rest) => {
                for rest in rest.chunks(MAX_OUTPUT) {
                    ToHost::Stdout(rest.to_vec()).write(channel)?;
                }
            }
            Err(reason) => ToHost::Stderr(format!("ap: {reason}\n").into_bytes()).write(channel)?,
        }
    }
    let killed = status.signal().is_some() || relays.is_some_and(Relays::was_stopped);
    if !killed && let Some(replay_run) = replay {
        emit_replay(replay_run, relays, channel)?;
    }
    if let Some(relays) = relays {
        relays.end();
    }
    ToHost::Exited(status_of_exit(status)).write(channel)
}

/// Passes to `send` what the forwarding threads send, until they finish.
fn drain(
    received: &Receiver<Update>,
    mut send: impl FnMut(ToHost) -> Result<(), ProtocolError>,
) -> Result<(), ProtocolError> {
    while let Ok(Update::Output(output)) = received.recv() {
        send(output)?;
    }
    Ok(())
}

/// Sends a pipe's output until it closes, or until the program has ended and
/// what it left has been sent. A background job can hold the pipe open or keep
/// writing to it, so only what is queued when the end is seen gets sent. That
/// includes everything the program wrote, however late this thread runs. A
/// relay sends its connection this way too, and the harness is its program.
///
/// This thread is the pipe's only reader, so none of its reads can block.
fn forward(
    mut pipe: impl Read + AsFd + Send + 'static,
    wrap: fn(Vec<u8>) -> ToHost,
    left: Left,
    updates: SyncSender<Update>,
    ended: PipeReader,
) {
    thread::spawn(move || {
        let mut buffer = vec![0; MAX_OUTPUT];
        loop {
            match program_has_ended(pipe.as_fd(), ended.as_fd()) {
                Ok(false) if send_some(&mut pipe, &mut buffer, wrap, &updates).is_some() => {}
                Ok(true) => break,
                _ => return,
            }
        }
        if let Left::UntilQuiet(mut allowed) = left {
            while allowed > 0 && readable_within(pipe.as_fd(), QUIET).unwrap_or(false) {
                match send_some(&mut pipe, &mut buffer, wrap, &updates) {
                    Some(count) => allowed = allowed.saturating_sub(count),
                    None => return,
                }
            }
            return;
        }
        let Ok(mut left) = bytes_waiting(pipe.as_fd()) else {
            return;
        };
        while left != 0 {
            let wanted = left.min(MAX_OUTPUT);
            match send_some(&mut pipe, &mut buffer[..wanted], wrap, &updates) {
                Some(count) => left -= count,
                None => return,
            }
        }
    });
}

/// Reads once and sends what arrived. Returns how much that was, which is 0
/// if a read would block after all, or nothing if the pipe closed or nobody
/// is listening any more.
fn send_some(
    pipe: &mut impl Read,
    buffer: &mut [u8],
    wrap: fn(Vec<u8>) -> ToHost,
    updates: &SyncSender<Update>,
) -> Option<usize> {
    loop {
        match pipe.read(buffer) {
            Ok(0) => return None,
            Ok(count) => {
                let output = wrap(buffer[..count].to_vec());
                return updates.send(Update::Output(output)).ok().map(|()| count);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Some(0),
            Err(_) => return None,
        }
    }
}

/// Tells the threads that poll the other end of `ended`. It writes, because
/// another writer can keep the pipe open.
fn tell(mut ended: PipeWriter) {
    // Nobody is left to tell if this fails.
    let _ = ended.write_all(&[0]);
}

/// Reports the program's end, and tells the forwarding threads through
/// `ended`.
fn wait(status: Receiver<io::Result<ExitStatus>>, updates: SyncSender<Update>, ended: PipeWriter) {
    thread::spawn(move || {
        let status = status
            .recv()
            .unwrap_or_else(|_| Err(io::Error::other("the reaper stopped")));
        tell(ended);
        let _ = updates.send(Update::Ended(status));
    });
}

/// The status a shell gives a program that couldn't run for this reason:
/// 127 if it wasn't found, and 126 otherwise.
pub fn status_of_failure(error: &io::Error) -> u8 {
    if error.kind() == io::ErrorKind::NotFound {
        NOT_FOUND
    } else {
        NOT_EXECUTABLE
    }
}

/// The status that `ap exec` exits with for a program that ended with
/// `status`: its own, or 128 and the signal's number for one that a signal
/// ended, as a shell gives it.
pub fn status_of_exit(status: ExitStatus) -> u8 {
    match (status.code(), status.signal()) {
        (Some(code), _) => code as u8,
        (None, Some(signal)) => SIGNALED + signal as u8,
        (None, None) => SIGNALED,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_keymap_comes_whole_at_its_end_unless_it_passes_the_bound() {
        let mut so_far = Some(Vec::new());
        assert_eq!(keymap_part(&mut so_far, b"ab"), None);
        assert_eq!(keymap_part(&mut so_far, b"c"), None);
        assert_eq!(keymap_part(&mut so_far, b""), Some(b"abc".to_vec()));
        // An empty keymap is the end alone.
        assert_eq!(keymap_part(&mut so_far, b""), Some(Vec::new()));
        // The largest, in two parts.
        let half = vec![b'k'; MAX_KEYMAP / 2];
        assert_eq!(keymap_part(&mut so_far, &half), None);
        assert_eq!(keymap_part(&mut so_far, &half), None);
        let whole = keymap_part(&mut so_far, b"");
        assert_eq!(whole.map(|whole| whole.len()), Some(MAX_KEYMAP));
        // One byte more is dropped, and the next keymap starts afresh.
        assert_eq!(keymap_part(&mut so_far, &half), None);
        assert_eq!(keymap_part(&mut so_far, &half), None);
        assert_eq!(keymap_part(&mut so_far, b"k"), None);
        assert_eq!(keymap_part(&mut so_far, b"k"), None);
        assert_eq!(keymap_part(&mut so_far, b""), None);
        assert_eq!(keymap_part(&mut so_far, b"next"), None);
        assert_eq!(keymap_part(&mut so_far, b""), Some(b"next".to_vec()));
    }

    use super::*;

    #[test]
    fn a_path_beneath_an_overlay_goes_through_no_symlink_and_no_file() {
        let home = std::env::temp_dir().join(format!("ap-plain-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join("dir/inner")).unwrap();
        fs::write(home.join("file"), "").unwrap();
        std::os::unix::fs::symlink("/etc", home.join("link")).unwrap();
        let overlays = [home.as_path()];
        let plain = |path: &str| plain_beneath(&home.join(path), &overlays);
        // What is missing can be made, and only what overlays hold is checked.
        for fine in ["dir/inner", "dir/new/deeper", "missing/deeper", "file"] {
            assert!(plain(fine).is_ok(), "{fine}");
        }
        assert!(plain_beneath(Path::new("/etc/passwd"), &overlays).is_ok());
        for refused in ["link", "link/deeper", "file/deeper"] {
            let error = plain(refused).unwrap_err().to_string();
            assert!(
                error.contains(
                    &home
                        .join(refused.split('/').next().unwrap())
                        .display()
                        .to_string()
                ),
                "{refused}: {error}"
            );
        }
        fs::remove_dir_all(&home).unwrap();
    }

    /// A file that the agent keeps in a fresh directory, as `state`, and its
    /// lock there, as `state.lock`.
    struct KeptFile {
        root: PathBuf,
        path: PathBuf,
        lock: PathBuf,
    }

    impl KeptFile {
        fn new(name: &str) -> KeptFile {
            let root = std::env::temp_dir().join(format!("ap-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let (path, lock) = (root.join("state"), root.join("state.lock"));
            fs::write(&path, "kept").unwrap();
            KeptFile { root, path, lock }
        }

        /// What [`add_to_kept`] does with the file, as `resolved` says, when
        /// it takes `lock` within `within`.
        fn add(&self, resolved: Resolved, lock: &Path, within: Duration) -> io::Result<bool> {
            let file = GuestFile {
                path: self.path.as_os_str().as_bytes().to_vec(),
                contents: Vec::new(),
            };
            let lock = Some((lock.to_str().unwrap(), within));
            add_to_kept(&self.path, &file, &[b""], resolved, lock)
        }

        /// The lock, held since `held`, as another run would hold it.
        fn hold(&self, held: SystemTime) {
            fs::create_dir(&self.lock).unwrap();
            File::open(&self.lock).unwrap().set_modified(held).unwrap();
        }
    }

    impl Drop for KeptFile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    // spec(PERSIST under Claude Code): When another run holds the lock for 30 seconds, the run starts, and leaves the file as it is.
    #[test]
    fn a_lock_that_stays_held_is_waited_for_and_left() {
        assert_eq!(LOCK_FREE_WITHIN, Duration::from_secs(30));
        let kept = KeptFile::new("held-lock");
        // A time to come, so it never counts as left.
        kept.hold(SystemTime::now() + Duration::from_secs(3600));
        let started = Instant::now();
        let within = Duration::from_millis(100);
        let added = kept.add(|_, _, _| Some(b"added".to_vec()), &kept.lock, within);
        assert!(added.unwrap() && started.elapsed() >= within);
        assert_eq!(fs::read(&kept.path).unwrap(), b"kept");
        assert!(kept.lock.is_dir());
    }

    // spec(PERSIST under Claude Code): It breaks a lock that hasn't been renewed for 10 seconds, as Claude Code does, because a killed run can leave one.
    #[test]
    fn a_lock_counts_as_left_only_once_it_goes_10_seconds_without_a_new_time() {
        let now = SystemTime::now();
        let ten = Duration::from_secs(10);
        let instant = Duration::from_nanos(1);
        assert!(!lock_is_left(now + ten, now));
        assert!(!lock_is_left(now - ten, now));
        assert!(lock_is_left(now - ten - instant, now));

        let kept = KeptFile::new("left-lock");
        kept.hold(now - ten - Duration::from_secs(1));
        let taken = LockDirectory::take(&kept.lock, LOCK_FREE_WITHIN).unwrap();
        assert!(taken.is_some() && kept.lock.is_dir());
        // It is free once it is dropped.
        drop(taken);
        assert!(!kept.lock.exists());
    }

    // `place_by_rename` reads `/proc/sys/kernel/random/uuid`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_kept_file_is_read_again_and_replaced_under_its_lock() {
        let kept = KeptFile::new("kept-lock");
        kept.hold(SystemTime::now() + Duration::from_secs(3600));
        // Another run holds the lock while the file is first read. It saves
        // the file and lets go before this run comes to the lock.
        let added: Resolved = |file, contents, _| {
            let path = Path::new(OsStr::from_bytes(&file.path));
            let lock = path.with_extension("lock");
            if contents == b"kept" {
                fs::write(path, "saved").unwrap();
                fs::remove_dir(&lock).unwrap();
            } else {
                assert!(lock.is_dir());
            }
            Some([contents, b", added"].concat())
        };
        assert!(kept.add(added, &kept.lock, LOCK_FREE_WITHIN).unwrap());
        assert_eq!(fs::read(&kept.path).unwrap(), b"saved, added");
        // It gives the lock back.
        assert!(!kept.lock.exists());
    }

    #[test]
    fn a_kept_file_that_needs_no_addition_needs_no_lock() {
        let kept = KeptFile::new("no-lock");
        // Nothing can take this one.
        let lock = kept.root.join("missing/lock");
        assert!(kept.add(|_, _, _| None, &lock, LOCK_FREE_WITHIN).unwrap());
        let added = kept.add(|_, _, _| Some(Vec::new()), &lock, LOCK_FREE_WITHIN);
        assert_eq!(added.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read(&kept.path).unwrap(), b"kept");
    }

    #[test]
    fn what_was_made_to_mount_on_is_removed_unless_the_agent_uses_it() {
        let root = std::env::temp_dir().join(format!("ap-made-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        for path in ["home/new/app", "home/used/app", "outside/app"] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        for (path, text) in [("new/file", ""), ("used/own", ""), ("written", "own")] {
            fs::write(home.join(path), text).unwrap();
        }
        symlink(root.join("outside"), home.join("link")).unwrap();
        // The directories above come first, and one path is gone already.
        let made = [
            "new", "new/app", "new/file", "used", "used/app", "written", "link", "link/app", "gone",
        ];
        let made = made.map(|path| format!("{}\0", home.join(path).display()));
        let names = root.join("made");
        fs::write(&names, made.concat()).unwrap();
        let file = (File::options().read(true).append(true))
            .open(&names)
            .unwrap();
        remove_made(&home, &file).unwrap();
        for removed in ["home/new", "home/used/app"] {
            assert!(!root.join(removed).exists(), "{removed}");
        }
        for left in ["home/used/own", "home/written", "home/link", "outside/app"] {
            assert!(root.join(left).exists(), "{left}");
        }
        assert_eq!(fs::read_to_string(&names).unwrap(), "");
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(target_os = "linux")]
    use std::io::pipe;
    use std::sync::atomic::AtomicUsize;

    /// A forwarding thread that the scheduler keeps off the CPU before every
    /// read, for longer than a drain could reasonably wait.
    #[cfg(target_os = "linux")]
    struct Starved(PipeReader);

    #[cfg(target_os = "linux")]
    impl Read for Starved {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            #[expect(
                clippy::disallowed_methods,
                reason = "a forwarder kept off the CPU is what this test is about"
            )]
            thread::sleep(Duration::from_millis(150));
            self.0.read(buffer)
        }
    }

    #[cfg(target_os = "linux")]
    impl AsFd for Starved {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.0.as_fd()
        }
    }

    #[test]
    fn a_program_with_pipes_ends_by_sigterm_when_the_host_asks() {
        let mut sent = Vec::new();
        ToGuest::Terminate.write(&mut sent).unwrap();
        let mut received = Vec::new();
        let mut command = Command::new("sleep");
        command.arg("60");
        let stop: Box<dyn Read + Send> = Box::new(io::Cursor::new(sent));
        run(
            command,
            &mut received,
            FromHost::Stop(stop),
            harness_refused,
            None,
            Kept::default(),
        )
        .unwrap();

        let mut wire = received.as_slice();
        let mut status = None;
        while let Some(report) = ToHost::read(&mut wire).unwrap() {
            match report {
                ToHost::Exited(code) => status = Some(code),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(status, Some(SIGNALED + 15));
    }

    // spec(Run under Antigravity): When a headless Antigravity run exits 0 before it has printed all that the model answered, as it can on a busy machine, `ap run` prints the rest, from the transcript that Antigravity keeps of the conversation.
    // spec(Run under Antigravity): Antigravity's warning that the run ended with no output can still be on standard error.
    // spec(Run under Antigravity): When `ap` can't read that transcript, or another that the run added to, such as when a `-read` rule covers it (see [PERMISSIONS](#permissions)), `ap run` prints nothing more, and says on standard error that the answer may be cut short, even if it is whole.
    #[test]
    fn what_a_harness_leaves_out_of_its_answer_comes_from_its_transcript_if_it_succeeds() {
        // The rest doesn't fit in one message.
        let rest = "x".repeat(MAX_OUTPUT + 1);
        let step = |source: &str, kind: &str, content: &str| {
            format!(
                r#"{{"source":"{source}","type":"{kind}","status":"DONE","content":"{content}"}}"#
            )
        };
        let steps = [
            step("USER_EXPLICIT", "USER_INPUT", "Go."),
            step("MODEL", "PLANNER_RESPONSE", "First."),
            step("MODEL", "PLANNER_RESPONSE", &rest),
        ];
        let whole = format!("First.\n{rest}\n");
        let root = std::env::temp_dir().join(format!("ap-left-out-{}", std::process::id()));
        for (mode, printed, status, expected) in [
            (0o600, "", 0, whole.as_str()),
            (0o600, "First.\n", 0, &whole),
            (0o600, "First.\n", 1, "First.\n"),
            (0o000, "First.\n", 0, "First.\n"),
            (0o000, &whole, 0, &whole),
            (0o000, "First.\n", 1, "First.\n"),
        ] {
            let _ = fs::remove_dir_all(&root);
            let logs = root.join("made/.system_generated/logs");
            fs::create_dir_all(&logs).unwrap();
            let transcript = logs.join("transcript_full.jsonl");
            fs::write(&transcript, steps.join("\n")).unwrap();
            fs::set_permissions(&transcript, fs::Permissions::from_mode(mode)).unwrap();
            let directory = root.join("transcripts");
            fs::create_dir(&directory).unwrap();
            let transcripts = Transcripts::before_run(&directory);
            let mut received = Vec::new();
            let mut command = Command::new("sh");
            command
                .args([
                    "-c",
                    r#"mv "$1" "$2"; printf %s "$3"; echo no output >&2; exit "$4""#,
                    "sh",
                ])
                .args([root.join("made"), directory.join("made")])
                .args([printed, &status.to_string()]);
            run(
                command,
                &mut received,
                FromHost::Nothing,
                harness_refused,
                None,
                Kept {
                    transcripts: Some(transcripts),
                    ..Kept::default()
                },
            )
            .unwrap();
            let mut wire = received.as_slice();
            let (mut output, mut warned, mut end) = (Vec::new(), Vec::new(), None);
            while let Some(message) = ToHost::read(&mut wire).unwrap() {
                // Nothing comes after the status.
                assert_eq!(end, None);
                match message {
                    ToHost::Stdout(bytes) => output.extend(bytes),
                    ToHost::Stderr(bytes) => warned.extend(bytes),
                    message => end = Some(message),
                }
            }
            let output = String::from_utf8(output).unwrap();
            assert!(output == expected, "{printed:?}, {status}: {output:.80}");
            let mut warnings = "no output\n".to_owned();
            if (mode, status) == (0o000, 0) {
                warnings += &format!(
                    "ap: the answer may be cut short, because Antigravity's transcript in {} can't be read: Permission denied (os error 13)\n",
                    directory.display()
                );
            }
            assert_eq!(String::from_utf8(warned).unwrap(), warnings);
            assert_eq!(end, Some(ToHost::Exited(status)));
        }
        fs::remove_dir_all(&root).unwrap();
    }

    // spec(ap trace): A headless or an interactive run's transcript is written as the session it would have been, with each prompt that its harness took as a turn.
    #[cfg(target_os = "linux")]
    #[test]
    fn each_turn_a_harness_keeps_reaches_the_host_before_its_status() {
        let line = |id: &str, member: &str| {
            format!(r#"{{"jsonrpc":"2.0","id":"{id}",{member}}}"#).into_bytes()
        };
        let prompt = r#""method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":"Go."}]}"#;
        let turns = [
            line("1", prompt),
            line("1", r#""result":{"stopReason":"end_turn"}"#),
            line("2", prompt),
        ];
        for interactive in [false, true] {
            let directory = std::env::temp_dir()
                .join(format!("ap-followed-{interactive}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&directory);
            fs::create_dir(&directory).unwrap();
            let follower =
                Some(Follower::before_run(&directory, SessionFormat::PassThrough).unwrap());
            let mut command = Command::new("sh");
            command
                .args([
                    "-c",
                    r#"for turn; do echo "$turn" >>s.acp.jsonl; done"#,
                    "sh",
                ])
                .args(turns.iter().map(|turn| OsStr::from_bytes(turn)))
                .current_dir(&directory);
            let mut received = Vec::new();
            let ran = match interactive {
                true => {
                    let size = Size {
                        rows: 24,
                        columns: 80,
                    };
                    let keys = File::open("/dev/null").unwrap();
                    let refused = harness_refused;
                    run_in_terminal(
                        command,
                        size,
                        &mut received,
                        keys,
                        TerminalStops::Reader(Box::new(io::empty())),
                        refused,
                        None,
                        follower,
                        None,
                    )
                }
                false => {
                    let kept = Kept {
                        transcripts: None,
                        follower,
                        ..Kept::default()
                    };
                    let from_host = FromHost::Nothing;
                    run(
                        command,
                        &mut received,
                        from_host,
                        harness_refused,
                        None,
                        kept,
                    )
                }
            };
            ran.unwrap();
            let mut wire = received.as_slice();
            let mut reports = Vec::new();
            while let Some(report) = ToHost::read(&mut wire).unwrap() {
                reports.push(report);
            }
            let sent = turns.iter().cloned().map(ToHost::Acp);
            let expected: Vec<ToHost> = sent.chain([ToHost::Exited(0)]).collect();
            assert_eq!(reports, expected, "{interactive}");
            fs::remove_dir_all(&directory).unwrap();
        }
    }

    /// The guest's end of a connection whose other end the test holds. With
    /// a pipe, its reader is handed over only once the pipe has closed.
    struct Connected(std::os::unix::net::UnixStream, Option<PipeReader>);

    impl Read for Connected {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.read(buffer)
        }
    }

    impl Write for Connected {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Split for Connected {
        fn split_reader(&mut self) -> io::Result<Box<dyn Read + Send>> {
            if let Some(until) = &mut self.1 {
                io::copy(until, &mut io::sink())?;
            }
            Ok(Box::new(self.0.try_clone()?))
        }
    }

    /// Far past how long a relay here takes to end, so a wait for one that
    /// never does fails the test, and doesn't hang it.
    const HANG: Duration = Duration::from_secs(60);

    #[test]
    fn a_relay_passes_bytes_as_they_are_both_ways_until_the_connection_ends() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let request = b"GET /callback?code=1 HTTP/1.1\r\n\0\xff\x1b[2J".to_vec();
        let answer = b"HTTP/1.1 200 OK\r\n\r\nsigned in\0\xfe".to_vec();
        let serving = answer.clone();
        let server = thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            let mut read = Vec::new();
            // The host's end of input ends what the server reads.
            connection.read_to_end(&mut read).unwrap();
            connection.write_all(&serving).unwrap();
            read
        });
        let (guest, mut host) = std::os::unix::net::UnixStream::pair().unwrap();
        let relays = Relays::new(HANG).unwrap();
        let relaying =
            thread::spawn(move || relay(port, &mut Connected(guest, None), &relays).unwrap());
        let half = request.len() / 2;
        for message in [
            ToGuest::Input(request[..half].to_vec()),
            ToGuest::Input(request[half..].to_vec()),
            ToGuest::EndOfInput,
        ] {
            message.write(&mut host).unwrap();
        }
        let (received, end) = output_then(&mut host);
        assert_eq!(server.join().unwrap(), request);
        assert_eq!(received, answer);
        assert_eq!(end, Some(ToHost::Exited(0)));
        relaying.join().unwrap();
    }

    #[test]
    fn a_relay_to_a_port_nothing_listens_on_fails() {
        // Nothing can listen on port 0, over IPv4 or IPv6.
        let port = 0;
        let (guest, mut host) = std::os::unix::net::UnixStream::pair().unwrap();
        relay(
            port,
            &mut Connected(guest, None),
            &Relays::new(HANG).unwrap(),
        )
        .unwrap();
        let Some(ToHost::Failed(reason)) = ToHost::read(&mut host).unwrap() else {
            panic!("not a failure");
        };
        let reason = String::from_utf8(reason).unwrap();
        assert!(
            reason.starts_with(&format!("can't connect to port {port}: ")),
            "{reason}"
        );
    }

    #[test]
    fn an_exec_connection_is_offered_again_until_one_takes_its_request() {
        /// Takes the host's end of each connection that `connect` opens.
        static HOSTS: OnceLock<Sender<UnixStream>> = OnceLock::new();
        static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
        fn connect(port: u32) -> io::Result<File> {
            assert_eq!(port, EXEC_PORT);
            if ATTEMPTS.fetch_add(1, Ordering::Relaxed) == 1 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let (guest, host) = UnixStream::pair()?;
            let hosts = HOSTS.get().unwrap();
            hosts.send(host).map_err(|_| io::ErrorKind::BrokenPipe)?;
            Ok(File::from(OwnedFd::from(guest)))
        }
        let (hosts, offered) = mpsc::channel();
        HOSTS.set(hosts).unwrap();
        let context = Context {
            env: Vec::new(),
            directory: Vec::new(),
            relays: Relays::new(HANG).unwrap(),
        };
        offer(EXEC_PORT, Arc::new(context), connect);

        // The host hangs up before it asks for anything, and the attempt
        // after that fails.
        drop(offered.recv_timeout(HANG).expect("no first connection"));
        let mut host = offered.recv_timeout(HANG).expect("no other connection");
        host.set_read_timeout(Some(HANG)).unwrap();
        // Nothing can listen on port 0.
        ToGuest::Connect(0).write(&mut host).unwrap();
        let answer = ToHost::read(&mut host).unwrap();
        assert!(matches!(answer, Some(ToHost::Failed(_))), "{answer:?}");
    }

    /// A server on the loopback that answers its first connection with
    /// `answer` at once, and ends, and its port.
    fn answering(answer: &'static [u8]) -> (u16, thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            connection.write_all(answer).unwrap();
        });
        (port, server)
    }

    /// What a harness that ends at once reports, with `relays` beside it, in
    /// a session or not.
    fn end_harness(relays: &Relays, session: bool) -> Option<ToHost> {
        let mut received = Vec::new();
        let command = Command::new("true");
        let from_host = match session {
            true => FromHost::Session(
                Box::new(io::empty()),
                Box::new(Driver::PassThrough(Default::default())),
                "/".into(),
                None,
            ),
            false => FromHost::Nothing,
        };
        run(
            command,
            &mut received,
            from_host,
            harness_refused,
            Some(relays),
            Kept::default(),
        )
        .unwrap();
        ToHost::read(&mut received.as_slice()).unwrap()
    }

    /// The output that `wire` holds, and the message after it.
    fn output_then(mut wire: impl Read) -> (Vec<u8>, Option<ToHost>) {
        let mut output = Vec::new();
        loop {
            match ToHost::read(&mut wire).unwrap() {
                Some(ToHost::Stdout(bytes)) => output.extend(bytes),
                other => return (output, other),
            }
        }
    }

    // spec(PORT): When the harness exits, the run's end waits for what the server sent on each forwarded connection to reach your client, for 5 seconds at most.
    #[test]
    fn what_a_relay_holds_when_the_harness_ends_reaches_the_host_before_its_status() {
        for session in [false, true] {
            let answer = b"HTTP/1.1 200 OK\r\n\r\nserved\n";
            // The server ends once it has answered, as a harness that serves
            // does.
            let (port, server) = answering(answer);
            let relays = Arc::new(Relays::new(HANG).unwrap());
            let (guest, mut host) = std::os::unix::net::UnixStream::pair().unwrap();
            // The relay is held still until the harness has ended, so it
            // hasn't read the answer then.
            let mut held = Connected(guest, Some(relays.ended.try_clone().unwrap()));
            let relaying = {
                let relays = Arc::clone(&relays);
                thread::spawn(move || relay(port, &mut held, &relays).unwrap())
            };
            // As the host does, this one hangs up once it has taken the end.
            let (took, taken) = mpsc::channel();
            let taking = thread::spawn(move || took.send(output_then(&mut host)).unwrap());
            server.join().unwrap();

            assert_eq!(end_harness(&relays, session), Some(ToHost::Exited(0)));
            let (received, end) = (taken.try_recv())
                .unwrap_or_else(|_| panic!("the host took the end first, in a session: {session}"));
            assert_eq!(received, answer);
            assert_eq!(end, Some(ToHost::Exited(0)));
            taking.join().unwrap();
            relaying.join().unwrap();
        }
    }

    #[test]
    fn a_relay_that_has_sent_everything_holds_the_harness_s_status_until_the_host_hangs_up() {
        let (port, server) = answering(b"served");
        let relays = Relays::new(HANG).unwrap();
        let (guest, host) = std::os::unix::net::UnixStream::pair().unwrap();
        // The server ends, so this returns once the relay has sent its end.
        relay(port, &mut Connected(guest, None), &relays).unwrap();
        server.join().unwrap();

        // What `end` waits for: every copy let go but the relay's.
        drop(relays.running().take());
        let finished = relays.finished.lock().unwrap();
        assert_eq!(finished.try_recv(), Err(mpsc::TryRecvError::Empty));
        drop(host);
        let hung_up = finished.recv_timeout(HANG);
        assert_eq!(hung_up, Err(mpsc::RecvTimeoutError::Disconnected));
    }

    /// A host that takes nothing the guest sends it, until the test lets go
    /// of the sender of `taken`.
    struct Full {
        from_host: std::os::unix::net::UnixStream,
        taken: Receiver<()>,
    }

    impl Read for Full {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.from_host.read(buffer)
        }
    }

    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            let _ = self.taken.recv();
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Split for Full {
        fn split_reader(&mut self) -> io::Result<Box<dyn Read + Send>> {
            Ok(Box::new(self.from_host.try_clone()?))
        }
    }

    // spec(PORT): When the harness exits, the run's end waits for what the server sent on each forwarded connection to reach your client, for 5 seconds at most.
    #[test]
    fn a_relay_the_host_takes_nothing_from_holds_the_harness_s_status_only_for_its_wait() {
        let started = Instant::now();
        let relays = Relays::new(RELAY_WAIT).unwrap();
        let status = status_beside_a_full_host(relays, HANG);
        assert_eq!(status, Some(ToHost::Exited(0)));
        // The host takes nothing, so the status waited all 5 seconds.
        assert!(started.elapsed() >= Duration::from_secs(5));
    }

    // spec(PORT): If you stop the run before the harness exits, those 5 seconds count from `ap stop`.
    #[test]
    fn a_stop_a_wait_before_the_harness_ends_leaves_its_status_no_wait() {
        // Far past how long the status takes when a stop leaves it no wait.
        let guard = Duration::from_secs(10);
        // Past the guard, so the status comes only if the stop counts.
        let wait = 2 * guard;
        let relays = Relays::new(wait).unwrap();
        let stopped = Instant::now().checked_sub(wait).expect("up for the wait");
        relays.stopped.set(stopped).unwrap();
        let status = status_beside_a_full_host(relays, guard);
        assert_eq!(status, Some(ToHost::Exited(0)));
    }

    // spec(PORT): If you stop the run before the harness exits, those 5 seconds count from `ap stop`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stop_from_the_host_reaches_the_relays_in_each_kind_of_run() {
        for kind in ["pipes", "terminal", "session"] {
            let mut sent = Vec::new();
            ToGuest::Terminate.write(&mut sent).unwrap();
            let stop: Box<dyn Read + Send> = Box::new(io::Cursor::new(sent));
            let mut received = Vec::new();
            let mut command = Command::new("sleep");
            command.arg("60");
            let relays = Relays::new(HANG).unwrap();
            // The stop is recorded before `sleep` gets `SIGTERM`, so before
            // the harness ends.
            let ran = match kind {
                "terminal" => {
                    let size = Size {
                        rows: 30,
                        columns: 100,
                    };
                    let keys = File::open("/dev/null").unwrap();
                    let relays = Some(&relays);
                    run_in_terminal(
                        command,
                        size,
                        &mut received,
                        keys,
                        TerminalStops::Reader(stop),
                        harness_refused,
                        relays,
                        None,
                        None,
                    )
                }
                "session" => {
                    let from_host = FromHost::Session(
                        stop,
                        Box::new(Driver::PassThrough(Default::default())),
                        "/".into(),
                        None,
                    );
                    run(
                        command,
                        &mut received,
                        from_host,
                        harness_refused,
                        Some(&relays),
                        Kept::default(),
                    )
                }
                _ => run(
                    command,
                    &mut received,
                    FromHost::Stop(stop),
                    harness_refused,
                    Some(&relays),
                    Kept::default(),
                ),
            };
            ran.unwrap();
            assert!(relays.stopped.get().is_some(), "{kind}");
        }
    }

    /// The status of a harness that ends at once beside a relay whose host
    /// takes nothing, which comes only once the wait of `relays` is over.
    /// It fails if the status takes longer than `guard`.
    fn status_beside_a_full_host(relays: Relays, guard: Duration) -> Option<ToHost> {
        let (port, server) = answering(b"never taken");
        let relays = Arc::new(relays);
        let (guest, _host) = std::os::unix::net::UnixStream::pair().unwrap();
        let (take, taken) = mpsc::channel();
        let mut full = Full {
            from_host: guest,
            taken,
        };
        let relaying = {
            let relays = Arc::clone(&relays);
            thread::spawn(move || relay(port, &mut full, &relays))
        };
        server.join().unwrap();

        let (ended, status) = mpsc::channel();
        let ending = thread::spawn(move || ended.send(end_harness(&relays, false)).unwrap());
        let status = status.recv_timeout(guard).expect("the status waited");
        ending.join().unwrap();
        drop(take);
        assert!(relaying.join().unwrap().is_err());
        status
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_in_a_terminal_sees_its_size_and_what_the_host_types() {
        let (mut host, keys) = UnixStream::pair().unwrap();
        // The lines are more than the terminal holds, so they reach it in
        // parts. The last byte ends the input, as Ctrl+D does.
        let typing = thread::spawn(move || {
            for message in [
                ToGuest::Resize(Size {
                    rows: 31,
                    columns: 101,
                }),
                ToGuest::Input(b"hello\n".to_vec()),
                ToGuest::Input(b"typed\n".repeat(10_000)),
                ToGuest::Input(vec![4]),
            ] {
                message.write(&mut host).unwrap();
            }
            host
        });
        let mut command = Command::new("sh");
        // The resize may land before or after `stty` runs, so `read` waits
        // for the typing, which comes after it.
        command.args([
            "-c",
            "test -t 0 && read line && echo \"got $line\" && stty size && wc -l",
        ]);
        let size = Size {
            rows: 30,
            columns: 100,
        };
        let mut received = Vec::new();
        run_in_terminal(
            command,
            size,
            &mut received,
            File::from(OwnedFd::from(keys)),
            TerminalStops::Reader(Box::new(io::empty())),
            harness_refused,
            None,
            None,
            None,
        )
        .unwrap();

        let mut wire = received.as_slice();
        let mut shown = Vec::new();
        let mut status = None;
        while let Some(report) = ToHost::read(&mut wire).unwrap() {
            match report {
                ToHost::Stdout(bytes) => shown.extend(bytes),
                ToHost::Exited(code) => status = Some(code),
                other => panic!("{other:?}"),
            }
        }
        let shown = String::from_utf8_lossy(&shown);
        assert_eq!(status, Some(0), "{shown}");
        assert!(shown.contains("got hello"), "{shown}");
        assert!(shown.contains("31 101"), "{shown}");
        assert!(shown.contains("10000"), "{shown}");
        drop(typing.join().unwrap());
    }

    // spec(ap exec): If `ap exec` ends before a command that has a terminal, the command gets `SIGHUP`, as when a terminal closes.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_command_in_a_terminal_gets_sighup_when_the_host_hangs_up() {
        // The second is more than a terminal holds, in one message, so the
        // guest takes all of it from the connection before it types any.
        for typed in [Vec::new(), b"typed\n".repeat(10_000)] {
            // It reads and writes nothing, so only a signal ends it. A
            // program that reads could see the terminal's end before the
            // signal.
            let mut command = Command::new("sleep");
            command.arg("600");
            // A child inherits an ignored signal, and what started this test
            // may ignore `SIGHUP`. In the guest, nothing does.
            // SAFETY: both only make system calls, and `SIG_DFL` installs no
            // handler.
            unsafe {
                command.pre_exec(|| {
                    libc::signal(libc::SIGHUP, libc::SIG_DFL);
                    linux::take_terminal()
                });
            }
            let (mut host, keys) = UnixStream::pair().unwrap();
            let (finished, returned) = mpsc::channel();
            thread::spawn(move || {
                let mut received = Vec::new();
                let size = Size {
                    rows: 24,
                    columns: 80,
                };
                let ran = run_in_terminal(
                    command,
                    size,
                    &mut received,
                    File::from(OwnedFd::from(keys)),
                    TerminalStops::None,
                    exec_refused,
                    None,
                    None,
                    None,
                );
                finished.send(ran.map(|()| received)).unwrap();
            });
            let length = typed.len();
            ToGuest::Input(typed).write(&mut host).unwrap();
            drop(host);
            let received = returned
                .recv_timeout(HANG)
                .unwrap_or_else(|_| panic!("the command outlives its host, {length} typed"))
                .unwrap();
            // The terminal shows what was typed before the status.
            let mut wire = received.as_slice();
            let mut last = None;
            while let Some(report) = ToHost::read(&mut wire).unwrap() {
                last = Some(report);
            }
            // 128 and the number of `SIGHUP`.
            assert_eq!(last, Some(ToHost::Exited(129)), "{length} typed");
        }
    }

    // spec(ap exec): Once what reads `ap exec`'s output has gone away, `SIGPIPE` soon ends a command that goes on writing, unless it handles that.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_command_with_pipes_gets_sigpipe_at_its_first_write_after_the_host_hangs_up() {
        // The second is more than the command's input holds, and the command
        // reads none of it.
        for parts in [0, 2] {
            // `tail` writes nothing, and ends once nothing can read its
            // output any more, so `echo` makes the first write after that.
            let mut command = Command::new("sh");
            command.args(["-c", "tail -f /dev/null; echo late; exit 3"]);
            let (mut host, input) = UnixStream::pair().unwrap();
            let (finished, returned) = mpsc::channel();
            thread::spawn(move || {
                let mut received = Vec::new();
                let ran = run(
                    command,
                    &mut received,
                    FromHost::Input(File::from(OwnedFd::from(input))),
                    exec_refused,
                    None,
                    Kept::default(),
                );
                finished.send(ran.map(|()| received)).unwrap();
            });
            for _ in 0..parts {
                let part = ToGuest::Input(b"typed\n".repeat(10_000));
                part.write(&mut host).unwrap();
            }
            drop(host);
            let received = returned
                .recv_timeout(HANG)
                .unwrap_or_else(|_| panic!("the output outlives the host, {parts} parts sent"))
                .unwrap();
            let mut wire = received.as_slice();
            let first = ToHost::read(&mut wire).unwrap();
            // 128 and the number of `SIGPIPE`.
            assert_eq!(first, Some(ToHost::Exited(141)), "{parts} parts sent");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn typing_ends_when_the_terminal_closes_before_it_takes_all() {
        let size = Size {
            rows: 24,
            columns: 80,
        };
        let (mut controller, terminal) = linux::open_terminal(size).unwrap();
        linux::never_block(controller.as_fd()).unwrap();
        drop(terminal);
        // The host is still there, so only the terminal's end ends this.
        let (_host, keys) = UnixStream::pair().unwrap();
        let (finished, returned) = mpsc::channel();
        thread::spawn(move || {
            let typed = b"typed\n".repeat(10_000);
            finished.send(type_all(&typed, &mut controller, keys.as_fd()))
        });
        let ended = returned.recv_timeout(HANG).expect("it types for ever");
        assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_with_input_reads_what_the_host_sends_until_it_ends() {
        // The host stays until the command has ended.
        let (mut host, input) = UnixStream::pair().unwrap();
        for message in [
            ToGuest::Input(b"hello, ".to_vec()),
            ToGuest::Input(b"cat".to_vec()),
            ToGuest::EndOfInput,
        ] {
            message.write(&mut host).unwrap();
        }
        let mut received = Vec::new();
        // `cat` exits only once its input ends.
        run(
            Command::new("cat"),
            &mut received,
            FromHost::Input(File::from(OwnedFd::from(input))),
            exec_refused,
            None,
            Kept::default(),
        )
        .unwrap();

        let mut wire = received.as_slice();
        let mut shown = Vec::new();
        let mut status = None;
        while let Some(report) = ToHost::read(&mut wire).unwrap() {
            match report {
                ToHost::Stdout(bytes) => shown.extend(bytes),
                ToHost::Exited(code) => status = Some(code),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(status, Some(0));
        assert_eq!(shown, b"hello, cat");
    }

    /// A terminal holds what was written in more than one buffer, and
    /// its byte count sees only the first.
    #[cfg(target_os = "linux")]
    #[test]
    fn everything_a_finished_program_left_in_a_terminal_is_delivered() {
        // More than the 4 KiB that a terminal counts, and less than the 8 KiB
        // that it holds at least with nobody reading, so this write can't
        // block.
        const WRITTEN: usize = 6 * 1024;
        let size = Size {
            rows: 24,
            columns: 80,
        };
        // The terminal stays open, as a background job would keep it, so only
        // quiet ends the output.
        let (controller, mut terminal) = linux::open_terminal(size).unwrap();
        terminal.write_all(&[b'x'; WRITTEN]).unwrap();
        assert!(bytes_waiting(controller.as_fd()).unwrap() < WRITTEN);

        // Nothing queues here, so each send waits for the host.
        let (updates, received) = sync_channel(0);
        let (ended, program_ended) = pipe().unwrap();
        drop(program_ended);
        let left = Left::UntilQuiet(LAST_OUTPUT);
        forward(controller, ToHost::Stdout, left, updates, ended);
        // A host that reads slowly still gets it all.
        #[expect(
            clippy::disallowed_methods,
            reason = "a host that reads late is what this test is about"
        )]
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(delivered(&received), WRITTEN);
    }

    #[test]
    fn the_agent_is_added_once_after_every_other_entry() {
        let line = "agent:x:1000:1000:agent:/home/agent:/bin/sh";
        assert_eq!(
            with_agent(b"", line).unwrap(),
            format!("{line}\n").as_bytes()
        );
        assert_eq!(
            with_agent(b"root:x:0:0:root:/root:/bin/sh", line).unwrap(),
            format!("root:x:0:0:root:/root:/bin/sh\n{line}\n").as_bytes()
        );
        assert_eq!(
            with_agent(b"root:x:0:\n", "agent:x:1000:").unwrap(),
            b"root:x:0:\nagent:x:1000:\n"
        );
        assert_eq!(with_agent(b"root:x:0:\nagent:x:7:\n", line), None);
        // Another user whose name starts with `agent` is someone else.
        assert!(with_agent(b"agents:x:7:\n", line).is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_delayed_forwarder_still_delivers_a_finished_programs_output() {
        let (reader, mut writer) = pipe().unwrap();
        // One page fits in any pipe, so this write can't block.
        let written = vec![b'o'; 4096];
        writer.write_all(&written).unwrap();
        drop(writer);

        let (updates, received) = sync_channel(QUEUE);
        let (ended, program_ended) = pipe().unwrap();
        drop(program_ended);
        forward(
            Starved(reader),
            ToHost::Stdout,
            Left::Counted,
            updates,
            ended,
        );

        assert_eq!(delivered(&received), written.len());
    }

    /// A pipe that holds what a file counts, then what a background job wrote
    /// after the program ended, which the file doesn't count. As a pipe's
    /// would, a read takes from both.
    #[cfg(target_os = "linux")]
    struct Late(File, &'static [u8]);

    #[cfg(target_os = "linux")]
    impl Read for Late {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let counted = self.0.read(buffer)?;
            Ok(counted + self.1.read(&mut buffer[counted..])?)
        }
    }

    #[cfg(target_os = "linux")]
    impl AsFd for Late {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.0.as_fd()
        }
    }

    /// Splicing lets a pipe hold far more than its nominal size, so a program
    /// can exit with a megabyte still queued, and none of it may be lost. A
    /// background job may write on afterwards, and none of that is sent. A
    /// file stands in for the pipe, because it counts what it holds the same
    /// way. Enlarging a real pipe takes from an allowance that every process
    /// of the user shares, and other work can use it up.
    #[cfg(target_os = "linux")]
    #[test]
    fn everything_queued_when_the_program_ends_is_delivered() {
        const QUEUED: usize = 400 * 1024;
        let path = std::env::temp_dir().join(format!("ap-queued-{}", std::process::id()));
        fs::write(&path, vec![b'o'; QUEUED]).unwrap();
        let queued = File::open(&path).unwrap();
        fs::remove_file(&path).unwrap();

        let (updates, received) = sync_channel(QUEUE);
        let (ended, program_ended) = pipe().unwrap();
        drop(program_ended);
        let stdout = Late(queued, b"late");
        forward(stdout, ToHost::Stdout, Left::Counted, updates, ended);

        assert_eq!(delivered(&received), QUEUED);
    }

    /// Fails each read with the next of these errors, then reads one byte.
    struct Failing(Vec<io::ErrorKind>);

    impl Read for Failing {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if let Some(kind) = self.0.pop() {
                return Err(kind.into());
            }
            buffer[0] = b'o';
            Ok(1)
        }
    }

    #[test]
    fn an_interrupted_read_is_retried() {
        let (updates, received) = sync_channel(QUEUE);
        let mut pipe = Failing(vec![io::ErrorKind::Interrupted]);
        let sent = send_some(&mut pipe, &mut [0; 8], ToHost::Stdout, &updates);
        drop(updates);
        assert_eq!(sent, Some(1));
        assert_eq!(delivered(&received), 1);
    }

    #[test]
    fn a_read_that_would_block_sends_nothing_and_ends_nothing() {
        let (updates, received) = sync_channel(QUEUE);
        let mut pipe = Failing(vec![io::ErrorKind::WouldBlock]);
        let sent = send_some(&mut pipe, &mut [0; 8], ToHost::Stdout, &updates);
        drop(updates);
        assert_eq!(sent, Some(0));
        assert_eq!(delivered(&received), 0);
    }

    #[test]
    fn a_failed_read_ends_the_output() {
        let (updates, received) = sync_channel(QUEUE);
        let mut pipe = Failing(vec![io::ErrorKind::Other]);
        let sent = send_some(&mut pipe, &mut [0; 8], ToHost::Stdout, &updates);
        drop(updates);
        assert_eq!(sent, None);
        assert_eq!(delivered(&received), 0);
    }

    fn delivered(received: &Receiver<Update>) -> usize {
        let mut channel = Vec::new();
        drain(received, |output| output.write(&mut channel)).unwrap();
        let mut total = 0;
        let mut frames = channel.as_slice();
        while let Some(report) = ToHost::read(&mut frames).unwrap() {
            let ToHost::Stdout(bytes) = report else {
                panic!("only output was sent");
            };
            total += bytes.len();
        }
        total
    }

    #[test]
    fn claude_code_s_sessions_are_in_the_folder_of_the_real_directory() {
        let root = std::env::temp_dir().join(format!("ap-session-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let folder = |directory: &Path| {
            let name = claude_trace::session_directory(directory.to_str().unwrap());
            Path::new("/projects").join(name)
        };
        let resolved = |named: PathBuf, format, directory: &Path| {
            let directory_of_files = named.into_os_string().into_encoded_bytes();
            let files = SessionFiles {
                directory: directory_of_files,
                format,
            };
            resolve_session_files(&files, directory.as_os_str().as_bytes())
        };
        let only = |folder: PathBuf| (folder, None);
        let (real, link) = (root.join("real"), root.join("link"));
        let claude = SessionFormat::Claude;
        assert_eq!(resolved(folder(&link), claude, &link), only(folder(&real)));
        assert_eq!(resolved(folder(&real), claude, &real), only(folder(&real)));
        // Any other folder holds the session that the run resumes.
        let other = PathBuf::from("/projects/other");
        let both = (folder(&real), Some(OsString::from("other")));
        assert_eq!(resolved(other.clone(), claude, &link), both);
        assert_eq!(resolved(other, claude, &real), both);
        // Any other format or directory stays as the host named it.
        let passed = SessionFormat::PassThrough;
        assert_eq!(resolved(folder(&link), passed, &link), only(folder(&link)));
        let gone = root.join("gone");
        assert_eq!(resolved(folder(&gone), claude, &gone), only(folder(&gone)));
        fs::remove_dir_all(&root).unwrap();
    }

    // spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_session_resumed_in_another_folder_keeps_what_comes_before_the_guest_looks() {
        const ID: &str = "6fcfb75c-1296-44b4-819a-93aed013361c";
        let said = |text: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"{text}"}}}}}}}}"#
            )
        };
        let root = std::env::temp_dir().join(format!("ap-resumed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for directory in ["work", "projects/former", "elsewhere"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        let work = fs::canonicalize(root.join("work")).unwrap();
        let folder = claude_trace::session_directory(work.to_str().unwrap());
        fs::create_dir(root.join("projects").join(folder)).unwrap();
        let add = |path: &Path, text: &str| {
            let mut file = (File::options().append(true).create(true))
                .open(path)
                .unwrap();
            file.write_all(format!("{}\n", said(text)).as_bytes())
                .unwrap();
        };
        let former = root.join("projects/former");
        let session = former.join(format!("{ID}.acp.jsonl"));
        add(&session, "before");
        let files = SessionFiles {
            directory: former.as_os_str().as_bytes().to_vec(),
            format: SessionFormat::Claude,
        };
        let argv = ["claude", "-p", "--resume", ID, "--", "Go."];
        let follower = session_follower(
            &files,
            work.as_os_str().as_bytes(),
            &argv.map(|argument| argument.as_bytes().to_vec()),
        );
        // The harness reads the session, and adds to it before the guest looks.
        // The write goes through a link elsewhere, which hides it from the
        // watch, as if the kernel had yet to tell of it.
        fs::read(&session).unwrap();
        let elsewhere = root.join("elsewhere/session");
        fs::hard_link(&session, &elsewhere).unwrap();
        add(&elsewhere, "first");
        let other = "7fcfb75c-1296-44b4-819a-93aed013361c.acp.jsonl";
        add(&former.join(other), "looked");
        let (ended, running) = io::pipe().unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        (follower.unwrap()).follow(ended, move |message| sent.send(message).is_ok());
        let acp = |text: &str| ToHost::Acp(said(text).into_bytes());
        // By then the guest has acted on that read too, unless the kernel told
        // of it late, which a program that another test starts can cause.
        assert_eq!(received.recv().unwrap(), acp("looked"));
        add(&session, "second");
        drop(running);
        let rest: Vec<ToHost> = received.iter().collect();
        assert_eq!(rest, [acp("first"), acp("second")]);
        fs::remove_dir_all(&root).unwrap();
    }
}
