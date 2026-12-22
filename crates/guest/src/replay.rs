//! Replays a finished headless or interactive run of an ACP-capable harness
//! through the harness's ACP server (`session/list` and `session/load`) offline,
//! turning replayed `user_message_chunk` updates into `session/prompt` turn
//! boundaries for the host's run transcript.
//!
//! Each replay pass runs inside a bounded time limit ([`TIMEOUT`]) and ends
//! early on a stop signal so a stalled or crashing ACP server can never hang a
//! run's exit. Whenever the guest may hold prior sessions (`PERSIST sessions`,
//! `PERSIST home`, or `--resume`), [`snapshot`] records pre-run session IDs,
//! timestamps, and (for `--resume`) the update stream position so [`run`] emits
//! only sessions and turns created or added by the current run.

use crate::agent;
use crate::linux;
use crate::session::{
    Lines, authenticate_line, check_initialize_auth, encode_line, fallback_auth, initialize_line,
    refuse_unexpected,
};
use acp::{
    Answer, ConfigOption, Content, Envelope, Error, Id, LoadSession, MAX_MESSAGE, Message, Method,
    Notification, Request, SessionUpdate, StopReason, ToolStatus, TranscriptMeta, VERSION, Value,
};
use extensions::json;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long one replay pass (`initialize` through `session/load`) may run
/// before the guest stops the ACP server and finishes cleanly. Kept strictly
/// below the host's 10-second `ap stop` grace window.
pub const TIMEOUT: Duration = Duration::from_secs(8);

/// Maximum `poll` slice inside a replay loop so a stop signal aborts the
/// replay promptly.
const STOP_POLL: Duration = Duration::from_millis(50);

/// How long to wait for the ACP server to exit cleanly after closing its
/// standard input before signaling its process group.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(200);

/// Maximum total bytes of replayed transcript messages per run, matching
/// SPEC.md's 256 MiB transcript limit.
const MAX_REPLAY_BYTES: usize = 256 << 20;

/// Maximum `session/list` pages to follow via `nextCursor` so a looping server
/// cannot spin indefinitely.
const MAX_LIST_PAGES: usize = 64;

/// Maximum bytes read when capturing a file listed in
/// [`Options::preserve_files`]. Larger files are left untouched.
const MAX_PRESERVE_BYTES: u64 = 64 << 10;

/// Read chunk size from the ACP server's standard output.
const READ_CHUNK: usize = 64 << 10;

/// Known ACP setup `session/update` kinds that are never part of a turn's
/// transcript and can be ignored without setting `left_out`.
const IGNORED_UPDATES: &[&str] = &[
    "available_commands_update",
    "current_mode_update",
    "config_option_update",
];

/// Options that steer one ACP replay pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Working directory passed to `session/load` when a session has no listed
    /// directory of its own.
    pub cwd: String,
    /// Optional ACP authentication method ID to use in `authenticate`.
    pub auth_method: Option<String>,
    /// Whether to attach `ap/model` from `session/load`'s `configOptions`
    /// `model`-category entry to each emitted turn's answer.
    pub read_model: bool,
    /// Whether this run resumed an existing session (`--resume`).
    pub resume: bool,
    /// Specific session ID resolved on the host for `--resume`, if known.
    pub target_session: Option<String>,
    /// Guest files to snapshot before each pass and restore (or remove if
    /// absent before) once the ACP server exits.
    pub preserve_files: Vec<PathBuf>,
}

/// Pre-run snapshot of non-child sessions present before the harness started.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Non-child sessions present before the run: `session_id -> updatedAt`.
    pub prior: BTreeMap<String, Option<String>>,
    /// For a resumed run, the resumed session's ID and the count of
    /// `session/update` notifications belonging to it before the run started.
    pub resumed: Option<(String, usize)>,
}

impl Snapshot {
    /// An empty snapshot for a fresh VM with no persisted sessions.
    pub fn empty() -> Self {
        Self::default()
    }
}

/// The outcome of one post-exit ACP replay pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The session IDs that were loaded, in replay order.
    pub session_ids: Vec<String>,
    /// Emitted ACP JSON-RPC messages (each without trailing newline) for the
    /// kept turns, ready to stream as `ToHost::Acp`. Empty when using
    /// [`stream_with_stop`].
    pub messages: Vec<Vec<u8>>,
    /// Whether the replay completed cleanly (as opposed to timing out, being
    /// stopped, exiting early, overflowing, or failing with an ACP error).
    pub completed: bool,
    /// Whether something was left out (error, timeout, stop, oversized or
    /// unparseable update, unbaselined reopened session, pagination cap, or
    /// transcript size cap).
    pub left_out: bool,
}

impl Outcome {
    fn failed() -> Self {
        Outcome {
            session_ids: Vec::new(),
            messages: Vec::new(),
            completed: false,
            left_out: true,
        }
    }
}

/// Captures the pre-run [`Snapshot`] before a run starts, running `command`
/// with `options` within `timeout`. Returns `None` if the snapshot could not
/// be completed cleanly.
pub fn snapshot(command: Command, options: &Options, timeout: Duration) -> Option<Snapshot> {
    snapshot_with_stop(command, options, timeout, || false)
}

/// Like [`snapshot`], aborting early if `stop()` becomes true.
pub fn snapshot_with_stop(
    command: Command,
    options: &Options,
    timeout: Duration,
    stop: impl Fn() -> bool,
) -> Option<Snapshot> {
    let replayer = Replayer::new_snapshot(options.clone());
    let finished = drive(
        command,
        &options.preserve_files,
        replayer,
        timeout,
        stop,
        |_| true,
    )?;
    finished.into_snapshot()
}

/// Runs `command` (the harness's ACP server) offline within `timeout`,
/// authenticates when configured, lists and loads every session created or
/// resumed since `snapshot`, converts `user_message_chunk` updates into
/// `session/prompt` turns, and returns the emitted ACP messages.
pub fn run(command: Command, options: &Options, snapshot: &Snapshot, timeout: Duration) -> Outcome {
    run_with_stop(command, options, snapshot, timeout, || false)
}

/// Like [`run`], aborting early if `stop()` becomes true.
pub fn run_with_stop(
    command: Command,
    options: &Options,
    snapshot: &Snapshot,
    timeout: Duration,
    stop: impl Fn() -> bool,
) -> Outcome {
    let mut messages = Vec::new();
    let mut outcome = stream_with_stop(command, options, snapshot, timeout, stop, |msg| {
        messages.push(msg);
        true
    });
    outcome.messages = messages;
    outcome
}

/// Like [`run_with_stop`], streaming each emitted ACP message directly to
/// `emit` as turns finish instead of buffering the whole run in guest RAM.
/// Stops early if `emit` returns `false`.
pub fn stream_with_stop(
    command: Command,
    options: &Options,
    snapshot: &Snapshot,
    timeout: Duration,
    stop: impl Fn() -> bool,
    mut emit: impl FnMut(Vec<u8>) -> bool,
) -> Outcome {
    let replayer = Replayer::new_replay(options.clone(), snapshot.clone());
    match drive(
        command,
        &options.preserve_files,
        replayer,
        timeout,
        stop,
        &mut emit,
    ) {
        Some(finished) => finished.finish(&mut emit),
        None => Outcome::failed(),
    }
}

