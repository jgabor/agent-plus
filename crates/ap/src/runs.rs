//! A run's processes, and the socket `ap run` talks to them over.
//!
//! `ap run` records the run in the store, and starts two processes:
//!
//! - The cleanup process removes the run's socket once `ap run` and the run
//!   process have both exited. Each holds the write end of the pipe it reads,
//!   so it reads the end of the pipe only then. It starts before the socket
//!   exists, so no way out of `ap run` leaves the socket behind. It has a
//!   process group of its own, so that nothing the terminal sends reaches
//!   it.
//! - The run process holds the VM, and is confined as `ap boot` is. Its
//!   parent's death kills it, so the VM stops when `ap run` exits, for any
//!   reason. Once confined it can only write, so it can't remove its socket
//!   itself. It stays in the process group of `ap run`, as the share servers
//!   and the network process do, so that job control pauses the whole run
//!   with `ap run`. Each of them ignores the signals that the terminal's
//!   keys and its hangup send, which reach `ap run` too, and end the run
//!   with it.
//!
//! Between the two, `ap run` binds the run's socket, `<name>.sock`, in the
//! runtime directory, and keeps it until it exits. The store's own runtime
//! directory holds it or a link to it, and each command looks for it there,
//! so none depends on its own `XDG_RUNTIME_DIR`. `ap run` talks to the run
//! process over a socket pair of its own, and sends your keys over another,
//! so that a harness that doesn't read them holds back only them.
//!
//! A run with shares has a share server too, or two, which `ap run` starts
//! with the roots it opened: one for the `rw` shares, and one for the
//! others. The run process inherits the VMM's end of each server's socket,
//! and the only one, so each server ends with it, once it has answered what
//! the run process sent.
//!
//! The run process, the share servers, and the network process each read
//! what the guest sends, so none of them holds your terminal. Each one's
//! standard error is a pipe that `ap run` reads, and [`Said`] shows what
//! they say a line at a time, as [`agentfile::printable`] escapes it.
//!
//! `ap run` locks the run's record before it starts the share servers, which
//! makes the run active. The lock belongs to what it opened, and the run
//! process and the share server that keeps pending changes, the one that
//! isn't for `rw` shares, each hold a copy until they exit. So the run
//! stays active until both have, and none of its changes is still to come.
//! `ap run` waits for every share server before it exits. What `ap run`
//! locked only reads, so code that the guest got running in the run process
//! or a share server can't write to the record.
//!
//! `ap run` sends the layers and how to start the harness. For a harness in
//! a terminal, it then sends what you type and the terminal's new sizes, on
//! the other pair. The run process sends the harness's output, unfiltered,
//! then how the run ended. Each message is a tag byte, a body length as a
//! little-endian `u32`, and the body. Once the VM is off, the run process
//! also writes a byte back on the other pair, where no output that `ap run`
//! hasn't read yet can hold it back.
//!
//! A session's run starts the same way, from the session process that
//! [`crate::session`] describes, in place of `ap run`. It sends the
//! session's ACP messages for the harness, each in a message of its own, on
//! the pair that a terminal's keys take, and the run process sends back each
//! of the harness's, before how the run ended.
//!
//! Each `ap exec` connects to the run's socket, sends the command, then its
//! input, and reads the command's output and status, as `ap run` reads the
//! harness's. The run process is confined, so it can't take a connection of
//! its own: [`Execs`] in `ap run` takes each one, and passes its messages on
//! to the run process with the id it gave it. Each command has a window
//! both ways, so one whose `ap exec` doesn't keep up holds back only itself.
//! The callback of a sign-in that you said yes to takes the same way, with
//! an id of its own: `ap run` binds it, and [`Execs::forward_one`] passes
//! its one connection's bytes on, in place of a command's. Each connection
//! to a `PORT` that `ap run` bound takes it too, through
//! [`Execs::forward_all`].
//!
//! A program in the guest that calls an agent, as SPEC.md's `Agents calling
//! agents` says, reaches the VMM, which reports the call with an id of its
//! own. The run process sends it to `ap run`, and passes the answer that
//! comes back with that id on to the guest. A chain's first run answers it
//! with [`control::calls`], and a called run, which is a session's, sends
//! it on to its client, so that the first run of its chain answers it too.
//!
//! `ap stop` connects to the run's socket too, and sends a stop. `ap run`
//! passes it on to the run process, which asks the guest to send the harness
//! `SIGTERM`. A guest that is still booting gets it once it is up. If the run
//! hasn't ended [`GRACE`] later, or the guest isn't up [`BOOT`] after the
//! stop, the run process exits at once with [`KILLED`], which powers the VM
//! off, and reports nothing, so that no write can hold it back.
//! `ap run` holds the connection until it exits itself, after the run
//! process, so `ap stop` reads its end once the VM has stopped. From the
//! stop on, the terminal's job control no longer suspends `ap run`, so it
//! gets that far even from the background of its terminal. `ap stop`
//! resumes `ap run` alone, so `ap run` resumes the run's other processes,
//! every [`RESUME_EVERY`] while it holds the connection: a thread of `ap
//! run` that found job control not yet ignored can still suspend its whole
//! job after the first time. Once the VM is off, `ap run` also gives up on
//! what reads its output, if a write there blocks for a second, as
//! [`output::give_up_on_readers`] says, so that a reader that is paused, or
//! hangs, doesn't hold back its exit. The run process then hands over the
//! rest of the output, for the run's log, and how the run ended.
//!
//! `ap attach` connects too, and asks to attach. `ap run` sends it what it
//! shows of the run's output from then on, and passes its keys to the
//! harness. For an interactive run, `ap run` keeps the harness's screen, and
//! the modes that the harness has set, as your terminal has them, from that
//! output and your terminal's sizes, and an `ap attach` gets them first,
//! drawn again, and filtered as the output is. `ap attach --gui` asks for
//! the run's screen too, which comes with the answer as descriptors, a
//! screen of the desktop's own for one more window. `ap run` reads what that
//! window sends as strictly as the run process would, and passes it on.
//!
//! `ap mcp` connects too, and asks whether an app may drive the desktop.
//! `ap run` holds that connection until it exits itself, so `ap mcp` reads
//! its end once the run has ended. Each tool that the app calls takes a
//! connection of its own, in place of an `ap exec`'s command, to the
//! guest's init, so a tool holds back only itself, and hanging up on it
//! cancels it.
//!
//! `ap run` writes what it shows of the run's output to the run's log, in the
//! same messages the run process sends it, and `ap logs` reads them back.
//! The run's network decisions are a stream of their own in the same log,
//! each one message, so they are deleted with it.
//! Once the run process has exited, `ap run` adds the status it exits with
//! to the run's record, which `ap ps -a` shows. A run can be no longer
//! active before then, so for that moment, or while something stops `ap
//! run` alone, its record holds no status.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::num::NonZeroU16;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(target_os = "macos")]
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::symlink;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use guest::protocol::{
    Call, Driver, Exec, MAX_ACP, MAX_KEYMAP, MAX_OUTPUT, ProtocolError, Size, Start, ToGuest,
    ToHost, Tool,
};

use vmm::gpu::Shared;
use vmm::input::{Event as InputEvent, Kind};

use crate::boot::{self, Desktop, EXEC_WINDOW, Error, FromGuest, Input, Layer, Report, Shares};
use crate::filter::Filter;
use crate::output;
use crate::terminal::Terminal;

/// The `argv[0]` that starts `ap` as a run process.
pub const RUN_PROCESS: &str = "ap-run-process";
/// The run process's seventh argument when the agent may call an agent.
pub const CALLS: &str = "calls";
/// The `argv[0]` that starts `ap` as a run's cleanup process.
pub const CLEANUP: &str = "ap-run-cleanup";

/// How long a run may run. A headless run ends with its harness, so this
/// only stops one that never does. Time that job control keeps the run
/// suspended doesn't count, as [`vmm::deadline`] says.
pub const TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// The largest body either side reads, but for a harness's ACP message.
const MAX_BODY: usize = 1 << 20;

/// The most bytes that the request to start a harness takes, as
/// [`request_size`] counts them. The run's certificate authority joins the
/// request later, and this leaves room for it in the guest's frame.
pub const LONGEST_REQUEST: usize = guest::protocol::MAX_BODY - crate::network::LONGEST_AUTHORITY;

const LAYER: u8 = 1;
const START: u8 = 2;
const STDOUT: u8 = 3;
const STDERR: u8 = 4;
pub(crate) const EXITED: u8 = 5;
pub(crate) const FAILED: u8 = 6;
const INPUT: u8 = 7;
const RESIZE: u8 = 8;
/// An `ap exec`'s command, or what takes its place.
const EXEC: u8 = 9;
const END_OF_INPUT: u8 = 10;
/// A message for or from the `ap exec` whose id leads the body.
const FOR_EXEC: u8 = 11;
/// `ap exec` has written one more message of its command's output.
const TAKEN: u8 = 12;
/// `ap exec` is gone.
const HUNG_UP: u8 = 13;
/// The guest has taken one more message for the command.
const TOOK: u8 = 14;
/// `ap stop` asks for the run to stop.
pub(crate) const STOP: u8 = 15;
/// A network decision, which only a run's log holds.
const DECISION: u8 = 16;
/// A program in the guest asks to open a URL.
const OPEN: u8 = 17;
/// A window asks to open the desktop's display.
const DISPLAY: u8 = 18;
/// Events from a window for the desktop's keyboard or pointer.
const EVENTS: u8 = 19;
/// The keymap of your keyboard layout, from a window, for the desktop.
const KEYMAP: u8 = 20;
/// `ap attach` asks for the run's output, an interactive run's keys, and,
/// with `--gui`, the run's screen.
const ATTACH: u8 = 21;
/// `ap run` has taken an `ap attach` or an `ap mcp`, and says whether the run
/// is interactive. The run's screen comes with it, for an `ap attach --gui`.
const ATTACHED: u8 = 22;
/// The layout of your keymap that you selected, and your locks, from a
/// window, for the desktop.
const LAYOUT: u8 = 23;
/// One of a harness's ACP messages, as long as [`MAX_ACP`].
pub(crate) const ACP: u8 = 24;
/// A session's run has started, as [`crate::session`] says.
pub(crate) const STARTED: u8 = 25;
/// `ap run` would refuse the session, for the reason in the body.
pub(crate) const REFUSED: u8 = 26;
/// A program in the guest calls an agent: the call's id, as a
/// little-endian `u32`, then the guest's frame of the call, or nothing once
/// the guest gave up on that call.
const CALL: u8 = 27;
/// The answer to a call of an agent: the call's id, as [`CALL`] has it,
/// then the frames that answer it.
pub(crate) const ANSWER: u8 = 28;
/// The model that a session's harness reported as the session started.
const MODEL: u8 = 29;
/// The guest left out something of the harness's session file.
const LEFT_OUT: u8 = 30;
/// `ap mcp` asks to drive the run's desktop.
const DRIVE: u8 = 31;

/// How long `ap run` waits for the one connection to a sign-in's callback,
/// by **Sign-in** under SPEC.md's Run section.
pub const CALLBACK_WAIT: Duration = Duration::from_secs(5 * 60);

/// How long the run's socket, a `PORT`'s forward, and `ap api`'s socket each
/// wait after they fail to take a connection for a reason that isn't the
/// connection's own, such as a full table of files, before they try again, so
/// that the failure doesn't spin them.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// How often a stop resumes what job control can suspend again while it
/// waits: `ap stop` resumes the run's `ap run`, and `ap run` the run's other
/// processes.
pub const RESUME_EVERY: Duration = Duration::from_millis(10);

/// How long a harness has to exit after `SIGTERM`, before `ap stop` powers
/// the VM off.
const GRACE: Duration = Duration::from_secs(10);
/// How long a guest that isn't up yet when `ap stop` reaches its run has to
/// come up, before `ap stop` powers the VM off: far past the slowest boot
/// seen. A run that still downloads the kernel can run out of it too.
const BOOT: Duration = Duration::from_secs(60);
/// The status the run process exits with when `ap stop` powers the VM off,
/// and `ap run` too, as if the harness had been sent `SIGKILL`. No other
/// way out of the run process exits with it without reporting the end.
pub const KILLED: u8 = 128 + 9;

/// The status `ap exec` and `ap attach` exit with when `ap` fails.
pub const FAILED_STATUS: u8 = 125;

/// The directory that `ap run` and `ap api` bind their sockets in: `ap` in
/// `XDG_RUNTIME_DIR`, or, if that isn't an absolute path, `runtime` in the
/// store.
pub fn runtime_dir(xdg_runtime_dir: Option<&OsStr>, store_root: &Path) -> PathBuf {
    match xdg_runtime_dir.map(Path::new) {
        Some(dir) if dir.is_absolute() => dir.join("ap"),
        _ => found_dir(store_root),
    }
}

/// The directory in the store where each command finds the sockets of
/// active runs. A run whose socket is bound elsewhere has a link to it here,
/// because a command's own `XDG_RUNTIME_DIR` can differ from the run's.
pub fn found_dir(store_root: &Path) -> PathBuf {
    store_root.join("runtime")
}

/// What [`bind`] makes for the run with this name: its socket in `dir`, and
/// where each command finds it, which is the same path when `dir` is
/// [`found_dir`].
pub fn socket_paths(dir: &Path, store_root: &Path, run: &str) -> [PathBuf; 2] {
    let name = socket_name(run);
    [dir.join(&name), found_dir(store_root).join(&name)]
}

/// Binds the socket of the run with this name in `dir`, which
/// [`runtime_dir`] gives, and makes it one that [`connect`] finds.
pub fn bind(dir: &Path, store_root: &Path, run: &str) -> io::Result<UnixListener> {
    let at = |path: &Path| {
        let path = path.display().to_string();
        move |error: io::Error| io::Error::new(error.kind(), format!("{path}: {error}"))
    };
    let found = found_dir(store_root);
    for dir in [dir, &found] {
        ::store::create_private_dir(dir).map_err(at(dir))?;
    }
    let [socket, link] = socket_paths(dir, store_root, run);
    let opened = File::open(dir).map_err(at(dir))?;
    let listener = short_path(&opened, &socket_name(run))
        .and_then(UnixListener::bind)
        .map_err(at(&socket))?;
    // One can be a link to the other, and then holds the socket already.
    if dir.canonicalize().map_err(at(dir))? != found.canonicalize().map_err(at(&found))? {
        symlink(&socket, &link).map_err(at(&link))?;
    }
    Ok(listener)
}

/// Connects to the socket of the active run with this name.
pub fn connect(store_root: &Path, run: &str) -> io::Result<UnixStream> {
    // The path names the open directory, so it must stay open.
    let opened = File::open(found_dir(store_root))?;
    UnixStream::connect(short_path(&opened, &socket_name(run))?)
}

/// The name of the socket of the run with this name.
fn socket_name(run: &str) -> String {
    format!("{run}.sock")
}

/// A path to `name` in the open directory `dir` that is short whatever the
/// directory's own path is, because a socket's path must fit in 108 bytes.
#[cfg(target_os = "linux")]
pub fn short_path(dir: &File, name: &str) -> io::Result<PathBuf> {
    Ok(format!("/proc/self/fd/{}/{name}", dir.as_raw_fd()).into())
}

/// A path to `name` in the open directory `dir` that is short whatever the
/// directory's own path is, because a socket's path must fit in 104 bytes.
/// macOS finds a file there by the numbers of its volume and its inode.
#[cfg(target_os = "macos")]
pub fn short_path(dir: &File, name: &str) -> io::Result<PathBuf> {
    let found = dir.metadata()?;
    Ok(format!("/.vol/{}/{}/{name}", found.dev(), found.ino()).into())
}

/// One of the layers `ap run` sends: its digest, and the instruction that
/// made it, which names it in an error.
pub struct LayerName {
    pub digest: String,
    pub instruction: String,
}

/// How a run ended, as the run process reports it.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    /// The harness exited with this status.
    Exited(u8),
    /// `ap` failed, and exits with this status.
    Failed(u8, String),
}

/// What `ap run` reads from the run process, and `ap exec` from `ap run`.
#[derive(Debug, PartialEq, Eq)]
pub enum FromRun {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    End(End),
    /// A message for the `ap exec` with this id: its tag and its body.
    ForExec(u32, u8, Vec<u8>),
    /// A program in the guest asks to open this URL, which `ap run` checks.
    Open(Vec<u8>),
    /// `ap run` has taken an `ap attach` or an `ap mcp`, and says whether the
    /// run is interactive. It is the first thing that either reads.
    Attached(bool),
    /// One of the harness's ACP messages: of its session, or in any other
    /// run, one that the guest read in the harness's session file.
    Acp(Vec<u8>),
    /// The guest left out something of that file, because it doesn't know
    /// what it is or can't read it.
    LeftOut,
    /// A program in the guest calls an agent, as the call with this id,
    /// whose answer [`send_answer`] sends, or with `None`, gave up on that
    /// call. The guest chose every byte of the call.
    Call(u32, Option<Call>),
    /// The model that a session's harness reported as the session started.
    /// The guest chose every byte.
    Model(Vec<u8>),
}

/// What a run's log holds.
#[derive(Debug, PartialEq, Eq)]
pub enum Logged {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    /// A network decision: when, in nanoseconds since the Unix epoch, and
    /// its line, without the time.
    Decision(u64, String),
}

/// What a [`Log`] appends to: a file, or in a test, one whose disk fills.
pub trait Append: Write {
    /// Cuts off everything after the first `len` bytes.
    fn cut(&mut self, len: u64) -> io::Result<()>;
}

impl Append for File {
    fn cut(&mut self, len: u64) -> io::Result<()> {
        self.set_len(len)
    }
}

/// A run's log, which `ap run` writes from several threads, each through a
/// clone of its own. The log holds all of a write or none of it.
pub struct Log<F = File>(Arc<Mutex<Appended<F>>>);

struct Appended<F> {
    file: F,
    /// How long the file is up to the end of the last write it took whole.
    whole: u64,
    /// Whether a write since may have left a part of itself.
    cut_short: bool,
}

impl<F: Append> Appended<F> {
    /// Cuts off what a write that failed left.
    fn mend(&mut self) -> io::Result<()> {
        if self.cut_short {
            self.file.cut(self.whole)?;
            self.cut_short = false;
        }
        Ok(())
    }
}

impl Log {
    /// The log in `file`, which appends, and which nothing else writes to.
    pub fn new(file: File) -> io::Result<Log> {
        let whole = file.metadata()?.len();
        Ok(Log::after(file, whole))
    }
}

impl<F> Log<F> {
    fn after(file: F, whole: u64) -> Log<F> {
        Log(Arc::new(Mutex::new(Appended {
            file,
            whole,
            cut_short: false,
        })))
    }
}

impl<F> Clone for Log<F> {
    fn clone(&self) -> Log<F> {
        Log(Arc::clone(&self.0))
    }
}

