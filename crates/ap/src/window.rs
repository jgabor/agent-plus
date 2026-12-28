//! A native window on the user's Wayland session, which shows a desktop's
//! screen. It speaks Wayland through `wayrs-client`, which is Rust all the
//! way down to the socket, so the static binary needs no libwayland.
//!
//! The screen is the VMM's copy, which a [`Screen`] shares between the
//! process that runs the guest and the one that shows the window: a memory
//! file, sealed so that it can't shrink, and a stream of messages, each of
//! which says which rectangle of the screen a flush changed. The window
//! reads those strictly, as [`Damage`] says, because the guest drew every
//! pixel, and draws the file scaled to its own size. Its pointer, scaled
//! back to the screen, and its keys, as key positions, go to the desktop's
//! keyboard and pointer. The keymap of your keyboard layout, which your
//! session gives the window's keyboard, goes to the desktop too, and so
//! does the layout of it that your session selects, so that those positions
//! type what they type for you. Another window, on a session with another
//! layout, may have sent its own since, so both go again each time the
//! window gets your keyboard or a click, or you select another layout. Its
//! title is the caller's alone.
//!
//! The window runs on a thread of its own. It closes when you close it, when
//! [`Window::close`] closes it, or once the VMM's end of the stream hangs
//! up, because the machine ended.
//!
//! Any number of windows can show one screen at once, in this process or in
//! another. [`Screens`] reads the VMM's stream as a window does, and passes
//! what changed on to a stream of each window's own, so a window that reads
//! slowly holds back no other. A [`Recording`] reads what changed in the
//! same way, and writes the screen to a file as AV1 video in WebM.

use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{env, mem, ptr, slice};

use av1::{
    Config, DEFAULT_BASE_Q_IDX, Encoder, MotionHint as Av1MotionHint, SETTLE_BASE_Q_IDX,
    SUPERBLOCK_SIZE, WebmWriter,
};
use guest::protocol::MAX_KEYMAP;
use vmm::gpu::{
    DAMAGE, HEIGHT, MAX_MOTION_HINTS, MotionHint, Rect, SHARED_BYTES, SHARED_HINTS_BYTES, Settle,
    Settling, WIDTH, read_shared_hints, validate_motion_hint,
};
use vmm::input::{
    ABS_X, ABS_Y, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_ABS, EV_KEY, EV_REL, Event as InputEvent,
    KEYS, Kind, REL_HWHEEL, REL_WHEEL,
};
use wayrs_client::protocol::wl_buffer::WlBuffer;
use wayrs_client::protocol::wl_compositor::WlCompositor;
use wayrs_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayrs_client::protocol::wl_pointer::{self, WlPointer};
use wayrs_client::protocol::wl_seat::{self, WlSeat};
use wayrs_client::protocol::wl_shm::{self, WlShm};
use wayrs_client::protocol::wl_shm_pool::WlShmPool;
use wayrs_client::protocol::wl_surface::WlSurface;
use wayrs_client::{ConnectError, Connection, EventCtx, IoMode};
use wayrs_protocols::xdg_shell::xdg_surface::{self, XdgSurface};
use wayrs_protocols::xdg_shell::xdg_toplevel::{self, XdgToplevel};
use wayrs_protocols::xdg_shell::xdg_wm_base::{self, XdgWmBase};

use crate::paths::NewFile;

/// The most bytes of damage messages the window reads at once. More waits
/// for the next read, so a flood holds no more of the window's memory.
const DAMAGE_READ: usize = 64 * DAMAGE;
/// How far a scroll that comes without steps, such as a touchpad's, goes
/// for one step of the wheel, in Wayland's units.
const WHEEL_STEP: f64 = 15.0;

/// The most bytes a recording holds, as SPEC.md's Run says.
const RECORDING_BYTES: u64 = 256 << 20;
/// What a frame may add to a recording's file past its own bytes: the
/// headers before the first, and a cluster's, a block's, and a cue's for
/// each.
const RECORDING_SLACK: u64 = 4096;
/// How long after a recording's last keyframe its next frame is one too, as
/// SPEC.md's Run says.
const RECORDING_KEYFRAMES: Duration = Duration::from_secs(10);
/// The screen's superblocks, as the encoder codes them, in rows.
const BLOCK_COLUMNS: u32 = WIDTH.div_ceil(SUPERBLOCK_SIZE as u32);
/// The words of a mask with a bit for each superblock, as the encoder takes
/// one.
const BLOCK_WORDS: usize = av1::dirty_mask_words(WIDTH, HEIGHT);
/// Which superblocks of the screen changed: bit `row * BLOCK_COLUMNS +
/// column`, in words of 64 bits.
type Blocks = [u64; BLOCK_WORDS];

/// Whether a window has taken the descriptor that `WAYLAND_SOCKET` numbers.
/// A process has it once, because the window closes it, as libwayland
/// does, and its number can name another file after that. libwayland
/// unsets the variable, but `wayrs-client` leaves it set, and only a
/// process with one thread can unset it soundly.
static TAKEN: AtomicBool = AtomicBool::new(false);

/// The number in `WAYLAND_SOCKET`, as `wayrs-client` reads it. Whenever
/// there is one, a connection takes that descriptor, and looks for no other
/// socket.
fn numbered() -> Option<RawFd> {
    env::var("WAYLAND_SOCKET").ok()?.parse().ok()
}

/// Why a window finds no socket once an earlier one took the descriptor
/// that `WAYLAND_SOCKET` numbers.
fn taken() -> io::Error {
    let why = "an earlier window took the socket that WAYLAND_SOCKET numbers";
    let error = io::Error::new(io::ErrorKind::NotFound, why);
    needs_socket(ConnectError::Io(error))
}

/// Finds the session's Wayland socket, as a window looks for it, and says
/// whether something listens there. The socket is the connected descriptor
/// that `WAYLAND_SOCKET` numbers, which is left open, or else the file that
/// `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY` name, which takes a connection
/// that closes at once. Once a window has taken the descriptor, there is
/// none while the variable is set. With no socket, the error's kind is
/// `NotFound`.
pub fn find_socket() -> io::Result<()> {
    if let Some(fd) = numbered() {
        if TAKEN.load(Ordering::Relaxed) {
            return Err(taken());
        }
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the kernel writes a `stat` to the pointer, and reads only
        // the number, which needn't be open.
        let found = unsafe { libc::fstat(fd, stat.as_mut_ptr()) } == 0
            // SAFETY: `fstat` succeeded, so it wrote the whole `stat`.
            && unsafe { stat.assume_init() }.st_mode & libc::S_IFMT == libc::S_IFSOCK;
        return match found {
            true => Ok(()),
            false => Err(needs_socket(ConnectError::NotEnoughEnvVars)),
        };
    }
    let (Some(directory), Some(display)) = (
        env::var_os("XDG_RUNTIME_DIR"),
        env::var_os("WAYLAND_DISPLAY"),
    ) else {
        return Err(needs_socket(ConnectError::NotEnoughEnvVars));
    };
    let path = PathBuf::from(directory).join(display);
    match UnixStream::connect(path) {
        Ok(_) => Ok(()),
        Err(error) => Err(needs_socket(ConnectError::Io(error))),
    }
}

/// A desktop's screen, as windows show it: the file that holds it, and the
/// window's end of the stream that says what changed. It outlives each
/// window, so the next one shows what the screen holds.
pub struct Screen {
    file: File,
    damage: UnixStream,
}

/// What the VMM gets of a [`Screen`]: the file to write the screen into, as
/// [`vmm::gpu::Shared`] takes it, and its end of the stream.
pub struct Sharing {
    pub file: File,
    pub damage: UnixStream,
}

impl Screen {
    /// A black screen, and what the VMM gets of it.
    pub fn new() -> io::Result<(Screen, Sharing)> {
        let file = memory_file(
            c"ap-screen",
            libc::MFD_ALLOW_SEALING,
            SHARED_BYTES + SHARED_HINTS_BYTES,
        )?;
        // A file that shrank would fault the window that reads past its end.
        let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
        // SAFETY: the call takes plain integers.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let (damage, theirs) = UnixStream::pair()?;
        let sharing = Sharing {
            file: file.try_clone()?,
            damage: theirs,
        };
        Ok((Screen { file, damage }, sharing))
    }
}

/// The file and the window's end of the stream, to send another process.
impl From<Screen> for [OwnedFd; 2] {
    fn from(screen: Screen) -> Self {
        [screen.file.into(), screen.damage.into()]
    }
}

/// The screen another process sent. A window maps the file, so the file
/// must be sealed so that it can't shrink, and hold the whole screen, or
/// reading it could fault.
impl TryFrom<[OwnedFd; 2]> for Screen {
    type Error = io::Error;

    fn try_from([file, damage]: [OwnedFd; 2]) -> io::Result<Self> {
        let file = File::from(file);
        // SAFETY: the call takes plain integers.
        let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
        let sealed = seals >= 0 && seals & libc::F_SEAL_SHRINK != 0;
        if !sealed || file.metadata()?.len() < SHARED_BYTES as u64 {
            return Err(invalid(
                "the screen's file can shrink, or doesn't hold the screen",
            ));
        }
        Ok(Screen {
            file,
            damage: UnixStream::from(damage),
        })
    }
}

/// A desktop's screen, which any number of windows show at once, and
/// recordings record. Each window gets a [`Screen`] of its own, whose
/// stream says what changed since it got it. What a window or a recording
/// hasn't read yet waits for it, merged, so nothing is held back for it,
/// and it misses nothing.
pub struct Screens {
    file: File,
    /// What each window and recording hasn't heard yet, until the VMM's end
    /// of the stream hangs up, and `None` after.
    windows: Arc<Mutex<Option<Vec<Arc<Changes>>>>>,
}

/// What changed on the screen that one window or recording hasn't heard
/// yet, and whether it hears no more, because it or the VMM's end hung up.
#[derive(Default)]
struct Changes {
    waiting: Mutex<Waiting>,
    changed: Condvar,
}

/// What changed, as one rectangle that holds it, for a window, and as the
/// superblocks it touched plus any bounded motion hints, for a recording.
#[derive(Default)]
struct Waiting {
    rect: Option<Rect>,
    blocks: Blocks,
    hints: Vec<MotionHint>,
    ended: bool,
}

enum NextChange {
    Changed(Blocks, Vec<MotionHint>),
    Timeout,
    Ended,
}

impl Changes {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds `rect`, which touched the superblocks `touched` and carried
    /// `new_hints`, to what hasn't been heard. False once nothing hears more.
    fn add(&self, rect: Rect, touched: &Blocks, new_hints: &[MotionHint]) -> bool {
        let mut waiting = self.lock();
        if waiting.ended {
            return false;
        }
        if waiting.rect.is_none() {
            waiting.hints.clear();
            waiting.hints.extend_from_slice(new_hints);
        } else {
            waiting.hints = compose_hints(&waiting.hints, new_hints);
        }
        waiting.rect = Some(waiting.rect.map_or(rect, |waiting| waiting.union(rect)));
        for (word, touched) in waiting.blocks.iter_mut().zip(touched) {
            *word |= touched;
        }
        self.changed.notify_all();
        true
    }

    fn end(&self) {
        self.lock().ended = true;
        self.changed.notify_all();
    }