/// Saved pre-pass state of files in [`Options::preserve_files`]. Every path
/// lookup walks parent directories from `/` with `O_NOFOLLOW | O_NONBLOCK` and
/// anchors an open directory descriptor so an agent-controlled symlink or FIFO
/// can never trick root into writing outside the target directory or hanging.
struct PreservedFiles {
    entries: Vec<PreservedEntry>,
}

enum PreservedEntry {
    Regular {
        dir: File,
        name: OsString,
        bytes: Vec<u8>,
        mode: u32,
    },
    Absent {
        path: PathBuf,
        anchored: Option<(File, OsString)>,
    },
    LeaveAlone,
}

/// Walks every directory component of `dir` from `/` without following any
/// symlink. Returns `Ok(None)` when a component does not exist yet, and
/// `Err(())` if any component is a symlink, not a directory, or unreadable.
fn open_dir_unfollowed(dir: &Path) -> Result<Option<File>, ()> {
    let mut current = agent::open_unfollowed(Path::new("/")).map_err(|_| ())?;
    for component in dir.components() {
        match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => {
                let next =
                    PathBuf::from(format!("/proc/self/fd/{}", current.as_raw_fd())).join(name);
                match agent::open_unfollowed(&next) {
                    Ok(file) => {
                        if !file.metadata().is_ok_and(|m| m.is_dir()) {
                            return Err(());
                        }
                        current = file;
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                    Err(_) => return Err(()),
                }
            }
            Component::ParentDir | Component::Prefix(_) => return Err(()),
        }
    }
    Ok(Some(current))
}

fn anchored_path(dir: &File, name: &OsString) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name)
}

impl PreservedFiles {
    fn capture(paths: &[PathBuf]) -> Self {
        let entries = paths.iter().map(|path| Self::capture_one(path)).collect();
        Self { entries }
    }

    fn capture_one(path: &Path) -> PreservedEntry {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return PreservedEntry::LeaveAlone;
        };
        let name = name.to_os_string();
        let dir = match open_dir_unfollowed(parent) {
            Ok(Some(dir)) => dir,
            Ok(None) => {
                return PreservedEntry::Absent {
                    path: path.to_path_buf(),
                    anchored: None,
                };
            }
            Err(()) => return PreservedEntry::LeaveAlone,
        };
        let target = anchored_path(&dir, &name);
        match agent::open_unfollowed(&target) {
            Ok(file) => {
                let Ok(metadata) = file.metadata() else {
                    return PreservedEntry::LeaveAlone;
                };
                if !metadata.is_file() {
                    return PreservedEntry::LeaveAlone;
                }
                let mut bytes = Vec::new();
                if file
                    .take(MAX_PRESERVE_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .is_err()
                    || bytes.len() as u64 > MAX_PRESERVE_BYTES
                {
                    return PreservedEntry::LeaveAlone;
                }
                PreservedEntry::Regular {
                    dir,
                    name,
                    bytes,
                    mode: metadata.mode() & 0o777,
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => PreservedEntry::Absent {
                path: path.to_path_buf(),
                anchored: Some((dir, name)),
            },
            Err(_) => PreservedEntry::LeaveAlone,
        }
    }

    fn restore(self) {
        for entry in self.entries {
            match entry {
                PreservedEntry::Regular {
                    dir,
                    name,
                    bytes,
                    mode,
                } => {
                    let target = anchored_path(&dir, &name);
                    let _ = agent::place_by_rename(&target, &bytes, mode, true);
                }
                PreservedEntry::Absent { path, anchored } => {
                    let resolved = anchored.or_else(|| {
                        let parent = path.parent()?;
                        let name = path.file_name()?.to_os_string();
                        let dir = open_dir_unfollowed(parent).ok()??;
                        Some((dir, name))
                    });
                    if let Some((dir, name)) = resolved {
                        let target = anchored_path(&dir, &name);
                        if fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) {
                            let _ = fs::remove_file(&target);
                        }
                    }
                }
                PreservedEntry::LeaveAlone => {}
            }
        }
    }
}

/// Drives `replayer` against a spawned ACP server process group until it
/// finishes, times out, hits `stop()`, or exits, then terminates the server
/// and any surviving processes in its process group, and restores preserved
/// files.
fn drive(
    mut command: Command,
    preserve_files: &[PathBuf],
    (mut replayer, initial): (Replayer, Vec<Vec<u8>>),
    timeout: Duration,
    stop: impl Fn() -> bool,
    mut emit: impl FnMut(Vec<u8>) -> bool,
) -> Option<Replayer> {
    if stop() {
        return None;
    }
    let preserved = PreservedFiles::capture(preserve_files);
    command
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, status) = match linux::spawn(&mut command) {
        Ok(spawned) => spawned,
        Err(_) => {
            preserved.restore();
            return None;
        }
    };
    let pid = child.id();
    let Some(mut stdout) = child.stdout.take() else {
        let _ = linux::kill_group(pid, true);
        let _ = status.recv_timeout(SHUTDOWN_GRACE);
        preserved.restore();
        return None;
    };
    let writer = agent::write_lines(child.stdin.take());
    for line in initial {
        let _ = writer.send(Some(line));
    }