impl<F: Append> Write for Log<F> {
    /// Takes all of `bytes`, or fails. If what a failed write left can't be
    /// cut off, nothing may follow it, so each later write tries again first.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        log.mend()?;
        log.cut_short = true;
        if let Err(error) = log.file.write_all(bytes) {
            let _ = log.mend();
            return Err(error);
        }
        log.cut_short = false;
        log.whole += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Adds output that `ap run` showed, on standard error if `stderr`, to the
/// run's log, in messages no longer than [`read_log`] reads. It is one
/// write, so a [`Log`] holds all of it or none, with nothing between them.
pub fn write_log(log: &mut impl Write, stderr: bool, bytes: &[u8]) -> io::Result<()> {
    let mut message = Vec::new();
    push_output(&mut message, stderr, bytes);
    log.write_all(&message)
}

/// Adds output in frames no longer than either side reads. A string that the
/// filter held until it was whole can take more than one.
fn push_output(message: &mut Vec<u8>, stderr: bool, bytes: &[u8]) {
    for part in bytes.chunks(MAX_BODY) {
        push_frame(message, if stderr { STDERR } else { STDOUT }, part);
    }
}

/// Adds a network decision, made `at` nanoseconds since the Unix epoch, to
/// the run's log, in one write as [`write_log`] does.
pub fn write_decision(log: &mut impl Write, at: u64, line: &str) -> io::Result<()> {
    let mut message = Vec::new();
    push_frame(
        &mut message,
        DECISION,
        &[&at.to_le_bytes()[..], line.as_bytes()].concat(),
    );
    log.write_all(&message)
}

/// Reads the next part of a run's log. The end of the log is `None`, and
/// so is a message cut short, which a run still writing may have left.
pub fn read_log(log: &mut impl Read) -> io::Result<Option<Logged>> {
    match read_frame(log) {
        Ok(Some((STDOUT, body))) => Ok(Some(Logged::Stdout(body))),
        Ok(Some((STDERR, body))) => Ok(Some(Logged::Stderr(body))),
        Ok(Some((DECISION, body))) => {
            let (at, line) = body.split_at_checked(8).ok_or_else(bad_message)?;
            let line = String::from_utf8(line.to_vec()).map_err(|_| bad_message())?;
            Ok(Some(Logged::Decision(
                u64::from_le_bytes(at.try_into().unwrap()),
                line,
            )))
        }
        Ok(None) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Ok(Some(_)) => Err(bad_message()),
        Err(error) => Err(error),
    }
}

/// The bytes that the guest's request to start this harness takes, even if
/// they are too many to send.
pub fn request_size(run: (Start, Option<Driver>)) -> io::Result<usize> {
    let mut frame = Vec::new();
    match boot::request(run).write(&mut frame) {
        // The frame's length comes before what it holds.
        Ok(()) => Ok(frame.len() - size_of::<u32>()),
        Err(ProtocolError::TooLarge(size)) => Ok(size),
        Err(error) => Err(unsendable(error)),
    }
}

fn unsendable(error: ProtocolError) -> io::Error {
    io::Error::other(format!("can't send the run: {error:?}"))
}

/// Sends the run process what to run: the harness that `start` says, in a
/// session that `driver` runs if it has one.
pub fn send_request(
    stream: &mut impl Write,
    layers: &[LayerName],
    (start, driver): (Start, Option<Driver>),
) -> io::Result<()> {
    let mut message = Vec::new();
    for layer in layers {
        let body = format!("{} {}", layer.digest, layer.instruction);
        push_frame(&mut message, LAYER, body.as_bytes());
    }
    let request = crate::boot::request((start, driver));
    let mut start_frame = Vec::new();
    request.write(&mut start_frame).map_err(unsendable)?;
    push_frame(&mut message, START, &start_frame);
    stream.write_all(&message)
}

/// Sends the run process a request to open the desktop's display, which
/// starts the desktop if it isn't running.
pub fn send_open_display(stream: &mut impl Write) -> io::Result<()> {
    let mut message = Vec::new();
    push_frame(&mut message, DISPLAY, &[]);
    stream.write_all(&message)
}

/// Sends the run process your keyboard layout's keymap for the desktop, as
/// [`Input::keymap`] takes it.
pub fn send_keymap(stream: &mut impl Write, keymap: &[u8]) -> io::Result<()> {
    let mut message = Vec::new();
    push_frame(&mut message, KEYMAP, keymap);
    stream.write_all(&message)
}

/// Sends the run process the layout at `index` of your keymap that you
/// selected, and the mask of your `locked` modifiers, for the desktop, as
/// [`Input::select_layout`] takes them.
pub fn send_layout(stream: &mut impl Write, index: u32, locked: u32) -> io::Result<()> {
    let mut message = Vec::new();
    let body = [index.to_le_bytes(), locked.to_le_bytes()];
    push_frame(&mut message, LAYOUT, body.as_flattened());
    stream.write_all(&message)
}

/// The layout's index and the mask in `body`, as [`send_layout`] writes them,
/// or `None` when it holds anything else.
fn read_layout(body: &[u8]) -> Option<(u32, u32)> {
    let (numbers, []) = body.as_chunks::<4>() else {
        return None;
    };
    let [index, locked] = *numbers else {
        return None;
    };
    Some((u32::from_le_bytes(index), u32::from_le_bytes(locked)))
}

/// Sends the run process `events` for the desktop's keyboard or pointer,
/// which reports them as one: a byte for the device, then each event as
/// [`InputEvent::to_bytes`] writes it.
pub fn send_events(stream: &mut impl Write, device: Kind, events: &[InputEvent]) -> io::Result<()> {
    let mut body = vec![match device {
        Kind::Keyboard => 0,
        Kind::Pointer => 1,
    }];
    for event in events {
        body.extend_from_slice(&event.to_bytes());
    }
    let mut message = Vec::new();
    push_frame(&mut message, EVENTS, &body);
    stream.write_all(&message)
}

/// The device and the events of an [`EVENTS`] body, as [`send_events`]
/// writes them, or `None` for one it doesn't.
fn read_events(body: &[u8]) -> Option<(Kind, Vec<InputEvent>)> {
    let (device, events) = body.split_first()?;
    let device = match device {
        0 => Kind::Keyboard,
        1 => Kind::Pointer,
        _ => return None,
    };
    let (events, []) = events.as_chunks::<{ InputEvent::BYTES }>() else {
        return None;
    };
    let events = events
        .iter()
        .map(|&bytes| InputEvent::from_bytes(bytes))
        .collect();
    Some((device, events))
}

/// Sends the run process what you typed, for the harness's terminal.
pub fn send_input(stream: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let mut message = Vec::new();
    push_frame(&mut message, INPUT, bytes);
    stream.write_all(&message)
}

/// Sends the run process the new size of your terminal.
pub fn send_resize(stream: &mut impl Write, size: Size) -> io::Result<()> {
    let mut body = size.rows.to_le_bytes().to_vec();
    body.extend_from_slice(&size.columns.to_le_bytes());
    let mut message = Vec::new();
    push_frame(&mut message, RESIZE, &body);
    stream.write_all(&message)
}

/// Sends `ap run` the command `ap exec` runs. What you type, and your
/// terminal's sizes, follow as [`send_input`] and [`send_resize`] send them
/// to the run process.
pub fn send_exec(stream: &mut impl Write, exec: Exec) -> io::Result<()> {
    send_start(stream, &ToGuest::Exec(exec))
        .map_err(|error| io::Error::other(format!("can't send the command: {error}")))
}

/// Sends `ap run` a computer-use tool that an app called, whose answer
/// comes back as a command's output, as [`guest::mcp::app_answer`] reads it.
pub fn send_tool(stream: &mut impl Write, tool: &Tool) -> io::Result<()> {
    send_start(stream, &ToGuest::Tool(tool.clone()))
}

/// Sends `ap run` what the guest is to start, in an [`EXEC`] frame.
fn send_start(stream: &mut impl Write, start: &ToGuest) -> io::Result<()> {
    let mut body = Vec::new();
    start.write(&mut body).map_err(|error| match error {
        ProtocolError::Io(error) => error,
        ProtocolError::TooLarge(size) => io::Error::other(format!("{size} bytes are too many")),
        error => io::Error::other(format!("{error:?}")),
    })?;
    let mut message = Vec::new();
    push_frame(&mut message, EXEC, &body);
    stream.write_all(&message)
}

/// Asks `ap run` whether an app may drive the run's desktop. It answers with
/// [`FromRun::Attached`], or with why not, and then holds `stream` until it
/// exits.
pub fn send_drive(stream: &mut impl Write) -> io::Result<()> {
    let mut message = Vec::new();
    push_frame(&mut message, DRIVE, &[]);
    stream.write_all(&message)
}

/// Sends a request to stop the run: to `ap run` from `ap stop`, or to a
/// session's process from its client.
pub fn send_stop(stream: &mut impl Write) -> io::Result<()> {
    let mut message = Vec::new();
    push_frame(&mut message, STOP, &[]);
    stream.write_all(&message)
}

/// Sends one ACP message for a session's harness: to the run process, on
/// the pair that a terminal's keys take, or to the session's process from
/// its client.
pub fn send_acp(stream: &mut impl Write, message: &[u8]) -> io::Result<()> {
    let mut frame = Vec::new();
    push_frame(&mut frame, ACP, message);
    stream.write_all(&frame)
}

/// Sends the answer to the call of an agent that has this id, the frames
/// that the guest gets: to the run process, or to a session's process from
/// its client.
pub fn send_answer(stream: &mut impl Write, id: u32, frames: &[u8]) -> io::Result<()> {
    let mut frame = Vec::new();
    push_frame(
        &mut frame,
        ANSWER,
        &[&id.to_le_bytes()[..], frames].concat(),
    );
    stream.write_all(&frame)
}

/// The id and the frames of an [`ANSWER`]'s body.
pub(crate) fn read_answer(body: &[u8]) -> Option<(u32, &[u8])> {
    let (id, frames) = body.split_first_chunk::<4>()?;
    Some((u32::from_le_bytes(*id), frames))
}

/// Sends `ap run` a request to attach to the run, and with `gui`, for the
/// run's screen.
pub fn send_attach(stream: &mut impl Write, gui: bool) -> io::Result<()> {
    let mut message = Vec::new();
    push_frame(&mut message, ATTACH, &[gui.into()]);
    stream.write_all(&message)
}

/// Sends `ap attach` the answer to its attach, as [`send_to_exec`] sends
/// [`FromRun::Attached`], with `screen`, the file and the stream of a
/// window's screen, for one that asked for it. They come with the message,
/// as [`read_attached`] reads them.
pub fn send_attached(
    stream: &UnixStream,
    interactive: bool,
    screen: Option<[OwnedFd; 2]>,
) -> io::Result<()> {
    let mut frame = Vec::new();
    push_frame(&mut frame, ATTACHED, &[interactive.into()]);
    let Some(screen) = screen else {
        return (&*stream).write_all(&frame);
    };
    let sent = send_with(stream, &frame, &screen)?;
    // The descriptors came with the first byte.
    (&*stream).write_all(&frame[sent..])
}

/// Sends what it can of `bytes` on `stream`, with `files`, and returns how
/// much it sent.
#[cfg(target_os = "linux")]
fn send_with(stream: &UnixStream, bytes: &[u8], files: &[OwnedFd; 2]) -> io::Result<usize> {
    let files = files.each_ref().map(AsRawFd::as_raw_fd);
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // Room for two descriptors, aligned as a `struct cmsghdr`.
    let mut control = [0u64; 3];
    // SAFETY: an all-zero `struct msghdr` names nothing.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    // SAFETY: these macros only compute sizes and offsets, within
    // `control`, which has room for them.
    unsafe {
        message.msg_controllen = libc::CMSG_SPACE(size_of_val(&files) as u32) as _;
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size_of_val(&files) as u32) as _;
        libc::CMSG_DATA(header)
            .cast::<[libc::c_int; 2]>()
            .write_unaligned(files);
    }
    loop {
        // SAFETY: `message` and all it points to outlive the call, and
        // `iov` only reads `bytes`.
        let sent = unsafe { libc::sendmsg(stream.as_raw_fd(), &message, libc::MSG_NOSIGNAL) };
        match usize::try_from(sent) {
            Ok(sent) => return Ok(sent),
            Err(_) if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(io::Error::last_os_error()),
        }
    }
}

/// No window opens on macOS yet, so nothing sends one a screen.
#[cfg(not(target_os = "linux"))]
fn send_with(_stream: &UnixStream, _bytes: &[u8], _files: &[OwnedFd; 2]) -> io::Result<usize> {
    Err(crate::not_on_macos())
}

/// Reads `ap run`'s answer to an attach, as [`read_from_run`] reads it, and
/// the descriptors that came with it, as [`send_attached`] sends them. Each
/// one comes with the CLOEXEC flag.
#[cfg(target_os = "linux")]
pub fn read_attached(stream: &UnixStream) -> io::Result<Option<(FromRun, Vec<OwnedFd>)>> {
    let mut tag = [0u8];
    let mut iov = libc::iovec {
        iov_base: tag.as_mut_ptr().cast(),
        iov_len: tag.len(),
    };
    // Room for four descriptors, so that more than two are seen, and
    // refused.
    let mut control = [0u64; 4];
    // SAFETY: an all-zero `struct msghdr` names nothing.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = size_of_val(&control) as _;
    let read = loop {
        // SAFETY: `message` and all it points to outlive the call.
        let read =
            unsafe { libc::recvmsg(stream.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC) };
        match usize::try_from(read) {
            Ok(read) => break read,
            Err(_) if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(io::Error::last_os_error()),
        }
    };
    let mut files = Vec::new();
    // SAFETY: the kernel filled `control` as far as `msg_controllen` says,
    // and these macros walk only that.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(header).cast::<libc::c_int>();
                let room = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                for at in 0..room / size_of::<libc::c_int>() {
                    // SAFETY: the kernel made this descriptor for this
                    // process, and nothing else owns it.
                    files.push(OwnedFd::from_raw_fd(data.add(at).read_unaligned()));
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    if message.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(bad_message());
    }
    if read == 0 {
        return Ok(None);
    }
    let (tag, body) = read_body(tag[0], &mut &*stream)?;
    Ok(Some((from_run(tag, body)?, files)))
}

/// Sends `ap run` the end of the command's input.
pub fn send_end_of_input(stream: &mut impl Write) -> io::Result<()> {
    let mut message = Vec::new();
    push_frame(&mut message, END_OF_INPUT, &[]);
    stream.write_all(&message)
}

/// What `ap exec` sends `ap run`.
#[derive(Debug, PartialEq, Eq)]
pub enum FromExec {
    Exec(Exec),
    /// From `ap mcp`, in place of a command.
    Tool(Tool),
    /// From `ap mcp`, which asks to drive the run's desktop, and sends
    /// nothing after it.
    Drive,
    Input(Vec<u8>),
    EndOfInput,
    Resize(Size),
    /// From `ap stop`, not `ap exec`.
    Stop,
    /// From `ap attach`, which asks for the run's screen if it holds true,
    /// and sends only [`FromExec::Input`] after it, and what its window
    /// sends the desktop once it has the screen.
    Attach(bool),
    /// From `ap attach`'s window, which asks to open the desktop's display.
    OpenDisplay,
    /// The keymap of your keyboard layout, from `ap attach`'s window, of at
    /// most [`MAX_KEYMAP`] bytes.
    Keymap(Vec<u8>),
    /// The layout of your keymap that you selected, and the mask of your
    /// locked modifiers, from `ap attach`'s window.
    Layout(u32, u32),
    /// Events from `ap attach`'s window for the desktop's keyboard or
    /// pointer.
    Events(Kind, Vec<InputEvent>),
}

/// Reads what `ap exec` sends next. The end of the stream is `None`.
pub fn read_from_exec(stream: &mut impl Read) -> io::Result<Option<FromExec>> {
    let Some((tag, body)) = read_frame(stream)? else {
        return Ok(None);
    };
    Ok(Some(match (tag, body.as_slice()) {
        (EXEC, _) => match ToGuest::read(&mut body.as_slice()) {
            Ok(Some(ToGuest::Exec(exec))) => FromExec::Exec(exec),
            Ok(Some(ToGuest::Tool(tool))) => FromExec::Tool(tool),
            _ => return Err(bad_message()),
        },
        (DRIVE, []) => FromExec::Drive,
        // What doesn't fit in one message to the guest is refused here.
        (INPUT, _) if body.len() <= MAX_OUTPUT => FromExec::Input(body),
        (END_OF_INPUT, []) => FromExec::EndOfInput,
        (RESIZE, [a, b, c, d]) => FromExec::Resize(Size {
            rows: u16::from_le_bytes([*a, *b]),
            columns: u16::from_le_bytes([*c, *d]),
        }),
        (STOP, []) => FromExec::Stop,
        (ATTACH, [gui @ (0 | 1)]) => FromExec::Attach(*gui == 1),
        (DISPLAY, []) => FromExec::OpenDisplay,
        // What the run process would refuse, and stop reading for, is
        // refused here.
        (KEYMAP, _) if body.len() <= MAX_KEYMAP => FromExec::Keymap(body),
        (LAYOUT, _) => match read_layout(&body) {
            Some((index, locked)) => FromExec::Layout(index, locked),
            None => return Err(bad_message()),
        },
        (EVENTS, _) => match read_events(&body) {
            Some((device, events)) => FromExec::Events(device, events),
            None => return Err(bad_message()),
        },
        _ => return Err(bad_message()),
    }))
}

/// Sends `ap exec` what its command did, `ap attach` what the run does, or
/// a session's client the harness's messages and how the run ended.
pub fn send_to_exec(stream: &mut impl Write, message: &FromRun) -> io::Result<()> {
    let mut frame = Vec::new();
    match message {
        FromRun::Stdout(bytes) => push_output(&mut frame, false, bytes),
        FromRun::Stderr(bytes) => push_output(&mut frame, true, bytes),
        FromRun::End(End::Exited(status)) => push_frame(&mut frame, EXITED, &[*status]),
        FromRun::End(End::Failed(status, reason)) => {
            push_frame(
                &mut frame,
                FAILED,
                &[&[*status], reason.as_bytes()].concat(),
            );
        }
        FromRun::Attached(interactive) => {
            push_frame(&mut frame, ATTACHED, &[(*interactive).into()])
        }
        FromRun::Acp(message) => push_frame(&mut frame, ACP, message),
        FromRun::Call(id, call) => push_call_frame(&mut frame, *id, call)?,
        FromRun::Model(model) => push_frame(&mut frame, MODEL, model),
        FromRun::ForExec(..) | FromRun::Open(_) | FromRun::LeftOut => return Err(bad_message()),
    }
    stream.write_all(&frame)
}

/// A [`CALL`] frame of the call with this id, which holds only the id once
/// the guest gave up on the call.
fn push_call_frame(message: &mut Vec<u8>, id: u32, call: &Option<Call>) -> io::Result<()> {
    let mut body = id.to_le_bytes().to_vec();
    if let Some(call) = call {
        ToHost::Call(call.clone())
            .write(&mut body)
            .map_err(|_| bad_message())?;
    }
    push_frame(message, CALL, &body);
    Ok(())
}

/// Reads what the run process sends next. The end of the stream before the
/// run ended is `None`. The reason a run failed for is for your terminal,
/// so [`agentfile::printable`] escapes it.
pub fn read_from_run(stream: &mut impl Read) -> io::Result<Option<FromRun>> {
    let Some((tag, body)) = read_frame(stream)? else {
        return Ok(None);
    };
    from_run(tag, body).map(Some)
}

/// The message that the run process sent in a frame of `tag` and `body`.
pub(crate) fn from_run(tag: u8, body: Vec<u8>) -> io::Result<FromRun> {
    Ok(match (tag, body.as_slice()) {
        (STDOUT, _) => FromRun::Stdout(body),
        (STDERR, _) => FromRun::Stderr(body),
        (EXITED, [status]) => FromRun::End(End::Exited(*status)),
        (FAILED, [status, message @ ..]) => {
            let reason = agentfile::printable(&String::from_utf8_lossy(message));
            FromRun::End(End::Failed(*status, reason))
        }
        (FOR_EXEC, [a, b, c, d, tag, rest @ ..]) => {
            FromRun::ForExec(u32::from_le_bytes([*a, *b, *c, *d]), *tag, rest.to_vec())
        }
        (OPEN, _) => FromRun::Open(body),
        (ATTACHED, [interactive @ (0 | 1)]) => FromRun::Attached(*interactive == 1),
        (ACP, _) => FromRun::Acp(body),
        (LEFT_OUT, []) => FromRun::LeftOut,
        (MODEL, _) => FromRun::Model(body),
        (CALL, [a, b, c, d, call @ ..]) => {
            let mut rest = call;
            let id = u32::from_le_bytes([*a, *b, *c, *d]);
            match ToHost::read(&mut rest) {
                Ok(None) => FromRun::Call(id, None),
                Ok(Some(ToHost::Call(read))) if rest.is_empty() => FromRun::Call(id, Some(read)),
                _ => return Err(bad_message()),
            }
        }
        _ => return Err(bad_message()),
    })
}

/// A frame for or from the `ap exec` with this id.
fn push_exec_frame(message: &mut Vec<u8>, id: u32, tag: u8, body: &[u8]) {
    push_frame(
        message,
        FOR_EXEC,
        &[&id.to_le_bytes()[..], &[tag], body].concat(),
    );
}

/// The `ap exec`s of a run, which `ap run` takes from the run's socket and
/// relays to the run process, and the `ap stop`s and `ap attach`es.
pub struct Execs {
    /// The stream to the run process, which `ap run` writes to as well.
    to_run: Arc<Mutex<UnixStream>>,
    clients: Mutex<BTreeMap<u32, Client>>,
    next: AtomicU32,
    /// The harness's interface, for an interactive run, and `None` for a
    /// headless one.
    interface: Option<Interface>,
    /// What each `ap attach --gui` gets of the run's screen.
    screens: ShareScreen,
    /// Readable once the VM is off, or the run process has exited.
    vm_off: UnixStream,
    /// Why no `ap mcp` can drive the run's desktop, if none can.
    driven: Result<(), String>,
    /// Each `ap attach` that still gets the run's output. Output reaches the
    /// harness's screen only under this lock too, so what an `ap attach`
    /// draws first and the output it gets from then on meet.
    attached: Mutex<Vec<Attached>>,
    /// A copy goes to the thread that writes to each `ap attach`, until the
    /// run has ended, and [`Execs::finish`] waits for them all to go.
    writing: Mutex<Option<mpsc::Sender<()>>>,
    written: Mutex<Receiver<()>>,
}

/// Tells the other end of `stream` why it gets nothing more, and hangs up.
fn refuse(mut stream: &UnixStream, reason: String) {
    let _ = send_to_exec(
        &mut stream,
        &FromRun::End(End::Failed(FAILED_STATUS, reason)),
    );
    let _ = stream.shutdown(Shutdown::Both);
}

/// Shares the run's screen with one more window: the file that holds it,
/// and the window's end of a stream of its own that says what changed, as
/// `window::Screen` has them. Or why the run shares none.
pub type ShareScreen = Box<dyn Fn() -> Result<[OwnedFd; 2], String> + Send + Sync>;

/// The interface of an interactive run's harness.
struct Interface {
    /// The stream your keys go to the run process on, which `ap run` writes
    /// to as well.
    keys: Arc<Mutex<UnixStream>>,
    /// Your terminal, as the harness's output has left it, with no
    /// scrollback.
    terminal: Mutex<Terminal>,
}

impl Interface {
    /// An interface in a terminal of `size`, with nothing on its screen yet,
    /// whose keys go to `keys`.
    fn new(keys: Arc<Mutex<UnixStream>>, size: Size) -> Interface {
        let (rows, columns) = dimensions(size);
        Interface {
            keys,
            terminal: Mutex::new(Terminal::new(rows, columns)),
        }
    }

    fn terminal(&self) -> MutexGuard<'_, Terminal> {
        self.terminal.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The rows and columns of a screen of `size`, at least one of each.
fn dimensions(size: Size) -> (NonZeroU16, NonZeroU16) {
    let at_least_one = |count| NonZeroU16::new(count).unwrap_or(NonZeroU16::MIN);
    (at_least_one(size.rows), at_least_one(size.columns))
}

/// One `ap attach`.
struct Attached {
    /// Output for the thread that writes to it.
    output: SyncSender<FromRun>,
    /// Whether it fell [`ATTACH_WINDOW`] messages behind, and was cut off.
    behind: Arc<AtomicBool>,
}

/// One `ap exec`.
struct Client {
    /// Output for the thread that writes to `ap exec`.
    output: mpsc::Sender<FromRun>,
    window: Arc<Window>,
}

/// How many messages of the run's output an `ap attach` may fall behind
/// before it is cut off, so that it never holds back the run.
const ATTACH_WINDOW: usize = 256;

/// How long `ap run` waits, once the run has ended, for each `ap attach` to
/// take the output it hasn't yet.
pub const ATTACH_WAIT: Duration = Duration::from_secs(5);

/// How many of an `ap exec`'s messages the guest hasn't taken.
#[derive(Default)]
struct Window {
    unsent: Mutex<(usize, bool)>,
    room: Condvar,
}

impl Window {
    fn lock(&self) -> MutexGuard<'_, (usize, bool)> {
        self.unsent.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for room for one more message. False once the command ended.
    fn take(&self) -> bool {
        let mut unsent = self.lock();
        while unsent.0 >= EXEC_WINDOW && !unsent.1 {
            unsent = self
                .room
                .wait(unsent)
                .unwrap_or_else(PoisonError::into_inner);
        }
        unsent.0 += 1;
        !unsent.1
    }

    fn give(&self) {
        let mut unsent = self.lock();
        unsent.0 = unsent.0.saturating_sub(1);
        self.room.notify_all();
    }

    fn close(&self) {
        self.lock().1 = true;
        self.room.notify_all();
    }
}

impl Execs {
    /// Takes each `ap exec` that connects to `listener`, on a thread of its
    /// own, for as long as this process lives. An interactive run passes
    /// the stream for its `keys`, which an `ap attach`'s keys go to as well,
    /// and the size of your terminal, which the harness's screen starts at.
    /// The run process writes to `vm_off`, which is the pair for the keys too,
    /// once the VM is off. Each `ap attach --gui` gets what `screens` shares,
    /// and each `ap mcp` drives the desktop, unless `driven` says why it can't.
    pub fn serve(
        listener: UnixListener,
        to_run: Arc<Mutex<UnixStream>>,
        keys: Option<(Arc<Mutex<UnixStream>>, Size)>,
        vm_off: UnixStream,
        screens: ShareScreen,
        driven: Result<(), String>,
    ) -> Arc<Execs> {
        let (writing, written) = mpsc::channel();
        let execs = Arc::new(Execs {
            to_run,
            clients: Mutex::new(BTreeMap::new()),
            next: AtomicU32::new(1),
            interface: keys.map(|(keys, size)| Interface::new(keys, size)),
            vm_off,
            screens,
            driven,
            attached: Mutex::new(Vec::new()),
            writing: Mutex::new(Some(writing)),
            written: Mutex::new(written),
        });
        let serving = Arc::clone(&execs);
        thread::spawn(move || {
            loop {
                let (stream, _) = accept_next(|| listener.accept(), pause_accepting);
                let execs = Arc::clone(&serving);
                thread::spawn(move || execs.take(stream));
            }
        });
        execs
    }

    /// Hands on what the run process sent for the `ap exec` with this id.
    /// What arrives for one that is gone is dropped.
    pub fn deliver(&self, id: u32, tag: u8, body: Vec<u8>) {
        let mut clients = self.clients();
        let Some(client) = clients.get(&id) else {
            return;
        };
        let message = match (tag, body.as_slice()) {
            (TOOK, []) => return client.window.give(),
            (STDOUT, _) => FromRun::Stdout(body),
            (STDERR, _) => FromRun::Stderr(body),
            (EXITED, [status]) => FromRun::End(End::Exited(*status)),
            // `ap exec` reads it with `read_from_run`, which escapes it.
            (FAILED, [status, reason @ ..]) => FromRun::End(End::Failed(
                *status,
                String::from_utf8_lossy(reason).into_owned(),
            )),
            _ => FromRun::End(End::Failed(FAILED_STATUS, bad_message().to_string())),
        };
        let ended = matches!(message, FromRun::End(_));
        let _ = client.output.send(message);
        if ended && let Some(client) = clients.remove(&id) {
            client.window.close();
        }
    }