    /// Waits for a change, and takes what changed since the last: the
    /// rectangle that holds it, the superblocks it touched, and any bounded
    /// motion hints. `None` once nothing hears more.
    fn next(&self) -> Option<(Rect, Blocks, Vec<MotionHint>)> {
        let mut waiting = self.lock();
        loop {
            if let Some(rect) = waiting.rect.take() {
                return Some((
                    rect,
                    mem::take(&mut waiting.blocks),
                    mem::take(&mut waiting.hints),
                ));
            }
            if waiting.ended {
                return None;
            }
            waiting = self
                .changed
                .wait(waiting)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Waits until a change arrives, the stream ends, or `deadline` passes.
    fn next_until(&self, deadline: Instant) -> NextChange {
        let mut waiting = self.lock();
        loop {
            if waiting.rect.take().is_some() {
                return NextChange::Changed(
                    mem::take(&mut waiting.blocks),
                    mem::take(&mut waiting.hints),
                );
            }
            if waiting.ended {
                return NextChange::Ended;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return NextChange::Timeout;
            };
            let (guard, result) = self
                .changed
                .wait_timeout(waiting, left)
                .unwrap_or_else(PoisonError::into_inner);
            waiting = guard;
            if result.timed_out() && waiting.rect.is_none() && !waiting.ended {
                return NextChange::Timeout;
            }
        }
    }

    /// Tells the window on `stream` what changed, as it changes, until it
    /// hears no more.
    fn tell(&self, stream: &UnixStream) {
        while let Some((rect, _, _)) = self.next() {
            if (&*stream).write_all(&damage_message(rect)).is_err() {
                return self.end();
            }
        }
    }
}

/// Composes two consecutive flush hint sets when flushes coalesce before the
/// recorder drains them: consecutive scrolls on the same rectangle or chained
/// moves of the same window accumulate `(dx, dy)`; anything else drops hints.
fn compose_hints(prev: &[MotionHint], next: &[MotionHint]) -> Vec<MotionHint> {
    if prev.is_empty() || next.is_empty() {
        return Vec::new();
    }
    let mut composed = Vec::new();
    for &b in next {
        if composed.len() >= MAX_MOTION_HINTS {
            break;
        }
        let matching = prev.iter().find(|a| {
            a.width == b.width
                && a.height == b.height
                && ((a.x == b.x && a.y == b.y)
                    || (i64::from(b.x) - i64::from(b.dx) == i64::from(a.x)
                        && i64::from(b.y) - i64::from(b.dy) == i64::from(a.y)))
        });
        let Some(&a) = matching else {
            continue;
        };
        let (Some(dx), Some(dy)) = (a.dx.checked_add(b.dx), a.dy.checked_add(b.dy)) else {
            continue;
        };
        if let Some(valid) = validate_motion_hint(MotionHint {
            x: b.x,
            y: b.y,
            width: b.width,
            height: b.height,
            dx,
            dy,
        }) {
            composed.push(valid);
        }
    }
    composed
}

/// The superblocks that `rect`, which lies on the screen, touches.
fn blocks(rect: Rect) -> Blocks {
    let side = SUPERBLOCK_SIZE as u32;
    let mut blocks = Blocks::default();
    for row in rect.y / side..=(rect.y + rect.height - 1) / side {
        for column in rect.x / side..=(rect.x + rect.width - 1) / side {
            let bit = (row * BLOCK_COLUMNS + column) as usize;
            blocks[bit / 64] |= 1 << (bit % 64);
        }
    }
    blocks
}

impl Screens {
    /// Reads what changed on `screen`, the one that the VMM shares, on a
    /// thread of its own, as a window does, until the VMM's end hangs up,
    /// or until it refuses a change, and tells `refused` why.
    pub fn new(screen: Screen, refused: impl FnOnce(String) + Send + 'static) -> io::Result<Self> {
        let Screen { file, damage } = screen;
        let hints_map = (file.metadata()?.len() >= (SHARED_BYTES + SHARED_HINTS_BYTES) as u64)
            .then(|| Pixels::map(&file, SHARED_BYTES + SHARED_HINTS_BYTES, libc::PROT_READ))
            .transpose()?;
        let windows = Arc::new(Mutex::new(Some(Vec::new())));
        let told = Arc::clone(&windows);
        thread::Builder::new()
            .name("ap-screens".to_owned())
            .spawn(move || {
                let bad = pass_on(&damage, hints_map.as_ref(), &told);
                let windows = told.lock().unwrap_or_else(PoisonError::into_inner).take();
                for window in windows.into_iter().flatten() {
                    window.end();
                }
                if let Some(reason) = bad {
                    refused(reason);
                }
            })?;
        Ok(Self { file, windows })
    }

    /// A screen for one more window. Its stream says what changes from now
    /// on, and ends once the VMM's end hangs up, at once if it has.
    pub fn screen(&self) -> io::Result<Screen> {
        let (damage, theirs) = UnixStream::pair()?;
        let file = self.file.try_clone()?;
        self.hear("ap-screen", move |changes| changes.tell(&theirs))?;
        Ok(Screen { file, damage })
    }

    /// Records the screen from now on to the new file `to`, as
    /// [`Recording`] says, and tells `tell` what goes wrong.
    pub fn record(
        &self,
        to: NewFile,
        tell: impl Fn(&str) + Send + 'static,
    ) -> io::Result<Recording> {
        self.record_within(to, RECORDING_BYTES, RECORDING_KEYFRAMES, tell)
    }

    /// Records as [`Screens::record`] does, in at most `most` bytes, with a
    /// keyframe each `every`.
    fn record_within(
        &self,
        to: NewFile,
        most: u64,
        every: Duration,
        tell: impl Fn(&str) + Send + 'static,
    ) -> io::Result<Recording> {
        let screen = self.file.try_clone()?;
        let thread = self.hear("ap-recording", move |changes| {
            if let Err(why) = record(&changes, &screen, &to, most, every, &tell) {
                tell(&why);
            }
            changes.end();
        })?;
        Ok(Recording(thread))
    }

    /// Hears what changes from now on, with `hearing`, on a thread named
    /// `name`, which returns once nothing hears more. That is at once if
    /// the VMM's end has hung up.
    fn hear(
        &self,
        name: &str,
        hearing: impl FnOnce(Arc<Changes>) + Send + 'static,
    ) -> io::Result<JoinHandle<()>> {
        let changes = Arc::new(Changes::default());
        let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *windows {
            Some(windows) => windows.push(Arc::clone(&changes)),
            None => changes.end(),
        }
        thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || hearing(changes))
    }
}

/// The screen, recorded to a file as AV1 video in a WebM container, from
/// the first change on: a frame then, one for each change after, timed from
/// the first, and at most one higher-quality settle frame on the 250 ms quiet
/// boundary with no frames while settled. The next frame once
/// [`RECORDING_KEYFRAMES`] have passed since the last keyframe is one too, so
/// that a player can seek to it. The last frame is shown once more as the
/// recording ends, so the video lasts until then. A screen that never changes
/// leaves no file. It ends when the VMM's end hangs up, or once the next
/// frame would take the file past its bound, and its file is whole then. A
/// file that a recording ending some other way leaves holds each frame written
/// before that.
pub struct Recording(JoinHandle<()>);

impl Recording {
    /// Waits for the recording to end.
    pub fn wait(self) {
        let _ = self.0.join();
    }
}

/// Records the screen in `screen` as `changes` says it changes, to the new
/// file `to`, in at most `most` bytes, and tells `tell` once it
/// stops because a frame would take it past that. Returns once nothing
/// hears more, or why it can't record.
fn record(
    changes: &Changes,
    screen: &File,
    to: &NewFile,
    most: u64,
    every: Duration,
    tell: &dyn Fn(&str),
) -> Result<(), String> {
    if changes.next().is_none() {
        return Ok(());
    }
    let started = Instant::now();
    let path = to.path();
    let file = to.create().map_err(cant(path))?;
    let pixels = Pixels::map(screen, SHARED_BYTES, libc::PROT_READ).map_err(cant(path))?;
    let mut encoder = Encoder::new(Config {
        width: WIDTH,
        height: HEIGHT,
        base_q_idx: DEFAULT_BASE_Q_IDX,
    })
    .map_err(cant(path))?;
    let mut video = WebmWriter::new(file, &encoder).map_err(cant(path))?;
    let mut frame = encoder
        .encode_keyframe_xrgb(pixels.bytes())
        .map_err(cant(path))?;
    let mut at = 0;
    let mut keyed = at;
    let mut unsettled = blocks(Rect::SCREEN);
    let mut settling = Some(Settling::after(started));
    loop {
        if video.finished_bytes() + frame.len() as u64 + RECORDING_SLACK > most {
            tell(&format!(
                "the recording at {} holds {} MiB, as much as it can, so it records no more",
                path.display(),
                most >> 20
            ));
            break;
        }
        video.write_frame(&frame, at).map_err(cant(path))?;

        let next = loop {
            let change = match settling.map(|wait| wait.at(Instant::now())) {
                Some(Settle::Until(deadline)) => match changes.next_until(deadline) {
                    NextChange::Changed(dirty, hints) => Some((dirty, hints)),
                    NextChange::Timeout => continue,
                    NextChange::Ended => break None,
                },
                Some(Settle::Settled | Settle::Unsettled) => {
                    match changes.next_until(Instant::now()) {
                        NextChange::Changed(dirty, hints) => Some((dirty, hints)),
                        NextChange::Ended => break None,
                        NextChange::Timeout => {
                            let now = Instant::now();
                            let dirty = mem::take(&mut unsettled);
                            settling = None;
                            if let Some(crisp) = encoder
                                .encode_settle_xrgb(pixels.bytes(), &dirty, SETTLE_BASE_Q_IDX)
                                .map_err(cant(path))?
                            {
                                break Some((
                                    crisp,
                                    now.duration_since(started).as_millis() as u64,
                                ));
                            }
                            continue;
                        }
                    }
                }
                None => changes.next().map(|(_, dirty, hints)| (dirty, hints)),
            };
            let Some((dirty, hints)) = change else {
                break None;
            };
            let now = Instant::now();
            let av1_hints = to_av1_hints(&hints);
            let encoded = encoder
                .encode_inter_xrgb_with_hints(pixels.bytes(), &dirty, &av1_hints)
                .map_err(cant(path))?;
            for (dst, src) in unsettled.iter_mut().zip(&dirty) {
                *dst |= *src;
            }
            settling = Some(Settling::after(Instant::now()));
            break Some((encoded, now.duration_since(started).as_millis() as u64));
        };
        let Some((next_frame, next_at)) = next else {
            break;
        };
        frame = next_frame;
        at = next_at;
        if Duration::from_millis(at - keyed) >= every {
            // A keyframe takes the frame's place. At the settle frame's
            // quality, it leaves nothing on the screen to sharpen.
            frame = encoder
                .encode_keyframe_xrgb_at(pixels.bytes(), SETTLE_BASE_Q_IDX)
                .map_err(cant(path))?;
            unsettled = Blocks::default();
            settling = None;
            keyed = at;
        }
    }
    let end = started.elapsed().as_millis() as u64;
    video.finish(end).map_err(cant(path))?;
    Ok(())
}

fn to_av1_hints(hints: &[MotionHint]) -> Vec<Av1MotionHint> {
    hints
        .iter()
        .map(|h| Av1MotionHint {
            x: h.x,
            y: h.y,
            width: h.width,
            height: h.height,
            dx: h.dx,
            dy: h.dy,
        })
        .collect()
}

/// Why the recording to `path` stops, for `error`.
fn cant<E: std::fmt::Display>(path: &Path) -> impl Fn(E) -> String + '_ {
    move |error| format!("can't record to {}: {error}", path.display())
}

/// The message that says `rect` of the screen changed, as the VMM writes
/// it, and [`Damage`] reads it. The VMM's own is private to `vmm`, which
/// the guest's compositor is built from too, so making it public would
/// change the compositor.
fn damage_message(rect: Rect) -> [u8; DAMAGE] {
    let mut message = [0; DAMAGE];
    for (at, field) in [rect.x, rect.y, rect.width, rect.height]
        .into_iter()
        .enumerate()
    {
        message[at * 4..at * 4 + 4].copy_from_slice(&field.to_le_bytes());
    }
    message
}