    let deadline = Instant::now() + timeout;
    let mut buf = vec![0u8; READ_CHUNK];
    while !replayer.is_finished() {
        if stop() {
            replayer.abort();
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            replayer.abort();
            break;
        }
        let slice = remaining.min(STOP_POLL);
        let wait_ms = slice.as_millis().clamp(1, i32::MAX as u128) as i32;
        match linux::readable_within(stdout.as_fd(), wait_ms) {
            Ok(false) => continue,
            Ok(true) => match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(count) => {
                    for line in replayer.feed(&buf[..count], &mut emit) {
                        let _ = writer.send(Some(line));
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            },
            Err(_) => break,
        }
    }

    // Close stdin/stdout, reap the ACP server, and ensure no child processes
    // (such as MCP servers spawned by the ACP server) outlive it.
    drop(writer);
    drop(stdout);
    let completed = replayer.is_completed();
    let mut exited = if completed {
        status.recv_timeout(SHUTDOWN_GRACE).is_ok()
    } else {
        status.try_recv().is_ok()
    };
    if !exited {
        if completed {
            let _ = linux::kill_group(pid, false);
            exited = status.recv_timeout(Duration::from_millis(100)).is_ok();
        }
        if !exited {
            let _ = linux::kill_group(pid, true);
            let _ = status.recv_timeout(SHUTDOWN_GRACE);
        }
    }
    if linux::group_runs(pid) {
        let _ = linux::kill_group(pid, true);
    }
    preserved.restore();

    Some(replayer)
}

/// One non-child session returned by `session/list`.
#[derive(Debug, Clone)]
struct ListedSession {
    id: String,
    cwd: String,
    updated_at: Option<String>,
}

/// One session queued for `session/load`.
#[derive(Debug, Clone)]
struct LoadTarget {
    id: String,
    cwd: String,
    updated_at: Option<String>,
    /// Number of initial `session/update` notifications belonging to this
    /// session to skip before starting turn assembly.
    skip_updates: usize,
}

/// Buffered turn accumulated from replayed `session/update` notifications.
struct Turn {
    session_id: String,
    prompt: Vec<Content>,
    /// The `messageId` of the chunks in `prompt`, when the server sends one.
    /// ACP says that a chunk with another ID starts a new message, so a prompt
    /// that got no answer stays apart from the next one.
    message_id: Option<String>,
    updates: Vec<Vec<u8>>,
    /// True once any non-user update has been attached to this turn, so a
    /// subsequent `user_message_chunk` begins the next turn.
    has_updates: bool,
    /// Tool call IDs still `pending` or `in_progress` in this turn.
    open_tool_calls: BTreeSet<String>,
}

/// A finished session's final turn kept back only until we know whether
/// another turn follows in a later session, so only the run's very last turn
/// omits its answer when cut short.
struct HeldTurn {
    turn: Turn,
    model: Option<String>,
    overflowed: bool,
}

/// Mode of [`Replayer`].
enum Mode {
    /// Pre-run snapshot: list prior sessions and (when resuming) count updates
    /// in the resumed session without buffering message bytes.
    Snapshot,
    /// Post-run replay: list and load every session created or resumed since
    /// the pre-run snapshot.
    Replay { snapshot: Snapshot },
}

/// Pure ACP replay state machine: takes bytes from the ACP server's stdout
/// and returns lines to send to its stdin until finished. It starts no
/// process, so the nightly fuzzer feeds it too.
pub struct Replayer {
    options: Options,
    mode: Mode,
    stage: Stage,
    next_id: i64,
    authenticated: bool,
    terminal_auth: Vec<String>,
    lines: Lines,
    /// Sessions accumulated across `session/list` pages.
    listed: Vec<ListedSession>,
    /// Pagination cursors already requested to guard against loops.
    seen_cursors: BTreeSet<String>,
    list_pages: usize,
    /// Queue of sessions to load after `session/list` finishes.
    queue: VecDeque<LoadTarget>,
    /// Active `session/load` per-session buffers.
    preamble: Vec<Vec<u8>>,
    turns: Vec<Turn>,
    seen_updates: usize,
    /// The most recently completed turn held back until either another turn
    /// arrives or the whole replay finishes.
    held_last: Option<HeldTurn>,
    /// Accumulated output metadata across loaded sessions.
    loaded_sessions: Vec<String>,
    emitted_turn_id: i64,
    emitted_bytes: usize,
    overflowed: bool,
    sink_closed: bool,
    left_out: bool,
    /// Snapshot result when in [`Mode::Snapshot`].
    snapshot_result: Option<Snapshot>,
}

enum Stage {
    Initializing { id: i64 },
    Authenticating { id: i64, resume: AfterAuth },
    Listing { id: i64, cursor: Option<String> },
    Loading { id: i64, target: LoadTarget },
    Done { completed: bool },
}

#[derive(Clone)]
enum AfterAuth {
    List { cursor: Option<String> },
    Load(LoadTarget),
}

impl Replayer {
    /// Captures the [`Snapshot`] before a run. Returns the first lines to send
    /// too.
    pub fn new_snapshot(options: Options) -> (Self, Vec<Vec<u8>>) {
        Self::new(options, Mode::Snapshot)
    }

    /// Replays what a run added since `snapshot`. Returns the first lines to
    /// send too.
    pub fn new_replay(options: Options, snapshot: Snapshot) -> (Self, Vec<Vec<u8>>) {
        Self::new(options, Mode::Replay { snapshot })
    }

    fn new(options: Options, mode: Mode) -> (Self, Vec<Vec<u8>>) {
        let mut replayer = Replayer {
            options,
            mode,
            stage: Stage::Done { completed: false },
            next_id: 1,
            authenticated: false,
            terminal_auth: Vec::new(),
            lines: Lines::new(),
            listed: Vec::new(),
            seen_cursors: BTreeSet::new(),
            list_pages: 0,
            queue: VecDeque::new(),
            preamble: Vec::new(),
            turns: Vec::new(),
            seen_updates: 0,
            held_last: None,
            loaded_sessions: Vec::new(),
            emitted_turn_id: 0,
            emitted_bytes: 0,
            overflowed: false,
            sink_closed: false,
            left_out: false,
            snapshot_result: None,
        };
        let id = replayer.alloc_id();
        replayer.stage = Stage::Initializing { id };
        let initial = initialize_line(id).into_iter().collect();
        (replayer, initial)
    }

    fn alloc_id(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Whether it needs nothing more of the ACP server.
    pub fn is_finished(&self) -> bool {
        matches!(self.stage, Stage::Done { .. }) || self.sink_closed
    }

    fn is_completed(&self) -> bool {
        matches!(self.stage, Stage::Done { completed: true })
            && !self.overflowed
            && !self.sink_closed
    }

    fn abort(&mut self) {
        if !self.is_finished() {
            self.left_out = true;
            self.stage = Stage::Done { completed: false };
        }
    }

    /// The snapshot, or `None` if it couldn't be completed cleanly.
    pub fn into_snapshot(self) -> Option<Snapshot> {
        match self.stage {
            Stage::Done { completed: true } if !self.left_out => self.snapshot_result,
            _ => None,
        }
    }

    /// Emits the turn still held back once the ACP server's output has ended,
    /// and returns the outcome, whose messages went to `emit`.
    pub fn finish(mut self, emit: &mut impl FnMut(Vec<u8>) -> bool) -> Outcome {
        if let Some(held) = self.held_last.take() {
            self.emit_turn(
                held.turn,
                held.model.as_deref(),
                true,
                held.overflowed,
                emit,
            );
        }
        let completed = self.is_completed();
        let left_out = self.left_out || !completed;
        Outcome {
            session_ids: self.loaded_sessions,
            messages: Vec::new(),
            completed,
            left_out,
        }
    }

    /// Takes `bytes` of the ACP server's output, passes each message they
    /// complete to `emit`, and returns the lines to send.
    pub fn feed(&mut self, bytes: &[u8], emit: &mut impl FnMut(Vec<u8>) -> bool) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for item in self.lines.split_checked(bytes) {
            if self.is_finished() {
                break;
            }
            match item {
                Some(line) => out.extend(self.message(&line, emit)),
                None => match &self.stage {
                    Stage::Loading { target, .. } => {
                        self.seen_updates += 1;
                        if matches!(self.mode, Mode::Replay { .. })
                            && self.seen_updates > target.skip_updates
                        {
                            self.left_out = true;
                        }
                    }
                    _ => self.left_out = true,
                },
            }
        }
        out
    }