    /// Hands output that `ap run` shows, on standard error if `stderr`, to
    /// each `ap attach`, and to the harness's screen of an interactive run,
    /// because your terminal shows both streams. An `ap attach` that is
    /// [`ATTACH_WINDOW`] messages behind is cut off, and one that hung up is
    /// let go.
    pub fn show(&self, stderr: bool, bytes: &[u8]) {
        let mut attached = self.attached();
        if let Some(interface) = &self.interface {
            interface.terminal().process(bytes);
        }
        if attached.is_empty() {
            return;
        }
        attached.retain(|attached| {
            let bytes = bytes.to_vec();
            let message = match stderr {
                true => FromRun::Stderr(bytes),
                false => FromRun::Stdout(bytes),
            };
            match attached.output.try_send(message) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    attached.behind.store(true, Ordering::Relaxed);
                    false
                }
                Err(TrySendError::Disconnected(_)) => false,
            }
        });
    }

    /// Follows your terminal to its new `size`, for an interactive run: the
    /// harness's screen takes the size as your terminal did, and the run
    /// process gets it, after the keys sent before it. A headless run has no
    /// terminal to follow.
    pub fn resize(&self, size: Size) -> io::Result<()> {
        let Some(interface) = &self.interface else {
            return Ok(());
        };
        let (rows, columns) = dimensions(size);
        interface.terminal().set_size(rows, columns);
        let mut keys = interface
            .keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        send_resize(&mut *keys, size)
    }

    /// Lets each `ap attach` take the output it hasn't yet, then hangs up on
    /// it, and waits for that for at most `wait`. `ap run` calls this once
    /// the run has ended and its record holds its status, so an `ap attach`
    /// that reads the end of its stream finds the status there. One that
    /// attaches later gets no output.
    pub fn finish(&self, wait: Duration) {
        {
            let mut attached = self.attached();
            self.writing().take();
            attached.clear();
        }
        let written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        // Nothing is sent: it ends once each writer has let go of its copy.
        let _ = written.recv_timeout(wait);
    }

    fn attached(&self) -> MutexGuard<'_, Vec<Attached>> {
        self.attached.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn writing(&self) -> MutexGuard<'_, Option<mpsc::Sender<()>>> {
        self.writing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes one `ap attach`: tells it whether the run is interactive, with
    /// the run's screen if it asked for the screen with `gui`, then sends it
    /// the harness's screen if the run is interactive, and the run's output
    /// from then on. It passes the keys it sends to the harness if the run
    /// is interactive, and what its window sends to the desktop if it got
    /// the screen. It is hung up on once it falls behind, with the reason,
    /// or once [`Execs::finish`] says the run has ended. One that asks for a
    /// screen the run doesn't share is told why, and hung up on, and the run
    /// goes on.
    fn attach(&self, stream: UnixStream, gui: bool) {
        let screen = match gui.then(|| (self.screens)()).transpose() {
            Ok(screen) => screen,
            Err(reason) => return refuse(&stream, reason),
        };
        let Ok(mut writer) = stream.try_clone() else {
            return;
        };
        let watching = screen.is_some();
        let (output, shown) = mpsc::sync_channel(ATTACH_WINDOW);
        let behind = Arc::new(AtomicBool::new(false));
        let (writing, drawn) = {
            let mut attached = self.attached();
            let writing = self.writing().clone();
            // Taken before it hears that it is, so it misses nothing after,
            // unless the run has ended. The harness's screen is drawn under
            // the same lock, so the output from then on starts where it ends.
            let drawn = match writing {
                Some(_) => {
                    attached.push(Attached {
                        output,
                        behind: Arc::clone(&behind),
                    });
                    self.drawn()
                }
                None => {
                    drop(output);
                    Vec::new()
                }
            };
            (writing, drawn)
        };
        // Sent before the thread that sends the output starts.
        if send_attached(&stream, self.interface.is_some(), screen).is_err() {
            return;
        }
        thread::spawn(move || {
            let _writing = writing;
            // The screen comes first, in pieces no larger than the run
            // process's own.
            let drawn = drawn
                .chunks(MAX_OUTPUT)
                .map(|part| FromRun::Stdout(part.to_vec()));
            for message in drawn.chain(shown) {
                if send_to_exec(&mut writer, &message).is_err() {
                    return;
                }
            }
            match behind.load(Ordering::Relaxed) {
                // The run goes on without it.
                true => refuse(&writer, "fell too far behind the run's output".to_owned()),
                false => drop(writer.shutdown(Shutdown::Both)),
            }
        });
        if self.interface.is_none() && !watching {
            return;
        }
        let to_run = || self.to_run.lock().unwrap_or_else(PoisonError::into_inner);
        let mut reader = &stream;
        loop {
            let passed = match read_from_exec(&mut reader) {
                Ok(Some(FromExec::Input(bytes))) => match &self.interface {
                    Some(interface) => {
                        let mut keys = interface
                            .keys
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        send_input(&mut *keys, &bytes)
                    }
                    None => return,
                },
                Ok(Some(FromExec::OpenDisplay)) if watching => send_open_display(&mut *to_run()),
                Ok(Some(FromExec::Keymap(keymap))) if watching => {
                    send_keymap(&mut *to_run(), &keymap)
                }
                Ok(Some(FromExec::Layout(index, locked))) if watching => {
                    send_layout(&mut *to_run(), index, locked)
                }
                Ok(Some(FromExec::Events(device, events))) if watching => {
                    send_events(&mut *to_run(), device, &events)
                }
                _ => return,
            };
            if passed.is_err() {
                return;
            }
        }
    }

    /// The harness's screen, for an interactive run, as the escape sequences
    /// that draw it again on another terminal, as [`Terminal::drawn`] gives
    /// them. They are filtered as the output they came from was. Nothing for
    /// a headless run.
    fn drawn(&self) -> Vec<u8> {
        let Some(interface) = &self.interface else {
            return Vec::new();
        };
        Filter::default().push(interface.terminal().drawn().as_bytes())
    }

    fn clients(&self) -> MutexGuard<'_, BTreeMap<u32, Client>> {
        self.clients.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends the run process a message for the command with this id.
    fn send(&self, id: u32, tag: u8, body: &[u8]) -> io::Result<()> {
        let mut message = Vec::new();
        push_exec_frame(&mut message, id, tag, body);
        let mut to_run = self.to_run.lock().unwrap_or_else(PoisonError::into_inner);
        to_run.write_all(&message)
    }

    /// Sends the run process a message for the whole run.
    fn send_whole(&self, tag: u8, body: &[u8]) -> io::Result<()> {
        let mut message = Vec::new();
        push_frame(&mut message, tag, body);
        let mut to_run = self.to_run.lock().unwrap_or_else(PoisonError::into_inner);
        to_run.write_all(&message)
    }

    /// Relays one `ap exec`: its command and input to the run process, and
    /// what the command does back. If the run is gone, `ap exec` reads the
    /// end of the stream. A tool of `ap mcp`'s takes the same way.
    fn take(self: Arc<Execs>, stream: UnixStream) {
        let mut reader = &stream;
        let request = match (read_from_exec(&mut reader), &self.driven) {
            (Ok(Some(FromExec::Exec(exec))), _) => ToGuest::Exec(exec),
            (Ok(Some(FromExec::Tool(tool))), Ok(())) => ToGuest::Tool(tool),
            (Ok(Some(FromExec::Drive)), Ok(())) => {
                let attached = FromRun::Attached(self.interface.is_some());
                if send_to_exec(&mut &stream, &attached).is_ok() {
                    // Held until `ap mcp` hangs up, or this process exits.
                    wait_for_hang_up(&stream);
                }
                return;
            }
            (Ok(Some(FromExec::Tool(_) | FromExec::Drive)), Err(reason)) => {
                return refuse(&stream, reason.clone());
            }
            (Ok(Some(FromExec::Stop)), _) => {
                ignore_job_control();
                // It fails only once the run process has exited, and this
                // process is ending too.
                let _ = self.send_whole(STOP, &[]);
                self.give_up_once_off();
                // Held until `ap stop` hangs up, or this process exits.
                let _ = hold_resuming(&stream, resume_paused);
                return;
            }
            (Ok(Some(FromExec::Attach(gui))), _) => return self.attach(stream, gui),
            _ => return,
        };
        let Ok(mut writer) = stream.try_clone() else {
            return;
        };
        let Some((id, window, written)) = self.start(&request) else {
            return;
        };
        let execs = Arc::clone(&self);
        thread::spawn(move || {
            execs.write_to(id, &written, |message| send_to_exec(&mut writer, message));
            let _ = writer.shutdown(Shutdown::Both);
        });
        // While the window is full, nothing reads the stream, so another
        // thread watches it for `ap exec` hanging up.
        if let Ok(watched) = stream.try_clone() {
            let window = Arc::clone(&window);
            thread::spawn(move || {
                wait_for_hang_up(&watched);
                window.close();
            });
        }
        loop {
            let (tag, body) = match read_from_exec(&mut reader) {
                Ok(Some(FromExec::Input(bytes))) => (INPUT, bytes),
                Ok(Some(FromExec::EndOfInput)) => (END_OF_INPUT, Vec::new()),
                Ok(Some(FromExec::Resize(size))) => {
                    let mut body = size.rows.to_le_bytes().to_vec();
                    body.extend_from_slice(&size.columns.to_le_bytes());
                    (RESIZE, body)
                }
                _ => break,
            };
            if !window.take() || self.send(id, tag, &body).is_err() {
                break;
            }
        }
        // Dropping the client ends its writer, and the command's connection
        // ends in the run process, unless the command has ended already.
        self.clients().remove(&id);
        let _ = self.send(id, HUNG_UP, &[]);
    }

    /// Has `ap run` give up on a reader that takes none of its output, once
    /// the VM is off. It waits for that on a thread of its own, because `ap
    /// stop` can hang up first.
    fn give_up_once_off(self: &Arc<Execs>) {
        let execs = Arc::clone(self);
        thread::spawn(move || {
            wait_for(&execs.vm_off, libc::POLLIN);
            output::give_up_on_readers();
        });
    }

    /// Gives a new command an id and a window, and sends the run process
    /// `request`, which starts it. Returns the id, the window, and what the
    /// run process sends for the command, or `None` if it couldn't be sent.
    fn start(&self, request: &ToGuest) -> Option<(u32, Arc<Window>, Receiver<FromRun>)> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let window = Arc::new(Window::default());
        let (output, written) = mpsc::channel();
        self.clients().insert(
            id,
            Client {
                output,
                window: Arc::clone(&window),
            },
        );
        let mut body = Vec::new();
        let sent = request
            .write(&mut body)
            .map_err(|_| bad_message())
            .and_then(|()| {
                window.take();
                self.send(id, EXEC, &body)
            });
        if sent.is_err() {
            self.clients().remove(&id);
            return None;
        }
        Some((id, window, written))
    }

    /// Passes what the command does to `write`, and tells the run process as
    /// each message is written, until the command ends.
    fn write_to(
        &self,
        id: u32,
        written: &Receiver<FromRun>,
        mut write: impl FnMut(&FromRun) -> io::Result<()>,
    ) {
        for message in written {
            if write(&message).is_err() {
                break;
            }
            match message {
                FromRun::End(_) => break,
                _ => {
                    if self.send(id, TAKEN, &[]).is_err() {
                        break;
                    }
                }
            }
        }
    }

    /// Forwards the first connection to `listener`, a sign-in's callback
    /// that `ap run` bound on your host, to `port` on the guest's loopback,
    /// on a thread of its own. It closes `listener` once it has the
    /// connection, or once `wait` has passed with none, so any other
    /// connection is refused.
    pub fn forward_one(self: &Arc<Self>, listener: TcpListener, port: u16, wait: Duration) {
        let execs = Arc::clone(self);
        thread::spawn(move || {
            let connection = accept_within(&listener, wait);
            drop(listener);
            if let Some(connection) = connection {
                execs.forward(connection, port);
            }
        });
    }

    /// Forwards each connection to `listener`, a `PORT` that `ap run` bound
    /// on your host, to `port` on the guest's loopback, each on a thread of
    /// its own, for as long as this process lasts.
    pub fn forward_all(self: &Arc<Self>, listener: TcpListener, port: u16) {
        let execs = Arc::clone(self);
        thread::spawn(move || {
            loop {
                let (connection, _) = accept_next(|| listener.accept(), pause_accepting);
                let execs = Arc::clone(&execs);
                thread::spawn(move || execs.forward(connection, port));
            }
        });
    }

    /// Relays `connection` to `port` on the guest's loopback, as a command
    /// is relayed to its `ap exec`, and reads none of what passes. Once
    /// `connection` ends what it sends, the guest's end does too, and the
    /// relay lasts until the guest's connection ends, and `connection` has
    /// all it sent. The guest holds the harness's status until then, so the
    /// run doesn't end first. If `connection` fails, the guest's connection
    /// is reset.
    fn forward(self: Arc<Execs>, connection: TcpStream, port: u16) {
        let Ok(mut writer) = connection.try_clone() else {
            return;
        };
        let Some((id, window, written)) = self.start(&ToGuest::Connect(port)) else {
            return;
        };
        let execs = Arc::clone(&self);
        let writing = thread::spawn(move || {
            execs.write_to(id, &written, |message| match message {
                FromRun::Stdout(bytes) => writer.write_all(bytes),
                _ => Ok(()),
            });
            // One at a time, because macOS shuts down neither way at once if
            // the other end has ended what it sends.
            let _ = writer.shutdown(Shutdown::Write);
            let _ = writer.shutdown(Shutdown::Read);
        });
        // While the window is full, or the guest's answer is awaited,
        // nothing reads `connection`, so another thread watches it for a
        // failure, which ends both. It ends once the writer has shut it down.
        if let Ok(watched) = connection.try_clone() {
            let (execs, window) = (Arc::clone(&self), Arc::clone(&window));
            thread::spawn(move || {
                wait_for_failure(&watched);
                window.close();
                execs.clients().remove(&id);
            });
        }
        let mut reader = &connection;
        let mut buffer = vec![0; MAX_OUTPUT];
        let ended = loop {
            match reader.read(&mut buffer) {
                Ok(0) => break true,
                Ok(count) => {
                    if !window.take() || self.send(id, INPUT, &buffer[..count]).is_err() {
                        break false;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break false,
            }
        };
        if !(ended && window.take() && self.send(id, END_OF_INPUT, &[]).is_ok()) {
            // Nothing more is awaited, so the writer ends after what it has.
            self.clients().remove(&id);
        }
        let _ = writing.join();
        self.clients().remove(&id);
        let _ = self.send(id, HUNG_UP, &[]);
    }
}

/// The next connection that `accept` takes, however often it fails first. It
/// calls `pause` after each failure that isn't the connection's own.
pub fn accept_next<T>(mut accept: impl FnMut() -> io::Result<T>, mut pause: impl FnMut()) -> T {
    loop {
        match accept() {
            Ok(connection) => return connection,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                ) => {}
            Err(_) => pause(),
        }
    }
}

/// Waits for 100 ms, as the `pause` of [`accept_next`].
#[expect(
    clippy::disallowed_methods,
    reason = "a failure that isn't the connection's own, such as a full table of files, passes, so the accept waits for it rather than spin"
)]
pub fn pause_accepting() {
    thread::sleep(ACCEPT_PAUSE);
}

/// The first connection to `listener` within `wait`, or `None`. One that
/// ends before it is taken is passed over.
fn accept_within(listener: &TcpListener, wait: Duration) -> Option<TcpStream> {
    listener.set_nonblocking(true).ok()?;
    let deadline = Instant::now() + wait;
    let mut waiting = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let timeout = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: `waiting` is one valid `pollfd`, which outlives the call.
        match unsafe { libc::poll(&mut waiting, 1, timeout) } {
            0 => return None,
            ready if ready > 0 => match listener.accept() {
                Ok((connection, _)) => {
                    // A taken connection may share the listener's mode.
                    connection.set_nonblocking(false).ok()?;
                    return Some(connection);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                    ) => {}
                Err(_) => return None,
            },
            _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
}

/// Waits until `socket` has one of `events`. Linux also returns once it fails,
/// or is shut down both ways. It reads nothing.
fn wait_for(socket: &impl AsRawFd, events: libc::c_short) {
    let mut watched = libc::pollfd {
        fd: socket.as_raw_fd(),
        events,
        revents: 0,
    };
    // SAFETY: `watched` is one valid `pollfd`, which outlives each call.
    while unsafe { libc::poll(&mut watched, 1, -1) } < 0
        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
    {}
}

/// Waits until the other end of `socket` hangs up, or this end shuts down.
/// It reads nothing, so what waits in the socket stays for its reader.
#[cfg(target_os = "linux")]
pub(crate) fn wait_for_hang_up(socket: &impl AsRawFd) {
    wait_for(socket, libc::POLLRDHUP);
}

/// Waits until the other end of `socket` hangs up, or this end shuts down.
/// It reads nothing, so what waits in the socket stays for its reader.
#[cfg(target_os = "macos")]
pub(crate) fn wait_for_hang_up(socket: &impl AsRawFd) {
    wait_for_end(socket, libc::EVFILT_READ);
}

/// Waits until `socket` fails, as when its other end resets it, or this end
/// shuts it down both ways. Its other end ending what it sends isn't enough,
/// so a half-closed connection still passes what is left. It reads nothing.
#[cfg(target_os = "linux")]
fn wait_for_failure(socket: &impl AsRawFd) {
    wait_for(socket, 0);
}

/// Waits until `socket` fails, as when its other end resets it, or this end
/// ends what it sends. Its other end ending what it sends isn't enough, so a
/// half-closed connection still passes what is left. It reads nothing.
#[cfg(target_os = "macos")]
fn wait_for_failure(socket: &impl AsRawFd) {
    wait_for_end(socket, libc::EVFILT_WRITE);
}

/// Waits until `socket` can pass nothing more the way of `filter`, which is
/// `EVFILT_READ` or `EVFILT_WRITE`. macOS has no `POLLRDHUP`, and its `poll`
/// sleeps through a hang-up and a reset, so this asks kqueue. With no kqueue
/// to ask, it returns, as if that way had ended.
#[cfg(target_os = "macos")]
fn wait_for_end(socket: &impl AsRawFd, filter: i16) {
    let Ok(queue) = kqueue() else { return };
    // With `EV_CLEAR`, it tells of what comes, and not of what still waits.
    let end = libc::kevent {
        ident: socket.as_raw_fd() as libc::uintptr_t,
        filter,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: all zeroes is a valid `kevent`.
    let mut event: libc::kevent = unsafe { std::mem::zeroed() };
    // Asked for once, because asking again tells of what still waits.
    let mut asked = 1;
    loop {
        // SAFETY: the kernel reads `end`, and writes `event`, which both
        // outlive the call.
        let got = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &end,
                asked,
                &mut event,
                1,
                std::ptr::null(),
            )
        };
        asked = 0;
        match got {
            1 if event.flags & (libc::EV_EOF | libc::EV_ERROR) == 0 => {}
            -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return,
        }
    }
}

/// A new queue of the kernel's events.
#[cfg(target_os = "macos")]
fn kqueue() -> io::Result<OwnedFd> {
    // SAFETY: `kqueue` takes nothing, and returns a new descriptor or -1.
    let queue = unsafe { libc::kqueue() };
    if queue < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel just returned this descriptor, and nothing else
    // owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(queue) })
}

/// Asks for this process to be killed when the thread that started it
/// ends.
#[cfg(target_os = "linux")]
fn die_with_parent() -> io::Result<()> {
    // SAFETY: a plain call that takes and returns integers.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Has this process exit when its parent does, however that ends. macOS has
/// no `PR_SET_PDEATHSIG`, so a thread waits for it, which macOS's sandbox
/// lets go on.
#[cfg(target_os = "macos")]
fn die_with_parent() -> io::Result<()> {
    // SAFETY: `getppid` takes nothing, and returns a plain integer.
    let parent = unsafe { libc::getppid() } as u32;
    let wait = thread::Builder::new().spawn(move || {
        // A wait that fails ends this process too, because nothing else
        // would once its parent has gone.
        let _ = wait_for_exit(parent, None);
        // SAFETY: `_exit` ends the process at once, and takes an integer.
        unsafe { libc::_exit(FAILED_STATUS.into()) }
    });
    wait.map(drop)
}

/// Leaves to `ap run` the signals that the terminal's keys and its hangup
/// send to its job. They reach `ap run` too, and end the run with it. `ap`
/// calls this first in the run process, the share servers, and the network
/// process, which stay in the job of `ap run`, so that job control pauses
/// them with it. From here it can, where [`spawn_past_stops`] held it back.
pub fn leave_terminal_signals() {
    for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
        // SAFETY: `SIG_IGN` installs no handler, and is a valid action for
        // each of these.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
    share::job_control(libc::SIG_UNBLOCK);
}

/// Starts `command` with job control's stops held back in the new process
/// until it lets them through. A `command` with no `pre_exec` starts by a
/// `vfork`: this thread sleeps until the new process's program begins, and
/// nothing stops it until then. So a Ctrl-Z that stopped the new process
/// first would hold both for good, or until something resumed the new one,
/// which `fg` can't do to one that has left the job.
pub fn spawn_past_stops(command: &mut Command) -> io::Result<Child> {
    share::job_control(libc::SIG_BLOCK);
    let started = command.spawn();
    share::job_control(libc::SIG_UNBLOCK);
    started
}

/// The run process: `ap` started as [`RUN_PROCESS`] by the `ap run` whose
/// process id is the first argument, with its end of a socket pair with `ap
/// run` as its standard input. The second argument is the number of an
/// inherited descriptor, the VMM's end of the network process's link, the
/// third another's, its end of the pair that brings your keys, the fourth
/// another's, the shared lock that keeps the run's layers
/// until it has opened them, and the fifth another's, the run's
/// record, which `ap run` locked, and which this process holds until it
/// exits, only to read. The sixth is `-` for a run with no desktop,
/// `desktop` for one with a desktop, and for one whose desktop a window
/// shows, the numbers of two more, joined by `:`: the file that the screen
/// is shared through, and the VMM's end of the stream that tells the window
/// what changed, as `window::Sharing` has them. The seventh is [`CALLS`]
/// when the agent's `POLICY` allows it to call an agent, and `-` when it
/// doesn't. A run with shares has one more for each share, in share order:
/// the number of another, the VMM's end of the socket of the share server
/// that serves it. Shares that one server serves name the same descriptor.
/// It returns the status to exit with, which nobody reads, because it
/// reports how the run ended over the socket.
pub fn run_process(args: &[OsString]) -> u8 {
    let parent = args
        .first()
        .and_then(|arg| arg.to_str()?.parse::<libc::pid_t>().ok());
    // SAFETY: `getppid` takes nothing, and returns a plain integer.
    let orphaned = die_with_parent().is_err() || Some(unsafe { libc::getppid() }) != parent;
    if args.len() < 7 || orphaned {
        // `ap run` exited before its death could stop this process.
        return 125;
    }
    let inherited = |arg: &OsString| match arg.to_str()?.parse::<i32>().ok()? {
        // SAFETY: `ap run` passed this descriptor for this process alone,
        // and nothing else in it owns it.
        fd if fd > 2 => Some(unsafe { OwnedFd::from_raw_fd(fd) }),
        _ => None,
    };
    // The record stays open until this process exits, so the run stays
    // active until then.
    let (Some(link), Some(keys), Some(held_layers), Some(record)) = (
        inherited(&args[1]),
        inherited(&args[2]),
        inherited(&args[3]),
        inherited(&args[4]),
    ) else {
        return 125;
    };
    // A descriptor that two shares name is owned once.
    let mut held = vec![
        link.as_raw_fd(),
        keys.as_raw_fd(),
        held_layers.as_raw_fd(),
        record.as_raw_fd(),
    ];
    let desktop = match args[5].to_str() {
        Some("-") => None,
        Some("desktop") => Some(None),
        Some(shared) => {
            let fds = shared.split_once(':').and_then(|(file, damage)| {
                let file = inherited(&OsString::from(file))?;
                let damage = inherited(&OsString::from(damage))?;
                Some((File::from(file), UnixStream::from(damage)))
            });
            let Some((file, damage)) = fds else {
                return 125;
            };
            held.extend([file.as_raw_fd(), damage.as_raw_fd()]);
            Some(Some((file, damage)))
        }
        None => return 125,
    };
    let calls = match args[6].to_str() {
        Some(CALLS) => true,
        Some("-") => false,
        _ => return 125,
    };
    let mut sockets: Vec<OwnedFd> = Vec::new();
    let mut serving = Vec::new();
    for arg in &args[7..] {
        let Some(fd) = arg.to_str().and_then(|arg| arg.parse::<i32>().ok()) else {
            return 125;
        };
        let server = match sockets.iter().position(|socket| socket.as_raw_fd() == fd) {
            Some(server) => server,
            None if fd > 2 && !held.contains(&fd) => {
                // SAFETY: `ap run` passed this descriptor for this process
                // alone, and nothing else in it owns it.
                sockets.push(unsafe { OwnedFd::from_raw_fd(fd) });
                sockets.len() - 1
            }
            None => return 125,
        };
        serving.push(server);
    }
    let shares = Shares { sockets, serving };
    // SAFETY: `ap run` passes its socket as standard input, and nothing else
    // in this process uses it.
    let stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(0) });
    // Confined, this process can `write` but not `send`, which a socket's
    // own writes use, so it writes to `ap run` as to a file.
    let Ok(output) = stream
        .try_clone()
        .map(|clone| File::from(OwnedFd::from(clone)))
    else {
        return 125;
    };
    let keys = File::from(keys);
    let Ok(vm_off) = keys.try_clone() else {
        return 125;
    };
    let output = Arc::new(ToRun::new(output, vm_off));
    let end = match serve(
        &stream,
        keys,
        link,
        shares,
        (desktop, calls),
        held_layers,
        &output,
    ) {
        Ok(status) => End::Exited(status),
        Err(error) => End::Failed(error.exit_code(), error.to_string()),
    };
    let mut message = Vec::new();
    match &end {
        End::Exited(status) => push_frame(&mut message, EXITED, &[*status]),
        End::Failed(status, reason) => {
            let mut body = vec![*status];
            body.extend_from_slice(reason.as_bytes());
            push_frame(&mut message, FAILED, &body);
        }
    }
    let status = match end {
        End::Exited(status) => status,
        End::Failed(status, _) => status,
    };
    // It may never have started a VM.
    if !output.off() {
        // `ap stop` is powering the VM off, and this process exits as it
        // does.
        loop {
            thread::park();
        }
    }
    output.end(&message);
    status
}