/// Reads the stream of what changed on the screen, and adds each change to
/// what each window hasn't heard. Returns once the stream ends, with why a
/// change was refused, if one was.
fn pass_on(
    damage: &UnixStream,
    hints_map: Option<&Pixels>,
    windows: &Mutex<Option<Vec<Arc<Changes>>>>,
) -> Option<String> {
    let mut reader = Damage::default();
    let mut read = vec![0; DAMAGE_READ];
    let mut last_seq = 0u32;
    loop {
        let len = match (&*damage).read(&mut read) {
            Ok(0) => return None,
            Ok(len) => len,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        match reader.read(&read[..len]) {
            Ok(Some(rect)) => {
                let touched = blocks(rect);
                let hints = hints_map
                    .and_then(|map| read_shared_hints(&map.bytes()[SHARED_BYTES..], &mut last_seq))
                    .unwrap_or_default();
                let mut windows = windows.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(windows) = &mut *windows {
                    windows.retain(|window| window.add(rect, &touched, &hints));
                }
            }
            Ok(None) => {}
            Err(reason) => return Some(reason),
        }
    }
}

/// What a window reaches of the desktop it shows.
pub trait Desktop: Send + 'static {
    /// Starts the desktop, if it isn't running.
    fn open_display(&self);
    /// Sends `events` to the keyboard or the pointer, which reports them as
    /// one.
    fn send(&self, device: Kind, events: &[InputEvent]);
    /// Gives the keyboard your layout's keymap, as XKB text of at most
    /// [`MAX_KEYMAP`] bytes, or its default layout for an empty one. A
    /// keymap starts at its first layout, and one that the keyboard has
    /// already changes nothing.
    fn keymap(&self, keymap: &[u8]);
    /// Selects the layout at `index`, from 0, of the keymap the keyboard
    /// last got, as your session selected it.
    fn select_layout(&self, index: u32);
    /// Tells you what the window did in place of what you asked, on
    /// standard error.
    fn tell(&self, message: &str) {
        crate::output::eprintln(format_args!("ap: {message}"));
    }
}

/// A new file of `len` zero bytes, in memory, which no program runs.
fn memory_file(name: &CStr, flags: libc::c_uint, len: usize) -> io::Result<File> {
    // SAFETY: the name is a C string that outlives the call, and the call
    // takes only it and plain integers.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new, and nothing else owns it.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.set_len(len as u64)?;
    Ok(file)
}

/// Reads the stream of damage messages, as [`vmm::gpu::DAMAGE`] says they
/// are, in pieces of any size. Each rectangle must have a pixel, and lie
/// inside the screen. It holds at most one message's bytes between reads,
/// and what it read comes back as one rectangle.
#[derive(Default)]
pub struct Damage {
    partial: Vec<u8>,
}

impl Damage {
    /// Reads `bytes`, and returns the smallest rectangle that holds each
    /// rectangle they finish, if they finish any, or why one is refused.
    pub fn read(&mut self, mut bytes: &[u8]) -> Result<Option<Rect>, String> {
        let mut changed: Option<Rect> = None;
        while !bytes.is_empty() {
            let take = (DAMAGE - self.partial.len()).min(bytes.len());
            self.partial.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            let Ok(message) = <[u8; DAMAGE]>::try_from(&self.partial[..]) else {
                continue;
            };
            self.partial.clear();
            let field = |at: usize| u32::from_le_bytes(message[at..at + 4].try_into().unwrap());
            let rect = Rect {
                x: field(0),
                y: field(4),
                width: field(8),
                height: field(12),
            };
            let inside = |start: u32, len: u32, size: u32| {
                len > 0 && start.checked_add(len).is_some_and(|end| end <= size)
            };
            if !inside(rect.x, rect.width, WIDTH) || !inside(rect.y, rect.height, HEIGHT) {
                return Err(format!(
                    "a change of {} by {} at {}, {} isn't on the screen",
                    rect.width, rect.height, rect.x, rect.y
                ));
            }
            changed = Some(changed.map_or(rect, |changed| changed.union(rect)));
        }
        Ok(changed)
    }
}

/// An open window, on a thread of its own.
pub struct Window {
    /// Dropped to close the window.
    stop: UnixStream,
    thread: JoinHandle<io::Result<()>>,
}

impl Window {
    /// Opens a window titled `title` on the session's Wayland socket, which
    /// shows `screen` and sends its pointer and keys to `desktop`. Once the
    /// compositor has shown it, it starts the desktop, and returns.
    ///
    /// The socket is the connected descriptor that `WAYLAND_SOCKET` numbers,
    /// which the process's first window takes and closes, as libwayland
    /// does, or else the file that `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY`
    /// name. A later window finds no socket while the variable is set. With
    /// no socket, the error's kind is `NotFound`.
    ///
    /// A screen shows in one window at a time, which reads what changed
    /// on it, so a second opens once the first has closed.
    pub fn open(title: &str, screen: &Screen, desktop: impl Desktop) -> io::Result<Self> {
        let title = CString::new(title)
            .map_err(|_| invalid("a window's title can't hold a NUL character"))?;
        let pixels = Pixels::map(&screen.file, SHARED_BYTES, libc::PROT_READ)?;
        let damage = screen.damage.try_clone()?;
        let mut shown = Shown::open(&title, pixels)?;
        // A keymap that came while the window opened reaches a desktop
        // that starts now before its first program does.
        shown.state.pass_on(&desktop);
        desktop.open_display();
        let (stop, stopped) = UnixStream::pair()?;
        let thread = thread::Builder::new()
            .name("ap-window".to_owned())
            .spawn(move || shown.run(&damage, &stopped, &desktop))?;
        Ok(Self { stop, thread })
    }

    /// Closes the window, if it is still open, and returns once the
    /// compositor has handled it.
    pub fn close(self) -> io::Result<()> {
        let Self { stop, thread } = self;
        drop(stop);
        joined(thread)
    }

    /// Waits until the window closes, because you closed it, or because the
    /// machine ended, and returns once the compositor has handled it.
    pub fn wait(self) -> io::Result<()> {
        let Self { stop, thread } = self;
        let closed = joined(thread);
        drop(stop);
        closed
    }
}

fn joined(thread: JoinHandle<io::Result<()>>) -> io::Result<()> {
    thread
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("the window's thread panicked")))
}

/// The window, as its thread holds it.
struct Shown {
    connection: Connection<State>,
    shm: WlShm,
    wm_base: XdgWmBase,
    surface: WlSurface,
    xdg_surface: XdgSurface,
    toplevel: XdgToplevel,
    /// The screen, as the VMM last wrote it.
    screen: Pixels,
    buffer: Option<Buffer>,
    state: State,
}

/// What the compositor's events have told the window.
#[derive(Default)]
struct State {
    /// The serial of a configure the window hasn't acknowledged.
    configure: Option<u32>,
    /// The size the last configure asked for, where 0 leaves a side to the
    /// window.
    asked: (i32, i32),
    /// The compositor asked the window to close.
    close: bool,
    /// A frame is drawn that the compositor hasn't shown yet.
    drawing: bool,
    /// The size of the buffer the window shows, which the pointer is
    /// scaled from.
    size: (u32, u32),
    /// How far each scroll has gone past its last whole step, vertical
    /// first.
    wheel: [f64; 2],
    /// Whether each axis's steps came on their own, so the scroll that
    /// comes with them is already passed on.
    stepped: [bool; 2],
    /// The keys and the buttons the desktop has heard pressed and not
    /// released.
    pressed: BTreeSet<u32>,
    buttons: BTreeSet<u16>,
    /// What the desktop has yet to hear, in order.
    unsent: Vec<Unsent>,
    /// The keymap the window's keyboard last got, as the desktop takes it,
    /// which is empty for one it doesn't take.
    keymap: Option<Vec<u8>>,
    /// Why the desktop doesn't take it, until you hear it.
    refused: Option<String>,
    /// The layout of the keymap that your session last selected, by its
    /// index from 0. A keymap starts at its first.
    layout: u32,
    /// Whether the window has your keyboard.
    focused: bool,
    /// The seat's pointer and its keyboard, while it has them.
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
}

/// What a window has yet to send its desktop.
enum Unsent {
    /// Why the desktop doesn't take your keymap, for you.
    Refused(String),
    Keymap(Vec<u8>),
    Layout(u32),
    /// What the pointer or the keys did.
    Events(Kind, Vec<InputEvent>),
}

impl State {
    fn events(&mut self, device: Kind, events: Vec<InputEvent>) {
        self.unsent.push(Unsent::Events(device, events));
    }

    /// Lets go of each key and button the desktop has heard held, so none
    /// stays down there.
    fn let_go(&mut self) {
        self.let_go_of_buttons();
        self.let_go_of_keys();
    }

    fn let_go_of_buttons(&mut self) {
        for button in mem::take(&mut self.buttons) {
            let event = InputEvent {
                kind: EV_KEY,
                code: button,
                value: 0,
            };
            self.events(Kind::Pointer, vec![event]);
        }
    }

    fn let_go_of_keys(&mut self) {
        for key in mem::take(&mut self.pressed) {
            let event = InputEvent {
                kind: EV_KEY,
                code: key as u16,
                value: 0,
            };
            self.events(Kind::Keyboard, vec![event]);
        }
    }

    /// Takes the keymap the window's keyboard got, as [`read_keymap`]
    /// read it. The desktop gets the first at once, so that it starts with
    /// your layout, and a later one only while the window has your
    /// keyboard, because another window may have it.
    fn keymap(&mut self, keymap: Result<Vec<u8>, String>) {
        let (keymap, refused) = match keymap {
            Ok(keymap) => (keymap, None),
            Err(why) => (Vec::new(), Some(why)),
        };
        let first = self.keymap.replace(keymap).is_none();
        self.refused = refused;
        self.layout = 0;
        if self.focused {
            self.use_layout();
        } else if first {
            // Your session says which layout you selected only once the
            // window has your keyboard.
            self.use_keymap();
        }
    }

    /// Takes the layout of the keymap at `index` that your session
    /// selected, for the desktop, when it is another.
    fn select_layout(&mut self, index: u32) {
        if index == self.layout {
            return;
        }
        self.layout = index;
        if self.focused {
            // With its keymap, because the desktop may have another's.
            self.use_layout();
        }
    }

    /// Takes your keyboard, for the window.
    fn focus(&mut self) {
        self.focused = true;
        self.use_layout();
    }

    /// Has the desktop use your keymap, and the layout of it you selected,
    /// in place of those of any other window.
    fn use_layout(&mut self) {
        if self.keymap.is_some() {
            self.use_keymap();
            self.unsent.push(Unsent::Layout(self.layout));
        }
    }

    /// Has the desktop use your keymap, in place of that of any other
    /// window, and tells you once if it doesn't take it.
    fn use_keymap(&mut self) {
        self.unsent.extend(self.refused.take().map(Unsent::Refused));
        self.unsent.extend(self.keymap.clone().map(Unsent::Keymap));
    }

    /// Sends `desktop` what it has yet to hear.
    fn pass_on(&mut self, desktop: &dyn Desktop) {
        for unsent in self.unsent.drain(..) {
            match unsent {
                Unsent::Refused(why) => desktop.tell(&why),
                Unsent::Keymap(keymap) => desktop.keymap(&keymap),
                Unsent::Layout(index) => desktop.select_layout(index),
                Unsent::Events(device, events) => desktop.send(device, &events),
            }
        }
    }
}

impl Shown {
    /// Opens the window, and returns once the compositor has handled its
    /// first buffer.
    fn open(title: &CString, screen: Pixels) -> io::Result<Self> {
        if numbered().is_some() && TAKEN.swap(true, Ordering::Relaxed) {
            return Err(taken());
        }
        let mut connection = Connection::connect().map_err(needs_socket)?;
        connection.blocking_roundtrip()?;
        let compositor: WlCompositor = bind(&mut connection, 4)?;
        let shm: WlShm = bind(&mut connection, 1)?;
        let wm_base = connection
            .bind_singleton_with_cb(1..=6, |ctx: EventCtx<State, XdgWmBase>| {
                if let xdg_wm_base::Event::Ping(serial) = ctx.event {
                    ctx.proxy.pong(ctx.conn, serial);
                }
            })
            .map_err(io::Error::other)?;
        // A session with no seat gets a window that takes no input. From
        // version 3, the window can give up a pointer or a keyboard.
        let _ = connection.bind_singleton_with_cb(3..=5, seat);
        let surface = compositor.create_surface(&mut connection);
        let xdg_surface = wm_base.get_xdg_surface_with_cb(&mut connection, surface, |ctx| {
            if let xdg_surface::Event::Configure(serial) = ctx.event {
                ctx.state.configure = Some(serial);
            }
        });
        let toplevel = xdg_surface.get_toplevel_with_cb(&mut connection, |ctx| match ctx.event {
            xdg_toplevel::Event::Configure(configure) => {
                ctx.state.asked = (configure.width, configure.height);
            }
            xdg_toplevel::Event::Close => ctx.state.close = true,
            _ => {}
        });
        toplevel.set_title(&mut connection, title.clone());
        // A surface gets a buffer only after the compositor's first
        // configure, which answers this commit.
        surface.commit(&mut connection);
        let mut shown = Self {
            connection,
            shm,
            wm_base,
            surface,
            xdg_surface,
            toplevel,
            screen,
            buffer: None,
            state: State::default(),
        };
        while shown.state.configure.is_none() {
            shown.connection.flush(IoMode::Blocking)?;
            shown.connection.recv_events(IoMode::Blocking)?;
            shown.connection.dispatch_events(&mut shown.state);
        }
        shown.configured()?;
        // The compositor handles requests in order, so it has handled the
        // commit when it answers the round trip.
        shown.connection.blocking_roundtrip()?;
        shown.connection.dispatch_events(&mut shown.state);
        Ok(shown)
    }