    fn message(&mut self, line: &[u8], emit: &mut impl FnMut(Vec<u8>) -> bool) -> Vec<Vec<u8>> {
        let parsed = acp::read(line);
        match parsed {
            Ok(Message::Response { id, result }) => self.answered(id, result, emit),
            Ok(Message::Notification(Notification::Update { session_id, update })) => {
                if let Stage::Loading { target, .. } = &self.stage
                    && session_id == target.id
                {
                    let skip = target.skip_updates;
                    let target_id = target.id.clone();
                    self.record_update(&target_id, skip, update, line, emit);
                }
                Vec::new()
            }
            Err(_) if self.try_record_session_info_update(line, emit) => Vec::new(),
            other => {
                let refusal = refuse_unexpected(other);
                if refusal.is_none() {
                    self.check_unparsed_loading_line(line);
                }
                refusal
                    .and_then(|msg| encode_line(&msg))
                    .into_iter()
                    .collect()
            }
        }
    }

    /// Marks `left_out` if `line` received during `session/load` is an
    /// unparseable `session/update` for the loaded session (other than known
    /// non-transcript setup updates) or garbled JSON.
    fn check_unparsed_loading_line(&mut self, line: &[u8]) {
        let Stage::Loading { target, .. } = &self.stage else {
            return;
        };
        let Ok(value) = json::object(line, MAX_MESSAGE) else {
            self.seen_updates += 1;
            if matches!(self.mode, Mode::Replay { .. }) && self.seen_updates > target.skip_updates {
                self.left_out = true;
            }
            return;
        };
        if value.get("method").and_then(Value::as_str) != Some(Method::Update.name()) {
            return;
        }
        let Some(params) = value.get("params") else {
            self.left_out = true;
            return;
        };
        if params.get("sessionId").and_then(Value::as_str) != Some(target.id.as_str()) {
            return;
        }
        let kind = params
            .get("update")
            .and_then(|u| u.get("sessionUpdate"))
            .and_then(Value::as_str);
        if kind.is_some_and(|k| IGNORED_UPDATES.contains(&k)) {
            return;
        }
        // Any other `session/update` for this session failed `acp::read`
        // (for example an unsupported content block such as an image chunk).
        self.seen_updates += 1;
        if matches!(self.mode, Mode::Replay { .. }) && self.seen_updates > target.skip_updates {
            self.left_out = true;
        }
    }

    /// Preserves ACP `session_info_update` notifications belonging to the
    /// currently loading session (which `crates/acp`'s `SessionUpdate` omits
    /// for live control sessions, but OpenCode emits during compaction replay).
    fn try_record_session_info_update(
        &mut self,
        line: &[u8],
        emit: &mut impl FnMut(Vec<u8>) -> bool,
    ) -> bool {
        let Stage::Loading { target, .. } = &self.stage else {
            return false;
        };
        let target_id = target.id.clone();
        let skip = target.skip_updates;
        let Some(normalized) = parse_session_info_update(line, &target_id) else {
            return false;
        };
        self.seen_updates += 1;
        if matches!(self.mode, Mode::Snapshot) || self.seen_updates <= skip {
            return true;
        }
        self.push_update_bytes(normalized, skip == 0, emit);
        true
    }

    fn answered(
        &mut self,
        id: Id,
        result: Result<Value, Error>,
        emit: &mut impl FnMut(Vec<u8>) -> bool,
    ) -> Vec<Vec<u8>> {
        let stage = std::mem::replace(&mut self.stage, Stage::Done { completed: false });
        match (stage, id) {
            (Stage::Initializing { id: expected }, Id::Number(got)) if got == expected => {
                match result.map(|val| Answer::read(Method::Initialize, &val)) {
                    Ok(Ok(Answer::Initialize {
                        protocol_version: VERSION,
                        auth_methods,
                        ..
                    })) => {
                        let (terminal_auth, authenticate) = check_initialize_auth(
                            &auth_methods,
                            self.options.auth_method.as_deref(),
                        );
                        self.terminal_auth = terminal_auth;
                        if let Some(method_id) = authenticate {
                            self.send_authenticate(method_id, AfterAuth::List { cursor: None })
                        } else {
                            self.send_list(None)
                        }
                    }
                    _ => self.fail(),
                }
            }
            (
                Stage::Authenticating {
                    id: expected,
                    resume,
                },
                Id::Number(got),
            ) if got == expected => {
                match result.map(|val| Answer::read(Method::Authenticate, &val)) {
                    Ok(Ok(Answer::Authenticate)) => {
                        self.authenticated = true;
                        match resume {
                            AfterAuth::List { cursor } => self.send_list(cursor),
                            AfterAuth::Load(target) => self.send_load(target),
                        }
                    }
                    _ => self.fail(),
                }
            }
            (
                Stage::Listing {
                    id: expected,
                    cursor,
                },
                Id::Number(got),
            ) if got == expected => match result {
                Ok(val) => self.handle_list_page(&val),
                Err(error) => {
                    if let Some(method_id) = fallback_auth(
                        &error,
                        self.authenticated,
                        self.options.auth_method.as_deref(),
                        &self.terminal_auth,
                    ) {
                        let method_id = method_id.to_owned();
                        self.send_authenticate(method_id, AfterAuth::List { cursor })
                    } else {
                        self.fail()
                    }
                }
            },
            (
                Stage::Loading {
                    id: expected,
                    target,
                },
                Id::Number(got),
            ) if got == expected => match result {
                Ok(val) => match Answer::read(Method::LoadSession, &val) {
                    Ok(Answer::LoadSession { config_options, .. }) => {
                        self.handle_loaded(target, &config_options, emit)
                    }
                    _ => self.fail(),
                },
                Err(error) => {
                    if let Some(method_id) = fallback_auth(
                        &error,
                        self.authenticated,
                        self.options.auth_method.as_deref(),
                        &self.terminal_auth,
                    ) {
                        let method_id = method_id.to_owned();
                        self.reset_session_buffers();
                        self.send_authenticate(method_id, AfterAuth::Load(target))
                    } else {
                        self.fail()
                    }
                }
            },
            (stage, _) => {
                self.stage = stage;
                Vec::new()
            }
        }
    }

    fn fail(&mut self) -> Vec<Vec<u8>> {
        self.left_out = true;
        self.stage = Stage::Done { completed: false };
        Vec::new()
    }

    fn send_authenticate(&mut self, method_id: String, resume: AfterAuth) -> Vec<Vec<u8>> {
        let id = self.alloc_id();
        let Some(line) = authenticate_line(id, method_id) else {
            return self.fail();
        };
        self.stage = Stage::Authenticating { id, resume };
        vec![line]
    }

    fn send_list(&mut self, cursor: Option<String>) -> Vec<Vec<u8>> {
        let id = self.alloc_id();
        let request = Message::Request {
            id: Id::Number(id),
            request: Request::ListSessions {
                cwd: None,
                cursor: cursor.clone(),
            },
        };
        let Some(line) = encode_line(&request) else {
            return self.fail();
        };
        self.stage = Stage::Listing { id, cursor };
        vec![line]
    }