/// Reads the request from `stream`, opens the layers it names, then lets go
/// of `held_layers`, and boots the agent with its output sent to `output`,
/// its keys read from `keys`, its network on `link`, `shares`, and a desktop
/// if it has `desktop`, whose screen is shared through the file and the
/// stream it holds, if any, and tells it that it may call an agent, if
/// `calls`.
fn serve(
    stream: &UnixStream,
    keys: File,
    link: OwnedFd,
    shares: Shares,
    (desktop, calls): (Option<Option<(File, UnixStream)>>, bool),
    held_layers: OwnedFd,
    output: &Arc<ToRun>,
) -> Result<u8, Error> {
    let root = crate::store::default_root(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .ok_or_else(|| {
        Error::Failed("HOME isn't an absolute path, so there's no place for the store".to_owned())
    })?;
    let lost = |error: io::Error| Error::Failed(format!("can't read the run from ap run: {error}"));
    let mut reader = stream;
    let mut names = Vec::new();
    let (start, driver) = loop {
        match read_frame(&mut reader).map_err(lost)? {
            Some((LAYER, body)) => {
                let body = String::from_utf8(body).map_err(|_| lost(bad_message()))?;
                let (digest, instruction) =
                    body.split_once(' ').ok_or_else(|| lost(bad_message()))?;
                names.push(LayerName {
                    digest: digest.to_owned(),
                    instruction: instruction.to_owned(),
                });
            }
            Some((START, body)) => match ToGuest::read(&mut body.as_slice()) {
                Ok(Some(ToGuest::Start(start))) => break (start, None),
                Ok(Some(ToGuest::Session(start, driver))) => break (start, Some(driver)),
                _ => return Err(lost(bad_message())),
            },
            _ => return Err(lost(bad_message())),
        }
    };

    let store = ::store::Layers::new(&root);
    let layers = names
        .into_iter()
        .map(|name| {
            let disk = store.open(&name.digest).map_err(|error| {
                Error::Failed(format!(
                    "can't read the layer for {}: {error}",
                    name.instruction
                ))
            })?;
            Ok(Layer {
                digest: name.digest,
                disk: Box::new(disk),
            })
        })
        .collect::<Result<_, Error>>()?;
    // Freeing a layer now leaves what this process opened.
    drop(held_layers);

    // Confined, this process can `read` but not `recv`, so it reads `ap run`
    // as a file too.
    let source = stream
        .try_clone()
        .map(|clone| File::from(OwnedFd::from(clone)))
        .map_err(lost)?;
    let input = Arc::new(Input::new([source.as_raw_fd(), keys.as_raw_fd()]));
    pass_input(source, Arc::clone(&input), Arc::clone(output));
    if driver.is_some() {
        pass_session(keys, Arc::clone(&input));
    } else if start.terminal.is_some() {
        pass_keys(keys, Arc::clone(&input));
    }
    let shares = match (shares.serving.len(), start.shares.len()) {
        (0, 0) => None,
        (served, asked) if served == asked => Some(shares),
        _ => return Err(lost(bad_message())),
    };
    let off = || {
        output.off();
    };
    let output = Arc::clone(output);
    let report = move |from_guest: FromGuest| {
        let mut message = Vec::new();
        let report = match from_guest {
            FromGuest::Report(report) => report,
            // The machine hands on only what the run's kind has.
            FromGuest::Acp(acp) => {
                push_frame(&mut message, ACP, acp);
                return output.send(&message);
            }
            FromGuest::LeftOut => {
                push_frame(&mut message, LEFT_OUT, &[]);
                return output.send(&message);
            }
            FromGuest::Model(model) => {
                push_frame(&mut message, MODEL, model);
                return output.send(&message);
            }
        };
        match report {
            Report::Ready(_) => {
                output.up();
                return;
            }
            Report::Stdout(bytes) => push_frame(&mut message, STDOUT, bytes),
            Report::Stderr(bytes) => push_frame(&mut message, STDERR, bytes),
            Report::Exec(id, ToHost::Stdout(bytes)) => {
                push_exec_frame(&mut message, id, STDOUT, bytes);
            }
            Report::Exec(id, ToHost::Stderr(bytes)) => {
                push_exec_frame(&mut message, id, STDERR, bytes);
            }
            Report::Exec(id, ToHost::Exited(status)) => {
                push_exec_frame(&mut message, id, EXITED, &[*status]);
            }
            Report::Exec(id, ToHost::Failed(reason)) => {
                let body = [&[FAILED_STATUS], &reason[..]].concat();
                push_exec_frame(&mut message, id, FAILED, &body);
            }
            // A command beside the harness reports only its output and how it
            // ended.
            Report::Exec(
                _,
                ToHost::AskTime
                | ToHost::Ready(_)
                | ToHost::Open(_)
                | ToHost::Computer(_)
                | ToHost::Acp(_)
                | ToHost::LeftOut
                | ToHost::Call(_)
                | ToHost::Model(_),
            ) => return,
            Report::ExecTook(id) => push_exec_frame(&mut message, id, TOOK, &[]),
            // Passed on as it came. `ap run` checks it.
            Report::Open(url) => push_frame(&mut message, OPEN, url),
            // Each one was read from a frame, so it makes one.
            Report::Call(id, call) => {
                if push_call_frame(&mut message, id, call).is_err() {
                    return;
                }
            }
        }
        output.send(&message);
    };
    // The screen is mapped before the machine confines this process.
    let desktop = match desktop {
        None => None,
        Some(None) => Some(Desktop { shared: None }),
        Some(Some((file, damage))) => Some(Desktop {
            shared: Some(Shared::new(&file, damage).map_err(|error| {
                Error::Failed(format!("can't share the desktop's screen: {error}"))
            })?),
        }),
    };
    boot::boot_agent(
        TIMEOUT,
        layers,
        shares,
        link,
        (desktop, calls),
        (start, driver),
        Some(&input),
        report,
        off,
    )
}

/// What the run process writes to `ap run`: what the run does, then how it
/// ended, and nothing after it. How far the run has come has a lock of its
/// own, so a write that waits for `ap run` holds back no stop.
struct ToRun {
    /// `None` once how the run ended has been written.
    file: Mutex<Option<File>>,
    /// Where `ap run` hears that the VM is off, though it reads none of what
    /// is in `file`.
    vm_off: File,
    progress: Mutex<Progress>,
    changed: Condvar,
}

/// How far a run has come, as a stop of it needs to know.
#[derive(Default)]
struct Progress {
    /// When the guest was up, from when it gets what the host sends it.
    up: Option<Instant>,
    vm: Vm,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Vm {
    #[default]
    On,
    /// It powered off, or never started. A stop has nothing left to do.
    Off,
    /// A stop is powering it off.
    Killed,
}

impl Progress {
    /// When a stop that came at `stopped` powers the VM off, unless it is off
    /// by then. The harness's [`GRACE`] counts from when the guest could get
    /// the stop, so a slow boot takes none of it.
    fn powers_off_at(&self, stopped: Instant) -> Instant {
        match self.up {
            Some(up) => up.max(stopped) + GRACE,
            None => stopped + BOOT,
        }
    }
}

impl ToRun {
    fn new(file: File, vm_off: File) -> ToRun {
        ToRun {
            file: Mutex::new(Some(file)),
            vm_off,
            progress: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Marks the guest up, so that it gets a stop.
    fn up(&self) {
        self.progress().up = Some(Instant::now());
        self.changed.notify_all();
    }

    /// Writes a message about the run, unless it has ended.
    fn send(&self, message: &[u8]) {
        let file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(mut file) = file.as_ref() {
            // If `ap run` is gone, so is this process, any moment now.
            let _ = file.write_all(message);
        }
    }

    /// Marks the VM off, and tells `ap run`, unless it knows. Returns false
    /// if a stop is powering it off instead.
    fn off(&self) -> bool {
        let mut progress = self.progress();
        if progress.vm == Vm::On {
            progress.vm = Vm::Off;
            self.changed.notify_all();
            let _ = (&self.vm_off).write_all(&[0]);
        }
        progress.vm == Vm::Off
    }

    /// Writes how the run ended.
    fn end(&self, message: &[u8]) {
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(mut file) = file.take() {
            // A write fails only if `ap run` is gone, and then nobody is left
            // to tell.
            let _ = file.write_all(message);
        }
    }

    /// Waits for the VM to be off, until the time that `limit` gives, when a
    /// stop powers it off. Returns whether the stop has to.
    fn outlasts(&self, limit: impl Fn(&Progress) -> Instant) -> bool {
        let mut progress = self.progress();
        while progress.vm == Vm::On {
            let left = limit(&progress).saturating_duration_since(Instant::now());
            if left.is_zero() {
                progress.vm = Vm::Killed;
                return true;
            }
            progress = self
                .changed
                .wait_timeout(progress, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        false
    }
}

/// Whether `ap stop` has reached this run, in `ap run`.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// Whether `ap stop` has reached the run that this `ap run` serves, which
/// then ignores its terminal's job control.
pub fn stopping() -> bool {
    STOPPING.load(Ordering::SeqCst)
}

/// Keeps the terminal's job control from suspending this process again, so
/// that a run `ap stop` has reached can end, and `ap run` with it, even from
/// the background of its terminal. From here, writes and changes to the
/// terminal's modes go through, and reads from it fail. Then it resumes the
/// run's other processes, which `ap stop` didn't.
fn ignore_job_control() {
    // First, so that what sees job control ignored sees the stop too.
    STOPPING.store(true, Ordering::SeqCst);
    for signal in [libc::SIGTTOU, libc::SIGTTIN] {
        // SAFETY: `SIG_IGN` installs no handler, and is a valid action for
        // either signal.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
    resume_paused();
}

/// Resumes the run's other processes, in case job control suspended them.
fn resume_paused() {
    // Held while it signals, so none of them is reaped meanwhile.
    let paused = PAUSED_WITH.lock().unwrap_or_else(PoisonError::into_inner);
    for pid in paused.iter() {
        resume(*pid);
    }
}

/// Resumes the process `pid`, in case it is suspended.
fn resume(pid: u32) {
    // SAFETY: `kill` takes and returns plain integers. `SIGCONT` does nothing
    // to a process that runs.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGCONT) };
}

/// Reads `stream` until its other end hangs up, and calls `resume` first
/// and every [`RESUME_EVERY`] meanwhile, so that job control can't hold
/// back for long what the other end waits for.
pub fn hold_resuming(stream: &UnixStream, mut resume: impl FnMut()) -> io::Result<()> {
    stream.set_read_timeout(Some(RESUME_EVERY))?;
    loop {
        resume();
        match (&*stream).read(&mut [0; 64]) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error),
        }
    }
}

/// The run's other processes, which job control pauses with `ap run`: the
/// run process, the share servers, and the network process. `ap stop`
/// resumes `ap run` alone, so `ap run` resumes these while it holds the
/// stop, and nothing else in its job. Each is a child of `ap run` that it
/// hasn't reaped while it is listed, so its id is still its own.
static PAUSED_WITH: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Lists `pid`, a child of `ap run`, as one of the run's other processes.
pub fn pauses_with(pid: u32) {
    let mut paused = PAUSED_WITH.lock().unwrap_or_else(PoisonError::into_inner);
    paused.push(pid);
}

/// Tells the run's [`cleanup`] process, which reads `lifeline`, which are the
/// run's other processes. If this fails, it has gone, and resumes none.
pub fn tell_cleanup(mut lifeline: &io::PipeWriter) {
    let paused = PAUSED_WITH.lock().unwrap_or_else(PoisonError::into_inner);
    let pids: Vec<u8> = paused.iter().flat_map(|pid| pid.to_ne_bytes()).collect();
    let _ = lifeline.write_all(&pids);
}

/// Waits for `child`, one of the run's other processes, to exit, and reaps
/// it. It stays listed until it has exited, so a stop that reaches `ap run`
/// while job control holds `child` still resumes it.
pub fn reap(child: &mut Child) -> io::Result<ExitStatus> {
    // If this fails, `wait` still reaps `child`.
    let _ = wait_for_exit(child.id(), None);
    let mut paused = PAUSED_WITH.lock().unwrap_or_else(PoisonError::into_inner);
    paused.retain(|listed| *listed != child.id());
    drop(paused);
    child.wait()
}

/// How long `ap run`, as it ends, waits for the rest of what its run's other
/// processes said on standard error to show.
const SAID_WAIT: Duration = Duration::from_secs(2);
/// The longest part of a line that a run's other process says that shows on
/// a line of its own.
const LONGEST_SAID: u64 = 4096;

/// What the run's other processes say on standard error, which `ap run`
/// shows itself. Dropped, it waits up to [`SAID_WAIT`] for all of it to
/// show.
pub struct Said {
    /// Never sent on. The thread that shows what they say drops its sender
    /// once each process that writes there has ended.
    shown: Receiver<()>,
}

impl Said {
    /// Shows on `terminal` what is written to the pipe this returns, which
    /// each of the run's other processes takes as its standard error.
    pub fn start(terminal: impl Write + Send + 'static) -> io::Result<(Said, io::PipeWriter)> {
        let (said, saying) = io::pipe()?;
        let (showing, shown) = mpsc::channel::<()>();
        thread::Builder::new().spawn(move || {
            show_said(said, terminal);
            drop(showing);
        })?;
        Ok((Said { shown }, saying))
    }
}

impl Drop for Said {
    fn drop(&mut self) {
        let _ = self.shown.recv_timeout(SAID_WAIT);
    }
}

/// Writes on `terminal` what `said` holds, a line at a time, as
/// [`agentfile::printable`] escapes it, until each process that writes there
/// has ended. A line longer than [`LONGEST_SAID`] shows in parts. A write that
/// fails is dropped, and the reading goes on, so that no process waits to
/// write.
fn show_said(said: impl Read, mut terminal: impl Write) {
    let mut said = io::BufReader::new(said);
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut said).take(LONGEST_SAID).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let text = line.strip_suffix(b"\n").unwrap_or(&line);
        let text = agentfile::printable(&String::from_utf8_lossy(text));
        let _ = terminal.write_all(format!("{text}\n").as_bytes());
    }
}

/// Waits for the child `pid` to exit, and leaves it unreaped, so its id
/// stays its own. It returns whether the child exited by `deadline`, and
/// waits as long as the child takes without one.
#[cfg(target_os = "linux")]
pub fn wait_for_exit(pid: u32, deadline: Option<Instant>) -> io::Result<bool> {
    let Some(deadline) = deadline else {
        return wait_without_reaping(pid, libc::WEXITED).map(|()| true);
    };
    // SAFETY: `pidfd_open` takes and returns plain integers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel just returned this descriptor, and nothing else
    // owns it.
    let pidfd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let mut exit = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let timeout = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: `poll` reads and writes `exit` alone, which outlives the
        // call.
        let got = unsafe { libc::poll(&mut exit, 1, timeout) };
        let error = io::Error::last_os_error();
        match got {
            0 => return Ok(false),
            1 => return Ok(true),
            _ if error.kind() == io::ErrorKind::Interrupted => {}
            _ => return Err(error),
        }
    }
}

/// Waits for the child `pid` to exit, and leaves it unreaped, so its id
/// stays its own. It returns whether the child exited by `deadline`, and
/// waits as long as the child takes without one. Darwin's `waitid` returns
/// for a stop too, and takes no timeout, so this asks kqueue, which tells of
/// an exit alone. It can wait for this process's parent too.
#[cfg(target_os = "macos")]
pub fn wait_for_exit(pid: u32, deadline: Option<Instant>) -> io::Result<bool> {
    let queue = kqueue()?;
    let exit = libc::kevent {
        ident: pid as libc::uintptr_t,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: all zeroes is a valid `kevent`.
    let mut event: libc::kevent = unsafe { std::mem::zeroed() };
    loop {
        let left = deadline.map(|deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            libc::timespec {
                tv_sec: libc::time_t::try_from(left.as_secs()).unwrap_or(libc::time_t::MAX),
                tv_nsec: left.subsec_nanos().into(),
            }
        });
        let timeout = left.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
        // SAFETY: the kernel reads `exit` and `left`, and writes `event`,
        // which all outlive the call.
        let got = unsafe { libc::kevent(queue.as_raw_fd(), &exit, 1, &mut event, 1, timeout) };
        let error = io::Error::last_os_error();
        match got {
            0 => return Ok(false),
            // One that has exited already is gone from kqueue's view,
            // which says so with `ESRCH`.
            1 if event.flags & libc::EV_ERROR == 0 || { event.data } == libc::ESRCH as isize => {
                return Ok(true);
            }
            1 => return Err(io::Error::from_raw_os_error(event.data as i32)),
            _ if error.kind() == io::ErrorKind::Interrupted => {}
            _ => return Err(error),
        }
    }
}

/// Waits for the child `pid` to change as `flags` asks, and leaves it
/// unreaped, so its id stays its own. Darwin's `waitid` returns for a
/// stopped child too, even when `flags` asks for an exit alone, so on macOS
/// only the tests use it, to wait for a stop.
#[cfg(any(target_os = "linux", test))]
fn wait_without_reaping(pid: u32, flags: libc::c_int) -> io::Result<()> {
    loop {
        // SAFETY: all zeroes is a valid `siginfo_t`.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` outlives the call, and `waitid` writes nothing
        // else.
        let waited = unsafe { libc::waitid(libc::P_PID, pid, &mut info, flags | libc::WNOWAIT) };
        let error = io::Error::last_os_error();
        match waited {
            0 => return Ok(()),
            _ if error.kind() == io::ErrorKind::Interrupted => {}
            _ => return Err(error),
        }
    }
}

/// Stops the run, as `ap stop` asked: the harness gets `SIGTERM`, and if the
/// VM isn't off by [`Progress::powers_off_at`], this process exits with
/// [`KILLED`], and the VM goes with it.
fn stop(input: &Input, output: &ToRun) {
    let stopped = Instant::now();
    // Without the guest, nothing reaches the harness, and the time runs out.
    let _ = input.terminate();
    if output.outlasts(|progress| progress.powers_off_at(stopped)) {
        // SAFETY: `_exit` ends the process at once, which is what's wanted.
        unsafe { libc::_exit(KILLED.into()) };
    }
}

/// Passes what `ap run` sends from `source` on to the guest, until it sends
/// something else or is gone: what each `ap exec` sends, a stop, what the
/// window sends the desktop, and the answer to each call of an agent.
/// Nothing here waits for the guest. A stop goes to a thread of its own,
/// started now, while this process may still start one, so the rest goes
/// on passing while the harness ends. `ap run` exits when the run ends, so
/// these threads end with this process.
fn pass_input(mut source: File, input: Arc<Input>, output: Arc<ToRun>) {
    let (stops, stopped) = mpsc::channel();
    let stopping = Arc::clone(&input);
    thread::spawn(move || {
        if stopped.recv().is_ok() {
            stop(&stopping, &output);
        }
    });
    thread::spawn(move || {
        while let Ok(Some((tag, body))) = read_frame(&mut source) {
            let passed = match (tag, body.as_slice()) {
                // A second stop finds the first under way.
                (STOP, []) => {
                    let _ = stops.send(());
                    Ok(())
                }
                (FOR_EXEC, [a, b, c, d, tag, rest @ ..]) => {
                    pass_to_exec(&input, u32::from_le_bytes([*a, *b, *c, *d]), *tag, rest)
                }
                (DISPLAY, []) => input.open_display(),
                (ANSWER, body) => match read_answer(body) {
                    Some((id, frames)) => {
                        input.answer_call(id, frames);
                        Ok(())
                    }
                    None => return,
                },
                (KEYMAP, keymap) => input.keymap(keymap),
                (LAYOUT, body) => match read_layout(body) {
                    Some((index, locked)) => input.select_layout(index, locked),
                    None => return,
                },
                (EVENTS, body) => match read_events(body) {
                    Some((device, events)) => {
                        input.send_events(device, &events);
                        Ok(())
                    }
                    None => return,
                },
                _ => return,
            };
            if passed.is_err() {
                return;
            }
        }
    });
}

/// Passes what you type, and your terminal's new sizes, from `keys` on to
/// the harness, on a thread of its own, until `ap run` sends something else
/// or is gone. It waits while the harness doesn't read, which holds back
/// only your keys.
fn pass_keys(mut keys: File, input: Arc<Input>) {
    thread::spawn(move || {
        while let Ok(Some((tag, body))) = read_frame(&mut keys) {
            let passed = match (tag, body.as_slice()) {
                (INPUT, _) => input.send(&ToGuest::Input(body)),
                (RESIZE, [a, b, c, d]) => input.send(&ToGuest::Resize(Size {
                    rows: u16::from_le_bytes([*a, *b]),
                    columns: u16::from_le_bytes([*c, *d]),
                })),
                _ => return,
            };
            if passed.is_err() {
                return;
            }
        }
    });
}

/// Passes a session's ACP messages from `keys` on to the harness, on a
/// thread of its own, until the session process sends something else or is
/// gone. It waits while the guest doesn't read them, which holds back only
/// the messages.
fn pass_session(mut keys: File, input: Arc<Input>) {
    thread::spawn(move || {
        while let Ok(Some((ACP, message))) = read_frame(&mut keys) {
            if input.send_acp(&message).is_err() {
                return;
            }
        }
    });
}

/// Passes on a message from the `ap exec` with this id.
fn pass_to_exec(input: &Input, id: u32, tag: u8, body: &[u8]) -> Result<(), Error> {
    let message = match (tag, body) {
        (EXEC, _) => match ToGuest::read(&mut &body[..]) {
            Ok(Some(start @ (ToGuest::Exec(_) | ToGuest::Connect(_) | ToGuest::Tool(_)))) => start,
            _ => return Err(Error::Failed(bad_message().to_string())),
        },
        (INPUT, _) => ToGuest::Input(body.to_vec()),
        (END_OF_INPUT, []) => ToGuest::EndOfInput,
        (RESIZE, [a, b, c, d]) => ToGuest::Resize(Size {
            rows: u16::from_le_bytes([*a, *b]),
            columns: u16::from_le_bytes([*c, *d]),
        }),
        (TAKEN, []) => {
            input.exec_taken(id);
            return Ok(());
        }
        (HUNG_UP, []) => {
            input.exec_hung_up(id);
            return Ok(());
        }
        _ => return Err(Error::Failed(bad_message().to_string())),
    };
    input.send_exec(id, &message)
}

/// The cleanup process: `ap` started as [`CLEANUP`] with the run's
/// [`socket_paths`] as its first arguments, then the directories that last
/// as long as the run, and a pipe as its standard input. Once nothing can
/// write to the pipe, it removes all of them, so a run whose `ap run` was
/// killed leaves none. It has left the job of `ap run`, so it never lets
/// through the stops that [`spawn_past_stops`] held back.
///
/// On macOS, the run process ends itself once its `ap run` has gone, which it
/// can't do while job control suspends it. So there, this process resumes the
/// run's other processes then, and exits only after that.
pub fn cleanup(args: &[OsString]) -> u8 {
    let [socket, link, directories @ ..] = args else {
        return 2;
    };
    #[cfg(target_os = "macos")]
    let resuming = resume_after_ap_run();
    // What arrives doesn't matter, only that nothing more can.
    let _ = io::copy(&mut io::stdin(), &mut io::sink());
    let gone = |removed: io::Result<()>| match removed {
        Err(error) => error.kind() == io::ErrorKind::NotFound,
        Ok(()) => true,
    };
    // The link goes first, so that no command follows it to nothing.
    let mut all = gone(std::fs::remove_file(link));
    all &= gone(std::fs::remove_file(socket));
    for directory in directories {
        all &= gone(::store::remove_tree(directory));
    }
    #[cfg(target_os = "macos")]
    if let Ok(resuming) = resuming {
        let _ = resuming.join();
    }
    match all {
        true => 0,
        false => 1,
    }
}

/// Takes the ids that [`tell_cleanup`] sends on standard input, in one write,
/// and starts a thread that resumes each once this process's parent, `ap run`,
/// has gone.
#[cfg(target_os = "macos")]
fn resume_after_ap_run() -> io::Result<thread::JoinHandle<()>> {
    // Room for far more processes than a run has.
    let mut ids = [0; 1024];
    let read = io::stdin().read(&mut ids)?;
    // SAFETY: `getppid` takes nothing, and returns a plain integer.
    let parent = unsafe { libc::getppid() } as u32;
    thread::Builder::new().spawn(move || {
        // An orphan's parent is launchd, which never exits.
        if parent != 1 {
            let _ = wait_for_exit(parent, None);
        }
        for id in ids[..read].as_chunks().0 {
            resume(u32::from_ne_bytes(*id));
        }
    })
}

pub(crate) fn push_frame(message: &mut Vec<u8>, tag: u8, body: &[u8]) {
    message.push(tag);
    message.extend_from_slice(&(body.len() as u32).to_le_bytes());
    message.extend_from_slice(body);
}

/// Reads one message. The end of the stream before a message starts is
/// `None`, and anywhere else an error.
pub(crate) fn read_frame(stream: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut tag = [0];
    if stream.read(&mut tag)? == 0 {
        return Ok(None);
    }
    read_body(tag[0], stream).map(Some)
}

/// Reads the rest of a message whose tag is read already.
fn read_body(tag: u8, stream: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    let most = match tag {
        ACP => MAX_ACP,
        _ => MAX_BODY,
    };
    if length > most {
        return Err(bad_message());
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body)?;
    Ok((tag, body))
}

fn bad_message() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "a message from the run is malformed",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmm::deadline::{Deadline, STEP};

    // spec(Run): **Time limit.** A run ends once it has run for 24 hours.
    // spec(Run): Its `ap run` then exits with status 124.
    #[test]
    fn a_run_ends_once_it_has_run_for_24_hours_not_counting_a_suspension() {
        let start = Instant::now();
        let deadline = Deadline::starting(TIMEOUT, start);
        // While the run runs, its watchdog looks at the deadline every step.
        let run = |from: Instant, time: Duration| {
            let mut now = from;
            while now < from + time {
                now += STEP;
                deadline.left_at(now);
            }
            now
        };
        let half = TIMEOUT / 2;
        let suspended = run(start, half);
        assert_eq!(deadline.left_at(suspended), half);
        // Suspended for three days, nothing in the run looks.
        let resumed = suspended + Duration::from_secs(3 * 24 * 60 * 60);
        assert_eq!(deadline.left_at(resumed), half);
        let now = run(resumed, half - STEP);
        assert_eq!(deadline.left_at(now), STEP);
        assert_eq!(deadline.left_at(now + STEP), Duration::ZERO);
        assert_eq!(TIMEOUT, Duration::from_secs(24 * 60 * 60));
        assert_eq!(Error::TimedOut.exit_code(), 124);
    }

    // spec(ap stop): It sends the harness `SIGTERM`, and powers the VM off if the harness hasn't exited 10 seconds later.
    // spec(ap stop): If the VM hasn't booted yet, the harness gets `SIGTERM` once it has, and the 10 seconds count from then.
    // spec(ap stop): If the VM hasn't booted 60 seconds after the stop, `ap stop` powers it off.
    #[test]
    fn the_grace_of_a_stop_counts_from_the_boot_that_it_waited_for() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let powers_off_at = |up| Progress { up, vm: Vm::On }.powers_off_at(at(60));
        assert_eq!(powers_off_at(None), at(120));
        // A boot that ends long after the 10 seconds leaves the harness all
        // of them.
        assert_eq!(powers_off_at(Some(at(90))), at(100));
        // A guest that was up before the stop gets it at once.
        assert_eq!(powers_off_at(Some(at(30))), at(70));
    }

    #[test]
    fn an_accept_pauses_once_after_each_failure_that_is_not_the_connections_own() {
        let own = [libc::EINTR, libc::ECONNABORTED];
        let full = [libc::EMFILE, libc::ENFILE, libc::EMFILE];
        let done = std::cell::RefCell::new(Vec::new());
        let mut failures = own.into_iter().chain(full);
        let connection = accept_next(
            || {
                done.borrow_mut().push("accept");
                failures
                    .next()
                    .map_or(Ok(7), |code| Err(io::Error::from_raw_os_error(code)))
            },
            || done.borrow_mut().push("pause"),
        );
        assert_eq!(connection, 7);
        let paused = ["accept", "pause"].repeat(full.len());
        let expected = [vec!["accept"; own.len()], paused, vec!["accept"]].concat();
        assert_eq!(done.into_inner(), expected);
    }

    /// The size of the terminal of an interactive run in a test.
    const SIZE: Size = Size {
        rows: 24,
        columns: 80,
    };

    /// The screen that a terminal of `size` shows once it has drawn `shown`,
    /// as the escape sequences that draw it again.
    fn drawn_at(size: Size, shown: &[u8]) -> String {
        let (rows, columns) = dimensions(size);
        let mut terminal = vt100::Parser::new(rows, columns, 0);
        terminal.process(shown);
        terminal.screen().state_formatted()
    }

    /// Reads an attach's messages until one that holds `last` of the run's
    /// output, and returns what came before it, each a piece of standard
    /// output.
    fn read_until(attach: &mut UnixStream, last: &[u8]) -> Vec<Vec<u8>> {
        let mut pieces = Vec::new();
        loop {
            match read_from_run(attach).unwrap() {
                Some(FromRun::Stdout(bytes)) if bytes == last => return pieces,
                Some(FromRun::Stdout(bytes)) => pieces.push(bytes),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn an_attach_draws_the_screen_then_gets_the_output_and_its_keys_reach_the_harness() {
        let (keys, mut harness) = UnixStream::pair().unwrap();
        let (execs, _run) = execs_with(Some(keys));
        let before = b"\x1b[2J\x1b[3;5Hbefore \x1b[31mred\x1b[?2004h\x1b[12;40H";
        execs.show(false, before);
        let (theirs, mut attach) = UnixStream::pair().unwrap();
        let taking = Arc::clone(&execs);
        thread::spawn(move || taking.attach(theirs, false));
        assert_eq!(
            read_from_run(&mut attach).unwrap(),
            Some(FromRun::Attached(true))
        );
        // The screen comes first, as your terminal shows it, with the modes
        // that change what your keys send. The output from then on follows.
        execs.show(false, b"out");
        let drawn = read_until(&mut attach, b"out").concat();
        assert_eq!(String::from_utf8(drawn).unwrap(), drawn_at(SIZE, before));
        execs.show(true, b"err");
        assert_eq!(
            read_from_run(&mut attach).unwrap(),
            Some(FromRun::Stderr(b"err".to_vec()))
        );
        send_input(&mut attach, b"typed").unwrap();
        assert_eq!(
            read_frame(&mut harness).unwrap(),
            Some((INPUT, b"typed".to_vec()))
        );
    }

    #[test]
    fn an_attach_to_the_alternate_screen_draws_the_normal_screen_behind_it() {
        let (keys, _harness) = UnixStream::pair().unwrap();
        let (execs, _run) = execs_with(Some(keys));
        let before = b"\x1b[3;5Hnormal\x1b[?1049h\x1b[5;5Halternate";
        execs.show(false, before);
        let (theirs, mut attach) = UnixStream::pair().unwrap();
        let taking = Arc::clone(&execs);
        thread::spawn(move || taking.attach(theirs, false));
        assert_eq!(
            read_from_run(&mut attach).unwrap(),
            Some(FromRun::Attached(true))
        );
        execs.show(false, b"out");
        let drawn = read_until(&mut attach, b"out").concat();
        assert_eq!(drawn_at(SIZE, &drawn), drawn_at(SIZE, before));
        // Once the harness leaves the alternate screen, your terminal shows
        // the normal screen, with the cursor where it was.
        let left = |shown: &[u8]| drawn_at(SIZE, &[shown, b"\x1b[?1049l"].concat());
        assert_eq!(left(&drawn), left(before));
    }

    /// What an `ap attach` gets first of an interactive run in a terminal of
    /// [`SIZE`] whose harness has written `before`.
    fn drawn_after(before: &str) -> String {
        let (keys, _harness) = UnixStream::pair().unwrap();
        let (execs, _run) = execs_with(Some(keys));
        execs.show(false, &Filter::default().push(before.as_bytes()));
        let (theirs, mut attach) = UnixStream::pair().unwrap();
        let taking = Arc::clone(&execs);
        thread::spawn(move || taking.attach(theirs, false));
        assert_eq!(
            read_from_run(&mut attach).unwrap(),
            Some(FromRun::Attached(true))
        );
        execs.show(false, b"out");
        String::from_utf8(read_until(&mut attach, b"out").concat()).unwrap()
    }

    /// Fails unless a terminal that attaches once the harness has written
    /// `before` is like `ap run`'s then, and still is once the harness has
    /// written `after` too. `avt` says what each terminal is like: both of
    /// its screens, its cursor and saved cursors, its modes, and what it has
    /// read of a sequence that hasn't ended.
    #[track_caller]
    fn an_attach_between(before: &str, after: &str) {
        an_attach_like(before, before, after);
    }

    /// As [`an_attach_between`], where `avt` isn't like xterm after `before`,
    /// and is after `xterm`.
    #[track_caller]
    fn an_attach_like(xterm: &str, before: &str, after: &str) {
        let terminal = |shown: &str| {
            let mut terminal = avt::Terminal::new(SIZE.columns.into(), SIZE.rows.into()).unwrap();
            terminal.feed(shown);
            terminal
        };
        let drawn = drawn_after(before);
        let (mut yours, mut attached) = (terminal(xterm), terminal(&drawn));
        assert_eq!(attached.dump(), yours.dump(), "{drawn:?}");
        yours.feed(after);
        attached.feed(after);
        assert_eq!(attached.dump(), yours.dump(), "after {drawn:?}");
    }

    /// U+FE0F can widen the character before it. In the last column, there is
    /// no room for that, so the emoji goes on the next line.
    // spec(ap attach): When `ap attach` attaches to an interactive run, its terminal shows the harness's whole screen at once, as `ap run`'s terminal shows it.
    #[test]
    fn an_attach_shows_an_emoji_that_did_not_fit_in_the_last_column() {
        const EMOJI: &str = "\u{2764}\u{fe0f}";
        // The lines that end up at `rows`, from 1, and the last one's color.
        let shows = |before: &str, rows: [u16; 2], expected: [&str; 2]| {
            let drawn = drawn_after(before);
            let mut terminal = vt100::Parser::default();
            terminal.process(drawn.as_bytes());
            let screen = terminal.screen();
            let lines: Vec<String> = screen.rows(0, SIZE.columns).collect();
            let shown = rows.map(|row| lines[usize::from(row) - 1].trim());
            assert_eq!(shown, expected, "{before:?} {drawn:?}");
            assert_eq!(screen.cursor_position(), (rows[1] - 1, 2), "{before:?}");
            screen.cell(rows[1] - 1, 0).unwrap().fgcolor()
        };
        // The last line scrolls up, and a wide character fits where the emoji
        // was.
        let last = format!("\x1b[24;75Hlast \x1b[31m{EMOJI}");
        let red = vt100::Color::Idx(1);
        assert_eq!(shows(&last, [23, 24], ["last", EMOJI]), red);
        let written = format!("{last}\x1b7\x1b[23;79H中\x1b8");
        assert_eq!(shows(&written, [23, 24], ["last中", EMOJI]), red);
        // So does the last line of a scroll region, and no other one does.
        let region = format!("\x1b[2;5r\x1b[5;75Hlast {EMOJI}");
        shows(&region, [4, 5], ["last", EMOJI]);
        let above = format!("\x1b[5;75Hlast {EMOJI}");
        shows(&above, [5, 6], ["last", EMOJI]);
        // The harness can write it in pieces, and more can follow.
        let (keys, _harness) = UnixStream::pair().unwrap();
        let (execs, _run) = execs_with(Some(keys));
        for piece in ["\x1b[24;80H\u{2764}", "\u{fe0f}", "\x1b[23;79H中"] {
            execs.show(false, piece.as_bytes());
        }
        let drawn = String::from_utf8(execs.drawn()).unwrap();
        assert!(drawn.contains(EMOJI) && drawn.contains('中'), "{drawn:?}");
        // One column has no room for it on any line, so it stays narrow. What
        // U+FE0F doesn't widen keeps it.
        execs.resize(Size { columns: 1, ..SIZE }).unwrap();
        execs.show(false, format!("\x1b[2J\x1b[H{EMOJI}x\u{fe0f}").as_bytes());
        let drawn = drawn_at(Size { columns: 1, ..SIZE }, &execs.drawn());
        assert!(drawn.contains("\u{2764}x\u{fe0f}"), "{drawn:?}");
    }

    // spec(ap attach): Its terminal also takes the scroll region, origin mode, G0 and G1 character sets, and saved cursor that the harness has set, so that later output draws there as it does in `ap run`'s terminal.
    #[test]
    fn an_attach_gets_the_scroll_region_and_origin_mode() {
        an_attach_between(
            "top\x1b[24;1Hbottom\x1b[5;10r\x1b[10;3Hlast",
            "\nscrolled\x1b[Hhome",
        );
        an_attach_between(
            "top\x1b[24;1Hbottom\x1b[5;10r\x1b[?6h\x1b[2;3Hsecond",
            "\x1b[99;1Hlast\nscrolled\x1b[?6l\x1b[Hhome",
        );
        // The cursor waits past the last column, and what comes next wraps.
        let full = "x".repeat(80);
        an_attach_between(&format!("\x1b[5;10r\x1b[10;1H\x1b[31m{full}"), "wrapped");
        // So it does where that row is blank by now, once it is restored.
        an_attach_between(
            &format!("\x1b[5;10r\x1b[10;1H{full}\x1b7\x1b[2K\x1b8"),
            "wrapped",
        );
        // A region that isn't one changes nothing.
        an_attach_between("\x1b[5;10r\x1b[9;4r\x1b[10;1Hlast", "\nscrolled");
        // The whole screen scrolls again.
        an_attach_between("\x1b[5;10r\x1b[?6h\x1b[?6l\x1b[r\x1b[24;1Hlast", "\nmore");
        an_attach_between("\x1b[5;10r\x1b[?6h\x1b[2;2H\x1b[!pat", "\x1b[24;1H\nmore");
        an_attach_between("\x1b[5;10r\x1b[?6h\x1bcnew", "\x1b[24;1H\nmore");
    }

    /// The cursor waits past the last column of a line that was erased since
    /// it was saved, which shows no underline there, and isn't inverse.
    // spec(ap attach): When `ap attach` attaches to an interactive run, its terminal shows the harness's whole screen at once, as `ap run`'s terminal shows it.
    #[test]
    fn an_attach_shows_no_underline_in_the_last_column_of_an_erased_line() {
        let full = "x".repeat(80);
        let drawn = drawn_after(&format!(
            "\x1b[5;10r\x1b[10;1H\x1b[4;7;41m{full}\x1b7\x1b[2K\x1b8"
        ));
        let mut terminal = vt100::Parser::default();
        terminal.process(drawn.as_bytes());
        let screen = terminal.screen();
        let last = screen.cell(9, 79).unwrap();
        assert!(!last.underline() && !last.inverse(), "{drawn:?}");
        assert_eq!(last.bgcolor(), vt100::Color::Idx(1), "{drawn:?}");
        // What the harness draws next still has both.
        assert!(screen.underline() && screen.inverse(), "{drawn:?}");
        assert_eq!(screen.cursor_position(), (9, 80), "{drawn:?}");
    }

    /// The cursor waits past the last column, on a character or where one was
    /// erased.
    #[test]
    fn an_attach_shows_later_text_in_the_default_colors_after_a_soft_reset() {
        let full = "x".repeat(80);
        for erased in ["", "\x1b7\x1b[2K\x1b8"] {
            let drawn = drawn_after(&format!("\x1b[31;4;7m{full}{erased}\x1b[!p"));
            let mut terminal = avt::Terminal::new(SIZE.columns.into(), SIZE.rows.into()).unwrap();
            terminal.feed(&drawn);
            terminal.feed("text");
            let second = terminal.screen().row(1).unwrap();
            assert_eq!(second.text().trim_end(), "text", "{drawn:?}");
            let mut text = second.cells()[..4].iter();
            assert!(text.all(|cell| cell.pen().is_default()), "{drawn:?}");
        }
    }

    /// The model keeps 32 parameters of a sequence, and uses them.
    #[test]
    fn an_attach_gets_a_color_that_has_more_parameters_than_fit() {
        let drawn = drawn_after(&format!("\x1b[{}31mred", "31;".repeat(40)));
        assert!(drawn.contains("\x1b[31mred"), "{drawn:?}");
    }

    #[test]
    fn a_new_size_ends_the_scroll_region_that_an_attach_gets() {
        let (keys, _harness) = UnixStream::pair().unwrap();
        let (execs, _run) = execs_with(Some(keys));
        execs.show(false, b"\x1b[5;10r\x1b[9;4H");
        execs.resize(SIZE).unwrap();
        let drawn = String::from_utf8(execs.drawn()).unwrap();
        assert!(drawn.contains("\x1b[5;10r"), "{drawn:?}");
        execs.resize(Size { rows: 30, ..SIZE }).unwrap();
        let drawn = String::from_utf8(execs.drawn()).unwrap();
        assert!(!drawn.contains("\x1b[5;10r"), "{drawn:?}");
        assert!(drawn.contains("\x1b[9;4H"), "{drawn:?}");
    }

    /// The next character wraps where a cursor was saved past the last column.
    #[test]
    fn a_new_height_keeps_the_wrap_of_the_saved_cursor_that_an_attach_gets() {
        let (keys, _harness) = UnixStream::pair().unwrap();
        let (execs, _run) = execs_with(Some(keys));
        execs.show(false, format!("{}\x1b7\r", "x".repeat(80)).as_bytes());
        execs.resize(Size { rows: 30, ..SIZE }).unwrap();
        let mut terminal = avt::Terminal::new(SIZE.columns.into(), 30).unwrap();
        terminal.feed(String::from_utf8(execs.drawn()).unwrap());
        terminal.feed("\x1b8wrapped");
        let second = terminal.screen().visible_rows().nth(1).unwrap().text();
        assert_eq!(second.trim_end(), "wrapped");
    }

    /// More rows bring back those that had scrolled off, so what was drawn
    /// moves down, and a cursor that was saved there moves with it.
    #[test]
    fn a_new_size_moves_the_saved_cursor_that_an_attach_gets() {
        let last = |sizes: &[u16], before: &str, after: &str| {
            let (keys, _harness) = UnixStream::pair().unwrap();
            let (execs, _run) = execs_with(Some(keys));
            execs.show(false, "line\r\n".repeat(50).as_bytes());
            execs.show(false, format!("prompt{before}").as_bytes());
            for &rows in sizes {
                execs.resize(Size { rows, ..SIZE }).unwrap();
            }
            let drawn = String::from_utf8(execs.drawn()).unwrap();
            let rows = sizes.last().copied().unwrap_or(SIZE.rows);
            let mut terminal = avt::Terminal::new(SIZE.columns.into(), rows.into()).unwrap();
            terminal.feed(&drawn);
            terminal.feed(after);
            let lines = terminal.screen().visible_rows();
            lines.map(|line| line.text()).last().unwrap()
        };
        for (before, after) in [
            ("\x1b[?1049h", "\x1b[?1049lnext"),
            ("\x1b[?1049h\x1b[?1049l", "\x1b8next"),
            ("\x1b7\r", "\x1b8next"),
        ] {
            for sizes in [&[][..], &[30], &[10], &[10, 30]] {
                let last = last(sizes, before, after);
                assert_eq!(last.trim_end(), "promptnext", "{before:?} {sizes:?}");
            }
        }
    }

    // spec(ap attach): When `ap attach` attaches to an interactive run, its terminal shows the harness's whole screen at once, as `ap run`'s terminal shows it.
    #[test]
    fn an_attach_shows_the_lines_that_esc_d_and_esc_e_moved_to() {
        an_attach_between("one\x1bDtwo\x1bEthree", "\x1bDfour\x1bEfive");
        // At the end of the scroll region, they scroll it.
        an_attach_between(
            "\x1b[2;4r\x1b[2;1Htop\x1b[4;3Hlast\x1bDnew\x1bEline",
            "\x1bEmore",
        );
        // After a full line, xterm doesn't wrap what comes next.
        let full = "x".repeat(80);
        for down in ["\n", "\x0b", "\x0c", "\x1bD"] {
            an_attach_between(&format!("{full}{down}"), "yz");
            an_attach_between(&format!("{full}{down}y"), "z");
        }
    }

    // spec(ap attach): Its terminal also takes the tab stops, autowrap, insert mode, mouse encoding, alternate scroll, and color scheme reports that the harness has set.
    #[test]
    fn an_attach_gets_the_tab_stops() {
        for (before, after) in [
            ("\x1b[5G\x1bH\x1b[12G\x1bH\r", "\ta\tb\tc"),
            ("\x1b[5G\x1bH\r\ta\tb", "\tc\r\td"),
            // One is cleared, or all of them are.
            ("\x1b[9G\x1b[g\r\ta", "\r\tb\tc"),
            ("\x1b[3g\x1b[5G\x1bH\r\ta\tb", "\r\tc\td"),
            // Several at once, to the right and back.
            (
                "\x1b[5G\x1bH\r\x1b[3Ia\x1b[2Zb",
                "\x1b[2Ic\x1b[9Zd\x1b[99Ie",
            ),
            // Both screens share them, and a soft reset keeps them.
            ("\x1b[5G\x1bH\x1b[?1049h\x1b[H", "\ta\x1b[?1049l\r\tb"),
            ("\x1b[5G\x1bH\x1b[!p\r", "\ta\tb"),
            // Every 8 columns again.
            ("\x1b[3g\x1b[5G\x1bH\x1b[?5W\r", "\ta\tb"),
            ("\x1b[3g\x1b[5G\x1bH\x1bc", "\ta\tb"),
        ] {
            an_attach_between(before, after);
        }
        // They don't move a cursor that was never saved, which is at home.
        let mut terminal = avt::Terminal::new(SIZE.columns.into(), SIZE.rows.into()).unwrap();
        terminal.feed(drawn_after(
            "\x1b[5G\x1bH\x1b[?1049h\x1b7\x1b[?1049l\x1b[!p",
        ));
        terminal.feed("\x1b8");
        assert_eq!(terminal.cursor().position(), Some((0, 0)));
        let (keys, _harness) = UnixStream::pair().unwrap();
        let (execs, _run) = execs_with(Some(keys));
        execs.show(false, b"\x1b[5G\x1bH\x1b[76G\x1bH\r");
        // A wider terminal has stops in the columns it gains, and a narrower
        // one gets none past its last column.
        for (columns, tabs, stops_at) in [(100, 13, 88), (40, 1, 4)] {
            execs.resize(Size { columns, ..SIZE }).unwrap();
            let drawn = String::from_utf8(execs.drawn()).unwrap();
            assert_eq!(drawn.contains("\x1b[76G"), columns == 100, "{drawn:?}");
            let mut terminal = avt::Terminal::new(columns.into(), SIZE.rows.into()).unwrap();
            terminal.feed(&drawn);
            terminal.feed("\t".repeat(tabs));
            assert_eq!(terminal.cursor().position(), Some((stops_at, 0)));
        }
    }

    // spec(ap attach): Its terminal also takes the tab stops, autowrap, insert mode, mouse encoding, alternate scroll, and color scheme reports that the harness has set.
    #[test]
    fn an_attach_gets_autowrap_that_is_off_and_what_it_cut_off() {
        let long = format!("{}end", "x".repeat(90));
        for (before, after) in [
            // The last column shows the last character.
            (format!("\x1b[?7l\x1b[5;1H{long}"), format!("Y\r\n{long}")),
            ("\x1b[?7l\x1b[1;75Hx\x1b[20b".to_owned(), "y".to_owned()),
            // A line that wrapped before is drawn as it was.
            (format!("{long}\x1b[?7l\x1b[9H"), long.clone()),
            (
                format!("{long}\x1b[?1049h\x1b[?7l\x1b[H{long}"),
                long.clone(),
            ),
            // It is on again.
            (format!("\x1b[?7l{long}\x1b[?7h\x1b[5H{long}"), long.clone()),
            ("\x1b[?7l\x1b[!p".to_owned(), long.clone()),
            ("\x1b[?7l\x1bc".to_owned(), long.clone()),
            // Some terminals save it with the cursor.
            (
                "\x1b[?7l\x1b[3;3H\x1b7\x1b[?7h".to_owned(),
                format!("\x1b8{long}"),
            ),
            ("\x1b7\x1b[?7l".to_owned(), format!("{long}\x1b8{long}")),
        ] {
            an_attach_between(&before, &after);
        }
        // A wide character has no room in the last column, so xterm draws
        // none, and an emoji stays narrow there.
        let edge = "\x1b[?7l\x1b[1;80H";
        assert_eq!(drawn_after(&format!("{edge}中")), drawn_after(edge));
        // xterm repeats nothing after another sequence, so not that one either.
        assert_eq!(
            drawn_after(&format!("a{edge}中\x1b[?7h\x1b[2b")),
            drawn_after(&format!("a{edge}\x1b[?7h"))
        );
        // It ends the wrap that a full line left.
        an_attach_like(
            &format!("\x1b[?7l{long}\x1b[80G\x1b[?7h"),
            &format!("\x1b[?7l{long}中\x1b[?7h"),
            "yz",
        );
        let drawn = drawn_after(&format!("{edge}\u{2764}\u{fe0f}"));
        assert_eq!(drawn, drawn_after(&format!("{edge}\u{2764}")));
    }

    /// After a full line, the cursor is still in the last column until the next
    /// character wraps, as in xterm. `avt` keeps the wrap for some of these, so
    /// it gets the cursor put where xterm has it.
    // spec(ap attach): When `ap attach` attaches to an interactive run, its terminal shows the harness's whole screen at once, as `ap run`'s terminal shows it.
    #[test]
    fn an_attach_moves_and_erases_from_the_last_column_after_a_full_line() {
        let full = "x".repeat(80);
        for mode in ["", "\x1b[?7l"] {
            let line = format!("{mode}\x1b[4;1Habove\x1b[6;1Hbelow\x1b[5;1H{full}");
            for next in [
                "\x08", "\x1bM", "\x1b[@", "\x1b[A", "\x1b[B", "\x1b[C", "\x1b[D", "\x1b[J",
                "\x1b[1J", "\x1b[2J", "\x1b[K", "\x1b[1K", "\x1b[2K", "\x1b[?J", "\x1b[?K",
                "\x1b[P", "\x1b[X", "\x1b[d",
            ] {
                // `avt` doesn't know the erases with a `?`.
                let xterm = format!("{line}\x1b[80G{}", next.replace('?', ""));
                an_attach_like(&xterm, &format!("{line}{next}"), "yz");
            }
            // These go to the first column, but do nothing outside the scroll
            // region.
            for next in ["\x1b[L", "\x1b[2M"] {
                let xterm = format!("{line}\r{next}");
                an_attach_like(&xterm, &format!("{line}{next}"), "yz");
                an_attach_like(&xterm, &format!("{line}\x1b[9G{next}"), "yz");
                let outside = format!("\x1b[8;9r{line}");
                an_attach_like(&outside, &format!("{outside}{next}"), "yz");
            }
            // Half of a wide character doesn't stay.
            let wide = format!("{mode}{}中", "x".repeat(78));
            an_attach_like(
                &format!("{wide}\x1b[79G\x1b[2X\x1b[80G"),
                &format!("{wide}\x1b[@"),
                "yz",
            );
            let drawn = "\x1b[4;7m";
            an_attach_like(
                &format!("{mode}   a\x1b[2G{drawn}"),
                &format!("{mode}\x1b[41m中\x1b[ma\x1b[2G{drawn}\x1b[@"),
                "yz",
            );
            // Clearing the alternate screen erases too.
            an_attach_like(
                &format!("{line}\x1b[?1049h\x1b[80G"),
                &format!("{line}\x1b[?1049h"),
                "y\x1b[?1049lz",
            );
            an_attach_like(
                &format!("{line}\x1b[?1047h\x1b[?1047l\x1b[80G"),
                &format!("{line}\x1b[?1047h\x1b[?1047l"),
                "yz",
            );
            // The next character still wraps after a tab, or an erase that
            // xterm doesn't know.
            for next in ["\t", "\x1b[2I", "\x1b[3J", "\x1b[3K"] {
                an_attach_like(&line, &format!("{line}{next}"), "yz");
            }
        }
    }

    /// In xterm, `CSI b` repeats a character only right after it was drawn.
    // spec(ap attach): When `ap attach` attaches to an interactive run, its terminal shows the harness's whole screen at once, as `ap run`'s terminal shows it.
    #[test]
    fn an_attach_shows_no_repeats_of_a_character_from_before_another_sequence() {
        an_attach_like("abbbb", "ab\x1b[3b", "yz");
        for next in [
            "\x1b[m",
            "\x1b[H",
            "\x1b[?7h",
            "\x1b7",
            "\x1b(B",
            "\x1b]2;title\x07",
            "\x07",
            "\r",
        ] {
            let other = format!("ab{next}");
            an_attach_like(&other, &format!("{other}\x1b[3b"), "yz");
        }
        // An earlier repeat is one too.
        an_attach_like("abbb", "ab\x1b[2b\x1b[3b", "yz");
        // What combines with a character isn't repeated, and the character is.
        for (text, base) in [
            ("e\u{301}", "e"),
            ("e\u{301}\u{302}", "e"),
            ("中\u{301}", "中"),
            ("\u{2764}\u{fe0f}", "\u{2764}"),
        ] {
            for mode in ["", "\x1b[4h"] {
                let xterm = format!("{mode}{text}{}", base.repeat(3));
                an_attach_like(&xterm, &format!("{mode}{text}\x1b[3b"), "yz");
            }
        }
        an_attach_like("e\x1b[m\u{301}", "e\x1b[m\u{301}\x1b[3b", "yz");
    }

    // spec(ap attach): When `ap attach` attaches to an interactive run, its terminal shows the harness's whole screen at once, as `ap run`'s terminal shows it.
    #[test]
    fn an_attach_moves_to_the_rows_and_columns_that_xterm_does() {
        let region = "\x1b[5;10r\x1b[3;7H";
        let origin = "\x1b[5;10r\x1b[?6h\x1b[3;7H";
        for (from, next, to) in [
            // In origin mode, rows count from the top of the scroll region, and
            // end at its last one.
            (region, "\x1b[2d", "\x1b[2;7H"),
            (region, "\x1b[99d", "\x1b[24;7H"),
            (origin, "\x1b[2d", "\x1b[2;7H"),
            (origin, "\x1b[d", "\x1b[1;7H"),
            (origin, "\x1b[99d", "\x1b[6;7H"),
            (region, "\x1b[e", "\x1b[4;7H"),
            (region, "\x1b[9e", "\x1b[12;7H"),
            (region, "\x1b[99e", "\x1b[24;7H"),
            (origin, "\x1b[2e", "\x1b[5;7H"),
            (origin, "\x1b[99e", "\x1b[6;7H"),
            (region, "\x1b[a", "\x1b[3;8H"),
            (origin, "\x1b[5a", "\x1b[3;12H"),
            (region, "\x1b[99a", "\x1b[3;80H"),
        ] {
            an_attach_like(&format!("{from}{to}"), &format!("{from}{next}"), "yz");
        }
        // After a full line, they move from the last column, and end the wrap.
        let full = "x".repeat(80);
        for (next, to) in [
            ("\x1b[a", "\x1b[1;80H"),
            ("\x1b[e", "\x1b[2;80H"),
            ("\x1b[3d", "\x1b[3;80H"),
        ] {
            an_attach_like(&format!("{full}{to}"), &format!("{full}{next}"), "yz");
        }
    }

    // spec(ap attach): When `ap attach` attaches to an interactive run, its terminal shows the harness's whole screen at once, as `ap run`'s terminal shows it.
    #[test]
    fn an_attach_shows_that_esc_m_scrolls_nothing_outside_the_scroll_region() {
        let lines = "first\x1b[3Htop\x1b[5Hlast\x1b[24Hbelow\x1b[3;5r";
        for (from, to) in [(1, 1), (2, 1), (24, 23)] {
            an_attach_like(
                &format!("{lines}\x1b[{to};4H"),
                &format!("{lines}\x1b[{from};4H\x1bM"),
                "yz",
            );
        }
        an_attach_between(&format!("{lines}\x1b[3;4H\x1bM"), "yz");
    }

    // spec(ap attach): When `ap attach` attaches to an interactive run, its terminal shows the harness's whole screen at once, as `ap run`'s terminal shows it.
    #[test]
    fn an_attach_shows_inserted_blanks_in_the_background_color() {
        for (xterm, before) in [
            ("  text\r\x1b[41m\x1b[2X", "text\r\x1b[41m\x1b[2@"),
            ("\x1b[41m\x1b[80X", "text\r\x1b[41m\x1b[99@"),
            // They show no underline, and aren't inverse.
            (
                "\x1b[41m  \x1b[mtext\r\x1b[4;7;41m",
                "text\r\x1b[4;7;41m\x1b[2@",
            ),
            // So is a wide character that this splits, at the cursor or at the
            // end of the line.
            ("\x1b[41m\x1b[3X\x1b[4Ga\x1b[2G", "中\x1b[41ma\x1b[2G\x1b[@"),
            (
                "\x1b[41m\x1b[80G\x1b[X\r\x1b[X",
                "\x1b[79G\x1b[42m中\r\x1b[41m\x1b[@",
            ),
            (
                "\x1b[41m\x1b[80G\x1b[X\rx\x1b[4h",
                "\x1b[79G\x1b[42m中\r\x1b[41m\x1b[4hx",
            ),
        ] {
            an_attach_like(xterm, before, "yz");
        }
    }

    // spec(ap attach): When `ap attach` attaches to an interactive run, its terminal shows the harness's whole screen at once, as `ap run`'s terminal shows it.
    #[test]
    fn an_attach_shows_what_scrolls_in_in_the_background_color() {
        let full = "x".repeat(80);
        let lines = "first\x1b[3Htop\x1b[4Hnext\x1b[5Hlast\x1b[24Hbelow";
        for region in ["", "\x1b[3;5r"] {
            for (row, next) in [
                // In the last line, and where nothing scrolls.
                (5, "\n"),
                (5, "\x1bD"),
                (5, "\x1bE"),
                (4, "\n"),
                (24, "\n"),
                // In the first line, and where nothing scrolls.
                (3, "\x1bM"),
                (1, "\x1bM"),
                (4, "\x1bM"),
                (4, "\x1b[L"),
                (3, "\x1b[2L"),
                (4, "\x1b[99L"),
                (4, "\x1b[M"),
                (3, "\x1b[2M"),
                (4, "\x1b[99M"),
                (4, "\x1b[S"),
                (9, "\x1b[2S"),
                (9, "\x1b[99S"),
                (4, "\x1b[T"),
                (9, "\x1b[2T"),
                (9, "\x1b[99T"),
            ] {
                let before = format!("{lines}{region}\x1b[{row};4H\x1b[41m");
                // `avt` doesn't go to the first column for `CSI L` and `CSI M`.
                let moves = next.starts_with("\x1b[") && next.ends_with(['L', 'M']);
                let xterm = format!("{before}{}{next}", if moves { "\r" } else { "" });
                an_attach_like(&xterm, &format!("{before}{next}"), "yz");
            }
            // A character that wraps there brings a line too, and so do a wide
            // one that has no room and an emoji that gets wide.
            for row in [5, 24] {
                let line = format!("{lines}{region}\x1b[{row}H\x1b[41m{full}");
                for next in ["y", "中", "\x1b[4hy", "\x1b[80G中", "\x1b[80Gy\x1b[200b"] {
                    an_attach_between(&format!("{line}{next}"), "yz");
                }
                let emoji = "\u{2764}\u{fe0f}";
                let xterm = format!("{line}\x1b[80G\x1b[X\r\n{emoji}");
                an_attach_like(&xterm, &format!("{line}\x1b[80G{emoji}"), "yz");
            }
        }
        // Outside the region, `CSI L` and `CSI M` do nothing, though not in `avt`.
        for (row, next) in [(1, "\x1b[L"), (1, "\x1b[M"), (9, "\x1b[L"), (9, "\x1b[M")] {
            let before = format!("{lines}\x1b[3;5r\x1b[{row};4H\x1b[41m");
            an_attach_like(&before, &format!("{before}{next}"), "yz");
        }
        // Each line gets the color of its time.
        for before in [
            "\x1b[24H\x1b[41m\n\x1b[42m\n\x1b[m\n\x1b[43m\x1b7\x1b[m\x1b8\n",
            "\x1b[24H\x1b[41m\n\x1b[!p\x1b[24H\n",
            // So do the cells that `CSI P` leaves at the end of a line, and a
            // wide character that it splits.
            "text\x1b[41m\r\x1b[2P",
            "text\x1b[41m\r\x1b[99P",
            "text\x1b[41m\x1b[3G\x1b[99P",
            "a中b\x1b[41m\x1b[2G\x1b[P",
            "a中b\x1b[41m\x1b[3G\x1b[P",
        ] {
            an_attach_between(before, "yz");
        }
        an_attach_between(&format!("{full}\x1b[80G\x1b[41m\x1b[P"), "yz");
        // So does the alternate screen that 1049 clears.
        an_attach_between("normal\x1b[41m\x1b[?1049h", "yz\x1b[?1049lmore");
        let drawn_in = |columns, before: &str| {
            let (keys, _harness) = UnixStream::pair().unwrap();
            let (execs, _run) = execs_with(Some(keys));
            execs.resize(Size { columns, ..SIZE }).unwrap();
            execs.show(false, before.as_bytes());
            String::from_utf8(execs.drawn()).unwrap()
        };
        // One column has no room for a wide character, which erases nothing.
        let drawn = drawn_in(1, "\x1b[24Hx\r\x1b[41m中");
        assert!(drawn.contains('x'), "{drawn:?}");
        // Wide characters leave the last of 79 columns empty, in the color of
        // each line that they scroll in.
        let before = "\x1b[41m中\x1b[4999b";
        let [yours, attached] = [before, &drawn_in(79, before)].map(|shown| {
            let mut terminal = avt::Terminal::new(79, SIZE.rows.into()).unwrap();
            terminal.feed(shown);
            let screen = terminal.screen();
            let rows = (0..SIZE.rows.into()).map(|row| screen.row(row).unwrap().cells().to_vec());
            rows.collect::<Vec<_>>()
        });
        assert!(attached == yours, "{attached:?}");
    }

    // spec(ap attach): When `ap attach` attaches to an interactive run, its terminal shows the harness's whole screen at once, as `ap run`'s terminal shows it.
    #[test]
    fn an_attach_moves_up_and_down_to_the_edges_that_xterm_does() {
        for mode in ["\x1b[5;10r", "\x1b[5;10r\x1b[?6h", ""] {
            for row in [1, 2, 4, 5, 6, 9, 10, 11, 24] {
                for next in ['A', 'B', 'E', 'F'] {
                    for count in ["", "3", "99"] {
                        let before = format!("{mode}\x1b[{row};7H\x1b[{count}{next}");
                        an_attach_between(&before, "yz");
                    }
                }
            }
        }
    }

    // spec(ap attach): Its terminal also takes the scroll region, origin mode, G0 and G1 character sets, and saved cursor that the harness has set, so that later output draws there as it does in `ap run`'s terminal.
    #[test]
    fn an_attach_gets_a_cursor_restored_above_the_scroll_region() {
        let full = "x".repeat(80);
        for (save, restore) in [("\x1b7", "\x1b8"), ("\x1b[s", "\x1b[u")] {
            let above = format!("\x1b[?6h\x1b[3;4H{save}\x1b[5;10r{restore}");
            for next in [
                "",
                "text",
                "\n",
                "\x1b[A",
                "\x1b[99A",
                "\x1b[B",
                "\x1b[99B",
                "\x1b[9C",
                "\x1b[99C",
                "\x1b[32m\x1b(0q",
                "\x1b[?7l",
                // The saved cursor is another one by now.
                "text\x1b7",
                "\x1b[?47hother\x1b7",
            ] {
                let before = format!("{above}{next}");
                an_attach_between(&before, "yz\x1b[2Bmore\x1b8back\x1b[Hhome");
            }
            // It waits past the last column.
            an_attach_between(&format!("{above}\r{full}"), "yz");
            let wraps = format!("\x1b[?6h\x1b[3H{full}{save}\x1b[5;10r{restore}");
            an_attach_between(&wraps, "yz");
        }
        // From there, `CSI e` counts from the cursor, and `CSI d` doesn't.
        let above = "\x1b[?6h\x1b[2;4H\x1b7\x1b[5;10r\x1b8";
        for (next, to) in [
            ("\x1b[e", "\x1b[B"),
            ("\x1b[3e", "\x1b[3B"),
            ("\x1b[5e", "\x1b[5B"),
            ("\x1b[99e", "\x1b[99B"),
            ("\x1b[2d", "\x1b[2;4H"),
        ] {
            an_attach_like(&format!("{above}{to}"), &format!("{above}{next}"), "yz");
        }
        // One that was saved below the region goes to its last line.
        let saved = "\x1b[?6h\x1b[20;4H\x1b7\x1b[5;10r";
        an_attach_like(&format!("{saved}\x1b[6;4H"), &format!("{saved}\x1b8"), "yz");
        // It still waits there, and that line keeps its last character.
        let last = "c".repeat(80);
        let saved = format!("\x1b[10H{last}\x1b[?6h\x1b[20H{full}\x1b7\x1b[5;10r");
        let xterm = format!("{saved}\x1b[6H{last}");
        an_attach_like(&xterm, &format!("{saved}\x1b8"), "yz");
    }

    /// `State::saved_cursor` says why the attach doesn't restore such a cursor
    /// from the other screen.
    // spec(ap attach): But if the cursor is above the scroll region in origin mode by then, and only the other screen has saved one there, its terminal saves the cursor itself on the screen in use.
    #[test]
    fn an_attach_saves_a_cursor_that_only_the_other_screen_saved_above_the_region() {
        for (save, restore) in [("\x1b7", "\x1b8"), ("\x1b[s", "\x1b[u")] {
            let above = format!("\x1b[?6h\x1b[3;4H{save}\x1b[5;10r{restore}");
            for before in [
                format!("{above}\x1b[?47h"),
                format!("{above}\x1b[?47hother"),
                format!("{above}\x1b[?1047h"),
                format!("{above}\x1b[?1049h"),
                format!("{above}\x1b[?1049hother"),
                // The screen in use had saved one elsewhere.
                format!("\x1b[?47h\x1b[9;9H{save}\x1b[?47l{above}\x1b[?47h"),
                format!("\x1b[9;9H{save}\x1b[?47h{above}\x1b[?47l"),
                // The normal screen is in use.
                format!("\x1b[?47h{above}\x1b[?47l"),
            ] {
                let after = "yz\x1b[2Bmore\x1b8back\x1b[Hhome\x1b[?47lnormal";
                an_attach_like(&format!("{before}\x1b7"), &before, after);
            }
        }
    }

    // spec(ap attach): Its terminal also takes the tab stops, autowrap, insert mode, mouse encoding, alternate scroll, and color scheme reports that the harness has set.
    #[test]
    fn an_attach_gets_insert_mode_and_what_it_moved() {
        for (before, after) in [
            ("text\r\x1b[4hin", "sert"),
            ("text\r\x1b[4h中", "文"),
            ("text\r\x1b[4hx\x1b[3b", "y"),
            // This fills the screen, and goes on.
            ("text\r\x1b[4hx\x1b[4999b", "y"),
            ("text\r\x1b[4h中\x1b[4999b", "y"),
            // What is inserted at the end of a line goes on in the next one,
            // and moves what is there too.
            ("\x1b[2Hsecond\x1b[1;79H\x1b[4habcd", "ef"),
            ("\x1b[2Hsecond\x1b[1;80Hx\x1b[80G\x1b[4h中", "文"),
            // Here the next line is a new one, or the same one.
            ("\x1b[23Habove\x1b[24;79H\x1b[4habcd", "ef"),
            ("\x1b[2;4r\x1b[24Hlast\x1b[24;79H\x1b[4habcd", "ef"),
            // With no autowrap, the last column shows the last character.
            ("\x1b[?7l\x1b[1;75Habcdef\x1b[4h\x1b[1;78Hxyzw", "v\rstart"),
            // It is off again.
            ("text\r\x1b[4h\x1b[4l", "over"),
            ("text\r\x1b[4h\x1b[!p", "over"),
            ("\x1b[4h\x1bctext\r", "over"),
        ] {
            an_attach_between(before, after);
        }
    }

    // spec(ap attach): Its terminal also takes the scroll region, origin mode, G0 and G1 character sets, and saved cursor that the harness has set, so that later output draws there as it does in `ap run`'s terminal.
    #[test]
    fn an_attach_gets_the_character_sets_and_what_they_drew() {
        an_attach_between("\x1b(0lqk\x1b(B lqk \x1b(0x", "tqu\x1b(Btqu");
        an_attach_between("\x1b)0a\x0eqqq", "qqq\x0fqqq");
        an_attach_between("\x1b)0a\x0eq\x0fq", "qqq\x0eqqq");
        an_attach_between("\x1b(0q\x1b[!pq", "q");
        // A saved cursor has its sets, which `avt` doesn't follow.
        for (before, after) in [
            ("\x1b(0\x1b7\x1b(B", "\x1b8"),
            ("\x1b(0\x1b7\x1b(B\x1b8", ""),
        ] {
            let drawn = drawn_after(before);
            assert!(drawn.contains("\x1b(0\x1b7"), "{drawn:?}");
            assert_eq!(
                drawn.ends_with("\x1b(0\x1b>\x1b[?1l\x1b[?2004l"),
                after.is_empty()
            );
        }
    }

    // spec(ap attach): Its terminal also takes the scroll region, origin mode, G0 and G1 character sets, and saved cursor that the harness has set, so that later output draws there as it does in `ap run`'s terminal.
    #[test]
    fn an_attach_gets_the_saved_cursor() {
        for (save, restore) in [
            ("\x1b7", "\x1b8"),
            ("\x1b[s", "\x1b[u"),
            ("\x1b[?1048h", "\x1b[?1048l"),
        ] {
            let left = format!("\x1b[?1049h\x1b[4;7H{save}\x1b[?1049lnormal");
            an_attach_between(&left, &format!("\x1b[?47h{restore}back"));
            let moved = format!("\x1b[4;7H\x1b[1;32m{save}\x1b[0m\x1b[20;2Hthere");
            an_attach_between(&moved, &format!("{restore}back"));
            an_attach_between(&format!("{moved}{restore}back"), "more");
            // With the origin mode and the region it was saved in.
            let region = format!("\x1b[5;10r\x1b[?6h\x1b[2;2H{save}\x1b[?6l\x1b[20;2Hthere");
            an_attach_between(&region, &format!("{restore}back\x1b[Hhome"));
        }
        // Nothing is saved, so it goes home.
        an_attach_between("\x1b[4;7H\x1b[31mred", "\x1b8home");
        an_attach_between("\x1b[4;7H\x1b[31mred\x1b8home", "more");
        // With a parameter, `CSI s` saves nothing, though `avt` saves.
        let drawn = drawn_after("\x1b[4;7H\x1b[5s");
        assert_eq!(drawn, drawn_after("\x1b[4;7H"));
        // The region has moved away from it.
        an_attach_between(
            "\x1b[?6h\x1b[2;4H\x1b7\x1b[?6l\x1b[3;5r\x1b[9;9H",
            "\x1b[r\x1b8back",
        );
        // Past the last column.
        let full = "x".repeat(80);
        an_attach_between(&format!("\x1b[4;1H{full}\x1b7\x1b[H"), "\x1b8wrapped");
        // Drawing a cursor that waits where nothing was drawn saves none, and
        // leaves what is before it.
        let short = "y".repeat(79);
        an_attach_between(&format!("\x1b[2H{short}\x1b[H{full}\x1b[S"), "\x1b8home");
    }

    #[test]
    fn an_attach_shows_each_screen_whatever_mode_switched_to_it() {
        for mode in [47, 1047, 1049] {
            let (enter, leave) = (format!("\x1b[?{mode}h"), format!("\x1b[?{mode}l"));
            // The cursor is shared, so the text goes on from where it was.
            let entered = format!("\x1b[3;5Hnormal{enter}\x1b[31malternate");
            an_attach_between(&entered, &format!("more{leave}normal again"));
            an_attach_between(&format!("{entered}{leave}normal again"), "more");
            // Each screen has its own saved cursor.
            let saved = format!("\x1b[9;9H\x1b[1m\x1b7\x1b[0m{enter}\x1b[7;7H\x1b[0;32m\x1b7");
            an_attach_between(&saved, &format!("\x1b[H\x1b8a{leave}\x1b8b"));
            // The scroll region is shared too.
            let region = format!("\x1b[5;10r\x1b[?6h{enter}\x1b[6;1Hlast");
            an_attach_between(
                &region,
                &format!("\nscrolled{leave}\x1b[6;1Hlast\nscrolled"),
            );
        }
        // What 47 left on the alternate screen shows again, and so does the
        // cursor that was saved there.
        for (enter, leave) in [("\x1b[?47h", "\x1b[?47l"), ("\x1b[?1047h", "\x1b[?47l")] {
            let left = format!("normal{enter}\x1b[4;4Hleft\x1b7{leave}\x1b[H\x1b[31mred");
            an_attach_between(&left, &format!("{enter}\x1b8more{leave}normal"));
        }
        // Leaving with 1047 clears the screen that it leaves.
        an_attach_between(
            "\x1b[?1047hold\x1b[?1047l\x1b[?1047h\x1b[Hnew",
            "\x1b[?1047l",
        );
    }

    // spec(ap attach): A sequence that the harness has begun and not ended, such as a title or an image, goes on there, but one that is longer than 8 KiB by then shows nothing there.
    #[test]
    fn an_attach_goes_on_with_a_string_that_has_not_ended() {
        for (begun, rest) in [
            ("\x1b]0;half a ", "title\x07"),
            ("\x1b]0;half a ", "title\x1b\\"),
            ("\x1b]8;;https://exam", "ple.com\x1b\\"),
            // `CAN` ends a string, and so does the start of a sequence.
            ("\x1b]0;half a ", "title\x18"),
            ("\x1b]0;half a ", "title\x1b[31m"),
        ] {
            let before = format!("shown{begun}");
            an_attach_between(&before, &format!("{rest}after"));
            assert!(drawn_after(&before).ends_with(begun));
            // Once it has ended, nothing is left of it.
            an_attach_between(&format!("{before}{rest}"), "after");
            // Of a long one, only its end is there to read.
            let long = format!("{before}{}", "A".repeat(9 * 1024));
            let drawn = drawn_after(&long);
            assert!(!drawn.contains("AAAAA"), "{drawn:?}");
            let shows = |shown: &str| {
                let mut terminal = avt::Terminal::new(80, 24).unwrap();
                terminal.feed(shown);
                terminal.feed(rest);
                terminal.feed("after");
                terminal.dump()
            };
            assert_eq!(shows(&drawn), shows(&long), "{drawn:?}");
        }
    }

    // spec(ap attach): A sequence that holds an image for kitty goes on there even if it is longer, because no terminal gets any of it before it is whole.
    // spec(ap attach): So does a DCS, such as a Sixel image, for the same reason.
    #[test]
    fn an_attach_in_the_middle_of_a_sequence_that_is_held_gets_all_of_it() {
        for (start, length, rest) in [
            // The longest image that the filter passes, without what ends it.
            (&b"\x1b_Ga=T;"[..], MAX_BODY - 2, &b"\x1b\\after"[..]),
            // More than one message holds.
            (b"\x1bPq", 2 * MAX_BODY, b"\x1b\\after"),
            // The set is chosen, and its name hasn't come yet.
            (b"\x1b(", 2, b"0after"),
        ] {
            let mut sequence = start.to_vec();
            sequence.resize(length, b'A');
            let (keys, _harness) = UnixStream::pair().unwrap();
            let (execs, _run) = execs_with(Some(keys));
            let mut filter = Filter::default();
            execs.show(false, &filter.push(&sequence));
            let (theirs, mut attach) = UnixStream::pair().unwrap();
            let taking = Arc::clone(&execs);
            thread::spawn(move || taking.attach(theirs, false));
            assert_eq!(
                read_from_run(&mut attach).unwrap(),
                Some(FromRun::Attached(true))
            );
            execs.show(false, &filter.push(rest));
            execs.show(false, b"out");
            let shown = read_until(&mut attach, b"out").concat();
            sequence.extend(rest);
            assert!(shown.ends_with(&sequence), "{}", start.escape_ascii());
            assert!(shown.len() < sequence.len() + 1024, "{}", shown.len());
        }
    }

    /// What a terminal reports, as what it is sent sets it: `vte` reads each
    /// sequence, the kitty keyboard protocol says what its own do, and xterm
    /// has one mouse encoding at a time.
    #[derive(Default, Debug, PartialEq)]
    struct Reports {
        alternate: usize,
        /// The flags of each screen, with those that came before them.
        flags: [Vec<vte::ansi::KeyboardModes>; 2],
        focus: bool,
        other_keys: Option<String>,
        mouse_encoding: Option<u16>,
        /// Terminals differ on whether it is on at first.
        alternate_scroll: Option<bool>,
        color_scheme: bool,
    }

    /// Synchronized output has no time limit here, because none is sent.
    #[derive(Default)]
    struct Never;

    impl vte::ansi::Timeout for Never {
        fn set_timeout(&mut self, _: Duration) {}

        fn clear_timeout(&mut self) {}

        fn pending_timeout(&self) -> bool {
            false
        }
    }

    impl Reports {
        fn after(shown: &str) -> Reports {
            let mut reports = Reports::default();
            let mut parser = vte::ansi::Processor::<Never>::new();
            parser.advance(&mut reports, shown.as_bytes());
            reports
        }

        fn set(&mut self, mode: vte::ansi::PrivateMode, on: bool) {
            use vte::ansi::{NamedPrivateMode, PrivateMode};
            match mode {
                PrivateMode::Named(NamedPrivateMode::ReportFocusInOut) => self.focus = on,
                PrivateMode::Named(NamedPrivateMode::SwapScreenAndSetRestoreCursor)
                | PrivateMode::Unknown(47 | 1047) => self.alternate = on.into(),
                PrivateMode::Named(NamedPrivateMode::AlternateScroll) => {
                    self.alternate_scroll = Some(on);
                }
                PrivateMode::Unknown(2031) => self.color_scheme = on,
                PrivateMode::Named(NamedPrivateMode::Utf8Mouse | NamedPrivateMode::SgrMouse)
                | PrivateMode::Unknown(1015 | 1016) => {
                    let encoding = Some(mode.raw());
                    if on {
                        self.mouse_encoding = encoding;
                    } else if self.mouse_encoding == encoding {
                        self.mouse_encoding = None;
                    }
                }
                _ => {}
            }
        }
    }

    impl vte::ansi::Handler for Reports {
        fn set_private_mode(&mut self, mode: vte::ansi::PrivateMode) {
            self.set(mode, true);
        }

        fn unset_private_mode(&mut self, mode: vte::ansi::PrivateMode) {
            self.set(mode, false);
        }

        fn push_keyboard_mode(&mut self, mode: vte::ansi::KeyboardModes) {
            let flags = &mut self.flags[self.alternate];
            if flags.is_empty() {
                flags.push(vte::ansi::KeyboardModes::NO_MODE);
            }
            flags.push(mode);
        }

        fn pop_keyboard_modes(&mut self, count: u16) {
            let flags = &mut self.flags[self.alternate];
            flags.truncate(flags.len().saturating_sub(count.into()));
        }

        fn set_keyboard_mode(
            &mut self,
            mode: vte::ansi::KeyboardModes,
            behavior: vte::ansi::KeyboardModesApplyBehavior,
        ) {
            use vte::ansi::KeyboardModesApplyBehavior::{Difference, Replace, Union};
            let flags = &mut self.flags[self.alternate];
            let last = flags.pop().unwrap_or(vte::ansi::KeyboardModes::NO_MODE);
            flags.push(match behavior {
                Replace => mode,
                Union => last | mode,
                Difference => last - mode,
            });
        }

        fn set_modify_other_keys(&mut self, mode: vte::ansi::ModifyOtherKeys) {
            self.other_keys = match mode {
                vte::ansi::ModifyOtherKeys::Reset => None,
                mode => Some(format!("{mode:?}")),
            };
        }

        fn reset_state(&mut self) {
            *self = Reports::default();
        }
    }

    // spec(ap attach): Its terminal also takes the kitty keyboard protocol, modifyOtherKeys, and focus reports that the harness has turned on, so that your keys reach the harness in the form it expects.
    #[test]
    fn an_attach_gets_the_keyboard_protocol_modify_other_keys_and_focus_reports() {
        for before in [
            "\x1b[>1u",
            "\x1b[>1u\x1b[>5u\x1b[>31u\x1b[<u",
            "\x1b[>1u\x1b[>5u\x1b[=2;2u",
            "\x1b[>7u\x1b[=2;3u",
            "\x1b[=5u",
            // The two screens each have their own.
            "\x1b[>1u\x1b[?1049h\x1b[>5u\x1b[>7u",
            "\x1b[>1u\x1b[?1047h\x1b[>5u",
            "\x1b[>1u\x1b[?1049h\x1b[>5u\x1b[?1049l",
            "\x1b[>1u\x1b[?1047h\x1b[>5u\x1b[?1047l",
            "\x1b[?1004h",
            "\x1b[>4;2m",
            "\x1b[>4;1m\x1b[?1004h\x1b[>1u",
        ] {
            let (yours, drawn) = (Reports::after(before), drawn_after(before));
            assert_ne!(yours, Reports::default(), "{before:?}");
            assert_eq!(Reports::after(&drawn), yours, "{before:?} {drawn:?}");
        }
        for before in [
            "\x1b[>1u\x1b[>5u\x1b[<2u",
            "\x1b[>1u\x1b[<9u",
            "\x1b[?1004h\x1b[?1004l",
            "\x1b[>4;2m\x1b[>4;0m",
            "\x1b[>4;2m\x1b[>4m",
            "\x1b[>4;2m\x1b[>m",
            "\x1b[>4;2m\x1b[>4n",
            "\x1b[>1u\x1b[?1004h\x1b[>4;2m\x1bc",
            // A soft reset clears them on both screens, as kitty does.
            "\x1b[>1u\x1b[?1049h\x1b[>5u\x1b[?1049l\x1b[>4;2m\x1b[!p",
        ] {
            let drawn = drawn_after(before);
            assert_eq!(drawn, drawn_after(""), "{before:?}");
        }
        // A terminal forgets the oldest flags once it holds 8, as kitty does.
        let pushed: String = (1..=9).map(|flags| format!("\x1b[>{flags}u")).collect();
        let drawn = drawn_after(&pushed);
        assert!(drawn.contains("\x1b[=2;1u\x1b[>3u"), "{drawn:?}");
        assert!(drawn.contains("\x1b[>8u\x1b[>9u"), "{drawn:?}");
    }

    // spec(ap attach): Its terminal also takes the tab stops, autowrap, insert mode, mouse encoding, alternate scroll, and color scheme reports that the harness has set.
    #[test]
    fn an_attach_gets_the_mouse_encoding_alternate_scroll_and_color_scheme_reports() {
        for before in [
            "\x1b[?1000;1015h",
            "\x1b[?1003;1016h",
            // The last encoding counts, and only turning off that one does.
            "\x1b[?1006h\x1b[?1016h",
            "\x1b[?1016h\x1b[?1006h",
            "\x1b[?1015h\x1b[?1005h\x1b[?1015l",
            // Some terminals have alternate scroll on until it is turned off.
            "\x1b[?1007h",
            "\x1b[?1007l",
            "\x1b[?2031h",
            "\x1b[?1016h\x1b[?1007h\x1b[?2031h\x1b[!p",
        ] {
            let (yours, drawn) = (Reports::after(before), drawn_after(before));
            assert_ne!(yours, Reports::default(), "{before:?}");
            assert_eq!(Reports::after(&drawn), yours, "{before:?} {drawn:?}");
        }
        for before in [
            "\x1b[?1006h\x1b[?1016h\x1b[?1016l",
            "\x1b[?2031h\x1b[?2031l",
            "\x1b[?1016h\x1b[?1007h\x1b[?2031h\x1bc",
        ] {
            assert_eq!(drawn_after(before), drawn_after(""), "{before:?}");
        }
    }

    #[test]
    fn a_resize_reaches_the_harness_s_screen_and_the_run() {
        let (keys, mut harness) = UnixStream::pair().unwrap();
        let (execs, _run) = execs_with(Some(keys));
        let size = Size {
            rows: 100,
            columns: 300,
        };
        execs.resize(size).unwrap();
        let mut body = 100u16.to_le_bytes().to_vec();
        body.extend_from_slice(&300u16.to_le_bytes());
        assert_eq!(read_frame(&mut harness).unwrap(), Some((RESIZE, body)));
        // Each cell is in another color than the one before, so the screen
        // takes many pieces to draw, and only a screen of the new size holds
        // them all.
        let mut shown = Vec::new();
        for cell in 0..100 * 300 {
            shown.extend_from_slice(format!("\x1b[{}mx", 31 + cell % 2).as_bytes());
        }
        execs.show(false, &shown);
        let (theirs, mut attach) = UnixStream::pair().unwrap();
        let taking = Arc::clone(&execs);
        thread::spawn(move || taking.attach(theirs, false));
        assert_eq!(
            read_from_run(&mut attach).unwrap(),
            Some(FromRun::Attached(true))
        );
        execs.show(false, b"out");
        let pieces = read_until(&mut attach, b"out");
        assert!(pieces.len() > 1, "{}", pieces.len());
        assert!(pieces.iter().all(|piece| piece.len() <= MAX_OUTPUT));
        assert_eq!(drawn_at(size, &pieces.concat()), drawn_at(size, &shown));
    }

    #[test]
    fn an_attach_gets_the_output_it_has_not_taken_once_the_run_ends() {
        let (execs, _run) = execs();
        let (theirs, mut attach) = UnixStream::pair().unwrap();
        execs.attach(theirs, false);
        // Nothing reads `attach` yet, so the output waits for it.
        let chunk = vec![b'x'; MAX_OUTPUT];
        for _ in 0..ATTACH_WINDOW {
            execs.show(false, &chunk);
        }
        // The run ends while the output still waits. Once `finish` returns,
        // no writer is left, so `ap run` can exit. The limit is a guard
        // against a hang, far past what writing it takes.
        let finishing = Arc::clone(&execs);
        let finished = thread::spawn(move || {
            finishing.finish(Duration::from_secs(60));
            let written = finishing.written.lock().unwrap();
            written.try_recv()
        });
        let mut read = || read_from_run(&mut attach).unwrap();
        assert_eq!(read(), Some(FromRun::Attached(false)));
        let mut written = 0;
        loop {
            match read() {
                Some(FromRun::Stdout(bytes)) if bytes == chunk => written += 1,
                None => break,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(written, ATTACH_WINDOW);
        assert_eq!(
            finished.join().unwrap(),
            Err(mpsc::TryRecvError::Disconnected)
        );
    }

    // spec(ap attach): If `ap attach` falls too far behind the run's output, it says so on standard error and exits with status 125, and the run goes on.
    #[test]
    fn an_attach_that_falls_behind_is_cut_off_and_the_run_goes_on() {
        let (execs, _run) = execs();
        let (theirs, mut attach) = UnixStream::pair().unwrap();
        // A headless run reads nothing from it, so this returns at once.
        execs.attach(theirs, false);
        // Nothing reads `attach` until it is cut off, which never waits.
        let chunk = vec![b'x'; MAX_OUTPUT];
        let mut shown = 0;
        while !execs.attached().is_empty() {
            execs.show(false, &chunk);
            shown += 1;
        }
        let mut read = || read_from_run(&mut attach).unwrap();
        assert_eq!(read(), Some(FromRun::Attached(false)));
        let mut written = 0;
        loop {
            match read() {
                Some(FromRun::Stdout(bytes)) if bytes == chunk => written += 1,
                Some(FromRun::End(End::Failed(status, reason))) => {
                    assert_eq!(status, FAILED_STATUS);
                    assert_eq!(reason, "fell too far behind the run's output");
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(read(), None);
        // Everything before the message that found it full.
        assert_eq!(written, shown - 1);
        assert!(written >= ATTACH_WINDOW, "{written}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_gui_attach_gets_the_screen_and_what_its_window_sends_reaches_the_run() {
        let (mut execs, mut run) = execs();
        // The screen's descriptors are a stream here, so the test can see
        // that the same one arrives.
        let (ours, shared) = UnixStream::pair().unwrap();
        let shared = Mutex::new(Some(shared));
        Arc::get_mut(&mut execs).unwrap().screens = Box::new(move || {
            let shared = shared.lock().unwrap().take().ok_or("shared once")?;
            Ok([shared.try_clone().unwrap().into(), shared.into()])
        });
        let (theirs, attach) = UnixStream::pair().unwrap();
        let taking = Arc::clone(&execs);
        let attached = thread::spawn(move || taking.attach(theirs, true));
        let (answer, files) = read_attached(&attach).unwrap().unwrap();
        assert_eq!(answer, FromRun::Attached(false));
        assert_eq!(files.len(), 2);
        for file in files {
            let mut got = UnixStream::from(file);
            (&ours).write_all(b"x").unwrap();
            let mut byte = [0];
            got.read_exact(&mut byte).unwrap();
            assert_eq!(byte, *b"x");
        }

        // What its window sends goes to the run process.
        let events = [InputEvent {
            kind: 1,
            code: 272,
            value: 1,
        }];
        send_open_display(&mut &attach).unwrap();
        send_keymap(&mut &attach, b"keymap").unwrap();
        send_layout(&mut &attach, 1, 16).unwrap();
        send_events(&mut &attach, Kind::Pointer, &events).unwrap();
        assert_eq!(read_frame(&mut run).unwrap(), Some((DISPLAY, Vec::new())));
        assert_eq!(
            read_frame(&mut run).unwrap(),
            Some((KEYMAP, b"keymap".to_vec()))
        );
        assert_eq!(
            read_frame(&mut run).unwrap(),
            Some((LAYOUT, vec![1, 0, 0, 0, 16, 0, 0, 0]))
        );
        let (tag, body) = read_frame(&mut run).unwrap().unwrap();
        assert_eq!(tag, EVENTS);
        assert_eq!(read_events(&body), Some((Kind::Pointer, events.to_vec())));

        // A keymap that the run process would refuse ends what it reads,
        // and the run process gets nothing more from it.
        send_keymap(&mut &attach, &vec![b'x'; MAX_KEYMAP + 1]).unwrap();
        attached.join().unwrap();
        let _ = send_open_display(&mut &attach);
        run.set_nonblocking(true).unwrap();
        let error = read_frame(&mut run).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_gui_attach_to_a_run_that_shares_no_screen_is_told_why_and_the_run_goes_on() {
        let (execs, _run) = execs();
        let (theirs, mut attach) = UnixStream::pair().unwrap();
        execs.attach(theirs, true);
        let mut read = || read_from_run(&mut attach).unwrap();
        assert_eq!(
            read(),
            Some(FromRun::End(End::Failed(
                FAILED_STATUS,
                "no screen".to_owned()
            )))
        );
        assert_eq!(read(), None);
        assert!(execs.attached().is_empty());
        // The run goes on, and an attach with no window still attaches.
        let (theirs, mut attach) = UnixStream::pair().unwrap();
        execs.attach(theirs, false);
        assert_eq!(
            read_from_run(&mut attach).unwrap(),
            Some(FromRun::Attached(false))
        );
    }

    #[test]
    fn the_runtime_directory_is_xdg_s_or_the_store_s() {
        let store = Path::new("/home/me/.local/share/ap");
        assert_eq!(
            runtime_dir(Some(OsStr::new("/run/user/1000")), store),
            Path::new("/run/user/1000/ap")
        );
        for unset in [None, Some(OsStr::new("")), Some(OsStr::new("run"))] {
            assert_eq!(
                runtime_dir(unset, store),
                Path::new("/home/me/.local/share/ap/runtime")
            );
        }
    }

    #[test]
    fn output_and_the_end_read_back() {
        let mut stream = Vec::new();
        push_frame(&mut stream, STDOUT, b"out");
        push_frame(&mut stream, STDERR, b"");
        push_frame(&mut stream, FAILED, b"\x7cthe guest didn't finish");
        push_frame(&mut stream, OPEN, b"-x\x1b");
        push_frame(&mut stream, MODEL, b"claude-opus-5-5");
        push_frame(&mut stream, LEFT_OUT, b"");
        let calls = [Some(Call::List), None].map(|call| FromRun::Call(7, call));
        for call in &calls {
            send_to_exec(&mut stream, call).unwrap();
        }
        push_frame(&mut stream, EXITED, &[3]);
        let mut reader = stream.as_slice();
        let mut read = || read_from_run(&mut reader).unwrap();
        assert_eq!(read(), Some(FromRun::Stdout(b"out".to_vec())));
        assert_eq!(read(), Some(FromRun::Stderr(Vec::new())));
        assert_eq!(
            read(),
            Some(FromRun::End(End::Failed(
                124,
                "the guest didn't finish".to_owned()
            )))
        );
        assert_eq!(read(), Some(FromRun::Open(b"-x\x1b".to_vec())));
        assert_eq!(read(), Some(FromRun::Model(b"claude-opus-5-5".to_vec())));
        assert_eq!(read(), Some(FromRun::LeftOut));
        assert_eq!(calls.map(Some), [read(), read()]);
        assert_eq!(read(), Some(FromRun::End(End::Exited(3))));
        assert_eq!(read(), None);
    }

    // spec(ap stop): If the harness exits after `SIGTERM`, the run's `ap run` exits with the harness's status.
    #[test]
    fn ap_run_hears_that_the_vm_is_off_while_it_reads_no_output() {
        let file = |stream| File::from(OwnedFd::from(stream));
        let ((stream, mut ap_run), (vm_off, mut hears)) =
            (UnixStream::pair().unwrap(), UnixStream::pair().unwrap());
        let output = Arc::new(ToRun::new(file(stream), file(vm_off)));
        // As a message that waits for `ap run` to read holds it.
        let sending = output.file.lock().unwrap();
        let ending = Arc::clone(&output);
        let off = thread::spawn(move || ending.off());
        // A guard against a hang.
        hears
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        hears.read_exact(&mut [0]).unwrap();
        assert!(off.join().unwrap());
        // A stop leaves the run process to hand over the rest, however long
        // `ap run` takes to read it.
        assert!(!output.outlasts(|_| Instant::now()));
        drop(sending);

        output.send(b"rest");
        output.end(b"end");
        output.send(b"nothing");
        drop(output);
        let mut read = Vec::new();
        ap_run.read_to_end(&mut read).unwrap();
        assert_eq!(read, b"restend");
    }

    // spec(ap stop): It sends the harness `SIGTERM`, and powers the VM off if the harness hasn't exited 10 seconds later.
    #[test]
    fn a_stop_that_powers_the_vm_off_leaves_no_end_to_report() {
        let file = |stream| File::from(OwnedFd::from(stream));
        let ((stream, _to_run), (vm_off, _hears)) =
            (UnixStream::pair().unwrap(), UnixStream::pair().unwrap());
        let output = ToRun::new(file(stream), file(vm_off));
        assert!(output.outlasts(|_| Instant::now()));
        assert!(!output.off());
    }

    // spec(Run): **Terminal output.** Bytes from the guest are filtered before they reach your terminal.
    // spec(Grants): `ap` does the same with any name, path, host, or reason that it shows and that a source, an agent, or a guest chose, with any other text that a source names in a build's warnings and errors, with the reason that it gives a client for a session it refuses to start, and with what the processes behind a run's VM, network, and shares write to standard error.
    #[test]
    fn a_reason_from_the_run_process_reads_back_escaped() {
        // As a VMM that the guest took over could send it.
        let mut stream = Vec::new();
        push_frame(
            &mut stream,
            FAILED,
            "\x7d\x1b]52;c;aGk=\x07\u{202e}clipped".as_bytes(),
        );
        // `ap run`, `ap exec`, and `ap attach` each print the reason this
        // reads.
        let failed = read_from_run(&mut stream.as_slice()).unwrap();
        let expected = End::Failed(125, r"\u{1b}]52;c;aGk=\u{7}\u{202e}clipped".to_owned());
        assert_eq!(failed, Some(FromRun::End(expected)));
    }

    // spec(Grants): `ap` does the same with any name, path, host, or reason that it shows and that a source, an agent, or a guest chose, with any other text that a source names in a build's warnings and errors, with the reason that it gives a client for a session it refuses to start, and with what the processes behind a run's VM, network, and shares write to standard error.
    #[test]
    fn what_the_run_s_processes_say_shows_a_line_at_a_time_escaped() {
        let said = "\x1b]52;c;aGk=\x07\u{202e}clipped\n\nthread 'vcpu' panicked\r\nunended";
        let mut terminal = Vec::new();
        show_said(said.as_bytes(), &mut terminal);
        let shown =
            "\\u{1b}]52;c;aGk=\\u{7}\\u{202e}clipped\n\nthread 'vcpu' panicked\\u{d}\nunended\n";
        assert_eq!(String::from_utf8(terminal).unwrap(), shown);

        let long = vec![b'x'; LONGEST_SAID as usize + 1];
        let mut terminal = Vec::new();
        show_said(&[&long[..], b"\n"].concat()[..], &mut terminal);
        let parts = [&long[1..], b"\nx\n"].concat();
        assert_eq!(terminal, parts);
    }

    #[test]
    fn a_log_reads_back_up_to_a_message_still_being_written() {
        let mut log = Vec::new();
        write_log(&mut log, false, b"out").unwrap();
        write_log(&mut log, true, b"").unwrap();
        write_log(&mut log, true, b"err").unwrap();
        write_decision(&mut log, 7, "allow  example.com:443  NETWORK +example.com").unwrap();
        write_log(&mut log, false, b"cut").unwrap();
        let mut reader = &log[..log.len() - 1];
        let mut read = || read_log(&mut reader).unwrap();
        assert_eq!(read(), Some(Logged::Stdout(b"out".to_vec())));
        assert_eq!(read(), Some(Logged::Stderr(b"err".to_vec())));
        assert_eq!(
            read(),
            Some(Logged::Decision(
                7,
                "allow  example.com:443  NETWORK +example.com".to_owned()
            ))
        );
        assert_eq!(read(), None);
        let mut other = Vec::new();
        push_frame(&mut other, EXITED, &[0]);
        assert!(read_log(&mut &other[..]).is_err());
    }

    /// A file on a disk that has `room` for so many bytes more, and that
    /// fails to cut the file while `stuck`.
    struct Disk {
        file: File,
        room: usize,
        stuck: bool,
    }

    impl Write for Disk {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let room = bytes.len().min(self.room);
            if room == 0 {
                return Err(io::ErrorKind::StorageFull.into());
            }
            let taken = self.file.write(&bytes[..room])?;
            self.room -= taken;
            Ok(taken)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Append for Disk {
        fn cut(&mut self, len: u64) -> io::Result<()> {
            match self.stuck {
                true => Err(io::ErrorKind::StorageFull.into()),
                false => self.file.cut(len),
            }
        }
    }

    // spec(ap logs): Where a write to the log fails, as when the disk is full, the log leaves out what that write held, and keeps what comes before and after it.
    #[test]
    fn a_write_that_fails_part_way_leaves_the_rest_of_the_log_readable() {
        let path = std::env::temp_dir().join(format!("ap-runs-cut-log-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // As the store makes a log.
        let file = File::options().append(true).create_new(true).open(&path);
        let disk = Disk {
            file: file.unwrap(),
            room: usize::MAX,
            stuck: false,
        };
        let mut output = Log::after(disk, 0);
        let mut keeper = output.clone();
        let disk = Arc::clone(&output.0);
        let set = |room, stuck| {
            let disk = &mut disk.lock().unwrap().file;
            (disk.room, disk.stuck) = (room, stuck);
        };
        let read = || {
            let file = std::fs::read(&path).unwrap();
            let mut reader = &file[..];
            let mut parts = Vec::new();
            while let Some(part) = read_log(&mut reader).unwrap() {
                parts.push(part);
            }
            parts
        };
        let mut whole = vec![
            Logged::Stdout(b"before".to_vec()),
            Logged::Decision(1, "allow  before.example".to_owned()),
        ];
        write_log(&mut output, false, b"before").unwrap();
        write_decision(&mut keeper, 1, "allow  before.example").unwrap();

        // The disk takes the first message of the write, and part of the next.
        set(MAX_BODY + 100, false);
        assert!(write_log(&mut output, false, &[b'x'; 2 * MAX_BODY]).is_err());
        assert_eq!(read(), whole);
        // While a part of a message can't be cut off, nothing may follow it.
        set(100, true);
        assert!(write_log(&mut output, false, &[b'x'; MAX_BODY]).is_err());
        set(usize::MAX, true);
        assert!(write_decision(&mut keeper, 2, "deny   lost.example").is_err());
        assert_eq!(read(), whole);

        set(usize::MAX, false);
        write_log(&mut output, true, b"after").unwrap();
        write_decision(&mut keeper, 3, "deny   after.example").unwrap();
        whole.push(Logged::Stderr(b"after".to_vec()));
        whole.push(Logged::Decision(3, "deny   after.example".to_owned()));
        assert_eq!(read(), whole);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn output_longer_than_a_message_reads_back_whole() {
        // A session's transcript, such as a long prompt, can be longer than
        // the most a reader of the log takes in one message.
        let long: Vec<u8> = (0..2 * MAX_BODY + 1).map(|i| i as u8).collect();
        let mut log = Vec::new();
        write_log(&mut log, false, &long).unwrap();
        write_log(&mut log, true, b"err").unwrap();
        let mut reader = &log[..];
        let mut read = Vec::new();
        let after = loop {
            match read_log(&mut reader).unwrap() {
                Some(Logged::Stdout(bytes)) => read.extend(bytes),
                other => break other,
            }
        };
        assert_eq!(read, long);
        assert_eq!(after, Some(Logged::Stderr(b"err".to_vec())));
    }

    #[test]
    fn a_keymap_goes_as_its_bytes_in_a_frame_of_its_own() {
        for keymap in [&b"xkb_keymap {};"[..], b""] {
            let mut message = Vec::new();
            send_keymap(&mut message, keymap).unwrap();
            let read = read_frame(&mut &message[..]).unwrap();
            assert_eq!(read, Some((KEYMAP, keymap.to_vec())));
        }
    }

    #[test]
    fn a_layout_goes_as_its_index_and_the_locks_in_a_frame_of_its_own() {
        for (index, locked) in [(0, 0), (3, 16), (u32::MAX, u32::MAX)] {
            let mut message = Vec::new();
            send_layout(&mut message, index, locked).unwrap();
            let read = read_from_exec(&mut &message[..]).unwrap();
            assert_eq!(read, Some(FromExec::Layout(index, locked)));
        }
        // Anything but eight bytes is refused.
        for body in [&[1, 0, 0, 0][..], &[0; 7], &[0; 9], &[0; 12]] {
            let mut message = Vec::new();
            push_frame(&mut message, LAYOUT, body);
            assert!(read_from_exec(&mut &message[..]).is_err(), "{body:?}");
        }
    }

    #[test]
    fn events_read_back_with_their_device_and_a_bad_body_reads_as_none() {
        let events = [
            InputEvent {
                kind: 3,
                code: 0,
                value: -2,
            },
            InputEvent {
                kind: 1,
                code: 272,
                value: 1,
            },
        ];
        for device in [Kind::Keyboard, Kind::Pointer] {
            let mut message = Vec::new();
            send_events(&mut message, device, &events).unwrap();
            let (tag, body) = read_frame(&mut &message[..]).unwrap().unwrap();
            assert_eq!(tag, EVENTS);
            assert_eq!(read_events(&body), Some((device, events.to_vec())));
            // A device it doesn't know, or an event cut short.
            let mut unknown = body.clone();
            unknown[0] = 2;
            assert_eq!(read_events(&unknown), None);
            assert_eq!(read_events(&body[..body.len() - 1]), None);
            assert_eq!(read_events(&[]), None);
        }
    }

    #[test]
    fn a_cut_short_or_unknown_or_oversized_message_is_an_error() {
        let mut whole = Vec::new();
        push_frame(&mut whole, STDOUT, b"out");
        let mut unknown = Vec::new();
        push_frame(&mut unknown, 99, b"");
        let mut exited_without_status = Vec::new();
        push_frame(&mut exited_without_status, EXITED, b"");
        let mut oversized = vec![STDOUT];
        oversized.extend_from_slice(&(MAX_BODY as u32 + 1).to_le_bytes());
        for bad in [
            &whole[..whole.len() - 1],
            &whole[..3],
            &unknown,
            &exited_without_status,
            &oversized,
        ] {
            assert!(read_from_run(&mut &bad[..]).is_err(), "{bad:?}");
        }
    }

    /// `Execs` with no `ap exec`, for a headless run, and the run process's
    /// end of its stream.
    fn execs() -> (Arc<Execs>, UnixStream) {
        execs_with(None)
    }

    /// `Execs` as [`execs`] makes them, for an interactive run in a
    /// terminal of [`SIZE`] if it has `keys`.
    fn execs_with(keys: Option<UnixStream>) -> (Arc<Execs>, UnixStream) {
        let (to_run, run) = UnixStream::pair().unwrap();
        let (writing, written) = mpsc::channel();
        let execs = Arc::new(Execs {
            to_run: Arc::new(Mutex::new(to_run)),
            vm_off: UnixStream::pair().unwrap().0,
            clients: Mutex::new(BTreeMap::new()),
            next: AtomicU32::new(1),
            interface: keys.map(|keys| Interface::new(Arc::new(Mutex::new(keys)), SIZE)),
            attached: Mutex::new(Vec::new()),
            writing: Mutex::new(Some(writing)),
            written: Mutex::new(written),
            screens: Box::new(|| Err("no screen".to_owned())),
            driven: Ok(()),
        });
        (execs, run)
    }

    /// The next message the run process reads for a command: its id, tag,
    /// and body.
    fn for_exec(run: &mut UnixStream) -> (u32, u8, Vec<u8>) {
        let (tag, body) = read_frame(run).unwrap().unwrap();
        assert_eq!(tag, FOR_EXEC);
        let (id, rest) = body.split_first_chunk::<4>().unwrap();
        let (tag, body) = rest.split_first().unwrap();
        (u32::from_le_bytes(*id), *tag, body.to_vec())
    }

    /// A callback bound on a free port, and its port.
    fn callback() -> (TcpListener, u16) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    /// The inode of `listener`'s socket.
    #[cfg(target_os = "linux")]
    fn inode(listener: &TcpListener) -> u64 {
        use std::os::unix::fs::MetadataExt;
        let socket = format!("/proc/self/fd/{}", listener.as_raw_fd());
        std::fs::metadata(socket).unwrap().ino()
    }

    /// Whether the TCP socket with this inode is still open. Another socket
    /// may take its port once it closes, but not its inode while it is open.
    #[cfg(target_os = "linux")]
    fn is_open(inode: u64) -> bool {
        let table = std::fs::read_to_string("/proc/self/net/tcp").unwrap();
        let inode = inode.to_string();
        table
            .lines()
            .any(|line| line.split_whitespace().nth(9) == Some(&*inode))
    }

    // spec(Run): When the URL names such a callback as its `redirect_uri`, as the harness's own sign-in page and an MCP server's OAuth page do, `ap` binds that callback port on the host's `127.0.0.1` and forwards one connection into the guest, or gives up after five minutes.
    // spec(Run): It relays that connection without parsing it, so the guest sees whatever the browser sends, which can include cookies your browser holds for other apps on `localhost`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_callback_forwards_one_connection_as_it_is_and_refuses_the_next() {
        let (execs, mut run) = execs();
        let (listener, port) = callback();
        let inode = inode(&listener);
        execs.forward_one(listener, port, CALLBACK_WAIT);
        let mut browser = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();

        // The guest is asked to connect to the same port on its loopback,
        // and the callback is closed by then, so it takes no other.
        let (id, tag, body) = for_exec(&mut run);
        assert_eq!(tag, EXEC);
        let request = ToGuest::read(&mut body.as_slice()).unwrap();
        assert_eq!(request, Some(ToGuest::Connect(port)));
        // A child that another test forks holds a copy of every descriptor
        // until it execs, so the socket can close a moment after the relay
        // lets go of it. A guard against a hang, far past the slowest run.
        let guard = Instant::now() + Duration::from_secs(60);
        while is_open(inode) {
            assert!(Instant::now() < guard, "the callback stayed bound");
            thread::yield_now();
        }

        // Bytes pass both ways as they are, whatever they hold.
        let sent = b"GET /callback?code=1 HTTP/1.1\r\nCookie: a=b\r\n\r\n\0\xff\x1b[2J";
        browser.write_all(sent).unwrap();
        let mut passed = Vec::new();
        while passed.len() < sent.len() {
            let (from, tag, body) = for_exec(&mut run);
            assert_eq!((from, tag), (id, INPUT));
            passed.extend(body);
        }
        assert_eq!(passed, sent);
        let answer = b"HTTP/1.1 200 OK\r\n\r\nsigned in\0\xfe";
        execs.deliver(id, STDOUT, answer.to_vec());
        let mut received = vec![0; answer.len()];
        browser.read_exact(&mut received).unwrap();
        assert_eq!(received, answer);
        assert_eq!(for_exec(&mut run), (id, TAKEN, Vec::new()));

        // The browser's end of what it sends reaches the guest, which ends
        // the connection.
        browser.shutdown(Shutdown::Write).unwrap();
        assert_eq!(for_exec(&mut run), (id, END_OF_INPUT, Vec::new()));
        execs.deliver(id, EXITED, vec![0]);
        assert_eq!(browser.read(&mut [0; 1]).unwrap(), 0);
        assert_eq!(for_exec(&mut run), (id, HUNG_UP, Vec::new()));
    }

    // spec(Run): When the URL names such a callback as its `redirect_uri`, as the harness's own sign-in page and an MCP server's OAuth page do, `ap` binds that callback port on the host's `127.0.0.1` and forwards one connection into the guest, or gives up after five minutes.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_callback_that_gets_no_connection_in_time_is_closed() {
        assert_eq!(CALLBACK_WAIT, Duration::from_secs(5 * 60));
        let (execs, mut run) = execs();
        let (listener, port) = callback();
        let inode = inode(&listener);
        execs.forward_one(listener, port, Duration::from_millis(100));
        // A guard against a hang, far past the slowest run.
        let guard = Instant::now() + Duration::from_secs(60);
        while is_open(inode) {
            assert!(Instant::now() < guard, "the callback stayed bound");
            thread::yield_now();
        }
        // Nothing reached the run, whose stream ends once nothing holds it.
        drop(execs);
        let mut sent = Vec::new();
        run.read_to_end(&mut sent).unwrap();
        assert_eq!(sent, b"");
    }

    #[test]
    fn a_callback_whose_browser_fails_resets_the_guest_s_connection() {
        let (execs, mut run) = execs();
        let (listener, port) = callback();
        execs.forward_one(listener, port, CALLBACK_WAIT);
        let browser = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        let (id, tag, _) = for_exec(&mut run);
        assert_eq!(tag, EXEC);
        reset(browser);
        assert_eq!(for_exec(&mut run), (id, HUNG_UP, Vec::new()));
    }

    /// How many bytes wait unread in `connection`.
    fn unread(connection: &TcpStream) -> libc::c_int {
        let mut count = 0;
        // SAFETY: `FIONREAD` writes one `c_int`, which outlives the call.
        let asked =
            unsafe { libc::ioctl(connection.as_raw_fd(), libc::FIONREAD as _, &raw mut count) };
        assert_eq!(asked, 0);
        count
    }

    /// Closes `connection` so that its other end reads a reset.
    fn reset(connection: TcpStream) {
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: `linger` is the option's own type, and outlives the call.
        let set = unsafe {
            libc::setsockopt(
                connection.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const linger).cast(),
                size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        assert_eq!(set, 0);
        drop(connection);
    }

    #[test]
    fn a_browser_that_fails_while_the_guest_takes_nothing_ends_the_relay() {
        let (execs, mut run) = execs();
        // A guard against a hang, far past the slowest run.
        run.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let (listener, port) = callback();
        let mut browser = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        let (connection, _) = listener.accept().unwrap();
        let relayed = connection.try_clone().unwrap();
        thread::spawn(move || execs.forward(connection, port));
        let (id, tag, _) = for_exec(&mut run);
        assert_eq!(tag, EXEC);
        // The guest takes nothing, so the window fills, one byte a message.
        for _ in 1..EXEC_WINDOW {
            browser.write_all(b"x").unwrap();
            assert_eq!(for_exec(&mut run), (id, INPUT, b"x".to_vec()));
        }
        // The relay reads one more byte, and waits for room to send it. The
        // request's end comes after that byte, so once it has come, the byte
        // is unread only until the relay reads it.
        browser.write_all(b"y").unwrap();
        browser.shutdown(Shutdown::Write).unwrap();
        wait_for_hang_up(&relayed);
        let guard = Instant::now() + Duration::from_secs(60);
        while unread(&relayed) > 0 {
            assert!(Instant::now() < guard, "the relay never read");
            thread::yield_now();
        }
        reset(browser);
        assert_eq!(for_exec(&mut run), (id, HUNG_UP, Vec::new()));
    }

    #[test]
    fn a_browser_that_fails_after_its_request_while_the_guest_answers_nothing_ends_the_relay() {
        let (execs, mut run) = execs();
        // A guard against a hang, far past the slowest run.
        run.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let (listener, port) = callback();
        execs.forward_one(listener, port, CALLBACK_WAIT);
        let mut browser = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        let (id, tag, _) = for_exec(&mut run);
        assert_eq!(tag, EXEC);
        browser.write_all(b"x").unwrap();
        assert_eq!(for_exec(&mut run), (id, INPUT, b"x".to_vec()));
        // The relay passes the end of the request on, and then waits for the
        // guest's answer, which never comes.
        browser.shutdown(Shutdown::Write).unwrap();
        assert_eq!(for_exec(&mut run), (id, END_OF_INPUT, Vec::new()));
        reset(browser);
        assert_eq!(for_exec(&mut run), (id, HUNG_UP, Vec::new()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_wait_for_a_failure_outlasts_a_half_close_and_ends_as_this_end_shuts_down() {
        let (listener, port) = callback();
        let mut browser = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        let (mut connection, _) = listener.accept().unwrap();
        browser.write_all(b"x").unwrap();
        browser.shutdown(Shutdown::Write).unwrap();
        // The half-close has come before the wait starts.
        wait_for_hang_up(&connection);
        let watched = connection.try_clone().unwrap();
        let (tell, told) = mpsc::channel();
        let waiting = thread::spawn(move || {
            tell.send(this_thread()).unwrap();
            wait_for_failure(&watched);
        });
        let waiter = told.recv().unwrap();
        // A guard against a hang, far past the slowest run.
        let guard = Instant::now() + Duration::from_secs(60);
        // It waits in `kevent`, as a wait for a child does.
        while !waits_for_a_child(waiter) {
            assert!(!waiting.is_finished(), "a half-close ended the wait");
            assert!(Instant::now() < guard, "the wait never started");
            thread::yield_now();
        }
        connection.shutdown(Shutdown::Write).unwrap();
        while !waiting.is_finished() {
            assert!(Instant::now() < guard, "the wait outlasted the shutdown");
            thread::yield_now();
        }
        waiting.join().unwrap();
        // The wait read nothing.
        let mut left = Vec::new();
        connection.read_to_end(&mut left).unwrap();
        assert_eq!(left, b"x");
    }

    // spec(PORT): When the harness exits, the run's end waits for what the server sent on each forwarded connection to reach your client, for 5 seconds at most.
    #[test]
    fn a_relay_hangs_up_on_the_guest_only_once_the_client_has_the_last_answer() {
        let (execs, mut run) = execs();
        // A guard against a hang, far past the slowest run.
        let guard = Some(Duration::from_secs(60));
        run.set_read_timeout(guard).unwrap();
        let (listener, port) = callback();
        execs.forward_one(listener, port, CALLBACK_WAIT);
        let mut browser = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        browser.set_read_timeout(guard).unwrap();
        let (id, tag, _) = for_exec(&mut run);
        assert_eq!(tag, EXEC);
        // More than the sockets hold, so the writer waits for the browser,
        // which reads nothing yet.
        let answer = vec![b'a'; 32 << 20];
        execs.deliver(id, STDOUT, answer.clone());
        execs.deliver(id, EXITED, vec![0]);
        // The relay finds the guest's end when the browser ends its request,
        // so it has nothing left to pass on.
        browser.shutdown(Shutdown::Write).unwrap();
        let hearing = thread::spawn(move || [for_exec(&mut run), for_exec(&mut run)]);
        let mut received = Vec::new();
        browser.read_to_end(&mut received).unwrap();
        assert!(received == answer, "{} bytes came", received.len());
        let heard = hearing.join().unwrap();
        assert_eq!(heard, [TAKEN, HUNG_UP].map(|tag| (id, tag, Vec::new())));
    }

    /// This thread, as [`waits_for_a_child`] names it.
    #[cfg(target_os = "linux")]
    fn this_thread() -> libc::pid_t {
        // SAFETY: `gettid` takes nothing, and returns an integer.
        unsafe { libc::gettid() }
    }

    /// This thread, as [`waits_for_a_child`] names it.
    #[cfg(target_os = "macos")]
    fn this_thread() -> libc::mach_port_t {
        // SAFETY: `pthread_self` names this thread, which is running.
        unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) }
    }

    /// Whether thread `tid` of this process waits in the kernel for a child
    /// to exit.
    #[cfg(target_os = "linux")]
    fn waits_for_a_child(tid: libc::pid_t) -> bool {
        let syscall = std::fs::read_to_string(format!("/proc/self/task/{tid}/syscall"));
        let number = syscall.ok().and_then(|line| {
            let first = line.split(' ').next()?.trim().to_owned();
            first.parse::<libc::c_long>().ok()
        });
        matches!(number, Some(libc::SYS_waitid | libc::SYS_wait4))
    }

    /// Whether `thread` of this process waits in the kernel for a child to
    /// exit.
    #[cfg(target_os = "macos")]
    fn waits_for_a_child(thread: libc::mach_port_t) -> bool {
        unsafe extern "C" {
            fn thread_get_state(
                thread: libc::mach_port_t,
                flavor: libc::c_int,
                state: *mut libc::natural_t,
                count: *mut libc::mach_msg_type_number_t,
            ) -> libc::kern_return_t;
        }
        // From the SDK's `mach/arm/thread_status.h`.
        const ARM_THREAD_STATE64: libc::c_int = 6;
        // From the SDK's `sys/syscall.h`.
        const SYS_WAIT4: u64 = 7;
        const SYS_KEVENT: u64 = 363;

        // SAFETY: all zeroes is a valid `thread_basic_info`.
        let mut info: libc::thread_basic_info = unsafe { std::mem::zeroed() };
        let mut count = libc::THREAD_BASIC_INFO_COUNT;
        // SAFETY: the kernel writes at most `count` words of `info`, which
        // outlives the call.
        let read = unsafe {
            libc::thread_info(
                thread,
                libc::THREAD_BASIC_INFO as libc::thread_flavor_t,
                (&raw mut info).cast(),
                &mut count,
            )
        };
        if read != libc::KERN_SUCCESS || info.run_state != libc::TH_STATE_WAITING {
            return false;
        }
        // x0 to x28, fp, lr, sp, pc, and cpsr with its padding, in 32-bit
        // words.
        let mut registers = [0u64; 34];
        let mut words = 68;
        // SAFETY: the kernel writes at most `words` words of `registers`,
        // which outlives the call.
        let read = unsafe {
            thread_get_state(
                thread,
                ARM_THREAD_STATE64,
                registers.as_mut_ptr().cast(),
                &mut words,
            )
        };
        // A system call takes its number in x16, which keeps it while the
        // call waits.
        read == libc::KERN_SUCCESS && matches!(registers[16], SYS_WAIT4 | SYS_KEVENT)
    }

    #[test]
    fn a_stop_resumes_a_run_process_that_ap_run_waits_for() {
        // The run process has reported its end, and job control stopped it
        // before it exited.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "kill -STOP $$; exit 3"])
            .spawn()
            .unwrap();
        let pid = child.id();
        pauses_with(pid);
        let fail = |message: &str| -> ! {
            // SAFETY: nothing has reaped the child, so its id is its own.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            panic!("{message}");
        };
        if let Err(error) = wait_without_reaping(pid, libc::WSTOPPED) {
            fail(&error.to_string());
        }
        let (threads, reaping) = mpsc::channel();
        let (ends, ended) = mpsc::channel();
        thread::spawn(move || {
            threads.send(this_thread()).unwrap();
            ends.send(reap(&mut child).unwrap()).unwrap();
        });
        // `ap run` waits for the run process when the stop reaches it.
        let reaping = reaping.recv().unwrap();
        let limit = Instant::now() + Duration::from_secs(60);
        while !waits_for_a_child(reaping) {
            if Instant::now() > limit {
                fail("the thread never waited");
            }
            thread::yield_now();
        }

        // This leaves `STOPPING` set and job control's signals ignored in
        // this test binary, which nothing in the library reads or needs.
        ignore_job_control();

        let Ok(status) = ended.recv_timeout(Duration::from_secs(60)) else {
            fail("the stop left the run process stopped");
        };
        assert_eq!(status.code(), Some(3));
    }
}