    /// Shows the screen and passes on the input until the window closes,
    /// and then closes it.
    fn run(
        &mut self,
        damage: &UnixStream,
        stop: &UnixStream,
        desktop: &dyn Desktop,
    ) -> io::Result<()> {
        let mut reader = Damage::default();
        let mut changed: Option<Rect> = None;
        let mut read = vec![0; DAMAGE_READ];
        let result = loop {
            // The connection may hold events it read while it waited for
            // another, and the socket won't wake the poll for those.
            match self.events(desktop) {
                Ok(true) => {}
                Ok(false) => break Ok(()),
                Err(error) => break Err(error),
            }
            if !self.state.drawing
                && let Some(rect) = changed.take()
            {
                self.draw(rect);
            }
            if let Err(error) = self.connection.flush(IoMode::Blocking) {
                break Err(error);
            }
            let mut polled = [pollable(&self.connection), pollable(damage), pollable(stop)];
            // SAFETY: `polled` holds `len` entries, which the kernel writes.
            let ready =
                unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, -1) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break Err(error);
            }
            let [_, damaged, stopped] = polled.map(|polled| polled.revents != 0);
            if stopped {
                break Ok(());
            }
            if damaged {
                match (&*damage).read(&mut read) {
                    // The machine ended.
                    Ok(0) => break Ok(()),
                    Ok(len) => match reader.read(&read[..len]) {
                        Ok(rect) => {
                            changed = match (changed, rect) {
                                (Some(changed), Some(rect)) => Some(changed.union(rect)),
                                (changed, rect) => changed.or(rect),
                            };
                        }
                        Err(reason) => {
                            break Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("the run sent the window a bad change: {reason}"),
                            ));
                        }
                    },
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => break Err(error),
                }
            }
        };
        // A key held as the window closes, such as the one that closed it,
        // isn't released in the window.
        self.state.let_go();
        self.state.pass_on(desktop);
        let closed = self.close();
        result.and(closed)
    }

    /// Reads and handles what the compositor sent, and passes the input on
    /// to `desktop`. False once you close the window.
    fn events(&mut self, desktop: &dyn Desktop) -> io::Result<bool> {
        match self.connection.recv_events(IoMode::NonBlocking) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        self.connection.dispatch_events(&mut self.state);
        self.state.pass_on(desktop);
        if self.state.close {
            return Ok(false);
        }
        if self.state.configure.is_some() {
            self.configured()?;
        }
        Ok(true)
    }

    /// Takes the configure that waits: a buffer of the size it asks for,
    /// or of the screen's, showing all of the screen.
    fn configured(&mut self) -> io::Result<()> {
        let Some(serial) = self.state.configure.take() else {
            return Ok(());
        };
        self.xdg_surface.ack_configure(&mut self.connection, serial);
        let side = |asked: i32, screen: u32| match u32::try_from(asked) {
            Ok(asked) if asked > 0 => asked,
            _ => screen,
        };
        let size = (
            side(self.state.asked.0, WIDTH),
            side(self.state.asked.1, HEIGHT),
        );
        if self
            .buffer
            .as_ref()
            .is_none_or(|buffer| buffer.size != size)
        {
            let buffer = Buffer::new(&mut self.connection, self.shm, size)?;
            if let Some(old) = self.buffer.replace(buffer) {
                old.destroy(&mut self.connection);
            }
            self.state.size = size;
        }
        self.draw(Rect::SCREEN);
        Ok(())
    }

    /// Draws `rect` of the screen into the buffer, scaled, and shows it.
    fn draw(&mut self, rect: Rect) {
        let Some(buffer) = &mut self.buffer else {
            return;
        };
        let (width, height) = buffer.size;
        let drawn = scale(
            self.screen.bytes(),
            buffer.pixels.bytes_mut(),
            width,
            height,
            rect,
        );
        let connection = &mut self.connection;
        self.surface.attach(connection, Some(buffer.buffer), 0, 0);
        let [x, y, w, h] = drawn.map(|side| side as i32);
        self.surface.damage_buffer(connection, x, y, w, h);
        self.surface
            .frame_with_cb(connection, |ctx| ctx.state.drawing = false);
        self.state.drawing = true;
        self.surface.commit(connection);
    }

    /// Closes the window, and returns once the compositor has handled it.
    fn close(&mut self) -> io::Result<()> {
        let connection = &mut self.connection;
        self.toplevel.destroy(connection);
        self.xdg_surface.destroy(connection);
        self.surface.destroy(connection);
        if let Some(buffer) = self.buffer.take() {
            buffer.destroy(connection);
        }
        self.wm_base.destroy(connection);
        connection.blocking_roundtrip()
    }
}

/// Asks for the seat's pointer and keyboard each time the seat gains one,
/// and gives up one that the seat loses, because Wayland sends nothing more
/// to it, even once the seat has one again.
fn seat(ctx: EventCtx<State, WlSeat>) {
    let wl_seat::Event::Capabilities(capabilities) = ctx.event else {
        return;
    };
    let state = ctx.state;
    let has = capabilities.contains(wl_seat::Capability::Pointer);
    match state.pointer {
        None if has => {
            state.pointer = Some(ctx.proxy.get_pointer_with_cb(ctx.conn, pointer));
        }
        Some(lost) if !has => {
            lost.release(ctx.conn);
            state.pointer = None;
            state.let_go_of_buttons();
        }
        _ => {}
    }
    let has = capabilities.contains(wl_seat::Capability::Keyboard);
    match state.keyboard {
        None if has => {
            state.keyboard = Some(ctx.proxy.get_keyboard_with_cb(ctx.conn, keyboard));
        }
        Some(lost) if !has => {
            lost.release(ctx.conn);
            state.keyboard = None;
            state.focused = false;
            state.let_go_of_keys();
        }
        _ => {}
    }
}

/// The screen's pixel under the window's point `(x, y)`, in a window of
/// `size`.
fn on_screen(x: f64, y: f64, size: (u32, u32)) -> (i32, i32) {
    let scaled = |at: f64, window: u32, screen: u32| {
        let at = (at * f64::from(screen) / f64::from(window.max(1))).floor();
        at.clamp(0.0, f64::from(screen - 1)) as i32
    };
    (scaled(x, size.0, WIDTH), scaled(y, size.1, HEIGHT))
}

/// Which of `State::wheel` an axis is, and the code and the sign of its
/// steps for the desktop. Wayland scrolls down for a positive value, and
/// the wheel turns up for a positive step.
fn wheel(axis: wl_pointer::Axis) -> (usize, u16, i32) {
    match axis {
        wl_pointer::Axis::VerticalScroll => (0, REL_WHEEL, -1),
        _ => (1, REL_HWHEEL, 1),
    }
}

fn pointer(ctx: EventCtx<State, WlPointer>) {
    let event = |kind, code, value| InputEvent { kind, code, value };
    let state = ctx.state;
    let events = match ctx.event {
        wl_pointer::Event::Enter(enter) => {
            let (x, y) = on_screen(
                enter.surface_x.as_f64(),
                enter.surface_y.as_f64(),
                state.size,
            );
            vec![event(EV_ABS, ABS_X, x), event(EV_ABS, ABS_Y, y)]
        }
        wl_pointer::Event::Motion(motion) => {
            let (x, y) = on_screen(
                motion.surface_x.as_f64(),
                motion.surface_y.as_f64(),
                state.size,
            );
            vec![event(EV_ABS, ABS_X, x), event(EV_ABS, ABS_Y, y)]
        }
        wl_pointer::Event::Button(button) => {
            let code = match u16::try_from(button.button) {
                Ok(code @ (BTN_LEFT | BTN_RIGHT | BTN_MIDDLE)) => code,
                _ => return,
            };
            let pressed = button.state == wl_pointer::ButtonState::Pressed;
            if pressed {
                // Your session may have given the window the keyboard long
                // ago, as when each of two sessions has a window, so a
                // click says too that you type here now.
                state.use_layout();
            }
            match pressed {
                true => state.buttons.insert(code),
                false => state.buttons.remove(&code),
            };
            vec![event(EV_KEY, code, i32::from(pressed))]
        }
        // A wheel's steps, which each compositor scrolls by as far as it
        // likes.
        wl_pointer::Event::AxisDiscrete(discrete) => {
            let (axis, code, sign) = wheel(discrete.axis);
            state.stepped[axis] = true;
            if discrete.discrete == 0 {
                return;
            }
            vec![event(EV_REL, code, sign * discrete.discrete)]
        }
        wl_pointer::Event::Axis(scroll) => {
            let (axis, code, sign) = wheel(scroll.axis);
            if mem::take(&mut state.stepped[axis]) {
                return;
            }
            let turned = &mut state.wheel[axis];
            *turned += scroll.value.as_f64();
            let steps = (*turned / WHEEL_STEP).trunc();
            *turned -= steps * WHEEL_STEP;
            if steps == 0.0 {
                return;
            }
            vec![event(EV_REL, code, sign * steps as i32)]
        }
        _ => return,
    };
    state.events(Kind::Pointer, events);
}

fn keyboard(ctx: EventCtx<State, WlKeyboard>) {
    let state = ctx.state;
    match ctx.event {
        wl_keyboard::Event::Key(key)
            if u16::try_from(key.key).is_ok_and(|key| KEYS.contains(&key)) =>
        {
            let pressed = key.state == wl_keyboard::KeyState::Pressed;
            match pressed {
                true => state.pressed.insert(key.key),
                false => state.pressed.remove(&key.key),
            };
            let event = InputEvent {
                kind: EV_KEY,
                code: key.key as u16,
                value: i32::from(pressed),
            };
            state.events(Kind::Keyboard, vec![event]);
        }
        wl_keyboard::Event::Enter(_) => state.focus(),
        // What is held as the window loses the keyboard is let go of.
        wl_keyboard::Event::Leave(_) => {
            state.focused = false;
            state.let_go();
        }
        wl_keyboard::Event::Keymap(keymap) => state.keymap(match keymap.format {
            wl_keyboard::KeymapFormat::XkbV1 => read_keymap(&File::from(keymap.fd), keymap.size),
            _ => Ok(Vec::new()),
        }),
        // GNOME and KDE put each of your input sources in one keymap, and
        // select one by its group.
        wl_keyboard::Event::Modifiers(modifiers) => state.select_layout(modifiers.group),
        _ => {}
    }
}

/// Reads the keymap of `size` bytes at the start of `file`, as XKB text
/// with no NUL at its end, or says why the desktop doesn't take it. The
/// bound counts the text, and not the NUL that ends it. It reads without
/// moving the file's offset, which other clients share.
fn read_keymap(file: &File, size: u32) -> Result<Vec<u8>, String> {
    let too_large = |len: usize| {
        let (kib, most) = (len.div_ceil(1024), MAX_KEYMAP / 1024);
        Err(format!(
            "your keyboard layout's keymap is {kib} KiB, more than the {most} KiB the desktop \
             takes, so the desktop uses its default layout"
        ))
    };
    let size = size as usize;
    if size > MAX_KEYMAP + 1 {
        return too_large(size);
    }
    let mut keymap = vec![0; size];
    file.read_exact_at(&mut keymap, 0).map_err(|error| {
        format!(
            "can't read your keyboard layout's keymap, so the desktop uses its default \
             layout: {error}"
        )
    })?;
    while keymap.last() == Some(&0) {
        keymap.pop();
    }
    match keymap.len() > MAX_KEYMAP {
        true => too_large(keymap.len()),
        false => Ok(keymap),
    }
}