    fn handle_list_page(&mut self, result: &Value) -> Vec<Vec<u8>> {
        let Some(sessions) = result.get("sessions").and_then(Value::as_array) else {
            return self.fail();
        };
        for entry in sessions {
            if is_child_session(entry) {
                continue;
            }
            let (Some(id), Some(cwd)) = (
                entry.get("sessionId").and_then(Value::as_str),
                entry.get("cwd").and_then(Value::as_str),
            ) else {
                continue;
            };
            let updated_at = entry
                .get("updatedAt")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if !self.listed.iter().any(|existing| existing.id == id) {
                self.listed.push(ListedSession {
                    id: id.to_owned(),
                    cwd: cwd.to_owned(),
                    updated_at,
                });
            }
        }
        self.list_pages += 1;
        if let Some(next_cursor) = result
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
        {
            if self.list_pages < MAX_LIST_PAGES && self.seen_cursors.insert(next_cursor.to_owned())
            {
                return self.send_list(Some(next_cursor.to_owned()));
            }
            // Stopped early due to page limit or repeated cursor.
            self.left_out = true;
        }
        self.after_list()
    }

    fn after_list(&mut self) -> Vec<Vec<u8>> {
        match &self.mode {
            Mode::Snapshot => {
                let prior = self.prior_map();
                if let Some(target_id) = self.options.target_session.clone() {
                    let cwd = self
                        .listed
                        .iter()
                        .find(|s| s.id == target_id)
                        .map_or_else(|| self.options.cwd.clone(), |s| s.cwd.clone());
                    let target = LoadTarget {
                        id: target_id,
                        cwd,
                        updated_at: None,
                        skip_updates: 0,
                    };
                    return self.send_load(target);
                }
                if self.options.resume
                    && let Some(newest) = newest_session(&self.listed, &self.options.cwd)
                {
                    let target = LoadTarget {
                        id: newest.id.clone(),
                        cwd: newest.cwd.clone(),
                        updated_at: newest.updated_at.clone(),
                        skip_updates: 0,
                    };
                    return self.send_load(target);
                }
                self.snapshot_result = Some(Snapshot {
                    prior,
                    resumed: None,
                });
                self.stage = Stage::Done { completed: true };
                Vec::new()
            }
            Mode::Replay { snapshot } => {
                let (targets, skipped_unbaselined) =
                    select_replay_targets(&self.listed, &self.options, snapshot);
                if skipped_unbaselined {
                    self.left_out = true;
                }
                self.queue = targets.into_iter().collect();
                self.load_next()
            }
        }
    }

    fn prior_map(&self) -> BTreeMap<String, Option<String>> {
        self.listed
            .iter()
            .map(|s| (s.id.clone(), s.updated_at.clone()))
            .collect()
    }

    fn load_next(&mut self) -> Vec<Vec<u8>> {
        if self.overflowed || self.sink_closed {
            self.left_out = true;
            self.stage = Stage::Done { completed: false };
            return Vec::new();
        }
        match self.queue.pop_front() {
            Some(target) => {
                self.reset_session_buffers();
                self.send_load(target)
            }
            None => {
                self.stage = Stage::Done { completed: true };
                Vec::new()
            }
        }
    }

    fn reset_session_buffers(&mut self) {
        self.preamble.clear();
        self.turns.clear();
        self.seen_updates = 0;
    }

    fn send_load(&mut self, target: LoadTarget) -> Vec<Vec<u8>> {
        let id = self.alloc_id();
        let request = Message::Request {
            id: Id::Number(id),
            request: Request::LoadSession(LoadSession {
                session_id: target.id.clone(),
                cwd: target.cwd.clone(),
                mcp_servers: Vec::new(),
                additional_directories: Vec::new(),
                system_prompt: None,
            }),
        };
        let Some(line) = encode_line(&request) else {
            return self.fail();
        };
        self.stage = Stage::Loading { id, target };
        vec![line]
    }

    fn handle_loaded(
        &mut self,
        target: LoadTarget,
        config_options: &[ConfigOption],
        emit: &mut impl FnMut(Vec<u8>) -> bool,
    ) -> Vec<Vec<u8>> {
        match &self.mode {
            Mode::Snapshot => {
                let prior = self.prior_map();
                self.snapshot_result = Some(Snapshot {
                    prior,
                    resumed: Some((target.id, self.seen_updates)),
                });
                self.stage = Stage::Done { completed: true };
                Vec::new()
            }
            Mode::Replay { .. } => {
                let model = self
                    .options
                    .read_model
                    .then(|| config_options.iter().find_map(ConfigOption::model))
                    .flatten()
                    .map(str::to_owned);
                self.finish_session_turns(&target, model, emit);
                self.loaded_sessions.push(target.id);
                self.load_next()
            }
        }
    }

    fn record_update(
        &mut self,
        session_id: &str,
        skip_updates: usize,
        update: SessionUpdate,
        line: &[u8],
        emit: &mut impl FnMut(Vec<u8>) -> bool,
    ) {
        self.seen_updates += 1;
        if matches!(self.mode, Mode::Snapshot) || self.seen_updates <= skip_updates {
            return;
        }
        if self.overflowed || self.sink_closed {
            return;
        }
        match update {
            SessionUpdate::UserMessage(content) => {
                let size = content_size(&content);
                if self.emitted_bytes.saturating_add(size) > MAX_REPLAY_BYTES {
                    self.overflowed = true;
                    self.left_out = true;
                    return;
                }
                self.emitted_bytes += size;
                let message_id = message_id(line);
                if let Some(turn) = self.turns.last_mut()
                    && !turn.has_updates
                    && turn.message_id == message_id
                {
                    match (turn.prompt.last_mut(), content) {
                        (Some(Content::Text(existing)), Content::Text(more)) => {
                            existing.push_str(&more);
                        }
                        (_, content) => turn.prompt.push(content),
                    }
                    return;
                }
                // A new turn is starting: flush any turn held back from a
                // previous session, and when `!read_model` flush the just-ended
                // turn of this session immediately so memory stays O(1 turn).
                self.flush_held_as_non_last(emit);
                if !self.options.read_model {
                    if skip_updates == 0 {
                        for msg in std::mem::take(&mut self.preamble) {
                            self.emit_bytes(msg, emit);
                        }
                    } else {
                        self.preamble.clear();
                    }
                    if let Some(finished) = self.turns.pop() {
                        self.emit_turn(finished, None, false, false, emit);
                    }
                }
                self.turns.push(Turn {
                    session_id: session_id.to_owned(),
                    prompt: vec![content],
                    message_id,
                    updates: Vec::new(),
                    has_updates: false,
                    open_tool_calls: BTreeSet::new(),
                });
            }
            other => {
                if let Some(turn) = self.turns.last_mut() {
                    track_tool_status(&mut turn.open_tool_calls, &other);
                }
                let message = Message::Notification(Notification::Update {
                    session_id: session_id.to_owned(),
                    update: other,
                });
                match message.write() {
                    Ok(line) => self.push_update_bytes(line.into_bytes(), skip_updates == 0, emit),
                    Err(_) => self.left_out = true,
                }
            }
        }
    }

    fn push_update_bytes(
        &mut self,
        bytes: Vec<u8>,
        keep_preamble: bool,
        emit: &mut impl FnMut(Vec<u8>) -> bool,
    ) {
        if self.overflowed || self.sink_closed {
            return;
        }
        if self.emitted_bytes.saturating_add(bytes.len()) > MAX_REPLAY_BYTES {
            self.overflowed = true;
            self.left_out = true;
            return;
        }
        self.emitted_bytes += bytes.len();
        match self.turns.last_mut() {
            Some(turn) => {
                turn.has_updates = true;
                turn.updates.push(bytes);
            }
            None if keep_preamble => {
                if !self.options.read_model {
                    self.flush_held_as_non_last(emit);
                    self.emit_bytes(bytes, emit);
                } else {
                    self.preamble.push(bytes);
                }
            }
            None => {}
        }
    }

    fn finish_session_turns(
        &mut self,
        target: &LoadTarget,
        model: Option<String>,
        emit: &mut impl FnMut(Vec<u8>) -> bool,
    ) {
        let preamble = std::mem::take(&mut self.preamble);
        let mut turns = std::mem::take(&mut self.turns);
        if turns.is_empty() {
            if target.skip_updates == 0 && !preamble.is_empty() {
                self.flush_held_as_non_last(emit);
                for msg in preamble {
                    self.emit_bytes(msg, emit);
                }
            }
            return;
        }
        self.flush_held_as_non_last(emit);
        if target.skip_updates == 0 {
            for msg in preamble {
                self.emit_bytes(msg, emit);
            }
        }
        let last = turns.pop().expect("non-empty turns");
        for turn in turns {
            self.emit_turn(turn, model.as_deref(), false, false, emit);
        }
        self.held_last = Some(HeldTurn {
            turn: last,
            model,
            overflowed: self.overflowed,
        });
    }

    fn flush_held_as_non_last(&mut self, emit: &mut impl FnMut(Vec<u8>) -> bool) {
        if let Some(held) = self.held_last.take() {
            self.emit_turn(
                held.turn,
                held.model.as_deref(),
                false,
                held.overflowed,
                emit,
            );
        }
    }

    fn emit_turn(
        &mut self,
        turn: Turn,
        model: Option<&str>,
        is_run_last: bool,
        truncated: bool,
        emit: &mut impl FnMut(Vec<u8>) -> bool,
    ) {
        self.emitted_turn_id += 1;
        let id = Id::Number(self.emitted_turn_id);
        let prompt_msg = Message::Request {
            id: id.clone(),
            request: Request::Prompt {
                session_id: turn.session_id,
                prompt: turn.prompt,
            },
        };
        let Ok(prompt_line) = prompt_msg.write() else {
            self.left_out = true;
            return;
        };
        self.emit_bytes(prompt_line.into_bytes(), emit);
        for update in turn.updates {
            self.emit_bytes(update, emit);
        }
        let unfinished = truncated || !turn.has_updates || !turn.open_tool_calls.is_empty();
        if is_run_last && unfinished {
            return;
        }
        let stop_reason = if unfinished {
            StopReason::Cancelled
        } else {
            StopReason::EndTurn
        };
        let meta = TranscriptMeta {
            time: None,
            usage: None,
            model: model.map(str::to_owned),
        };
        let answer_result = Answer::Prompt { stop_reason }.value_with_meta(&meta);
        match answer_result.ok().and_then(|result| {
            (Message::Response {
                id,
                result: Ok(result),
            })
            .write()
            .ok()
        }) {
            Some(answer_line) => self.emit_bytes(answer_line.into_bytes(), emit),
            None => self.left_out = true,
        }
    }

    fn emit_bytes(&mut self, bytes: Vec<u8>, emit: &mut impl FnMut(Vec<u8>) -> bool) {
        if !self.sink_closed && !emit(bytes) {
            self.sink_closed = true;
            self.left_out = true;
        }
    }
}

/// Tracks unfinished tool calls (`pending` or `in_progress`) within a turn.
fn track_tool_status(open: &mut BTreeSet<String>, update: &SessionUpdate) {
    match update {
        SessionUpdate::ToolCall(call) => match call.status {
            ToolStatus::Completed | ToolStatus::Failed => {
                open.remove(&call.id);
            }
            ToolStatus::Pending | ToolStatus::InProgress => {
                open.insert(call.id.clone());
            }
        },
        SessionUpdate::ToolCallUpdate(update) => match update.status {
            Some(ToolStatus::Completed | ToolStatus::Failed) => {
                open.remove(&update.id);
            }
            Some(ToolStatus::Pending | ToolStatus::InProgress) => {
                open.insert(update.id.clone());
            }
            None => {}
        },
        _ => {}
    }
}

fn is_child_session(entry: &Value) -> bool {
    entry
        .get("_meta")
        .and_then(|meta| meta.get("opencode/child-session"))
        .is_some_and(|val| !matches!(val, Value::Null | Value::Bool(false)))
}

/// Picks the newest non-child session from `listed`, preferring `cwd` when at
/// least one listed session matches it.
fn newest_session<'a>(listed: &'a [ListedSession], cwd: &str) -> Option<&'a ListedSession> {
    let mut matching = listed.iter().filter(|s| s.cwd == cwd).peekable();
    let pool: Vec<&ListedSession> = if matching.peek().is_some() {
        matching.collect()
    } else {
        listed.iter().collect()
    };
    pool.into_iter().max_by(|a, b| {
        compare_updated_at(a.updated_at.as_deref(), b.updated_at.as_deref())
            .then_with(|| a.id.cmp(&b.id))
    })
}