/// Draws `rect` of `screen`, `WIDTH` by `HEIGHT` pixels of four bytes, into
/// `window`, `width` by `height` of them, scaled: each pixel of the window
/// shows the screen's pixel under its center. Returns the window's part
/// that it drew, as left, top, width, and height.
fn scale(screen: &[u8], window: &mut [u8], width: u32, height: u32, rect: Rect) -> [u32; 4] {
    let start = |at: u32, window: u32, screen: u32| {
        (u64::from(at) * u64::from(window) / u64::from(screen)) as u32
    };
    let end = |at: u32, window: u32, screen: u32| {
        (u64::from(at) * u64::from(window)).div_ceil(u64::from(screen)) as u32
    };
    let (left, right) = (
        start(rect.x, width, WIDTH),
        end(rect.x + rect.width, width, WIDTH),
    );
    let (top, bottom) = (
        start(rect.y, height, HEIGHT),
        end(rect.y + rect.height, height, HEIGHT),
    );
    let under = |at: u32, window: u32, screen: u32| {
        ((u64::from(2 * at + 1) * u64::from(screen)) / (2 * u64::from(window))) as usize
    };
    for y in top..bottom {
        let from = under(y, height, HEIGHT) * WIDTH as usize;
        let to = (y * width) as usize;
        for x in left..right {
            let source = (from + under(x, width, WIDTH)) * 4;
            let target = (to + x as usize) * 4;
            window[target..target + 4].copy_from_slice(&screen[source..source + 4]);
        }
    }
    [left, top, right - left, bottom - top]
}

/// A buffer the window shows, in shared memory of its own.
struct Buffer {
    pool: WlShmPool,
    buffer: WlBuffer,
    pixels: Pixels,
    size: (u32, u32),
}

impl Buffer {
    fn new(connection: &mut Connection<State>, shm: WlShm, size: (u32, u32)) -> io::Result<Self> {
        let too_large = || invalid("a window's buffer is too large");
        let width = i32::try_from(size.0).map_err(|_| too_large())?;
        let height = i32::try_from(size.1).map_err(|_| too_large())?;
        let stride = width.checked_mul(4).ok_or_else(too_large)?;
        let bytes = stride.checked_mul(height).ok_or_else(too_large)?;
        let file = memory_file(c"ap-window", 0, bytes as usize)?;
        let pixels = Pixels::map(&file, bytes as usize, libc::PROT_READ | libc::PROT_WRITE)?;
        let pool = shm.create_pool(connection, file.into(), bytes);
        let buffer = pool.create_buffer(
            connection,
            0,
            width,
            height,
            stride,
            wl_shm::Format::Xrgb8888,
        );
        Ok(Self {
            pool,
            buffer,
            pixels,
            size,
        })
    }

    fn destroy(self, connection: &mut Connection<State>) {
        self.buffer.destroy(connection);
        self.pool.destroy(connection);
    }
}

/// A shared mapping of a file's first bytes, unmapped on drop.
struct Pixels {
    start: *mut u8,
    len: usize,
}

// SAFETY: the mapping belongs to this value alone in this process.
unsafe impl Send for Pixels {}

impl Pixels {
    fn map(file: &File, len: usize, protection: libc::c_int) -> io::Result<Self> {
        // SAFETY: a null hint lets the kernel pick an unused range, so this
        // can't replace an existing mapping.
        let start = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                protection,
                libc::MAP_SHARED,
                file.as_fd().as_raw_fd(),
                0,
            )
        };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            start: start.cast(),
            len,
        })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping holds `len` readable bytes while this lives.
        // Another process can write them meanwhile, which changes only the
        // pixels drawn. The file is sealed against shrinking, so none of
        // them faults.
        unsafe { slice::from_raw_parts(self.start, self.len) }
    }

    /// Only for a mapping that can be written.
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `bytes`, and the caller mapped it writable, and
        // borrows this mutably.
        unsafe { slice::from_raw_parts_mut(self.start, self.len) }
    }
}

impl Drop for Pixels {
    fn drop(&mut self) {
        // SAFETY: `start` and `len` are the range `mmap` returned, and this
        // value owns it.
        unsafe { libc::munmap(self.start.cast(), self.len) };
    }
}

fn pollable(fd: &impl AsRawFd) -> libc::pollfd {
    libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }
}

/// Binds the compositor's one global of type `P`, at `version`, which the
/// compositor must offer.
fn bind<P: wayrs_client::object::Proxy>(
    connection: &mut Connection<State>,
    version: u32,
) -> io::Result<P> {
    connection
        .bind_singleton(version..=version)
        .map_err(io::Error::other)
}