/// Selects every session created or resumed since `snapshot`, ordered
/// chronologically (oldest `updatedAt` first) for replay. Returns `(targets,
/// skipped_unbaselined)` where `skipped_unbaselined` is true if a pre-existing
/// non-resumed session changed (e.g. reopened mid-run) so its old turns are
/// skipped rather than duplicated, signaling `left_out`.
fn select_replay_targets(
    listed: &[ListedSession],
    options: &Options,
    snapshot: &Snapshot,
) -> (Vec<LoadTarget>, bool) {
    // Direct target with no pre-run snapshot (e.g. targeted crate test).
    if snapshot.prior.is_empty()
        && snapshot.resumed.is_none()
        && let Some(target_id) = &options.target_session
    {
        let found = listed.iter().find(|s| s.id == *target_id);
        return (
            vec![LoadTarget {
                id: target_id.clone(),
                cwd: found.map_or_else(|| options.cwd.clone(), |s| s.cwd.clone()),
                updated_at: found.and_then(|s| s.updated_at.clone()),
                skip_updates: 0,
            }],
            false,
        );
    }

    let resumed_id = snapshot.resumed.as_ref().map(|(id, _)| id.as_str());
    let resumed_skip = snapshot.resumed.as_ref().map_or(0, |(_, skip)| *skip);
    let mut targets = Vec::new();
    let mut skipped_unbaselined = false;
    for session in listed {
        let is_resumed = resumed_id == Some(session.id.as_str());
        let is_new = !snapshot.prior.contains_key(&session.id);
        let is_changed = snapshot
            .prior
            .get(&session.id)
            .is_some_and(|before| *before != session.updated_at);
        if is_new || is_resumed {
            targets.push(LoadTarget {
                id: session.id.clone(),
                cwd: session.cwd.clone(),
                updated_at: session.updated_at.clone(),
                skip_updates: if is_resumed { resumed_skip } else { 0 },
            });
        } else if is_changed {
            // An older session was modified without a pre-run update baseline:
            // skip it rather than duplicating its earlier turns, and report
            // `LeftOut`.
            skipped_unbaselined = true;
        }
    }
    // Always load an explicitly resumed session directly even if `session/list`
    // omitted it (for example when it ran in another working directory).
    if let Some((id, skip)) = &snapshot.resumed
        && !targets.iter().any(|t| t.id == *id)
    {
        targets.push(LoadTarget {
            id: id.clone(),
            cwd: options.cwd.clone(),
            updated_at: None,
            skip_updates: *skip,
        });
    }
    targets.sort_by(|a, b| {
        compare_updated_at(a.updated_at.as_deref(), b.updated_at.as_deref())
            .then_with(|| a.id.cmp(&b.id))
    });
    (targets, skipped_unbaselined)
}

/// Compares optional RFC 3339 timestamps by UTC instant. No timestamp comes
/// first, and then any that isn't valid RFC 3339, in the order of its text.
fn compare_updated_at(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    fn place(updated_at: &str) -> (Option<(i64, u32)>, &str) {
        match parse_rfc3339_utc(updated_at) {
            Some(instant) => (Some(instant), ""),
            None => (None, updated_at),
        }
    }
    a.map(place).cmp(&b.map(place))
}

/// Parses an RFC 3339 timestamp into `(utc_epoch_seconds, nanoseconds)`.
fn parse_rfc3339_utc(input: &str) -> Option<(i64, u32)> {
    let bytes = input.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let digit2 = |at: usize| -> Option<u32> {
        let a = bytes[at].checked_sub(b'0')?;
        let b = bytes[at + 1].checked_sub(b'0')?;
        (a <= 9 && b <= 9).then_some((a as u32) * 10 + (b as u32))
    };
    let year: i64 = input.get(0..4)?.parse().ok()?;
    let month = digit2(5)?;
    let day = digit2(8)?;
    let hour = digit2(11)?;
    let minute = digit2(14)?;
    let second = digit2(17)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut pos = 19;
    let mut nanos: u32 = 0;
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let start = pos;
        let mut scale: u32 = 100_000_000;
        while let Some(&b) = bytes.get(pos) {
            if !b.is_ascii_digit() {
                break;
            }
            if scale > 0 {
                nanos += u32::from(b - b'0') * scale;
                scale /= 10;
            }
            pos += 1;
        }
        if pos == start {
            return None;
        }
    }
    let offset_secs: i64 = match bytes.get(pos) {
        Some(b'Z' | b'z') if pos + 1 == bytes.len() => 0,
        Some(sign @ (b'+' | b'-')) if pos + 6 == bytes.len() && bytes[pos + 3] == b':' => {
            let oh = i64::from(digit2(pos + 1)?);
            let om = i64::from(digit2(pos + 4)?);
            if oh > 23 || om > 59 {
                return None;
            }
            let total = oh * 3600 + om * 60;
            if *sign == b'+' { total } else { -total }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)
        - offset_secs;
    Some((secs, nanos))
}

/// Days since 1970-01-01 (Howard Hinnant's civil-to-days algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Validates and normalizes an ACP `session_info_update` notification
/// belonging to `expected_session_id` (which `crates/acp`'s `SessionUpdate`
/// leaves out for live control sessions, but OpenCode emits on compaction
/// replay). Returns normalized JSON bytes compliant with ACP v1's
/// `SessionInfoUpdate` schema, or `None` if `line` is not a valid
/// `session_info_update` for `expected_session_id`.
fn parse_session_info_update(line: &[u8], expected_session_id: &str) -> Option<Vec<u8>> {
    let value = json::object(line, MAX_MESSAGE).ok()?;
    if value.repeated().is_some() {
        return None;
    }
    let Envelope::Notification {
        method,
        params: Some(params),
    } = Envelope::read(value).ok()?
    else {
        return None;
    };
    if method != Method::Update.name() {
        return None;
    }
    if params.get("sessionId").and_then(Value::as_str) != Some(expected_session_id) {
        return None;
    }
    let update = params.get("update")?;
    if update.get("sessionUpdate").and_then(Value::as_str) != Some("session_info_update") {
        return None;
    }
    let mut out_update = vec![(
        "sessionUpdate".to_owned(),
        Value::String("session_info_update".to_owned()),
    )];
    if let Some(title) = update.get("title") {
        if !matches!(title, Value::String(_) | Value::Null) {
            return None;
        }
        out_update.push(("title".to_owned(), title.clone()));
    }
    if let Some(updated_at) = update.get("updatedAt") {
        if !matches!(updated_at, Value::String(_) | Value::Null) {
            return None;
        }
        out_update.push(("updatedAt".to_owned(), updated_at.clone()));
    }
    if let Some(meta) = update.get("_meta") {
        if !matches!(meta, Value::Object(_) | Value::Null) {
            return None;
        }
        out_update.push(("_meta".to_owned(), meta.clone()));
    }
    let normalized = Value::Object(vec![
        ("jsonrpc".to_owned(), Value::String("2.0".to_owned())),
        (
            "method".to_owned(),
            Value::String(Method::Update.name().to_owned()),
        ),
        (
            "params".to_owned(),
            Value::Object(vec![
                (
                    "sessionId".to_owned(),
                    Value::String(expected_session_id.to_owned()),
                ),
                ("update".to_owned(), Value::Object(out_update)),
            ]),
        ),
    ]);
    let text = json::line(&normalized)?;
    (text.len() <= MAX_MESSAGE).then(|| text.into_bytes())
}

/// The `messageId` of the `session/update` in `line`, which `crates/acp`'s
/// `SessionUpdate` leaves out.
fn message_id(line: &[u8]) -> Option<String> {
    let value = json::object(line, MAX_MESSAGE).ok()?;
    let id = value.get("params")?.get("update")?.get("messageId")?;
    id.as_str().map(str::to_owned)
}