/// A socket that is missing, or that nothing listens on, is none.
fn needs_socket(e: ConnectError) -> io::Error {
    let none = match &e {
        ConnectError::NotEnoughEnvVars => true,
        ConnectError::Io(e) => matches!(
            e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        ),
    };
    match (none, e) {
        (true, e) => io::Error::new(
            io::ErrorKind::NotFound,
            format!("a window needs a Wayland socket, and has none: {e}"),
        ),
        (false, ConnectError::Io(e)) => e,
        (false, e) => io::Error::other(e),
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(x: u32, y: u32, width: u32, height: u32) -> Vec<u8> {
        [x, y, width, height]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect()
    }

    fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn damage_comes_back_as_the_rectangle_that_holds_each_change() {
        let mut damage = Damage::default();
        assert_eq!(damage.read(&[]), Ok(None));
        assert_eq!(
            damage.read(&message(1, 2, 3, 4)),
            Ok(Some(rect(1, 2, 3, 4)))
        );
        let both = [message(10, 20, 5, 5), message(100, 0, 1, 1)].concat();
        assert_eq!(damage.read(&both), Ok(Some(rect(10, 0, 91, 25))));
        let screen = message(0, 0, WIDTH, HEIGHT);
        assert_eq!(damage.read(&screen), Ok(Some(Rect::SCREEN)));
    }

    #[test]
    fn a_message_in_pieces_is_read_once_it_is_whole() {
        let mut damage = Damage::default();
        let whole = message(7, 8, 9, 10);
        for piece in whole[..DAMAGE - 1].chunks(5) {
            assert_eq!(damage.read(piece), Ok(None));
        }
        let rest = [&whole[DAMAGE - 1..], &message(0, 0, 1, 1)[..3]].concat();
        assert_eq!(damage.read(&rest), Ok(Some(rect(7, 8, 9, 10))));
        assert_eq!(damage.partial.len(), 3, "it holds no more than a message");
    }

    #[test]
    fn a_change_with_no_pixel_or_off_the_screen_is_refused() {
        for refused in [
            message(0, 0, 0, 1),
            message(0, 0, 1, 0),
            message(WIDTH, 0, 1, 1),
            message(0, HEIGHT, 1, 1),
            message(1, 0, WIDTH, 1),
            message(0, 1, 1, HEIGHT),
            message(u32::MAX, 0, 2, 1),
            message(0, u32::MAX, 1, u32::MAX),
        ] {
            let mut damage = Damage::default();
            let read = damage.read(&[message(0, 0, 1, 1), refused.clone()].concat());
            assert!(
                read.as_ref()
                    .is_err_and(|reason| reason.contains("isn't on the screen")),
                "{refused:?}: {read:?}"
            );
        }
    }

    /// A screen whose pixel at each place says where it is.
    fn placed() -> Vec<u8> {
        (0..HEIGHT)
            .flat_map(|y| (0..WIDTH).map(move |x| x | y << 16))
            .flat_map(u32::to_le_bytes)
            .collect()
    }

    fn pixel(window: &[u8], width: u32, x: u32, y: u32) -> u32 {
        let at = ((y * width + x) * 4) as usize;
        u32::from_le_bytes(window[at..at + 4].try_into().unwrap())
    }

    // spec(Run): The window scales the screen to its own size.
    #[test]
    fn the_screen_is_drawn_at_the_window_s_size() {
        let screen = placed();
        // The same size, half, and twice.
        for (width, height) in [
            (WIDTH, HEIGHT),
            (WIDTH / 2, HEIGHT / 2),
            (WIDTH * 2, HEIGHT * 2),
        ] {
            let mut window = vec![0; (width * height * 4) as usize];
            let drawn = scale(&screen, &mut window, width, height, Rect::SCREEN);
            assert_eq!(drawn, [0, 0, width, height]);
            for (x, y) in [
                (0, 0),
                (width - 1, 0),
                (0, height - 1),
                (width / 3, height / 5),
            ] {
                // The screen's pixel under the window pixel's center.
                let center =
                    |at: u32, window: u32, screen: u32| (2 * at + 1) * screen / (2 * window);
                let under = center(x, width, WIDTH) | center(y, height, HEIGHT) << 16;
                assert_eq!(
                    pixel(&window, width, x, y),
                    under,
                    "{width}x{height} at {x}, {y}"
                );
            }
        }
    }

    #[test]
    fn a_change_redraws_the_window_s_part_that_shows_it() {
        let screen = placed();
        let (width, height) = (WIDTH / 2, HEIGHT / 2);
        let mut window = vec![0; (width * height * 4) as usize];
        let drawn = scale(&screen, &mut window, width, height, rect(101, 51, 10, 10));
        assert_eq!(drawn, [50, 25, 6, 6]);
        assert_eq!(pixel(&window, width, 49, 30), 0, "left of the change");
        assert_eq!(pixel(&window, width, 50, 25), 101 | 51 << 16);
        assert_eq!(pixel(&window, width, 55, 30), 111 | 61 << 16);
        assert_eq!(pixel(&window, width, 56, 31), 0, "past the change");
    }

    #[test]
    fn the_pointer_lands_on_the_screen_s_pixel_under_it() {
        let size = (WIDTH / 2, HEIGHT * 2);
        assert_eq!(on_screen(0.0, 0.0, size), (0, 0));
        assert_eq!(on_screen(10.5, 10.5, size), (21, 5));
        let (right, bottom) = (f64::from(size.0), f64::from(size.1));
        assert_eq!(on_screen(right, bottom, size), (1279, 799));
        assert_eq!(on_screen(-3.0, bottom + 9.0, size), (0, 799));
    }

    struct Nothing;

    impl Desktop for Nothing {
        fn open_display(&self) {}
        fn send(&self, _: Kind, _: &[InputEvent]) {}
        fn keymap(&self, _: &[u8]) {}
        fn select_layout(&self, _: u32) {}
    }

    /// A desktop that keeps what the window asks of it.
    #[derive(Default)]
    struct Kept(std::sync::Mutex<Vec<String>>);

    impl Desktop for Kept {
        fn open_display(&self) {}
        fn send(&self, _: Kind, _: &[InputEvent]) {}
        fn keymap(&self, keymap: &[u8]) {
            let keymap = format!("keymap {}", String::from_utf8_lossy(keymap));
            self.0.lock().unwrap().push(keymap);
        }
        fn select_layout(&self, index: u32) {
            self.0.lock().unwrap().push(format!("layout {index}"));
        }
        fn tell(&self, message: &str) {
            self.0.lock().unwrap().push(message.to_owned());
        }
    }

    /// A file that holds `keymap`, as a session's keyboard gives it.
    fn keymap_file(keymap: &[u8]) -> File {
        let file = memory_file(c"keymap", 0, keymap.len()).unwrap();
        file.write_all_at(keymap, 0).unwrap();
        file
    }

    #[test]
    fn your_keymap_reaches_the_desktop_without_its_nul() {
        let keymap = b"xkb_keymap {};\0";
        let file = keymap_file(keymap);
        assert_eq!(
            read_keymap(&file, keymap.len() as u32),
            Ok(b"xkb_keymap {};".to_vec())
        );
        let kept = Kept::default();
        let mut state = State::default();
        state.keymap(read_keymap(&file, keymap.len() as u32));
        state.pass_on(&kept);
        assert_eq!(*kept.0.lock().unwrap(), ["keymap xkb_keymap {};"]);
    }

    #[test]
    fn the_layout_you_select_reaches_the_desktop_after_its_keymap() {
        let kept = Kept::default();
        let mut state = State::default();
        // The first keymap goes before the window has your keyboard.
        state.keymap(Ok(b"one".to_vec()));
        state.focus();
        // A keymap starts at its first layout, so selecting that is no news.
        state.select_layout(0);
        state.select_layout(1);
        state.select_layout(1);
        state.pass_on(&kept);
        // A new keymap starts at its first layout again, so the second,
        // selected before, is news.
        state.keymap(Ok(b"two".to_vec()));
        state.select_layout(1);
        state.pass_on(&kept);
        state.pass_on(&kept);
        // Each layout goes with its keymap, because another window may have
        // sent the desktop its own since.
        let told = [
            "keymap one",
            "keymap one",
            "layout 0",
            "keymap one",
            "layout 1",
            "keymap two",
            "layout 0",
            "keymap two",
            "layout 1",
        ];
        assert_eq!(*kept.0.lock().unwrap(), told);
    }

    #[test]
    fn a_window_without_your_keyboard_keeps_its_new_layout_until_it_has_it() {
        let kept = Kept::default();
        let mut state = State::default();
        state.keymap(Ok(b"one".to_vec()));
        state.pass_on(&kept);
        kept.0.lock().unwrap().clear();
        state.keymap(Ok(b"two".to_vec()));
        state.select_layout(1);
        state.pass_on(&kept);
        assert!(kept.0.lock().unwrap().is_empty());
        state.focus();
        state.pass_on(&kept);
        assert_eq!(*kept.0.lock().unwrap(), ["keymap two", "layout 1"]);
        // So does why the desktop doesn't take one, which you hear once.
        kept.0.lock().unwrap().clear();
        state.focused = false;
        state.keymap(Err("too large".to_owned()));
        state.pass_on(&kept);
        assert!(kept.0.lock().unwrap().is_empty());
        state.focus();
        state.use_layout();
        state.pass_on(&kept);
        let told = ["too large", "keymap ", "layout 0", "keymap ", "layout 0"];
        assert_eq!(*kept.0.lock().unwrap(), told);
    }

    // spec(Run): If your layout's keymap is larger than 256 KiB, `ap` says so, and the desktop uses its default layout.
    #[test]
    fn a_keymap_past_the_bound_is_refused_and_the_desktop_uses_its_default_layout() {
        assert_eq!(MAX_KEYMAP, 256 * 1024);
        // The largest, with the NUL that ends it.
        let mut largest = vec![b'x'; MAX_KEYMAP];
        largest.push(0);
        let file = keymap_file(&largest);
        let read = read_keymap(&file, largest.len() as u32);
        assert_eq!(read, Ok(largest[..MAX_KEYMAP].to_vec()));
        for size in [MAX_KEYMAP + 2, MAX_KEYMAP + 1] {
            let file = keymap_file(&vec![b'x'; size]);
            assert!(read_keymap(&file, size as u32).is_err(), "{size}");
        }
        let file = keymap_file(&vec![b'x'; MAX_KEYMAP + 1]);
        let read = read_keymap(&file, MAX_KEYMAP as u32 + 1);
        let kept = Kept::default();
        let mut state = State::default();
        state.keymap(read);
        state.pass_on(&kept);
        assert_eq!(
            *kept.0.lock().unwrap(),
            [
                "your keyboard layout's keymap is 257 KiB, more than the 256 KiB the desktop \
                 takes, so the desktop uses its default layout",
                "keymap ",
            ]
        );
    }

    #[test]
    fn a_title_with_a_nul_character_is_refused_before_any_connection() {
        let (screen, _sharing) = Screen::new().unwrap();
        let error = Window::open("a\0b", &screen, Nothing).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    /// For a test that counts frames: no keyframe but the first, however
    /// long a busy machine takes.
    const NEVER: Duration = Duration::MAX;

    /// A scratch directory for the test `test`, empty.
    fn scratch(test: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("ap-window-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Fills `rect` of the screen in `file` with `color`, an `xrgb8888`
    /// pixel, and says so on `damage`, as the VMM does.
    fn draw(file: &File, damage: &UnixStream, rect: Rect, color: u32) {
        let row = color.to_le_bytes().repeat(rect.width as usize);
        for y in rect.y..rect.y + rect.height {
            let at = (y * WIDTH + rect.x) * 4;
            file.write_all_at(&row, u64::from(at)).unwrap();
        }
        (&*damage).write_all(&damage_message(rect)).unwrap();
    }

    /// Waits until the WebM file at `path`, as it grows, holds `count`
    /// frames. The recording heard a change before it writes any of its
    /// frame.
    fn recorded(path: &Path, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while probed(path).1.len() < count {
            assert!(Instant::now() < deadline, "not {count} frames");
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Each video frame in the whole WebM file at `path` but the one that
    /// closes it, as `ffprobe` reads it: its time in milliseconds, and
    /// whether it is a keyframe. The closing frame takes the last
    /// millisecond before the file's end.
    fn frames(path: &Path) -> Vec<(u64, bool)> {
        let (said, mut frames) = probed(path);
        assert_eq!(said.as_deref(), Some(""));
        assert_eq!(frames.pop(), Some((lasts(path) - 1, false)));
        frames
    }

    /// How long the whole WebM file at `path` lasts, in milliseconds, as
    /// `ffprobe` reads its Duration.
    fn lasts(path: &Path) -> u64 {
        let probed = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "format=duration"])
            .args(["-of", "csv=p=0"])
            .arg(path)
            .output()
            .expect("ffprobe, which reads the recording");
        let seconds: f64 = (String::from_utf8_lossy(&probed.stdout).trim())
            .parse()
            .unwrap();
        (seconds * 1000.0).round() as u64
    }

    /// What `ffprobe` says of the WebM file at `path`, if it reads it, and
    /// each video frame it reads, as [`frames`] says.
    fn probed(path: &Path) -> (Option<String>, Vec<(u64, bool)>) {
        probed_with(path, &[])
    }

    /// What [`probed`] says, with `more` arguments to `ffprobe`.
    fn probed_with(path: &Path, more: &[&str]) -> (Option<String>, Vec<(u64, bool)>) {
        let probed = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(more)
            .args(["-show_entries", "packet=pts,flags", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .expect("ffprobe, which reads the recording");
        let said = String::from_utf8_lossy(&probed.stderr).into_owned();
        let stdout = String::from_utf8_lossy(&probed.stdout);
        let frames = (stdout.lines())
            .filter_map(|line| {
                let (pts, flags) = line.split_once(',')?;
                Some((pts.parse().ok()?, flags.starts_with('K')))
            })
            .collect();
        (probed.status.success().then_some(said), frames)
    }

    /// The last frame of the WebM file at `path`, as `ffmpeg` decodes it,
    /// in RGB.
    fn last_frame(path: &Path) -> Vec<u8> {
        let mut frames = all_frames_rgb(path);
        frames.pop().expect("no frame was decoded")
    }

    /// Whether the pixel at `x`, `y` of `frame`, in RGB, is about `color`,
    /// an `xrgb8888` pixel, as a lossy codec keeps it.
    fn about(frame: &[u8], x: u32, y: u32, color: u32) -> bool {
        let at = ((y * WIDTH + x) * 3) as usize;
        let [blue, green, red, _] = color.to_le_bytes();
        (frame[at..at + 3].iter().zip([red, green, blue]))
            .all(|(got, want)| got.abs_diff(want) <= 12)
    }

    // spec(Run): A recording writes a frame when the screen first draws and at variable frame rate as it changes, with each frame's time from the start of the recording, and writes none while the screen is settled (see [OS](#os)).
    #[test]
    fn a_recording_writes_a_frame_for_each_change_timed_from_the_first() {
        let path = scratch("frames").join("screen.webm");
        let (screen, sharing) = Screen::new().unwrap();
        let screens = Screens::new(screen, |_| {}).unwrap();
        let told = Arc::new(Mutex::new(Vec::new()));
        let telling = Arc::clone(&told);
        let recording = screens
            .record_within(
                NewFile::check(&path).unwrap(),
                RECORDING_BYTES,
                NEVER,
                move |message| telling.lock().unwrap().push(message.to_owned()),
            )
            .unwrap();
        // A quiet period past the 250 ms settle boundary proves no frames are
        // emitted once the screen is settled.
        let settled = Duration::from_millis(350);
        let pause = || {
            #[expect(
                clippy::disallowed_methods,
                reason = "the screen stays settled this long"
            )]
            thread::sleep(settled);
        };
        let (red, green) = (0x00c0_2020, 0x0020_c020);
        // The first frame is the whole screen, which shows each change
        // before it, though it touched one part. Flat gray needs no settle
        // refinement, so staying settled writes no extra frame.
        sharing.file.write_all_at(&[0x40; SHARED_BYTES], 0).unwrap();
        draw(
            &sharing.file,
            &sharing.damage,
            rect(0, 0, 1, 1),
            0x0040_4040,
        );
        recorded(&path, 1);
        pause();
        // Drawing a colored rectangle emits its frame, then one crisp settle
        // frame on the 250 ms boundary, and nothing while staying settled.
        draw(
            &sharing.file,
            &sharing.damage,
            rect(100, 100, 200, 100),
            red,
        );
        recorded(&path, 3);
        pause();
        draw(
            &sharing.file,
            &sharing.damage,
            rect(700, 500, 300, 200),
            green,
        );
        recorded(&path, 4);
        drop(sharing);
        recording.wait();

        let frames = frames(&path);
        assert_eq!(frames.len(), 4, "{frames:?}");
        assert_eq!(frames[0], (0, true), "{frames:?}");
        assert!(
            !frames[1].1 && frames[1].0 >= settled.as_millis() as u64,
            "{frames:?}"
        );
        assert!(
            !frames[2].1 && frames[2].0 >= frames[1].0 + 240,
            "{frames:?}"
        );
        assert!(
            !frames[3].1 && frames[3].0 >= frames[2].0 + settled.as_millis() as u64,
            "{frames:?}"
        );
        let last = last_frame(&path);
        for (x, y, color) in [(10, 10, 0x0040_4040), (200, 150, red), (850, 600, green)] {
            assert!(about(&last, x, y, color), "{x}, {y}");
        }
        assert_eq!(*told.lock().unwrap(), Vec::<String>::new());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    // spec(Run): When it stops, such a recording writes one more frame, which shows its last picture again and isn't a keyframe, so the video lasts until then, even when the screen settled long before.
    #[test]
    fn a_recording_lasts_until_it_stops_though_the_screen_settled() {
        let path = scratch("lasts").join("screen.webm");
        let (screen, sharing) = Screen::new().unwrap();
        let screens = Screens::new(screen, |_| {}).unwrap();
        let recording = screens
            .record_within(
                NewFile::check(&path).unwrap(),
                RECORDING_BYTES,
                NEVER,
                |_| {},
            )
            .unwrap();
        // Flat gray, which needs no settle frame.
        sharing.file.write_all_at(&[0x40; SHARED_BYTES], 0).unwrap();
        let before = Instant::now();
        (&sharing.damage)
            .write_all(&damage_message(Rect::SCREEN))
            .unwrap();
        recorded(&path, 1);
        let shown = Instant::now();
        #[expect(
            clippy::disallowed_methods,
            reason = "the screen stays settled this long"
        )]
        thread::sleep(Duration::from_millis(700));
        let settled = shown.elapsed();
        drop(sharing);
        recording.wait();
        let ran = before.elapsed();

        assert_eq!(frames(&path), [(0, true)]);
        let lasts = u128::from(lasts(&path));
        assert!(
            (settled.as_millis()..=ran.as_millis()).contains(&lasts),
            "{lasts} ms, {settled:?} to {ran:?}"
        );
        let decoded = all_frames_rgb(&path);
        assert_eq!(decoded.len(), 2);
        assert!(decoded[0] == decoded[1], "the closing frame differs");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    // spec(Run): If the desktop never starts during the run, no file is left at `<path>`.
    #[test]
    fn a_screen_that_never_changes_leaves_no_recording() {
        let path = scratch("unchanged").join("screen.webm");
        let (screen, sharing) = Screen::new().unwrap();
        let screens = Screens::new(screen, |_| {}).unwrap();
        let recording = screens
            .record(NewFile::check(&path).unwrap(), |_| {})
            .unwrap();
        drop(sharing);
        recording.wait();
        assert!(!path.exists());
        // Nor does a recording that starts once the screen's stream ended.
        screens
            .record(NewFile::check(&path).unwrap(), |_| {})
            .unwrap()
            .wait();
        assert!(!path.exists());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    // spec(Run): If a recording stops before the run ends, because it holds 256 MiB or can't be written, `ap` says why, and the run goes on.
    #[test]
    fn a_recording_that_can_t_make_its_file_says_why_and_the_screen_goes_on() {
        let path = scratch("taken").join("screen.webm");
        let (screen, sharing) = Screen::new().unwrap();
        let screens = Screens::new(screen, |_| {}).unwrap();
        let told = Arc::new(Mutex::new(Vec::new()));
        let telling = Arc::clone(&told);
        let recording = screens
            .record(NewFile::check(&path).unwrap(), move |message| {
                telling.lock().unwrap().push(message.to_owned())
            })
            .unwrap();
        let watched = screens.screen().unwrap();
        // Something made the file before the screen first changed.
        std::fs::write(&path, "kept").unwrap();
        draw(&sharing.file, &sharing.damage, rect(0, 0, 1, 1), 0);
        recording.wait();
        // A window hears each change, the ones after the recording stopped
        // too.
        draw(&sharing.file, &sharing.damage, rect(9, 9, 1, 1), 0);
        heard_at(&watched, 9);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
        assert_eq!(
            *told.lock().unwrap(),
            [format!(
                "can't record to {}: File exists (os error 17)",
                path.display()
            )]
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    // spec(SHARE): A symlink inside the share appears to the guest as a symlink and is resolved inside the guest, never on your host, so it can't reach host files outside the share.
    #[test]
    fn a_recording_stays_in_the_directory_that_was_checked() {
        let scratch = scratch("swapped");
        let [out, old, other] = ["out", "old", "other"].map(|name| scratch.join(name));
        std::fs::create_dir(&out).unwrap();
        std::fs::create_dir(&other).unwrap();
        let to = NewFile::check(&out.join("screen.webm")).unwrap();
        // As a guest can in an `rw` share, before it opens its first window.
        std::fs::rename(&out, &old).unwrap();
        std::os::unix::fs::symlink(&other, &out).unwrap();
        let (screen, sharing) = Screen::new().unwrap();
        let screens = Screens::new(screen, |_| {}).unwrap();
        let recording = screens.record(to, |_| {}).unwrap();
        draw(&sharing.file, &sharing.damage, rect(0, 0, 1, 1), 0);
        drop(sharing);
        recording.wait();
        assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
        assert!(old.join("screen.webm").metadata().unwrap().len() > 0);
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// Reads `screen`'s stream until it says that the pixel at `at`, `at`
    /// changed.
    fn heard_at(screen: &Screen, at: u32) {
        let mut damage = Damage::default();
        let mut message = [0; DAMAGE];
        loop {
            (&screen.damage).read_exact(&mut message).unwrap();
            let rect = damage.read(&message).unwrap().unwrap();
            let holds = |start: u32, len: u32| (start..start + len).contains(&at);
            if holds(rect.x, rect.width) && holds(rect.y, rect.height) {
                return;
            }
        }
    }

    // spec(Run): A recording holds at most 256 MiB, and `ap` writes no frame that would take it past that, keeping what it recorded while the run goes on.
    // spec(Run): If a recording stops before the run ends, because it holds 256 MiB or can't be written, `ap` says why, and the run goes on.
    #[test]
    fn a_recording_writes_no_frame_past_its_bound_and_keeps_the_rest() {
        assert_eq!(RECORDING_BYTES, 256 * 1024 * 1024);
        let path = scratch("bound").join("screen.webm");
        let most = 64 * 1024;
        let (screen, sharing) = Screen::new().unwrap();
        let screens = Screens::new(screen, |_| {}).unwrap();
        let (telling, told) = std::sync::mpsc::channel();
        let recording = screens
            .record_within(
                NewFile::check(&path).unwrap(),
                most,
                NEVER,
                move |message| {
                    let _ = telling.send(message.to_owned());
                },
            )
            .unwrap();
        // A window's screen, which hears each change.
        let watched = screens.screen().unwrap();
        // Noise, which takes a frame of its own each time.
        let mut seed = 1_u32;
        let mut noise = |rect: Rect| {
            let len = (rect.width * 4) as usize;
            for y in rect.y..rect.y + rect.height {
                let row: Vec<u8> = (0..len)
                    .map(|_| {
                        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                        (seed >> 16) as u8
                    })
                    .collect();
                sharing
                    .file
                    .write_all_at(&row, u64::from((y * WIDTH + rect.x) * 4))
                    .unwrap();
            }
            (&sharing.damage).write_all(&damage_message(rect)).unwrap();
        };
        // Each change takes a frame, or ends the recording, which says so.
        let mut len = 0;
        let told = 'recorded: loop {
            noise(rect(0, 0, 128, 128));
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                if let Ok(told) = told.try_recv() {
                    break 'recorded told;
                }
                let now = std::fs::metadata(&path).map_or(0, |file| file.len());
                if now > len {
                    len = now;
                    break;
                }
                assert!(Instant::now() < deadline, "no frame and no end");
                #[expect(
                    clippy::disallowed_methods,
                    reason = "polls for the condition it waits for"
                )]
                thread::sleep(Duration::from_millis(5));
            }
        };
        assert_eq!(
            told,
            format!(
                "the recording at {} holds 0 MiB, as much as it can, so it records no more",
                path.display()
            )
        );
        recording.wait();
        let kept = std::fs::metadata(&path).unwrap().len();
        assert!(kept <= most, "{kept}");
        let count = frames(&path).len();
        assert!(count > 1);
        // The encoder had coded the frame that went past the bound. The
        // closing frame shows the one before it, which the file holds.
        let decoded = all_frames_rgb(&path);
        assert_eq!(decoded.len(), count + 1);
        assert!(
            decoded[count] == decoded[count - 1],
            "the closing frame differs"
        );
        // The screen goes on changing, and windows go on hearing it.
        noise(rect(500, 500, 1, 1));
        heard_at(&watched, 500);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_change_touches_the_superblocks_under_it() {
        let set = |blocks: Blocks| -> Vec<usize> {
            (0..BLOCK_WORDS * 64)
                .filter(|bit| blocks[bit / 64] >> (bit % 64) & 1 == 1)
                .collect()
        };
        assert_eq!(set(blocks(rect(0, 0, 1, 1))), [0]);
        assert_eq!(set(blocks(rect(63, 63, 2, 2))), [0, 1, 20, 21]);
        assert_eq!(set(blocks(rect(WIDTH - 1, HEIGHT - 1, 1, 1))), [259]);
        assert_eq!(set(blocks(Rect::SCREEN)), (0..260).collect::<Vec<_>>());
    }

    #[test]
    fn a_screen_starts_black_and_can_t_shrink_or_grow() {
        let (screen, sharing) = Screen::new().unwrap();
        let total = (SHARED_BYTES + SHARED_HINTS_BYTES) as u64;
        assert_eq!(sharing.file.metadata().unwrap().len(), total);
        assert!(sharing.file.set_len(total - 1).is_err());
        assert!(sharing.file.set_len(total + 1).is_err());
        let pixels = Pixels::map(&screen.file, SHARED_BYTES, libc::PROT_READ).unwrap();
        assert!(pixels.bytes().iter().all(|byte| *byte == 0));
    }

    /// Decodes every frame of `path` as raw RGB24 using `ffmpeg`.
    fn all_frames_rgb(path: &Path) -> Vec<Vec<u8>> {
        let decoded = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args([
                "-fps_mode",
                "passthrough",
                "-enc_time_base",
                "1:1000",
                "-f",
                "rawvideo",
            ])
            .args(["-pix_fmt", "rgb24", "-"])
            .output()
            .expect("ffmpeg, which decodes the recording");
        let stderr = String::from_utf8_lossy(&decoded.stderr);
        assert!(decoded.status.success() && stderr.is_empty(), "{stderr}");
        let frame_bytes = (WIDTH * HEIGHT * 3) as usize;
        assert_eq!(decoded.stdout.len() % frame_bytes, 0);
        decoded
            .stdout
            .chunks_exact(frame_bytes)
            .map(<[u8]>::to_vec)
            .collect()
    }

    /// A gray screen with the detail of grayscale anti-aliased text in
    /// `(128..384, 128..320)`.
    fn text() -> Vec<u8> {
        let mut xrgb = vec![0x20u8; SHARED_BYTES];
        for y in 128..320u32 {
            for x in 128..384u32 {
                let gx = x % 11;
                let gy = y % 15;
                let shade = match (gx, gy) {
                    (2 | 8, 2..=12) | (3..=7, 2 | 7) => 240u8,
                    (1 | 3 | 7 | 9, 2..=12) => ((x * 19 + y * 29) % 180 + 40) as u8,
                    _ => (24 + ((x + y) % 16)) as u8,
                };
                let off = ((y * WIDTH + x) * 4) as usize;
                xrgb[off] = shade;
                xrgb[off + 1] = shade;
                xrgb[off + 2] = shade;
                xrgb[off + 3] = 0;
            }
        }
        xrgb
    }

    /// How far the text of `rgb`, a decoded frame, is from that of `xrgb`,
    /// the screen that [`text`] makes.
    fn text_sad(rgb: &[u8], xrgb: &[u8]) -> u64 {
        let mut sad = 0u64;
        for y in 128..320usize {
            for x in 128..384usize {
                let src_off = (y * WIDTH as usize + x) * 4;
                let dst_off = (y * WIDTH as usize + x) * 3;
                sad += u64::from(rgb[dst_off].abs_diff(xrgb[src_off + 2]));
                sad += u64::from(rgb[dst_off + 1].abs_diff(xrgb[src_off + 1]));
                sad += u64::from(rgb[dst_off + 2].abs_diff(xrgb[src_off]));
            }
        }
        sad
    }

    /// The first frame that a player reads once it seeks to `at`
    /// milliseconds in the WebM file at `path`, as `ffprobe` does, and as
    /// [`frames`] says it.
    fn sought(path: &Path, at: u64) -> (u64, bool) {
        let interval = format!("{}.{:03}%+#1", at / 1000, at % 1000);
        let (said, frames) = probed_with(path, &["-read_intervals", &interval]);
        assert_eq!(said.as_deref(), Some(""));
        frames[0]
    }

    /// The time of each cue in the whole WebM file at `path`, in
    /// milliseconds. They are read from the file's own bytes, because
    /// `ffprobe` finds keyframes without them too.
    fn cues(path: &Path) -> Vec<u64> {
        const CUES: [u8; 4] = [0x1C, 0x53, 0xBB, 0x6B];
        let file = std::fs::read(path).unwrap();
        // The Cues end the file, after a size of their own. Each cue point
        // starts with its time, and is too short for a size of two bytes.
        let start = file.windows(4).rposition(|id| id == CUES).unwrap() + 4;
        let mut rest = &file[start + file[start].leading_zeros() as usize + 1..];
        let mut times = Vec::new();
        while let [0xBB, size, 0xB3, len, point @ ..] = rest {
            let len = usize::from(len & 0x7F);
            times.push(point[..len].iter().fold(0, |at, b| at << 8 | u64::from(*b)));
            rest = &rest[2 + usize::from(size & 0x7F)..];
        }
        assert!(rest.is_empty(), "{rest:?}");
        times
    }

    // spec(Run): A recording's first frame is a keyframe, and so is the next frame it writes once 10 seconds have passed since its last keyframe, at that higher quality.
    // spec(Run): A recording that nothing cuts short, such as a signal or a full disk, holds a cue for each keyframe, so a player can seek in it without decoding it from the start.
    #[test]
    fn a_recording_holds_a_keyframe_each_interval_that_a_player_seeks_to() {
        assert_eq!(RECORDING_KEYFRAMES, Duration::from_secs(10));
        let every = Duration::from_millis(300);
        let path = scratch("keyframes").join("screen.webm");
        let (screen, sharing) = Screen::new().unwrap();
        let screens = Screens::new(screen, |_| {}).unwrap();
        let recording = screens
            .record_within(
                NewFile::check(&path).unwrap(),
                RECORDING_BYTES,
                every,
                |_| {},
            )
            .unwrap();
        let xrgb = text();
        sharing.file.write_all_at(&xrgb, 0).unwrap();
        (&sharing.damage)
            .write_all(&damage_message(Rect::SCREEN))
            .unwrap();
        // The first frame, and the one that sharpens the text once it
        // settles. Then a corner changes, and nothing else, until there are
        // keyframes to seek to.
        let mut count = 2;
        recorded(&path, count);
        let started = Instant::now();
        while probed(&path).1.iter().filter(|(_, key)| *key).count() < 4 {
            assert!(started.elapsed().as_secs() < 60, "not 4 keyframes");
            let color = [0x00c0_2020, 0x0020_c020][count % 2];
            draw(&sharing.file, &sharing.damage, rect(0, 0, 8, 8), color);
            count += 1;
            recorded(&path, count);
        }
        drop(sharing);
        recording.wait();

        let frames = frames(&path);
        let sizes = packet_sizes(&path);
        let decoded = all_frames_rgb(&path);
        // The closing frame too.
        let count = frames.len() + 1;
        assert_eq!((sizes.len(), decoded.len()), (count, count));
        let keyframes = frames.iter().filter(|(_, key)| *key);
        assert_eq!(
            cues(&path),
            keyframes.map(|(at, _)| *at).collect::<Vec<_>>()
        );
        let blurred = text_sad(&decoded[0], &xrgb);
        let mut last = 0;
        for (index, &(at, key)) in frames.iter().enumerate() {
            let due = index == 0 || Duration::from_millis(at - frames[last].0) >= every;
            assert_eq!(key, due, "{at}: {frames:?}");
            if key {
                last = index;
            }
            // A player that seeks to any frame starts at its keyframe.
            assert_eq!(sought(&path, at), frames[last], "{at}: {frames:?}");
            // The text stays sharp in each later keyframe, so no frame after
            // it has to sharpen the text again, and only the keyframe itself
            // makes the recording larger.
            if last > 0 {
                let sad = text_sad(&decoded[index], &xrgb);
                assert!(sad * 2 < blurred, "{at}: {sad}, {blurred}");
                assert!(key || sizes[index] * 10 < sizes[last], "{at}: {sizes:?}");
            }
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    // spec(Run): When the screen settles, a recording writes at most one higher-quality frame for what changed, and writes no more until the screen changes again.
    #[test]
    fn a_recording_snaps_settled_text_to_crisp_quality_and_emits_no_frames_once_settled() {
        let path = scratch("settle-quality").join("screen.webm");
        let (screen, sharing) = Screen::new().unwrap();
        let screens = Screens::new(screen, |_| {}).unwrap();
        let recording = screens
            .record_within(
                NewFile::check(&path).unwrap(),
                RECORDING_BYTES,
                NEVER,
                |_| {},
            )
            .unwrap();

        let xrgb = text();
        sharing.file.write_all_at(&xrgb, 0).unwrap();
        (&sharing.damage)
            .write_all(&damage_message(Rect::SCREEN))
            .unwrap();

        // Frame 0 (initial at DEFAULT_BASE_Q_IDX) + Frame 1 (crisp settle frame at ~250 ms).
        recorded(&path, 2);
        // Stay idle well past another quiet period to verify zero frames emit once settled.
        #[expect(
            clippy::disallowed_methods,
            reason = "verifies no extra frames emit while settled"
        )]
        thread::sleep(Duration::from_millis(450));
        drop(sharing);
        recording.wait();

        let meta = frames(&path);
        assert_eq!(meta.len(), 2, "expected initial + 1 settle frame: {meta:?}");
        assert_eq!(meta[0], (0, true));
        assert!(!meta[1].1);
        assert!(meta[1].0 >= 240, "settle frame too early: {meta:?}");

        let decoded = all_frames_rgb(&path);
        // The closing frame too.
        assert_eq!(decoded.len(), 3);
        let sad_initial = text_sad(&decoded[0], &xrgb);
        let sad_settled = text_sad(&decoded[1], &xrgb);
        assert!(
            sad_settled * 2 < sad_initial,
            "settle frame must sharpen text (initial SAD={sad_initial}, settled SAD={sad_settled})"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// Byte sizes of each video packet in the WebM file at `path`, from `ffprobe`.
    fn packet_sizes(path: &Path) -> Vec<u64> {
        let probed = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(["-show_entries", "packet=size", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .expect("ffprobe, which reads the recording");
        let stderr = String::from_utf8_lossy(&probed.stderr);
        assert!(probed.status.success() && stderr.is_empty(), "{stderr}");
        String::from_utf8_lossy(&probed.stdout)
            .lines()
            .map(|line| line.trim().parse().expect("packet size"))
            .collect()
    }

    #[test]
    fn compose_hints_accumulates_scrolls_and_chained_moves_and_drops_mismatches() {
        let scroll = MotionHint {
            x: 100,
            y: 100,
            width: 400,
            height: 300,
            dx: 0,
            dy: -16,
        };
        assert_eq!(
            compose_hints(&[scroll], &[scroll]),
            vec![MotionHint { dy: -32, ..scroll }]
        );

        let move1 = MotionHint {
            x: 120,
            y: 110,
            width: 300,
            height: 200,
            dx: 20,
            dy: 10,
        };
        let move2 = MotionHint {
            x: 150,
            y: 135,
            width: 300,
            height: 200,
            dx: 30,
            dy: 25,
        };
        assert_eq!(
            compose_hints(&[move1], &[move2]),
            vec![MotionHint {
                dx: 50,
                dy: 35,
                ..move2
            }]
        );

        let unrelated = MotionHint {
            x: 500,
            y: 400,
            width: 120,
            height: 90,
            dx: -8,
            dy: 0,
        };
        assert_eq!(compose_hints(&[move1], &[unrelated]), Vec::new());
        assert_eq!(compose_hints(&[move1], &[]), Vec::new());
    }

    #[test]
    fn a_recording_uses_motion_hints_to_reduce_bits_and_tolerates_corrupt_hints() {
        let region = rect(128, 128, 1024, 512);
        let dy: i32 = -16;
        // Build an anti-aliased initial frame (which always emits one settle
        // frame so `settling` becomes `None`) and one scrolled frame. Inspect
        // packet 2 directly so a late settle frame after packet 2 under heavy
        // load cannot change the result.
        let mut initial = vec![0x18u8; SHARED_BYTES];
        for y in 128..640usize {
            for x in 128..1152usize {
                let gx = x % 11;
                let gy = y % 15;
                let shade = match (gx, gy) {
                    (2 | 8, 2..=12) | (3..=7, 2 | 7) => 236u8,
                    (1 | 3 | 7 | 9, 2..=12) => ((x * 19 + y * 29) % 160 + 48) as u8,
                    _ => (24 + ((x + y) % 12)) as u8,
                };
                let off = (y * WIDTH as usize + x) * 4;
                initial[off] = shade;
                initial[off + 1] = shade;
                initial[off + 2] = shade;
                initial[off + 3] = 0;
            }
        }
        let mut scrolled = initial.clone();
        for y in 128..640usize {
            for x in 128..1152usize {
                let sy = y as i32 - dy;
                let dst = (y * WIDTH as usize + x) * 4;
                if (128..640).contains(&sy) {
                    let src = (sy as usize * WIDTH as usize + x) * 4;
                    scrolled[dst..dst + 4].copy_from_slice(&initial[src..src + 4]);
                } else {
                    let shade = if ((x + 5) % 9 < 4) && (y % 7 < 4) {
                        220u8
                    } else {
                        28u8
                    };
                    scrolled[dst] = shade;
                    scrolled[dst + 1] = shade;
                    scrolled[dst + 2] = shade;
                    scrolled[dst + 3] = 0;
                }
            }
        }
        let rows_start = (128 * WIDTH as usize) * 4;
        let rows_end = (640 * WIDTH as usize) * 4;

        let run_once = |name: &str, mode: Option<bool>| -> (u64, Vec<u8>) {
            let path = scratch(name).join("screen.webm");
            let (screen, sharing) = Screen::new().unwrap();
            let screens = Screens::new(screen, |_| {}).unwrap();
            let recording = screens
                .record_within(
                    NewFile::check(&path).unwrap(),
                    RECORDING_BYTES,
                    NEVER,
                    |_| {},
                )
                .unwrap();

            sharing.file.write_all_at(&initial, 0).unwrap();
            (&sharing.damage)
                .write_all(&damage_message(Rect::SCREEN))
                .unwrap();
            // Wait for frame 0 + its settle frame so no settle timer is running.
            recorded(&path, 2);

            sharing
                .file
                .write_all_at(&scrolled[rows_start..rows_end], rows_start as u64)
                .unwrap();
            if let Some(corrupt) = mode {
                let page = if corrupt {
                    let mut junk = [0xFFu8; SHARED_HINTS_BYTES];
                    junk[..4].copy_from_slice(&2u32.to_le_bytes());
                    junk
                } else {
                    vmm::gpu::shared_hints_page(
                        2,
                        &[MotionHint {
                            x: region.x,
                            y: region.y,
                            width: region.width,
                            height: region.height,
                            dx: 0,
                            dy,
                        }],
                    )
                };
                sharing
                    .file
                    .write_all_at(&page, SHARED_BYTES as u64)
                    .unwrap();
            }
            (&sharing.damage)
                .write_all(&damage_message(region))
                .unwrap();
            recorded(&path, 3);
            drop(sharing);
            recording.wait();
            let sizes = packet_sizes(&path);
            let scroll_packet_bytes = sizes[2];
            let scroll_frame = all_frames_rgb(&path).swap_remove(2);
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
            (scroll_packet_bytes, scroll_frame)
        };

        let (base_delta, last_base) = run_once("scroll-no-hints", None);
        let (hint_delta, last_hint) = run_once("scroll-with-hints", Some(false));
        let (_, last_corrupt) = run_once("scroll-corrupt-hints", Some(true));
        assert!(
            hint_delta * 2 < base_delta,
            "motion hints must reduce scrolled inter-frame bytes by >2x (hint={hint_delta} B vs base={base_delta} B)"
        );
        // Corrupt hints must decode to the same pixels as the unhinted recording
        // and stay faithful to the scrolled framebuffer.
        assert_eq!(last_corrupt, last_base);
        let mean_abs_err = |rgb: &[u8]| -> f64 {
            let mut sum = 0u64;
            let mut count = 0u64;
            for y in 128..640usize {
                for x in 128..1152usize {
                    let s = (y * WIDTH as usize + x) * 4;
                    let d = (y * WIDTH as usize + x) * 3;
                    sum += u64::from(rgb[d].abs_diff(scrolled[s + 2]));
                    sum += u64::from(rgb[d + 1].abs_diff(scrolled[s + 1]));
                    sum += u64::from(rgb[d + 2].abs_diff(scrolled[s]));
                    count += 3;
                }
            }
            sum as f64 / count as f64
        };
        assert!(
            mean_abs_err(&last_hint) < 16.0,
            "hinted frame drifted from scrolled fb"
        );
        assert!(
            mean_abs_err(&last_corrupt) < 16.0,
            "corrupt-hint frame drifted from scrolled fb"
        );
        assert!(about(&last_corrupt, 16, 16, 0x0018_1818));
    }
}