fn content_size(content: &Content) -> usize {
    match content {
        Content::Text(text) => text.len(),
        Content::Link { uri, name, .. } => uri.len() + name.len(),
        Content::Resource(acp::Resource::Text { uri, text, .. }) => uri.len() + text.len(),
        Content::Resource(acp::Resource::Blob { uri, blob, .. }) => uri.len() + blob.len(),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::cmp::Ordering;
    use std::io::Read;
    use std::process::{Command, Stdio};

    #[test]
    fn rfc3339_parser_matches_gnu_date_oracle_and_compares_correctly() {
        let samples = [
            "1970-01-01T00:00:00Z",
            "2000-02-29T23:59:59.5Z",
            "2024-02-29T12:34:56.007890123Z",
            "2026-06-01T00:00:05Z",
            "2026-06-01T00:00:05.123Z",
            "2026-06-01T02:00:05+02:00",
            "2026-12-31T23:30:00-05:30",
            "2027-01-01T00:00:00+09:00",
        ];
        for sample in samples {
            let mut cmd = Command::new("/bin/date");
            cmd.args(["-u", "-d", sample, "+%s %N"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let (mut child, status) = linux::spawn(&mut cmd).expect("GNU date is available");
            let mut text = String::new();
            child
                .stdout
                .take()
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            let exit = status.recv().unwrap().unwrap();
            assert!(exit.success(), "{sample}: {exit:?}");
            let mut parts = text.split_whitespace();
            let expected_secs: i64 = parts.next().unwrap().parse().unwrap();
            let expected_nanos: u32 = parts.next().unwrap().parse().unwrap();
            assert_eq!(
                parse_rfc3339_utc(sample),
                Some((expected_secs, expected_nanos)),
                "mismatch for {sample}"
            );
        }
        assert_eq!(
            compare_updated_at(
                Some("2026-06-01T00:00:05Z"),
                Some("2026-06-01T00:00:05.123Z")
            ),
            Ordering::Less
        );
        assert_eq!(
            compare_updated_at(
                Some("2026-06-01T02:00:05+02:00"),
                Some("2026-06-01T00:00:05Z")
            ),
            Ordering::Equal
        );
        // A sort can panic on an order that goes round, as this one would if
        // a time that isn't valid were compared as text with one that is.
        let times = [
            None,
            Some("2026-12-22T09"),
            Some("2026-12-22T12:00:00+05:00"),
            Some("2026-12-22T08:00:00Z"),
        ];
        for (at, earlier) in times.iter().enumerate() {
            for later in &times[at + 1..] {
                assert_eq!(compare_updated_at(*earlier, *later), Ordering::Less);
                assert_eq!(compare_updated_at(*later, *earlier), Ordering::Greater);
            }
        }
        for invalid in [
            "",
            "not-a-date",
            "2026-13-01T00:00:00Z",
            "2026-06-01T00:00:05.",
            "2026-06-01T00:00:05",
            "2026-06-01T00:00:05+25:00",
        ] {
            assert_eq!(parse_rfc3339_utc(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn oversized_line_position_is_preserved_across_chunk_boundaries() {
        let sid = "ses-big";
        let huge = format!(
            "{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"{sid}\",\"update\":{{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{{\"type\":\"text\",\"text\":\"{}\"}}}}}}}}\n",
            "x".repeat(MAX_MESSAGE + 128)
        );
        let init_resp = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1}}\n";
        let list_resp = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"sessions\":[{{\"sessionId\":\"{sid}\",\"cwd\":\"/w\",\"updatedAt\":\"2026-12-21T12:00:00Z\"}}]}}}}\n"
        );
        let load_resp = "{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\n";
        let user = |t: &str| {
            format!(
                "{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"{sid}\",\"update\":{{\"sessionUpdate\":\"user_message_chunk\",\"content\":{{\"type\":\"text\",\"text\":\"{t}\"}}}}}}}}\n"
            )
        };
        let agent = |t: &str| {
            format!(
                "{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"{sid}\",\"update\":{{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{{\"type\":\"text\",\"text\":\"{t}\"}}}}}}}}\n"
            )
        };

        // Case 1: oversized update followed immediately by load response in ONE chunk
        // AND split right after the oversized line's newline — both must set left_out=true.
        let body1 = format!("{}{huge}{}{load_resp}", user("Hi"), agent("After"));
        let split1 = user("Hi").len() + huge.len();
        for chunks in [
            vec![body1.as_bytes()],
            vec![&body1.as_bytes()[..split1], &body1.as_bytes()[split1..]],
        ] {
            let options = Options {
                cwd: "/w".to_owned(),
                auth_method: None,
                read_model: false,
                resume: false,
                target_session: None,
                preserve_files: Vec::new(),
            };
            let (mut r, _) = Replayer::new_replay(options, Snapshot::empty());
            let mut emitted = Vec::new();
            let mut sink = |m: Vec<u8>| {
                emitted.push(m);
                true
            };
            r.feed(init_resp.as_bytes(), &mut sink);
            r.feed(list_resp.as_bytes(), &mut sink);
            for chunk in chunks {
                r.feed(chunk, &mut sink);
            }
            let out = r.finish(&mut sink);
            assert!(out.completed && out.left_out, "{out:?}");
            assert_eq!(emitted.len(), 3);
        }

        // Case 2: resume with skip_updates=3 where update #2 is oversized, followed by
        // a new prompt + reply + load response — both in one chunk and split across chunks,
        // the old oversized update is skipped cleanly (left_out=false) and the new turn is kept.
        let body2 = format!(
            "{}{huge}{}{}{}{load_resp}",
            user("Old"),
            agent("OldEnd"),
            user("NewPrompt"),
            agent("NewReply"),
        );
        let split2 = user("Old").len() + huge.len();
        for chunks in [
            vec![body2.as_bytes()],
            vec![&body2.as_bytes()[..split2], &body2.as_bytes()[split2..]],
        ] {
            let options = Options {
                cwd: "/w".to_owned(),
                auth_method: None,
                read_model: false,
                resume: true,
                target_session: Some(sid.to_owned()),
                preserve_files: Vec::new(),
            };
            let snap = Snapshot {
                prior: BTreeMap::from([(sid.to_owned(), Some("2026-12-21T11:00:00Z".to_owned()))]),
                resumed: Some((sid.to_owned(), 3)),
            };
            let (mut r, _) = Replayer::new_replay(options, snap);
            let mut emitted = Vec::new();
            let mut sink = |m: Vec<u8>| {
                emitted.push(m);
                true
            };
            r.feed(init_resp.as_bytes(), &mut sink);
            r.feed(list_resp.as_bytes(), &mut sink);
            for chunk in chunks {
                r.feed(chunk, &mut sink);
            }
            let out = r.finish(&mut sink);
            assert!(out.completed && !out.left_out, "{out:?}");
            assert_eq!(emitted.len(), 3);
            let joined: String = emitted
                .iter()
                .map(|m| String::from_utf8_lossy(m))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                joined.contains("NewPrompt") && joined.contains("NewReply"),
                "{joined}"
            );
            assert!(!joined.contains("Old"), "{joined}");
        }
    }
}
